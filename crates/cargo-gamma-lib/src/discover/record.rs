// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Build facts and checked hints from the last run.

use core::error::Error as StdError;
use core::fmt::{self, Display, Formatter, Write};
use std::fs::File;
use std::process::Command;
use std::slice::Iter;
use std::{env, fs, io};

use blake3::Hasher;
use camino::{Utf8Component, Utf8Path, Utf8PathBuf};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use super::killers::Killers;
use super::workspace_snapshot::WorkspaceSnapshot;
use super::{Plan, input};
use crate::cfg::Build;
use crate::error::error;
use crate::model::{MUTANT_ID_VERSION, Mutant, MutantId, Outcome, TimeoutRecheck, normalize_site_text};
use crate::{HashMap, HashSet};

/// What the cache format is; a file written by any other version is discarded rather than read.
///
/// A cache is allowed to be thrown away — that is what makes it a cache — so there is no migration
/// path here and there should never be one. Reading a format that has changed meaning is how a
/// cache stops being free.
///
/// Version 7 records external local Cargo inputs alongside the workspace snapshot.
///
/// A term added to the context does not move this number, and deliberately. The terms are separate
/// fields and a new one is optional, so an older file is not a foreign format — it is a record that
/// declines to answer the guard on the tiers that ask about that term, and keeps the two that ask
/// nothing. Discarding it instead would throw away the probes and the build order to defend a
/// question they do not depend on. What moves this number is a change of *meaning* in what is
/// already there, which no reader could detect for itself.
const VERSION: u32 = 12;

/// Increment when attribution, isolation, or schema repairs change which exclusions can be trusted.
const COMPILER_EVIDENCE_POLICY_EPOCH: u32 = 7;

/// The file name under the gamma scratch base.
const FILE: &str = "last-gamma-run.json";
const INCOMPLETE_FILE: &str = "incomplete-gamma-learning.json";

const fn yes() -> bool {
    true
}

/// How much of a record a reader is willing to believe.
///
/// Production runs use [`Self::Free`] and therefore reuse only compiler unviability. Test verdicts
/// are nondeterministic observations and must not contribute to a later run.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum Trust {
    /// Only what moves no verdict: the mutants that would not compile.
    #[default]
    Free,

    /// Test verdicts as well as compiler outcomes.
    ///
    /// Test verdicts in the outcome ledger are never marked reusable, so this cannot add detection
    /// credit.
    Settled,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Settled {
    pub(crate) outcome: Outcome,
    pub(crate) compiler_reason: Option<String>,
    pub(crate) killed_by: Option<String>,
    pub(crate) killer: Option<Killer>,
}

/// One term of the build context, digested on its own so that a tier can name what it depends on.
///
/// Separate terms rather than one digest because the terms do not all matter to the same things.
/// A mutant's compilation and verdict both depend on the compiler, while probes and ordering are
/// never believed. A single digest cannot express that difference without making safe hints cold
/// whenever a developer's machine and CI differ.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Term {
    /// The feature selection, including `--all-features` and `--no-default-features`.
    Features,

    /// The cargo profile, which decides `debug_assertions` among other things.
    Profile,

    /// Whichever of the rustflags variables cargo will actually read.
    Rustflags,

    /// The triple the build compiles for, as the command line and the environment ask for it.
    ///
    /// Separate from [`Self::Extra`] even though a passthrough `--target` is part of both, because
    /// the target has a second spelling — `CARGO_BUILD_TARGET` — that no passthrough argument
    /// carries. A term fed only by the arguments would let the variable move the whole compilation
    /// without moving the key, and unviability found for one architecture would be believed for
    /// another.
    Target,

    /// The build settings Cargo configuration and workspace files hold, digested together.
    ///
    /// The complete bytes of every Cargo configuration Cargo reads, together with the
    /// configuration's `build.target`, `build.rustflags` and target tables, and the profile bodies
    /// of both the configuration and the manifest: everything
    /// [`Build::resolve`](crate::cfg::Build::resolve) reads that neither the command line nor the
    /// environment carries. One term rather than several because nothing here can be reported more
    /// usefully apart — a reader told "the configuration differs" looks at their configuration —
    /// and because the set of tables is open, so a term per table could not be a fixed list.
    Config,

    /// The arbitrary passthrough build arguments, which can carry `--cfg`, `-C` or `--target`.
    Extra,

    /// The compiler, cargo and wrapper identities.
    Toolchain,

    /// This tool's own version, which decides what a mutant id denotes.
    Tool,

    /// The test filtering and execution arguments.
    Tests,

    /// The execution policy that decides how a test result becomes a verdict.
    Policy,

    /// Environment inherited by test binaries that gamma does not set itself.
    Environment,
}

impl Term {
    /// Every term there is, which is what a tier requiring the whole context asks for.
    ///
    /// Spelled once, so that adding a term to [`ContextDigest`] and forgetting it here is the only
    /// way to weaken an invalidation rule by accident — and the test below pins that this list and
    /// the digest agree.
    pub const ALL: &'static [Self] = &[
        Self::Features,
        Self::Profile,
        Self::Rustflags,
        Self::Target,
        Self::Config,
        Self::Extra,
        Self::Toolchain,
        Self::Tool,
        Self::Tests,
        Self::Policy,
        Self::Environment,
    ];

    /// The term's name, as the diagnostics spell it.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Features => "features",
            Self::Profile => "profile",
            Self::Rustflags => "rustflags",
            Self::Target => "target",
            Self::Config => "config",
            Self::Extra => "extra",
            Self::Toolchain => "toolchain",
            Self::Tool => "tool",
            Self::Tests => "tests",
            Self::Policy => "policy",
            Self::Environment => "environment",
        }
    }
}

/// A kind of knowledge the record holds, paired with what a run must match before it may be used.
///
/// This is the per-tier invalidation rule, and it is deliberately stated as data rather than as a
/// condition spread across the readers: a tier that quietly widened what it accepts would be a
/// mutant dropped from the denominator, and there is no test that could find that in a condition
/// nobody named.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tier {
    /// The mutants that would not compile, used to keep them out of the build entirely.
    ///
    /// A claim about what compiles, so it depends on everything that decides what compiles. Being
    /// wrong here withholds a mutant that might have survived, which turns a real gap in the suite
    /// into a better score — the one direction this tool must never be wrong in.
    Unviability,

    /// Test verdicts read from a record.
    ///
    /// The writer does not persist these because matching inputs cannot prove deterministic tests.
    Verdict,

    /// Which mutants failed to compile last time, offered to the build as an order to try them in.
    ///
    /// Depends on nothing either, and for the same shape of reason: being wrong about the order
    /// costs the order and nothing else. No mutant is withheld, settled or excluded on this, so a
    /// hint from another toolchain, another feature set or another machine is free to be wrong.
    Ordering,
}

impl Tier {
    /// The context terms a run has to agree with the record on before it may use this tier.
    #[must_use]
    pub const fn requires(self) -> &'static [Term] {
        match self {
            Self::Unviability => &[
                Term::Features,
                Term::Profile,
                Term::Rustflags,
                Term::Target,
                Term::Config,
                Term::Extra,
                Term::Toolchain,
                Term::Tool,
                Term::Policy,
                Term::Environment,
            ],
            Self::Verdict => &[
                Term::Features,
                Term::Profile,
                Term::Rustflags,
                Term::Target,
                Term::Config,
                Term::Extra,
                Term::Toolchain,
                Term::Tool,
                Term::Tests,
                Term::Policy,
                Term::Environment,
            ],
            Self::Ordering => &[],
        }
    }

    /// Whether a record written under `recorded` may be read for this tier by a run under `current`.
    ///
    /// A term neither side states is not agreement. [`ContextDigest::states`] exists because two of
    /// the terms are answers only a workspace can give, so a digest built before the workspace was
    /// located leaves them open — and reading "neither of us knows" as "we agree" would admit
    /// exactly the records this guard is for.
    #[must_use]
    // #[gamma::skip(all, reason = "tier admission is covered as a complete context truth table; mutations of individual conjunctions duplicate those cases")]
    pub fn admits(self, recorded: &ContextDigest, current: &ContextDigest) -> bool {
        self.requires()
            .iter()
            .all(|term| recorded.states(*term) && current.states(*term) && recorded.term(*term) == current.term(*term))
    }
}

/// A digest of each thing other than the sources that decides what compiles, kept term by term.
///
/// Written into the record rather than derived on read, because the question a reader asks is not
/// "what is this run's context" but "did the run that wrote this agree with mine about the terms my
/// tier depends on" — and that can only be answered by a file that states its terms separately.
///
/// An absent term is an empty string, which is a value like any other: two runs that both passed no
/// rustflags agree about rustflags. An *unstated* term is different and is spelled `None`: the
/// target and the configuration are answers only a located workspace can give, while the inherited
/// environment was not recorded before that term existed. A digest built without one of those
/// answers leaves it open, and a tier that requires it refuses rather than matching on the gap.
/// That is also what an older record — written before a term existed — looks like, which costs it
/// the tiers whose guard it cannot answer and leaves it the two that need no guard.
#[derive(Debug, Default, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ContextDigest {
    /// The feature selection, including the two flags that override it.
    features: String,

    /// The cargo profile.
    profile: String,

    /// The ambient rustflags cargo will read.
    rustflags: String,

    /// The triple the build compiles for, or nothing when this digest does not state one.
    #[serde(default)]
    target: Option<String>,

    /// Cargo configuration and workspace build settings, or nothing when they had not been read yet.
    #[serde(default)]
    config: Option<String>,

    /// The passthrough build arguments.
    extra: String,

    /// The compiler's version string.
    toolchain: String,

    /// This tool's version, mutant identity version, and compiler-evidence policy epoch.
    tool: String,

    /// The test filtering and execution arguments.
    #[serde(default)]
    tests: String,

    /// The policy that turns test execution into a verdict.
    #[serde(default)]
    policy: String,

    /// The ambient environment test binaries inherit, or nothing for an older record.
    #[serde(default)]
    environment: Option<String>,
}

impl ContextDigest {
    // #[gamma::skip(all, reason = "the process-global environment adapter delegates to injected environment-only digest tests")]
    pub(crate) fn from_inherited_environment() -> Self {
        Self::from_environment(&inherited_environment())
    }

    fn from_environment(environment: &[(Vec<u8>, Vec<u8>)]) -> Self {
        Self {
            environment: Some(environment_digest(environment)),
            ..Self::default()
        }
    }

    // #[gamma::skip(all, reason = "the process-global inherited environment is checked through injected digest validation; tests must not mutate it")]
    pub(crate) fn validate_inherited_environment(&self) -> crate::Result<()> {
        self.validate_environment(&environment_digest(&inherited_environment()))
    }

    fn validate_environment(&self, current: &str) -> crate::Result<()> {
        match self.environment.as_deref() {
            Some(saved) if saved == current => Ok(()),
            Some(_) => Err(error!(
                "cannot resume testing: the inherited environment differs from the saved campaign; \
                 restore the original environment or start a new campaign"
            )),
            None => Err(error!(
                "cannot resume testing: the saved campaign did not record its inherited environment; start a new campaign"
            )),
        }
    }

    /// The digest of one term, which is the empty string for a term this digest does not state.
    #[must_use]
    pub fn term(&self, term: Term) -> &str {
        match term {
            Term::Features => &self.features,
            Term::Profile => &self.profile,
            Term::Rustflags => &self.rustflags,
            Term::Target => self.target.as_deref().unwrap_or_default(),
            Term::Config => self.config.as_deref().unwrap_or_default(),
            Term::Extra => &self.extra,
            Term::Toolchain => &self.toolchain,
            Term::Tool => &self.tool,
            Term::Tests => &self.tests,
            Term::Policy => &self.policy,
            Term::Environment => self.environment.as_deref().unwrap_or_default(),
        }
    }

    /// Whether this digest has an answer for a term at all.
    ///
    /// Asked before [`Self::term`] is compared, because the empty string that an unstated term
    /// reads as is also a perfectly good digest of nothing, and the two must not be confused: one
    /// says "no rustflags were set", the other says "nobody has looked".
    #[must_use]
    pub const fn states(&self, term: Term) -> bool {
        match term {
            Term::Target => self.target.is_some(),
            Term::Config => self.config.is_some(),
            Term::Environment => self.environment.is_some(),
            _stated_by_the_command_line => true,
        }
    }

    /// The terms this run and `other` disagree about, in [`Term::ALL`] order.
    ///
    /// Reported rather than merely counted so that a diagnostic can say *which* axis moved. "The
    /// record did not apply" sends a reader looking through their whole configuration; "the
    /// toolchain differs" is something they can act on, or decide not to.
    ///
    /// A term one of the two does not state is not a disagreement to report. It is a difference the
    /// gate does act on — see [`Tier::admits`] — but naming it here would tell a reader that their
    /// target moved when what actually happened is that one of the digests was taken before the
    /// workspace was in hand.
    #[must_use]
    pub fn differences(&self, other: &Self) -> Vec<Term> {
        Term::ALL
            .iter()
            .copied()
            .filter(|term| self.states(*term) && other.states(*term) && self.term(*term) != other.term(*term))
            .collect()
    }

    /// This context with the terms only a located workspace can answer filled in.
    ///
    /// Separate from [`context`] because the two are known at different moments. The command line
    /// settles the features, the profile and the rest before anything has been read from disk,
    /// while the target tables and the profile bodies live in files whose location is the workspace
    /// root — which the record is handed when it is written and when it is read, and not before.
    /// Both sides of every comparison go through here, so the gate compares like with like.
    ///
    /// Public because the gate is not the only caller that has to compare like with like:
    /// [`Self::differences`] skips any term one side leaves unstated, so a caller that reports
    /// *why* the cache did not apply and passes an unresolved digest would silently never name the
    /// configuration — the one axis a reader is least likely to guess at.
    #[must_use]
    pub fn resolved_at(&self, root: &Utf8Path) -> Self {
        let settings = Build::settings(root);
        let parts: Vec<&[u8]> = settings.iter().map(String::as_bytes).collect();

        Self {
            config: Some(term(Term::Config, &parts)),
            ..self.clone()
        }
    }
}

/// What an earlier run observed about each mutant, and what those findings depended on.
///
/// The complete outcome ledger supports explicit post-run promotion commands. Incremental
/// execution reuses only compiler unviability: test outcomes remain durable observations for
/// suppression and hint promotion but never settle a later run.
///
/// Nothing here is discarded wholesale. The file is read whatever context it was written under, and
/// each [`Tier`] decides for itself whether this run agrees with it about the terms that tier
/// depends on. A toolchain bump therefore costs the unviability and keeps the probes and the build
/// order.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct RunRecord {
    /// The format this was written in.
    version: u32,

    /// A digest, term by term, of every policy and toolchain setting that can affect a verdict.
    ///
    /// Features are the reason this exists. A mutant that cannot compile with one feature set may
    /// compile perfectly well with another, so a cache written under `--all-features` says nothing
    /// about a default-features run. Kept per term rather than as one digest so that a tier
    /// depending on some of the terms is not invalidated by the ones it does not depend on.
    context: ContextDigest,

    /// For each source file that holds a recorded mutant, its digest and observed outcomes.
    files: Vec<RecordedFile>,

    /// The mutants selected by the campaign that most recently published this ledger.
    ///
    /// The outcome files can also contain unchanged entries carried from earlier narrow campaigns.
    /// Post-run promotion must distinguish those retained observations from the population whose
    /// checked-in hints the current campaign is allowed to replace. Records written before this
    /// field existed treat every outcome as selected.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    population: Option<Vec<MutantId>>,

    /// Every workspace input Cargo could have consulted before this run started.
    ///
    /// This is intentionally wider than the mutable files. A changed helper, manifest, lockfile,
    /// build script, test or cargo configuration can change a verdict without changing a mutant's
    /// identity, so any difference rejects every carried outcome.
    #[serde(default)]
    inputs: WorkspaceSnapshot,

    /// Workspace package roots whose contents can affect each package's compilation.
    #[serde(default)]
    compilation_roots: HashMap<String, Vec<Utf8PathBuf>>,

    /// What caught each mutant last time, so the sweep can try that test first.
    ///
    /// Outside [`Self::files`], and deliberately: a verdict is *believed*, so it is gated on the
    /// build context and on the digest of the file it was found in. A hint is never believed. Every
    /// one of them is a guess the run immediately checks by running the named test, and a guess
    /// that does not convict costs one filtered process and is thrown away. Nothing here can move a
    /// verdict, so nothing here needs invalidating — and invalidating it would only make the map
    /// cold on exactly the runs, after an edit or a feature change, where it is worth the most.
    #[serde(default)]
    hints: HashMap<MutantId, Killer>,

    /// Score-neutral knowledge shared with the checked-in hints artifact.
    #[serde(default)]
    generalized: GeneralizedHints,

    #[serde(skip)]
    replace_knowledge: bool,
}

/// The test that caught a mutant, and the binary it lives in.
///
/// The binary is named by package and a stable kind-qualified target rather than by path because a
/// path is not stable across runs: the binaries a run judges live in a scratch tree that is rebuilt
/// each time, so a recorded path would miss every time and the map would be permanently cold.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Killer {
    /// The package whose test binary caught it.
    pub package: String,

    /// The cargo target within that package.
    pub target: String,

    /// The test the harness named when it failed.
    pub test: String,
}

impl Killer {
    /// Whether this names the given binary.
    #[must_use]
    pub fn names(&self, package: &str, target: &str) -> bool {
        self.package == package
            && (self.target == target || target.rsplit_once(':').is_some_and(|(_, target_name)| self.target == target_name))
    }
}

/// Schema version for generalized, score-neutral hint tiers.
pub const GENERALIZED_HINTS_VERSION: u32 = 3;

/// Durable generalized knowledge that can only affect execution order.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct GeneralizedHints {
    /// Version of these optional tiers, independent of the enclosing record.
    pub version: u32,

    /// Ranked exact test candidates for stable `(file, item)` identities.
    pub items: Vec<ItemHints>,

    /// Ranked test binaries for stable source files.
    pub binaries: Vec<FileBinaryHints>,

    /// Interned test sets used by `reach`.
    pub test_sets: Vec<Vec<Killer>>,

    /// Stable mutation sites mapped to an interned set of reaching tests.
    pub reach: Vec<ReachCluster>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct LegacyGeneralizedHints {
    version: u32,
    #[serde(default)]
    items: Vec<ItemHints>,
    #[serde(default)]
    binaries: Vec<FileBinaryHints>,
    #[serde(default)]
    test_sets: Vec<Vec<Killer>>,
    #[serde(default)]
    reach: Vec<ReachCluster>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CompactGeneralizedHints {
    version: u32,
    killers: Vec<Killer>,
    binary_identities: Vec<BinaryHint>,
    #[serde(default)]
    items: Vec<CompactItemHints>,
    #[serde(default)]
    binaries: Vec<CompactFileBinaryHints>,
    #[serde(default)]
    test_sets: Vec<Vec<u32>>,
    #[serde(default)]
    reach: Vec<ReachCluster>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CompactItemHints {
    file: Utf8PathBuf,
    item: String,
    candidates: Vec<RankedHint<u32>>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CompactFileBinaryHints {
    file: Utf8PathBuf,
    candidates: Vec<RankedHint<u32>>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum GeneralizedHintsWire {
    Compact(CompactGeneralizedHints),
    Legacy(LegacyGeneralizedHints),
}

impl Serialize for GeneralizedHints {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let compact = CompactGeneralizedHints::from(self);

        compact.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for GeneralizedHints {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use serde::de::Error as _;

        match GeneralizedHintsWire::deserialize(deserializer)? {
            GeneralizedHintsWire::Compact(compact) => Self::try_from(compact).map(Self::migrated).map_err(D::Error::custom),
            GeneralizedHintsWire::Legacy(legacy) => Ok(Self {
                version: legacy.version,
                items: legacy.items,
                binaries: legacy.binaries,
                test_sets: legacy.test_sets,
                reach: legacy.reach,
            }
            .migrated()),
        }
    }
}

impl From<&GeneralizedHints> for CompactGeneralizedHints {
    fn from(hints: &GeneralizedHints) -> Self {
        let mut killers: Vec<Killer> = hints
            .items
            .iter()
            .flat_map(|item| item.candidates.iter().map(|ranked| ranked.candidate.clone()))
            .chain(hints.test_sets.iter().flatten().cloned())
            .collect();
        killers.sort_by(compare_killers);
        killers.dedup();

        let mut binary_identities: Vec<BinaryHint> = hints
            .binaries
            .iter()
            .flat_map(|file| file.candidates.iter().map(|ranked| ranked.candidate.clone()))
            .collect();
        binary_identities.sort_by(compare_binaries);
        binary_identities.dedup();

        let items = hints
            .items
            .iter()
            .map(|item| CompactItemHints {
                file: item.file.clone(),
                item: item.item.clone(),
                candidates: item
                    .candidates
                    .iter()
                    .map(|ranked| ranked.map_candidate(index_of(&killers, &ranked.candidate, compare_killers)))
                    .collect(),
            })
            .collect();
        let binaries = hints
            .binaries
            .iter()
            .map(|file| CompactFileBinaryHints {
                file: file.file.clone(),
                candidates: file
                    .candidates
                    .iter()
                    .map(|ranked| ranked.map_candidate(index_of(&binary_identities, &ranked.candidate, compare_binaries)))
                    .collect(),
            })
            .collect();
        let test_sets = hints
            .test_sets
            .iter()
            .map(|tests| tests.iter().map(|killer| index_of(&killers, killer, compare_killers)).collect())
            .collect();

        Self {
            version: hints.version,
            killers,
            binary_identities,
            items,
            binaries,
            test_sets,
            reach: hints.reach.clone(),
        }
    }
}

impl TryFrom<CompactGeneralizedHints> for GeneralizedHints {
    type Error = &'static str;

    fn try_from(compact: CompactGeneralizedHints) -> Result<Self, Self::Error> {
        let items: Vec<ItemHints> = compact
            .items
            .into_iter()
            .map(|item| {
                Ok(ItemHints {
                    file: item.file,
                    item: item.item,
                    candidates: item
                        .candidates
                        .into_iter()
                        .map(|ranked| ranked.try_map_candidate(&compact.killers))
                        .collect::<Result<_, _>>()?,
                })
            })
            .collect::<Result<_, &'static str>>()?;
        let binaries: Vec<FileBinaryHints> = compact
            .binaries
            .into_iter()
            .map(|file| {
                Ok(FileBinaryHints {
                    file: file.file,
                    candidates: file
                        .candidates
                        .into_iter()
                        .map(|ranked| ranked.try_map_candidate(&compact.binary_identities))
                        .collect::<Result<_, _>>()?,
                })
            })
            .collect::<Result<_, &'static str>>()?;
        let test_sets = compact
            .test_sets
            .into_iter()
            .map(|tests| {
                tests
                    .into_iter()
                    .map(|index| pool_entry(&compact.killers, index))
                    .collect::<Result<_, _>>()
            })
            .collect::<Result<_, _>>()?;

        Ok(Self {
            version: compact.version,
            items,
            binaries,
            test_sets,
            reach: compact.reach,
        })
    }
}

fn compare_killers(left: &Killer, right: &Killer) -> core::cmp::Ordering {
    (&left.package, &left.target, &left.test).cmp(&(&right.package, &right.target, &right.test))
}

fn compare_binaries(left: &BinaryHint, right: &BinaryHint) -> core::cmp::Ordering {
    (&left.package, &left.target).cmp(&(&right.package, &right.target))
}

fn index_of<T>(pool: &[T], entry: &T, compare: impl Fn(&T, &T) -> core::cmp::Ordering) -> u32 {
    let index = pool
        .binary_search_by(|known| compare(known, entry))
        .expect("the identity pool was built from every referenced entry");

    u32::try_from(index).expect("an identity index cannot exceed the number of entries retained in the bounded artifact")
}

fn pool_entry<T: Clone>(pool: &[T], index: u32) -> Result<T, &'static str> {
    usize::try_from(index)
        .ok()
        .and_then(|index| pool.get(index))
        .cloned()
        .ok_or("generalized hints reference an identity outside their pool")
}

impl GeneralizedHints {
    fn migrated(mut self) -> Self {
        fn reset<T>(candidate: &mut RankedHint<T>) {
            candidate.seeds = candidate.seeds.max(1);
            candidate.hits = 0;
            candidate.misses = 0;
            candidate.measured_ms = 0;
            candidate.samples = 0;
        }

        match self.version {
            1 => {
                for candidate in self.items.iter_mut().flat_map(|item| &mut item.candidates) {
                    reset(candidate);
                }
                for candidate in self.binaries.iter_mut().flat_map(|file| &mut file.candidates) {
                    reset(candidate);
                }
            }
            2 => {}
            _ => return self,
        }
        self.version = GENERALIZED_HINTS_VERSION;
        self
    }

    /// Returns these tiers only when their schema is understood.
    #[must_use]
    pub fn supported(&self) -> Option<&Self> {
        (self.version == GENERALIZED_HINTS_VERSION
            && self
                .reach
                .iter()
                .all(|cluster| usize::try_from(cluster.test_set).is_ok_and(|index| index < self.test_sets.len())))
        .then_some(self)
    }

    /// Returns an empty, supported collection.
    #[must_use]
    pub const fn empty_supported() -> Self {
        Self {
            version: GENERALIZED_HINTS_VERSION,
            items: Vec::new(),
            binaries: Vec::new(),
            test_sets: Vec::new(),
            reach: Vec::new(),
        }
    }

    /// Whether no generalized tier contains an entry.
    #[must_use]
    // #[gamma::skip(all, reason = "emptiness is the conjunction of all independently tested record sections; partial states are covered by record serialization tests")]
    pub fn is_empty(&self) -> bool {
        self.items.is_empty() && self.binaries.is_empty() && self.reach.is_empty()
    }

    /// Incorporates newer score-neutral knowledge without dropping unrelated item and file hints.
    pub(crate) fn merge_from(&mut self, newer: Self) {
        if newer.supported().is_none() {
            return;
        }
        if self.supported().is_none() {
            *self = Self::empty_supported();
        }
        let items: HashMap<_, _> = newer
            .items
            .iter()
            .enumerate()
            .map(|(index, item)| ((item.file.as_path(), item.item.as_str()), index))
            .collect();
        self.items
            .retain(|item| !items.contains_key(&(item.file.as_path(), item.item.as_str())));
        let keep = newer
            .items
            .iter()
            .enumerate()
            .map(|(index, item)| items.get(&(item.file.as_path(), item.item.as_str())) == Some(&index))
            .collect::<Vec<_>>();
        drop(items);
        self.items
            .extend(newer.items.into_iter().zip(keep).filter(|(_, keep)| *keep).map(|(item, _)| item));
        let binaries: HashMap<_, _> = newer
            .binaries
            .iter()
            .enumerate()
            .map(|(index, binary)| (binary.file.as_path(), index))
            .collect();
        self.binaries.retain(|binary| !binaries.contains_key(binary.file.as_path()));
        let keep = newer
            .binaries
            .iter()
            .enumerate()
            .map(|(index, binary)| binaries.get(binary.file.as_path()) == Some(&index))
            .collect::<Vec<_>>();
        drop(binaries);
        self.binaries.extend(
            newer
                .binaries
                .into_iter()
                .zip(keep)
                .filter(|(_, keep)| *keep)
                .map(|(binary, _)| binary),
        );
        if !newer.reach.is_empty() {
            self.test_sets = newer.test_sets;
            self.reach = newer.reach;
        }
    }
}

/// One ranked candidate and its score-neutral observations.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RankedHint<T> {
    pub candidate: T,
    /// Exact kills or reach observations that made this candidate eligible for exploration.
    #[serde(default)]
    pub seeds: u32,
    /// Kills produced when this candidate was transferred to another mutant.
    pub hits: u32,
    /// Misses produced when this candidate was transferred to another mutant.
    pub misses: u32,
    pub measured_ms: u64,
    pub samples: u32,
    pub order: u64,
}

impl<T> RankedHint<T> {
    fn map_candidate<U>(&self, candidate: U) -> RankedHint<U> {
        RankedHint {
            candidate,
            seeds: self.seeds,
            hits: self.hits,
            misses: self.misses,
            measured_ms: self.measured_ms,
            samples: self.samples,
            order: self.order,
        }
    }
}

impl RankedHint<u32> {
    fn try_map_candidate<T: Clone>(self, pool: &[T]) -> Result<RankedHint<T>, &'static str> {
        Ok(RankedHint {
            candidate: pool_entry(pool, self.candidate)?,
            seeds: self.seeds,
            hits: self.hits,
            misses: self.misses,
            measured_ms: self.measured_ms,
            samples: self.samples,
            order: self.order,
        })
    }
}

/// Ranked exact test candidates for one enclosing item.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ItemHints {
    pub file: Utf8PathBuf,
    pub item: String,
    pub candidates: Vec<RankedHint<Killer>>,
}

