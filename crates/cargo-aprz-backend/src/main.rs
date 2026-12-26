// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use clap::Parser;

#[global_allocator]
static GLOBAL_ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

fn main() -> Result<(), ohno::AppError> {
    let cli = cargo_aprz_backend::Cli::parse();
    cargo_aprz_backend::init_role_telemetry(&cli);
    cargo_aprz_backend::run(&cli.command)
}
