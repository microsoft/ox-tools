// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use core::fmt::{self, Display, Formatter};

use camino::Utf8PathBuf;

/// Where a setting's value came from.
///
/// Carried alongside every resolved setting so that `spellotron config explain` can answer the
/// question every layered configuration system eventually gets asked, and which most cannot
/// answer: *why is this the value?* A user who has to bisect their own configuration files to find
/// out which one won has been failed by the tool, not by their files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    /// Nothing set it; this is what the tool ships with.
    Default,

    /// The user's own configuration, applying to every project they work on.
    User(Utf8PathBuf),

    /// A `spellotron` metadata table in a Cargo manifest.
    ///
    /// Below the project's own file, because a project that has both has gone to the trouble of
    /// writing the dedicated one and means it.
    Manifest(Utf8PathBuf),

    /// The project's configuration, checked in alongside the code.
    Project(Utf8PathBuf),

    /// An override block, selected by the path being checked.
    Override {
        /// The file the override block was written in.
        file: Utf8PathBuf,

        /// The glob that selected it, quoted so the reader can find it in that file.
        selector: String,
    },

    /// A command line argument, which beats everything written down.
    CommandLine,
}

impl Source {
    /// How firmly this source's opinion is held, with higher beating lower.
    ///
    /// Precedence is a total order over sources rather than a rule per setting, which is what
    /// makes it explainable: there is one sentence to learn — *the more specific and the more
    /// immediate wins* — instead of one per key.
    #[must_use]
    pub const fn rank(&self) -> u8 {
        match *self {
            Self::Default => 0,
            Self::User(_) => 1,
            Self::Manifest(_) => 2,
            Self::Project(_) => 3,
            Self::Override { .. } => 4,
            Self::CommandLine => 5,
        }
    }

    /// The directory a relative path written in this layer is resolved against.
    ///
    /// A word list named in a project's configuration belongs to that project, and a word list
    /// named in the user's configuration belongs to the user, so the two cannot share a base. The
    /// command line has none, because a path typed at a shell means what the shell means by it,
    /// and the caller resolves it against the working directory instead.
    #[must_use]
    pub fn directory(&self) -> Option<Utf8PathBuf> {
        let file = match *self {
            Self::User(ref path) | Self::Manifest(ref path) | Self::Project(ref path) => path,
            Self::Override { ref file, .. } => file,
            Self::Default | Self::CommandLine => return None,
        };

        // A file named without a directory sits in the working directory, and joining onto an
        // empty path would produce an absolute one.
        Some(match file.parent() {
            Some(parent) if !parent.as_str().is_empty() => parent.to_owned(),
            _ => Utf8PathBuf::from("."),
        })
    }
}

impl Display for Source {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match *self {
            Self::Default => f.write_str("built-in default"),
            Self::User(ref path) => write!(f, "user configuration ({path})"),
            Self::Manifest(ref path) => write!(f, "Cargo manifest ({path})"),
            Self::Project(ref path) => write!(f, "project configuration ({path})"),
            Self::Override { ref file, ref selector } => {
                write!(f, "override for `{selector}` ({file})")
            }
            Self::CommandLine => f.write_str("command line"),
        }
    }
}

#[cfg(test)]
mod tests {
    use camino::Utf8PathBuf;

    use super::Source;

    #[test]
    fn generated_traits_and_path_behavior_cover_every_source_shape() {
        let sources = [
            Source::Default,
            Source::User(Utf8PathBuf::from("user.toml")),
            Source::Manifest(Utf8PathBuf::from("Cargo.toml")),
            Source::Project(Utf8PathBuf::from("config/project.toml")),
            Source::Override {
                file: Utf8PathBuf::from("config/project.toml"),
                selector: String::from("src/**"),
            },
            Source::CommandLine,
        ];

        for source in sources {
            assert_eq!(source, source.clone());
            assert_ne!(format!("{source:?}").len(), 0);
            assert_ne!(source.to_string().len(), 0);
            let _directory = source.directory();
        }
    }
}
