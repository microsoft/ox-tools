// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::collections::HashMap;

use lsp_types::Uri;

/// An owning iterator over open documents.
///
/// Created by [`Documents::into_iter`].
#[derive(Debug)]
pub struct IntoIter(std::collections::hash_map::IntoIter<Uri, String>);

impl Iterator for IntoIter {
    type Item = (Uri, String);

    fn next(&mut self) -> Option<Self::Item> {
        self.0.next()
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.0.size_hint()
    }
}

impl ExactSizeIterator for IntoIter {}

/// A shared iterator over open documents.
///
/// Created by [`IntoIterator for &Documents`](Documents#impl-IntoIterator-for-%26Documents).
#[derive(Debug)]
pub struct Iter<'a>(std::collections::hash_map::Iter<'a, Uri, String>);

impl<'a> Iterator for Iter<'a> {
    type Item = (&'a Uri, &'a str);

    fn next(&mut self) -> Option<Self::Item> {
        self.0.next().map(|(uri, text)| (uri, text.as_str()))
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.0.size_hint()
    }
}

impl ExactSizeIterator for Iter<'_> {}

/// A mutable iterator over open documents.
///
/// Created by [`IntoIterator for &mut Documents`](Documents#impl-IntoIterator-for-%26mut+Documents).
#[derive(Debug)]
pub struct IterMut<'a>(std::collections::hash_map::IterMut<'a, Uri, String>);

impl<'a> Iterator for IterMut<'a> {
    type Item = (&'a Uri, &'a mut String);

    fn next(&mut self) -> Option<Self::Item> {
        self.0.next()
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.0.size_hint()
    }
}

impl ExactSizeIterator for IterMut<'_> {}

/// The documents the editor currently has open.
///
/// The editor's copy of a file is the one that matters: it is what the user is looking at, and it
/// differs from what is on disk for as long as they are typing. A server that reads from disk
/// reports diagnostics for text nobody can see.
///
/// # Example
///
/// ```
/// use core::str::FromStr as _;
///
/// use cargo_spellotron_lsp::Documents;
/// use lsp_types::Uri;
///
/// let uri = Uri::from_str("file:///src/lib.rs")?;
/// let mut documents: Documents = [(uri.clone(), "fn main() {}".to_owned())]
///     .into_iter()
///     .collect();
///
/// assert_eq!(documents.text(&uri), Some("fn main() {}"));
/// for (_, text) in &mut documents {
///     text.push('\n');
/// }
/// assert_eq!(
///     documents.into_iter().next(),
///     Some((uri, "fn main() {}\n".to_owned()))
/// );
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
#[derive(Debug, Default)]
pub struct Documents {
    open: HashMap<Uri, String>,
}

impl Documents {
    /// An empty set of documents.
    ///
    /// See the [`Documents` example](Documents#example).
    #[must_use]
    // #[gamma::skip(fn_value.default, tag = "equivalent", reason = "Documents::new already returns Self::default(); replacing that body with Default::default() constructs the identical empty HashMap with no intervening operations.")]
    pub fn new() -> Self {
        Self::default()
    }

    /// Records the contents of a newly opened document.
    ///
    /// See the [`Documents` example](Documents#example).
    pub fn open(&mut self, uri: Uri, text: String) {
        _ = self.open.insert(uri, text);
    }

    /// Replaces the contents of a document.
    ///
    /// Only whole-document updates are handled, which is why the server asks for them: incremental
    /// synchronization saves bytes on a wire that is a pipe to a process on the same machine, and
    /// costs a class of bug where the server's copy silently diverges from the editor's.
    ///
    /// See the [`Documents` example](Documents#example).
    pub fn update(&mut self, uri: Uri, text: String) {
        _ = self.open.insert(uri, text);
    }

    /// Forgets a document that has been closed.
    ///
    /// See the [`Documents` example](Documents#example).
    pub fn close(&mut self, uri: &Uri) {
        _ = self.open.remove(uri);
    }

    /// The contents of a document, if it is open.
    ///
    /// See the [`Documents` example](Documents#example).
    #[must_use]
    pub fn text(&self, uri: &Uri) -> Option<&str> {
        self.open.get(uri).map(String::as_str)
    }

    /// Every open document.
    ///
    /// See the [`Documents` example](Documents#example).
    pub fn iter(&self) -> impl Iterator<Item = (&Uri, &str)> {
        self.open.iter().map(|(uri, text)| (uri, text.as_str()))
    }

    /// Every open document, with mutable text.
    ///
    /// See the [`Documents` example](Documents#example).
    pub fn iter_mut(&mut self) -> impl Iterator<Item = (&Uri, &mut String)> {
        self.open.iter_mut()
    }

    /// How many documents are open.
    ///
    /// See the [`Documents` example](Documents#example).
    #[must_use]
    pub fn len(&self) -> usize {
        self.open.len()
    }

    /// Whether no documents are open.
    ///
    /// See the [`Documents` example](Documents#example).
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.open.is_empty()
    }
}

impl IntoIterator for Documents {
    type Item = (Uri, String);
    type IntoIter = IntoIter;

    fn into_iter(self) -> Self::IntoIter {
        IntoIter(self.open.into_iter())
    }
}

impl<'a> IntoIterator for &'a Documents {
    type Item = (&'a Uri, &'a str);
    type IntoIter = Iter<'a>;

    fn into_iter(self) -> Self::IntoIter {
        Iter(self.open.iter())
    }
}

impl<'a> IntoIterator for &'a mut Documents {
    type Item = (&'a Uri, &'a mut String);
    type IntoIter = IterMut<'a>;

    fn into_iter(self) -> Self::IntoIter {
        IterMut(self.open.iter_mut())
    }
}

impl FromIterator<(Uri, String)> for Documents {
    fn from_iter<T: IntoIterator<Item = (Uri, String)>>(iter: T) -> Self {
        Self {
            open: HashMap::from_iter(iter),
        }
    }
}

impl Extend<(Uri, String)> for Documents {
    fn extend<T: IntoIterator<Item = (Uri, String)>>(&mut self, iter: T) {
        self.open.extend(iter);
    }
}
