// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use core::fmt;
#[cfg(test)]
use core::sync::atomic::{AtomicUsize, Ordering};
use std::borrow::Cow;
use std::path::PathBuf;
use std::sync::{LazyLock, Mutex, PoisonError};
use std::time::SystemTime;
use std::{fs, io};

use camino::{Utf8Path, Utf8PathBuf};
use cargo_spellotron_engine::Dictionary;
use sha2::{Digest as _, Sha256};

use crate::{Error, IoOperation, install};

/// The pair of files a Hunspell dictionary is distributed as.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DictionaryFiles {
    /// The affix file, which holds the rules.
    pub aff: Utf8PathBuf,

    /// The dictionary file, which holds the stems.
    pub dic: Utf8PathBuf,
}

/// Where a loaded dictionary came from, in the order sources are consulted for one language.
///
/// The order is deliberate and is what makes a default run reproducible: a project's own explicit
/// paths first, the dictionary the binary carries next, and only then whatever the host happens to
/// have installed. A run that names nothing therefore reads exactly one dictionary — the embedded
/// one — and gets the same verdict on every machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Origin {
    /// A directory the project named through `dictionary.search-paths` or `--search-path`.
    Explicit,

    /// The dictionary that ships inside the binary.
    Embedded,

    /// A user or operating-system directory discovered automatically.
    Automatic,
}

/// One dictionary to load for a language, with where it came from.
#[derive(Debug, Clone)]
pub(crate) struct Source {
    origin: Origin,
    language: String,
    kind: SourceKind,
}

/// The contents of a [`Source`]: a pair of files, or the strings baked into the binary.
#[derive(Debug, Clone)]
enum SourceKind {
    /// A `.aff`/`.dic` pair on disk.
    Files(DictionaryFiles),

    /// The bundled pair, held as its embedded strings and parsed directly from them.
    Embedded {
        language: &'static str,
        aff: &'static str,
        dic: &'static str,
    },
}

impl Source {
    fn files(origin: Origin, language: &str, files: DictionaryFiles) -> Self {
        Self {
            origin,
            language: language.to_owned(),
            kind: SourceKind::Files(files),
        }
    }

    fn embedded(language: &'static str, aff: &'static str, dic: &'static str) -> Self {
        Self {
            origin: Origin::Embedded,
            language: language.to_owned(),
            kind: SourceKind::Embedded { language, aff, dic },
        }
    }

    /// Where this source came from.
    pub(crate) const fn origin(&self) -> Origin {
        self.origin
    }

    /// The files this source is loaded from, or `None` for the embedded dictionary.
    #[cfg(test)]
    pub(crate) const fn dictionary_files(&self) -> Option<&DictionaryFiles> {
        match &self.kind {
            SourceKind::Files(files) => Some(files),
            SourceKind::Embedded { .. } => None,
        }
    }

    /// A label for this source, as `spellotron dict` reports it.
    pub(crate) fn describe(&self) -> String {
        match &self.kind {
            SourceKind::Files(files) => format!("{} + {}", files.aff, files.dic),
            SourceKind::Embedded { .. } => String::from("bundled (embedded)"),
        }
    }
}

/// The directories dictionaries are discovered in automatically, in the order they are tried.
///
/// These are consulted only when `dictionary.use-system-dictionaries` is on. They hold data files
/// only — a `.aff` and a `.dic` are text — so reading them costs nothing in the way of a native
/// dependency.
#[must_use]
pub(crate) fn automatic_paths() -> Vec<Utf8PathBuf> {
    automatic_paths_from(dirs::data_dir(), dirs::home_dir())
}

fn automatic_paths_from(data_dir: Option<PathBuf>, home_dir: Option<PathBuf>) -> Vec<Utf8PathBuf> {
    let mut paths: Vec<Utf8PathBuf> = Vec::new();

    if let Some(data) = data_dir
        && let Ok(data) = Utf8PathBuf::from_path_buf(data)
    {
        paths.push(data.join("spellotron").join("dictionaries"));
    }

    for path in [
        "/usr/share/hunspell",
        "/usr/share/myspell",
        "/usr/share/myspell/dicts",
        "/usr/local/share/hunspell",
        "/Library/Spelling",
    ] {
        paths.push(Utf8PathBuf::from(path));
    }

    if let Some(home) = home_dir
        && let Ok(home) = Utf8PathBuf::from_path_buf(home)
    {
        paths.push(home.join("Library").join("Spelling"));
    }

    paths
}

/// The dictionaries that ship inside the binary, by language.
///
/// One language, because a spell checker that reports nothing until its user has found and
/// installed a Hunspell dictionary has failed at the only moment that matters, and because the
/// second language would double the size of a binary that most users need one of. Everything else
/// is installed the ordinary way and found through the search paths.
///
/// The files are SCOWL's, under the license kept beside them. They are parsed directly from these
/// strings — never written to disk and read back — so that an unconfigured run reads exactly the
/// dictionary the binary carries and nothing the host happens to hold.
const BUNDLED: &[(&str, &str, &str)] = &[(
    "en_US",
    include_str!("../dictionaries/en_US/en_US.aff"),
    include_str!("../dictionaries/en_US/en_US.dic"),
)];

/// Whether `language` is one the binary carries a dictionary for. For tests.
#[cfg(test)]
#[must_use]
pub(crate) fn is_bundled(language: &str) -> bool {
    BUNDLED.iter().any(|&(bundled, _aff, _dic)| bundled == language)
}

/// The embedded pair for `language`, if the binary carries one.
fn bundled_pair(language: &str) -> Option<(&'static str, &'static str, &'static str)> {
    BUNDLED
        .iter()
        .find(|&&(bundled, _aff, _dic)| bundled == language)
        .map(|&(bundled, aff, dic)| (bundled, aff, dic))
}

/// Every source to load for `language`, in the order they are consulted.
///
/// Explicit paths come first and are always consulted; the embedded dictionary next, when the
/// binary carries one and it is enabled; automatically discovered dictionaries last, and only when
/// system discovery is enabled. Every matching `.aff`/`.dic` pair in each directory contributes,
/// rather than only the first, so that deliberately installed dictionaries add to one another
/// rather than shadowing each other. Aliases that canonicalize to the same files are dropped here;
/// pairs with identical contents are dropped when they are read.
#[must_use]
pub(crate) fn collect_sources(language: &str, explicit: &[Utf8PathBuf], use_builtin_english: bool, use_system: bool) -> Vec<Source> {
    collect_sources_with_paths(language, explicit, use_builtin_english, use_system, automatic_paths)
}

fn collect_sources_with_paths(
    language: &str,
    explicit: &[Utf8PathBuf],
    use_builtin_english: bool,
    use_system: bool,
    automatic: impl FnOnce() -> Vec<Utf8PathBuf>,
) -> Vec<Source> {
    let mut sources: Vec<Source> = Vec::new();
    let mut seen: Vec<(Utf8PathBuf, Utf8PathBuf)> = Vec::new();

    for directory in explicit {
        if let Some(files) = pair_in(directory, language)
            && is_new_identity(&mut seen, &files)
        {
            sources.push(Source::files(Origin::Explicit, language, files));
        }
    }

    if use_builtin_english && let Some((bundled, aff, dic)) = bundled_pair(language) {
        sources.push(Source::embedded(bundled, aff, dic));
    }

    if use_system {
        for directory in automatic() {
            if let Some(files) = pair_in(&directory, language)
                && is_new_identity(&mut seen, &files)
            {
                sources.push(Source::files(Origin::Automatic, language, files));
            }
        }
    }

    sources
}

/// The `.aff`/`.dic` pair for `language` in `directory`, if both are present.
///
/// Checks for a spellotron generation manifest first, so that generation-managed installs are
/// read from the active generation directory. Falls back to direct `{language}.aff` /
/// `{language}.dic` files for system dictionaries and pre-generation installs.
fn pair_in(directory: &Utf8Path, language: &str) -> Option<DictionaryFiles> {
    if let Some((aff, dic)) = install::resolve_pair(directory, language) {
        return Some(DictionaryFiles { aff, dic });
    }

    None
}

