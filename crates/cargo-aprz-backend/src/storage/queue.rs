// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::collections::BTreeMap;

use base64::Engine;
use bytes::Bytes;
use fetch::{Method, StatusCode};
use ohno::app_err;
use xmlparser::{Token, Tokenizer};

use crate::storage::auth::{StorageAuth, StorageService};
use crate::storage::endpoints::StorageEndpoints;
use crate::storage::transport::{StorageTransport, require_status};

/// One Queue message made visible by a dequeue operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DequeuedMessage {
    /// Service identity needed to update or delete this message.
    pub message_id: String,
    /// Lease token proving the caller owns this dequeue receipt.
    pub pop_receipt: String,
    /// Number of times the service has delivered the message.
    pub dequeue_count: u32,
    /// UTF-8 queue payload decoded from the service's Base64 envelope.
    pub message_text: String,
}

/// Direct Queue service adapter.
#[derive(Clone, Debug)]
pub struct QueueClient {
    transport: StorageTransport,
    endpoints: StorageEndpoints,
}

impl QueueClient {
    /// Creates a Queue adapter for one validated storage configuration.
    #[must_use]
    pub fn new(endpoints: StorageEndpoints, auth: StorageAuth) -> Self {
        Self {
            transport: StorageTransport::new(auth, endpoints.account().to_owned(), StorageService::BlobQueue),
            endpoints,
        }
    }

    /// Ensures that one queue exists.
    pub async fn ensure_queue(&self, queue: &str) -> Result<(), ohno::AppError> {
        let response = self
            .transport
            .send(Method::PUT, self.endpoints.queue(queue), BTreeMap::new(), None)
            .await?;
        require_status(&response, |status| {
            status == StatusCode::CREATED || status == StatusCode::NO_CONTENT
        })
    }

    /// Deletes one Queue, treating an absent queue as already deleted.
    pub async fn delete_queue(&self, queue: &str) -> Result<(), ohno::AppError> {
        let response = self
            .transport
            .send(Method::DELETE, self.endpoints.queue(queue), BTreeMap::new(), None)
            .await?;
        require_status(&response, |status| {
            status == StatusCode::NO_CONTENT || status == StatusCode::NOT_FOUND
        })
    }

    /// Adds one UTF-8 message using the Queue service XML envelope.
    pub async fn enqueue(&self, queue: &str, message: &str, visibility_timeout_secs: Option<u32>) -> Result<(), ohno::AppError> {
        let encoded = base64::engine::general_purpose::STANDARD.encode(message);
        let body = format!("<QueueMessage><MessageText>{encoded}</MessageText></QueueMessage>");
        let mut headers = BTreeMap::new();
        headers.insert("content-type".to_owned(), "application/xml".to_owned());
        let mut url = self.endpoints.queue(&format!("{queue}/messages"));
        if let Some(visibility_timeout_secs) = visibility_timeout_secs {
            url.query_pairs_mut()
                .append_pair("visibilitytimeout", &visibility_timeout_secs.to_string());
        }
        let response = self
            .transport
            .send(Method::POST, url, headers, Some(Bytes::copy_from_slice(body.as_bytes())))
            .await?;
        require_status(&response, |status| status == StatusCode::CREATED)
    }

    /// Makes up to `max_messages` messages temporarily invisible.
    pub async fn dequeue(
        &self,
        queue: &str,
        max_messages: u8,
        visibility_timeout_secs: u32,
    ) -> Result<Vec<DequeuedMessage>, ohno::AppError> {
        let mut url = self.endpoints.queue(&format!("{queue}/messages"));
        url.query_pairs_mut()
            .append_pair("numofmessages", &max_messages.to_string())
            .append_pair("visibilitytimeout", &visibility_timeout_secs.to_string());
        let response = self.transport.send(Method::GET, url, BTreeMap::new(), None).await?;
        require_status(&response, |status| status == StatusCode::OK)?;
        let body = response.into_body().into_bytes().await?.to_bytes();
        parse_queue_messages(core::str::from_utf8(&body)?)
    }

