use super::*;
use std::collections::BTreeSet;
use std::os::unix::fs::{DirBuilderExt, symlink};

fn service() -> Service {
    serde_json::from_str(include_str!(
        "../../tests/fixtures/build-train-service.json"
    ))
    .unwrap()
}

#[test]
fn policy_matches_original_nix_contract() {
    let service = service();
    assert_eq!(
        policy_identity(&service).unwrap(),
        service.coordinator.policy
    );
}

#[test]
fn operator_bound_admission_keeps_version_two_parity() {
    let service: Service = serde_json::from_str(include_str!(
        "../../tests/fixtures/build-train-operator-service.json"
    ))
    .unwrap();
    assert_eq!(
        policy_identity(&service).unwrap(),
        service.coordinator.policy
    );
}

#[test]
fn scheduling_and_execution_limits_remain_policy_bound() {
    let service = service();
    let expected = policy_identity(&service).unwrap();
    for mutate in [
        |s: &mut Service| s.coordinator.workers += 1,
        |s: &mut Service| s.coordinator.planning_workers += 1,
        |s: &mut Service| s.coordinator.queue_limit += 1,
        |s: &mut Service| s.coordinator.aging_seconds += 1,
        |s: &mut Service| s.coordinator.planning_timeout_seconds += 1,
        |s: &mut Service| s.native.timeout_seconds += 1,
        |s: &mut Service| s.native.query_timeout_seconds += 1,
        |s: &mut Service| s.memory_max.push('0'),
        |s: &mut Service| s.admission_contract.push('x'),
        |s: &mut Service| s.native.substitutes = !s.native.substitutes,
        |s: &mut Service| s.coordinator.state_dir.push("changed"),
    ] {
        let mut changed = service.clone();
        mutate(&mut changed);
        assert_ne!(policy_identity(&changed).unwrap(), expected);
    }
    let mut changed = service;
    changed.coordinator.policy = "not-part-of-itself".into();
    assert_eq!(policy_identity(&changed).unwrap(), expected);
}

#[test]
fn connection_discovery_fails_closed_except_for_absent_default() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("connection.json");
    assert!(
        Connection::discover("atlas", None, &path)
            .unwrap()
            .is_none()
    );
    assert!(Connection::discover("atlas", Some(&path), &path).is_err());
    symlink(temp.path().join("missing.json"), &path).unwrap();
    assert!(Connection::discover("atlas", None, &path).is_err());
    std::fs::remove_file(&path).unwrap();
    std::fs::write(&path, "malformed").unwrap();
    assert!(Connection::discover("atlas", None, &path).is_err());
    let service = service();
    let connection = Connection {
        builder: service.builder,
        policy: service.coordinator.policy,
        socket: service.coordinator.socket,
        gc_roots: service.native.gc_roots,
        preparation_dir: "/var/lib/fleetix-train/preparation".into(),
    };
    std::fs::write(&path, serde_json::to_vec(&connection).unwrap()).unwrap();
    assert_eq!(
        Connection::discover("atlas", None, &path)
            .unwrap()
            .unwrap()
            .policy,
        connection.policy
    );
    assert!(Connection::discover("murph", None, &path).is_err());
}

#[test]
fn archived_ownership_excludes_unused_siblings_and_retains_build_evidence() {
    let root = Goal {
        derivation: "root.drv".into(),
        output: "out".into(),
    };
    let headers = Goal {
        derivation: "shared.drv".into(),
        output: "dev".into(),
    };
    let sibling = Goal {
        output: "out".into(),
        ..headers.clone()
    };
    let request = Request {
        attempt: "a".into(),
        target: "target".into(),
        source: "source#target".into(),
        roots: BTreeSet::from([root.clone()]),
        activates: true,
    };
    let definition = |path: &str, dependencies| Definition {
        output_path: path.into(),
        dependencies,
        operation: Operation::Restore,
    };
    let graph = Graph::from([
        (
            root,
            definition("root-out", BTreeSet::from([headers.clone()])),
        ),
        (headers, definition("shared-dev", BTreeSet::new())),
        (sibling.clone(), definition("unused-out", BTreeSet::new())),
    ]);
    let mut archived = graph.clone();
    archived.remove(&sibling);
    assert_eq!(
        request_paths(&request, &graph),
        request_paths(&request, &archived)
    );
    assert_eq!(
        request_paths(&request, &graph),
        BTreeSet::from([
            "source".into(),
            "root.drv".into(),
            "root-out".into(),
            "shared.drv".into(),
            "shared-dev".into()
        ])
    );
}

