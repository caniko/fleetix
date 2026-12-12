//! Order a deployment check and speculative preparation without sharing an
//! evaluation reservation. The caller owns the cache, workers and cleanup.

/// Start preparation exactly once when the gate releases evaluation capacity.
///
/// Call `ready` after releasing the evaluation reservation and before realising
/// the check. A successful gate that never calls `ready` (for example a cache
/// hit) starts preparation on return. A refusal before `ready` starts nothing.
///
/// The result includes the preparation handle even on a late gate failure:
/// the caller must settle any workers before releasing their reservations.
pub fn before_prepare<T, E>(
    gate: impl FnOnce(&mut dyn FnMut()) -> Result<(), E>,
    prepare: impl FnOnce() -> T,
) -> (Result<(), E>, Option<T>) {
    let mut prepare = Some(prepare);
    let mut started = None;
    let mut ready = || {
        if let Some(start) = prepare.take() {
            started = Some(start());
        }
    };
    let result = gate(&mut ready);
    if result.is_ok() {
        ready();
    }
    (result, started)
}

/// Arguments for `nix` on an evaluation-only worker. The caller supplies a
/// trusted, frozen flake installable ending in `.drvPath`. Disable import from
/// derivation so the evaluation cannot silently become a build.
pub fn evaluation_args(drv_path_attr: &str) -> [&str; 7] {
    [
        "eval",
        "--raw",
        "--no-update-lock-file",
        "--option",
        "allow-import-from-derivation",
        "false",
        drv_path_attr,
    ]
}

/// Arguments for `nix-store` on the build host after importing a verified
/// derivation. Disable remote builders without disabling substitution.
pub fn local_realise_args(drv: &str) -> [&str; 5] {
    ["--option", "builders", "", "--realise", drv]
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn refused_evaluation_never_dispatches() {
        let result = before_prepare(|_| Err("no capacity"), || panic!("started too early"));
        assert_eq!(result, (Err("no capacity"), None::<()>));
    }

    #[test]
    fn cache_hit_dispatches_only_after_success() {
        let checked = Cell::new(false);
        let result = before_prepare(
            |_| {
                checked.set(true);
                Ok::<_, ()>(())
            },
            || checked.get(),
        );
        assert_eq!(result, (Ok(()), Some(true)));
    }

    #[test]
    fn realisation_overlaps_one_prepare_and_preserves_its_handle_on_failure() {
        for verdict in [Ok(()), Err("check failed")] {
            let starts = Cell::new(0);
            let result = before_prepare(
                |ready| {
                    assert_eq!(starts.get(), 0);
                    ready();
                    ready();
                    assert_eq!(starts.get(), 1);
                    verdict
                },
                || {
                    starts.set(starts.get() + 1);
                    String::from("worker")
                },
            );
            assert_eq!(result, (verdict, Some(String::from("worker"))));
            assert_eq!(starts.get(), 1);
        }
    }

    #[test]
    fn evaluation_and_realisation_do_not_delegate_builds() {
        let attr = r#"/nix/store/source#checks."two words".drvPath"#;
        let eval = evaluation_args(attr);
        assert!(
            eval.windows(3)
                .any(|args| args == ["--option", "allow-import-from-derivation", "false"])
        );
        assert_eq!(eval.last(), Some(&attr));
        let local = local_realise_args("/nix/store/test.drv");
        assert!(local.starts_with(&["--option", "builders", ""]));
        assert!(local.ends_with(&["--realise", "/nix/store/test.drv"]));
    }
}
