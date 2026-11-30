// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

#![cfg_attr(coverage_nightly, feature(coverage_attribute))]
#![cfg_attr(coverage_nightly, coverage(off))]
#![cfg(not(miri))]

//! End-to-end checks of the opt-in `const fn` pass against a real toolchain.
//!
//! The pass is the one path in the tool that edits the scratch tree directly, builds, runs, and
//! restores it, all for a mutant the guarded schema never sees. Nothing short of a real compiler
//! and a real test harness can establish that a splice lands where it was meant to, that the build
//! then succeeds, and that the verdict belongs to the mutant under test rather than to its
//! neighbour in the same file.

use cargo_gamma_lib::testing::{Sink, private_system_tempdir, run, write_project};

/// Exit code for a run in which every gate passed.
const EXIT_OK: i32 = 0;

/// A library whose `const fn` bodies carry two of the three questions the pass can ask, plus a
/// `const` item that calls one of them at compile time.
///
/// Three independent kills are the point: the `&&` mutant is caught by a test that calls `fits`
/// directly, the `None` mutant by one that calls `hexval`, and a `const` item evaluated at compile
/// time is caught by a test that never names the function at all.
///
/// `OVERFLOWED` is the const-item case, and it is deliberately not `assert!(OK)`. A test that reads
/// a const which the mutation cannot change proves nothing about the const path: it passes whether
/// the mutant is spliced in or not. `OVERFLOWED` is `!fits(9, 4)`, so the compiler evaluates the real
/// body while this crate builds and the mutant flips it to `false`. A test that only reads
/// `OVERFLOWED` therefore fails under the mutant with no call to `fits` on any line it owns.
const CONST_FIXTURE: &str = "
/// Whether a length fits inside a capacity.
pub const fn fits(len: usize, cap: usize) -> bool {
    len > 0 && len <= cap
}

/// Decodes one hexadecimal digit.
pub const fn hexval(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        _ => None,
    }
}

/// Evaluated while this crate compiles, so `logical.and_to_or` changes its value: in the mutated
/// body `9 > 0 || 9 <= 4` is `true`, and `!true` is `false`.
pub const OVERFLOWED: bool = !fits(9, 4);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_empty_range_does_not_fit() {
        assert!(!fits(9, 4));
        assert!(fits(2, 4));
    }

    #[test]
    fn hex_digits_decode() {
        assert!(hexval(b'g').is_none());
        assert_eq!(hexval(b'f'), Some(15));
    }

    /// Reads the constant only: no call to `fits` here, so this test can only be caught through
    /// the compile-time evaluation of `OVERFLOWED`.
    #[test]
    fn the_compile_time_constant_is_correct() {
        assert!(OVERFLOWED);
    }
}
";

/// A workspace holding [`CONST_FIXTURE`] as its library.
fn fixture() -> tempfile::TempDir {
    let directory = private_system_tempdir("gamma-const-fns-");
    write_project(directory.path(), &[("src/lib.rs", CONST_FIXTURE)]);

    directory
}

/// A library whose only observation of a `const fn` is a `const` item the compiler evaluates.
///
/// Every test below reads a constant. None names `fits`, so a run that only reached function calls
/// would report this mutant as surviving. A run that reaches the compile-time evaluation of
/// `OVERFLOWED` reports it as killed.
const CONST_ITEM_ONLY: &str = "
pub const fn fits(len: usize, cap: usize) -> bool {
    len > 0 && len <= cap
}

pub const OVERFLOWED: bool = !fits(9, 4);
pub const ACCEPTED: bool = fits(2, 4);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_constant_says_overflow_is_rejected() {
        assert!(OVERFLOWED);
        assert!(ACCEPTED);
    }
}
";

/// A workspace holding [`CONST_ITEM_ONLY`] as its library.
fn const_item_fixture() -> tempfile::TempDir {
    let directory = private_system_tempdir("gamma-const-item-");
    write_project(directory.path(), &[("src/lib.rs", CONST_ITEM_ONLY)]);

    directory
}

