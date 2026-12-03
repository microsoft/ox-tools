// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use zed_extension_api::settings::LspSettings;
use zed_extension_api::{Command, Extension, LanguageServerId, Result, Worktree, register_extension};

struct SpellotronExtension;

fn resolve_binary(configured: Option<String>, find_on_path: impl FnOnce() -> Option<String>) -> Result<String> {
    configured.or_else(find_on_path).ok_or_else(|| {
        "spellotron is not on the PATH. Install it with `cargo binstall cargo-spellotron`, \
         `brew install spellotron`, or from the releases page, or name the binary under \
         `lsp.spellotron.binary.path` in the Zed settings."
            .to_string()
    })
}

impl Extension for SpellotronExtension {
    fn new() -> Self {
        Self
    }

    fn language_server_command(&mut self, language_server_id: &LanguageServerId, worktree: &Worktree) -> Result<Command> {
        let settings = LspSettings::for_worktree(language_server_id.as_ref(), worktree).ok();
        let configured = settings.and_then(|settings| settings.binary).and_then(|binary| binary.path);

        let command = resolve_binary(configured, || worktree.which("spellotron"))?;

        Ok(Command {
            command,
            args: vec!["lsp".to_string()],
            env: worktree.shell_env(),
        })
    }
}

register_extension!(SpellotronExtension);

#[cfg(test)]
mod tests {
    use super::resolve_binary;

    #[test]
    fn configured_binary_wins_without_searching_the_path() {
        let command = resolve_binary(Some(String::from("/configured/spellotron")), || {
            panic!("PATH must not be searched when the binary is configured")
        })
        .expect("the configured binary");

        assert_eq!(command, "/configured/spellotron");
    }

    #[test]
    fn path_binary_is_used_without_a_configuration() {
        let command = resolve_binary(None, || Some(String::from("/path/spellotron"))).expect("the PATH binary");

        assert_eq!(command, "/path/spellotron");
    }

    #[test]
    fn a_missing_binary_explains_both_resolution_options() {
        let error = resolve_binary(None, || None).expect_err("no binary is available");

        assert!(error.contains("PATH"), "{error}");
        assert!(error.contains("lsp.spellotron.binary.path"), "{error}");
    }
}