/// Stable identity of a test binary.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BinaryHint {
    pub package: String,
    pub target: String,
}

/// Ranked test-binary candidates for one source file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct FileBinaryHints {
    pub file: Utf8PathBuf,
    pub candidates: Vec<RankedHint<BinaryHint>>,
}

/// Stable identity of a mutation site, independent of its generated mutant id.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SiteIdentity {
    pub file: Utf8PathBuf,
    pub item: String,
    pub mutator: String,
    /// The stable engine-owned digest of the normalized site text.
    ///
    /// The field keeps its internal name so execution code does not need a schema concern, but the
    /// wire form is `digest` and never persists source text.
    pub normalized_text: String,
    pub occurrence: u32,
}

impl SiteIdentity {
    /// Builds the stable site identity used by reach clusters.
    #[must_use]
    pub fn from_mutant(mutant: &Mutant) -> Self {
        let normalized = normalize_site_text(&mutant.original);

        Self {
            file: mutant.file.to_path_buf(),
            item: mutant.item_path.to_string(),
            mutator: mutant.mutator.to_string(),
            normalized_text: format!("{:032x}", crate::model::site_key(&mutant.item_path, &mutant.mutator, &normalized)),
            occurrence: mutant.occurrence,
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SiteIdentityWire {
    file: Utf8PathBuf,
    item: String,
    mutator: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    digest: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    normalized_text: Option<String>,
    occurrence: u32,
}

impl Serialize for SiteIdentity {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        SiteIdentityWire {
            file: self.file.clone(),
            item: self.item.clone(),
            mutator: self.mutator.clone(),
            digest: Some(self.normalized_text.clone()),
            normalized_text: None,
            occurrence: self.occurrence,
        }
        .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for SiteIdentity {
    #[cfg_attr(coverage_nightly, coverage(off))]
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use serde::de::Error as _;

        let wire = SiteIdentityWire::deserialize(deserializer)?;
        let digest = match (wire.digest, wire.normalized_text) {
            (Some(digest), None) => digest,
            (None, Some(normalized)) => format!(
                "{:032x}",
                crate::model::site_key(&wire.item, &wire.mutator, &normalize_site_text(&normalized))
            ),
            (Some(_), Some(_)) => return Err(D::Error::custom("site identity contains both digest and normalizedText")),
            (None, None) => return Err(D::Error::custom("site identity contains neither digest nor normalizedText")),
        };

        Ok(Self {
            file: wire.file,
            item: wire.item,
            mutator: wire.mutator,
            normalized_text: digest,
            occurrence: wire.occurrence,
        })
    }
}

/// One stable site's reference to an interned reach set.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ReachCluster {
    pub site: SiteIdentity,
    pub test_set: u32,
}

/// The recorded mutants of one source file, and the digest of the file they were judged in.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct RecordedFile {
    /// Workspace-relative path, as the mutants spell it.
    path: Utf8PathBuf,

    /// The workspace package this file belongs to.
    #[serde(default)]
    package: String,

    /// A digest of the file's bytes as they were when these outcomes were observed.
    digest: String,

    /// The file's length in bytes when those outcomes were observed.
    ///
    /// A cheap rejection ahead of the digest: a file of a different length is certainly a different
    /// file, and saying so costs a `stat` where the digest costs a full read. It can only reject —
    /// a matching length still has to be hashed, because two different files of the same length are
    /// ordinary rather than exotic, and accepting one would drop a mutant that might have survived
    /// out of the denominator.
    size: u64,

    /// What this run settled about the mutants in this file.
    mutants: Vec<Entry>,
}

/// One mutant's settled verdict, as the run that reached it left it.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Entry {
    /// The mutant's content-addressed id.
    id: MutantId,

    /// The verdict that was reached.
    outcome: Outcome,

    /// The bounded normalized compiler reason for an unviable mutant.
    ///
    /// Optional so version-ten records written before this field remain readable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    compiler_reason: Option<String>,

    /// Whether this entry belongs to the incremental verdict cache as well as the outcome ledger.
    #[serde(default = "yes")]
    reusable: bool,

    /// The test that did the killing, when one did.
    ///
    /// Written for the same reason the JSON report carries `killedBy`: the mutant's identity hashes
    /// the file, the item path, the mutator and the replacement, none of which change when somebody
    /// deletes the test that caught it. Without a name to check, a kill cannot be revalidated and
    /// must not be carried.
    ///
    /// Distinct from the entry in [`RunRecord::hints`], which names the same test for a different
    /// purpose and on different terms: this one is evidence the verdict is still true, that one is a
    /// guess about where to look first.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    killed_by: Option<String>,

    /// Full identity of the test that did the killing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    killer: Option<Killer>,

    /// The workspace-relative file that declared `killed_by` before execution.
    ///
    /// The name alone is insufficient: moving a test with the same qualified name to another file
    /// can change which target Cargo builds and what it links. This is present only when the
    /// pre-execution scan could identify one unambiguously.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    killer_file: Option<Utf8PathBuf>,

    /// What the mutant cost to judge, in milliseconds.
    #[serde(default)]
    elapsed_ms: u64,

    /// Existing source policy at the time of discovery.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    suppression: Option<crate::model::Suppression>,

    /// Source identity and location needed by commands that promote persisted outcomes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    site: Option<RecordedSite>,

    /// Outcome of rechecking a timed-out mutant under `--recheck-timeouts`, when run.
    ///
    /// Optional so records written before this field remain readable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    timeout_recheck: Option<TimeoutRecheck>,
}

/// Durable source identity for one recorded outcome.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct RecordedSite {
    pub(crate) mutator: String,
    pub(crate) item: String,
    pub(crate) digest: String,
    pub(crate) occurrence: u32,
    pub(crate) replacement_index: u32,
    pub(crate) original: String,
    pub(crate) replacement: String,
    pub(crate) shape: crate::ops::collect::Shape,
    pub(crate) span_start: usize,
    pub(crate) span_end: usize,
    pub(crate) line: usize,
    pub(crate) end_line: usize,
    pub(crate) column: usize,
}

/// One complete persisted outcome, including the source generation that located it.
#[derive(Debug, Clone)]
pub(crate) struct RecordedOutcome {
    pub(crate) id: MutantId,
    pub(crate) outcome: Outcome,
    pub(crate) file: Utf8PathBuf,
    pub(crate) package: String,
    pub(crate) file_digest: String,
    pub(crate) suppression: Option<crate::model::Suppression>,
    pub(crate) site: Option<RecordedSite>,
    pub(crate) timeout_recheck: Option<TimeoutRecheck>,
}

#[derive(Debug)]
enum UpdateLoadError {
    UnsupportedVersion { path: Utf8PathBuf, version: u64 },
    Read { path: Utf8PathBuf, cause: io::Error },
    TooLarge { path: Utf8PathBuf },
}

impl Display for UpdateLoadError {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedVersion { path, version } => {
                write!(
                    f,
                    "`{path}` has unsupported version {version}; expected {VERSION}; move this file to a separate archive path \
                     to preserve its evidence, then retry (use `--resume-testing` if testing already finished), \
                     or use a compatible cargo-gamma version"
                )
            }
            Self::Read { path, cause } => write!(f, "`{path}` could not be read: {cause}"),
            Self::TooLarge { path } => write!(f, "`{path}` is larger than the {} bytes cargo-gamma will retain", input::MAX_BYTES),
        }
    }
}

impl StdError for UpdateLoadError {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        match self {
            Self::Read { cause, .. } => Some(cause),
            Self::UnsupportedVersion { .. } | Self::TooLarge { .. } => None,
        }
    }
}

#[derive(Deserialize)]
struct RecordVersion {
    version: u64,
}

/// Every recorded verdict in a [`RunRecord`], with files in stored order and entries within each
/// file in stored order.
///
/// Returned by [`RunRecord::iter`], and by `IntoIterator` on `&RunRecord`. Named rather than
/// returned as `impl Iterator` so that `&RunRecord` can name it as its `IntoIter`, which is what
/// lets a `for` loop over a record work.
#[derive(Debug, Clone)]
pub struct Entries<'a> {
    files: Iter<'a, RecordedFile>,

    /// The iterator over entries in the current file, absent before the first file is reached.
    mutants: Option<Iter<'a, Entry>>,
}

