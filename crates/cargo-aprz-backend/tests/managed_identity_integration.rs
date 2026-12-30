// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::ffi::{OsStr, OsString};

use cargo_aprz_backend::storage::{EntraTokenProvider, TokenProvider};
use wiremock::matchers::{header, method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

#[test]
#[cfg_attr(miri, ignore = "Wiremock network integration is unsupported by Miri")]
fn identity_endpoint_receives_configured_client_id() {
    const CLIENT_ID: &str = "client ID/value+";

    let _environment = EnvironmentGuard::with_values([
        ("AZURE_CLIENT_ID", OsStr::new(CLIENT_ID)),
        ("IDENTITY_ENDPOINT", OsStr::new("")),
        ("IDENTITY_HEADER", OsStr::new("identity-secret")),
    ]);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("Tokio runtime");

    runtime.block_on(async {
        let server = MockServer::start().await;
        let endpoint = format!("{}/identity/token", server.uri());
        EnvironmentGuard::set_value("IDENTITY_ENDPOINT", OsStr::new(&endpoint));
        Mock::given(method("GET"))
            .and(path("/identity/token"))
            .and(header("X-IDENTITY-HEADER", "identity-secret"))
            .and(query_param("client_id", CLIENT_ID))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "access_token": "storage-token",
                "expires_on": "4102444800",
                "token_type": "Bearer",
                "resource": "https://storage.azure.com/"
            })))
            .expect(1)
            .mount(&server)
            .await;

        let token = EntraTokenProvider::new().token().await.expect("token acquisition");

        assert_eq!(token, "storage-token");
        let requests = server.received_requests().await.expect("request log");
        let request = requests.first().expect("managed identity request");
        assert_eq!(
            request
                .url
                .query_pairs()
                .find_map(|(name, value)| (name == "client_id").then_some(value)),
            Some(CLIENT_ID.into())
        );
    });
}

/// Restores process environment values after an isolated integration test.
struct EnvironmentGuard {
    original: Vec<(&'static str, Option<OsString>)>,
}

impl EnvironmentGuard {
    /// Applies test values before the Tokio runtime starts.
    fn with_values<const N: usize>(values: [(&'static str, &OsStr); N]) -> Self {
        let original = values.iter().map(|(name, _)| (*name, std::env::var_os(name))).collect();
        for (name, value) in values {
            // This integration-test binary contains one test and changes the
            // environment before creating any Tokio worker threads.
            // SAFETY: no thread exists that can access the environment yet.
            unsafe { std::env::set_var(name, value) };
        }
        Self { original }
    }

    /// Replaces one test value before the provider reads the environment.
    fn set_value(name: &'static str, value: &OsStr) {
        // SAFETY: the current-thread runtime has not scheduled any task that
        // reads this environment value while the test replaces it.
        unsafe { std::env::set_var(name, value) };
    }
}

impl Drop for EnvironmentGuard {
    fn drop(&mut self) {
        for (name, value) in &self.original {
            match value {
                Some(value) => {
                    // The test runtime has completed and no task reads this
                    // environment value while the original state is restored.
                    // SAFETY: the runtime has been dropped, so no concurrent
                    // task can observe environment access.
                    unsafe { std::env::set_var(name, value) };
                }
                None => {
                    // The test runtime has completed and no task reads this
                    // environment value while the original state is restored.
                    // SAFETY: the runtime has been dropped, so no concurrent
                    // task can observe environment access.
                    unsafe { std::env::remove_var(name) };
                }
            }
        }
    }
}