#[test]
fn native_execution_graph_keeps_build_siblings_but_stops_at_restores() {
    let goal = |derivation: &str, output: &str| Goal {
        derivation: derivation.into(),
        output: output.into(),
    };
    let root = goal("root.drv", "out");
    let sibling = goal("root.drv", "dev");
    let cached = goal("cached.drv", "out");
    let hidden = goal("hidden.drv", "out");
    let graph: Graph = [
        (&root, Operation::Build, BTreeSet::from([cached.clone()])),
        (&sibling, Operation::Build, BTreeSet::from([cached.clone()])),
        (
            &cached,
            Operation::Restore,
            BTreeSet::from([hidden.clone()]),
        ),
        (&hidden, Operation::Build, BTreeSet::new()),
    ]
    .into_iter()
    .map(|(goal, operation, dependencies)| {
        (
            goal.clone(),
            Definition {
                output_path: format!("{}-{}", goal.derivation, goal.output),
                operation,
                dependencies,
            },
        )
    })
    .collect();
    let selected = execution_graph(&BTreeSet::from([root.clone()]), graph);
    assert_eq!(
        selected.keys().cloned().collect::<BTreeSet<_>>(),
        BTreeSet::from([root, sibling, cached.clone()])
    );
    assert!(selected[&cached].dependencies.is_empty());
}

#[test]
fn batch_path_info_accepts_both_formats_and_rejects_inexact_evidence() {
    let paths = ["a".into(), "b".into()];
    for json in [
        r#"{"a":{"narSize":42},"b":null}"#,
        r#"[{"path":"a","narHash":"sha256-test","narSize":42},{"path":"b","valid":false}]"#,
        r#"[{"path":"a","valid":true,"narSize":42},{"path":"b","valid":false}]"#,
    ] {
        assert_eq!(
            parse_path_info(json.as_bytes(), &paths).unwrap(),
            BTreeSet::from(["a".into()])
        );
    }
    for json in [
        r#"{"aa":{}}"#,
        r#"{"a":true}"#,
        r#"[{"path":"aa","valid":true}]"#,
        r#"[{"path":"a","narSize":42}]"#,
        r#"[{"path":"a"}]"#,
        "{",
    ] {
        assert!(parse_path_info(json.as_bytes(), &paths).is_err(), "{json}");
    }
}

#[test]
fn batch_validation_roots_first_skips_missing_and_falls_back_for_older_nix() {
    // The fallback checks for a canonical, existing store path before invoking Nix.
    let Some(path) = std::fs::read_dir("/nix/store")
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .find(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| {
                    name.split_once('-').is_some_and(|(hash, _)| {
                        hash.len() == 32
                            && hash
                                .bytes()
                                .all(|c| b"0123456789abcdfghijklmnpqrsvwxyz".contains(&c))
                    })
                })
        })
    else {
        return;
    };
    let temp = tempfile::tempdir().unwrap();
    let mut native = service().native;
    native.gc_roots = temp.path().join("roots");
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&native.gc_roots)
        .unwrap();
    native.nix = temp.path().join("nix");
    native.timeout = temp.path().join("timeout");
    crate::fsutil::install_executable(
        &native.timeout,
        "#!/bin/sh\n[ \"$1\" = '--signal=TERM' ] && shift\nshift 2\nexec \"$@\"\n",
    );
    let marker = temp.path().join("old-nix");
    let kill_marker = temp.path().join("kill-nix");
    let calls = temp.path().join("calls");
    let root = native
        .gc_roots
        .join("outputs")
        .join(path.file_name().unwrap());
    crate::fsutil::install_executable(
        &native.nix,
        &format!(
            r#"#!/bin/sh
for arg do last=$arg; done
[ "$last" = '{path}' ] && [ "$(readlink '{root}')" = "$last" ] || exit 2
case " $* " in
  *" --json "*)
    echo batch >> '{calls}'
    if [ -e '{kill_marker}' ]; then kill -KILL $$; fi
    [ ! -e '{marker}' ] || exit 1
    printf '%s\n' '{{"{path}":{{}}}}'
    ;;
  *) echo single >> '{calls}' ;;