impl<'a> Iterator for Entries<'a> {
    type Item = (&'a str, Outcome);

    fn next(&mut self) -> Option<Self::Item> {
        if let Some(entry) = self.mutants.as_mut().and_then(Iterator::next) {
            return Some((entry.id.as_str(), entry.outcome));
        }

        for file in self.files.by_ref() {
            let mut mutants = file.mutants.iter();

            if let Some(entry) = mutants.next() {
                self.mutants = Some(mutants);

                return Some((entry.id.as_str(), entry.outcome));
            }
        }

        None
    }
}

impl<'a> IntoIterator for &'a RunRecord {
    type Item = (&'a str, Outcome);
    type IntoIter = Entries<'a>;

    #[inline]
    #[cfg_attr(coverage_nightly, coverage(off))]
    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

/// Whether an outcome is safe to reuse without executing the mutant.
///
/// Test outcomes are observations, not proof that the suite is deterministic. Recording only
/// compiler unviability ensures a cached observation can never contribute detection credit.
const fn settled_verdict(outcome: Outcome) -> bool {
    matches!(outcome, Outcome::CompileError)
}

fn safe_relative_path(path: &Utf8Path) -> bool {
    !path.as_str().is_empty() && path.components().all(|component| matches!(component, Utf8Component::Normal(_)))
}

fn normalize_compilation_roots(roots: &mut Vec<Utf8PathBuf>) {
    roots.sort();
    roots.dedup();
}

impl RunRecord {
    /// Refuses an update that would discard readable evidence from a different record format.
    pub(crate) fn validate_update(base: &Utf8Path) -> crate::Result<()> {
        Self::load_for_update(base, FILE)
            .map(|_| ())
            .map_err(|failure| crate::error::error!("refusing to overwrite campaign state `{}`", base.join(FILE)).caused_by(failure))
    }

    /// Captures the workspace before it is copied or executed.
    #[cfg(test)]
    #[must_use]
    fn snapshot(root: &Utf8Path, scratch_base: &Utf8Path) -> WorkspaceSnapshot {
        WorkspaceSnapshot::capture(root, &[scratch_base.to_path_buf()])
    }

    /// Captures a workspace together with local path dependencies Cargo resolves outside it.
    #[must_use]
    pub(crate) fn snapshot_with_external(
        root: &Utf8Path,
        scratch_base: &Utf8Path,
        external_roots: &[Utf8PathBuf],
        untracked_build_script_inputs: bool,
    ) -> WorkspaceSnapshot {
        WorkspaceSnapshot::capture_with_external(root, &[scratch_base.to_path_buf()], external_roots, untracked_build_script_inputs)
    }

    /// Reads the record, or returns an empty one.
    ///
    /// Every failure is an empty cache rather than an error. A cache that cannot be read has cost
    /// the run nothing but the time it takes to rebuild, which is the property that lets it be
    /// deleted, corrupted or written by a different version without anyone having to care.
    ///
    /// The build context is not checked here, because there is no longer one answer to check it
    /// against: each [`Tier`] names the terms it depends on, and [`Self::settled`],
    /// [`Self::probes`] and [`Self::ordering`] apply their own. A file written under another
    /// toolchain is a real record with a smaller usable part, not a foreign one.
    #[must_use]
    pub fn load(base: &Utf8Path) -> Self {
        Self::load_raw(base).unwrap_or_default()
    }

    /// Reads score-neutral learning retained by an incomplete incremental sweep.
    #[must_use]
    pub(crate) fn load_incomplete(base: &Utf8Path) -> Self {
        Self::load_raw_from(base, INCOMPLETE_FILE).unwrap_or_default()
    }

    /// Reads a campaign record for an explicit state-consuming command.
    ///
    /// Unlike cache adoption, these commands were requested specifically to act on the record, so
    /// absence, corruption, oversize input, and unsupported versions are errors rather than a cold
    /// cache.
    #[cfg_attr(coverage_nightly, coverage(off))]
    pub(crate) fn load_required(base: &Utf8Path) -> crate::Result<Self> {
        let path = base.join(FILE);
        let file = File::open(&path).map_err(|cause| crate::error::error!("could not read campaign state `{path}`").caused_by(cause))?;
        let text = input::text(file)
            .map_err(|cause| crate::error::error!("could not read campaign state `{path}`").caused_by(cause))?
            .ok_or_else(|| crate::error::error!("campaign state `{path}` exceeds the supported size"))?;
        let record: Self =
            serde_json::from_str(&text).map_err(|cause| crate::error::error!("campaign state `{path}` is invalid").caused_by(cause))?;

        if record.version != VERSION {
            return Err(crate::error::error!(
                "campaign state `{path}` has unsupported version {}; expected {VERSION}",
                record.version
            ));
        }
        if !record.paths_are_workspace_relative() {
            return Err(crate::error::error!(
                "campaign state `{path}` contains a source path outside the selected workspace"
            ));
        }

        Ok(record)
    }

    /// Reads the record from disk, or nothing when it is absent, unreadable or a foreign format.
    fn load_raw(base: &Utf8Path) -> Option<Self> {
        Self::load_raw_from(base, FILE)
    }

    fn load_raw_from(base: &Utf8Path, file: &str) -> Option<Self> {
        let text = input::text(File::open(base.join(file)).ok()?).ok()??;
        let record = serde_json::from_str::<Self>(&text).ok()?;

        (record.version == VERSION && record.paths_are_workspace_relative()).then_some(record)
    }

    fn load_for_update(base: &Utf8Path, file: &str) -> Result<Option<Self>, UpdateLoadError> {
        let path = base.join(file);
        let input = match File::open(&path) {
            Ok(input) => input,
            Err(cause) if cause.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(cause) => return Err(UpdateLoadError::Read { path, cause }),
        };
        let text = input::text(input)
            .map_err(|cause| UpdateLoadError::Read { path: path.clone(), cause })?
            .ok_or_else(|| UpdateLoadError::TooLarge { path: path.clone() })?;

        // A version-only pass preserves readable foreign contracts without materializing the
        // complete document as a generic JSON tree. Inputs that establish no version remain
        // replaceable as corrupt state.
        if let Ok(header) = serde_json::from_str::<RecordVersion>(&text)
            && header.version != u64::from(VERSION)
        {
            return Err(UpdateLoadError::UnsupportedVersion {
                path,
                version: header.version,
            });
        }

        Ok(serde_json::from_str::<Self>(&text)
            .ok()
            // #[gamma::skip(logical.and_remove_left, reason = "the version-only pass above already returned an error for every successfully parsed foreign version; full-record deserialization reads the same version field")]
            .filter(|record| record.version == VERSION && record.paths_are_workspace_relative()))
    }

    /// What caught each mutant last time, whatever this run's build context is.
    ///
    /// No context is checked: a probe from another feature set is a wasted test process rather than
    /// a wrong verdict, while discarding it would make the map cold on the runs it is worth the most
    /// on.
    #[must_use]
    pub const fn probes(&self) -> &HashMap<MutantId, Killer> {
        &self.hints
    }

    /// Generalized ordering knowledge, empty when this record carries an unsupported tier version.
    #[must_use]
    pub fn generalized(&self) -> GeneralizedHints {
        self.generalized
            .supported()
            .cloned()
            .unwrap_or_else(GeneralizedHints::empty_supported)
    }

    /// Every verdict the record holds, paired with the mutant it belongs to.
    ///
    /// Named `iter` rather than for what it yields, because that is the spelling a caller looks
    /// for first: this is the record's one iteration entry point, and a domain noun would hide it.
    /// `&RunRecord` implements [`IntoIterator`] over the same items, so a `for` loop reaches them
    /// without naming a method at all.
    ///
    /// Offered without any invalidation of its own, because the callers are the tiers that need
    /// none: the artifact promotion, which admits only what cannot move a score, and the build
    /// order. Anything that *believes* a verdict goes through [`Self::settled`] instead, which
    /// applies both the source digest and the tier's context terms.
    #[must_use]
    pub fn iter(&self) -> Entries<'_> {
        Entries {
            files: self.files.iter(),
            mutants: None,
        }
    }

    /// Every persisted campaign outcome with its source identity.
    #[must_use]
    pub(crate) fn outcomes(&self) -> Vec<RecordedOutcome> {
        self.files
            .iter()
            .flat_map(|file| {
                file.mutants.iter().map(|entry| RecordedOutcome {
                    id: entry.id.clone(),
                    outcome: entry.outcome,
                    file: file.path.clone(),
                    package: file.package.clone(),
                    file_digest: file.digest.clone(),
                    suppression: entry.suppression.clone(),
                    site: entry.site.clone(),
                    timeout_recheck: entry.timeout_recheck,
                })
            })
            .collect()
    }

    fn selected(&self, id: &MutantId) -> bool {
        self.population
            .as_ref()
            .is_none_or(|population| population.binary_search(id).is_ok())
    }

    /// Score-neutral promotion entries with their persisted workspace-relative paths.
    #[must_use]
    pub(crate) fn promotion_entries(&self) -> Vec<(Utf8PathBuf, MutantId, Outcome)> {
        self.files
            .iter()
            .flat_map(|file| {
                file.mutants
                    .iter()
                    .filter(|entry| self.selected(&entry.id))
                    .map(|entry| (file.path.clone(), entry.id.clone(), entry.outcome))
            })
            .collect()
    }

    /// Whether this record holds anything that the [`Tier::Unviability`] rules govern.
    ///
    /// Asked so that a run can tell the reader which term of the context cost it the cache, and stay
    /// quiet when the record held no unviability to lose in the first place.
    #[must_use]
    // #[gamma::skip(all, reason = "unviability presence is asserted over empty, mixed, and compile-error records; iterator mutations duplicate that truth table")]
    pub fn holds_unviability(&self) -> bool {
        self.files
            .iter()
            .flat_map(|file| file.mutants.iter())
            .any(|entry| entry.outcome == Outcome::CompileError)
    }

    /// The exact mutant identities this record saw fail to compile.
    ///
    /// [`Tier::Ordering`] requires no term of the context and no source digest, which is what
    /// separates it from [`Self::settled`]. Campaigns import these identities once when
    /// initializing their explicit compiler-exclusion inventory; that inventory, rather than
    /// a speculative compiler probe, decides whether a historical failure is excluded.
    #[must_use]
    // #[gamma::skip(all, reason = "ordering is normalized and deduplicated for deterministic cache output, which is asserted by record round-trip tests")]
    pub fn ordering(&self) -> Vec<&str> {
        let mut ids: Vec<&str> = self
            .iter()
            .filter(|(_id, outcome)| *outcome == Outcome::CompileError)
            .map(|(id, _outcome)| id)
            .collect();

        // Sorted so that two runs over the same record hand the build the same order. The build
        // itself keys by ordinal, but a hint set that iterated a map would still make the reported
        // counts and any future tie-break depend on hash order.
        ids.sort_unstable();
        ids.dedup();

        ids
    }

    /// The context this record was written under, which is provenance rather than a gate.
    #[must_use]
    #[cfg_attr(coverage_nightly, coverage(off))]
    pub const fn context(&self) -> &ContextDigest {
        &self.context
    }

    /// Replaces the hints in the record on disk, leaving every verdict where it is.
    ///
    /// Written by the sweep rather than at the end of the run, and written even when the sweep
    /// failed: a run that stopped partway still learned which test caught every mutant it got to,
    /// and discarding that would make an abandoned run cost the next one as much as it cost this
    /// one.
    ///
    /// A failure is reported as a deferred note rather than failing the run.
    pub fn store_probes(base: &Utf8Path, probes: &HashMap<MutantId, Killer>) {
        Self::store_knowledge(base, probes, None);
    }

    /// Replaces exact probes and, when supplied, generalized hints in one atomic record update.
    pub fn store_knowledge(base: &Utf8Path, probes: &HashMap<MutantId, Killer>, generalized: Option<&GeneralizedHints>) {
        Self::store_knowledge_at(base, FILE, probes, generalized);
    }

    pub(crate) fn store_incomplete_knowledge(base: &Utf8Path, probes: &HashMap<MutantId, Killer>, generalized: Option<&GeneralizedHints>) {
        Self::store_knowledge_at(base, INCOMPLETE_FILE, probes, generalized);
    }

    /// Publishes compiler-confirmed outcomes from a campaign that did not reach completion.
    ///
    /// The incomplete record is deliberately narrower than a completed campaign record: pending,
    /// ignored, and test-derived outcomes carry no evidence that a later run may consume. Existing
    /// score-neutral probe learning is retained because the sweep may have written it independently.
    pub fn store_incomplete_convergence(&self, base: &Utf8Path) -> crate::Result<Self> {
        self.store_incomplete_with(base, Self::load_for_update)
    }

    /// Applies incomplete-evidence rules with a supplied prior-record loader.
    fn store_incomplete_with(
        &self,
        base: &Utf8Path,
        load: impl FnOnce(&Utf8Path, &str) -> Result<Option<Self>, UpdateLoadError>,
    ) -> crate::Result<Self> {
        let earlier = load(base, INCOMPLETE_FILE)
            .map_err(|failure| {
                crate::error::error!(
                    "refusing to overwrite incomplete campaign learning `{}`",
                    base.join(INCOMPLETE_FILE)
                )
                .caused_by(failure)
            })?
            .unwrap_or_default();
        let mut merged = self.absorbing(&earlier, false);

        for file in &mut merged.files {
            file.mutants.retain(|entry| entry.outcome == Outcome::CompileError);
        }
        merged.files.retain(|file| !file.mutants.is_empty());
        let text = serde_json::to_string(&merged).expect("RunRecord serializers emit only JSON-compatible values");

        crate::elements::write(&base.join(INCOMPLETE_FILE), &text)
            .map_err(|cause| crate::error::error!("could not save incomplete compiler learning").caused_by(cause))?;

        Ok(merged)
    }

    #[cfg_attr(coverage_nightly, coverage(off))]
    fn store_knowledge_at(base: &Utf8Path, file: &str, probes: &HashMap<MutantId, Killer>, generalized: Option<&GeneralizedHints>) {
        let mut record = match Self::load_for_update(base, file) {
            Ok(record) => record.unwrap_or_default(),
            Err(failure) => {
                crate::notes::note(format!("did not overwrite campaign state: {failure}"));
                return;
            }
        };

        record.version = VERSION;
        record.hints.clone_from(probes);
        if let Some(generalized) = generalized {
            record.generalized.clone_from(generalized);
        }

        let Ok(text) = serde_json::to_string(&record) else {
            return;
        };

        if let Err(failure) = crate::elements::write(&base.join(file), &text) {
            crate::notes::note(format!("could not save run-record hints: {failure}"));
        }
    }

    pub(crate) fn replace_knowledge(&mut self, probes: HashMap<MutantId, Killer>, generalized: GeneralizedHints) {
        self.hints = probes;
        self.generalized = generalized;
        self.replace_knowledge = true;
    }

    /// What this record settles, given the sources as they are now and how far it is believed.
    ///
    /// A changed workspace input contributes nothing. The pre-execution snapshot covers every
    /// workspace file Cargo can consult, so a changed helper, manifest, lockfile, build script,
    /// cargo configuration or test rejects the whole record rather than rebinding an old outcome
    /// to new bytes.
    ///
    /// The other invalidation is the build context, applied per tier rather than to the file as a
    /// whole. Both tiers require every applicable term: compiler and execution-policy changes can
    /// alter verdicts as surely as source changes can.
    ///
    /// The run's context is resolved against `root` before either tier is asked, because the terms
    /// that describe the workspace's own settings are the ones a caller cannot have filled in: it
    /// built its context from a command line, and this is the first place the workspace is known.
    /// The recorded side was resolved the same way when it was written.
    ///
    /// Deliberately conservative in one direction only. A file that cannot be read now is treated
    /// as changed, so its mutants are re-tried; the cost of that is time, and the cost of the other
    /// choice is signal.
    ///
    /// Returns the verdicts alongside the number of kills that were refused because the test that
    /// did the killing is no longer declared anywhere in the workspace. The file digest cannot
    /// catch that: a kill is a claim about the suite, and the suite is not the file the mutant
    /// lives in.
    #[must_use]
    pub fn settled(
        &self,
        root: &Utf8Path,
        trust: Trust,
        killers: &Killers,
        context: &ContextDigest,
    ) -> (HashMap<MutantId, Outcome>, usize) {
        let current_inputs = self.inputs.recapture(root);
        let (settled, declined) = self.settled_against(root, trust, killers, context, &current_inputs);
        (settled.into_iter().map(|(id, settled)| (id, settled.outcome)).collect(), declined)
    }

    // #[gamma::skip(all, reason = "record settlement combines persisted workspace snapshots and current filesystem state; its observable cache decisions are covered by end-to-end record tests")]
    #[cfg_attr(coverage_nightly, coverage(off))]
    pub(crate) fn settled_against(
        &self,
        root: &Utf8Path,
        trust: Trust,
        killers: &Killers,
        context: &ContextDigest,
        current_inputs: &WorkspaceSnapshot,
    ) -> (HashMap<MutantId, Settled>, usize) {
        let mut settled = HashMap::default();
        let mut declined = 0;

        if !current_inputs.is_complete() {
            return (settled, declined);
        }

        let workspace_unchanged = self.inputs == *current_inputs;
        let current = context.resolved_at(root);
        let unviability = Tier::Unviability.admits(&self.context, &current);
        let verdicts = Tier::Verdict.admits(&self.context, &current);

        if !(unviability || verdicts && workspace_unchanged) {
            return (settled, declined);
        }

        let files_by_path: HashMap<&Utf8Path, &RecordedFile> = self.files.iter().map(|file| (file.path.as_path(), file)).collect();

        for file in &self.files {
            if !is_unchanged(file, current_inputs) {
                continue;
            }

            for entry in &file.mutants {
                if !entry.reusable {
                    continue;
                }

                let admitted = if entry.outcome == Outcome::CompileError {
                    unviability
                        && (workspace_unchanged
                            || self
                                .compilation_roots
                                .get(&file.package)
                                .is_some_and(|roots| self.inputs.matches_compilation_inputs(current_inputs, roots)))
                } else {
                    verdicts && workspace_unchanged && trust == Trust::Settled
                };

                if !admitted || entry.outcome == Outcome::Timeout {
                    continue;
                }

                if entry.outcome == Outcome::Killed && !still_killed(entry, killers, &files_by_path, root, current_inputs) {
                    declined += 1;

                    continue;
                }

                let _previous = settled.insert(
                    entry.id.clone(),
                    Settled {
                        outcome: entry.outcome,
                        compiler_reason: entry.compiler_reason.clone(),
                        killed_by: entry.killed_by.clone(),
                        killer: entry.killer.clone(),
                    },
                );
            }
        }

        (settled, declined)
    }

    /// Captures a record immediately, for callers outside an execution session.
    ///
    /// The run command uses [`Self::from_snapshot`] instead, with the snapshot captured before the
    /// workspace was copied. This constructor serves operations that create synthetic records in
    /// one uninterrupted step.
    #[cfg(any(test, feature = "internals"))]
    #[cfg_attr(coverage_nightly, coverage(off))]
    #[must_use]
    pub fn from_run(root: &Utf8Path, mutants: &[Mutant], context: &ContextDigest, _source_dirs: &[Utf8PathBuf]) -> Self {
        let inputs = WorkspaceSnapshot::capture(root, &[root.join(FILE)]);
        let killers = Killers::scan(&inputs.rust_files(root));

        Self::from_snapshot(root, mutants, context, inputs, &killers).unwrap_or_default()
    }

    /// Builds a record from outcomes bound to their pre-execution workspace snapshot.
    ///
    /// No current workspace bytes are used to stamp an outcome. If anything Cargo could have read
    /// changed after that snapshot, there is no safe attribution and the caller receives `None`.
    /// This costs the next run work rather than letting an old execution verdict acquire new
    /// provenance.
    #[cfg(any(test, feature = "internals"))]
    #[cfg_attr(coverage_nightly, coverage(off))]
    #[must_use]
    fn from_snapshot(
        root: &Utf8Path,
        mutants: &[Mutant],
        context: &ContextDigest,
        inputs: WorkspaceSnapshot,
        killers: &Killers,
    ) -> Option<Self> {
        let compilation_roots = mutants
            .iter()
            .map(|mutant| ((*mutant.package).to_owned(), vec![Utf8PathBuf::new()]))
            .collect();

        Self::from_snapshot_with_roots(root, mutants, context, inputs, killers, compilation_roots, true)
    }

    #[must_use]
    #[cfg(test)]
    pub(crate) fn from_plan_snapshot(plan: &Plan, context: &ContextDigest, inputs: WorkspaceSnapshot, killers: &Killers) -> Option<Self> {
        Self::from_plan_snapshot_checked(plan, context, inputs, killers, true)
    }

    /// Builds durable completed-campaign evidence from the source generation captured before work.
    ///
    /// Unlike the incremental-cache constructor, this deliberately does not compare the mutable
    /// live checkout after execution. Consumers validate affected source sites before editing them.
    #[must_use]
    pub(crate) fn from_completed_plan_snapshot(
        plan: &Plan,
        context: &ContextDigest,
        inputs: WorkspaceSnapshot,
        killers: &Killers,
    ) -> Option<Self> {
        if !Self::contains_captured_sources(plan, &inputs) {
            return None;
        }

        Self::from_plan_snapshot_checked(plan, context, inputs, killers, false)
    }

    pub(crate) fn contains_captured_sources(plan: &Plan, inputs: &WorkspaceSnapshot) -> bool {
        inputs.contains_plan_sources(plan)
            && plan.files.iter().all(|file| {
                file.source.as_deref().is_none_or(|source| {
                    inputs
                        .file(&file.path)
                        .is_some_and(|input| input.digest == digest(source.as_bytes()))
                        && plan
                            .digests
                            .get(&file.path)
                            .is_some_and(|expected| *expected == digest(source.strip_prefix('\u{feff}').unwrap_or(source).as_bytes()))
                })
            })
    }

    fn paths_are_workspace_relative(&self) -> bool {
        self.files.iter().all(|file| {
            safe_relative_path(&file.path)
                && file
                    .mutants
                    .iter()
                    .all(|mutant| mutant.killer_file.as_deref().is_none_or(safe_relative_path))
        })
    }

    fn from_plan_snapshot_checked(
        plan: &Plan,
        context: &ContextDigest,
        inputs: WorkspaceSnapshot,
        killers: &Killers,
        require_current: bool,
    ) -> Option<Self> {
        let mut compilation_roots = HashMap::default();

        for package in plan.specs.keys() {
            let mut dependencies = plan.reach.get(package).cloned().unwrap_or_default();
            let _self = dependencies.insert(package.clone());
            let mut roots: Vec<Utf8PathBuf> = dependencies
                .iter()
                .filter_map(|dependency| plan.specs.get(dependency).map(|(root, _version)| root.clone()))
                .collect();

            normalize_compilation_roots(&mut roots);
            let _previous = compilation_roots.insert(package.clone(), roots);
        }

        Self::from_snapshot_with_roots(
            &plan.root,
            &plan.mutants,
            context,
            inputs,
            killers,
            compilation_roots,
            require_current,
        )
    }

    // #[gamma::skip(all, reason = "record normalization and duplicate elimination are covered as a whole by snapshot round-trip tests; individual sort/filter mutants add no distinct contract")]
    fn from_snapshot_with_roots(
        root: &Utf8Path,
        mutants: &[Mutant],
        context: &ContextDigest,
        inputs: WorkspaceSnapshot,
        killers: &Killers,
        compilation_roots: HashMap<String, Vec<Utf8PathBuf>>,
        require_current: bool,
    ) -> Option<Self> {
        if require_current && !inputs.matches_current(root) {
            return None;
        }

        let packages: HashMap<Utf8PathBuf, String> = mutants
            .iter()
            .map(|mutant| (mutant.file.to_path_buf(), (*mutant.package).to_owned()))
            .collect();
        let mut by_file: HashMap<Utf8PathBuf, Vec<Entry>> = inputs
            .files
            .iter()
            .filter(|file| file.path.extension() == Some("rs"))
            .map(|file| (file.path.clone(), Vec::new()))
            .collect();

        for mutant in mutants {
            let file = mutant.file.to_path_buf();
            let _known = inputs.file(&file)?;
            let killer_file = if mutant.outcome == Outcome::Killed {
                mutant.killed_by.as_deref().and_then(|name| {
                    killers
                        .verdict_file_for(name)
                        .and_then(|path| path.strip_prefix(root).ok())
                        .map(|path| Utf8PathBuf::from(path.as_str().replace('\\', "/")))
                })
            } else {
                None
            };

            by_file.entry(file).or_default().push(Entry {
                id: mutant.id.clone(),
                outcome: mutant.outcome,
                compiler_reason: (mutant.outcome == Outcome::CompileError).then(|| mutant.note.clone()).flatten(),
                reusable: settled_verdict(mutant.outcome),
                killed_by: mutant.killed_by.clone(),
                killer: mutant.killer.as_ref().map(|killer| Killer {
                    package: killer.package.clone(),
                    target: killer.target.clone(),
                    test: killer.test.clone(),
                }),
                killer_file,
                elapsed_ms: mutant.elapsed_ms,
                suppression: mutant.suppression.clone(),
                site: Some(RecordedSite {
                    mutator: mutant.mutator.to_string(),
                    item: mutant.item_path.to_string(),
                    digest: SiteIdentity::from_mutant(mutant).normalized_text,
                    occurrence: mutant.occurrence,
                    replacement_index: mutant.replacement_index,
                    original: mutant.original.to_string(),
                    replacement: mutant.replacement.to_string(),
                    shape: mutant.shape,
                    span_start: mutant.span.start,
                    span_end: mutant.span.end,
                    line: mutant.line,
                    end_line: mutant.end_line,
                    column: mutant.column,
                }),
                timeout_recheck: mutant.timeout_recheck,
            });
        }

        let mut files: Vec<RecordedFile> = by_file
            .into_iter()
            .filter_map(|(path, mut mutants)| {
                let input = inputs.file(&path)?;

                mutants.sort_by(|left, right| left.id.cmp(&right.id));
                mutants.dedup_by(|left, right| left.id == right.id);

                Some(RecordedFile {
                    package: packages.get(&path).cloned().unwrap_or_default(),
                    path: Utf8PathBuf::from(path.as_str().replace('\\', "/")),
                    digest: input.digest.clone(),
                    size: input.size,
                    mutants,
                })
            })
            .collect();

        files.sort_by(|left, right| left.path.cmp(&right.path));

        let mut population: Vec<MutantId> = mutants.iter().map(|mutant| mutant.id.clone()).collect();
        population.sort();
        population.dedup();

        Some(Self {
            version: VERSION,
            context: context.resolved_at(root),
            files,
            population: Some(population),
            inputs,
            compilation_roots,
            hints: HashMap::default(),
            generalized: GeneralizedHints::default(),
            replace_knowledge: false,
        })
    }

    /// Writes the cache over whatever an earlier run left, keeping what this run did not revisit.
    ///
    /// A run knows only about the files it looked at. `--in-diff`, a single package and a shard all
    /// narrow that to a handful, and a plain overwrite would throw away every entry for everything
    /// else — so a sequence of narrow runs, which is exactly the workflow narrowing exists for,
    /// would never accumulate a cache at all.
    ///
    /// This run wins outright for any file it has an entry for: it just built those mutants, so its
    /// answer is the current one and the older answer is not evidence against it. Every other file
    /// is carried forward only if it is still on disk unchanged, which is the same rule
    /// [`RunRecord::settled`] applies when reading — an entry that would not be believed is not
    /// worth keeping, and dropping it here is what keeps the union bounded by the files that still
    /// exist rather than by every file that ever did.
    ///
    /// A run that could not write its cache has still produced every verdict it was asked for, so
    /// a failure is reported as a deferred note rather than making the optimization a dependency.
    // #[gamma::skip(all, reason = "cache storage is best-effort filesystem I/O; write failure intentionally changes only whether a later run is warm")]
    #[cfg_attr(coverage_nightly, coverage(off))]
    pub fn store(&self, base: &Utf8Path, root: &Utf8Path) {
        let earlier = match Self::load_for_update(base, FILE) {
            Ok(record) => record.unwrap_or_default(),
            Err(failure) => {
                crate::notes::note(format!("did not overwrite campaign state: {failure}"));
                return;
            }
        };
        let merged = self.absorbing(&earlier, false);

        if !merged.inputs.matches_current(root) {
            return;
        }

        let Ok(text) = serde_json::to_string(&merged) else {
            return;
        };

        if let Err(failure) = crate::elements::write(&base.join(FILE), &text) {
            crate::notes::note(format!("could not save run record: {failure}"));
        }
    }

    /// Publishes completed campaign evidence independently of incremental-cache eligibility.
    ///
    /// An incomplete input snapshot prevents later cache adoption, but it does not invalidate the
    /// source bytes and verdicts this campaign already observed. Post-campaign commands validate
    /// their affected source sites when they consume this ledger.
    #[cfg_attr(coverage_nightly, coverage(off))]
    pub fn store_completed(&self, base: &Utf8Path) -> crate::Result<Self> {
        self.store_completed_with(base, Self::load_for_update, |path| fs::remove_file(path.as_std_path()))
    }

    /// Publishes a name-filtered campaign while retaining valid evidence for unselected IDs.
    pub(crate) fn store_completed_partial(&self, base: &Utf8Path) -> crate::Result<Self> {
        self.store_completed_partial_with(base, Self::load_for_update, |path| fs::remove_file(path.as_std_path()))
    }

    fn store_completed_with(
        &self,
        base: &Utf8Path,
        load: impl FnOnce(&Utf8Path, &str) -> Result<Option<Self>, UpdateLoadError>,
        remove: impl FnOnce(&Utf8Path) -> io::Result<()>,
    ) -> crate::Result<Self> {
        self.publish_completed_with(base, false, load, remove)
    }

    fn store_completed_partial_with(
        &self,
        base: &Utf8Path,
        load: impl FnOnce(&Utf8Path, &str) -> Result<Option<Self>, UpdateLoadError>,
        remove: impl FnOnce(&Utf8Path) -> io::Result<()>,
    ) -> crate::Result<Self> {
        self.publish_completed_with(base, true, load, remove)
    }

    /// Shares scoped absorption and publication while allowing controlled prior loading and cleanup.
    fn publish_completed_with(
        &self,
        base: &Utf8Path,
        retain_unselected: bool,
        load: impl FnOnce(&Utf8Path, &str) -> Result<Option<Self>, UpdateLoadError>,
        remove: impl FnOnce(&Utf8Path) -> io::Result<()>,
    ) -> crate::Result<Self> {
        let earlier = load(base, FILE)
            .map_err(|failure| crate::error::error!("refusing to overwrite campaign state `{}`", base.join(FILE)).caused_by(failure))?
            .unwrap_or_default();
        let merged = self.absorbing(&earlier, retain_unselected);
        let text = serde_json::to_string(&merged).expect("RunRecord serializers emit only JSON-compatible values");

        match remove(&base.join(INCOMPLETE_FILE)) {
            Ok(()) => {}
            Err(cause) if cause.kind() == std::io::ErrorKind::NotFound => {}
            Err(cause) => {
                return Err(crate::error::error!("could not clear incomplete campaign learning").caused_by(cause));
            }
        }
        crate::elements::write(&base.join(FILE), &text)
            .map_err(|cause| crate::error::error!("could not save completed campaign state").caused_by(cause))?;

        Ok(merged)
    }

    /// This cache, plus eligible earlier entries outside this run's measured scope.
    ///
    /// Name-filtered runs may select only some mutants in an unchanged file, so they retain
    /// unselected IDs from that file after the same context and source checks used elsewhere.
    // #[gamma::skip(all, reason = "absorption is covered by exact record merge fixtures, including changed inputs and verdict-tier admission")]
    #[cfg_attr(coverage_nightly, coverage(off))]
    fn absorbing(&self, earlier: &Self, retain_unselected: bool) -> Self {
        let workspace_unchanged = earlier.inputs == self.inputs;
        let unviability = Tier::Unviability.admits(&earlier.context, &self.context);
        let verdicts = Tier::Verdict.admits(&earlier.context, &self.context) && workspace_unchanged;
        let mut carried = Vec::new();

        for file in &earlier.files {
            let compilation_unchanged = earlier
                .compilation_roots
                .get(&file.package)
                .is_some_and(|roots| earlier.inputs.matches_compilation_inputs(&self.inputs, roots));
            let mut admitted = file.clone();

            admitted.mutants.retain(|entry| {
                if entry.outcome == Outcome::CompileError {
                    unviability && compilation_unchanged
                } else {
                    verdicts
                }
            });

            if !admitted.mutants.is_empty() {
                carried.push(admitted);
            }
        }

        let carried_map: HashMap<&Utf8PathBuf, &RecordedFile> = carried.iter().map(|f| (&f.path, f)).collect();

        let mut seen = HashSet::default();
        let mut files: Vec<RecordedFile> = Vec::new();

        for file in &self.files {
            let _ = seen.insert(&file.path);
            if !file.mutants.is_empty() {
                let mut current = file.clone();
                if retain_unselected
                    && let Some(previous) = carried_map.get(&file.path)
                    && previous.package == file.package
                    && is_unchanged(previous, &self.inputs)
                {
                    let selected: HashSet<MutantId> = current.mutants.iter().map(|entry| entry.id.clone()).collect();
                    current
                        .mutants
                        .extend(previous.mutants.iter().filter(|entry| !selected.contains(&entry.id)).cloned());
                    current.mutants.sort_by(|left, right| left.id.cmp(&right.id));
                }
                files.push(current);
            } else if let Some(earlier_file) = carried_map.get(&file.path) {
                if !earlier_file.mutants.is_empty() && is_unchanged(earlier_file, &self.inputs) {
                    files.push(RecordedFile {
                        path: file.path.clone(),
                        package: earlier_file.package.clone(),
                        digest: file.digest.clone(),
                        size: file.size,
                        mutants: earlier_file.mutants.clone(),
                    });
                } else {
                    files.push(file.clone());
                }
            } else {
                files.push(file.clone());
            }
        }

        for file in &carried {
            if !seen.contains(&file.path) && is_unchanged(file, &self.inputs) {
                files.push(file.clone());
            }
        }

        files.sort_by(|left, right| left.path.cmp(&right.path));
        let mut compilation_roots = self.compilation_roots.clone();

        for file in &files {
            if !compilation_roots.contains_key(&file.package)
                && let Some(roots) = earlier.compilation_roots.get(&file.package)
            {
                let _previous = compilation_roots.insert(file.package.clone(), roots.clone());
            }
        }

        let hints = self.absorbed_hints(earlier, retain_unselected);
        let generalized = if retain_unselected {
            super::hints::merge_generalized(&earlier.generalized, &self.generalized).unwrap_or_else(|_unsupported| self.generalized.clone())
        } else if !self.replace_knowledge && self.generalized.is_empty() {
            earlier.generalized.clone()
        } else {
            self.generalized.clone()
        };

        Self {
            version: VERSION,
            context: self.context.clone(),
            files,
            population: self.population.clone(),
            inputs: self.inputs.clone(),
            compilation_roots,
            hints,
            generalized,
            replace_knowledge: false,
        }
    }

    /// Retains exact killer hints outside the latest selected population and replaces selected hints.
    fn absorbed_hints(&self, earlier: &Self, retain_unselected: bool) -> HashMap<MutantId, Killer> {
        let mut hints = if !self.replace_knowledge && self.hints.is_empty() {
            earlier.hints.clone()
        } else {
            self.hints.clone()
        };
        if retain_unselected {
            let selected: HashSet<&MutantId> = self.population.iter().flatten().collect();
            for (id, killer) in &earlier.hints {
                if !selected.contains(id) {
                    hints.entry(id.clone()).or_insert_with(|| killer.clone());
                }
            }
        }
        hints
    }

    /// How many mutants this record holds.
    ///
    /// Only the tests ask. A run counts what the record actually spared it against the population
    /// instead, because an entry whose mutant is no longer there spared nobody anything.
    #[cfg(test)]
    fn len(&self) -> usize {
        self.files.iter().map(|file| file.mutants.len()).sum()
    }
}

/// Whether a kill this record holds is still a kill.
///
/// A mutant's identity says nothing about the tests, so a kill is accepted only when its recorded
/// killer still has the same identity and contents.
#[cfg_attr(coverage_nightly, coverage(off))]
fn still_killed(
    entry: &Entry,
    killers: &Killers,
    files_by_path: &HashMap<&Utf8Path, &RecordedFile>,
    root: &Utf8Path,
    current_inputs: &WorkspaceSnapshot,
) -> bool {
    let Some(name) = entry.killed_by.as_deref() else {
        return false;
    };
    let Some(recorded_path) = entry.killer_file.as_deref() else {
        return false;
    };
    let Some(test_file_path) = killers.verdict_file_for(name) else {
        return false;
    };
    let Ok(current_path) = test_file_path.strip_prefix(root) else {
        return false;
    };

    if current_path != recorded_path {
        return false;
    }

    let Some(recorded) = files_by_path.get(recorded_path) else {
        return false;
    };

    killers.file_digest(test_file_path) == Some(recorded.digest.as_str()) && is_unchanged(recorded, current_inputs)
}

/// Whether the current workspace snapshot has a recorded file exactly as it was when judged.
///
/// The snapshot already read and hashed every included file. Reusing that result avoids a second
/// content pass while keeping absence or an incomplete capture on the conservative side.
fn is_unchanged(file: &RecordedFile, current_inputs: &WorkspaceSnapshot) -> bool {
    current_inputs
        .file(&file.path)
        .is_some_and(|current| current.size == file.size && current.digest == file.digest)
}

/// A hex digest of some bytes.
pub(crate) fn digest(bytes: &[u8]) -> String {
    let mut hasher = Hasher::new();
    let _ = hasher.update(bytes);

    hasher.finalize().to_hex().to_string()
}

/// Reports the compiler, cargo and wrapper identities, or nothing if either tool cannot be asked.
///
/// Failing to name the toolchain is not an error, but it is not harmless either, and the earlier
/// spelling of this — an empty string — got that backwards. An empty answer does not make the cache
/// *less* useful; it removes an invalidation axis entirely, so two runs under different compilers
/// hash the same and the second believes the first. `RUSTC` pointing at a wrapper that does not
/// answer `--version` would make that permanent and silent. `None` says so, and [`context`] turns
/// it into "do not use a cache at all", which costs a run some time instead of a mutant.
#[must_use]
// #[gamma::skip(all, reason = "compiler and Cargo environment variables are process-global and cannot be replaced safely by parallel tests; injected context construction covers their values")]
pub fn toolchain() -> Option<String> {
    let program = env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    let rustc = Command::new(&program)
        .arg("-vV")
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_owned())?;
    let cargo_program = env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let cargo = Command::new(&cargo_program)
        .arg("--version")
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_owned())?;
    let wrapper = env::var_os("RUSTC_WRAPPER").unwrap_or_default();
    let workspace_wrapper = env::var_os("RUSTC_WORKSPACE_WRAPPER").unwrap_or_default();

    Some(format!(
        "rustc={}\ncargo={}\nrustc_wrapper={}\nrustc_workspace_wrapper={}\n{rustc}\n{cargo}",
        program.to_string_lossy(),
        cargo_program.to_string_lossy(),
        wrapper.to_string_lossy(),
        workspace_wrapper.to_string_lossy()
    ))
}

/// The flags cargo will read from the ambient environment, if any.
///
/// Cargo takes the global ones from the first variable that has anything to say rather than merging
/// them: `CARGO_ENCODED_RUSTFLAGS`, then `RUSTFLAGS`, then `CARGO_BUILD_RUSTFLAGS`, which is the
/// variable spelling of `build.rustflags` and decides the build exactly as the other two do. Only
/// one of them is ever in force and only that one belongs in the key. A `--cfg` passed any of these
/// ways selects different code entirely — the design notes `--cfg loom` as an expected scenario —
/// so a cache blind to it carries unviability from a tree that was never the tree being built.
///
/// `CARGO_TARGET_<TRIPLE>_RUSTFLAGS` sits at its own precedence level rather than in that chain, so
/// it is added to the key rather than competing for it. Every such variable is added, not the one
/// naming the triple in force: the triple is not settled at the point this is read, and being
/// over-inclusive costs a cache that could have been kept while being under-inclusive costs a
/// mutant silently withheld from the denominator.
///
/// The file spelling of the same settings is not here, because it is not in the environment: the
/// configuration's own `build.rustflags` and target tables reach the key through [`Term::Config`].
#[must_use]
#[cfg_attr(coverage_nightly, coverage(off))]
// #[gamma::skip(all, reason = "Rust flag environment variables are process-global and target-dependent; context hashing is tested with an injected environment")]
pub fn rustflags() -> Option<String> {
    rustflags_in(
        env::var("CARGO_ENCODED_RUSTFLAGS").ok(),
        env::var("RUSTFLAGS").ok(),
        env::var("CARGO_BUILD_RUSTFLAGS").ok(),
        &targeted_rustflags(env::vars_os()),
    )
}

fn targeted_rustflags(variables: impl IntoIterator<Item = (std::ffi::OsString, std::ffi::OsString)>) -> Vec<(String, String)> {
    let mut targeted = variables
        .into_iter()
        .filter_map(|(name, value)| {
            let name = name.into_string().ok()?;

            (name.starts_with("CARGO_TARGET_") && name.ends_with("_RUSTFLAGS"))
                .then(|| Some((name, value.into_string().ok()?)))
                .flatten()
        })
        .collect::<Vec<_>>();
    targeted.sort();
    targeted
}

/// Picks the flags out of the three global variables, in the order cargo consults them, and appends
/// the target-specific ones, which cargo reads independently of that order.
///
/// Taken as values rather than read here so that a test can vary them without writing the process
/// environment.
fn rustflags_in(
    encoded: Option<String>,
    plain: Option<String>,
    configured: Option<String>,
    targeted: &[(String, String)],
) -> Option<String> {
    let chosen = encoded.or(plain).or(configured);

    if targeted.is_empty() {
        return chosen;
    }

    let mut text = chosen.unwrap_or_default();

    for (name, value) in targeted {
        text.push('\n');
        text.push_str(name);
        text.push('=');
        text.push_str(value);
    }

    Some(text)
}

/// Everything other than the sources that decides whether a mutant compiles.
///
/// Gathered into one value rather than passed as seven arguments so that adding an axis is a
/// compile error at every construction site, which is the failure this type exists to prevent: the
/// cache is *believed*, so a missing axis is a mutant silently dropped from the denominator —
/// a real gap in the suite reported as a better score.
#[derive(Debug, Default, Clone, Copy)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "captures discrete boolean CLI and build flags for context digest"
)]
pub struct Context<'a> {
    /// The feature arguments, as the command line gave them.
    pub features: &'a [String],

    /// Whether every feature was asked for.
    pub all_features: bool,

    /// Whether the default features were suppressed.
    pub no_default_features: bool,

    /// The cargo profile, which decides `debug_assertions` among other things.
    pub profile: Option<&'a str>,

    /// The arbitrary passthrough build arguments, which can carry `--cfg`, `-C` or `--target`.
    pub extra: &'a [String],

    /// Whichever of the two rustflags variables cargo will actually read.
    pub rustflags: Option<&'a str>,

    /// The compiler, cargo and wrapper identities, or `None` when either tool could not be asked.
    pub toolchain: Option<&'a str>,

    /// Test packages filter.
    pub test_packages: &'a [String],

    /// Whether only library unit-test harnesses may decide verdicts.
    pub test_lib: bool,

    /// Test names to include.
    pub include_tests: &'a [String],

    /// Test names to exclude.
    pub exclude_tests: &'a [String],

    /// Whether to test the whole workspace.
    pub test_workspace: bool,

    /// Whether to run reachable test binaries whole instead of selecting individual test cases.
    pub whole_test_binaries: bool,

    /// Whether to run test binaries through `cargo nextest`.
    pub nextest: bool,

    /// Whether direct mutant attempts use nightly libtest's native fail-fast.
    pub unstable_libtest_fail_fast: bool,

    /// Arguments added to every test binary with `--cargo-test-arg`.
    pub cargo_test_args: &'a [String],

    /// Arguments after the command-line `--` separator.
    pub test_args: &'a [String],

    /// Whether the healthy baseline was measured.
    pub baseline: bool,

    /// Whether silence can produce a stall verdict.
    pub stall: bool,

    /// The multiplier for baseline-derived test timeouts.
    pub test_timeout_multiplier: Option<f64>,

    /// The lower bound for baseline-derived test timeouts.
    pub minimum_test_timeout: Option<f64>,

    /// The upper bound for baseline-derived test timeouts.
    pub maximum_test_timeout: Option<f64>,

    /// Optional per-binary budget for rechecking `Timeout` mutants after the main sweep.
    pub recheck_timeouts: Option<f64>,

    /// Optional cap on the number of kill-confirmation rounds per mutant.
    pub max_confirmations: Option<usize>,

    /// Whether probing stops on the first stalled or timed-out test verdict.
    pub stop_on_timeout: bool,

    /// Requested memory-control mode.
    pub memory: Option<crate::exec::MemoryControl>,

    /// The baseline-memory multiplier for a mutant's limit.
    pub memory_multiplier: Option<f64>,

    /// The fixed memory headroom for a mutant's limit.
    pub memory_headroom: Option<u64>,

    /// An explicit memory limit for a mutant.
    pub memory_limit: Option<u64>,

    /// An explicit memory limit for the baseline.
    pub baseline_memory_limit: Option<u64>,

    /// Whether memory-control relaunching was disabled.
    pub no_relaunch: bool,

    /// Whether ignored workspace files were copied into the build.
    pub copy_ignored: bool,

    /// Requested mutant concurrency, which can affect timeout scheduling.
    pub jobs: Option<usize>,

    /// Shared test-resource capacities, which change campaign contention.
    pub resource_concurrency: &'a [crate::exec::ResourceLimit],

    /// Fixed build timeout.
    pub build_timeout: Option<f64>,

    /// Build timeout multiplier.
    pub build_timeout_multiplier: Option<f64>,

    /// Maximum rollback build rounds.
    pub rollback_rounds: u32,
}

