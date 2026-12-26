// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::collections::BTreeMap;

use fetch::{Method, StatusCode};
use percent_encoding::{AsciiSet, CONTROLS, utf8_percent_encode};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use url::Url;

use crate::storage::auth::{StorageAuth, StorageService};
use crate::storage::endpoints::StorageEndpoints;
use crate::storage::transport::{StorageTransport, require_status};

const ACCEPT_JSON: &str = "application/json;odata=minimalmetadata";
const DATA_SERVICE_VERSION: &str = "3.0";
const TABLE_VERSION: &str = "2020-10-02";
const TABLE_FRAGMENT: &AsciiSet = &CONTROLS
    .add(b' ')
    .add(b'"')
    .add(b'#')
    .add(b'%')
    .add(b'\'')
    .add(b'/')
    .add(b'?')
    .add(b'\\');

/// Result of creating a Table entity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntityInsert {
    /// The service inserted the absent entity.
    Created,
    /// An entity with the same keys already exists.
    Conflict,
}

/// Result of conditionally replacing a Table entity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntityReplace {
    /// The service accepted the matching `ETag`.
    Replaced,
    /// Another writer changed the entity after it was read.
    PreconditionFailed,
}

/// Direct Table service adapter.
#[derive(Clone, Debug)]
pub struct TableClient {
    transport: StorageTransport,
    endpoints: StorageEndpoints,
}

impl TableClient {
    /// Creates a Table adapter for one validated storage configuration.
    #[must_use]
    pub fn new(endpoints: StorageEndpoints, auth: StorageAuth) -> Self {
        Self {
            transport: StorageTransport::new(auth, endpoints.account().to_owned(), StorageService::Table),
            endpoints,
        }
    }

    /// Ensures that one Table exists.
    pub async fn ensure_table(&self, table: &str) -> Result<(), ohno::AppError> {
        let body = serde_json::to_vec(&serde_json::json!({ "TableName": table }))?;
        let response = self
            .send(Method::POST, self.endpoints.table("Tables"), table_headers(), body)
            .await?;
        require_status(&response, |status| status == StatusCode::CREATED || status == StatusCode::CONFLICT)
    }

    /// Deletes one Table, treating an absent table as already deleted.
    pub async fn delete_table(&self, table: &str) -> Result<(), ohno::AppError> {
        let response = self
            .send(
                Method::DELETE,
                self.endpoints.table(&format!("Tables('{table}')")),
                table_headers(),
                Vec::new(),
            )
            .await?;
        require_status(&response, |status| {
            status == StatusCode::NO_CONTENT || status == StatusCode::NOT_FOUND
        })
    }

    /// Reads one entity and its service-generated `ETag`.
    pub async fn get_entity<T>(&self, table: &str, partition_key: &str, row_key: &str) -> Result<Option<(T, String)>, ohno::AppError>
    where
        T: DeserializeOwned,
    {
        let url = self.entity_url(table, partition_key, row_key);
        let response = self.transport.send(Method::GET, url, table_headers(), None).await?;
        if response.status() == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        require_status(&response, |status| status == StatusCode::OK)?;
        let etag = response
            .headers()
            .get("etag")
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_owned();
        let bytes = response.into_body().into_bytes().await?.to_bytes();
        Ok(Some((serde_json::from_slice(&bytes)?, etag)))
    }

    /// Inserts one entity without replacing an existing row.
    pub async fn insert_entity<T>(&self, table: &str, entity: &T) -> Result<EntityInsert, ohno::AppError>
    where
        T: Serialize + Sync,
    {
        let body = serde_json::to_vec(entity)?;
        let mut headers = table_headers();
        headers.insert("if-none-match".to_owned(), "*".to_owned());
        let response = self.send(Method::POST, self.endpoints.table(table), headers, body).await?;
        if matches!(response.status(), StatusCode::CONFLICT | StatusCode::PRECONDITION_FAILED) {
            return Ok(EntityInsert::Conflict);
        }
        require_status(&response, |status| status == StatusCode::CREATED)?;
        Ok(EntityInsert::Created)
    }

    /// Replaces one entity only when its `ETag` still matches.
    pub async fn replace_entity<T>(
        &self,
        table: &str,
        partition_key: &str,
        row_key: &str,
        etag: &str,
        entity: &T,
    ) -> Result<EntityReplace, ohno::AppError>
    where
        T: Serialize + Sync,
    {
        let mut headers = table_headers();
        headers.insert("if-match".to_owned(), etag.to_owned());
        let body = serde_json::to_vec(entity)?;
        let response = self
            .send(Method::PUT, self.entity_url(table, partition_key, row_key), headers, body)
            .await?;
        if matches!(response.status(), StatusCode::CONFLICT | StatusCode::PRECONDITION_FAILED) {
            return Ok(EntityReplace::PreconditionFailed);
        }
        require_status(&response, |status| status == StatusCode::NO_CONTENT)?;
        Ok(EntityReplace::Replaced)
    }