esac
"#,
            path = path.display(),
            root = root.display(),
            calls = calls.display(),
            marker = marker.display(),
            kill_marker = kill_marker.display()
        ),
    );
    let goal = |output: &str| Goal {
        derivation: "demo.drv".into(),
        output: output.into(),
    };
    let definition = |path: &Path| Definition {
        output_path: path.to_str().unwrap().into(),
        operation: Operation::Restore,
        dependencies: BTreeSet::new(),
    };
    let candidates = Graph::from([
        (goal("present"), definition(&path)),
        (goal("missing"), definition(&temp.path().join("missing"))),
    ]);
    let backend = NixBackend(native);
    let expected = BTreeSet::from([goal("present")]);
    assert_eq!(backend.valid_batch(&candidates, None).unwrap(), expected);
    // A deadline with <= 5s kill-grace remaining skips Nix and leaves Restores pending.
    assert!(
        backend
            .valid_batch(
                &candidates,
                Some(std::time::Instant::now() + std::time::Duration::from_secs(5)),
            )
            .unwrap()
            .is_empty()
    );
    // SIGKILL from `timeout` (code() == None) stops bounded pre-validation without failing.
    std::fs::write(&kill_marker, "").unwrap();
    assert!(
        backend
            .valid_batch(
                &candidates,
                Some(std::time::Instant::now() + std::time::Duration::from_secs(20)),
            )
            .unwrap()
            .is_empty()
    );
    std::fs::remove_file(&kill_marker).unwrap();
    std::fs::write(&marker, "").unwrap();
    // Bounded preparation validation stops on legacy exit-1 instead of falling back per path.
    assert!(
        backend
            .valid_batch(
                &candidates,
                Some(std::time::Instant::now() + std::time::Duration::from_secs(20)),
            )
            .unwrap()
            .is_empty()
    );
    // Authoritative startup validation (deadline = None) falls back per path.
    assert_eq!(backend.valid_batch(&candidates, None).unwrap(), expected);
    assert_eq!(
        std::fs::read_to_string(calls).unwrap(),
        "batch\nbatch\nbatch\nbatch\nsingle\n"
    );
}