/// Digests a [`Context`], or returns nothing when it cannot be trusted to be complete.
///
/// Features first, because they are the axis that actually moves: a workspace routinely has code
/// that only exists under one of them, and a cache that ignored them would carry unviability from a
/// run that never compiled the code in question.
///
/// The tool's own version is a term because [`Mutant::id`](crate::model::Mutant) — what the cache is
/// keyed by — hashes the item path, the mutator, the normalized site text, the occurrence and the
/// replacement index, every one of which is a property of *this tool*. An upgrade can change what an
/// id denotes while the sources, the features and the toolchain are all unchanged. `VERSION` guards
/// the file's format; this guards the meaning of the keys inside it.
///
/// Each term is digested on its own rather than folded into one hash, which is what lets a [`Tier`]
/// require some terms and not others. Within a term the parts are length-prefixed, so that no
/// rearrangement of them can produce the same digest as a different one — `["ab", "c"]` and
/// `["a", "bc"]` are different feature selections.
///
/// A `None` toolchain gives `None` here, which is what makes a compiler that cannot be asked
/// suppress the cache rather than silently drop out of the key.
///
/// [`Term::Config`] is left unstated, because the settings it covers live in the workspace and this
/// is called before the workspace has been located. `ContextDigest::resolved_at` fills it in
/// where the root is in hand, which is both ends of every comparison the gate makes.
#[must_use]
// #[gamma::skip(all, reason = "the ambient Cargo target is process-global; context_in is exercised with explicit target and environment values")]
pub fn context(of: &Context<'_>) -> Option<ContextDigest> {
    let environment = inherited_environment();

    context_in(of, env::var("CARGO_BUILD_TARGET").ok().as_deref(), &environment)
}

/// Digests a context against a given `CARGO_BUILD_TARGET`, so a test can vary the one variable
/// this reads for itself.
///
/// The variable is taken as a value rather than looked up where it is needed because the workspace
/// forbids writing the process environment. Everything else the digest covers arrives through
/// [`Context`] or through the workspace root.
// #[gamma::skip(all, reason = "context digest framing, field ordering, and environment normalization are asserted by exact digest comparison tests")]
fn context_in(of: &Context<'_>, build_target: Option<&str>, environment: &[(Vec<u8>, Vec<u8>)]) -> Option<ContextDigest> {
    let toolchain = of.toolchain?;

    let mut features: Vec<&[u8]> = of.features.iter().map(String::as_bytes).collect();
    let flags = [u8::from(of.all_features), u8::from(of.no_default_features)];

    features.push(&flags);

    let targets = Build::requested_targets(of.extra, build_target);
    let named: Vec<&[u8]> = targets.iter().map(String::as_bytes).collect();

    let mut test_parts: Vec<&[u8]> = Vec::new();
    for pkg in of.test_packages {
        test_parts.push(pkg.as_bytes());
    }
    test_parts.push(b":inc:");
    for inc in of.include_tests {
        test_parts.push(inc.as_bytes());
    }
    test_parts.push(b":exc:");
    for exc in of.exclude_tests {
        test_parts.push(exc.as_bytes());
    }
    test_parts.push(b":active-reach-only:");
    let test_flags = [
        u8::from(of.test_workspace),
        u8::from(of.test_lib),
        u8::from(of.whole_test_binaries),
        u8::from(of.nextest),
        u8::from(of.unstable_libtest_fail_fast),
    ];
    test_parts.push(&test_flags);

    let mut policy_parts: Vec<&[u8]> = Vec::new();
    policy_parts.push(b":exact-first-adaptive-sweep-v2:");
    policy_parts.push(b":cargo-test:");
    policy_parts.extend(of.cargo_test_args.iter().map(String::as_bytes));
    policy_parts.push(b":post--:");
    policy_parts.extend(of.test_args.iter().map(String::as_bytes));
    let mut resource_concurrency: Vec<_> = of
        .resource_concurrency
        .iter()
        .map(|limit| (limit.name(), limit.max_concurrency()))
        .collect();
    resource_concurrency.sort_unstable();
    let mut policy = format!(
        "baseline={};kill_confirmation=false;stall={};timeout_multiplier={:?};timeout_floor={:?};memory={:?};\
         memory_multiplier={:?};memory_headroom={:?};memory_limit={:?};baseline_memory_limit={:?};\
         no_relaunch={};copy_ignored={};jobs={:?};build_timeout={:?};build_timeout_multiplier={:?};\
         rollback_rounds={};resource_concurrency={:?}",
        of.baseline,
        of.stall,
        of.test_timeout_multiplier,
        of.minimum_test_timeout,
        of.memory,
        of.memory_multiplier,
        of.memory_headroom,
        of.memory_limit,
        of.baseline_memory_limit,
        of.no_relaunch,
        of.copy_ignored,
        of.jobs,
        of.build_timeout,
        of.build_timeout_multiplier,
        of.rollback_rounds,
        resource_concurrency
    );
    if let Some(ceiling) = of.maximum_test_timeout {
        let _ = write!(policy, ";timeout_ceiling={ceiling:?}");
    }
    if let Some(recheck) = of.recheck_timeouts {
        let _ = write!(policy, ";recheck_timeouts={recheck:?}");
    }
    if let Some(max_confirmations) = of.max_confirmations {
        let _ = write!(policy, ";max_confirmations={max_confirmations}");
    }
    if of.stop_on_timeout {
        let _ = write!(policy, ";stop_on_timeout=true");
    }
    policy_parts.push(policy.as_bytes());

    let identity_version = MUTANT_ID_VERSION.to_le_bytes();
    let compiler_policy = COMPILER_EVIDENCE_POLICY_EPOCH.to_le_bytes();

    Some(ContextDigest {
        features: term(Term::Features, &features),
        profile: term(Term::Profile, &[of.profile.unwrap_or_default().as_bytes()]),
        rustflags: term(Term::Rustflags, &[of.rustflags.unwrap_or_default().as_bytes()]),
        target: Some(term(Term::Target, &named)),
        config: None,
        extra: term(Term::Extra, &of.extra.iter().map(String::as_bytes).collect::<Vec<&[u8]>>()),
        toolchain: term(Term::Toolchain, &[toolchain.as_bytes()]),
        tool: term(
            Term::Tool,
            &[
                env!("CARGO_PKG_VERSION").as_bytes(),
                &identity_version,
                b"compiler-evidence-policy",
                &compiler_policy,
            ],
        ),
        tests: term(Term::Tests, &test_parts),
        policy: term(Term::Policy, &policy_parts),
        environment: Some(environment_digest(environment)),
    })
}

fn environment_digest(environment: &[(Vec<u8>, Vec<u8>)]) -> String {
    let mut parts = Vec::with_capacity(environment.len().saturating_mul(
        // #[gamma::skip(literal.int_decrement, literal.int_increment, literal.int_to_zero, reason = "Only private initial allocation capacity changes; subsequent pushes/writes determine identical output contents.", tag = "equivalent")]
        2,
    ));
    for (name, value) in environment {
        parts.push(name.as_slice());
        parts.push(value.as_slice());
    }
    term(Term::Environment, &parts)
}

/// The process environment that reaches a test binary without gamma naming it.
///
/// Test commands inherit their parent's environment and then overlay only gamma's control
/// variables. Hash every inherited name and value rather than trying to guess which application
/// variables a test, fixture, subprocess or build-produced helper consumes. The digest is sorted
/// and length-prefixed by [`term`], so its value is stable across enumeration order and never
/// serializes the environment's raw contents into the run record.
// #[gamma::skip(all, reason = "the inherited environment is process-global and target-dependent; deterministic context tests inject the complete variable set instead")]
fn inherited_environment() -> Vec<(Vec<u8>, Vec<u8>)> {
    let mut variables: Vec<(Vec<u8>, Vec<u8>)> = env::vars_os()
        .map(|(name, value)| (name.as_encoded_bytes().to_vec(), value.as_encoded_bytes().to_vec()))
        .collect();

    variables.sort_unstable();
    variables
}

/// Which term covers each input the build resolution reads, so the two modules cannot drift apart.
///
/// [`Build::INPUTS`](crate::cfg::Build::INPUTS) is where those inputs are named, beside the code
/// that reads them; this says what the record does about each one. The pair is checked by a test
/// rather than by the type system because the inputs are strings in a configuration format and
/// there is no type that could hold them — but an input added there and not here fails that test,
/// which is the drift this exists to stop. Unviability is withheld from the denominator on the
/// strength of these terms, so an input nobody covers is a mutant nobody counts.
#[cfg(test)]
const COVERAGE: &[(&str, Term)] = &[
    ("CARGO_BUILD_TARGET", Term::Target),
    ("CARGO_ENCODED_RUSTFLAGS", Term::Rustflags),
    ("RUSTFLAGS", Term::Rustflags),
    ("CARGO_BUILD_RUSTFLAGS", Term::Rustflags),
    ("CARGO_TARGET_<triple>_RUSTFLAGS", Term::Rustflags),
    // Only ever a way of naming a file. Whatever it selects is read into the settings themselves,
    // so the values are covered wherever the home happens to be.
    ("CARGO_HOME", Term::Config),
    ("cargo config files", Term::Config),
    ("build.target", Term::Config),
    ("build.rustflags", Term::Config),
    ("target.*.rustflags", Term::Config),
    ("profile.*", Term::Config),
];

