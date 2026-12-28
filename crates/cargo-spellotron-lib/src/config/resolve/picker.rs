// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::collections::BTreeMap;

use camino::{Utf8Path, Utf8PathBuf};

use super::explanation::Explanation;
use super::layers::EffectiveLayer;
use crate::Error;
use crate::config::raw::RawConfig;
use crate::config::render;
use crate::config::source::Source;
use crate::project_root::ProjectRoot;

/// How a resolved value is written back out, for `config explain`.
pub(super) trait Explain {
    /// The value as it would appear in a configuration file.
    fn render(&self) -> String;
}

impl Explain for bool {
    fn render(&self) -> String {
        self.to_string()
    }
}

impl Explain for usize {
    fn render(&self) -> String {
        self.to_string()
    }
}

impl Explain for String {
    fn render(&self) -> String {
        render::string(self)
    }
}

impl Explain for Vec<String> {
    fn render(&self) -> String {
        render::strings(self.iter().map(String::as_str))
    }
}

impl Explain for BTreeMap<String, String> {
    fn render(&self) -> String {
        render::string_map(self.iter().map(|(key, value)| (key.as_str(), value.as_str())))
    }
}

impl Explain for BTreeMap<String, Vec<String>> {
    fn render(&self) -> String {
        render::string_array_map(self.iter().map(|(key, values)| (key.as_str(), values.as_slice())))
    }
}

impl Explain for Vec<Utf8PathBuf> {
    fn render(&self) -> String {
        render::strings(self.iter().map(|path| path.as_str()))
    }
}

/// Resolves settings one at a time, keeping a record of who won each.
pub(super) struct Picker<'a> {
    layers: &'a [&'a EffectiveLayer],
    explanations: Option<Vec<Explanation>>,
    root: Option<&'a ProjectRoot>,
}

