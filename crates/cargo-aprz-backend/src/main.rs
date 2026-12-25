// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use clap::Parser;

#[global_allocator]
static GLOBAL_ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

fn main() -> Result<(), ohno::AppError> {
    cargo_aprz_backend::init_telemetry();
    let cli = cargo_aprz_backend::Cli::parse();
    cargo_aprz_backend::run(&cli.command)
}
