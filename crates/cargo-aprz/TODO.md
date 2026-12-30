# cargo-aprz TODO

## Remove the temporary HTTP/2 reset retry safety net

`crates/cargo-aprz-lib/src/facts/collector.rs` currently retries HTTP/2
`REFUSED_STREAM` and `GOAWAY(NO_ERROR)` or HTTP/2 connection reset failures as
a classification safety net inside the unified CLI retry loop because the
upstream fetch transport does not yet classify those failures as retryable.

Remove only that formatted-error safety net once `microsoft/oxidizer` fixes
`fetch_hyper` to classify those HTTP/2 failures as retryable and `ox-tools`
upgrades `fetch` to include that fix. Keep the unified CLI retry loop for
other recoverable transport and HTTP response failures.