    /// Extends or shortens one dequeued message's visibility timeout.
    pub async fn update_visibility(
        &self,
        queue: &str,
        message_id: &str,
        pop_receipt: &str,
        visibility_timeout_secs: u32,
    ) -> Result<String, ohno::AppError> {
        let mut url = self.endpoints.queue(&format!("{queue}/messages/{message_id}"));
        url.query_pairs_mut()
            .append_pair("popreceipt", pop_receipt)
            .append_pair("visibilitytimeout", &visibility_timeout_secs.to_string());
        let response = self.transport.send(Method::PUT, url, BTreeMap::new(), None).await?;
        require_status(&response, |status| status == StatusCode::NO_CONTENT)?;
        response
            .headers()
            .get("x-ms-popreceipt")
            .and_then(|value| value.to_str().ok())
            .map(ToOwned::to_owned)
            .ok_or_else(|| app_err!("Queue update response is missing its renewed PopReceipt"))
    }

    /// Deletes one dequeued message, tolerating a stale receipt.
    pub async fn delete_message(&self, queue: &str, message_id: &str, pop_receipt: &str) -> Result<(), ohno::AppError> {
        let mut url = self.endpoints.queue(&format!("{queue}/messages/{message_id}"));
        url.query_pairs_mut().append_pair("popreceipt", pop_receipt);
        let response = self.transport.send(Method::DELETE, url, BTreeMap::new(), None).await?;
        require_status(&response, |status| {
            status == StatusCode::NO_CONTENT || status == StatusCode::NOT_FOUND
        })
    }
}

fn parse_queue_messages(xml: &str) -> Result<Vec<DequeuedMessage>, ohno::AppError> {
    let mut result = Vec::new();
    let mut current = None::<RawQueueMessage>;
    let mut field = None;
    for token in Tokenizer::from(xml) {
        let token = token.map_err(|cause| app_err!("invalid Queue response XML: {cause}"))?;
        match token {
            Token::ElementStart { local, .. } => {
                if local.as_str() == "QueueMessage" {
                    current = Some(RawQueueMessage::default());
                } else {
                    field = Some(local.as_str());
                }
            }
            Token::Text { text } => {
                let Some(message) = current.as_mut() else {
                    continue;
                };
                match field {
                    Some("MessageId") => text.as_str().clone_into(&mut message.message_id),
                    Some("PopReceipt") => text.as_str().clone_into(&mut message.pop_receipt),
                    Some("DequeueCount") => {
                        message.dequeue_count = text.as_str().parse()?;
                    }
                    Some("MessageText") => {
                        let bytes = base64::engine::general_purpose::STANDARD
                            .decode(text.as_str())
                            .map_err(|cause| app_err!("invalid Queue base64 message text: {cause}"))?;
                        message.message_text = String::from_utf8(bytes)?;
                    }
                    _ => {}
                }
            }
            Token::ElementEnd {
                end: xmlparser::ElementEnd::Close(_, local),
                ..
            } => {
                if local.as_str() == "QueueMessage"
                    && let Some(message) = current.take()
                {
                    result.push(message.finish()?);
                }
                field = None;
            }
            Token::ElementEnd {
                end: xmlparser::ElementEnd::Empty,
                ..
            } => field = None,
            _ => {}
        }
    }
    Ok(result)
}

#[derive(Default)]
struct RawQueueMessage {
    message_id: String,
    pop_receipt: String,
    dequeue_count: u32,
    message_text: String,
}

impl RawQueueMessage {
    fn finish(self) -> Result<DequeuedMessage, ohno::AppError> {
        if self.message_id.is_empty() || self.pop_receipt.is_empty() {
            return Err(app_err!("Queue response is missing message identity fields"));
        }
        Ok(DequeuedMessage {
            message_id: self.message_id,
            pop_receipt: self.pop_receipt,
            dequeue_count: self.dequeue_count,
            message_text: self.message_text,
        })
    }
}
