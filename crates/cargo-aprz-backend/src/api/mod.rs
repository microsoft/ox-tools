// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Public API role startup.

mod origin;

use axum::serve;
pub use origin::{CatalogReload, api_router, api_router_with_clock, api_router_with_reload};
use tokio::net::TcpListener;

use crate::config::ServeApiOptions;
use crate::storage::fact_store_from_options;

/// Runs the public Axum Origin until a shutdown signal arrives.
pub(crate) async fn run(options: &ServeApiOptions) -> Result<(), ohno::AppError> {
    let store = fact_store_from_options(&options.storage)?;
    let router = api_router(store).await?;
    let listener = TcpListener::bind(options.listen).await?;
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