#[test]
fn invalid_root_identities_never_create_request_namespaces() {
    let temp = tempfile::tempdir().unwrap();
    let mut native = service().native;
    native.gc_roots = temp.path().join("roots");
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&native.gc_roots)
        .unwrap();
    let backend = NixBackend(native);
    let valid = "/nix/store/00000000000000000000000000000000-source";
    let request = Request {
        attempt: "invalid".into(),
        target: "builder".into(),
        source: valid.into(),
        roots: BTreeSet::from([Goal {
            derivation: format!("{valid}.drv"),
            output: "out".into(),
        }]),
        activates: false,
    };
    let invalid_paths: Vec<String> = [
        "00000000000000000000000000000000-source",
        "/checkout/source",
        "/nix/store/00000000000000000000000000000000-source/subpath",
        "/nix/store/../00000000000000000000000000000000-source",
        "/nix/store/00000000000000000000000000000000-.",
        "/nix/store/00000000000000000000000000000000-..",
        "/nix/store/00000000000000000000000000000000-.-bad",
        "/nix/store/00000000000000000000000000000000-..-bad",
    ]
    .into_iter()
    .map(String::from)
    .chain([format!(
        "/nix/store/00000000000000000000000000000000-{}",
        "x".repeat(212)
    )])
    .collect();
    for bad in invalid_paths {
        let mut invalid = request.clone();
        invalid.source = format!("{bad}#target");
        assert!(
            backend.validate_request(&invalid).is_err(),
            "malformed source accepted at intake: {bad}"
        );
        assert!(backend.retain(&invalid, &Graph::new()).is_err());
        assert!(
            !backend.0.gc_roots.join("requests").exists(),
            "invalid source created namespace: {bad}"
        );
        invalid = request.clone();
        invalid.roots = BTreeSet::from([Goal {
            derivation: if bad.ends_with("-.") || bad.ends_with("-..") {
                bad.clone()
            } else {
                format!("{bad}.drv")
            },
            output: "out".into(),
        }]);
        assert!(backend.retain(&invalid, &Graph::new()).is_err());
        assert!(
            !backend.0.gc_roots.join("requests").exists(),
            "invalid derivation created namespace: {bad}"
        );
        let graph = Graph::from([(
            request.roots.iter().next().unwrap().clone(),
            Definition {
                output_path: bad.clone(),
                dependencies: BTreeSet::new(),
                operation: Operation::Build,
            },
        )]);
        assert!(backend.retain(&request, &graph).is_err());
        assert!(
            !backend.0.gc_roots.join("requests").exists(),
            "invalid output created namespace: {bad}"
        );
    }
    let mut boundary = request;
    boundary.source = format!(
        "/nix/store/00000000000000000000000000000000-{}#target",
        "x".repeat(211)
    );
    backend.validate_request(&boundary).unwrap();
    boundary.source = "/nix/store/00000000000000000000000000000000-...-valid#target".into();
    backend.validate_request(&boundary).unwrap();
}

