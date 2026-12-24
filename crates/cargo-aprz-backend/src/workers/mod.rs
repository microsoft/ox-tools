// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Queue worker providers and dispatch role.

pub mod dispatcher;
pub mod providers;
pub(crate) mod refresh_sweep;

pub use dispatcher::{Dispatcher, ProcessReport, run};