/// Digests the parts of one context term.
///
/// The term's own name goes in first, so two terms that happen to hold the same bytes — an unset
/// profile and unset rustflags are both the empty string — still digest differently. Nothing
/// compares one term's digest against another's, so this changes no decision; it exists so that a
/// reader comparing two envelopes by eye, or a future term that is derived rather than compared
/// field by field, cannot be misled by a coincidence.
fn term(name: Term, parts: &[&[u8]]) -> String {
    let mut hasher = Hasher::new();

    let named = name.name().as_bytes();
    let _ = hasher.update(&(named.len() as u64).to_le_bytes());
    let _ = hasher.update(named);

    for part in parts {
        // Length-prefixed, so that no rearrangement of the parts can produce the same digest as a
        // different one.
        let _ = hasher.update(&(part.len() as u64).to_le_bytes());
        let _ = hasher.update(part);
    }

    hasher.finalize().to_hex().to_string()
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod source_generation_tests;

#[cfg(test)]
#[cfg(not(miri))]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use std::cell::Cell;
    use std::slice::from_ref;
    use std::sync::{Arc, Barrier};
    use std::thread;

    use super::*;
    use crate::fixtures;

    #[test]
    fn context_difference_table_ignores_unstated_axes_and_reports_every_changed_axis_in_order() {
        let baseline = ContextDigest {
            target: Some(String::new()),
            config: Some(String::new()),
            environment: Some(String::new()),
            ..ContextDigest::default()
        };
        let mut all = serde_json::to_value(&baseline).expect("context JSON");
        for term in Term::ALL {
            let mut value = serde_json::to_value(&baseline).expect("context JSON");
            value[term.name()] = serde_json::json!("changed");
            let changed: ContextDigest = serde_json::from_value(value).expect("same context schema");
            assert_eq!(baseline.differences(&changed), [*term]);
            assert_eq!(changed.differences(&baseline), [*term]);
            all[term.name()] = serde_json::json!("changed");
        }
        let changed: ContextDigest = serde_json::from_value(all).expect("all stated axes changed");
        assert_eq!(baseline.differences(&changed), Term::ALL);
        assert_eq!(baseline.differences(&baseline).len(), 0);
        for term in [Term::Target, Term::Config, Term::Environment] {
            let mut value = serde_json::to_value(&baseline).expect("context JSON");
            value[term.name()] = serde_json::Value::Null;
            let unstated: ContextDigest = serde_json::from_value(value).expect("optional term");
            let mut different = serde_json::to_value(&baseline).expect("context JSON");
            different[term.name()] = serde_json::json!("changed");
            let stated: ContextDigest = serde_json::from_value(different).expect("stated term");
            assert_eq!(unstated.differences(&stated).len(), 0);
            assert_eq!(stated.differences(&unstated).len(), 0);
        }
    }

    #[test]
    fn rustflag_precedence_and_target_encodings_preserve_each_delimiter_and_name() {
        for encoded in [None, Some("encoded".to_owned())] {
            for plain in [None, Some("plain".to_owned())] {
                for configured in [None, Some("configured".to_owned())] {
                    let chosen = encoded.clone().or_else(|| plain.clone()).or_else(|| configured.clone());
                    assert_eq!(rustflags_in(encoded.clone(), plain.clone(), configured.clone(), &[]), chosen);
                    let targets = [
                        ("target.a".to_owned(), "one two".to_owned()),
                        ("target.b".to_owned(), "three".to_owned()),
                    ];
                    assert_eq!(
                        rustflags_in(encoded.clone(), plain.clone(), configured.clone(), &targets),
                        Some(format!("{}\ntarget.a=one two\ntarget.b=three", chosen.unwrap_or_default()))
                    );
                }
            }
        }
        assert_eq!(
            rustflags_in(Some(String::new()), Some("ignored".to_owned()), None, &[]),
            Some(String::new())
        );
    }

    #[test]
    fn target_rustflags_ignore_non_unicode_values_and_unrelated_names_before_sorting() {
        use std::ffi::OsString;
        #[cfg(unix)]
        use std::os::unix::ffi::OsStringExt as _;
        #[cfg(windows)]
        use std::os::windows::ffi::OsStringExt as _;

        #[cfg(windows)]
        let invalid = OsString::from_wide(&[0xd800]);
        #[cfg(unix)]
        let invalid = OsString::from_vec(vec![0xff]);
        let flags = targeted_rustflags([
            (invalid.clone(), "ignored".into()),
            ("CARGO_TARGET_C_RUSTFLAGS".into(), invalid),
            ("CARGO_TARGET_B_RUSTFLAGS".into(), "--cfg b".into()),
            ("RUSTFLAGS".into(), "not target specific".into()),
            ("CARGO_TARGET_A".into(), "not flags".into()),
            ("A_RUSTFLAGS".into(), "not a target".into()),
            ("CARGO_TARGET_A_RUSTFLAGS".into(), "--cfg a".into()),
        ]);
        assert_eq!(
            flags,
            [
                ("CARGO_TARGET_A_RUSTFLAGS".to_owned(), "--cfg a".to_owned()),
                ("CARGO_TARGET_B_RUSTFLAGS".to_owned(), "--cfg b".to_owned()),
            ]
        );
    }

    #[test]
    fn site_identity_schema_errors_and_update_errors_preserve_exact_explanations_and_sources() {
        let base = serde_json::json!({"file":"src/lib.rs", "item":"subject::answer", "mutator":"literal.int_to_zero", "occurrence":0});
        for (digest, normalized, expected) in [
            (None, None, "site identity contains neither digest nor normalizedText"),
            (Some("digest"), Some("42"), "site identity contains both digest and normalizedText"),
        ] {
            let mut value = base.clone();
            if let Some(digest) = digest {
                value["digest"] = serde_json::json!(digest);
            }
            if let Some(normalized) = normalized {
                value["normalizedText"] = serde_json::json!(normalized);
            }
            assert_eq!(
                serde_json::from_value::<SiteIdentity>(value)
                    .expect_err("invalid identity schema")
                    .to_string(),
                expected
            );
        }
        serde_json::from_str::<SiteIdentity>("[]").unwrap_err();
        let path = Utf8PathBuf::from("state.json");
        let unsupported = UpdateLoadError::UnsupportedVersion {
            path: path.clone(),
            version: 99,
        };
        assert_eq!(
            unsupported.to_string(),
            format!(
                "`state.json` has unsupported version 99; expected {VERSION}; move this file to a separate archive path \
                     to preserve its evidence, then retry (use `--resume-testing` if testing already finished), \
                     or use a compatible cargo-gamma version"
            )
        );
        assert!(unsupported.source().is_none());
        let large = UpdateLoadError::TooLarge { path: path.clone() };
        assert_eq!(
            large.to_string(),
            format!("`state.json` is larger than the {} bytes cargo-gamma will retain", input::MAX_BYTES)
        );
        assert!(large.source().is_none());
        let read = UpdateLoadError::Read {
            path,
            cause: io::Error::new(io::ErrorKind::PermissionDenied, "fixture denied"),
        };
        assert_eq!(read.to_string(), "`state.json` could not be read: fixture denied");
        let source = read.source().expect("read failures retain their original I/O cause");
        assert_eq!(
            source.downcast_ref::<io::Error>().expect("I/O source").kind(),
            io::ErrorKind::PermissionDenied
        );
    }

    #[test]
    #[expect(clippy::too_many_lines, reason = "the table keeps all persisted-input refusal cases together")]
    fn loading_tables_distinguish_missing_invalid_oversize_foreign_and_unsafe_artifacts() {
        let (_dir, root) = workspace("record-loading-table-", "");
        RunRecord::load_required(&root).unwrap_err();
        assert!(RunRecord::load_raw(&root).is_none());
        assert!(RunRecord::load_for_update(&root, FILE).expect("missing state").is_none());
        for invalid in [b"not JSON".as_slice(), b"\xff".as_slice()] {
            fs::write(root.join(FILE), invalid).expect("invalid state bytes");
            RunRecord::load_required(&root).unwrap_err();
            assert!(RunRecord::load_raw(&root).is_none());
            let update = RunRecord::load_for_update(&root, FILE);
            if invalid == b"not JSON" {
                assert!(update.expect("corrupt JSON may be replaced").is_none());
            } else {
                assert!(matches!(update, Err(UpdateLoadError::Read { .. })));
            }
        }
        File::create(root.join(FILE))
            .expect("oversize file")
            .set_len(input::MAX_BYTES + 1)
            .expect("oversize length");
        assert!(
            RunRecord::load_required(&root)
                .expect_err("oversize explicit input")
                .to_string()
                .contains("exceeds the supported size")
        );
        assert!(RunRecord::load_raw(&root).is_none());
        assert!(matches!(
            RunRecord::load_for_update(&root, FILE),
            Err(UpdateLoadError::TooLarge { .. })
        ));
        let valid = RunRecord {
            version: VERSION,
            ..RunRecord::default()
        };
        fs::write(root.join(FILE), serde_json::to_vec(&valid).expect("record JSON")).expect("valid state");
        RunRecord::load_required(&root).unwrap();
        assert!(RunRecord::load_raw(&root).is_some());
        assert!(RunRecord::load_for_update(&root, FILE).expect("valid update").is_some());
        let foreign = RunRecord {
            version: VERSION + 1,
            ..RunRecord::default()
        };
        fs::write(root.join(FILE), serde_json::to_vec(&foreign).expect("foreign JSON")).expect("foreign state");
        assert!(
            RunRecord::load_required(&root)
                .expect_err("unsupported explicit version")
                .to_string()
                .contains("unsupported version")
        );
        assert!(RunRecord::load_raw(&root).is_none());
        assert!(matches!(
            RunRecord::load_for_update(&root, FILE),
            Err(UpdateLoadError::UnsupportedVersion { .. })
        ));
        for path in ["", "../outside.rs", "src/../outside.rs"] {
            assert!(!safe_relative_path(Utf8Path::new(path)));
            let unsafe_record = RunRecord {
                version: VERSION,
                files: vec![RecordedFile {
                    path: path.into(),
                    package: "subject".to_owned(),
                    digest: String::new(),
                    size: 0,
                    mutants: Vec::new(),
                }],
                ..RunRecord::default()
            };
            fs::write(root.join(FILE), serde_json::to_vec(&unsafe_record).expect("unsafe JSON")).expect("unsafe state");
            RunRecord::load_required(&root).unwrap_err();
            assert!(RunRecord::load_raw(&root).is_none());
            assert!(
                RunRecord::load_for_update(&root, FILE)
                    .expect("unsafe state can be replaced")
                    .is_none()
            );
        }
        assert!(safe_relative_path(Utf8Path::new("src/answer.rs")));
        let mut entry: Entry = serde_json::from_value(
            serde_json::json!({"id":"0123456789abcdef0123456789abcdef","outcome":"Killed","killer_file":"../outside.rs"}),
        )
        .expect("entry schema");
        entry.killer_file = Some("../outside.rs".into());
        let unsafe_killer = RunRecord {
            version: VERSION,
            files: vec![RecordedFile {
                path: "src/lib.rs".into(),
                package: "subject".to_owned(),
                digest: String::new(),
                size: 0,
                mutants: vec![entry],
            }],
            ..valid
        };
        assert!(!unsafe_killer.paths_are_workspace_relative());
        fs::write(root.join(FILE), serde_json::to_vec(&unsafe_killer).expect("unsafe killer JSON")).expect("unsafe killer state");
        assert!(RunRecord::load_raw(&root).is_none());
        assert!(
            RunRecord::load_for_update(&root, FILE)
                .expect("unsafe killer can be replaced")
                .is_none()
        );
    }

    fn ranked<T>(candidate: T) -> RankedHint<T> {
        RankedHint {
            candidate,
            seeds: 0,
            hits: 4,
            misses: 3,
            measured_ms: 120,
            samples: 7,
            order: 2,
        }
    }

    #[test]
    fn compact_hint_pools_preserve_multiple_identities_order_and_reject_out_of_bounds_indexes() {
        let first = Killer {
            package: "a".to_owned(),
            target: "lib".to_owned(),
            test: "first".to_owned(),
        };
        let second = Killer {
            package: "b".to_owned(),
            target: "test".to_owned(),
            test: "second".to_owned(),
        };
        let first_binary = BinaryHint {
            package: "a".to_owned(),
            target: "lib".to_owned(),
        };
        let second_binary = BinaryHint {
            package: "b".to_owned(),
            target: "test".to_owned(),
        };
        let hints = GeneralizedHints {
            version: GENERALIZED_HINTS_VERSION,
            items: vec![ItemHints {
                file: "src/lib.rs".into(),
                item: "subject::answer".to_owned(),
                candidates: vec![ranked(second.clone()), ranked(first.clone()), ranked(second.clone())],
            }],
            binaries: vec![FileBinaryHints {
                file: "src/lib.rs".into(),
                candidates: vec![
                    ranked(second_binary.clone()),
                    ranked(first_binary.clone()),
                    ranked(second_binary.clone()),
                ],
            }],
            test_sets: vec![vec![second.clone(), first.clone()]],
            reach: Vec::new(),
        };
        let compact = CompactGeneralizedHints::from(&hints);
        assert_eq!(compact.killers, [first, second]);
        assert_eq!(compact.binary_identities, [first_binary, second_binary]);
        assert_eq!(
            compact.items[0].candidates.iter().map(|hint| hint.candidate).collect::<Vec<_>>(),
            [1, 0, 1]
        );
        assert_eq!(
            compact.binaries[0].candidates.iter().map(|hint| hint.candidate).collect::<Vec<_>>(),
            [1, 0, 1]
        );
        assert_eq!(compact.test_sets, [vec![1, 0]]);
        assert_eq!(GeneralizedHints::try_from(compact).expect("valid pool references"), hints);
        for target in ["items", "binaries", "testSets"] {
            let mut value = serde_json::to_value(&hints).expect("compact JSON");
            if target == "testSets" {
                value[target][0][0] = serde_json::json!(2);
            } else {
                value[target][0]["candidates"][0]["candidate"] = serde_json::json!(2);
            }
            let failure = serde_json::from_value::<GeneralizedHints>(value).expect_err("pool-length index is out of bounds");
            assert_eq!(failure.to_string(), "generalized hints reference an identity outside their pool");
        }
    }

    #[test]
    fn compact_hint_encoding_is_byte_identical_to_linear_pool_resolution() {
        fn linear_index<T: PartialEq>(pool: &[T], entry: &T) -> u32 {
            u32::try_from(
                pool.iter()
                    .position(|known| known == entry)
                    .expect("fixture pools contain each reference"),
            )
            .expect("fixture indexes fit in u32")
        }
        let killers = (0..512)
            .rev()
            .map(|index| Killer {
                package: format!("package-{}", index % 3),
                target: format!("test:target-{}", index % 5),
                test: format!("tests::case_{index}"),
            })
            .collect::<Vec<_>>();
        let binaries = killers.iter().map(|killer| BinaryHint {
            package: killer.package.clone(),
            target: killer.target.clone(),
        });
        let hints = GeneralizedHints {
            version: GENERALIZED_HINTS_VERSION,
            items: vec![ItemHints {
                file: "src/lib.rs".into(),
                item: "subject".to_owned(),
                candidates: killers.iter().cycle().take(1024).cloned().map(ranked).collect(),
            }],
            binaries: vec![FileBinaryHints {
                file: "src/lib.rs".into(),
                candidates: binaries.map(ranked).collect(),
            }],
            test_sets: killers.chunks(16).map(<[Killer]>::to_vec).collect(),
            reach: Vec::new(),
        };
        let mut expected = CompactGeneralizedHints::from(&hints);
        expected
            .killers
            .sort_by(|left, right| (&left.package, &left.target, &left.test).cmp(&(&right.package, &right.target, &right.test)));
        expected
            .binary_identities
            .sort_by(|left, right| (&left.package, &left.target).cmp(&(&right.package, &right.target)));
        for (encoded, source) in expected.items.iter_mut().zip(&hints.items) {
            encoded.candidates = source
                .candidates
                .iter()
                .map(|hint| hint.map_candidate(linear_index(&expected.killers, &hint.candidate)))
                .collect();
        }
        for (encoded, source) in expected.binaries.iter_mut().zip(&hints.binaries) {
            encoded.candidates = source
                .candidates
                .iter()
                .map(|hint| hint.map_candidate(linear_index(&expected.binary_identities, &hint.candidate)))
                .collect();
        }
        expected.test_sets = hints
            .test_sets
            .iter()
            .map(|tests| tests.iter().map(|killer| linear_index(&expected.killers, killer)).collect())
            .collect();
        assert_eq!(
            serde_json::to_vec(&hints).expect("indexed encoding"),
            serde_json::to_vec(&expected).expect("linear encoding")
        );
        assert_eq!(
            serde_json::to_vec(&GeneralizedHints::default()).expect("empty hints"),
            br#"{"version":0,"killers":[],"binaryIdentities":[],"items":[],"binaries":[],"testSets":[],"reach":[]}"#
        );
    }

    #[test]
    fn compact_pool_lookup_uses_logarithmic_comparisons() {
        let pool = (0..65_536).collect::<Vec<u32>>();
        for entry in [0, 1, 32_767, 32_768, 65_535] {
            let comparisons = std::cell::Cell::new(0);
            assert_eq!(
                index_of(&pool, &entry, |left, right| {
                    comparisons.set(comparisons.get() + 1);
                    left.cmp(right)
                }),
                entry
            );
            assert!(comparisons.get() <= 17, "pool lookup must not scan the population");
        }
    }

    #[test]
    fn migration_resets_both_hint_tiers_and_reach_support_uses_an_exclusive_pool_bound() {
        for version in [1, 2, GENERALIZED_HINTS_VERSION, 99] {
            let mut hints = GeneralizedHints {
                version,
                items: vec![ItemHints {
                    file: "src/lib.rs".into(),
                    item: "answer".to_owned(),
                    candidates: vec![ranked(Killer {
                        package: "a".to_owned(),
                        target: "lib".to_owned(),
                        test: "first".to_owned(),
                    })],
                }],
                binaries: vec![FileBinaryHints {
                    file: "src/lib.rs".into(),
                    candidates: vec![ranked(BinaryHint {
                        package: "a".to_owned(),
                        target: "lib".to_owned(),
                    })],
                }],
                test_sets: vec![vec![]],
                reach: vec![ReachCluster {
                    site: SiteIdentity::from_mutant(&fixtures::mutant()),
                    test_set: 0,
                }],
            }
            .migrated();
            assert_eq!(hints.version, if version <= 2 { GENERALIZED_HINTS_VERSION } else { version });
            let item = &hints.items[0].candidates[0];
            let binary = &hints.binaries[0].candidates[0];
            let expected = if version == 1 { (1, 0, 0, 0, 0, 2) } else { (0, 4, 3, 120, 7, 2) };
            assert_eq!(
                (item.seeds, item.hits, item.misses, item.measured_ms, item.samples, item.order),
                expected
            );
            assert_eq!(
                (
                    binary.seeds,
                    binary.hits,
                    binary.misses,
                    binary.measured_ms,
                    binary.samples,
                    binary.order
                ),
                expected
            );
            assert_eq!(hints.supported().is_some(), version != 99);
            hints.reach[0].test_set = 1;
            assert!(hints.supported().is_none());
        }
    }

    #[test]
    fn survivor_identical_test_bytes_at_a_different_current_source_path_cannot_revalidate_a_recorded_kill() {
        let root = Utf8PathBuf::from("workspace");
        let body = "#[test] fn caught() {}\n";
        let original = root.join("src/tests.rs");
        let original_index = Killers::scan_complete_with(core::slice::from_ref(&original), true, |path| {
            assert_eq!(path, original);
            Ok(body.as_bytes().to_vec())
        });
        let relocated = root.join("src/relocated_tests.rs");
        let inputs: WorkspaceSnapshot = serde_json::from_value(serde_json::json!({
            "complete": true,
            "files": [
                {"path": "src/lib.rs", "digest": digest(b"pub fn answer() {}\n"), "size": 19},
                {"path": "src/relocated_tests.rs", "digest": digest(body.as_bytes()), "size": body.len()},
                {"path": "src/tests.rs", "digest": digest(body.as_bytes()), "size": body.len()},
            ]
        }))
        .expect("controlled source generations form a complete snapshot");
        let context = context_in(&plain(), None, &[]).expect("the scripted toolchain gives a context");
        let record = RunRecord::from_snapshot_with_roots(
            &root,
            &[killed("relocated-killer", Some("caught"))],
            &context,
            inputs.clone(),
            &original_index,
            HashMap::default(),
            false,
        )
        .expect("the original killer is bound to the controlled source generation");
        let entry = record
            .files
            .iter()
            .flat_map(|file| &file.mutants)
            .find(|entry| entry.id.as_str() == "relocated-killer")
            .expect("the recorded mutant exists");
        let recorded_files = record.files.iter().map(|file| (file.path.as_path(), file)).collect();
        assert!(still_killed(entry, &original_index, &recorded_files, &root, &inputs));
        let relocated_index = Killers::scan_complete_with(std::slice::from_ref(&relocated), true, |path| {
            assert_eq!(path, relocated);
            Ok(body.as_bytes().to_vec())
        });
        assert_eq!(
            relocated_index.file_digest(&relocated),
            original_index.file_digest(&root.join("src/tests.rs")),
            "content equality alone must not erase source identity",
        );
        assert!(!still_killed(entry, &relocated_index, &recorded_files, &root, &inputs));
    }

    #[test]
    fn survivor_compilation_root_normalization_sorts_interleaved_paths_before_deduplicating() {
        let root = Utf8Path::new("workspace");
        let first = root.join("crates/a");
        let second = root.join("crates/b");
        let mut roots = vec![second.clone(), first.clone(), second.clone(), first.clone()];
        normalize_compilation_roots(&mut roots);
        assert_eq!(roots, [first, second]);
    }

    #[test]
    fn checked_plan_snapshot_sorts_deduplicates_roots_and_honors_current_generation_requirement() {
        let (_dir, root) = cache_workspace("record-plan-root-table-");
        let mut plan = cache_plan(
            &root,
            vec![package_mutant("a-unviable", "a", "crates/a/src/lib.rs", Outcome::CompileError)],
            true,
        );
        plan.specs
            .insert("alias".to_owned(), (Utf8PathBuf::from("crates/b"), "0.1.0".to_owned()));
        plan.reach.get_mut("a").expect("package a reach").insert("alias".to_owned());
        let inputs = RunRecord::snapshot(&root, &root.join(FILE));
        let record = RunRecord::from_plan_snapshot_checked(&plan, &envelope(), inputs.clone(), &Killers::default(), true)
            .expect("unchanged generation");
        assert_eq!(
            record.compilation_roots["a"],
            [Utf8PathBuf::from("crates/a"), Utf8PathBuf::from("crates/b")]
        );
        fs::write(root.join("crates/a/src/lib.rs"), "pub fn changed() {}\n").expect("different source generation");
        assert!(RunRecord::from_plan_snapshot_checked(&plan, &envelope(), inputs.clone(), &Killers::default(), true).is_none());
        assert!(RunRecord::from_plan_snapshot_checked(&plan, &envelope(), inputs, &Killers::default(), false).is_some());
    }

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "the matrix exercises every persisted-verdict provenance condition"
    )]
    fn killed_revalidation_requires_every_provenance_and_snapshot_condition() {
        let (_dir, root) = workspace("record-killed-revalidation-", "pub fn answer() {}\n");
        let index = killers(&root, "mod tests { #[test] fn caught() {} }\n");
        let record = from_run(&root, &[killed("caught-mutant", Some("tests::caught"))], &envelope());
        let entry = record
            .files
            .iter()
            .flat_map(|file| &file.mutants)
            .next()
            .expect("recorded killed mutant")
            .clone();
        assert_eq!(entry.killer_file.as_deref(), Some(Utf8Path::new("src/tests.rs")));
        let inputs = record.inputs.clone();
        let files: HashMap<&Utf8Path, &RecordedFile> = record.files.iter().map(|file| (file.path.as_path(), file)).collect();
        assert!(still_killed(&entry, &index, &files, &root, &inputs));
        let nested_root = root.join("nested");
        for missing in [
            "name",
            "recorded-path",
            "unknown-test",
            "outside-root",
            "moved-path",
            "missing-file",
        ] {
            let mut changed = entry.clone();
            match missing {
                "name" => changed.killed_by = None,
                "recorded-path" => changed.killer_file = None,
                "unknown-test" => changed.killed_by = Some("tests::absent".to_owned()),
                "moved-path" => changed.killer_file = Some("src/other.rs".into()),
                _ => {}
            }
            let empty = HashMap::default();
            assert!(
                !still_killed(
                    &changed,
                    &index,
                    if missing == "missing-file" { &empty } else { &files },
                    if missing == "outside-root" { nested_root.as_path() } else { &root },
                    &inputs
                ),
                "{missing}"
            );
        }
        let file = record
            .files
            .iter()
            .find(|file| file.path == "src/tests.rs")
            .expect("recorded test source");
        assert!(is_unchanged(file, &inputs));
        for dimension in ["missing", "size", "digest"] {
            let mut changed_inputs = inputs.clone();
            match dimension {
                "missing" => changed_inputs.files.retain(|current| current.path != file.path),
                "size" => {
                    changed_inputs
                        .files
                        .iter_mut()
                        .find(|current| current.path == file.path)
                        .expect("current source")
                        .size += 1;
                }
                _ => {
                    changed_inputs
                        .files
                        .iter_mut()
                        .find(|current| current.path == file.path)
                        .expect("current source")
                        .digest = "different".to_owned();
                }
            }
            assert!(!is_unchanged(file, &changed_inputs), "{dimension}");
            assert!(!still_killed(&entry, &index, &files, &root, &changed_inputs), "{dimension}");
        }
        let mut changed_file = file.clone();
        changed_file.digest = "new digest".to_owned();
        let mut changed_inputs = inputs;
        changed_inputs
            .files
            .iter_mut()
            .find(|current| current.path == file.path)
            .expect("current source")
            .digest = changed_file.digest.clone();
        let mut changed_files = files.clone();
        changed_files.insert(changed_file.path.as_path(), &changed_file);
        assert!(is_unchanged(&changed_file, &changed_inputs));
        assert!(
            !still_killed(&entry, &index, &changed_files, &root, &changed_inputs),
            "matching current bytes do not replace the killer index's observed digest"
        );
        let mut legacy_reusable = from_run(&root, &[killed("caught-mutant", Some("tests::caught"))], &envelope());
        legacy_reusable
            .files
            .iter_mut()
            .flat_map(|file| &mut file.mutants)
            .for_each(|entry| entry.reusable = true);
        assert!(legacy_reusable.settled(&root, Trust::Free, &index, &record.context).0.is_empty());
        assert_eq!(
            legacy_reusable
                .settled(&root, Trust::Settled, &index, &record.context)
                .0
                .get(&entry.id),
            Some(&Outcome::Killed)
        );
    }

    #[test]
    fn untracked_build_inputs_make_the_snapshot_incomplete_even_when_every_known_file_is_readable() {
        let (_dir, root) = workspace("record-untracked-snapshot-", "pub fn answer() {}\n");
        assert!(RunRecord::snapshot_with_external(&root, &root.join(FILE), &[], false).is_complete());
        assert!(!RunRecord::snapshot_with_external(&root, &root.join(FILE), &[], true).is_complete());
    }

    #[test]
    fn record_publication_error_stages_preserve_prior_bytes_and_raise_their_owned_notes() {
        let (_dir, root) = workspace("record-publication-error-table-", "pub fn answer() {}\n");
        let record = from_run(&root, &[unviable("compiler")], &envelope());
        let foreign = RunRecord {
            version: VERSION + 1,
            ..from_run(&root, &[unviable("compiler")], &envelope())
        };
        let bytes = serde_json::to_vec(&foreign).expect("foreign JSON");
        fs::write(root.join(FILE), &bytes).expect("foreign completed record");
        fs::write(root.join(INCOMPLETE_FILE), &bytes).expect("foreign partial record");
        assert!(
            record
                .store_completed(&root)
                .expect_err("foreign completed record is not overwritten")
                .to_string()
                .contains("refusing to overwrite campaign state")
        );
        assert!(
            record
                .store_incomplete_convergence(&root)
                .expect_err("foreign partial record is not overwritten")
                .to_string()
                .contains("refusing to overwrite incomplete campaign learning")
        );
        assert_eq!(fs::read(root.join(FILE)).expect("prior completed bytes"), bytes);
        assert_eq!(fs::read(root.join(INCOMPLETE_FILE)).expect("prior partial bytes"), bytes);
        let notes = crate::notes::Run::new();
        let _scope = crate::notes::enter(Some(&notes));
        RunRecord::store_probes(&root, &HashMap::default());
        let raised = crate::notes::drain();
        assert_eq!(raised.len(), 1);
        assert!(raised[0].starts_with("did not overwrite campaign state:"));
        fs::remove_file(root.join(FILE)).expect("remove foreign completed record");
        fs::remove_file(root.join(INCOMPLETE_FILE)).expect("remove foreign partial record");
        let blocked = root.join(".blocked-stage");
        fs::create_dir(&blocked).expect("blocked staging destination");
        crate::elements::next_scratch_path(blocked.clone());
        RunRecord::store_probes(&root, &HashMap::default());
        let raised = crate::notes::drain();
        assert_eq!(raised.len(), 1);
        assert!(raised[0].starts_with("could not save run-record hints:"));
        assert!(!root.join(FILE).exists());
        crate::elements::next_scratch_path(blocked.clone());
        assert!(
            record
                .store_incomplete_convergence(&root)
                .expect_err("partial publication staging fails")
                .to_string()
                .contains("could not save incomplete compiler learning")
        );
        assert!(!root.join(INCOMPLETE_FILE).exists());
        crate::elements::next_scratch_path(blocked);
        assert!(
            record
                .store_completed(&root)
                .expect_err("completed publication staging fails")
                .to_string()
                .contains("could not save completed campaign state")
        );
        assert!(!root.join(FILE).exists());
        fs::create_dir(root.join(INCOMPLETE_FILE)).expect("directory cannot be cleared by remove_file");
        assert!(
            record
                .store_completed(&root)
                .expect_err("failed partial-state removal is reported")
                .to_string()
                .contains("could not clear incomplete campaign learning")
        );
    }

    #[test]
    fn incomplete_convergence_retains_only_nonempty_compiler_evidence_files() {
        let (_dir, root) = workspace("record-incomplete-file-retention-", "pub fn answer() {}\n");
        fs::write(root.join("src/other.rs"), "pub fn other() {}\n").expect("test-derived file");
        let record = from_run(
            &root,
            &[unviable("compiler"), mutant("survivor", "src/other.rs", Outcome::Survived)],
            &envelope(),
        );
        let stored = record.store_incomplete_convergence(&root).expect("partial compiler evidence");
        assert_eq!(stored.files.len(), 1);
        assert_eq!(stored.files[0].path.as_str(), "src/lib.rs");
        assert_eq!(stored.files[0].mutants.len(), 1);
        assert_eq!(stored.files[0].mutants[0].outcome, Outcome::CompileError);
        let loaded = RunRecord::load_incomplete(&root);
        assert_eq!(loaded.files.len(), 1);
        assert_eq!(loaded.files[0].mutants[0].id.as_str(), "compiler");
    }

    #[test]
    fn record_iteration_skips_empty_files_and_visits_every_later_entry() {
        let entry = |id: &str, outcome| Entry {
            id: id.to_owned().into(),
            outcome,
            compiler_reason: None,
            reusable: true,
            killed_by: None,
            killer: None,
            killer_file: None,
            elapsed_ms: 0,
            suppression: None,
            site: None,
            timeout_recheck: None,
        };
        let file = |path: &str, mutants| RecordedFile {
            path: path.into(),
            package: "subject".to_owned(),
            digest: String::new(),
            size: 0,
            mutants,
        };
        let record = RunRecord {
            files: vec![
                file("empty.rs", Vec::new()),
                file("first.rs", vec![entry("first", Outcome::Killed)]),
                file("also-empty.rs", Vec::new()),
                file(
                    "last.rs",
                    vec![entry("second", Outcome::Survived), entry("third", Outcome::CompileError)],
                ),
            ],
            population: None,
            ..RunRecord::default()
        };

        assert_eq!(
            record.iter().collect::<Vec<_>>(),
            [
                ("first", Outcome::Killed),
                ("second", Outcome::Survived),
                ("third", Outcome::CompileError),
            ]
        );
    }

    #[test]
    fn killer_identity_round_trips_and_legacy_entries_remain_readable() {
        let entry = Entry {
            id: "a".to_owned().into(),
            outcome: Outcome::Killed,
            compiler_reason: None,
            reusable: true,
            killed_by: Some("tests::caught".to_owned()),
            killer: Some(Killer {
                package: "subject".to_owned(),
                target: "test:shared".to_owned(),
                test: "tests::caught".to_owned(),
            }),
            killer_file: None,
            elapsed_ms: 7,
            suppression: None,
            site: None,
            timeout_recheck: None,
        };
        let mut value = serde_json::to_value(&entry).expect("record entry");
        let round_trip: Entry = serde_json::from_value(value.clone()).expect("current record entry");

        assert_eq!(round_trip.killer, entry.killer);
        let killer = round_trip.killer.as_ref().expect("round-tripped killer");
        assert!(killer.names("subject", "test:shared"));
        assert!(!killer.names("subject", "lib:shared"));

        let _killer = value.as_object_mut().expect("entry is an object").remove("killer");
        let legacy: Entry = serde_json::from_value(value).expect("legacy record entry");

        assert_eq!(legacy.killed_by.as_deref(), Some("tests::caught"));
        assert_eq!(legacy.killer, None);

        let legacy_killer = Killer {
            package: "subject".to_owned(),
            target: "shared".to_owned(),
            test: "tests::caught".to_owned(),
        };
        assert!(legacy_killer.names("subject", "test:shared"));
    }

    use crate::testing::workdir;

    fn mutant(id: &str, file: &str, outcome: Outcome) -> Mutant {
        Mutant {
            id: id.to_owned().into(),
            file: (Utf8PathBuf::from(file)).into(),
            mutator: ("arith".to_owned()).into(),
            item_path: ("subject::add".to_owned()).into(),
            original: "+".to_owned().into(),
            replacement: "-".to_owned().into(),
            outcome,
            ..fixtures::mutant()
        }
    }

    #[test]
    fn site_identity_is_independent_of_mutant_id_and_replacement_index() {
        let first = mutant("old-id", "src/lib.rs", Outcome::Killed);
        let changed_replacement = Mutant {
            id: "new-id".into(),
            replacement_index: first.replacement_index + 1,
            replacement: "*".into(),
            ..first.clone()
        };

        assert_eq!(SiteIdentity::from_mutant(&first), SiteIdentity::from_mutant(&changed_replacement));
    }

    #[test]
    fn site_identity_does_not_alias_distinct_text_or_occurrences() {
        let first = mutant("first", "src/lib.rs", Outcome::Killed);
        let distinct_text = Mutant {
            id: "distinct-text".into(),
            original: " /* formatting */ - ".into(),
            ..first.clone()
        };
        let shifted_occurrence = Mutant {
            id: "shifted-occurrence".into(),
            occurrence: first.occurrence + 1,
            ..first.clone()
        };

        assert_ne!(SiteIdentity::from_mutant(&first), SiteIdentity::from_mutant(&distinct_text));
        assert_ne!(SiteIdentity::from_mutant(&first), SiteIdentity::from_mutant(&shifted_occurrence));
    }

    #[test]
    fn site_identity_serializes_the_stable_site_digest_instead_of_source_text() {
        let spaced = Mutant {
            original: "left /* reason */  +\n right".into(),
            ..mutant("site", "src/lib.rs", Outcome::Killed)
        };

        let value = serde_json::to_value(SiteIdentity::from_mutant(&spaced)).expect("site identity should serialize");

        assert_eq!(
            value["digest"],
            format!("{:032x}", crate::model::site_key("subject::add", "arith", "left + right"))
        );
        assert!(value.get("normalizedText").is_none());
        assert!(value.get("replacementIndex").is_none());
    }

    #[test]
    fn legacy_site_source_text_deserializes_to_the_same_stable_digest() {
        let legacy = serde_json::json!({
            "file": "src/lib.rs",
            "item": "subject::add",
            "mutator": "arith",
            "normalizedText": "left + right",
            "occurrence": 0,
        });

        let loaded: SiteIdentity = serde_json::from_value(legacy).expect("legacy site identity");
        let current = SiteIdentity::from_mutant(&Mutant {
            original: "left /* reason */ + right".into(),
            ..mutant("site", "src/lib.rs", Outcome::Killed)
        });

        assert_eq!(loaded, current);
    }

    #[test]
    fn supported_generalized_hints_replace_an_unsupported_collection() {
        let mut earlier = GeneralizedHints {
            version: GENERALIZED_HINTS_VERSION + 1,
            items: vec![ItemHints {
                file: "src/old.rs".into(),
                item: "old".to_owned(),
                candidates: Vec::new(),
            }],
            ..GeneralizedHints::default()
        };
        let newer = GeneralizedHints {
            items: vec![ItemHints {
                file: "src/new.rs".into(),
                item: "new".to_owned(),
                candidates: Vec::new(),
            }],
            ..GeneralizedHints::empty_supported()
        };

        earlier.merge_from(newer.clone());

        assert_eq!(earlier, newer);
    }

    #[test]
    fn generalized_serialization_interns_repeated_test_and_binary_identities() {
        let killer = Killer {
            package: "subject".to_owned(),
            target: "lib".to_owned(),
            test: "tests::shared".to_owned(),
        };
        let binary = BinaryHint {
            package: "subject".to_owned(),
            target: "lib".to_owned(),
        };
        let hints = GeneralizedHints {
            version: GENERALIZED_HINTS_VERSION,
            items: vec![ItemHints {
                file: "src/lib.rs".into(),
                item: "subject::add".to_owned(),
                candidates: vec![RankedHint {
                    candidate: killer.clone(),
                    seeds: 1,
                    hits: 1,
                    misses: 0,
                    measured_ms: 2,
                    samples: 1,
                    order: 0,
                }],
            }],
            binaries: vec![FileBinaryHints {
                file: "src/lib.rs".into(),
                candidates: vec![RankedHint {
                    candidate: binary,
                    seeds: 1,
                    hits: 1,
                    misses: 0,
                    measured_ms: 2,
                    samples: 1,
                    order: 0,
                }],
            }],
            test_sets: vec![vec![killer]],
            reach: Vec::new(),
        };

        let value = serde_json::to_value(&hints).expect("compact generalized hints");
        let round_trip: GeneralizedHints = serde_json::from_value(value.clone()).expect("compact generalized hints round trip");

        assert_eq!(round_trip, hints);
        assert_eq!(value["killers"].as_array().expect("killer pool").len(), 1);
        assert_eq!(value["binaryIdentities"].as_array().expect("binary identity pool").len(), 1);
        assert_eq!(value["items"][0]["candidates"][0]["candidate"], 0);
        assert_eq!(value["testSets"][0][0], 0);
        assert_eq!(value["binaries"][0]["candidates"][0]["candidate"], 0);
        assert_eq!(value.to_string().matches("tests::shared").count(), 1);
    }

    #[test]
    fn current_records_accept_and_migrate_version_one_generalized_hints() {
        let (_dir, root) = workspace("record-legacy-generalized-", "");
        let mut stored = serde_json::to_value(RunRecord::default()).expect("record JSON");
        stored["version"] = VERSION.into();
        stored["generalized"] = serde_json::json!({
            "version": 1,
            "items": [{
                "file": "src/lib.rs",
                "item": "subject::add",
                "candidates": [{
                    "candidate": {
                        "package": "subject",
                        "target": "lib",
                        "test": "tests::legacy"
                    },
                    "seeds": 0,
                    "hits": 4,
                    "misses": 3,
                    "measuredMs": 120,
                    "samples": 7,
                    "order": 2
                }]
            }],
            "binaries": [],
            "testSets": [],
            "reach": []
        });
        fs::write(root.join(FILE), serde_json::to_vec(&stored).expect("record JSON")).expect("legacy record");

        let loaded = RunRecord::load_for_update(&root, FILE)
            .expect("current state remains readable")
            .expect("legacy state exists");
        let candidate = &loaded.generalized.items[0].candidates[0];

        assert_eq!(loaded.generalized.version, GENERALIZED_HINTS_VERSION);
        assert_eq!(candidate.candidate.test, "tests::legacy");
        assert_eq!(candidate.seeds, 1);
        assert_eq!(
            (candidate.hits, candidate.misses, candidate.measured_ms, candidate.samples),
            (0, 0, 0, 0)
        );
    }

    #[test]
    fn version_eleven_records_are_ignored_after_killer_provenance_changed() {
        let dir = workdir("record-legacy-target-identity-");
        let root = Utf8PathBuf::from_path_buf(dir.path().to_path_buf()).expect("the work directory should be UTF-8");
        let mut stored = serde_json::to_value(RunRecord::default()).expect("record JSON");
        stored["version"] = (VERSION - 1).into();
        fs::write(root.join(FILE), serde_json::to_vec(&stored).expect("record JSON")).expect("legacy record");

        assert!(RunRecord::load_raw(&root).is_none());
        assert!(matches!(
            RunRecord::load_for_update(&root, FILE),
            Err(UpdateLoadError::UnsupportedVersion { version: 11, .. })
        ));
    }

    #[test]
    fn version_two_generalized_hints_migrate_without_losing_observations() {
        let hints: GeneralizedHints = serde_json::from_value(serde_json::json!({
            "version": 2,
            "items": [{
                "file": "src/lib.rs",
                "item": "subject::add",
                "candidates": [{
                    "candidate": {
                        "package": "subject",
                        "target": "lib",
                        "test": "tests::legacy"
                    },
                    "seeds": 2,
                    "hits": 4,
                    "misses": 3,
                    "measuredMs": 120,
                    "samples": 7,
                    "order": 2
                }]
            }],
            "binaries": [],
            "testSets": [],
            "reach": []
        }))
        .expect("version two generalized hints");
        let candidate = &hints.items[0].candidates[0];

        assert_eq!(hints.version, GENERALIZED_HINTS_VERSION);
        assert_eq!(candidate.candidate.target, "lib");
        assert_eq!(
            (
                candidate.seeds,
                candidate.hits,
                candidate.misses,
                candidate.measured_ms,
                candidate.samples
            ),
            (2, 4, 3, 120, 7)
        );
    }

    fn workspace(prefix: &str, body: &str) -> (tempfile::TempDir, Utf8PathBuf) {
        let dir = workdir(prefix);
        let root = Utf8PathBuf::from_path_buf(dir.path().to_path_buf()).expect("the work directory should be UTF-8");

        crate::testing::write_fixture(root.as_std_path(), &[("src/lib.rs", body)]);

        (dir, root)
    }

    #[test]
    fn completed_campaign_does_not_overwrite_an_unsupported_record() {
        let (_dir, root) = workspace("record-unsupported-update-", "");
        let path = root.join(FILE);
        let unsupported = r#"{"version":999,"future":"state"}"#;
        fs::write(&path, unsupported).expect("unsupported record should be writable");

        let error = RunRecord::default()
            .store_completed(&root)
            .expect_err("an unsupported record must not be replaced");
        let leaf = error
            .source()
            .and_then(|cause| cause.downcast_ref::<UpdateLoadError>())
            .expect("the aggregate error retains the update-safety failure");

        assert!(matches!(leaf, UpdateLoadError::UnsupportedVersion { version: 999, .. }));
        assert_eq!(fs::read_to_string(path).expect("unsupported record remains"), unsupported);
    }

    #[test]
    fn completed_campaign_does_not_replace_state_that_cannot_be_read() {
        let (_dir, root) = workspace("record-unreadable-update-", "");
        let path = root.join(FILE);
        fs::create_dir(&path).expect("a directory provides deterministic unreadable record state");

        let error = RunRecord::default()
            .store_completed(&root)
            .expect_err("unreadable state must not be replaced");
        let leaf = error
            .source()
            .and_then(|cause| cause.downcast_ref::<UpdateLoadError>())
            .expect("the aggregate error retains the update-safety failure");

        assert!(matches!(leaf, UpdateLoadError::Read { .. }));
        assert!(path.is_dir(), "the unreadable state remains untouched");
    }

    /// Indexes the tests declared by a file written into the workspace for the purpose.
    fn killers(root: &Utf8PathBuf, body: &str) -> Killers {
        let path = root.join("src/tests.rs");

        fs::write(&path, body).expect("the test source should be writable");

        Killers::scan(&[path])
    }

    fn killed(id: &str, by: Option<&str>) -> Mutant {
        Mutant {
            killed_by: by.map(str::to_owned),
            elapsed_ms: 42,
            ..mutant(id, "src/lib.rs", Outcome::Killed)
        }
    }

    /// The build context every test writes and reads under unless it is varying one.
    fn envelope() -> ContextDigest {
        context(&plain()).expect("a named toolchain gives a context")
    }

    fn from_run(root: &Utf8Path, mutants: &[Mutant], context: &ContextDigest) -> RunRecord {
        RunRecord::from_run(root, mutants, context, &[root.join("src"), root.join("tests")])
    }

    fn package_mutant(id: &str, package: &str, file: &str, outcome: Outcome) -> Mutant {
        Mutant {
            package: package.to_owned().into(),
            ..mutant(id, file, outcome)
        }
    }

    fn cache_plan(root: &Utf8Path, mutants: Vec<Mutant>, a_depends_on_b: bool) -> Plan {
        let mut a_reach = HashSet::default();
        let _inserted = a_reach.insert("a".to_owned());
        if a_depends_on_b {
            let _inserted = a_reach.insert("b".to_owned());
        }
        let mut b_reach = HashSet::default();
        let _inserted = b_reach.insert("b".to_owned());
        let mut reach = HashMap::default();
        let _previous = reach.insert("a".to_owned(), a_reach);
        let _previous = reach.insert("b".to_owned(), b_reach);
        let mut specs = HashMap::default();
        let _previous = specs.insert("a".to_owned(), (Utf8PathBuf::from("crates/a"), "0.1.0".to_owned()));
        let _previous = specs.insert("b".to_owned(), (Utf8PathBuf::from("crates/b"), "0.1.0".to_owned()));

        Plan {
            root: root.to_owned(),
            files: Vec::new(),
            mutants,
            suppressed: 0,
            idle: Vec::new(),
            sharded_out: 0,
            settled_out: 0,
            digests: HashMap::default(),
            skipped: Vec::new(),
            reach,
            specs,
        }
    }

    fn cache_workspace(prefix: &str) -> (tempfile::TempDir, Utf8PathBuf) {
        let dir = workdir(prefix);
        let root = Utf8PathBuf::from_path_buf(dir.path().to_path_buf()).expect("the work directory should be UTF-8");

        for package in ["a", "b"] {
            crate::testing::write_fixture(
                root.as_std_path(),
                &[
                    (
                        &format!("crates/{package}/Cargo.toml"),
                        &format!("[package]\nname = \"{package}\"\nversion = \"0.1.0\"\n"),
                    ),
                    (
                        &format!("crates/{package}/src/lib.rs"),
                        &format!("pub fn {package}() -> bool {{ true }}\n"),
                    ),
                ],
            );
        }

        crate::testing::write_fixture(
            root.as_std_path(),
            &[
                ("Cargo.toml", "[workspace]\nmembers = [\"crates/a\", \"crates/b\"]\n"),
                ("Cargo.lock", "# lock\n"),
            ],
        );

        (dir, root)
    }

    fn from_plan(plan: &Plan) -> RunRecord {
        let inputs = WorkspaceSnapshot::capture(&plan.root, &[]);

        RunRecord::from_plan_snapshot(plan, &envelope(), inputs, &Killers::default())
            .expect("an unchanged workspace should produce a record")
    }

    /// The same context under a different compiler, and identical in every other term.
    fn under_another_toolchain() -> ContextDigest {
        context(&Context {
            toolchain: Some("1.91.0"),
            ..plain()
        })
        .expect("a named toolchain gives a context")
    }

    /// The same context under a different feature selection, and identical in every other term.
    fn under_another_feature_set() -> ContextDigest {
        let features = ["extra".to_owned()];

        context(&Context {
            features: &features,
            ..plain()
        })
        .expect("a named toolchain gives a context")
    }

    /// No observed test verdict can become durable evidence about a later run.
    #[test]
    fn only_compiler_unviability_is_reused() {
        let (_dir, root) = workspace("record-unsettled-", "fn add() {}");
        let population = [
            mutant("killed", "src/lib.rs", Outcome::Killed),
            mutant("survivor", "src/lib.rs", Outcome::Survived),
            mutant("flake", "src/lib.rs", Outcome::Flaky),
            mutant("unbuilt", "src/lib.rs", Outcome::NotBuilt),
            mutant("hungry", "src/lib.rs", Outcome::OutOfMemory),
            mutant("uncovered", "src/lib.rs", Outcome::NoCoverage),
            mutant("pending", "src/lib.rs", Outcome::Pending),
            mutant("slow", "src/lib.rs", Outcome::Timeout),
            mutant("skipped", "src/lib.rs", Outcome::Ignored),
            mutant("unviable", "src/lib.rs", Outcome::CompileError),
        ];

        let record = from_run(&root, &population, &envelope());
        let (settled, _declined) = record.settled(&root, Trust::Settled, &Killers::default(), &envelope());

        assert_eq!(settled.len(), 1, "{settled:?}");
        assert_eq!(settled.get("unviable"), Some(&Outcome::CompileError));
    }

    #[test]
    fn compiler_policy_epoch_rejects_same_profile_cached_unviability() {
        let current = ContextDigest {
            config: Some("controlled".to_owned()),
            ..context_in(
                &Context {
                    profile: Some("test"),
                    ..plain()
                },
                None,
                &[],
            )
            .expect("the controlled context supplies a compiler identity")
        };
        assert!(Tier::Unviability.admits(&current, &current));
        for tool in [
            term(
                Term::Tool,
                &[env!("CARGO_PKG_VERSION").as_bytes(), &MUTANT_ID_VERSION.to_le_bytes()],
            ),
            term(
                Term::Tool,
                &[
                    env!("CARGO_PKG_VERSION").as_bytes(),
                    &MUTANT_ID_VERSION.to_le_bytes(),
                    b"compiler-evidence-policy",
                    &5_u32.to_le_bytes(),
                ],
            ),
            term(
                Term::Tool,
                &[
                    env!("CARGO_PKG_VERSION").as_bytes(),
                    &MUTANT_ID_VERSION.to_le_bytes(),
                    b"compiler-evidence-policy",
                    &6_u32.to_le_bytes(),
                ],
            ),
        ] {
            let legacy = ContextDigest { tool, ..current.clone() };
            assert!(!Tier::Unviability.admits(&legacy, &current));
            assert_eq!(legacy.differences(&current), [Term::Tool]);
            assert!(Tier::Ordering.admits(&legacy, &current));
        }
    }

    #[test]
    fn a_cached_mutant_is_settled_when_its_file_is_unchanged() {
        let (_dir, root) = workspace("record-hit-", "fn add() {}");
        let cache = from_run(&root, &[mutant("abc", "src/lib.rs", Outcome::CompileError)], &envelope());

        assert_eq!(
            cache.settled(&root, Trust::Free, &Killers::default(), &envelope()).0.get("abc"),
            Some(&Outcome::CompileError)
        );
    }

    /// The invalidation that makes this safe. A mutant that could not compile against one version
    /// of the surrounding types may compile against the next, and assuming otherwise would drop a
    /// mutant that might have survived out of the denominator.
    #[test]
    fn a_cached_mutant_is_retried_when_its_file_changed() {
        let (_dir, root) = workspace("record-miss-", "fn add() {}");
        let cache = from_run(&root, &[mutant("abc", "src/lib.rs", Outcome::CompileError)], &envelope());

        fs::write(root.join("src/lib.rs"), "fn add(a: i32) -> i32 { a }").expect("the source should be rewritable");

        assert!(
            cache.settled(&root, Trust::Free, &Killers::default(), &envelope()).0.is_empty(),
            "an edited file must not carry its unviability"
        );
    }

    /// A file that has been deleted or moved is treated as changed, because the only alternative is
    /// to assume something about source nobody can read.
    #[test]
    fn a_cached_mutant_is_retried_when_its_file_is_gone() {
        let (_dir, root) = workspace("record-gone-", "fn add() {}");
        let cache = from_run(&root, &[mutant("abc", "src/lib.rs", Outcome::CompileError)], &envelope());

        fs::remove_file(root.join("src/lib.rs")).expect("the source should be removable");

        assert!(cache.settled(&root, Trust::Free, &Killers::default(), &envelope()).0.is_empty());
    }

    #[test]
    fn an_unrelated_package_change_preserves_unviability_but_not_test_verdicts() {
        let (_dir, root) = cache_workspace("record-package-input-");
        let unviable = package_mutant("unviable", "a", "crates/a/src/lib.rs", Outcome::CompileError);
        let survived = package_mutant("survived", "a", "crates/a/src/lib.rs", Outcome::Survived);
        let plan = cache_plan(&root, vec![unviable, survived], false);
        let record = from_plan(&plan);

        fs::write(root.join("crates/b/src/lib.rs"), "pub fn b() -> bool { false }\n").expect("unrelated source edit");

        let settled = record.settled(&root, Trust::Settled, &Killers::default(), &envelope()).0;

        assert_eq!(settled.get("unviable"), Some(&Outcome::CompileError));
        assert!(!settled.contains_key("survived"));
    }

    #[test]
    fn a_narrow_run_writes_back_safe_unviability_after_an_unrelated_change() {
        let (_dir, root) = cache_workspace("record-package-writeback-");
        let unviable = package_mutant("unviable", "a", "crates/a/src/lib.rs", Outcome::CompileError);
        let survived = package_mutant("survived", "a", "crates/a/src/lib.rs", Outcome::Survived);
        let earlier_plan = cache_plan(&root, vec![unviable, survived], false);
        let earlier = from_plan(&earlier_plan);

        fs::write(root.join("crates/b/src/lib.rs"), "pub fn b() -> bool { false }\n").expect("unrelated source edit");
        let fresh = package_mutant("fresh", "b", "crates/b/src/lib.rs", Outcome::CompileError);
        let current_plan = cache_plan(&root, vec![fresh], false);
        let current = from_plan(&current_plan);
        let merged = current.absorbing(&earlier, false);
        let settled = merged.settled(&root, Trust::Settled, &Killers::default(), &envelope()).0;

        assert_eq!(settled.get("unviable"), Some(&Outcome::CompileError));
        assert_eq!(settled.get("fresh"), Some(&Outcome::CompileError));
        assert!(!settled.contains_key("survived"));
    }

    /// Builds a controlled single-file campaign with matching context and complete source inputs.
    fn memory_record(source: &str, mutants: &[Mutant]) -> RunRecord {
        let digest = digest(source.as_bytes());
        let size = u64::try_from(source.len()).expect("the short source fixture fits u64");
        RunRecord {
            version: VERSION,
            context: ContextDigest {
                target: Some("target".to_owned()),
                config: Some("config".to_owned()),
                environment: Some("environment".to_owned()),
                ..ContextDigest::default()
            },
            files: vec![RecordedFile {
                path: "src/lib.rs".into(),
                package: "subject".to_owned(),
                digest: digest.clone(),
                size,
                mutants: mutants
                    .iter()
                    .map(|mutant| Entry {
                        id: mutant.id.clone(),
                        outcome: mutant.outcome,
                        compiler_reason: None,
                        reusable: settled_verdict(mutant.outcome),
                        killed_by: None,
                        killer: None,
                        killer_file: None,
                        elapsed_ms: 0,
                        suppression: None,
                        site: None,
                        timeout_recheck: None,
                    })
                    .collect(),
            }],
            population: Some(mutants.iter().map(|mutant| mutant.id.clone()).collect()),
            inputs: serde_json::from_value(serde_json::json!({
                "complete": true,
                "files": [{ "path": "src/lib.rs", "digest": digest, "size": size }]
            }))
            .expect("the in-memory snapshot supplies a complete source file"),
            compilation_roots: std::iter::once(("subject".to_owned(), vec![Utf8PathBuf::new()])).collect(),
            ..RunRecord::default()
        }
    }

    #[test]
    fn completed_publication_entry_points_publish_current_evidence() {
        // Native output/readback coverage complements the injected scope-policy regressions.
        let current = memory_record("fn selected() {}", &[mutant("selected", "src/lib.rs", Outcome::CompileError)]);
        for partial in [false, true] {
            let directory = tempfile::tempdir().unwrap();
            let base = Utf8Path::from_path(directory.path()).unwrap();
            let stored = if partial {
                current.store_completed_partial(base)
            } else {
                current.store_completed(base)
            }
            .unwrap();
            let expected = vec![("selected", Outcome::CompileError)];
            assert_eq!(stored.iter().collect::<Vec<_>>(), expected, "partial={partial}");
            assert_eq!(stored.population, current.population, "partial={partial}");
            let loaded = RunRecord::load_required(base).unwrap();
            assert_eq!(loaded.iter().collect::<Vec<_>>(), expected, "partial={partial}");
            assert_eq!(loaded.population, current.population, "partial={partial}");
        }
    }

    #[test]
    fn oct29_publication_preserves_only_the_requested_same_file_scope() {
        // Prior evidence is injected; native output verifies cleanup ordering and persisted scope.
        let selected = mutant("selected", "src/lib.rs", Outcome::CompileError);
        let unselected = mutant("unselected", "src/lib.rs", Outcome::CompileError);
        let current = memory_record("fn first() {} fn second() {}", from_ref(&selected));
        for mode in ["completed", "partial", "incomplete"] {
            let earlier = memory_record("fn first() {} fn second() {}", &[selected.clone(), unselected.clone()]);
            let directory = tempfile::tempdir().unwrap();
            let base = Utf8Path::from_path(directory.path()).unwrap();
            let destination = if mode == "incomplete" { INCOMPLETE_FILE } else { FILE };
            let prior_loaded = Cell::new(false);
            let incomplete_cleared = Cell::new(false);
            let load = |path: &Utf8Path, file: &str| {
                assert_eq!(path, base);
                assert_eq!(file, destination);
                assert!(!prior_loaded.replace(true));
                Ok(Some(earlier))
            };
            let remove = |path: &Utf8Path| {
                assert_eq!(path, base.join(INCOMPLETE_FILE));
                assert!(!incomplete_cleared.replace(true));
                assert!(!base.join(FILE).exists(), "cleanup must precede publication");
                Ok(())
            };

            let stored = match mode {
                "completed" => current.store_completed_with(base, load, remove),
                "partial" => current.store_completed_partial_with(base, load, remove),
                "incomplete" => current.store_incomplete_with(base, load),
                _ => unreachable!(),
            }
            .unwrap();
            assert!(prior_loaded.get(), "{mode}");
            assert_eq!(incomplete_cleared.get(), mode != "incomplete", "{mode}");
            let expected = if mode == "partial" {
                vec![("selected", Outcome::CompileError), ("unselected", Outcome::CompileError)]
            } else {
                vec![("selected", Outcome::CompileError)]
            };
            assert_eq!(stored.iter().collect::<Vec<_>>(), expected, "{mode}");
            let loaded: RunRecord = serde_json::from_slice(&fs::read(base.join(destination)).unwrap()).unwrap();
            assert_eq!(loaded.iter().collect::<Vec<_>>(), expected, "{mode}");
            assert_eq!(loaded.population, current.population, "{mode}");
            if mode != "incomplete" {
                assert!(!base.join(INCOMPLETE_FILE).exists(), "{mode}");
            }
        }
    }

    #[test]
    fn oct29_hint_absorption_respects_nonempty_learning_replacement_and_scope() {
        let killer = Killer {
            package: "subject".into(),
            target: "lib".into(),
            test: "tests::old".into(),
        };
        let fresh = Killer {
            test: "tests::fresh".into(),
            ..killer.clone()
        };
        let earlier = RunRecord {
            hints: [("selected".into(), killer.clone()), ("unselected".into(), killer.clone())]
                .into_iter()
                .collect(),
            ..RunRecord::default()
        };
        for populated in [false, true] {
            for replace in [false, true] {
                for partial in [false, true] {
                    let current = RunRecord {
                        population: Some(vec!["selected".into()]),
                        hints: if populated {
                            std::iter::once(("selected".into(), fresh.clone())).collect()
                        } else {
                            HashMap::default()
                        },
                        replace_knowledge: replace,
                        ..RunRecord::default()
                    };
                    let absorbed = current.absorbed_hints(&earlier, partial);
                    assert_eq!(
                        absorbed.get("selected"),
                        if populated {
                            Some(&fresh)
                        } else if replace {
                            None
                        } else {
                            Some(&killer)
                        },
                        "populated={populated}, replace={replace}, partial={partial}"
                    );
                    assert_eq!(
                        absorbed.get("unselected"),
                        (partial || (!populated && !replace)).then_some(&killer),
                        "populated={populated}, replace={replace}, partial={partial}"
                    );
                }
            }
        }
    }

    #[test]
    fn name_filtered_campaign_retains_unselected_same_file_evidence() {
        let source = "fn first() {} fn second() {}";
        let selected = Mutant {
            item_path: "subject::first".to_owned().into(),
            ..mutant("selected", "src/lib.rs", Outcome::CompileError)
        };
        let unselected = Mutant {
            item_path: "subject::second".to_owned().into(),
            ..mutant("unselected", "src/lib.rs", Outcome::CompileError)
        };
        let selected_killer = Killer {
            package: "subject".to_owned(),
            target: "lib".to_owned(),
            test: "tests::selected".to_owned(),
        };
        let unselected_killer = Killer {
            test: "tests::unselected".to_owned(),
            ..selected_killer.clone()
        };
        let mut earlier = memory_record(source, &[selected.clone(), unselected.clone()]);
        let mut generalized = GeneralizedHints::empty_supported();
        generalized.items.push(ItemHints {
            file: "src/lib.rs".into(),
            item: "second".to_owned(),
            candidates: Vec::new(),
        });
        generalized.test_sets = vec![vec![unselected_killer.clone()]];
        generalized.reach = vec![ReachCluster {
            site: SiteIdentity::from_mutant(&unselected),
            test_set: 0,
        }];
        earlier.replace_knowledge(
            [
                (selected.id.clone(), selected_killer),
                (unselected.id.clone(), unselected_killer.clone()),
            ]
            .into_iter()
            .collect(),
            generalized.clone(),
        );
        let mut current = memory_record(
            source,
            &[Mutant {
                outcome: Outcome::Survived,
                ..selected.clone()
            }],
        );
        let mut new_generalized = GeneralizedHints::empty_supported();
        new_generalized.test_sets = vec![vec![unselected_killer.clone()]];
        new_generalized.reach = vec![ReachCluster {
            site: SiteIdentity::from_mutant(&selected),
            test_set: 0,
        }];
        current.replace_knowledge(HashMap::default(), new_generalized);
        let merged = current.absorbing(&earlier, true);
        let entries = &merged
            .files
            .iter()
            .find(|file| file.path == "src/lib.rs")
            .expect("source record")
            .mutants;

        assert_eq!(
            entries.iter().map(|entry| (&entry.id, entry.outcome)).collect::<Vec<_>>(),
            [(&selected.id, Outcome::Survived), (&unselected.id, Outcome::CompileError)]
        );
        assert_eq!(merged.population, Some(vec![selected.id.clone()]));
        assert!(
            !merged.hints.contains_key(&selected.id),
            "the new verdict clears stale selected learning"
        );
        assert_eq!(merged.hints.get(&unselected.id), Some(&unselected_killer));
        assert_eq!(merged.generalized.items, generalized.items);
        assert_eq!(merged.generalized.reach.len(), 2, "reach hints from both functions survive");

        let full = current.absorbing(&earlier, false);
        assert_eq!(
            full.files
                .iter()
                .find(|file| file.path == "src/lib.rs")
                .expect("source record")
                .mutants
                .len(),
            1
        );
    }

    #[test]
    fn name_filtered_campaign_does_not_carry_same_file_outcomes_after_source_changes() {
        let earlier = memory_record(
            "fn first() {} fn second() {}",
            &[mutant("unselected", "src/lib.rs", Outcome::CompileError)],
        );

        let current = memory_record(
            "fn first() { 1; } fn second() {}",
            &[mutant("selected", "src/lib.rs", Outcome::Survived)],
        );
        let merged = current.absorbing(&earlier, true);
        let entries = &merged
            .files
            .iter()
            .find(|file| file.path == "src/lib.rs")
            .expect("source record")
            .mutants;

        assert_eq!(entries.iter().map(|entry| entry.id.as_ref()).collect::<Vec<_>>(), ["selected"]);
    }

    /// The denominator safety property behind fine-grained invalidation: a source edit that makes
    /// an old compile failure viable must force that mutant back through compilation.
    #[test]
    fn a_package_source_change_never_carries_stale_unviability() {
        let (_dir, root) = cache_workspace("record-package-source-");
        let unviable = package_mutant("unviable", "a", "crates/a/src/lib.rs", Outcome::CompileError);
        let plan = cache_plan(&root, vec![unviable], false);
        let record = from_plan(&plan);

        fs::write(root.join("crates/a/src/lib.rs"), "pub fn a() -> bool { false }\n").expect("package source edit");

        assert!(
            record.settled(&root, Trust::Free, &Killers::default(), &envelope()).0.is_empty(),
            "a newly viable mutant must remain in the denominator"
        );
    }

    #[test]
    fn a_workspace_dependency_change_invalidates_dependent_unviability() {
        let (_dir, root) = cache_workspace("record-dependency-input-");
        let unviable = package_mutant("unviable", "a", "crates/a/src/lib.rs", Outcome::CompileError);
        let plan = cache_plan(&root, vec![unviable], true);
        let record = from_plan(&plan);

        fs::write(root.join("crates/b/src/lib.rs"), "pub fn b() -> bool { false }\n").expect("dependency source edit");

        assert!(record.settled(&root, Trust::Free, &Killers::default(), &envelope()).0.is_empty());
    }

    #[test]
    fn every_global_and_package_compilation_input_invalidates_unviability() {
        let edits = [
            ("Cargo.toml", "[workspace]\nmembers = []\n"),
            ("Cargo.lock", "# changed lock\n"),
            (".cargo/config.toml", "[build]\nrustflags = [\"--cfg\", \"changed\"]\n"),
            ("rust-toolchain.toml", "[toolchain]\nchannel = \"stable\"\n"),
            ("rust-toolchain", "1.72.0\n"),
            ("crates/a/Cargo.toml", "[package]\nname = \"a\"\nversion = \"0.2.0\"\n"),
            ("crates/a/build.rs", "fn main() { println!(\"cargo:rustc-cfg=changed\"); }\n"),
        ];

        for (path, contents) in edits {
            let (_dir, root) = cache_workspace("record-compilation-input-");
            let unviable = package_mutant("unviable", "a", "crates/a/src/lib.rs", Outcome::CompileError);
            let plan = cache_plan(&root, vec![unviable], false);
            let record = from_plan(&plan);
            let changed = root.join(path);

            fs::create_dir_all(changed.parent().expect("fixture paths have parents")).expect("fixture parent");
            fs::write(changed, contents).expect("compilation input edit");

            assert!(
                record.settled(&root, Trust::Free, &Killers::default(), &envelope()).0.is_empty(),
                "{path} retained stale unviability"
            );
        }
    }

    #[test]
    fn every_workspace_cargo_input_invalidates_a_carried_outcome() {
        let edits = [
            ("src/helper.rs", "pub fn answer() -> u32 { 1 }\n", "pub fn answer() -> u32 { 2 }\n"),
            ("tests/behaviour.rs", "#[test]\nfn answer() {}\n", "#[test]\nfn answer_now() {}\n"),
            (
                "Cargo.toml",
                "[package]\nname = \"subject\"\n",
                "[package]\nname = \"subject-two\"\n",
            ),
            ("Cargo.lock", "version = 4\n", "version = 4\n# changed\n"),
            (
                ".cargo/config.toml",
                "[build]\ntarget-dir = \"build\"\n",
                "[build]\ntarget-dir = \"other\"\n",
            ),
            (
                "build.rs",
                "fn main() {}\n",
                "fn main() { println!(\"cargo:rerun-if-changed=x\"); }\n",
            ),
        ];

        for (path, before, after) in edits {
            let (_dir, root) = workspace("record-workspace-input-", "fn add() {}");
            let file = root.join(path);
            fs::create_dir_all(file.parent().expect("fixture paths have parents").as_std_path()).expect("fixture parent");
            fs::write(file.as_std_path(), before).expect("fixture input");
            let record = from_run(&root, &[mutant("abc", "src/lib.rs", Outcome::CompileError)], &envelope());

            fs::write(file.as_std_path(), after).expect("changed input");

            assert!(
                record.settled(&root, Trust::Free, &Killers::default(), &envelope()).0.is_empty(),
                "{path} changed without invalidating the outcome"
            );
        }
    }

    #[test]
    fn an_external_path_dependency_change_carries_neither_verdicts_nor_unviability() {
        let directory = workdir("record-external-path-");
        let container = Utf8PathBuf::from_path_buf(directory.path().to_path_buf()).expect("the work directory should be UTF-8");
        let root = container.join("workspace");
        let dependency = container.join("dependency");

        fs::create_dir_all(root.join("src")).expect("workspace source directory");
        fs::create_dir_all(dependency.join("src")).expect("dependency source directory");
        fs::write(root.join("src/lib.rs"), "fn add() {}\n").expect("workspace source");
        fs::write(root.join("src/tests.rs"), "#[test]\nfn caught() {}\n").expect("workspace test");
        fs::write(
            dependency.join("Cargo.toml"),
            "[package]\nname = \"dependency\"\nversion = \"0.1.0\"\n",
        )
        .expect("dependency manifest");
        fs::write(dependency.join("src/lib.rs"), "pub fn answer() -> u8 { 1 }\n").expect("dependency source");

        let inputs = RunRecord::snapshot_with_external(&root, &root.join("target/gamma"), core::slice::from_ref(&dependency), false);
        let index = Killers::scan(&[root.join("src/tests.rs")]);
        let record = RunRecord::from_snapshot(
            &root,
            &[
                mutant("unviable", "src/lib.rs", Outcome::CompileError),
                killed("killed", Some("caught")),
            ],
            &envelope(),
            inputs,
            &index,
        )
        .expect("the external dependency belongs to the pre-execution snapshot");

        fs::write(dependency.join("src/lib.rs"), "pub fn answer() -> u8 { 2 }\n").expect("changed dependency source");

        assert!(
            record.settled(&root, Trust::Settled, &index, &envelope()).0.is_empty(),
            "an external dependency change must recompile and retest every recorded outcome"
        );
    }

    #[cfg(unix)]
    #[test]
    fn an_external_symlink_referent_cannot_create_a_reusable_record() {
        let directory = workdir("record-external-symlink-");
        let container = Utf8PathBuf::from_path_buf(directory.path().to_path_buf()).expect("the work directory should be UTF-8");
        let root = container.join("workspace");
        let external = container.join("external.rs");

        fs::create_dir_all(root.join("src")).expect("workspace source directory");
        fs::write(root.join("src/lib.rs"), "fn add() {}\n").expect("workspace source");
        fs::write(root.join("src/tests.rs"), "#[test]\nfn caught() {}\n").expect("workspace test");
        fs::write(&external, "pub fn external() {}\n").expect("external source");
        std::os::unix::fs::symlink(&external, root.join("src/linked.rs")).expect("external source link");

        let index = Killers::scan(&[root.join("src/tests.rs")]);
        let inputs = RunRecord::snapshot(&root, &root.join("target/gamma"));

        assert!(
            RunRecord::from_snapshot(
                &root,
                &[
                    mutant("unviable", "src/lib.rs", Outcome::CompileError),
                    killed("killed", Some("caught")),
                ],
                &envelope(),
                inputs,
                &index,
            )
            .is_none(),
            "a symlink referent outside the workspace must carry neither a verdict nor an unviability"
        );
    }

    #[test]
    fn an_edit_after_the_pre_execution_snapshot_records_no_outcome() {
        let (_dir, root) = workspace("record-mid-run-edit-", "fn add() {}");
        let snapshot = RunRecord::snapshot(&root, &root.join("target/gamma"));
        let barrier = Arc::new(Barrier::new(2));
        let editor_barrier = Arc::clone(&barrier);
        let edited = root.join("src/lib.rs");

        let editor = thread::spawn(move || {
            let _waiting = editor_barrier.wait();
            fs::write(edited, "fn add() { panic!() }").expect("changed source");
            let _written = editor_barrier.wait();
        });

        let _snapshot_taken = barrier.wait();
        let _edit_finished = barrier.wait();
        editor.join().expect("editor thread");

        assert!(
            RunRecord::from_snapshot(
                &root,
                &[mutant("abc", "src/lib.rs", Outcome::CompileError)],
                &envelope(),
                snapshot,
                &Killers::scan(&[])
            )
            .is_none(),
            "post-run bytes must never be stamped onto a pre-edit outcome"
        );
    }

    /// The edit-and-revert case, which content alone cannot see.
    ///
    /// A file changed during the run and put back before it ends is byte-identical to what was
    /// captured, so every digest still agrees — yet the outcomes were judged against the
    /// intermediate bytes and are worthless. The modification time is what distinguishes the two,
    /// because putting the content back is itself a write.
    ///
    /// The reverted file's time is stamped explicitly rather than left to the write, so that the
    /// test measures the snapshot's comparison instead of the host filesystem's timestamp
    /// granularity — a real revert advances the time exactly this way, only by an amount the
    /// filesystem chooses.
    #[test]
    fn a_revert_to_the_original_bytes_does_not_restore_the_snapshot() {
        let (_dir, root) = workspace("record-aba-edit-", "fn add() {}");
        let source = root.join("src/lib.rs");
        let original = fs::read(source.as_std_path()).expect("fixture source");
        let snapshot = RunRecord::snapshot(&root, &root.join("target/gamma"));

        fs::write(source.as_std_path(), "fn add() { panic!() }").expect("mid-run edit");
        fs::write(source.as_std_path(), &original).expect("revert");
        stamp_later(&source);

        assert_eq!(
            fs::read(source.as_std_path()).expect("reverted source"),
            original,
            "the fixture must end byte-identical, or the test proves nothing new"
        );
        assert!(
            RunRecord::from_snapshot(
                &root,
                &[mutant("abc", "src/lib.rs", Outcome::CompileError)],
                &envelope(),
                snapshot,
                &Killers::scan(&[])
            )
            .is_none(),
            "a workspace edited and put back was still edited while the outcomes were produced"
        );
    }

    /// Moves a file's modification time safely past every time the run could have recorded.
    fn stamp_later(path: &Utf8Path) {
        let file = fs::File::options()
            .write(true)
            .open(path.as_std_path())
            .expect("fixture file opens for writing");

        file.set_modified(std::time::SystemTime::now() + core::time::Duration::from_secs(2))
            .expect("fixture filesystem records modification times");
    }

    #[test]
    fn target_and_scratch_artifacts_do_not_invalidate_the_workspace_snapshot() {
        let (_dir, root) = workspace("record-artifacts-", "fn add() {}");
        let scratch = root.join(".gamma-work/gamma");
        let snapshot = RunRecord::snapshot(&root, &scratch);
        fs::create_dir_all(root.join("target/debug").as_std_path()).expect("target directory");
        fs::create_dir_all(scratch.as_std_path()).expect("scratch directory");
        fs::write(root.join("target/debug/artifact"), "generated").expect("target artifact");
        fs::write(scratch.join("tree"), "generated").expect("scratch artifact");

        let record = RunRecord::from_snapshot(
            &root,
            &[mutant("abc", "src/lib.rs", Outcome::CompileError)],
            &envelope(),
            snapshot,
            &Killers::scan(&[]),
        )
        .expect("generated artifacts are not workspace inputs");

        assert_eq!(
            record.settled(&root, Trust::Free, &Killers::default(), &envelope()).0.get("abc"),
            Some(&Outcome::CompileError)
        );
    }

    /// Only unviability is free. A kill is a claim about the test suite and carrying one unasked
    /// would inflate the score; a survivor is the finding the whole exercise exists for.
    #[test]
    fn no_other_verdict_is_ever_carried_for_free() {
        let (_dir, root) = workspace("record-only-", "fn add() {}");
        let population = [
            mutant("killed", "src/lib.rs", Outcome::Killed),
            mutant("survived", "src/lib.rs", Outcome::Survived),
            mutant("timeout", "src/lib.rs", Outcome::Timeout),
            mutant("unviable", "src/lib.rs", Outcome::CompileError),
        ];

        let settled = from_run(&root, &population, &envelope())
            .settled(&root, Trust::Free, &Killers::default(), &envelope())
            .0;

        assert_eq!(settled.len(), 1);
        assert_eq!(settled.get("unviable"), Some(&Outcome::CompileError));
    }

    #[test]
    fn a_timeout_is_recorded_but_not_reused_for_a_later_run() {
        let (_dir, root) = workspace("record-timeout-", "fn add() {}");
        let record = from_run(&root, &[mutant("timeout", "src/lib.rs", Outcome::Timeout)], &envelope());
        let outcome = record.outcomes().pop().expect("outcome ledger entry");
        let site = outcome.site.expect("source identity");

        assert_eq!(record.len(), 1);
        assert!(record.settled(&root, Trust::Settled, &Killers::scan(&[]), &envelope()).0.is_empty());
        assert_eq!(outcome.id.as_str(), "timeout");
        assert_eq!(outcome.outcome, Outcome::Timeout);
        assert_eq!(outcome.file, Utf8Path::new("src/lib.rs"));
        assert_eq!(outcome.package, "subject");
        assert_eq!(outcome.file_digest, digest(b"fn add() {}"));
        assert_eq!(site.mutator, "arith");
        assert_eq!(site.item, "subject::add");
        assert_eq!(site.original, "+");
        assert_eq!(site.replacement, "-");
        assert_eq!(
            site.digest,
            SiteIdentity::from_mutant(&mutant("other-id", "src/lib.rs", Outcome::Survived)).normalized_text
        );
    }

    #[test]
    fn timeout_recheck_round_trips_through_record_and_omits_when_untagged() {
        let mut hang = mutant("hang", "src/lib.rs", Outcome::Timeout);
        hang.timeout_recheck = Some(TimeoutRecheck::Hang);
        let mut slow = mutant("slow", "src/lib.rs", Outcome::Timeout);
        slow.timeout_recheck = Some(TimeoutRecheck::Slow);
        let untagged = mutant("untagged", "src/lib.rs", Outcome::Timeout);
        let inputs: WorkspaceSnapshot = serde_json::from_value(serde_json::json!({
            "complete": true,
            "files": [{ "path": "src/lib.rs", "digest": "abc", "size": 10 }]
        }))
        .expect("the in-memory snapshot supplies a complete source file");

        let record = RunRecord::from_snapshot_with_roots(
            Utf8Path::new(""),
            &[hang, slow, untagged],
            &envelope(),
            inputs,
            &Killers::default(),
            HashMap::default(),
            false,
        )
        .expect("record from in-memory snapshot");

        let serialized = serde_json::to_value(&record).expect("record JSON");
        let entries = serialized["files"][0]["mutants"].as_array().expect("recorded entries");
        let hang_json = entries.iter().find(|entry| entry["id"] == "hang").expect("hang entry");
        let slow_json = entries.iter().find(|entry| entry["id"] == "slow").expect("slow entry");
        let untagged_json = entries.iter().find(|entry| entry["id"] == "untagged").expect("untagged entry");
        assert_eq!(hang_json["timeout_recheck"], "hang");
        assert_eq!(slow_json["timeout_recheck"], "slow");
        assert!(untagged_json.get("timeout_recheck").is_none());
        assert!(untagged_json.get("timeoutRecheck").is_none());

        let round_trip: RunRecord = serde_json::from_value(serialized).expect("round-tripped record");
        let mut tags: Vec<(String, Option<TimeoutRecheck>)> = round_trip
            .outcomes()
            .into_iter()
            .map(|entry| (entry.id.to_string(), entry.timeout_recheck))
            .collect();
        tags.sort_by(|left, right| left.0.cmp(&right.0));
        assert_eq!(
            tags,
            vec![
                ("hang".to_owned(), Some(TimeoutRecheck::Hang)),
                ("slow".to_owned(), Some(TimeoutRecheck::Slow)),
                ("untagged".to_owned(), None),
            ]
        );
    }

    #[test]
    fn version_ten_round_trips_the_complete_outcome_ledger() {
        let (_dir, root) = workspace("record-v10-ledger-", "fn add() {}");
        let mut unviable = mutant("unviable", "src/lib.rs", Outcome::CompileError);
        unviable.note = Some("rustc E0308: mismatched types; primary span identified the replacement site".to_owned());
        from_run(
            &root,
            &[
                mutant("timeout", "src/lib.rs", Outcome::Timeout),
                mutant("oom", "src/lib.rs", Outcome::OutOfMemory),
                unviable,
            ],
            &envelope(),
        )
        .store(&root, &root);
        let stored: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(root.join(FILE)).expect("record bytes")).expect("record JSON");

        assert_eq!(stored["version"], VERSION);
        assert_eq!(stored["files"][0]["path"], "src/lib.rs");
        let entries = stored["files"][0]["mutants"].as_array().expect("outcomes");
        assert_eq!(entries.len(), 3);
        assert!(entries.iter().all(|entry| entry["site"].is_object()));
        assert!(
            entries
                .iter()
                .any(|entry| { entry["compiler_reason"] == "rustc E0308: mismatched types; primary span identified the replacement site" })
        );
    }

    #[test]
    fn reused_compile_errors_keep_their_compiler_reason() {
        let (_dir, root) = workspace("record-compiler-reason-", "fn add() {}");
        let mut unviable = mutant("unviable", "src/lib.rs", Outcome::CompileError);
        unviable.note = Some("rustc E0308: mismatched types".to_owned());
        let record = from_run(&root, &[unviable], &envelope());
        let current_inputs = record.inputs.recapture(&root);

        let (settled, declined) = record.settled_against(&root, Trust::Free, &Killers::default(), &envelope(), &current_inputs);
        let reused = settled.get("unviable").expect("compile error should be reusable");

        assert_eq!(declined, 0);
        assert_eq!(reused.outcome, Outcome::CompileError);
        assert_eq!(reused.compiler_reason.as_deref(), Some("rustc E0308: mismatched types"));
    }

    #[test]
    fn a_cache_survives_a_round_trip_through_the_scratch_directory() {
        let (_dir, root) = workspace("record-round-", "fn add() {}");

        from_run(&root, &[mutant("abc", "src/lib.rs", Outcome::CompileError)], &envelope()).store(&root, &root);

        assert_eq!(RunRecord::load(&root).len(), 1);
    }

    #[test]
    fn every_completed_record_publication_is_parseable() {
        let (_dir, root) = workspace("record-atomic-round-", "fn add() {}");

        for generation in 0..8 {
            let id = format!("mutant-{generation}");
            from_run(&root, &[mutant(&id, "src/lib.rs", Outcome::CompileError)], &envelope()).store(&root, &root);
            let stored = fs::read_to_string(root.join(FILE)).expect("completed record");
            let _record: RunRecord = serde_json::from_str(&stored).expect("completed record parses");

            RunRecord::store_probes(
                &root,
                &core::iter::once((
                    id.into(),
                    Killer {
                        package: "subject".to_owned(),
                        target: "lib".to_owned(),
                        test: format!("caught_{generation}"),
                    },
                ))
                .collect(),
            );
            let stored = fs::read_to_string(root.join(FILE)).expect("completed probe record");
            let _record: RunRecord = serde_json::from_str(&stored).expect("completed probe record parses");
        }
    }

    #[test]
    fn failed_record_publications_preserve_the_prior_generation() {
        let (_dir, root) = workspace("record-atomic-fail-", "fn add() {}");

        from_run(&root, &[mutant("original", "src/lib.rs", Outcome::CompileError)], &envelope()).store(&root, &root);
        let before = fs::read_to_string(root.join(FILE)).expect("original record");

        crate::elements::before_next_publication(|scratch| {
            fs::remove_file(scratch).expect("remove staged record");
        });
        from_run(&root, &[mutant("replacement", "src/lib.rs", Outcome::CompileError)], &envelope()).store(&root, &root);
        assert_eq!(fs::read_to_string(root.join(FILE)).expect("prior record"), before);

        crate::elements::before_next_publication(|scratch| {
            fs::remove_file(scratch).expect("remove staged probes");
        });
        RunRecord::store_probes(
            &root,
            &core::iter::once((
                "replacement".into(),
                Killer {
                    package: "subject".to_owned(),
                    target: "lib".to_owned(),
                    test: "caught".to_owned(),
                },
            ))
            .collect(),
        );
        assert_eq!(fs::read_to_string(root.join(FILE)).expect("prior record"), before);
    }

    #[test]
    fn explicitly_consumed_records_reject_paths_outside_the_workspace() {
        let (_dir, root) = workspace("record-unsafe-path-", "fn add() {}");
        from_run(&root, &[mutant("escaped", "src/lib.rs", Outcome::Timeout)], &envelope()).store(&root, &root);
        let mut stored: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(root.join(FILE)).expect("record")).expect("record JSON");
        stored["files"][0]["path"] = serde_json::Value::String("../outside.rs".to_owned());
        fs::write(root.join(FILE), serde_json::to_vec(&stored).expect("record JSON")).expect("unsafe record");

        let error = RunRecord::load_required(&root).expect_err("parent traversal must be rejected");

        assert!(error.to_string().contains("outside the selected workspace"), "{error}");
        assert_eq!(
            RunRecord::load(&root).len(),
            0,
            "best-effort consumers must ignore the unsafe record"
        );
    }

    /// Unviability written under one feature set says nothing about a run under another: it is a
    /// claim about what compiles, and a partial answer there is indistinguishable from a wrong one.
    #[test]
    fn unviability_from_a_different_context_is_not_settled() {
        let (_dir, root) = workspace("record-context-", "fn add() {}");

        from_run(&root, &[mutant("abc", "src/lib.rs", Outcome::CompileError)], &envelope()).store(&root, &root);

        let settled = RunRecord::load(&root)
            .settled(&root, Trust::Free, &Killers::default(), &under_another_feature_set())
            .0;

        assert!(settled.is_empty(), "unviability crossed a feature change");
    }

    /// Deleting the cache may only ever cost time. If a missing one could change a verdict it has
    /// become state the score depends on.
    #[test]
    fn a_missing_cache_is_an_empty_one() {
        let (_dir, root) = workspace("record-absent-", "fn add() {}");

        assert_eq!(RunRecord::load(&root).len(), 0);
    }

    /// So is a corrupt one, for the same reason.
    #[test]
    fn a_corrupt_cache_is_an_empty_one() {
        let (_dir, root) = workspace("record-corrupt-", "fn add() {}");

        fs::write(root.join(FILE), "{ this is not json").expect("the cache should be writable");

        assert_eq!(RunRecord::load(&root).len(), 0);
    }

    /// A run that adopted the cache has to write it back, or the cache is warm only every other
    /// run: the adopted mutants are never rebuilt, so they are never rediscovered either.
    #[test]
    fn adopted_mutants_are_written_back() {
        let (_dir, root) = workspace("record-writeback-", "fn add() {}");
        let population = [
            mutant("adopted", "src/lib.rs", Outcome::CompileError),
            mutant("fresh", "src/lib.rs", Outcome::CompileError),
        ];

        from_run(&root, &population, &envelope()).store(&root, &root);

        assert_eq!(RunRecord::load(&root).len(), 2);
    }

    /// A narrowed run keeps what it did not look at, which is the whole point of narrowing.
    ///
    /// `--in-diff`, a single package and a shard each know about a handful of files. Overwriting the
    /// file with only those would leave every later narrow run starting cold, so a sequence of them
    /// — the workflow narrowing exists to serve — would never accumulate a cache at all.
    #[test]
    fn a_narrowed_run_keeps_the_entries_it_never_looked_at() {
        let (_dir, root) = workspace("record-narrow-", "fn add() {}");

        fs::write(root.join("src/other.rs"), "fn other() {}").expect("the source should be writable");

        from_run(&root, &[mutant("first", "src/other.rs", Outcome::CompileError)], &envelope()).store(&root, &root);
        from_run(&root, &[mutant("second", "src/lib.rs", Outcome::CompileError)], &envelope()).store(&root, &root);

        let settled = RunRecord::load(&root)
            .settled(&root, Trust::Free, &Killers::default(), &envelope())
            .0;

        assert_eq!(
            settled.get("first"),
            Some(&Outcome::CompileError),
            "the earlier run's file was dropped"
        );
        assert_eq!(settled.get("second"), Some(&Outcome::CompileError));
    }

    /// A narrowed run cannot bless an older outcome merely by writing a fresh snapshot around it.
    ///
    /// The helper contains no mutant of either run, which is why checking only each entry's source
    /// file would retain `first`; Cargo can still compile it into the test binary and change the
    /// outcome. The old pre-execution snapshot must match before any old entry joins the new one.
    #[test]
    fn a_narrowed_run_drops_prior_entries_after_any_workspace_input_changes() {
        let (_dir, root) = workspace("record-narrow-snapshot-", "fn add() {}");

        fs::write(root.join("src/helper.rs"), "pub fn helper() -> u8 { 1 }").expect("helper source is writable");
        fs::write(root.join("src/other.rs"), "fn other() {}").expect("other source is writable");

        from_run(&root, &[mutant("first", "src/lib.rs", Outcome::CompileError)], &envelope()).store(&root, &root);

        fs::write(root.join("src/helper.rs"), "pub fn helper() -> u8 { 2 }").expect("helper source is writable");

        from_run(&root, &[mutant("second", "src/other.rs", Outcome::CompileError)], &envelope()).store(&root, &root);

        let settled = RunRecord::load(&root)
            .settled(&root, Trust::Free, &Killers::default(), &envelope())
            .0;

        assert_eq!(settled.get("first"), None, "the changed helper recertified an old outcome");
        assert_eq!(settled.get("second"), Some(&Outcome::CompileError));
    }

    /// Retention stops exactly where belief does: an entry for a file that has changed is dropped.
    ///
    /// Carrying it would be carrying a stale compile-error verdict, which takes a mutant that might
    /// now survive out of the denominator and turns a real gap in the suite into a better score.
    #[test]
    fn a_carried_entry_is_dropped_once_its_file_changes() {
        let (_dir, root) = workspace("record-stale-", "fn add() {}");

        fs::write(root.join("src/other.rs"), "fn other() {}").expect("the source should be writable");

        from_run(&root, &[mutant("first", "src/other.rs", Outcome::CompileError)], &envelope()).store(&root, &root);

        fs::write(root.join("src/other.rs"), "fn other() -> usize { 0 }").expect("the source should be writable");

        from_run(&root, &[mutant("second", "src/lib.rs", Outcome::CompileError)], &envelope()).store(&root, &root);

        let reloaded = RunRecord::load(&root);

        assert_eq!(reloaded.len(), 1, "a stale entry was carried forward");
        assert_eq!(
            reloaded
                .settled(&root, Trust::Free, &Killers::default(), &envelope())
                .0
                .get("second"),
            Some(&Outcome::CompileError)
        );
    }

    /// A file this run looked at is this run's to describe, however much the earlier one held.
    ///
    /// The older answer is not evidence against a build that just happened, so it is replaced rather
    /// than merged — otherwise a mutant that has since become viable would live in the cache forever
    /// under a file whose digest never changed.
    #[test]
    fn this_runs_answer_replaces_the_earlier_one_for_a_file_it_visited() {
        let (_dir, root) = workspace("record-replace-", "fn add() {}");
        let earlier = [
            mutant("gone", "src/lib.rs", Outcome::CompileError),
            mutant("kept", "src/lib.rs", Outcome::CompileError),
        ];

        from_run(&root, &earlier, &envelope()).store(&root, &root);
        from_run(&root, &[mutant("kept", "src/lib.rs", Outcome::CompileError)], &envelope()).store(&root, &root);

        let settled = RunRecord::load(&root)
            .settled(&root, Trust::Free, &Killers::default(), &envelope())
            .0;

        assert_eq!(settled.get("gone"), None, "a mutant this run found viable was carried anyway");
        assert_eq!(settled.get("kept"), Some(&Outcome::CompileError));
    }

    /// A file whose length has changed is rejected without being read.
    ///
    /// The length is a `stat` where the digest is a full read, so it is checked first — and it may
    /// only ever reject, because two different files of the same length are ordinary rather than
    /// exotic and accepting one would drop a mutant that might have survived.
    #[test]
    fn a_file_that_has_grown_is_rejected() {
        let (_dir, root) = workspace("record-grown-", "fn add() {}");
        let cache = from_run(&root, &[mutant("abc", "src/lib.rs", Outcome::CompileError)], &envelope());

        fs::write(root.join("src/lib.rs"), "fn add() {} // and more").expect("the source should be writable");

        assert!(cache.settled(&root, Trust::Free, &Killers::default(), &envelope()).0.is_empty());
    }

    /// A context over nothing but a toolchain, for varying one axis at a time.
    fn plain() -> Context<'static> {
        Context {
            toolchain: Some("1.90.0"),
            baseline: true,
            stall: true,
            ..Context::default()
        }
    }

    #[test]
    fn a_changed_inherited_environment_refuses_carried_unviability() {
        let (_dir, root) = workspace("record-unviability-environment-", "fn add() {}");
        let before =
            context_in(&plain(), None, &[(b"SUBJECT_BUILD_MODE".to_vec(), b"before".to_vec())]).expect("a named toolchain gives a context");
        let after =
            context_in(&plain(), None, &[(b"SUBJECT_BUILD_MODE".to_vec(), b"after".to_vec())]).expect("a named toolchain gives a context");
        let record = from_run(&root, &[unviable("abc")], &before);

        assert_eq!(
            record.settled(&root, Trust::Free, &Killers::default(), &before).0.get("abc"),
            Some(&Outcome::CompileError),
            "the unchanged inherited environment may reuse unviability"
        );
        assert!(
            record.settled(&root, Trust::Free, &Killers::default(), &after).0.is_empty(),
            "a changed inherited environment must recompile an unviable mutant"
        );
    }

    #[test]
    fn resume_requires_a_recorded_and_unchanged_inherited_environment() {
        let before = [(b"SUBJECT_MODE".to_vec(), b"before".to_vec())];
        let after = [(b"SUBJECT_MODE".to_vec(), b"after".to_vec())];
        let mut saved = context_in(&plain(), None, &before).unwrap();
        assert_eq!(environment_digest(&before), term(Term::Environment, &[b"SUBJECT_MODE", b"before"]));
        saved.validate_environment(&environment_digest(&before)).unwrap();
        let failure = saved.validate_environment(&environment_digest(&after)).unwrap_err();
        assert!(failure.to_string().contains("restore the original environment"), "{failure}");
        saved.environment = None;
        let failure = saved.validate_environment(&environment_digest(&before)).unwrap_err();
        assert!(
            failure.to_string().contains("did not record its inherited environment"),
            "{failure}"
        );
    }

    #[test]
    fn environment_only_context_is_resumable_without_a_named_toolchain_but_not_reusable() {
        let environment = [(b"SUBJECT_MODE".to_vec(), b"before".to_vec())];
        assert!(
            context_in(
                &Context {
                    toolchain: None,
                    ..plain()
                },
                None,
                &environment
            )
            .is_none(),
            "an unknown compiler must still disable incremental reuse"
        );
        let saved = ContextDigest::from_environment(&environment);
        let restored: ContextDigest = serde_json::from_str(&serde_json::to_string(&saved).unwrap()).unwrap();
        assert_eq!(saved, restored);
        assert_eq!(restored.toolchain.len(), 0);
        restored.validate_environment(&environment_digest(&environment)).unwrap();
        assert!(
            restored
                .validate_environment(&environment_digest(&[(b"SUBJECT_MODE".to_vec(), b"after".to_vec())]))
                .is_err()
        );
    }

    #[test]
    fn environment_digest_preserves_names_values_and_pair_order() {
        let environment = [(b"FIRST".to_vec(), b"one".to_vec()), (b"SECOND".to_vec(), b"two".to_vec())];
        assert_eq!(
            environment_digest(&environment),
            term(Term::Environment, &[b"FIRST", b"one", b"SECOND", b"two"]),
        );
        assert_eq!(environment_digest(&[]), term(Term::Environment, &[]));
    }

    #[test]
    fn resource_capacity_order_does_not_change_the_context() {
        let cargo = crate::exec::ResourceLimit::new("cargo", 2).expect("valid resource");
        let network = crate::exec::ResourceLimit::new("network", 1).expect("valid resource");
        let first = [cargo.clone(), network.clone()];
        let reordered = [network, cargo];

        assert_eq!(
            context(&Context {
                resource_concurrency: &first,
                ..plain()
            }),
            context(&Context {
                resource_concurrency: &reordered,
                ..plain()
            })
        );
    }

    /// Every axis that decides whether a mutant compiles has to reach the digest.
    ///
    /// The cache is believed rather than re-checked, so an axis missing from the key is not a slower
    /// run — it is a mutant withheld from the denominator on the strength of a build that never
    /// happened, which turns a real gap in the suite into a better score.
    ///
    /// The `let Context { .. }` below is the point of this test and not decoration. An enumeration
    /// of the fields that exist can only ever check what somebody already implemented; a `..` in
    /// that pattern, or a table written against the current signature, would let a field be added
    /// to `Context` and left out of `context` with every test still green. Destructuring without
    /// `..` makes adding an axis a compile error here, so the axis cannot be forgotten — it can
    /// only be deliberately dismissed by whoever adds the line that dismisses it.
    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "exhaustive test verifying each context axis distinguishes the digest"
    )]
    fn the_context_distinguishes_the_things_that_decide_what_compiles() {
        let features = ["extra".to_owned()];
        let extra = ["--cfg=loom".to_owned()];
        let test_packages = ["pkg_a".to_owned()];
        let include_tests = ["test_a".to_owned()];
        let exclude_tests = ["test_b".to_owned()];
        let cargo_test_args = ["--nocapture".to_owned()];
        let test_args = ["--skip".to_owned(), "slow".to_owned()];
        let resource_concurrency = [crate::exec::ResourceLimit::new("cargo-subprocess", 2).expect("valid resource")];

        // Adding a field to `Context` fails to compile here until it is given a varied value below.
        // The bindings are named rather than wildcards only because a pattern of all wildcards is
        // one clippy offers to replace with `..`, which would silently disarm the whole guard.
        let Context {
            features: _f,
            all_features: _a,
            no_default_features: _n,
            profile: _p,
            extra: _e,
            rustflags: _r,
            toolchain: _t,
            test_packages: _tp,
            include_tests: _it,
            exclude_tests: _et,
            test_workspace: _tw,
            whole_test_binaries: _wtb,
            nextest: _nx,
            unstable_libtest_fail_fast: _ulff,
            cargo_test_args: _cta,
            test_args: _ta,
            baseline: _b,
            stall: _s,
            test_timeout_multiplier: _ttm,
            minimum_test_timeout: _mtt,
            maximum_test_timeout: _xtt,
            recheck_timeouts: _rt,
            max_confirmations: _mc,
            stop_on_timeout: _sot,
            memory: _m,
            memory_multiplier: _mm,
            memory_headroom: _mh,
            memory_limit: _ml,
            baseline_memory_limit: _bml,
            no_relaunch: _nr,
            copy_ignored: _ci,
            jobs: _j,
            resource_concurrency: _rc,
            build_timeout: _bt,
            build_timeout_multiplier: _btm,
            rollback_rounds: _rr,
            test_lib: _tl,
        } = plain();

        let varied: &[(&str, Context<'_>)] = &[
            (
                "features",
                Context {
                    features: &features,
                    ..plain()
                },
            ),
            (
                "--all-features",
                Context {
                    all_features: true,
                    ..plain()
                },
            ),
            (
                "--no-default-features",
                Context {
                    no_default_features: true,
                    ..plain()
                },
            ),
            (
                "the profile, which turns debug_assertions off",
                Context {
                    profile: Some("release"),
                    ..plain()
                },
            ),
            (
                "passthrough build arguments, which can carry --cfg, -C or --target",
                Context { extra: &extra, ..plain() },
            ),
            (
                "ambient rustflags, which can select different code entirely",
                Context {
                    rustflags: Some("--cfg loom"),
                    ..plain()
                },
            ),
            (
                "the compiler",
                Context {
                    toolchain: Some("1.91.0"),
                    ..plain()
                },
            ),
            (
                "test packages",
                Context {
                    test_packages: &test_packages,
                    ..plain()
                },
            ),
            (
                "include tests",
                Context {
                    include_tests: &include_tests,
                    ..plain()
                },
            ),
            (
                "exclude tests",
                Context {
                    exclude_tests: &exclude_tests,
                    ..plain()
                },
            ),
            (
                "test workspace",
                Context {
                    test_workspace: true,
                    ..plain()
                },
            ),
            ("library-only testing", Context { test_lib: true, ..plain() }),
            (
                "whole test binaries",
                Context {
                    whole_test_binaries: true,
                    ..plain()
                },
            ),
            ("nextest", Context { nextest: true, ..plain() }),
            (
                "unstable libtest fail-fast",
                Context {
                    unstable_libtest_fail_fast: true,
                    ..plain()
                },
            ),
            (
                "cargo test arguments",
                Context {
                    cargo_test_args: &cargo_test_args,
                    ..plain()
                },
            ),
            (
                "post-separator test arguments",
                Context {
                    test_args: &test_args,
                    ..plain()
                },
            ),
            (
                "baseline mode",
                Context {
                    baseline: false,
                    ..plain()
                },
            ),
            ("stall detection", Context { stall: false, ..plain() }),
            (
                "test timeout multiplier",
                Context {
                    test_timeout_multiplier: Some(1.5),
                    ..plain()
                },
            ),
            (
                "minimum test timeout",
                Context {
                    minimum_test_timeout: Some(30.0),
                    ..plain()
                },
            ),
            (
                "maximum test timeout",
                Context {
                    maximum_test_timeout: Some(5.0),
                    ..plain()
                },
            ),
            (
                "recheck timeouts",
                Context {
                    recheck_timeouts: Some(30.0),
                    ..plain()
                },
            ),
            (
                "max confirmations",
                Context {
                    max_confirmations: Some(0),
                    ..plain()
                },
            ),
            (
                "stop on timeout",
                Context {
                    stop_on_timeout: true,
                    ..plain()
                },
            ),
            (
                "memory mode",
                Context {
                    memory: Some(crate::exec::MemoryControl::Off),
                    ..plain()
                },
            ),
            (
                "memory multiplier",
                Context {
                    memory_multiplier: Some(3.0),
                    ..plain()
                },
            ),
            (
                "memory headroom",
                Context {
                    memory_headroom: Some(1024),
                    ..plain()
                },
            ),
            (
                "memory limit",
                Context {
                    memory_limit: Some(2048),
                    ..plain()
                },
            ),
            (
                "baseline memory limit",
                Context {
                    baseline_memory_limit: Some(4096),
                    ..plain()
                },
            ),
            (
                "memory relaunch",
                Context {
                    no_relaunch: true,
                    ..plain()
                },
            ),
            (
                "ignored-file copying",
                Context {
                    copy_ignored: true,
                    ..plain()
                },
            ),
            ("parallel scheduling", Context { jobs: Some(2), ..plain() }),
            (
                "shared-resource concurrency",
                Context {
                    resource_concurrency: &resource_concurrency,
                    ..plain()
                },
            ),
            (
                "build timeout",
                Context {
                    build_timeout: Some(60.0),
                    ..plain()
                },
            ),
            (
                "build timeout multiplier",
                Context {
                    build_timeout_multiplier: Some(2.0),
                    ..plain()
                },
            ),
            (
                "rollback rounds",
                Context {
                    rollback_rounds: 1,
                    ..plain()
                },
            ),
        ];

        let base = context(&plain()).expect("a named toolchain gives a context");
        let mut digests = HashSet::default();

        let _ = digests.insert(base.clone());

        for (axis, varied) in varied {
            let digest = context(varied).expect("a named toolchain gives a context");

            assert_ne!(base, digest, "{axis}");

            // Pairwise as well as against the base: two axes that hashed the same as each other
            // would each pass the check above and still leave one of them unable to invalidate the
            // other's cache.
            assert!(digests.insert(digest), "{axis} digests the same as another axis");
        }

        assert_eq!(base, context(&plain()).unwrap(), "the same context digests the same");
    }

    /// The tool's own version is an axis too, and it is the one no test can vary.
    ///
    /// A mutant id hashes the item path, the mutator, the normalized site text, the occurrence and
    /// the replacement index — every one of them a property of *this tool* — so an upgrade can
    /// change what an id denotes while the sources, the features and the toolchain are all
    /// unchanged. It cannot be varied from a test, because it is an `env!` read at compile time, so
    /// what is asserted instead is that it is a term of its own: a context that spells the version
    /// out among its passthrough arguments must not digest the same as one that does not.
    #[test]
    fn the_tool_version_is_a_term_of_the_digest_rather_than_loose_bytes() {
        let spelled = [env!("CARGO_PKG_VERSION").to_owned()];
        let current = context(&plain()).unwrap();
        let identity_version = MUTANT_ID_VERSION.to_le_bytes();

        assert_ne!(
            current,
            context(&Context {
                extra: &spelled,
                ..plain()
            })
            .unwrap()
        );
        assert_eq!(
            current.term(Term::Tool),
            term(
                Term::Tool,
                &[
                    env!("CARGO_PKG_VERSION").as_bytes(),
                    &identity_version,
                    b"compiler-evidence-policy",
                    &COMPILER_EVIDENCE_POLICY_EPOCH.to_le_bytes(),
                ]
            )
        );
    }

    /// A compiler that cannot be asked its version suppresses the cache rather than being hashed as
    /// an empty string.
    ///
    /// Hashing the absence would not make the cache less useful; it would remove the compiler from
    /// the key, so two runs under different toolchains would match and the second would believe the
    /// first. `RUSTC` pointing at a wrapper that does not answer `--version` would make that
    /// permanent and silent.
    #[test]
    fn a_toolchain_that_cannot_be_named_yields_no_context_at_all() {
        assert_eq!(
            context(&Context {
                toolchain: None,
                ..plain()
            }),
            None
        );
    }

    /// Rearranging the parts must not collide, which is what the length prefixes buy.
    #[test]
    fn two_different_contexts_cannot_digest_the_same_by_running_their_parts_together() {
        let split = ["ab".to_owned(), "c".to_owned()];
        let joined = ["a".to_owned(), "bc".to_owned()];

        assert_ne!(
            context(&Context {
                features: &split,
                ..plain()
            }),
            context(&Context {
                features: &joined,
                ..plain()
            })
        );
    }

    /// The whole of F2 in one assertion: a compiler bump costs unviability and nothing else.
    ///
    /// The old envelope discarded the file wholesale, which made a record shared between a
    /// developer's machine and CI deliver nothing while appearing to work — silently, which is
    /// worse than an absent file.
    #[test]
    fn a_toolchain_change_discards_unviability_and_keeps_the_probes() {
        let (_dir, root) = workspace("record-tiers-", "fn add() {}");
        let index = killers(&root, "#[test]\nfn caught() {}\n");

        from_run(&root, &[mutant("abc", "src/lib.rs", Outcome::CompileError)], &envelope()).store(&root, &root);
        RunRecord::store_probes(
            &root,
            &core::iter::once((
                "abc".into(),
                Killer {
                    package: "subject".to_owned(),
                    target: "lib".to_owned(),
                    test: "caught".to_owned(),
                },
            ))
            .collect(),
        );

        let record = RunRecord::load(&root);
        let settled = record.settled(&root, Trust::Free, &index, &under_another_toolchain()).0;

        assert!(settled.is_empty(), "unviability survived a compiler it was never checked against");
        assert_eq!(
            RunRecord::load(&root).probes().get("abc").map(|killer| killer.test.as_str()),
            Some("caught"),
            "the probe was thrown away with the unviability"
        );
        assert_eq!(record.ordering(), vec!["abc"], "the demoted unviability was thrown away too");
    }

    /// A compiler change can alter test behaviour, so it invalidates verdicts as well as builds.
    #[test]
    fn a_toolchain_change_rechecks_the_verdicts() {
        let (_dir, root) = workspace("record-verdict-toolchain-", "fn add() {}");
        let index = killers(&root, "#[test]\nfn caught() {}\n");

        let record = from_run(&root, &[killed("abc", Some("caught"))], &envelope());
        let settled = record.settled(&root, Trust::Settled, &index, &under_another_toolchain()).0;

        assert!(settled.is_empty());
    }

    /// Every execution axis invalidates a verdict, `--profile` most obviously: a `debug_assert!`
    /// that caught a mutant in one profile does not exist in the other.
    #[test]
    fn every_required_term_invalidates_a_verdict() {
        let (_dir, root) = workspace("record-verdict-terms-", "fn add() {}");
        let index = killers(&root, "#[test]\nfn caught() {}\n");
        let record = from_run(&root, &[killed("abc", Some("caught"))], &envelope());

        let extra = ["--cfg=loom".to_owned()];
        let test_packages = ["pkg_b".to_owned()];
        let varied: &[(&str, Context<'_>)] = &[
            (
                "the profile",
                Context {
                    profile: Some("release"),
                    ..plain()
                },
            ),
            (
                "rustflags",
                Context {
                    rustflags: Some("--cfg loom"),
                    ..plain()
                },
            ),
            ("passthrough arguments", Context { extra: &extra, ..plain() }),
            (
                "test filtering",
                Context {
                    test_packages: &test_packages,
                    ..plain()
                },
            ),
        ];

        for (axis, context_of) in varied {
            let digest = context(context_of).expect("a named toolchain gives a context");

            assert!(
                record.settled(&root, Trust::Settled, &index, &digest).0.is_empty(),
                "a verdict crossed a change of {axis}"
            );
        }

        assert!(
            record
                .settled(&root, Trust::Settled, &index, &under_another_feature_set())
                .0
                .is_empty(),
            "a verdict crossed a feature change"
        );
    }

    /// Every term a run digests has to be a term a tier can require, or a tier requiring "all of
    /// them" would silently stop covering the one that was added.
    #[test]
    fn every_digested_term_is_one_a_tier_can_require() {
        // Resolved against a workspace, so that every term holds a digest: an unstated one reads as
        // the empty string, which would let two of them collide with each other unnoticed.
        let (_dir, root) = workspace("record-terms-", "fn add() {}");
        let digest = envelope().resolved_at(&root);
        let named: HashSet<&str> = Term::ALL.iter().map(|term| digest.term(*term)).collect();

        // Each term is digested from different bytes, so a term missing from `Term::ALL` shows up
        // as a value nobody can name. The digest is a struct, so the compiler enforces the other
        // direction — `term` cannot answer for a field that does not exist.
        assert_eq!(named.len(), Term::ALL.len(), "two terms digest the same, so one cannot invalidate");

        assert_eq!(
            Tier::Unviability.requires(),
            &[
                Term::Features,
                Term::Profile,
                Term::Rustflags,
                Term::Target,
                Term::Config,
                Term::Extra,
                Term::Toolchain,
                Term::Tool,
                Term::Policy,
                Term::Environment,
            ]
        );
        assert_eq!(Tier::Ordering.requires().len(), 0);
        assert!(
            Tier::Verdict.requires().contains(&Term::Toolchain),
            "verdicts are rechecked after a compiler change"
        );
        assert!(
            Tier::Verdict.requires().contains(&Term::Tests),
            "the verdict tier depends on the tests"
        );
        assert!(
            Tier::Verdict.requires().contains(&Term::Policy),
            "verdicts depend on their execution policy"
        );
        assert!(
            Tier::Verdict.requires().contains(&Term::Environment),
            "verdicts depend on what test processes inherit"
        );
    }

    /// An unviable mutant, which is what [`Tier::Unviability`] governs.
    fn unviable(id: &str) -> Mutant {
        mutant(id, "src/lib.rs", Outcome::CompileError)
    }

    /// What a record settles for a run that trusts it as far as it is free to.
    fn free(record: &RunRecord, root: &Utf8Path, context: &ContextDigest) -> HashMap<MutantId, Outcome> {
        record.settled(root, Trust::Free, &Killers::default(), context).0
    }

    /// `CARGO_BUILD_TARGET` is the spelling of the target that no passthrough argument carries, and
    /// the one a record could cross without noticing: every source digest matches, no rustflags are
    /// set on either side, and the mutants would come back for an architecture they were never
    /// compiled against.
    #[test]
    fn a_record_written_for_one_target_is_not_read_for_another() {
        let (_dir, root) = workspace("record-target-", "fn add() {}");
        let here = context_in(&plain(), None, &[]).expect("a named toolchain gives a context");
        let elsewhere = context_in(&plain(), Some("x86_64-unknown-linux-musl"), &[]).expect("a named toolchain gives a context");

        let record = from_run(&root, &[unviable("abc")], &here);

        assert_eq!(
            free(&record, &root, &here).get("abc"),
            Some(&Outcome::CompileError),
            "the record has to apply to the run that wrote it"
        );
        assert!(
            free(&record, &root, &elsewhere).is_empty(),
            "unviability crossed a change of target, so a mutant is out of the denominator for a build it never saw"
        );
    }

    /// The same for the target's other spelling, which reaches the digest through the arguments the
    /// run passes cargo rather than through the environment.
    #[test]
    fn a_record_written_for_one_passthrough_target_is_not_read_for_another() {
        let (_dir, root) = workspace("record-target-argument-", "fn add() {}");
        let extra = ["--target".to_owned(), "wasm32-unknown-unknown".to_owned()];

        let here = context_in(&plain(), None, &[]).expect("a named toolchain gives a context");
        let elsewhere = context_in(&Context { extra: &extra, ..plain() }, None, &[]).expect("a named toolchain gives a context");

        let record = from_run(&root, &[unviable("abc")], &here);

        assert!(
            free(&record, &root, &elsewhere).is_empty(),
            "unviability crossed a change of target"
        );
        assert_ne!(
            here.term(Term::Target),
            elsewhere.term(Term::Target),
            "the target term is what has to notice, so that the diagnostic can name it"
        );
    }

    /// The scenario `rustflags` names as expected — a `--cfg` added to the build — written in the
    /// file rather than in the variable. The record is loaded from disk in between, because that is
    /// the shape of the run this defends: the flag is edited between two invocations.
    #[test]
    fn a_record_written_before_a_configured_rustflag_is_not_read_after_it() {
        let (_dir, root) = workspace("record-configured-rustflags-", "fn add() {}");
        let envelope = envelope();

        from_run(&root, &[unviable("abc")], &envelope).store(&root, &root);

        assert_eq!(
            free(&RunRecord::load(&root), &root, &envelope).get("abc"),
            Some(&Outcome::CompileError),
            "the record has to apply while nothing has changed"
        );

        fs::create_dir_all(root.join(".cargo").as_std_path()).expect("the configuration directory should be creatable");
        fs::write(
            root.join(".cargo/config.toml").as_std_path(),
            "[build]\nrustflags = [\"--cfg\", \"loom\"]\n",
        )
        .expect("the configuration should be writable");

        assert!(
            free(&RunRecord::load(&root), &root, &envelope).is_empty(),
            "unviability crossed a configured rustflag, which selects different code entirely"
        );
    }

    /// Every setting the workspace holds has to move the key, or the list of them below is a claim
    /// nobody checks.
    ///
    /// One case per file-borne input in [`Build::INPUTS`], because the digest is taken over a
    /// rendering of those settings and a rendering that dropped one of them would still look like a
    /// digest.
    #[test]
    fn a_change_to_any_setting_the_workspace_holds_moves_the_config_term() {
        let edits: &[(&str, &str, &str)] = &[
            (
                "build.target",
                ".cargo/config.toml",
                "[build]\ntarget = \"wasm32-unknown-unknown\"\n",
            ),
            (
                "build.rustflags",
                ".cargo/config.toml",
                "[build]\nrustflags = [\"--cfg\", \"loom\"]\n",
            ),
            (
                "target.*.rustflags",
                ".cargo/config.toml",
                "[target.'cfg(unix)']\nrustflags = [\"--cfg\", \"loom\"]\n",
            ),
            ("profile.*", "Cargo.toml", "[profile.dev]\ndebug-assertions = false\n"),
        ];

        for (input, file, body) in edits {
            let (_dir, root) = workspace("record-settings-", "fn add() {}");
            let path = root.join(file);
            let before = envelope().resolved_at(&root);

            fs::create_dir_all(path.parent().expect("every fixture path has a parent").as_std_path())
                .expect("the directory should be creatable");
            fs::write(path.as_std_path(), *body).expect("the setting should be writable");

            assert_ne!(
                before.term(Term::Config),
                envelope().resolved_at(&root).term(Term::Config),
                "a change to {input} left the key where it was"
            );
        }
    }

    /// The two modules that decide what compiles must not drift apart.
    ///
    /// `cfg::build` is where a build input is read and [`Build::INPUTS`] is where it is named;
    /// [`COVERAGE`] is what this module does about each one. An input the resolution reads and no
    /// term covers is unviability carried across a change of build, which is a mutant dropped from
    /// the denominator — so the two lists are checked against each other rather than trusted to
    /// stay in step.
    #[test]
    fn every_input_the_build_resolution_reads_is_covered_by_a_term() {
        let uncovered: Vec<&str> = Build::INPUTS
            .iter()
            .copied()
            .filter(|input| !COVERAGE.iter().any(|(name, _term)| name == input))
            .collect();

        assert!(
            uncovered.is_empty(),
            "these decide what compiles and no term covers them: {uncovered:?}"
        );

        let unrequired: Vec<&str> = COVERAGE
            .iter()
            .filter(|(_name, term)| !Term::ALL.contains(term))
            .map(|(name, _term)| *name)
            .collect();

        assert!(
            unrequired.is_empty(),
            "these are covered by a term no tier can require, so the cover is not one: {unrequired:?}"
        );

        // The other direction, which catches the cover that outlived the input: a name here that
        // `cfg::build` no longer reads is either a stale entry or, worse, a rename that left the
        // real input uncovered while this list still looked complete.
        let stale: Vec<&str> = COVERAGE
            .iter()
            .filter(|(name, _term)| !Build::INPUTS.contains(name))
            .map(|(name, _term)| *name)
            .collect();

        assert!(stale.is_empty(), "these are covered and nothing reads them: {stale:?}");
    }

    /// A record written before these terms existed states neither of them, which is the case the
    /// format number does not move for: it loses the tiers whose guard it cannot answer and keeps
    /// the two that ask nothing, where discarding it would have cost all three.
    #[test]
    fn a_record_that_states_none_of_the_newer_terms_keeps_only_the_tiers_that_ask_nothing() {
        let (_dir, root) = workspace("record-older-terms-", "fn add() {}");

        from_run(&root, &[unviable("abc")], &envelope()).store(&root, &root);

        let text = fs::read_to_string(root.join(FILE).as_std_path()).expect("the record should be readable");
        let mut written: serde_json::Value = serde_json::from_str(&text).expect("the record is JSON");
        let context = written
            .get_mut("context")
            .and_then(serde_json::Value::as_object_mut)
            .expect("the record states its context");

        let _target = context.remove("target");
        let _config = context.remove("config");

        fs::write(
            root.join(FILE).as_std_path(),
            serde_json::to_string(&written).expect("the record serializes"),
        )
        .expect("the record should be writable");

        let older = RunRecord::load(&root);

        assert!(
            free(&older, &root, &envelope()).is_empty(),
            "unviability was adopted from a record that cannot say what build it was written under"
        );
        assert_eq!(older.ordering(), ["abc"], "the tiers that require no term still apply");
    }

    /// A term neither side has an answer for is not agreement, and the tier that requires it has to
    /// refuse. A record written before the term existed looks exactly like this.
    #[test]
    fn a_term_nobody_states_admits_nothing() {
        let unresolved = envelope();

        assert!(!unresolved.states(Term::Config));
        assert!(
            !Tier::Unviability.admits(&unresolved, &unresolved),
            "an unstated term must not match itself"
        );
        assert!(
            unresolved.differences(&unresolved).is_empty(),
            "a term neither side states is not an axis that moved"
        );
        assert!(
            Tier::Ordering.admits(&unresolved, &unresolved),
            "the tiers that require nothing are unaffected by what nobody states"
        );
    }

    /// Cargo reads the three global rustflags variables in order and takes the first that says
    /// anything, so the key holds whichever one is actually in force. `CARGO_BUILD_RUSTFLAGS` is the
    /// variable spelling of `build.rustflags` and decides the build exactly as the other two do.
    #[test]
    fn the_flags_in_the_key_are_the_ones_cargo_will_read() {
        let of = |value: &str| Some(value.to_owned());

        assert_eq!(rustflags_in(None, None, of("--cfg loom"), &[]).as_deref(), Some("--cfg loom"));
        assert_eq!(rustflags_in(None, of("plain"), of("configured"), &[]).as_deref(), Some("plain"));
        assert_eq!(
            rustflags_in(of("encoded"), of("plain"), of("configured"), &[]).as_deref(),
            Some("encoded")
        );
        assert_eq!(rustflags_in(None, None, None, &[]), None);
    }

    /// A target-specific variable is its own precedence level, so it is added to the key rather
    /// than competing with the global three for it.
    ///
    /// Cargo applies `CARGO_TARGET_<TRIPLE>_RUSTFLAGS` where the global variables are unset, so a
    /// key that only ever held the first global that spoke would be identical across a change to it
    /// — and unviability would then be carried across a flag that decides what compiles.
    #[test]
    fn a_target_specific_rustflags_variable_moves_the_key() {
        let of = |value: &str| Some(value.to_owned());
        let targeted = [(
            "CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS".to_owned(),
            "--cfg live".to_owned(),
        )];

        let alone = rustflags_in(None, None, None, &targeted);

        assert_ne!(alone, None, "a target-specific flag on its own said nothing");
        assert_ne!(
            alone,
            rustflags_in(None, None, None, &[]),
            "the key did not move when the only rustflag in force was a target-specific one"
        );

        assert_ne!(
            rustflags_in(of("encoded"), None, None, &targeted),
            rustflags_in(of("encoded"), None, None, &[]),
            "a global variable hid a target-specific one that cargo would also apply"
        );

        assert_ne!(
            rustflags_in(None, None, None, &targeted),
            rustflags_in(None, None, None, &[(targeted[0].0.clone(), "--cfg other".to_owned())]),
            "a change to the value of a target-specific variable left the key where it was"
        );
    }

    /// A record from the previous format is ignored rather than half-believed.    ///
    /// Version 3 hashed every term into one digest, so nothing in it can answer the question a tier
    /// asks — "did you agree with me about the profile" — and inventing an answer would be adopting
    /// knowledge under a rule it was never written under.
    #[test]
    fn a_record_from_the_previous_format_is_ignored() {
        let (_dir, root) = workspace("record-old-format-", "fn add() {}");

        fs::write(
            root.join(FILE),
            r#"{"version":3,"context":"deadbeef","files":[{"path":"src/lib.rs","digest":"x","size":11,"mutants":[{"id":"abc","outcome":"unviable"}]}],"hints":{}}"#,
        )
        .expect("the cache should be writable");

        let record = RunRecord::load(&root);

        assert_eq!(record.len(), 0);
        assert_eq!(record.ordering().len(), 0);
        assert!(RunRecord::load(&root).probes().is_empty());
    }

    #[test]
    fn incomplete_convergence_retains_only_compiler_outcomes_and_existing_probes() {
        let (_dir, root) = workspace("record-incomplete-convergence-", "fn add() {}");
        let mut unviable = mutant("unviable", "src/lib.rs", Outcome::CompileError);
        unviable.note = Some("E0308: mismatched types".to_owned());
        let detected_mutant = mutant("killed", "src/lib.rs", Outcome::Killed);
        let killer = Killer {
            package: "subject".to_owned(),
            target: "lib".to_owned(),
            test: "tests::caught".to_owned(),
        };
        RunRecord::store_incomplete_knowledge(&root, &core::iter::once((unviable.id.clone(), killer.clone())).collect(), None);

        let record = from_run(&root, &[unviable.clone(), detected_mutant], &envelope());
        let stored = record.store_incomplete_convergence(&root).expect("incomplete compiler learning");
        let loaded = RunRecord::load_incomplete(&root);

        assert_eq!(stored.len(), 1);
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded.ordering(), [unviable.id.as_str()]);
        assert_eq!(loaded.probes().get(&unviable.id), Some(&killer));
    }

    #[test]
    fn successive_disjoint_incomplete_records_retain_reasons_and_probe_learning() {
        let (_dir, root) = workspace("record-successive-incomplete-", "fn first() {}");
        let base = root.join("target/cargo-gamma");
        fs::create_dir_all(&base).expect("campaign base");
        fs::write(root.join("src/other.rs"), "fn second() {}").expect("second source");
        let mut first = mutant("first", "src/lib.rs", Outcome::CompileError);
        first.note = Some("E0308: first reason".to_owned());
        let mut second = mutant("second", "src/other.rs", Outcome::CompileError);
        second.note = Some("E0277: second reason".to_owned());
        let killer = Killer {
            package: "subject".to_owned(),
            target: "lib".to_owned(),
            test: "tests::first".to_owned(),
        };
        RunRecord::store_incomplete_knowledge(&base, &core::iter::once((first.id.clone(), killer.clone())).collect(), None);

        let first_record = from_run(&root, &[first.clone()], &envelope());
        first_record.store_incomplete_convergence(&base).expect("first partial");
        let second_record = from_run(&root, &[second.clone()], &envelope());
        let earlier = RunRecord::load_incomplete(&base);
        assert_eq!(earlier.context, second_record.context);
        assert_eq!(earlier.inputs, second_record.inputs);
        second_record.store_incomplete_convergence(&base).expect("second partial");
        let loaded = RunRecord::load_incomplete(&base);
        let reason = |id: &MutantId| {
            loaded
                .files
                .iter()
                .flat_map(|file| &file.mutants)
                .find(|entry| &entry.id == id)
                .and_then(|entry| entry.compiler_reason.as_deref())
        };

        assert_eq!(loaded.len(), 2);
        assert_eq!(reason(&first.id), first.note.as_deref());
        assert_eq!(reason(&second.id), second.note.as_deref());
        assert_eq!(loaded.probes().get(&first.id), Some(&killer));
    }

    #[test]
    fn incomplete_merge_drops_prior_compiler_outcomes_when_compilation_inputs_change() {
        let (_dir, root) = workspace("record-incomplete-input-change-", "fn first() {}");
        let base = root.join("target/cargo-gamma");
        fs::create_dir_all(&base).expect("campaign base");
        fs::write(root.join("src/other.rs"), "fn second() {}").expect("second source");

        let first = mutant("first", "src/lib.rs", Outcome::CompileError);
        from_run(&root, core::slice::from_ref(&first), &envelope())
            .store_incomplete_convergence(&base)
            .expect("first partial");

        fs::write(root.join("Cargo.toml"), "[package]\nname = \"subject\"\nversion = \"0.2.0\"\n").expect("changed manifest");

        let second = mutant("second", "src/other.rs", Outcome::CompileError);
        from_run(&root, core::slice::from_ref(&second), &envelope())
            .store_incomplete_convergence(&base)
            .expect("second partial");
        let loaded = RunRecord::load_incomplete(&base);

        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded.ordering(), [second.id.as_str()]);
    }

    #[test]
    fn large_incomplete_record_has_linear_deterministic_population_work() {
        const FILES: usize = 150;
        const MUTANTS: usize = 40_000;

        let (_dir, root) = workspace("record-large-incomplete-", "fn seed() {}");
        for index in 1..FILES {
            fs::write(root.join(format!("src/file_{index}.rs")), format!("fn file_{index}() {{}}")).expect("fixture source");
        }
        let population = (0..MUTANTS)
            .map(|index| {
                let path = if index % FILES == 0 {
                    "src/lib.rs".to_owned()
                } else {
                    format!("src/file_{}.rs", index % FILES)
                };
                mutant(&format!("mutant-{index:05}"), &path, Outcome::CompileError)
            })
            .collect::<Vec<_>>();

        let stored = from_run(&root, &population, &envelope())
            .store_incomplete_convergence(&root)
            .expect("large incomplete publication");
        let loaded = RunRecord::load_incomplete(&root);

        assert_eq!(stored.len(), MUTANTS);
        assert_eq!(loaded.len(), MUTANTS);
        assert_eq!(loaded.ordering().len(), MUTANTS);
    }

    /// The ordering tier answers whatever the context is, because being wrong about an order costs
    /// the order and nothing else.
    #[test]
    fn the_ordering_tier_survives_every_term_and_is_stable() {
        let (_dir, root) = workspace("record-ordering-", "fn add() {}");
        let population = [
            mutant("zeta", "src/lib.rs", Outcome::CompileError),
            mutant("alpha", "src/lib.rs", Outcome::CompileError),
            mutant("killed", "src/lib.rs", Outcome::Killed),
        ];

        let record = from_run(&root, &population, &envelope());

        assert_eq!(
            record.ordering(),
            vec!["alpha", "zeta"],
            "only unviability orders, and it is sorted"
        );
    }
}
