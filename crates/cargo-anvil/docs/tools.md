# Tools and configuration

The [check catalog](design/checks.md) lists the tools in each pull-request and
scheduled group and explains what each check validates. The
[local setup guide](design/local.md#setup-and-version-policy) explains how to
install the tools for one check, a group, or the full catalog.

| To configure | Edit | Reference |
|---|---|---|
| Rust formatting | `rustfmt.toml` | [rustfmt options](https://github.com/rust-lang/rustfmt/blob/master/Configurations.md) |
| Rust and Clippy lint levels | `Cargo.toml` | [Cargo lint tables](https://github.com/rust-lang/cargo/blob/master/doc/book/src/reference/manifest.md#the-lints-section) |
| Dependency licenses | `deny.toml` | [cargo-deny license settings](https://github.com/EmbarkStudios/cargo-deny/blob/main/docs/src/checks/licenses/cfg.md) |