#[test]
fn malformed_native_intake_is_rejected_without_poisoning_restart() {
    use runtime::Command;
    use std::sync::atomic::Ordering;
    use std::time::{Duration, Instant};

    let temp = tempfile::tempdir().unwrap();
    let mut service = service();
    service.coordinator.socket = temp.path().join("runtime/coordinator.sock");
    service.coordinator.state_dir = temp.path().join("state");
    service.native.gc_roots = temp.path().join("roots");
    let config = service.coordinator;
    let backend = Arc::new(NixBackend(service.native));
    let client = Client {
        socket: config.socket.clone(),
        policy: config.policy.clone(),
    };
    let stop = Arc::new(AtomicBool::new(false));
    let start = || {
        let (config, backend, stop) = (config.clone(), backend.clone(), stop.clone());
        std::thread::spawn(move || runtime::serve(config, backend, stop))
    };
    let ready = |worker: &std::thread::JoinHandle<Result<(), String>>| {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && !worker.is_finished() {
            if client.call(Command::Inspect).is_ok() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        false
    };
    let worker = start();
    assert!(ready(&worker));
    let valid = "/nix/store/00000000000000000000000000000000-source";
    let mut statuses = Vec::new();
    for (index, field) in ["source", "derivation", "output", "long-source"]
        .into_iter()
        .enumerate()
    {
        let mut request = Request {
            attempt: format!("invalid-{index}"),
            target: "builder".into(),
            source: format!("{valid}#target"),
            roots: BTreeSet::from([Goal {
                derivation: format!("{valid}.drv"),
                output: "out".into(),
            }]),
            activates: false,
        };
        match field {
            "source" => request.source = "/checkout/source#target".into(),
            "derivation" => {
                request.roots = BTreeSet::from([Goal {
                    derivation: "00000000000000000000000000000000-relative.drv".into(),
                    output: "out".into(),
                }]);
            }
            "long-source" => {
                request.source = format!(
                    "/nix/store/00000000000000000000000000000000-{}#target",
                    "x".repeat(256)
                );
            }
            _ => {
                request.roots = BTreeSet::from([Goal {
                    derivation: format!("{valid}.drv"),
                    output: "bad/name".into(),
                }]);
            }
        }
        let attempt = request.attempt.clone();
        let command = if index == 1 {
            Command::Submit(request)
        } else {
            Command::Register(request)
        };
        assert!(client.call(command).is_err());
        statuses.push(client.call(Command::Status(attempt)));
    }
    stop.store(true, Ordering::Relaxed);
    worker.join().unwrap().unwrap();
    stop.store(false, Ordering::Relaxed);
    let worker = start();
    let restarted = ready(&worker);
    stop.store(true, Ordering::Relaxed);
    let restart_result = worker.join().unwrap();
    assert!(
        restarted,
        "malformed intake blocked coordinator restart: {restart_result:?}"
    );
    restart_result.unwrap();
    assert!(
        statuses
            .into_iter()
            .all(|status| status.is_err_and(|error| error.contains("unknown")))
    );
    assert!(!backend.0.gc_roots.exists());
    let journal: serde_json::Value =
        serde_json::from_slice(&std::fs::read(config.state_dir.join("train.json")).unwrap())
            .unwrap();
    assert!(journal["requests"].as_object().unwrap().is_empty());
}

#[test]
fn root_release_is_request_scoped_retryable_and_rejects_foreign_entries() {
    let temp = tempfile::tempdir().unwrap();
    let mut native = service().native;
    native.gc_roots = temp.path().join("roots");
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&native.gc_roots)
        .unwrap();
    let backend = NixBackend(native);
    let shared = "/nix/store/00000000000000000000000000000000-shared";
    let request = |attempt: &str| Request {
        attempt: attempt.into(),
        target: "builder".into(),
        source: shared.into(),
        roots: BTreeSet::new(),
        activates: false,
    };
    let a = request("a");
    let b = request("b");
    let root_a = backend.request_native(&a, true).unwrap().gc_roots;
    let root_b = backend.request_native(&b, true).unwrap().gc_roots;
    for directory in [&root_a, &root_b] {
        symlink(
            shared,
            directory.join(Path::new(shared).file_name().unwrap()),
        )
        .unwrap();
    }
    backend.release(&a, &Graph::new()).unwrap();
    backend.release(&a, &Graph::new()).unwrap();
    assert!(!root_a.exists());
    assert_eq!(
        std::fs::read_link(root_b.join(Path::new(shared).file_name().unwrap())).unwrap(),
        Path::new(shared)
    );
    let foreign = "/nix/store/11111111111111111111111111111111-foreign";
    let link = root_b.join(Path::new(foreign).file_name().unwrap());
    symlink(foreign, &link).unwrap();
    assert!(backend.release(&b, &Graph::new()).is_err());
    assert_eq!(std::fs::read_link(&link).unwrap(), Path::new(foreign));
    std::fs::remove_file(link).unwrap();
    std::fs::write(root_b.join("unexpected"), "foreign data").unwrap();
    assert!(backend.release(&b, &Graph::new()).is_err());
    assert!(root_b.join("unexpected").exists());
}