/// The canonical identity of a pair, for spotting the same files reached by two paths.
///
/// Falls back to the written path when a file cannot be canonicalized, so a pair that has just
/// vanished is still compared by something rather than silently merged with another.
fn identity(files: &DictionaryFiles) -> (Utf8PathBuf, Utf8PathBuf) {
    let canonical = |path: &Utf8Path| path.canonicalize_utf8().unwrap_or_else(|_error| path.to_owned());

    (canonical(&files.aff), canonical(&files.dic))
}

/// Records `files` as seen, returning whether it was new.
fn is_new_identity(seen: &mut Vec<(Utf8PathBuf, Utf8PathBuf)>, files: &DictionaryFiles) -> bool {
    let identity = identity(files);
    if seen.contains(&identity) {
        return false;
    }
    seen.push(identity);

    true
}

/// The directories that were searched for `language`, for a not-found error.
pub(crate) fn searched_directories(explicit: &[Utf8PathBuf], use_system: bool) -> Vec<Utf8PathBuf> {
    let mut searched = explicit.to_vec();
    if use_system {
        searched.extend(automatic_paths());
    }

    searched
}

/// Finds the dictionary for `language` in `paths`. For tests.
#[cfg(test)]
pub(crate) fn locate(language: &str, paths: &[Utf8PathBuf]) -> Result<DictionaryFiles, Error> {
    for directory in paths {
        if let Some(files) = pair_in(directory, language) {
            return Ok(files);
        }
    }

    Err(Error::DictionaryNotFound {
        language: language.to_owned(),
        searched: paths.to_vec(),
    })
}

/// Loads a dictionary from disk. For tests, which pin down loading one pair at a time.
#[cfg(test)]
pub(crate) fn load(files: &DictionaryFiles) -> Result<Dictionary, Error> {
    let aff = read(&files.aff)?;
    let dic = read(&files.dic)?;

    Ok(Dictionary::new(&aff, &dic)?)
}

/// The synthetic path and digest the embedded dictionary is observed as, if `source` is embedded.
///
/// For the reference fingerprint computation, which rebuilds the observation stream by hand and
/// has no file to read for the bundled dictionary.
#[cfg(test)]
pub(crate) fn embedded_observation(source: &Source) -> Option<(Utf8PathBuf, [u8; 32])> {
    match &source.kind {
        SourceKind::Embedded { language, aff, dic } => Some((embedded_path(language), pair_digest(aff.as_bytes(), dic.as_bytes()))),
        SourceKind::Files(_) => None,
    }
}

/// How many distinct dictionary sets are remembered.
///
/// A run has one set for almost every project, and a handful at the very most: one per distinct
/// `dictionary.language` list across the configuration layers. The limit exists so that a
/// pathological configuration cannot grow the cache without bound, not because four is expected to
/// be reached.
const CACHE_LIMIT: usize = 4;

/// The dictionary sets parsed so far in this process, most recently parsed last.
///
/// `spellbook` 0.4.2 exposes only text-parsing constructors for a dictionary and no serialized
/// parsed form. This cache therefore stops at the safe public API boundary: parsed tables are
/// shared through `cargo_spellotron_engine::Dictionary` inside this process, and are never reconstructed
/// from private layouts or memory images.
static PARSED: LazyLock<Mutex<Cache>> = LazyLock::new(|| Mutex::new(Vec::new()));

/// The dictionary sets remembered, each with the state of the files it was parsed from.
type Cache = Vec<(CacheKey, Dictionary)>;
type DictionaryParser<'a> = dyn FnMut(&[LoadedPair]) -> Result<Dictionary, Error> + 'a;

