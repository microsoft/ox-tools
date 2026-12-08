// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Loom models of the single-flight protocol that builds each override key's checker once.

use camino::Utf8PathBuf;
use cargo_spellotron_engine::{Dictionary, Policy, WordChecker};
use loom::model::Builder;
use loom::sync::Arc;
use loom::sync::atomic::{AtomicUsize, Ordering};
use loom::thread;

use super::{Layered, Resolved};
use crate::Error;
use crate::config::{Config, Layers, OverrideKey};

/// Runs the build-flight concurrency models, for the dedicated Loom test target.
pub fn run_loom_models() {
    concurrent_callers_share_one_build();
    a_failed_build_is_remembered_for_its_waiter();
}

fn model(check: impl Fn() + Send + Sync + 'static) {
    let mut builder = Builder::new();
    builder.preemption_bound = builder.preemption_bound.or(Some(3));
    builder.check(check);
}

fn resolved() -> Resolved {
    let dictionary = Dictionary::new("SET UTF-8\n", "1\nword\n").expect("a one-word UTF-8 dictionary is well formed");

    Resolved::new(
        std::sync::Arc::new(Config::default()),
        WordChecker::new(dictionary, Policy::new()),
        [0; 32],
        None,
    )
}

fn profile() -> Arc<Layered> {
    let root = Utf8PathBuf::from(env!("CARGO_MANIFEST_DIR"));

    Arc::new(Layered::new(&Layers::new(), root).expect("the crate's own directory is a valid project root"))
}

fn key() -> OverrideKey {
    vec![0]
}

fn failure() -> Error {
    Error::Setting {
        key: String::from("model"),
        detail: String::from("the modelled build fails"),
    }
}

fn is_modelled_failure(error: &Error) -> bool {
    matches!(
        error,
        Error::Shared(shared) if matches!(shared.as_ref(), Error::Setting { detail, .. } if detail == "the modelled build fails")
    )
}

fn concurrent_callers_share_one_build() {
    model(|| {
        let profile = profile();
        let builds = Arc::new(AtomicUsize::new(0));
        let caller = || {
            let profile = Arc::clone(&profile);
            let builds = Arc::clone(&builds);

            move || {
                profile.resolve_key_with(&key(), || {
                    let _previous = builds.fetch_add(1, Ordering::Relaxed);
                    Ok(Some(resolved()))
                })
            }
        };

        let other = thread::spawn(caller());
        let mine = caller()().expect("the build succeeds").expect("the build is not declined");
        let theirs = other
            .join()
            .expect("the other caller does not panic")
            .expect("the build succeeds")
            .expect("the build is not declined");

        assert!(
            std::sync::Arc::ptr_eq(&mine, &theirs),
            "both callers receive the one published checker"
        );
        assert_eq!(builds.load(Ordering::Relaxed), 1, "one build serves every caller");
    });
}

fn a_failed_build_is_remembered_for_its_waiter() {
    model(|| {
        let profile = profile();
        let builder = {
            let profile = Arc::clone(&profile);
            thread::spawn(move || profile.resolve_key_with(&key(), || Ok(Some(resolved()))))
        };

        let failing = profile.resolve_key_with(&key(), || Err(failure()));
        let succeeding = builder.join().expect("the succeeding caller does not panic");
        let after = profile.resolve_key_with(&key(), || Ok(None));

        // Whichever caller builds first decides the key's one outcome, and every caller, including
        // a later one, observes it.
        match (failing, succeeding) {
            (Err(failing), Err(waiting)) => {
                assert!(
                    is_modelled_failure(&failing),
                    "the failing caller reports its own build error, not {failing}"
                );
                assert!(
                    is_modelled_failure(&waiting),
                    "a caller that waited receives the remembered failure, not {waiting}"
                );
                let after = after.expect_err("later callers receive the remembered failure");
                assert!(
                    is_modelled_failure(&after),
                    "later callers receive the remembered failure, not {after}"
                );
            }
            (Ok(waited), Ok(built)) => {
                let waited = waited.expect("a caller that waited receives the published checker");
                let built = built.expect("the succeeding build is not declined");
                assert!(
                    std::sync::Arc::ptr_eq(&waited, &built),
                    "a caller that waited shares the published checker"
                );
                let after = after
                    .expect("a published key is answered without building")
                    .expect("the published checker is returned rather than a declined rebuild");
                assert!(
                    std::sync::Arc::ptr_eq(&after, &built),
                    "later callers receive the published checker"
                );
            }
            (failing, succeeding) => {
                panic!("both callers observe the key's single outcome, not {failing:?} and {succeeding:?}")
            }
        }
    });
}