#[test]
fn requests_root_only_their_identity_and_prune_drops_unowned_roots() {
    let temp = tempfile::tempdir().unwrap();
    let mut native = service().native;
    native.gc_roots = temp.path().join("roots");
    let private = |path: &Path| {
        std::fs::DirBuilder::new()
            .mode(0o700)
            .recursive(true)
            .create(path)
            .unwrap();
    };
    private(&native.gc_roots);
    let backend = NixBackend(native.clone());
    let store = |name: &str| format!("/nix/store/{}-{name}", "0".repeat(32));
    let base = |path: &str| Path::new(path).file_name().unwrap().to_owned();
    let goal = |name: &str| Goal {
        derivation: store(&format!("{name}.drv")),
        output: "out".into(),
    };
    let request = Request {
        attempt: "a".into(),
        target: "builder".into(),
        source: format!("{}#target", store("source")),
        roots: BTreeSet::from([goal("root")]),
        activates: false,
    };
    let definition = |name: &str, dependencies| Definition {
        output_path: store(name),
        dependencies,
        operation: Operation::Build,
    };
    let graph = Graph::from([
        (
            goal("root"),
            definition("root", BTreeSet::from([goal("dep")])),
        ),
        (goal("dep"), definition("dep", BTreeSet::new())),
    ]);
    // Identity only: intermediate derivations live in the root derivation's
    // closure, and outputs are rooted in the shared namespace once they exist.
    let identity = BTreeSet::from([store("source"), store("root.drv")]);
    assert_eq!(request_paths(&request, &Graph::new()), identity);

    let names = |directory: &Path| -> BTreeSet<std::ffi::OsString> {
        std::fs::read_dir(directory)
            .map(|entries| entries.map(|entry| entry.unwrap().file_name()).collect())
            .unwrap_or_default()
    };
    let request_dir = backend.request_native(&request, true).unwrap().gc_roots;
    let abandoned = native.gc_roots.join("requests").join(digest("gone"));
    let outputs = native.gc_roots.join("outputs");
    private(&abandoned);
    private(&outputs);
    // An older train's per-path request roots, an abandoned request and a
    // stale shared output root beside live ones.
    for path in identity.iter().chain([&store("dep.drv"), &store("dep")]) {
        symlink(path, request_dir.join(base(path))).unwrap();
    }
    symlink(store("gone"), abandoned.join(base(&store("gone")))).unwrap();
    for name in ["root", "dep", "stale"] {
        symlink(store(name), outputs.join(base(&store(name)))).unwrap();
    }
    std::fs::write(outputs.join("foreign"), "kept for inspection").unwrap();

    let mut train = Train::new("policy".into(), 300);
    train.register(request.clone(), true).unwrap();
    train.submit(request.clone(), graph, 0).unwrap();
    backend.prune(&train).unwrap();
    assert_eq!(
        names(&request_dir),
        identity.iter().map(|path| base(path)).collect()
    );
    assert!(!abandoned.exists());
    assert_eq!(
        names(&outputs),
        BTreeSet::from([base(&store("root")), base(&store("dep")), "foreign".into()])
    );

    // Release drops the request; the next prune drops the outputs it owned.
    backend.release(&request, &Graph::new()).unwrap();
    assert!(!request_dir.exists());
    backend.prune(&Train::new("policy".into(), 300)).unwrap();
    assert_eq!(names(&outputs), BTreeSet::from(["foreign".into()]));
}

#[test]
fn prune_roots_live_outputs_that_appeared_without_a_validity_check() {
    // Any real store entry stands in for an output another request fetched.
    let Some(existing) = std::fs::read_dir("/nix/store")
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path().to_string_lossy().into_owned())
        .find(|path| {
            let probe = Request {
                attempt: "probe".into(),
                target: "builder".into(),
                source: path.clone(),
                roots: BTreeSet::new(),
                activates: false,
            };
            validated_request_paths(&probe, &Graph::new()).is_ok()
        })
    else {
        return;
    };
    let temp = tempfile::tempdir().unwrap();
    let mut native = service().native;
    native.gc_roots = temp.path().join("roots");
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&native.gc_roots)
        .unwrap();
    let backend = NixBackend(native.clone());
    let goal = Goal {
        derivation: format!("/nix/store/{}-held.drv", "0".repeat(32)),
        output: "out".into(),
    };
    let request = Request {
        attempt: "held".into(),
        target: "builder".into(),
        source: format!("/nix/store/{}-source", "0".repeat(32)),
        roots: BTreeSet::from([goal.clone()]),
        activates: false,
    };
    let mut train = Train::new("policy".into(), 300);
    train.register(request.clone(), false).unwrap();
    let definition = Definition {
        output_path: existing.clone(),
        dependencies: BTreeSet::new(),
        operation: Operation::Build,
    };
    train
        .submit(request, Graph::from([(goal, definition)]), 0)
        .unwrap();
    backend.prune(&train).unwrap();
    // Twice: concurrent or repeated writers of one shared root must agree.
    backend.prune(&train).unwrap();
    let root = native
        .gc_roots
        .join("outputs")
        .join(Path::new(&existing).file_name().unwrap());
    assert_eq!(std::fs::read_link(root).unwrap(), Path::new(&existing));
}