/// One dictionary pair read for loading: its `.aff` and `.dic` text and the language that names it.
///
/// The language travels with the text so the parsed dictionary can label each source, which is
/// what lets a word list pin an ambiguous model word to one language.
#[derive(Debug, Clone)]
pub(crate) struct LoadedPair {
    aff: Cow<'static, str>,
    dic: Cow<'static, str>,
    language: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum CacheKey {
    Stamps(Vec<SourceStamp>),
    Contents([u8; 32]),
}

/// What a source was when it was read: enough to notice that it has since changed.
///
/// For a file, its path, length and modification time rather than a hash of the contents, because
/// the point is to avoid repeatedly parsing `en_US`, and hashing a megabyte to decide
/// whether to skip parsing it gives most of that back. The trade is the usual one every build tool
/// makes: an edit that preserves both the length and the timestamp is not noticed. The embedded
/// dictionary cannot change under a running process, so its identity is its language and lengths.
#[derive(Debug, Clone, PartialEq, Eq)]
enum SourceStamp {
    File(Utf8PathBuf, u64, SystemTime),
    Embedded(&'static str, usize, usize),
}

/// Loads every source into one dictionary, in order, reusing an earlier parse.
///
/// Building a checker is dear and a run builds one per distinct configuration, so a project with
/// override blocks parses the same `en_US` several times over. The parse is kept and cloned
/// instead, which costs well under a millisecond against the tens of milliseconds a parse costs.
///
/// # Errors
///
/// Fails if any file cannot be read or parsed, or if no source was given. A stale or unusable
/// cache is not an error: it is simply not used, and the dictionary is parsed as though nothing
/// had been remembered.
pub(crate) fn load_all(sources: &[Source]) -> Result<Dictionary, Error> {
    load_all_cached_in(&PARSED, sources, &mut parse_all)
}

fn load_all_cached_in(parsed: &Mutex<Cache>, sources: &[Source], parse: &mut DictionaryParser<'_>) -> Result<Dictionary, Error> {
    if sources.is_empty() {
        return Err(empty_dictionary_error());
    }

    let stamps = stamps(sources);

    if let Some(stamps) = &stamps
        && let Some(cached) = remembered_in(parsed, &CacheKey::Stamps(stamps.clone()))
    {
        return Ok(cached);
    }

    let texts = read_sources(sources, &mut |_path, _bytes| {})?;
    let loaded = parse(&texts)?;

    remember_stamped(parsed, stamps, &loaded);

    Ok(loaded)
}

fn remember_stamped(parsed: &Mutex<Cache>, stamps: Option<Vec<SourceStamp>>, dictionary: &Dictionary) {
    if let Some(stamps) = stamps {
        remember_in(parsed, CacheKey::Stamps(stamps), dictionary);
    }
}

/// Dictionary pairs read and identified but not yet parsed.
pub(crate) struct ReadDictionaries {
    pairs: Vec<LoadedPair>,
    digest: [u8; 32],
}

impl fmt::Debug for ReadDictionaries {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ReadDictionaries")
            .field("pairs", &self.pairs.len())
            .finish_non_exhaustive()
    }
}

/// Reads and observes every source, keeping the exact bytes to parse later.
///
/// The content key is calculated from the deduplicated texts, so a file replacement between
/// metadata checks and reads cannot associate a parse with the wrong fingerprint, and the embedded
/// dictionary is identified by its own bytes rather than by a file it was unpacked to.
pub(crate) fn read_observed(sources: &[Source], observe: &mut dyn FnMut(&Utf8Path, &[u8])) -> Result<ReadDictionaries, Error> {
    // #[gamma::skip(cond.always_false, tag = "equivalent", reason = "With no sources read_sources_with_digest returns no texts, so the texts.is_empty guard below returns the same empty-dictionary error.")]
    if sources.is_empty() {
        return Err(empty_dictionary_error());
    }

    let (pairs, digest) = read_sources_with_digest(sources, observe)?;
    // #[gamma::skip(cond.always_false, tag = "equivalent", reason = "Sources are nonempty here and the first source always has a new identity and new contents, so read_sources_with_digest returns at least one text or an error.")]
    if pairs.is_empty() {
        return Err(empty_dictionary_error());
    }

    Ok(ReadDictionaries { pairs, digest })
}

/// Parses dictionaries read by [`read_observed`], reusing an earlier parse of the same contents.
pub(crate) fn parse_read(read: &ReadDictionaries) -> Result<Dictionary, Error> {
    parse_read_in(&PARSED, read, &mut parse_all)
}

#[cfg(test)]
fn load_all_observed_in(
    parsed: &Mutex<Cache>,
    sources: &[Source],
    observe: &mut dyn FnMut(&Utf8Path, &[u8]),
    parse: &mut DictionaryParser<'_>,
) -> Result<Dictionary, Error> {
    parse_read_in(parsed, &read_observed(sources, observe)?, parse)
}

fn parse_read_in(parsed: &Mutex<Cache>, read: &ReadDictionaries, parse: &mut DictionaryParser<'_>) -> Result<Dictionary, Error> {
    let key = CacheKey::Contents(read.digest);

    if let Some(cached) = remembered_in(parsed, &key) {
        return Ok(cached);
    }

    let loaded = parse(&read.pairs)?;
    remember_in(parsed, key, &loaded);

    Ok(loaded)
}

/// Reads every source's text in order, firing `observe` for each input actually consumed and
/// dropping duplicates.
fn read_sources(sources: &[Source], observe: &mut dyn FnMut(&Utf8Path, &[u8])) -> Result<Vec<LoadedPair>, Error> {
    read_sources_with_digest(sources, observe).map(|(texts, _digest)| texts)
}

/// Reads every source's text in order, firing `observe` for each input actually consumed,
/// dropping duplicates, and computing the parse-cache digest in the same pass.
///
/// The key hashes each retained pair's content digest rather than its text, so every pair is hashed
/// once, and the embedded pair, whose digest is remembered, not at all after the first build.
fn read_sources_with_digest(sources: &[Source], observe: &mut dyn FnMut(&Utf8Path, &[u8])) -> Result<(Vec<LoadedPair>, [u8; 32]), Error> {
    let mut texts: Vec<LoadedPair> = Vec::with_capacity(sources.len());
    let mut seen_paths: Vec<(Utf8PathBuf, Utf8PathBuf)> = Vec::new();
    let mut seen_contents: Vec<[u8; 32]> = Vec::new();
    let mut cache_hash = Sha256::new();

    for source in sources {
        match &source.kind {
            SourceKind::Files(files) => {
                if !is_new_identity(&mut seen_paths, files) {
                    continue;
                }

                let aff = observed_read(&files.aff, observe)?;
                let dic = observed_read(&files.dic, observe)?;

                let digest = pair_digest(&aff, &dic);
                if is_new_content(&mut seen_contents, digest) {
                    let aff_text = into_text(&files.aff, aff)?;
                    let dic_text = into_text(&files.dic, dic)?;
                    hash_dictionary_input(&mut cache_hash, source.language.as_bytes());
                    hash_dictionary_input(&mut cache_hash, &digest);
                    texts.push(LoadedPair {
                        aff: Cow::Owned(aff_text),
                        dic: Cow::Owned(dic_text),
                        language: source.language.clone(),
                    });
                }
            }
            SourceKind::Embedded { language, aff, dic } => {
                let digest = embedded_digest(aff, dic);
                observe(&embedded_path(language), &digest);

                if is_new_content(&mut seen_contents, digest) {
                    hash_dictionary_input(&mut cache_hash, language.as_bytes());
                    hash_dictionary_input(&mut cache_hash, &digest);
                    texts.push(LoadedPair {
                        aff: Cow::Borrowed(aff),
                        dic: Cow::Borrowed(dic),
                        language: source.language.clone(),
                    });
                }
            }
        }
    }

    // Prepend the count so that [A] and [A, ""] produce different digests.
    let mut final_hash = Sha256::new();
    // #[gamma::skip(stmt.delete_call, tag = "equivalent", reason = "The private parsed-dictionary cache hashes three independently length-framed inputs per retained pair before the additional count prefix. Omitting that redundant count changes opaque digest bytes, not pair framing or reuse identity (absent cryptographic collisions); no fixed digest-byte contract exists.")]
    final_hash.update(texts.len().to_le_bytes());
    final_hash.update(cache_hash.finalize());
    let digest: [u8; 32] = final_hash.finalize().into();

    Ok((texts, digest))
}

/// A stable synthetic path naming an embedded dictionary pair, observed as its content digest.
fn embedded_path(language: &str) -> Utf8PathBuf {
    Utf8PathBuf::from(format!("<bundled:{language}>"))
}

/// The digest that identifies a pair's contents.
fn pair_digest(aff: &[u8], dic: &[u8]) -> [u8; 32] {
    let mut hash = Sha256::new();
    hash_dictionary_input(&mut hash, aff);
    hash_dictionary_input(&mut hash, dic);

    hash.finalize().into()
}

/// The digest of an embedded pair, computed once per process.
///
/// Embedded text cannot change while the process runs, so its address and length identify it.
fn embedded_digest(aff: &'static str, dic: &'static str) -> [u8; 32] {
    type Identity = (usize, usize, usize, usize);
    static DIGESTS: Mutex<Vec<(Identity, [u8; 32])>> = Mutex::new(Vec::new());

    let identity = (aff.as_ptr().addr(), aff.len(), dic.as_ptr().addr(), dic.len());
    let mut digests = DIGESTS.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(&(_identity, digest)) = digests.iter().find(|(known, _digest)| *known == identity) {
        return digest;
    }

    let digest = pair_digest(aff.as_bytes(), dic.as_bytes());
    // #[gamma::skip(stmt.delete_call, tag = "performance-only", reason = "The remembered digest is only a cache: without it every call recomputes pair_digest over the same immutable embedded text, which is deterministic and returns the same digest.")]
    digests.push((identity, digest));

    digest
}

/// Whether a pair with this digest is new, recording the digest when it is.
fn is_new_content(seen: &mut Vec<[u8; 32]>, digest: [u8; 32]) -> bool {
    if seen.contains(&digest) {
        return false;
    }
    seen.push(digest);

    true
}

fn empty_dictionary_error() -> Error {
    Error::Setting {
        key: String::from("dictionary.language"),
        detail: String::from("at least one language is required"),
    }
}

fn parse_all(pairs: &[LoadedPair]) -> Result<Dictionary, Error> {
    let mut pairs = pairs.iter();
    let first = pairs.next().expect("observed loading rejects an empty dictionary set");
    let mut loaded = match first.dic {
        Cow::Borrowed(dic) => Dictionary::new_embedded(&first.aff, dic, &first.language)?,
        Cow::Owned(ref dic) => Dictionary::new_labeled(&first.aff, dic, &first.language)?,
    };
    for pair in pairs {
        loaded = match pair.dic {
            Cow::Borrowed(dic) => loaded.and_embedded(&pair.aff, dic, &pair.language)?,
            Cow::Owned(ref dic) => loaded.and_labeled(&pair.aff, dic, &pair.language)?,
        };
    }

    Ok(loaded)
}

fn observed_read(path: &Utf8Path, observe: &mut dyn FnMut(&Utf8Path, &[u8])) -> Result<Vec<u8>, Error> {
    let bytes = fs::read(path).map_err(|source| Error::Io {
        operation: IoOperation::Read,
        path: path.to_owned(),
        source,
    })?;
    observe(path, &bytes);

    Ok(bytes)
}

fn into_text(path: &Utf8Path, bytes: Vec<u8>) -> Result<String, Error> {
    String::from_utf8(bytes).map_err(|source| Error::Io {
        operation: IoOperation::Read,
        path: path.to_owned(),
        source: io::Error::new(io::ErrorKind::InvalidData, source),
    })
}

fn hash_dictionary_input(hash: &mut Sha256, bytes: &[u8]) {
    hash.update(bytes.len().to_le_bytes());
    hash.update(bytes);
}

#[cfg(test)]
mod service_regressions {
    use super::*;

    fn fixture() -> Utf8PathBuf {
        Utf8PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/services/dictionaries")
    }

    #[test]
    fn automatic_discovery_is_opt_in_and_keeps_source_order() {
        let data = PathBuf::from("data-root");
        let home = PathBuf::from("home-root");
        let paths = automatic_paths_from(Some(data), Some(home));
        assert_eq!(
            paths.first().unwrap(),
            &Utf8PathBuf::from("data-root").join("spellotron").join("dictionaries")
        );
        assert_eq!(
            paths.last().unwrap(),
            &Utf8PathBuf::from("home-root").join("Library").join("Spelling")
        );
        let automatic = || vec![fixture()];
        let disabled = collect_sources_with_paths("tiny", &[], false, false, || panic!("disabled discovery must not inspect the host"));
        assert!(disabled.is_empty());
        let enabled = collect_sources_with_paths("tiny", &[], false, true, automatic);
        assert_eq!(enabled.len(), 1);
        assert_eq!(enabled[0].origin(), Origin::Automatic);
        let explicit = collect_sources_with_paths("tiny", &[fixture()], false, true, automatic);
        assert_eq!(explicit.len(), 1);
        assert_eq!(explicit[0].origin(), Origin::Explicit);
    }

