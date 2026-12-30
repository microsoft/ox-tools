// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};

use cargo_aprz_backend::{Cli, Command};
use clap::Parser;

#[test]
fn parses_all_runtime_roles_with_shared_storage_flags() {
    let commands = [
        (["cargo-aprz-backend", "serve-api", "--storage-account", "dev"], "api"),
        (["cargo-aprz-backend", "run-worker", "--storage-account", "dev"], "worker"),
        (["cargo-aprz-backend", "run-ingest", "--storage-account", "dev"], "ingest"),
        (["cargo-aprz-backend", "run-refresh-sweep", "--storage-account", "dev"], "refresh"),
    ];

    for (arguments, expected) in commands {
        let cli = Cli::try_parse_from(arguments).expect("role and required storage options parse");
        assert!(
            matches!(
                (&cli.command, expected),
                (Command::ServeApi(_), "api")
                    | (Command::RunWorker(_), "worker")
                    | (Command::RunIngest(_), "ingest")
                    | (Command::RunRefreshSweep(_), "refresh")
            ),
            "unexpected role"
        );
    }
}

#[test]
fn parses_role_specific_options() {
    let cli = Cli::try_parse_from([
        "cargo-aprz-backend",
        "serve-api",
        "--storage-account",
        "dev",
        "--listen",
        "127.0.0.1:9000",
    ])
    .expect("serve-api options parse");
    let Command::ServeApi(options) = cli.command else {
        panic!("serve-api selected");
    };
    assert_eq!(options.listen, SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 9000));

    let cli = Cli::try_parse_from([
        "cargo-aprz-backend",
        "run-ingest",
        "--storage-account",
        "dev",
        "--filter-crates",
        "cargo-",
        "--filter-crates",
        "aprz",
    ])
    .expect("ingest filters parse");
    let Command::RunIngest(options) = cli.command else {
        panic!("run-ingest selected");
    };
    assert_eq!(options.filter_crates, ["cargo-", "aprz"]);
}

#[test]
fn accepts_optional_storage_options_for_custom_endpoints() {
    let cli = Cli::try_parse_from([
        "cargo-aprz-backend",
        "run-worker",
        "--storage-account",
        "devstoreaccount1",
        "--storage-container",
        "aprz-test",
        "--storage-endpoint",
        "http://127.0.0.1:10000/devstoreaccount1",
        "--storage-key",
        "development-key",
    ])
    .expect("global storage flags remain available after a subcommand");

    let Command::RunWorker(options) = cli.command else {
        panic!("run-worker selected");
    };
    assert_eq!(options.storage.storage_container, "aprz-test");
    assert_eq!(
        options.storage.storage_endpoint.as_ref().map(url::Url::as_str),
        Some("http://127.0.0.1:10000/devstoreaccount1")
    );
}

#[test]
fn accepts_independent_custom_service_endpoints() {
    let cli = Cli::try_parse_from([
        "cargo-aprz-backend",
        "run-worker",
        "--storage-account",
        "devstoreaccount1",
        "--storage-blob-endpoint",
        "http://127.0.0.1:10000/devstoreaccount1",
        "--storage-table-endpoint",
        "http://127.0.0.1:10002/devstoreaccount1",
        "--storage-queue-endpoint",
        "http://127.0.0.1:10001/devstoreaccount1",
    ])
    .expect("independent service endpoints parse");

    let Command::RunWorker(options) = cli.command else {
        panic!("run-worker selected");
    };
    assert_eq!(options.storage.storage_blob_endpoint.as_ref().and_then(url::Url::port), Some(10000));
    assert_eq!(
        options.storage.storage_table_endpoint.as_ref().and_then(url::Url::port),
        Some(10002)
    );
    assert_eq!(
        options.storage.storage_queue_endpoint.as_ref().and_then(url::Url::port),
        Some(10001)
    );
}

#[test]
fn parses_global_telemetry_configuration_after_the_subcommand() {
    let cli = Cli::try_parse_from([
        "cargo-aprz-backend",
        "run-worker",
        "--storage-account",
        "dev",
        "--environment",
        "staging",
        "--otlp-logs-endpoint",
        "https://collector.example.test/v1/logs",
    ])
    .expect("telemetry flags parse globally");

    assert_eq!(cli.environment, "staging");
    assert_eq!(
        cli.otlp_logs_endpoint.as_ref().map(url::Url::as_str),
        Some("https://collector.example.test/v1/logs")
    );
}

#[test]
fn rejects_empty_shared_values_and_non_http_endpoints() {
    for arguments in [
        vec!["cargo-aprz-backend", "--storage-account", " ", "serve-api"],
        vec![
            "cargo-aprz-backend",
            "serve-api",
            "--storage-account",
            "dev",
            "--storage-container",
            "",
        ],
        vec![
            "cargo-aprz-backend",
            "serve-api",
            "--storage-account",
            "dev",
            "--storage-endpoint",
            "file:///storage",
        ],
    ] {
        _ = Cli::try_parse_from(arguments).unwrap_err();
    }
}

#[test]
fn rejects_missing_storage_account() {
    _ = Cli::try_parse_from(["cargo-aprz-backend", "serve-api"]).unwrap_err();
}
