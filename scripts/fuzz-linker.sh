#!/bin/sh
# Copyright (c) Microsoft Corporation.
# Licensed under the MIT License.

set -eu

# Use the active Rust toolchain's LLD through the system compiler driver.
libdir=$(rustc --print target-libdir)
exec cc -B"$libdir/../bin/gcc-ld" -fuse-ld=lld "$@"
