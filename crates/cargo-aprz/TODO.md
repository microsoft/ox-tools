# cargo-aprz TODO

## Remove the temporary `REFUSED_STREAM` retry safety net

`crates/cargo-aprz-lib/src/facts/collector.rs` currently retries HTTP/2
`REFUSED_STREAM` failures for the fetch and response-body read path because the
upstream fetch transport does not yet classify those failures as retryable.

Remove the client-side safety net once `microsoft/oxidizer` fixes `fetch_hyper`
to classify `h2::Reason::REFUSED_STREAM` as retryable and `ox-tools` upgrades
`fetch` to include that fix.