    /// Inserts or replaces an entity regardless of the previous state.
    pub async fn upsert_entity<T>(&self, table: &str, partition_key: &str, row_key: &str, entity: &T) -> Result<(), ohno::AppError>
    where
        T: Serialize + Sync,
    {
        let body = serde_json::to_vec(entity)?;
        let response = self
            .send(Method::PUT, self.entity_url(table, partition_key, row_key), table_headers(), body)
            .await?;
        require_status(&response, |status| status == StatusCode::NO_CONTENT)
    }

    /// Merges supplied properties into an entity, preserving unspecified properties.
    pub async fn merge_entity<T>(&self, table: &str, partition_key: &str, row_key: &str, entity: &T) -> Result<(), ohno::AppError>
    where
        T: Serialize + Sync,
    {
        let body = serde_json::to_vec(entity)?;
        let mut headers = table_headers();
        headers.insert("if-match".to_owned(), "*".to_owned());
        let method = Method::from_bytes(b"MERGE")?;
        let response = self
            .send(method, self.entity_url(table, partition_key, row_key), headers, body)
            .await?;
        require_status(&response, |status| status == StatusCode::NO_CONTENT)
    }

    /// Deletes one entity, treating an absent entity as already deleted.
    pub async fn delete_entity(&self, table: &str, partition_key: &str, row_key: &str) -> Result<(), ohno::AppError> {
        let mut headers = table_headers();
        headers.insert("if-match".to_owned(), "*".to_owned());
        let response = self
            .transport
            .send(Method::DELETE, self.entity_url(table, partition_key, row_key), headers, None)
            .await?;
        require_status(&response, |status| {
            status == StatusCode::NO_CONTENT || status == StatusCode::NOT_FOUND
        })
    }

    /// Deletes one entity only when its `ETag` still matches.
    pub async fn delete_entity_if_match(&self, table: &str, partition_key: &str, row_key: &str, etag: &str) -> Result<(), ohno::AppError> {
        let mut headers = table_headers();
        headers.insert("if-match".to_owned(), etag.to_owned());
        let response = self
            .transport
            .send(Method::DELETE, self.entity_url(table, partition_key, row_key), headers, None)
            .await?;
        require_status(&response, |status| {
            status == StatusCode::NO_CONTENT || status == StatusCode::NOT_FOUND || status == StatusCode::PRECONDITION_FAILED
        })
    }

    /// Queries all pages of a Table and deserializes each entity.
    pub async fn query_entities<T>(&self, table: &str, filter: Option<&str>) -> Result<Vec<T>, ohno::AppError>
    where
        T: DeserializeOwned,
    {
        let mut all = Vec::new();
        let mut partition_token = None;
        let mut row_token = None;
        loop {
            let mut url = self.endpoints.table(table);
            {
                let mut query = url.query_pairs_mut();
                if let Some(filter) = filter {
                    query.append_pair("$filter", filter);
                }
                if let Some(token) = partition_token.as_deref() {
                    query.append_pair("NextPartitionKey", token);
                }
                if let Some(token) = row_token.as_deref() {
                    query.append_pair("NextRowKey", token);
                }
            }
            let response = self.transport.send(Method::GET, url, table_headers(), None).await?;
            require_status(&response, |status| status == StatusCode::OK)?;
            partition_token = header(&response, "x-ms-continuation-NextPartitionKey");
            row_token = header(&response, "x-ms-continuation-NextRowKey");
            let bytes = response.into_body().into_bytes().await?.to_bytes();
            let mut page: Value = serde_json::from_slice(&bytes)?;
            let values = page
                .as_object_mut()
                .and_then(|object| object.remove("value"))
                .and_then(|mut value| value.as_array_mut().map(core::mem::take))
                .unwrap_or_default();
            for value in values {
                all.push(serde_json::from_value(value)?);
            }
            if partition_token.is_none() && row_token.is_none() {
                return Ok(all);
            }
        }
    }

    fn entity_url(&self, table: &str, partition_key: &str, row_key: &str) -> Url {
        let partition_key = utf8_percent_encode(partition_key, TABLE_FRAGMENT);
        let row_key = utf8_percent_encode(row_key, TABLE_FRAGMENT);
        self.endpoints
            .table(&format!("{table}(PartitionKey='{partition_key}',RowKey='{row_key}')"))
    }

    async fn send(
        &self,
        method: Method,
        url: Url,
        headers: BTreeMap<String, String>,
        body: Vec<u8>,
    ) -> Result<fetch::HttpResponse, ohno::AppError> {
        self.transport.send(method, url, headers, Some(body.into())).await
    }
}

fn table_headers() -> BTreeMap<String, String> {
    BTreeMap::from([
        ("accept".to_owned(), ACCEPT_JSON.to_owned()),
        ("content-type".to_owned(), "application/json".to_owned()),
        ("dataserviceversion".to_owned(), DATA_SERVICE_VERSION.to_owned()),
        ("x-ms-version".to_owned(), TABLE_VERSION.to_owned()),
    ])
}

fn header(response: &fetch::HttpResponse, name: &str) -> Option<String> {
    response
        .headers()
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(ToOwned::to_owned)
}