/// A library whose tests read a file its build script wrote, by the runtime `OUT_DIR`.
///
/// Cargo sets `OUT_DIR` when it runs a test binary. Gamma runs the executable itself, so it has to
/// reconstruct that environment from the build stream. A const mutant is judged before the ordinary
/// baseline arms anything, so this is the fixture that catches a pass which forgets to arm: the
/// pristine run would fail with the suite reading nothing, and the pass would report the project as
/// already red instead of judging the mutant.
const BUILD_SCRIPT_FIXTURE: &str = "
pub const fn fits(len: usize, cap: usize) -> bool {
    len > 0 && len <= cap
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_build_script_output_is_visible_at_runtime() {
        let out = std::env::var(\"OUT_DIR\").expect(\"Cargo sets OUT_DIR for every test binary it runs\");
        let text = std::fs::read_to_string(format!(\"{out}/generated.txt\")).expect(\"the file the build script wrote\");
        assert_eq!(text, \"hello-from-out-dir\");
    }

    #[test]
    fn range_is_bounded() {
        assert!(!fits(9, 4));
        assert!(fits(2, 4));
    }
}
";

/// A workspace whose library's tests depend on the build-script environment.
fn build_script_fixture() -> tempfile::TempDir {
    let directory = private_system_tempdir("gamma-const-build-");
    write_project(
        directory.path(),
        &[
            (
                "Cargo.toml",
                "[package]\nname = \"const-build\"\nversion = \"0.1.0\"\nedition = \"2021\"\nbuild = \"build.rs\"\n\n[workspace]\n",
            ),
            (
                "build.rs",
                "fn main() {\n    let out = std::env::var(\"OUT_DIR\").unwrap();\n    std::fs::write(format!(\"{out}/generated.txt\"), \"hello-from-out-dir\").unwrap();\n}\n",
            ),
            ("src/lib.rs", BUILD_SCRIPT_FIXTURE),
        ],
    );

    directory
}

/// Runs the tool against a directory and returns the exit code, captured host, and the report.
///
/// The artifact directory is named explicitly rather than derived here: it follows the profile and
/// the cache configuration, and a test that guessed it would pass or fail for reasons that have
/// nothing to do with the pass.
fn invoke(directory: &tempfile::TempDir, args: &[&str]) -> (i32, Sink, serde_json::Value) {
    let root = camino::Utf8PathBuf::from_path_buf(directory.path().to_path_buf()).expect("the fixture path is UTF-8");
    let artifacts = root.join("published");
    let mut command = vec!["cargo-gamma".to_owned(), "gamma".to_owned(), "run".to_owned()];

    command.extend(args.iter().map(|argument| (*argument).to_owned()));
    command.push("--dir".to_owned());
    command.push(root.to_string());
    command.push("--artifact-dir".to_owned());
    command.push(artifacts.to_string());

    let mut host = Sink::default();
    let code = run(&mut host, command);

    let path = artifacts.join("gamma-report.json");
    let text = std::fs::read_to_string(path.as_std_path()).unwrap_or_else(|cause| panic!("could not read `{path}`: {cause}"));
    let report = serde_json::from_str(&text).expect("the run writes a well-formed report");

    (code, host, report)
}

/// Runs `list mutants` and returns its lines, for counting what the pass would have to build.
fn list(directory: &tempfile::TempDir, args: &[&str]) -> Vec<String> {
    let root = camino::Utf8PathBuf::from_path_buf(directory.path().to_path_buf()).expect("the fixture path is UTF-8");
    let mut command = vec![
        "cargo-gamma".to_owned(),
        "gamma".to_owned(),
        "list".to_owned(),
        "mutants".to_owned(),
    ];

    command.extend(args.iter().map(|argument| (*argument).to_owned()));
    command.push("--dir".to_owned());
    command.push(root.to_string());

    let mut host = Sink::default();
    let code = run(&mut host, command);
    let output = host.out();

    assert_eq!(code, EXIT_OK, "{}", host.err());

    output
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

/// Every mutant in `report` whose mutator is a const-context one, as `(mutator, status)`.
fn verdicts(report: &serde_json::Value) -> Vec<(String, String)> {
    let mut found = Vec::new();

    let Some(files) = report.get("files").and_then(|files| files.as_object()) else {
        return found;
    };

    for file in files.values() {
        let Some(mutants) = file.get("mutants").and_then(|mutants| mutants.as_array()) else {
            continue;
        };

        for mutant in mutants {
            let (Some(mutator), Some(status)) = (
                mutant.get("mutatorName").and_then(|name| name.as_str()),
                mutant.get("status").and_then(|status| status.as_str()),
            ) else {
                continue;
            };

            found.push((mutator.to_owned(), status.to_owned()));
        }
    }

    found.sort();
    found
}

#[test]
#[cfg_attr(miri, ignore = "requires a provisioned Cargo and rustc")]
fn the_const_pass_enumerates_and_kills_both_supported_mutants() {
    let directory = fixture();

    let listed = list(&directory, &["--mutators", "logical,fn_value", "--const-fns"]);

    assert_eq!(
        listed.len(),
        2,
        "the fixture must enumerate exactly the two const mutants: {listed:#?}"
    );
    assert!(listed.iter().any(|line| line.contains("[logical.and_to_or]")), "{listed:#?}");
    assert!(listed.iter().any(|line| line.contains("[fn_value.none]")), "{listed:#?}");

    // Neither line carries an ordinal, because neither enters the guarded schema. They stay in the
    // population, unresolved, until the pass decides them.
    assert!(
        listed.iter().all(|line| line.starts_with("src/lib.rs:")),
        "every const mutant must still be listed at its source site: {listed:#?}"
    );

    let (code, host, report) = invoke(&directory, &["--mutators", "logical,fn_value", "--const-fns"]);

    assert_eq!(code, EXIT_OK, "{}", host.err());

    let found = verdicts(&report);

    assert_eq!(
        found,
        [
            ("fn_value.none".to_owned(), "Killed".to_owned()),
            ("logical.and_to_or".to_owned(), "Killed".to_owned()),
        ],
        "both const mutants must be killed, and only by the pass: {found:#?}"
    );
}

#[test]
#[cfg_attr(miri, ignore = "requires a provisioned Cargo and rustc")]
fn the_unmutated_fixture_passes_so_the_kills_are_attributable() {
    // The pass refuses to run against a suite that is already red, because it cannot tell such a
    // suite's ordinary failure from one a mutant caused. Establishing that the fixture is green
    // makes every kill above a statement about the mutant.
    let directory = fixture();

    let (code, host, _report) = invoke(&directory, &["--mutators", "logical,fn_value", "--const-fns"]);

    assert_eq!(code, EXIT_OK, "{}", host.err());
    assert!(!host.out().contains("did not pass"), "{}", host.out());
}

#[test]
#[cfg_attr(miri, ignore = "requires a provisioned Cargo and rustc")]
fn the_default_run_is_unchanged_and_enumerates_no_const_mutants() {
    // Default off means no const mutant is discovered at all, so the runtime build cannot grow an
    // invocation for one and the population cannot grow a row the schema never sees.
    let directory = fixture();

    let listed = list(&directory, &["--mutators", "logical,fn_value"]);

    assert!(
        listed.is_empty(),
        "the fixture holds only const function bodies, so nothing runtime remains: {listed:#?}"
    );

    let (code, host, report) = invoke(&directory, &["--mutators", "logical,fn_value"]);

    assert_eq!(code, EXIT_OK, "{}", host.err());

    let found = verdicts(&report);

    assert!(found.is_empty(), "a default run must report no mutant at all: {found:#?}");
}

#[test]
#[cfg_attr(miri, ignore = "requires a provisioned Cargo and rustc")]
fn a_const_item_reaches_the_mutant_when_no_test_calls_the_function() {
    // The const-item path, isolated from the direct-call path. The only test reads `OVERFLOWED`,
    // which the compiler evaluates from `fits`'s real body. A run that instrumented only function
    // calls would never execute `fits` here and would call the mutant a survivor, so a kill is
    // proof that the pass reaches compile-time evaluation and not just runtime calls.
    let directory = const_item_fixture();

    let (code, host, report) = invoke(&directory, &["--mutators", "logical", "--const-fns"]);

    assert_eq!(code, EXIT_OK, "{}", host.err());

    let found = verdicts(&report);

    assert_eq!(
        found,
        [("logical.and_to_or".to_owned(), "Killed".to_owned())],
        "a const item must carry the mutant's kill: {found:#?}"
    );

    // And the test that killed it never called the function.
    let killer = killer_of(&report, "logical.and_to_or").unwrap_or_else(|| panic!("the const-item kill recorded no killer: {report:#?}"));
    assert!(
        killer.contains("the_constant_says_overflow_is_rejected"),
        "the kill belongs to the const-item test: {killer}"
    );
}

/// A two-package workspace whose const mutant is in `a`, with the oracle restricted to `b`.
///
/// The only test that calls `fits` lives in `a`, so restricting the oracle to `b` leaves the mutant
/// with no test that can execute it. What the pass reports about it is the subject: `uncovered`,
/// like the runtime sweep would, and never `Survived`.
fn unreachable_fixture() -> tempfile::TempDir {
    let directory = private_system_tempdir("gamma-const-unreachable-");
    write_project(
        directory.path(),
        &[
            ("Cargo.toml", "[workspace]\nmembers = [\"a\", \"b\"]\nresolver = \"2\"\n"),
            ("a/Cargo.toml", "[package]\nname = \"a\"\nversion = \"0.1.0\"\nedition = \"2021\"\n"),
            (
                "a/src/lib.rs",
                "pub const fn fits(len: usize, cap: usize) -> bool {\n    len > 0 && len <= cap\n}\n\n\
                 #[cfg(test)]\nmod tests {\n    #[test]\n    fn a_own_test() { assert!(super::fits(1, 2)); }\n}\n",
            ),
            ("b/Cargo.toml", "[package]\nname = \"b\"\nversion = \"0.1.0\"\nedition = \"2021\"\n"),
            (
                "b/src/lib.rs",
                "pub fn other(a: usize, b: usize) -> bool { a < b }\n\n\
                 #[cfg(test)]\nmod tests {\n    #[test]\n    fn t() { assert!(super::other(1, 2)); }\n}\n",
            ),
        ],
    );

    directory
}

#[test]
#[cfg_attr(miri, ignore = "requires a provisioned Cargo and rustc")]
fn a_const_mutant_is_not_judged_by_another_packages_test() {
    // Two packages, each with a const mutant, and a test in `b` that would catch `a`'s. Under the
    // default package-local oracle, `b`'s tests must not convict `a`'s mutant; the runtime sweep
    // keeps them out with `reaches_mutant`, and the const pass has to use the same rule. Without
    // it, `b`'s test kills a mutant the run never admitted, which reads as a stronger suite than
    // the run actually observed.
    let directory = private_system_tempdir("gamma-const-cross-package-");
    write_project(
        directory.path(),
        &[
            ("Cargo.toml", "[workspace]\nmembers = [\"a\", \"b\"]\nresolver = \"2\"\n"),
            ("a/Cargo.toml", "[package]\nname = \"a\"\nversion = \"0.1.0\"\nedition = \"2021\"\n"),
            (
                // a's own test uses the one input where `len > 0 && len <= cap` and
                // `len > 0 || len <= cap` agree, so it cannot observe the mutation.
                "a/src/lib.rs",
                "pub const fn fits(len: usize, cap: usize) -> bool { len > 0 && len <= cap }\n\n\
                 #[cfg(test)]\nmod tests {\n    #[test]\n    fn neither_observes_the_operator() { assert!(super::fits(2, 5)); }\n}\n",
            ),
            (
                "b/Cargo.toml",
                "[package]\nname = \"b\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\na = { path = \"../a\" }\n",
            ),
            (
                // b's test would kill a's mutant if b were allowed to judge it.
                "b/src/lib.rs",
                "#[cfg(test)]\nmod tests {\n    #[test]\n    fn would_catch_a() { assert!(!a::fits(9, 4)); }\n}\n",
            ),
        ],
    );

    let (code, host, report) = invoke(&directory, &["--workspace", "--mutators", "logical.and_to_or", "--const-fns"]);

    assert_eq!(code, EXIT_OK, "{}", host.err());

    let files = report
        .get("files")
        .and_then(|files| files.as_object())
        .expect("the report holds files");
    let statuses: Vec<(&str, &str)> = files
        .iter()
        .filter_map(|(path, file)| {
            file.get("mutants")
                .and_then(|mutants| mutants.as_array())
                .map(|mutants| (path.as_str(), mutants))
        })
        .flat_map(|(path, mutants)| {
            mutants
                .iter()
                .filter_map(move |mutant| Some((path, mutant.get("status").and_then(|status| status.as_str())?)))
        })
        .collect();

    // `a` survives because its own test cannot observe the `&&`. If `b`'s test judged it, this
    // would read `Killed`, which is what a missing per-mutant reach filter produces.
    let a = statuses
        .iter()
        .find(|(path, _status)| path.starts_with("a/"))
        .map(|(_path, status)| *status);
    assert_eq!(a, Some("Survived"), "a's mutant must be judged only by a's tests: {statuses:?}");
}

/// Whether `cargo-nextest` is installed, so a nextest-specific test can step aside cleanly.
fn nextest_available() -> bool {
    std::process::Command::new("cargo-nextest")
        .arg("nextest")
        .arg("--version")
        .output()
        .is_ok_and(|output| output.status.success())
}

#[test]
#[cfg_attr(miri, ignore = "requires a provisioned Cargo and rustc")]
fn a_narrowed_run_inventories_nextest_for_the_packages_it_built() {
    // `-p a` builds `a` only. Nextest selects packages with `--package`, and passing `None` there
    // means `--workspace`, so an unthreaded const pass inventories members it never built and then
    // cannot find its own binary. Two packages, one selected: the pass has to name the same roots
    // the preflight froze.
    if !nextest_available() {
        eprintln!("stepping aside: this case requires cargo-nextest, which is not installed");
        return;
    }

    let directory = private_system_tempdir("gamma-const-nextest-");
    write_project(
        directory.path(),
        &[
            ("Cargo.toml", "[workspace]\nmembers = [\"a\", \"b\"]\nresolver = \"2\"\n"),
            ("a/Cargo.toml", "[package]\nname = \"a\"\nversion = \"0.1.0\"\nedition = \"2021\"\n"),
            (
                "a/src/lib.rs",
                "pub const fn fits(len: usize, cap: usize) -> bool { len > 0 && len <= cap }\n\n\
                 #[cfg(test)]\nmod tests {\n    #[test]\n    fn range() { assert!(!super::fits(9, 4)); }\n}\n",
            ),
            (
                "b/Cargo.toml",
                "[package]\nname = \"b\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\na = { path = \"../a\" }\n",
            ),
            ("b/src/lib.rs", "pub fn helper() -> bool { a::fits(1, 2) }\n"),
        ],
    );

    let (code, host, report) = invoke(
        &directory,
        &["-p", "a", "--mutators", "logical.and_to_or", "--const-fns", "--nextest"],
    );

    assert_eq!(code, EXIT_OK, "{}", host.err());
    assert!(
        !host.err().contains("does not know the test binary"),
        "the const pass inventoried a scope it did not build: {}",
        host.err()
    );

    let found = verdicts(&report);
    assert_eq!(found, [("logical.and_to_or".to_owned(), "Killed".to_owned())], "{found:#?}");
}

#[test]
#[cfg_attr(miri, ignore = "requires a provisioned Cargo and rustc")]
fn a_narrowed_run_judges_against_the_scope_the_preflight_validated() {
    // `--workspace` validates the whole workspace, so a member's feature selection decides how a
    // mutated package compiles. Recomputing roots from the pending population drops that member and
    // silently changes the build the const mutant is judged against. The test is not the point
    // here; that the run completes and kills is, because the dropped member would change `a`'s
    // features.
    let directory = private_system_tempdir("gamma-const-roots-");
    write_project(
        directory.path(),
        &[
            ("Cargo.toml", "[workspace]\nmembers = [\"a\", \"b\"]\nresolver = \"2\"\n"),
            (
                "a/Cargo.toml",
                "[package]\nname = \"a\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[features]\nextra = []\n",
            ),
            (
                "a/src/lib.rs",
                "pub const fn fits(len: usize, cap: usize) -> bool { len > 0 && len <= cap }\n\n\
                 #[cfg(test)]\nmod tests {\n    #[test]\n    fn range() { assert!(!super::fits(9, 4)); }\n}\n",
            ),
            (
                "b/Cargo.toml",
                "[package]\nname = \"b\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\na = { path = \"../a\", features = [\"extra\"] }\n",
            ),
            ("b/src/lib.rs", "pub fn helper() -> bool { a::fits(1, 2) }\n"),
        ],
    );

    let (code, host, report) = invoke(&directory, &["--workspace", "--mutators", "logical.and_to_or", "--const-fns"]);

    assert_eq!(code, EXIT_OK, "{}", host.err());

    let found = verdicts(&report);
    assert_eq!(found, [("logical.and_to_or".to_owned(), "Killed".to_owned())], "{found:#?}");
}

#[test]
#[cfg_attr(miri, ignore = "requires a provisioned Cargo and rustc")]
fn a_cross_package_killer_is_recorded_under_the_package_that_ran() {
    // Under `--test-workspace` a package's test may convict another package's mutant. The persisted
    // killer has to name the binary that ran, or `TestBinary::matches_killer` can never match it and
    // the hint is dead on the next run. The mutant lives in `a`; only `b`'s test observes it.
    let directory = private_system_tempdir("gamma-const-cross-killer-");
    write_project(
        directory.path(),
        &[
            ("Cargo.toml", "[workspace]\nmembers = [\"a\", \"b\"]\nresolver = \"2\"\n"),
            ("a/Cargo.toml", "[package]\nname = \"a\"\nversion = \"0.1.0\"\nedition = \"2021\"\n"),
            (
                "a/src/lib.rs",
                "pub const fn fits(len: usize, cap: usize) -> bool { len > 0 && len <= cap }\n",
            ),
            (
                "b/Cargo.toml",
                "[package]\nname = \"b\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\na = { path = \"../a\" }\n",
            ),
            (
                "b/src/lib.rs",
                "#[cfg(test)]\nmod tests {\n    #[test]\n    fn only_b_kills_it() { assert!(!a::fits(9, 4)); }\n}\n",
            ),
        ],
    );

    let (code, host, _report) = invoke(
        &directory,
        &["--workspace", "--test-workspace", "--mutators", "logical.and_to_or", "--const-fns"],
    );

    assert_eq!(code, EXIT_OK, "{}", host.err());
    assert_eq!(
        recorded_killer_package(&directory).as_deref(),
        Some("b"),
        "the persisted killer must name the package whose binary ran, not the mutant's"
    );
}

/// The killer package recorded for the only mutant in a finished run's persisted record.
///
/// The report lists test names, not the binary that ran them, so the persisted record is the only
/// place the identity is observable. That identity has to name the package that ran the test, or
/// `TestBinary::matches_killer` can never match it on the next run.
fn recorded_killer_package(directory: &tempfile::TempDir) -> Option<String> {
    let root = camino::Utf8PathBuf::from_path_buf(directory.path().to_path_buf()).expect("the fixture path is UTF-8");

    // The harness pins the cache home to `<root>/target/g`, and the campaign state hangs below it.
    // Walk that tree rather than guessing one directory level.
    let mut records = Vec::new();
    let mut pending = vec![root.join("target/g")];
    while let Some(next) = pending.pop() {
        for entry in std::fs::read_dir(next.as_std_path()).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() {
                pending.push(camino::Utf8PathBuf::from_path_buf(path).expect("cache paths are UTF-8"));
            } else if path.file_name().is_some_and(|name| name == "last-gamma-run.json") {
                records.push(path);
            }
        }
    }

    records.into_iter().find_map(|record| {
        let text = std::fs::read_to_string(record).ok()?;
        let record: serde_json::Value = serde_json::from_str(&text).ok()?;

        record.get("files")?.as_array()?.iter().find_map(|file| {
            file.get("mutants")?
                .as_array()?
                .iter()
                .find_map(|mutant| Some(mutant.get("killer")?.get("package")?.as_str()?.to_owned()))
        })
    })
}
#[test]
#[cfg_attr(miri, ignore = "requires a provisioned Cargo and rustc")]
fn a_const_mutant_the_oracle_cannot_reach_is_uncovered() {
    // The pass must reach the same conclusion about an unreachable mutant that the runtime sweep
    // does. A survivor would say the suite ran the code and missed the change, which is false: no
    // admitted test executes this package. And the pass must not fail the whole run over a
    // population it can legitimately report as uncovered.
    let directory = unreachable_fixture();

    let (code, host, report) = invoke(
        &directory,
        &[
            "--workspace",
            "--test-package",
            "b",
            "--mutators",
            "logical.and_to_or",
            "--const-fns",
        ],
    );

    assert_eq!(code, EXIT_OK, "{}", host.err());
    assert!(!host.err().contains("no test binary"), "{}", host.err());

    let files = report
        .get("files")
        .and_then(|files| files.as_object())
        .expect("the report holds files");
    let statuses: Vec<&str> = files
        .values()
        .filter_map(|file| file.get("mutants").and_then(|mutants| mutants.as_array()))
        .flatten()
        .filter(|mutant| mutant.get("mutatorName").and_then(|name| name.as_str()) == Some("logical.and_to_or"))
        .filter_map(|mutant| mutant.get("status").and_then(|status| status.as_str()))
        .collect();

    assert_eq!(
        statuses,
        ["NoCoverage"],
        "an unreachable const mutant must be uncovered: {statuses:?}"
    );
}

#[test]
#[cfg_attr(miri, ignore = "requires a provisioned Cargo and rustc")]
fn the_const_pass_reconstructs_the_build_script_environment_before_it_judges() {
    // The pass judges const mutants before the ordinary baseline arms the test environment, so it
    // has to arm its own. A suite that reads what a build script produced sees nothing without it,
    // and the pass would stop with "the unmutated tests did not pass" on a project that is green
    // under `cargo test`. A killed verdict here means the pristine run passed with the environment
    // in place and the mutant was then caught.
    let directory = build_script_fixture();

    let (code, host, report) = invoke(&directory, &["--mutators", "logical.and_to_or", "--const-fns"]);

    assert_eq!(code, EXIT_OK, "{}", host.err());
    assert!(
        !host.err().contains("did not pass"),
        "the pass ran the suite without the build-script environment: {}",
        host.err()
    );

    let found = verdicts(&report);

    assert_eq!(
        found,
        [("logical.and_to_or".to_owned(), "Killed".to_owned())],
        "the mutant must be judged against the green suite: {found:#?}"
    );
}

#[test]
#[cfg_attr(miri, ignore = "requires a provisioned Cargo and rustc")]
fn two_const_mutants_in_one_file_receive_their_own_verdicts() {
    // The pass edits one span at a time and restores the file between them. If the restore failed,
    // the second mutant would be built on top of the first and the verdicts would bleed: `fits`
    // would still be `||` while `hexval` was `None`, and the build would carry both.
    //
    // This is the same fixture as above, read for a different property: it is the only case in the
    // suite where two direct edits touch one file, and it is the one that would expose a missing
    // restore as a wrong verdict rather than as a crash.
    let directory = fixture();

    let (code, host, report) = invoke(&directory, &["--mutators", "logical.and_to_or,fn_value.none", "--const-fns"]);

    assert_eq!(code, EXIT_OK, "{}", host.err());

    let found = verdicts(&report);

    assert_eq!(found.len(), 2, "{found:#?}");

    for (mutator, status) in &found {
        assert_eq!(status, "Killed", "`{mutator}` was not killed: {found:#?}");

        // Each kill names a test that actually observes that mutant's site, which is how a bleed
        // shows up: a `hexval` mutant convicted by the range test is a mutant the pass spliced over
        // the wrong function.
        //
        // `and_to_or` has two legitimate observers in this fixture. `an_empty_range_does_not_fit`
        // calls `fits(9, 4)` and fails when `&&` becomes `||`; `the_compile_time_constant_is_correct`
        // reads `OVERFLOWED`, which the compiler evaluates from the same body. Which one the harness
        // reports first depends on test order, so either is correct. The `hexval` test is the one
        // that must never appear.
        let observers: &[&str] = match mutator.as_str() {
            "logical.and_to_or" => &["an_empty_range_does_not_fit", "the_compile_time_constant_is_correct"],
            "fn_value.none" => &["hex_digits_decode"],
            other => panic!("unexpected mutator `{other}` in the report"),
        };

        let killer = killer_of(&report, mutator).unwrap_or_else(|| panic!("`{mutator}` recorded no killer: {found:#?}"));

        assert!(
            observers.iter().any(|observer| killer.contains(observer)),
            "`{mutator}` was killed by `{killer}`, which does not observe its site: {report:#?}"
        );
    }
}

/// The first test named as having killed `mutator`, across every file in a report.
fn killer_of(report: &serde_json::Value, mutator: &str) -> Option<String> {
    let files = report.get("files")?.as_object()?;

    for file in files.values() {
        for mutant in file.get("mutants")?.as_array()? {
            if mutant.get("mutatorName").and_then(|name| name.as_str()) != Some(mutator) {
                continue;
            }

            let killed_by = mutant.get("killedBy")?.as_array()?;

            if let Some(test) = killed_by.first().and_then(|test| test.as_str()) {
                return Some(test.to_owned());
            }
        }
    }

    None
}