    #[test]
    fn system_discovery_is_forwarded_to_the_host_directories() {
        // An absolute language name replaces every searched directory when joined, so the host
        // directories all resolve to the fixture pair without depending on what the host holds.
        let language = fixture().join("tiny");

        let enabled = collect_sources(language.as_str(), &[], false, true);
        let disabled = collect_sources(language.as_str(), &[], false, false);

        assert_eq!(enabled.iter().map(Source::origin).collect::<Vec<_>>(), [Origin::Automatic]);
        assert!(disabled.is_empty());
    }

    #[test]
    fn duplicate_paths_do_not_reread_or_hide_a_later_dictionary() {
        let files = DictionaryFiles {
            aff: fixture().join("tiny.aff"),
            dic: fixture().join("tiny.dic"),
        };
        let first = Source::files(Origin::Explicit, "first", files);
        let extra = Source::embedded("second", "SET UTF-8\n", "1\nother\n");
        let mut observed = Vec::new();
        let (texts, _) = read_sources_with_digest(&[first.clone(), first, extra], &mut |path, _| observed.push(path.to_owned())).unwrap();
        assert_eq!(texts.len(), 2);
        assert_eq!(texts[0].language, "first");
        assert_eq!(texts[1].language, "second");
        assert_eq!(observed.len(), 3);
    }

    #[test]
    fn a_malformed_embedded_dictionary_fails_the_parse_wherever_it_is_listed() {
        let valid = Source::embedded("valid", "SET UTF-8\n", "1\nword\n");
        let malformed = Source::embedded("malformed", "SET UTF-8\n", "not a word count\n");

        for sources in [[malformed.clone(), valid.clone()], [valid, malformed]] {
            let (texts, _) = read_sources_with_digest(&sources, &mut |_, _| {}).expect("embedded text is always readable");

            let error = parse_all(&texts).expect_err("the malformed word list is rejected");

            assert!(matches!(error, Error::Engine(_)), "{error:?}");
        }
    }

    #[test]
    fn embedded_pairs_are_borrowed_and_their_remembered_digests_match_their_text() {
        let pairs = [
            ("SET UTF-8\n", "1\nword\n"),
            ("SET UTF-8\n", "1\nother\n"),
            ("SET UTF-8\nTRY abc\n", "1\nword\n"),
        ];
        for _ in 0..2 {
            for (aff, dic) in pairs {
                assert_eq!(embedded_digest(aff, dic), pair_digest(aff.as_bytes(), dic.as_bytes()));
            }
        }

        let (aff, dic) = pairs[0];
        let (texts, _) = read_sources_with_digest(&[Source::embedded("first", aff, dic)], &mut |_, _| {}).unwrap();
        assert!(matches!(&texts[0].aff, Cow::Borrowed(text) if core::ptr::eq(*text, aff)));
        assert!(matches!(&texts[0].dic, Cow::Borrowed(text) if core::ptr::eq(*text, dic)));
    }

    #[test]
    fn embedded_dictionaries_lend_model_words_their_affix_flags() {
        let aff = "SET UTF-8\nSFX S Y 1\nSFX S 0 s .\n";
        let sources = [
            Source::embedded("first", aff, "1\nwalk/S\n"),
            Source::embedded("second", aff, "1\nstroll/S\n"),
        ];
        let (texts, _) = read_sources_with_digest(&sources, &mut |_, _| {}).unwrap();
        let mut dictionary = parse_all(&texts).unwrap();

        let _ = dictionary.accept_inflections_of("brand", "walk", None).unwrap();
        let _ = dictionary.accept_inflections_of("stream", "stroll", Some("second")).unwrap();

        assert!(dictionary.check("brands"));
        assert!(dictionary.check("streams"));
        assert!(!dictionary.check("brandz"));
    }

    #[test]
    fn source_fingerprints_track_language_affixes_and_stems_but_ignore_duplicates() {
        let digest = |sources: &[Source]| read_sources_with_digest(sources, &mut |_, _| {}).unwrap();
        let original = Source::embedded("first", "SET UTF-8\n", "1\nword\n");
        let (_, baseline) = digest(core::slice::from_ref(&original));
        for changed in [
            Source::embedded("second", "SET UTF-8\n", "1\nword\n"),
            Source::embedded("first", "SET UTF-8\nTRY abc\n", "1\nword\n"),
            Source::embedded("first", "SET UTF-8\n", "1\nother\n"),
        ] {
            assert_ne!(baseline, digest(&[changed]).1);
        }
        let (texts, duplicate) = digest(&[original.clone(), original]);
        assert_eq!(texts.len(), 1);
        assert_eq!(duplicate, baseline);
        let files = DictionaryFiles {
            aff: fixture().join("tiny.aff"),
            dic: fixture().join("tiny.dic"),
        };
        let (_, first) = digest(&[Source::files(Origin::Explicit, "first", files.clone())]);
        let (_, second) = digest(&[Source::files(Origin::Explicit, "second", files)]);
        assert_ne!(first, second);
        let files = DictionaryFiles {
            aff: fixture().join("alternate.aff"),
            dic: fixture().join("tiny.dic"),
        };
        let (_, alternate) = digest(&[Source::files(Origin::Explicit, "first", files)]);
        assert_ne!(first, alternate);
    }

    #[test]
    fn pairs_sharing_stems_but_not_affixes_are_both_kept() {
        let first = Source::embedded("first", "SET UTF-8\n", "1\nword\n");
        let second = Source::embedded("second", "SET UTF-8\nTRY abc\n", "1\nword\n");

        let (texts, _) = read_sources_with_digest(&[first, second], &mut |_, _| {}).unwrap();

        let languages: Vec<&str> = texts.iter().map(|text| text.language.as_str()).collect();
        assert_eq!(languages, ["first", "second"]);
    }

    const STANDARD_DIRECTORIES: [&str; 5] = [
        "/usr/share/hunspell",
        "/usr/share/myspell",
        "/usr/share/myspell/dicts",
        "/usr/local/share/hunspell",
        "/Library/Spelling",
    ];

    #[test]
    fn the_standard_directories_are_searched_in_a_fixed_order() {
        assert_eq!(automatic_paths_from(None, None), STANDARD_DIRECTORIES.map(Utf8PathBuf::from));
    }

    #[test]
    fn a_not_found_error_lists_the_standard_directories_only_with_system_discovery() {
        let explicit = fixture();

        assert_eq!(
            searched_directories(core::slice::from_ref(&explicit), false),
            core::slice::from_ref(&explicit)
        );

        let searched = searched_directories(core::slice::from_ref(&explicit), true);
        assert_eq!(searched.first(), Some(&explicit));
        assert_eq!(searched.get(1..), Some(automatic_paths().as_slice()));
        assert!(searched.len() > STANDARD_DIRECTORIES.len());
    }

    #[test]
    fn loading_no_dictionaries_names_the_language_setting() {
        assert!(matches!(
            load_all(&[]),
            Err(Error::Setting { key, detail }) if key == "dictionary.language" && detail == "at least one language is required"
        ));
    }

    #[test]
    fn a_file_pair_is_stamped_affixes_first() {
        let files = DictionaryFiles {
            aff: fixture().join("tiny.aff"),
            dic: fixture().join("tiny.dic"),
        };
        let stamp = |path: &Utf8PathBuf| {
            let metadata = fs::metadata(path).expect("the checked-in fixture exists");
            SourceStamp::File(
                path.clone(),
                metadata.len(),
                metadata.modified().expect("supported platforms record modification times"),
            )
        };

        assert_eq!(
            stamps(&[Source::files(Origin::Explicit, "tiny", files.clone())]),
            Some(vec![stamp(&files.aff), stamp(&files.dic)])
        );
    }

