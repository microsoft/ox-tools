// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Public API role startup.

mod origin;

use std::time::Duration;

use axum::serve;
use observed::enrichment::EnrichFutureExt;
pub use origin::{CatalogReload, api_router, api_router_with_afd_id, api_router_with_clock, api_router_with_reload};
use origin::{api_router_lazy, normalized_afd_id};
use tokio::net::TcpListener;

use crate::config::ServeApiOptions;
use crate::storage::fact_store_from_options;
use crate::telemetry::{Operation, emit_operation, sink};

// Retries quickly recover from brief startup outages without producing an aggressive retry loop.
const INITIALIZATION_RETRY_DELAYS: [Duration; 3] = [Duration::from_secs(5), Duration::from_secs(15), Duration::from_secs(30)];
/// Ten minutes balances Catalog freshness against repeated Storage manifest reads.
const CATALOG_REFRESH_INTERVAL: Duration = Duration::from_secs(600);

/// Runs the public Axum Origin until a shutdown signal arrives.
pub(crate) async fn run(options: &ServeApiOptions) -> Result<(), ohno::AppError> {
    let store = fact_store_from_options(&options.storage)?;
    let listener = TcpListener::bind(options.listen).await?;
    _ = listener.local_addr()?;
    emit_operation(
        &sink(),
        Operation {
            operation: "serve-api listening",
            outcome: "started",
            ..Operation::default()
        },
        false,
    );
    let (router, reload) = api_router_lazy(store, normalized_afd_id(options.afd_id.as_deref()));
    // Liveness must become reachable while the initial Catalog index is still loading.
    let transfer = sink().transfer_context();
    tokio::spawn(
        async move {
            let mut delay_index = 0;
            while let Err(error) = reload.initialize().await {
                let delay = INITIALIZATION_RETRY_DELAYS[delay_index];
                let message = error.to_string();
                emit_operation(
                    &sink(),
                    Operation {
                        operation: "initial catalog initialization",
                        outcome: "deferred",
                        error_kind: Some("catalog"),
                        error: Some(&message),
                        retry_after_secs: Some(delay.as_secs()),
                        ..Operation::default()
                    },
                    true,
                );
                tokio::time::sleep(delay).await;
                delay_index = delay_index.saturating_add(1).min(INITIALIZATION_RETRY_DELAYS.len() - 1);
            }
            emit_operation(
                &sink(),
                Operation {
                    operation: "initial catalog loaded",
                    outcome: "completed",
                    ..Operation::default()
                },
                false,
            );
            let mut interval = tokio::time::interval(CATALOG_REFRESH_INTERVAL);
            _ = interval.tick().await;
            loop {
                _ = interval.tick().await;
                reload.refresh_if_changed().await;
            }
        }
        .attach(transfer),
    );
    serve(listener, router).with_graceful_shutdown(shutdown()).await?;
    Ok(())
}

async fn shutdown() {
    let ctrl_c = async {
        tokio::signal::ctrl_c().await.expect("Ctrl-C signal listener starts");
    };
    #[cfg(unix)]
    {
        let terminate = async {
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                .expect("SIGTERM signal listener starts")
                .recv()
                .await;
        };
        tokio::select! {
            () = ctrl_c => {}
            () = terminate => {}
        }
    }
    #[cfg(not(unix))]
    ctrl_c.await;
}
