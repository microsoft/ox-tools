# cargo-aprz-lib design

`cargo-aprz-lib` is the internal implementation library for the
[`cargo-aprz` command-line tool](../../../cargo-aprz/docs/design.md). It owns
command dispatch, the HTTP backend client, local hosting aggregation, metric
normalization, CEL policy evaluation, and report generation.

The crate does not define an independent product contract or a stable public
library API. The canonical user-visible design begins at
[`crates/cargo-aprz/docs/design.md`](../../../cargo-aprz/docs/design.md), and
the implementation is described in
[`crates/cargo-aprz/docs/implementation.md`](../../../cargo-aprz/docs/implementation.md).