    #[test]
    fn embedded_dictionaries_are_cached_under_their_own_identity() {
        let parsed: Mutex<Cache> = Mutex::new(Vec::new());
        let count = AtomicUsize::new(0);

        let first =
            load_all_in(&parsed, &[Source::embedded("first", "SET UTF-8\n", "1\nalpha\n")], &count).expect("the pair is well formed");
        let second =
            load_all_in(&parsed, &[Source::embedded("second", "SET UTF-8\n", "1\nbeta\n")], &count).expect("the pair is well formed");

        assert!(first.check("alpha"));
        assert!(second.check("beta"));
        assert_eq!(count.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn a_failed_parse_is_reported_and_not_remembered() {
        let parsed: Mutex<Cache> = Mutex::new(Vec::new());
        let sources = [Source::embedded("first", "SET UTF-8\n", "1\nalpha\n")];

        let result = load_all_cached_in(&parsed, &sources, &mut |_texts| {
            Err(Error::Setting {
                key: String::from("injected"),
                detail: String::from("parse failed"),
            })
        });

        assert!(matches!(result, Err(Error::Setting { key, .. }) if key == "injected"));
        assert!(parsed.lock().expect("no test thread panicked while holding the cache").is_empty());
    }
}

/// The parse remembered for `key` in `parsed`, if one is present.
fn remembered_in(parsed: &Mutex<Cache>, key: &CacheKey) -> Option<Dictionary> {
    let cache = parsed.lock().ok()?;

    cache.iter().find(|(found, _)| found == key).map(|(_, value)| value.clone())
}

/// Remembers `dictionary` as the parse of `key`, forgetting the oldest set if the cache is full.
fn remember_in(parsed: &Mutex<Cache>, key: CacheKey, dictionary: &Dictionary) {
    let Ok(mut cache) = parsed.lock() else {
        return;
    };

    // The same set can already be present: two threads that missed the cache together both parsed,
    // and both are about to record what they parsed.
    cache.retain(|(found, _)| found != &key);

    if cache.len() >= CACHE_LIMIT {
        let _ignored = cache.remove(0);
    }

    cache.push((key, dictionary.clone()));
}

/// What every source in `sources` is right now, or `None` if any file cannot be stamped.
///
/// All or nothing, because a key that covers only the files the file system was forthcoming about
/// would match a set whose unstamped half has changed. The embedded dictionary cannot change
/// under a running process, so it contributes a fixed marker rather than a file stamp.
fn stamps(sources: &[Source]) -> Option<Vec<SourceStamp>> {
    let mut stamps = Vec::with_capacity(
        // #[gamma::skip(arith.mul_to_add, arith.mul_to_div, literal.int_decrement, literal.int_increment, literal.int_to_zero, tag = "performance-only", reason = "The value is only a capacity hint; the vector grows to hold every stamp pushed.")]
        sources.len() * 2,
    );

    for source in sources {
        match &source.kind {
            SourceKind::Files(files) => {
                for path in [&files.aff, &files.dic] {
                    let metadata = fs::metadata(path).ok()?;
                    let modified =
                        // #[gamma::skip(try.propagate_to_unwrap, tag = "native-boundary", reason = "Modification times are reported by every supported platform and file system, so the error branch needs a host without them.")]
                        metadata.modified().ok()?;
                    stamps.push(SourceStamp::File(path.clone(), metadata.len(), modified));
                }
            }
            SourceKind::Embedded { language, aff, dic } => {
                stamps.push(SourceStamp::Embedded(language, aff.len(), dic.len()));
            }
        }
    }

    Some(stamps)
}

/// Whether the current parse of `sources` is remembered. For tests: the cache is otherwise
/// invisible, which is exactly what makes it worth pinning down.
#[cfg(test)]
fn is_cached(sources: &[Source]) -> bool {
    stamps(sources).is_some_and(|stamps| remembered_in(&PARSED, &CacheKey::Stamps(stamps)).is_some())
}

/// [`load_all_cached_in`] with a parser that counts its calls, so that tests can observe cache
/// reuse against their own cache without interference from concurrent tests.
#[cfg(test)]
fn load_all_in(parsed: &Mutex<Cache>, sources: &[Source], parse_count: &AtomicUsize) -> Result<Dictionary, Error> {
    load_all_cached_in(parsed, sources, &mut |texts| {
        let _previous = parse_count.fetch_add(1, Ordering::Relaxed);
        parse_all(texts)
    })
}

/// Reads a file, naming it if that fails. For tests, which load one pair at a time.
#[cfg(test)]
fn read(path: &Utf8Path) -> Result<String, Error> {
    fs::read_to_string(path).map_err(|source| Error::Io {
        operation: IoOperation::Read,
        path: path.to_owned(),
        source,
    })
}

#[cfg(test)]
mod tests {
    use core::cell::Cell;
    use core::slice::from_ref;
    use core::sync::atomic::{AtomicUsize, Ordering};
    #[cfg(unix)]
    use std::path::PathBuf;
    use std::sync::{Arc, Barrier, Mutex};
    use std::{fs, io, thread};

    use camino::{Utf8Path, Utf8PathBuf};
    use cargo_spellotron_engine::Dictionary;
    use tempfile::TempDir;

    use super::{
        CACHE_LIMIT, Cache, CacheKey, DictionaryFiles, Origin, Source, collect_sources, is_bundled, is_cached, load, load_all,
        load_all_observed_in, locate, remember_in, remembered_in, stamps,
    };
    #[cfg(unix)]
    use super::{automatic_paths_from, remember_stamped};
    use crate::Error;

    const AFF: &str = "SET UTF-8\n";
    const DIC: &str = "2\nhello\nworld\n";

    fn dictionary_in(directory: &Utf8PathBuf, language: &str) -> DictionaryFiles {
        let files = DictionaryFiles {
            aff: directory.join(format!("{language}.aff")),
            dic: directory.join(format!("{language}.dic")),
        };

        fs::write(&files.aff, AFF).expect("written");
        fs::write(&files.dic, DIC).expect("written");

        files
    }

    fn temp() -> (TempDir, Utf8PathBuf) {
        let directory = TempDir::new().expect("a temporary directory");
        let path = Utf8PathBuf::from_path_buf(directory.path().to_path_buf()).expect("a UTF-8 path");

        (directory, path)
    }

    fn file_source(files: DictionaryFiles) -> Source {
        Source::files(Origin::Explicit, "en_US", files)
    }

    fn file_sources(files: &[DictionaryFiles]) -> Vec<Source> {
        files.iter().cloned().map(file_source).collect()
    }

    fn ignore_observation(_path: &Utf8Path, _bytes: &[u8]) {}

    // --- locating a pair on disk -------------------------------------------------------------

    #[test]
    fn a_dictionary_is_found_where_it_was_put() {
        let (_guard, root) = temp();
        let expected = dictionary_in(&root, "en_US");

        assert_eq!(locate("en_US", &[root]).expect("found"), expected);
    }

    #[test]
    fn the_first_directory_holding_the_dictionary_wins() {
        let (_first_guard, first) = temp();
        let (_second_guard, second) = temp();
        let expected = dictionary_in(&first, "en_US");
        let _ = dictionary_in(&second, "en_US");

        assert_eq!(locate("en_US", &[first, second]).expect("found"), expected);
    }

    #[test]
    fn a_directory_with_only_half_the_pair_is_not_a_dictionary() {
        let (_guard, root) = temp();
        fs::write(root.join("en_US.aff"), AFF).expect("written");

        let error = locate("en_US", &[root]).expect_err("half a dictionary is not one");

        assert!(matches!(error, Error::DictionaryNotFound { .. }));
    }

    #[test]
    fn a_missing_dictionary_reports_every_directory_that_was_tried() {
        let (_guard, root) = temp();
        let searched = vec![root.join("one"), root.join("two")];

        let error = locate("en_US", &searched).expect_err("nothing to find");

        let missing = matches!(
            &error,
            Error::DictionaryNotFound { language, searched: tried } if language == "en_US" && *tried == searched
        );
        assert!(missing, "{error}");
    }

    #[test]
    fn a_located_dictionary_loads_and_answers_questions() {
        let (_guard, root) = temp();
        let files = dictionary_in(&root, "en_US");

        let dictionary = load(&files).expect("loads");

        assert!(dictionary.check("hello"));
        assert!(!dictionary.check("wrold"));
    }

    #[test]
    fn a_malformed_dictionary_is_reported_rather_than_panicking() {
        let (_guard, root) = temp();
        let files = dictionary_in(&root, "en_US");
        fs::write(&files.dic, "not a word count\n").expect("written");

        let error = load(&files).expect_err("malformed");

        assert!(matches!(error, Error::Engine(_)));
    }

    #[test]
    fn a_dictionary_that_vanished_between_locating_and_loading_is_reported_by_name() {
        let (_guard, root) = temp();
        let files = DictionaryFiles {
            aff: root.join("gone.aff"),
            dic: root.join("gone.dic"),
        };

        let error = load(&files).expect_err("nothing there");

        assert!(error.to_string().contains("gone.aff"), "{error}");
    }

    // --- collecting the sources for a language -----------------------------------------------

    #[test]
    fn sources_are_ordered_explicit_then_embedded_then_automatic() {
        // A run that names an explicit dictionary, keeps the built-in one, and opts into system
        // discovery loads all three, in that order, so the report and the union are predictable.
        let (_guard, root) = temp();
        let _explicit = dictionary_in(&root, "en_US");

        let sources = collect_sources("en_US", from_ref(&root), true, false);

        assert_eq!(sources.len(), 2, "explicit and embedded, with system discovery off");
        assert_eq!(sources[0].origin(), Origin::Explicit);
        assert_eq!(sources[1].origin(), Origin::Embedded);
        assert_eq!(sources[1].describe(), "bundled (embedded)");
    }

    #[test]
    fn the_embedded_dictionary_is_dropped_when_it_is_turned_off() {
        let sources = collect_sources("en_US", &[], false, false);

        assert!(sources.is_empty(), "no explicit path, no embedded, no system discovery");
    }

    #[test]
    fn an_unconfigured_english_run_reads_only_the_embedded_dictionary() {
        let sources = collect_sources("en_US", &[], true, false);

        assert_eq!(sources.len(), 1);
        assert_eq!(sources[0].origin(), Origin::Embedded);
        assert!(load_all(&sources).expect("loads").check("dictionary"));
    }

    #[test]
    fn a_non_english_language_has_no_source_unless_one_is_provided() {
        assert!(
            collect_sources("de_DE", &[], true, false).is_empty(),
            "nothing is bundled for German"
        );

        let (_guard, root) = temp();
        let _german = dictionary_in(&root, "de_DE");
        let sources = collect_sources("de_DE", from_ref(&root), true, false);

        assert_eq!(sources.len(), 1);
        assert_eq!(sources[0].origin(), Origin::Explicit);
    }

    #[test]
    fn explicit_paths_are_active_even_when_system_discovery_is_off() {
        let (_guard, root) = temp();
        let _explicit = dictionary_in(&root, "en_US");

        let sources = collect_sources("en_US", from_ref(&root), false, false);

        assert_eq!(sources.len(), 1, "the explicit path is loaded with the embedded dictionary off");
        assert_eq!(sources[0].origin(), Origin::Explicit);
    }

    #[test]
    fn every_matching_pair_in_the_explicit_paths_is_loaded_not_only_the_first() {
        let (_first_guard, first) = temp();
        let (_second_guard, second) = temp();
        let one = dictionary_in(&first, "en_US");
        fs::write(&one.dic, "1\nalpha\n").expect("written");
        let two = dictionary_in(&second, "en_US");
        fs::write(&two.dic, "1\nbeta\n").expect("written");

        let sources = collect_sources("en_US", &[first, second], false, false);

        assert_eq!(sources.len(), 2, "both explicit directories contribute");
        let loaded = load_all(&sources).expect("loads");
        assert!(loaded.check("alpha"));
        assert!(loaded.check("beta"), "the union spans every explicit pair");
    }

    #[test]
    fn an_explicit_path_listed_twice_is_loaded_once() {
        let (_guard, root) = temp();
        let _files = dictionary_in(&root, "en_US");

        let sources = collect_sources("en_US", &[root.clone(), root], false, false);

        assert_eq!(sources.len(), 1, "the same directory named twice is one source");
    }

    // --- loading and reusing a parse ---------------------------------------------------------

    #[test]
    fn a_second_load_of_the_same_dictionary_reuses_the_parse() {
        let (_guard, root) = temp();
        let sources = file_sources(&[dictionary_in(&root, "en_US")]);

        assert!(!is_cached(&sources), "nothing has been parsed yet");

        let first = load_all(&sources).expect("loads");
        assert!(is_cached(&sources), "the parse must be remembered");

        let second = load_all(&sources).expect("loads again");

        assert!(first.check("hello"));
        assert!(second.check("hello"));
        assert!(!second.check("wrold"));
    }

    #[test]
    fn a_dictionary_that_changed_on_disk_is_parsed_again() {
        let (_guard, root) = temp();
        let files = dictionary_in(&root, "en_US");
        let sources = file_sources(from_ref(&files));

        let before = load_all(&sources).expect("loads");
        assert!(!before.check("wrold"));

        fs::write(&files.dic, "3\nhello\nworld\nwrold\n").expect("written");

        assert!(!is_cached(&sources), "the remembered parse is stale");

        let after = load_all(&sources).expect("loads again");

        assert!(after.check("wrold"), "the edited dictionary must be read again");
    }

    #[test]
    fn every_configured_language_is_loaded_in_order() {
        let (_guard, root) = temp();
        let english = dictionary_in(&root, "en_US");
        let german = dictionary_in(&root, "de_DE");
        fs::write(&german.dic, "1\nhaus\n").expect("written");

        let loaded = load_all(&file_sources(&[english, german])).expect("loads");

        assert!(loaded.check("hello"));
        assert!(loaded.check("haus"));
        assert_eq!(loaded.languages(), 2);
    }

    #[test]
    fn a_set_of_languages_is_cached_as_a_set_not_by_its_first_member() {
        let (_guard, root) = temp();
        let english = dictionary_in(&root, "en_US");
        let german = dictionary_in(&root, "de_DE");
        fs::write(&german.dic, "1\nhaus\n").expect("written");

        let one = load_all(&file_sources(from_ref(&english))).expect("loads");
        let both = load_all(&file_sources(&[english, german])).expect("loads");

        assert!(!one.check("haus"), "the monolingual dictionary must stay monolingual");
        assert!(both.check("haus"));
    }

    #[test]
    fn identical_pairs_reached_by_different_paths_are_loaded_once() {
        // Two directories holding byte-for-byte identical dictionaries are one dictionary, and
        // loading both would double the work and the memory for no gain.
        let (_first_guard, first) = temp();
        let (_second_guard, second) = temp();
        let _one = dictionary_in(&first, "en_US");
        let _two = dictionary_in(&second, "en_US");

        let sources = collect_sources("en_US", &[first, second], false, false);
        assert_eq!(sources.len(), 2, "distinct paths are two sources before contents are compared");

        let loaded = load_all(&sources).expect("loads");
        assert_eq!(loaded.languages(), 1, "identical contents collapse to one parsed dictionary");
    }

    #[test]
    fn a_dictionary_that_cannot_be_stamped_is_still_loaded_and_reported() {
        let (_guard, root) = temp();
        let sources = file_sources(&[DictionaryFiles {
            aff: root.join("gone.aff"),
            dic: root.join("gone.dic"),
        }]);

        let error = load_all(&sources).expect_err("nothing there");

        assert!(error.to_string().contains("gone.aff"), "{error}");
    }

    #[test]
    fn loading_no_sources_at_all_is_an_error_rather_than_an_empty_dictionary() {
        let error = load_all(&[]).expect_err("a dictionary of nothing answers nothing");

        assert!(matches!(error, Error::Setting { .. }));
    }

    // --- observed loading, for the findings cache --------------------------------------------

    #[test]
    fn observed_loading_reuses_the_parse_keyed_by_the_exact_consumed_bytes() {
        let (_guard, root) = temp();
        let sources = file_sources(&[dictionary_in(&root, "en_US")]);
        let cache: Mutex<Cache> = Mutex::new(Vec::new());
        let parse_count = Cell::new(0);
        let mut parse = |texts: &[super::LoadedPair]| {
            parse_count.set(parse_count.get() + 1);
            super::parse_all(texts)
        };
        let mut observed = Vec::new();

        let first = load_all_observed_in(
            &cache,
            &sources,
            &mut |path, bytes| {
                observed.push((path.to_owned(), bytes.to_vec()));
            },
            &mut parse,
        )
        .expect("first load");
        let second = load_all_observed_in(&cache, &sources, &mut |_path, _bytes| {}, &mut parse).expect("cached load");

        assert_eq!(parse_count.get(), 1, "the second override must clone the parsed dictionary");
        assert_eq!(observed.len(), 2);
        assert_eq!(observed[0].1, AFF.as_bytes());
        assert_eq!(observed[1].1, DIC.as_bytes());
        assert!(first.check("hello"));
        assert!(second.check("hello"));
    }

    #[test]
    fn observed_loading_rejects_an_empty_source_set() {
        let cache: Mutex<Cache> = Mutex::new(Vec::new());
        let mut parse = super::parse_all;

        let error =
            load_all_observed_in(&cache, &[], &mut ignore_observation, &mut parse).expect_err("a dictionary of nothing answers nothing");

        assert!(matches!(error, Error::Setting { .. }));
    }

    #[test]
    fn observed_loading_reports_read_and_utf8_errors_by_exact_path() {
        let (_guard, root) = temp();
        let cache: Mutex<Cache> = Mutex::new(Vec::new());
        let missing = DictionaryFiles {
            aff: root.join("missing.aff"),
            dic: root.join("missing.dic"),
        };
        let sources = file_sources(from_ref(&missing));
        let mut parse = super::parse_all;

        let error = load_all_observed_in(&cache, &sources, &mut ignore_observation, &mut parse).expect_err("the affix file is absent");
        assert!(
            matches!(&error, Error::Io { path, source, .. }
                if path == &missing.aff && source.kind() == io::ErrorKind::NotFound),
            "{error:?}"
        );

        fs::write(&missing.aff, AFF).expect("affix");
        let error = load_all_observed_in(&cache, &sources, &mut ignore_observation, &mut parse).expect_err("the dictionary file is absent");
        assert!(
            matches!(&error, Error::Io { path, source, .. }
                if path == &missing.dic && source.kind() == io::ErrorKind::NotFound),
            "{error:?}"
        );

        fs::write(&missing.aff, [0xff]).expect("invalid UTF-8 affix");
        fs::write(&missing.dic, DIC).expect("dictionary");
        let mut observed = Vec::new();
        let error = load_all_observed_in(
            &cache,
            &sources,
            &mut |path, bytes| observed.push((path.to_owned(), bytes.to_vec())),
            &mut parse,
        )
        .expect_err("the affix file is not UTF-8");
        assert!(
            matches!(&error, Error::Io { path, source, .. }
                if path == &missing.aff && source.kind() == io::ErrorKind::InvalidData),
            "{error:?}"
        );
        assert_eq!(
            observed,
            vec![(missing.aff.clone(), vec![0xff]), (missing.dic.clone(), DIC.as_bytes().to_vec()),]
        );

        fs::write(&missing.aff, AFF).expect("affix");
        fs::write(&missing.dic, [0xff]).expect("invalid UTF-8 dictionary");
        let error =
            load_all_observed_in(&cache, &sources, &mut |_path, _bytes| {}, &mut parse).expect_err("the dictionary file is not UTF-8");
        assert!(
            matches!(&error, Error::Io { path, source, .. }
                if path == &missing.dic && source.kind() == io::ErrorKind::InvalidData),
            "{error:?}"
        );
    }

    #[test]
    fn observed_loading_combines_every_language() {
        let (_guard, root) = temp();
        let english = dictionary_in(&root, "en_US");
        let german = dictionary_in(&root, "de_DE");
        fs::write(&german.dic, "1\nhaus\n").expect("written");
        let cache: Mutex<Cache> = Mutex::new(Vec::new());
        let mut parse = super::parse_all;

        let loaded = load_all_observed_in(&cache, &file_sources(&[english, german]), &mut |_path, _bytes| {}, &mut parse).expect("loads");

        assert!(loaded.check("hello"));
        assert!(loaded.check("haus"));
        assert_eq!(loaded.languages(), 2);
    }

    #[test]
    fn the_embedded_dictionary_is_observed_as_its_digest_not_a_file() {
        // The bundled dictionary is parsed directly from the binary, so it is never written to
        // disk; its remembered content digest reaches the fingerprint under a stable synthetic path.
        let sources = collect_sources("en_US", &[], true, false);
        let cache: Mutex<Cache> = Mutex::new(Vec::new());
        let mut parse = super::parse_all;
        let mut observed = Vec::new();

        let loaded = load_all_observed_in(
            &cache,
            &sources,
            &mut |path, bytes| observed.push((path.to_owned(), bytes.to_vec())),
            &mut parse,
        )
        .expect("loads");

        assert!(loaded.check("dictionary"));
        let (path, digest) = super::embedded_observation(&sources[0]).expect("the bundled source is embedded");
        assert_eq!(observed, [(path, digest.to_vec())]);
        assert_eq!(observed[0].0, "<bundled:en_US>");
    }

    #[test]
    fn observed_loading_propagates_injected_and_hunspell_parser_errors() {
        let (_guard, root) = temp();
        let files = dictionary_in(&root, "en_US");
        let sources = file_sources(from_ref(&files));
        let cache: Mutex<Cache> = Mutex::new(Vec::new());
        let mut reject = |_texts: &[super::LoadedPair]| {
            Err(Error::Setting {
                key: String::from("injected"),
                detail: String::from("parser failure"),
            })
        };

        let error = load_all_observed_in(&cache, &sources, &mut |_path, _bytes| {}, &mut reject).expect_err("injected parser failure");
        assert!(matches!(error, Error::Setting { .. }));

        fs::write(&files.dic, "not a word count\n").expect("malformed first dictionary");
        let mut parse = super::parse_all;
        let error = load_all_observed_in(&cache, &sources, &mut |_path, _bytes| {}, &mut parse).expect_err("first dictionary is malformed");
        assert!(matches!(error, Error::Engine(_)));

        let english = dictionary_in(&root, "en_US");
        let german = dictionary_in(&root, "de_DE");
        fs::write(&german.dic, "not a word count\n").expect("malformed later dictionary");
        let error = load_all_observed_in(&cache, &file_sources(&[english, german]), &mut |_path, _bytes| {}, &mut parse)
            .expect_err("later dictionary is malformed");
        assert!(matches!(error, Error::Engine(_)));
    }

    #[test]
    fn observed_fingerprints_preserve_exact_byte_boundaries() {
        let (_guard, root) = temp();
        let files = dictionary_in(&root, "en_US");
        let sources = file_sources(from_ref(&files));
        let dictionary = load(&files).expect("control dictionary");
        let cache: Mutex<Cache> = Mutex::new(Vec::new());
        let parse_count = Cell::new(0);
        let mut parse = |_texts: &[super::LoadedPair]| {
            parse_count.set(parse_count.get() + 1);
            Ok(dictionary.clone())
        };
        let mut observed = Vec::new();

        fs::write(&files.aff, b"a").expect("first affix bytes");
        fs::write(&files.dic, b"bc").expect("first dictionary bytes");
        let _first = load_all_observed_in(
            &cache,
            &sources,
            &mut |path, bytes| observed.push((path.to_owned(), bytes.to_vec())),
            &mut parse,
        )
        .expect("first byte layout");

        fs::write(&files.aff, b"ab").expect("second affix bytes");
        fs::write(&files.dic, b"c").expect("second dictionary bytes");
        let _second = load_all_observed_in(
            &cache,
            &sources,
            &mut |path, bytes| observed.push((path.to_owned(), bytes.to_vec())),
            &mut parse,
        )
        .expect("second byte layout");

        assert_eq!(
            parse_count.get(),
            2,
            "equal concatenations with different boundaries must not collide"
        );
        assert_eq!(
            observed,
            vec![
                (files.aff.clone(), b"a".to_vec()),
                (files.dic.clone(), b"bc".to_vec()),
                (files.aff, b"ab".to_vec()),
                (files.dic, b"c".to_vec()),
            ]
        );
    }

    #[test]
    fn concurrent_observed_cold_loads_converge_on_one_cache_entry() {
        let (_guard, root) = temp();
        let sources = file_sources(&[dictionary_in(&root, "en_US")]);
        let cache: Arc<Mutex<Cache>> = Arc::new(Mutex::new(Vec::new()));
        let parsed = Arc::new(AtomicUsize::new(0));
        let barrier = Arc::new(Barrier::new(2));
        let mut threads = Vec::new();

        for _ in 0..2 {
            let sources = sources.clone();
            let cache = Arc::clone(&cache);
            let parsed = Arc::clone(&parsed);
            let barrier = Arc::clone(&barrier);
            threads.push(thread::spawn(move || {
                let mut parse = |texts: &[super::LoadedPair]| {
                    let _previous = parsed.fetch_add(1, Ordering::Relaxed);
                    let _wait = barrier.wait();
                    super::parse_all(texts)
                };
                load_all_observed_in(&cache, &sources, &mut |_path, _bytes| {}, &mut parse).expect("concurrent load")
            }));
        }

        for thread in threads {
            assert!(thread.join().expect("thread").check("hello"));
        }
        assert_eq!(parsed.load(Ordering::Relaxed), 2, "both cold callers must have missed together");
        assert_eq!(cache.lock().expect("cache").len(), 1, "duplicate keys must converge");
    }

    #[test]
    fn observed_loading_invalidates_when_consumed_bytes_change_even_if_metadata_does_not_help() {
        let (_guard, root) = temp();
        let files = dictionary_in(&root, "en_US");
        let sources = file_sources(from_ref(&files));
        let cache: Mutex<Cache> = Mutex::new(Vec::new());
        let parse_count = Cell::new(0);
        let mut parse = |texts: &[super::LoadedPair]| {
            parse_count.set(parse_count.get() + 1);
            super::parse_all(texts)
        };

        let before = load_all_observed_in(&cache, &sources, &mut |_path, _bytes| {}, &mut parse).expect("first load");
        fs::write(&files.dic, "2\nhello\nwrold\n").expect("same-length dictionary edit");
        let after = load_all_observed_in(&cache, &sources, &mut |_path, _bytes| {}, &mut parse).expect("changed load");

        assert_eq!(parse_count.get(), 2);
        assert!(!before.check("wrold"));
        assert!(after.check("wrold"));
    }

    // --- the parsed-dictionary cache ---------------------------------------------------------

    #[test]
    fn the_cache_does_not_grow_without_bound() {
        let (_guard, root) = temp();
        let parsed: Mutex<Cache> = Mutex::new(Vec::new());
        let dictionary = load(&dictionary_in(&root, "en_US")).expect("loads");
        let mut sets = Vec::new();

        for index in 0..=CACHE_LIMIT {
            let sources = file_sources(&[dictionary_in(&root, &format!("xx_{index}"))]);
            let keys = CacheKey::Stamps(stamps(&sources).expect("the files are there"));
            remember_in(&parsed, keys.clone(), &dictionary);
            sets.push(keys);
        }

        let held = parsed.lock().expect("the cache is not poisoned").len();

        assert_eq!(held, CACHE_LIMIT, "the cache must be bounded");
        assert!(
            remembered_in(&parsed, &sets[0]).is_none(),
            "the oldest set must have been forgotten"
        );
    }

    #[test]
    fn a_cache_a_panicking_thread_left_locked_remembers_nothing_rather_than_failing_the_run() {
        let (_guard, root) = temp();
        let sources = file_sources(&[dictionary_in(&root, "en_US")]);
        let keys = CacheKey::Stamps(stamps(&sources).expect("the files are there"));
        let dictionary = load(&dictionary_in(&root, "en_US")).expect("loads");
        let parsed: Arc<Mutex<Cache>> = Arc::new(Mutex::new(Vec::new()));

        let locked = Arc::clone(&parsed);
        let outcome = thread::spawn(move || {
            let _guard = locked.lock().expect("the cache starts out usable");

            panic!("failing on purpose while the cache is locked");
        })
        .join();
        assert!(outcome.is_err(), "the thread was meant to fail");

        remember_in(&parsed, keys.clone(), &dictionary);

        assert!(
            remembered_in(&parsed, &keys).is_none(),
            "a locked cache must not have been written to"
        );
    }

    // --- automatic search directories --------------------------------------------------------

    #[cfg(unix)]
    #[test]
    fn non_utf8_standard_directories_are_skipped_and_an_unstamped_parse_is_not_cached() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt as _;

        let invalid = PathBuf::from(OsString::from_vec(vec![0xff]));
        let paths = automatic_paths_from(Some(invalid.clone()), Some(invalid));

        assert_eq!(paths.len(), 5, "only the fixed UTF-8 search paths remain");

        let (_guard, root) = temp();
        let dictionary = load(&dictionary_in(&root, "en_US")).expect("dictionary");
        let parsed: Mutex<Cache> = Mutex::new(Vec::new());
        remember_stamped(&parsed, None, &dictionary);

        assert!(parsed.lock().expect("no test thread panicked while holding the cache").is_empty());
    }

    #[test]
    fn the_standard_locations_are_searched_when_system_discovery_is_on() {
        let paths = super::automatic_paths();

        assert!(
            paths.iter().any(|path| path.as_str().contains("hunspell")),
            "expected a Hunspell directory among {paths:?}"
        );
    }

    // --- the embedded dictionary -------------------------------------------------------------

    #[test]
    fn the_binary_carries_a_dictionary_for_american_english_and_nothing_else() {
        assert!(is_bundled("en_US"));
        assert!(!is_bundled("de_DE"));
    }

    #[test]
    fn the_bundled_dictionary_parses_as_a_dictionary() {
        let &(_language, aff, dic) = super::BUNDLED.first().expect("one bundled dictionary");
        let dictionary = Dictionary::new(aff, dic).expect("the bundled dictionary must parse");

        assert!(dictionary.check("dictionary"));
        assert!(!dictionary.check("wrold"));
    }

    // --- T2: isolated stamped dictionary cache ---

    #[test]
    fn stamped_cache_reuse_across_distinct_sources_uses_local_cache() {
        let (_guard, root) = temp();
        let files = dictionary_in(&root, "en_US");
        let sources = file_sources(from_ref(&files));
        let cache: Mutex<Cache> = Mutex::new(Vec::new());
        let parse_count = AtomicUsize::new(0);

        let first = super::load_all_in(&cache, &sources, &parse_count).expect("first load");
        assert!(first.check("hello"), "first load must work");
        assert_eq!(parse_count.load(Ordering::Relaxed), 1, "first load must parse");

        let second = super::load_all_in(&cache, &sources, &parse_count).expect("second load");
        assert!(second.check("hello"), "reused parse must work");
        assert_eq!(parse_count.load(Ordering::Relaxed), 1, "second load must reuse the cached parse");
    }

    #[test]
    fn stamped_cache_invalidates_when_file_changes() {
        let (_guard, root) = temp();
        let files = dictionary_in(&root, "en_US");
        let sources = file_sources(from_ref(&files));
        let cache: Mutex<Cache> = Mutex::new(Vec::new());
        let parse_count = AtomicUsize::new(0);

        let _first = super::load_all_in(&cache, &sources, &parse_count).expect("first load");
        assert_eq!(parse_count.load(Ordering::Relaxed), 1);

        // Touch the file to change its stamp.
        fs::write(&files.dic, "2\nalpha\nbeta\n").expect("rewritten");

        let second = super::load_all_in(&cache, &sources, &parse_count).expect("second load");
        assert_eq!(parse_count.load(Ordering::Relaxed), 2, "changed file must trigger a re-parse");
        assert!(second.check("alpha"));
    }

    #[test]
    fn local_cache_does_not_interfere_with_other_tests() {
        // Multiple local caches can exist at the same time without cross-contamination.
        let (_guard, root) = temp();
        let files_a = dictionary_in(&root, "en_US");
        let (_guard2, root2) = temp();
        let files_b = dictionary_in(&root2, "de_DE");
        fs::write(&files_b.dic, "1\nhaus\n").expect("written");

        let cache_a: Mutex<Cache> = Mutex::new(Vec::new());
        let cache_b: Mutex<Cache> = Mutex::new(Vec::new());
        let count_a = AtomicUsize::new(0);
        let count_b = AtomicUsize::new(0);

        let a = super::load_all_in(&cache_a, &file_sources(from_ref(&files_a)), &count_a).expect("loads a");
        let b = super::load_all_in(&cache_b, &file_sources(from_ref(&files_b)), &count_b).expect("loads b");

        assert!(a.check("hello"));
        assert!(b.check("haus"));
        assert_eq!(count_a.load(Ordering::Relaxed), 1);
        assert_eq!(count_b.load(Ordering::Relaxed), 1);

        // Reuse in each own cache independently.
        let _a2 = super::load_all_in(&cache_a, &file_sources(from_ref(&files_a)), &count_a).expect("reloads a");
        assert_eq!(count_a.load(Ordering::Relaxed), 1, "cache_a reuses");
        assert_eq!(count_b.load(Ordering::Relaxed), 1, "cache_b untouched");
    }
}