impl<'a> Picker<'a> {
    /// Creates a picker over `layers`, lowest first.
    pub(super) const fn new(layers: &'a [&'a EffectiveLayer], explain: bool, root: Option<&'a ProjectRoot>) -> Self {
        Self {
            layers,
            explanations: if explain { Some(Vec::new()) } else { None },
            root,
        }
    }

    /// Takes the value from the highest layer that sets it, or `default` if none does.
    pub(super) fn pick<T: Explain>(&mut self, key: &'static str, default: T, get: impl Fn(&RawConfig) -> Option<T>) -> T {
        let found = self
            .layers
            .iter()
            .rev()
            .find_map(|layer| get(&layer.raw).map(|value| (value, layer.source.clone())));

        let (value, source) = found.unwrap_or((default, Source::Default));

        if let Some(explanations) = &mut self.explanations {
            explanations.push(Explanation {
                key,
                value: value.render(),
                source,
            });
        }

        value
    }

    /// Concatenates the value from every layer that sets it.
    pub(super) fn accumulate<T, I>(&mut self, key: &'static str, get: impl Fn(&RawConfig) -> Option<T>) -> T
    where
        T: Explain + Default + Extend<I> + IntoIterator<Item = I>,
    {
        let mut combined = T::default();
        let mut source = Source::Default;

        for layer in self.layers {
            if let Some(value) = get(&layer.raw) {
                combined.extend(value);
                source = layer.source.clone();
            }
        }

        if let Some(explanations) = &mut self.explanations {
            explanations.push(Explanation {
                key,
                value: combined.render(),
                source,
            });
        }

        combined
    }

    /// Merges the tables from every layer that sets one, a higher layer replacing an entry a lower
    /// one made for the same key.
    ///
    /// Merging rather than replacing, for the reason the list settings accumulate: a project that
    /// replaces a word should not thereby discard the replacements the user configured everywhere they work.
    pub(super) fn accumulate_map<V>(
        &mut self,
        key: &'static str,
        get: impl Fn(&RawConfig) -> Option<BTreeMap<String, V>>,
    ) -> BTreeMap<String, V>
    where
        BTreeMap<String, V>: Explain,
    {
        let mut combined = BTreeMap::new();
        let mut source = Source::Default;

        for layer in self.layers {
            if let Some(value) = get(&layer.raw) {
                combined.extend(value);
                source = layer.source.clone();
            }
        }

        if let Some(explanations) = &mut self.explanations {
            explanations.push(Explanation {
                key,
                value: combined.render(),
                source,
            });
        }

        combined
    }

    /// Concatenates the path lists from every layer that sets one, each resolved against the file
    /// it was written in.
    ///
    /// A relative path in a configuration file is a statement about that file's directory, not
    /// about wherever the tool happened to be run from. Resolving here rather than at the end is
    /// what lets a user's configuration and a project's configuration each name a word list of
    /// their own and have both be found.
    pub(super) fn accumulate_paths(
        &mut self,
        key: &'static str,
        get: impl Fn(&RawConfig) -> Option<Vec<Utf8PathBuf>>,
    ) -> Result<Vec<Utf8PathBuf>, Error> {
        self.accumulate_confined_paths(key, get, |_root, _path| Ok(()))
    }

    /// [`Self::accumulate_paths`], additionally handing each path a project layer supplied to
    /// `confine`, for a setting whose files are found beneath the path rather than at it.
    pub(super) fn accumulate_confined_paths(
        &mut self,
        key: &'static str,
        get: impl Fn(&RawConfig) -> Option<Vec<Utf8PathBuf>>,
        confine: impl Fn(&ProjectRoot, &Utf8Path) -> Result<(), Error>,
    ) -> Result<Vec<Utf8PathBuf>, Error> {
        let mut combined: Vec<Utf8PathBuf> = Vec::new();
        let mut source = Source::Default;

        for layer in self.layers {
            if let Some(value) = get(&layer.raw) {
                let base = layer.source.directory();

                for path in value {
                    let resolved = match (self.root, layer.project_confined, base.as_deref()) {
                        (Some(root), true, Some(base)) => {
                            let resolved = root.resolve(key, &path, base)?;
                            confine(root, &resolved)?;
                            resolved
                        }
                        (_, _, Some(base))
                            if
                            // #[gamma::skip(match_guard.always_true, tag = "equivalent", reason = "Joining an absolute path replaces the base on every platform, so base.join(path) equals path whenever the guard is false.")]
                            path.is_relative() =>
                        {
                            base.join(path)
                        }
                        _ => path,
                    };
                    combined.push(resolved);
                }

                source = layer.source.clone();
            }
        }

        if let Some(explanations) = &mut self.explanations {
            explanations.push(Explanation {
                key,
                value: combined.render(),
                source,
            });
        }

        Ok(combined)
    }

    /// The record of every setting resolved, in the order it was asked for.
    pub(super) fn finish(self) -> Vec<Explanation> {
        self.explanations.unwrap_or_default()
    }

    /// Concatenates the lists from every layer that sets one, returning them with the winning
    /// source but without rendering anything.
    ///
    /// Used by settings whose resolved form is not a value the [`Explain`] trait can render on its
    /// own — a compiled view — so the caller renders and records the explanation itself with
    /// [`Picker::note`].
    pub(super) fn gather<T: Clone>(&self, get: impl Fn(&RawConfig) -> Option<Vec<T>>) -> (Vec<T>, Source) {
        let mut combined = Vec::new();
        let mut source = Source::Default;

        for layer in self.layers {
            if let Some(value) = get(&layer.raw) {
                combined.extend(value);
                source = layer.source.clone();
            }
        }

        (combined, source)
    }

    /// Records one already-rendered setting so `config explain` can show it.
    pub(super) fn note(&mut self, key: &'static str, value: String, source: Source) {
        if let Some(explanations) = &mut self.explanations {
            explanations.push(Explanation { key, value, source });
        }
    }
}

#[cfg(test)]
mod service_regressions {
    use super::*;

    #[test]
    fn gathered_values_retain_the_highest_contributing_source() {
        let layers = [
            &EffectiveLayer {
                source: Source::Default,
                raw: toml::from_str("[vocabulary]\nwords = ['first']").unwrap(),
                project_confined: false,
            },
            &EffectiveLayer {
                source: Source::CommandLine,
                raw: toml::from_str("[vocabulary]\nwords = ['last']").unwrap(),
                project_confined: false,
            },
        ];
        let picker = Picker::new(&layers, true, None);
        let (words, source) = picker.gather(|raw| raw.vocabulary.as_ref()?.words.clone());
        assert_eq!(words, ["first", "last"]);
        assert_eq!(source, Source::CommandLine);
    }
}
