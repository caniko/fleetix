#![cfg(all(unix, feature = "build-train-runtime"))]
use fleetix::build_train::{runtime::*, *};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{
    Arc, Condvar, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};

fn goal(name: &str) -> Goal {
    Goal {
        derivation: name.into(),
        output: "out".into(),
    }
}
fn request(id: &str, target: &str) -> Request {
    Request {
        attempt: id.into(),
        target: target.into(),
        source: format!("frozen-{id}"),
        roots: BTreeSet::from([goal(target)]),
        activates: true,
    }
}

#[derive(Default)]
struct TestBackend {
    valid: Mutex<BTreeSet<Goal>>,
    started: Mutex<Vec<String>>,
    released: Mutex<bool>,
    gate: Condvar,
    block_plan: AtomicBool,
    plan_entered: AtomicBool,
    plan_released: Mutex<bool>,
    plan_gate: Condvar,
    release_fails: AtomicBool,
    fail_after_materialize: AtomicBool,
    fail_before_materialize: AtomicBool,
    released_requests: Mutex<Vec<String>>,
    retained: Mutex<BTreeMap<String, BTreeSet<Goal>>>,
    retain_fails: AtomicBool,
    block_retain: AtomicBool,
    retain_entered: AtomicBool,
    retain_released: Mutex<bool>,
    retain_gate: Condvar,
    initial_retains: Mutex<Vec<String>>,
    initial_retain_fails: AtomicBool,
    pruned: Mutex<Vec<BTreeSet<String>>>,
    reserved: Mutex<Vec<BTreeSet<Goal>>>,
    validated_batches: Mutex<Vec<BTreeSet<Goal>>>,
    observe_wal: Mutex<Option<std::path::PathBuf>>,
    first_receipt_batches: Mutex<Vec<serde_json::Value>>,
}
impl Backend for TestBackend {
    fn plan(&self, request: &Request) -> Result<Graph, String> {
        if request.target == "murph" && self.block_plan.load(Ordering::Relaxed) {
            self.plan_entered.store(true, Ordering::Relaxed);
            let mut released = self.plan_released.lock().unwrap();
            while !*released {
                released = self.plan_gate.wait(released).unwrap();
            }
        }
        if request.target.starts_with("multi") {
            let operation = if request.target == "multi-restore" {
                Operation::Restore
            } else {
                Operation::Build
            };
            let mut dev = goal("multi");
            dev.output = "dev".into();
            return Ok([goal("multi"), dev]
                .into_iter()
                .map(|goal| {
                    let path = format!("/store/multi-{}", goal.output);
                    (
                        goal,
                        Definition {
                            output_path: path,
                            dependencies: BTreeSet::new(),
                            operation,
                        },
                    )
                })
                .collect());
        }
        if request.target == "large" {
            return Ok(BTreeMap::from([(
                goal("large"),
                Definition {
                    output_path: format!("/store/{}", "x".repeat(800_000)),
                    dependencies: BTreeSet::new(),
                    operation: Operation::Build,
                },
            )]));
        }
        if request.target == "oversized-output" {
            return Ok(BTreeMap::from([(
                goal("oversized-output"),
                Definition {
                    output_path: format!("/store/{}", "x".repeat(1_100_000)),
                    dependencies: BTreeSet::new(),
                    operation: Operation::Build,
                },
            )]));
        }
        if request.target == "many-roots" {
            return Ok(request
                .roots
                .iter()
                .cloned()
                .map(|goal| {
                    let path = goal.derivation.trim_end_matches(".drv").to_owned();
                    (
                        goal,
                        Definition {
                            output_path: path,
                            dependencies: BTreeSet::new(),
                            operation: Operation::Build,
                        },
                    )
                })
                .collect());
        }
        if request.target == "verbose-failure" {
            return Err(format!("backend diagnostic: {}", "é".repeat(600_000)));
        }
        let entries: Vec<(&str, Vec<&str>)> = match request.target.as_str() {
            "atlas" => vec![
                ("atlas", vec!["busy", "exclusive", "shared"]),
                ("busy", vec![]),
                ("exclusive", vec![]),
                ("shared", vec![]),
            ],
            "murph" => vec![("murph", vec!["shared"]), ("shared", vec![])],
            "batch-restore" => vec![
                ("batch-restore", vec!["cached", "missing"]),
                ("cached", vec![]),
                ("missing", vec![]),
            ],
            "build-missing" => vec![("build-missing", vec!["missing"]), ("missing", vec![])],
            _ => return Err("unsupported test target".into()),
        };
        Ok(entries
            .into_iter()
            .map(|(name, deps)| {
                (
                    goal(name),
                    Definition {
                        output_path: format!("/store/{name}"),
                        dependencies: deps.into_iter().map(goal).collect(),
                        operation: if name == "cached"
                            || (name == "missing" && request.target != "build-missing")
                        {
                            Operation::Restore
                        } else {
                            Operation::Build
                        },
                    },
                )
            })
            .collect())
    }
    fn retain(&self, request: &Request, graph: &Graph) -> Result<(), String> {
        if graph.is_empty() {
            self.initial_retains
                .lock()
                .unwrap()
                .push(request.attempt.clone());
            if self.initial_retain_fails.load(Ordering::Relaxed) {
                return Err("injected initial retention failure".into());
            }
        }
        let mut owned = self.retained.lock().unwrap();
        let paths = owned.entry(request.attempt.clone()).or_default();
        let mut todo: Vec<_> = request.roots.iter().cloned().collect();
        while let Some(goal) = todo.pop() {
            if let Some(definition) = graph.get(&goal) {
                if paths.insert(goal) {
                    todo.extend(definition.dependencies.iter().cloned());
                }
            }
        }
        drop(owned);
        if !graph.is_empty() && self.block_retain.load(Ordering::Relaxed) {
            self.retain_entered.store(true, Ordering::Relaxed);
            let mut released = self.retain_released.lock().unwrap();
            while !*released {
                released = self.retain_gate.wait(released).unwrap();
            }
        }
        if !graph.is_empty() && self.retain_fails.load(Ordering::Relaxed) {
            return Err("injected partial retention failure".into());
        }
        Ok(())
    }
    fn valid(&self, goal: &Goal, _: &Definition) -> Result<bool, String> {
        Ok(self.valid.lock().unwrap().contains(goal))
    }
    fn valid_batch(
        &self,
        candidates: &Graph,
        deadline: Option<Instant>,
    ) -> Result<BTreeSet<Goal>, String> {
        if deadline.is_some_and(|limit| Instant::now() >= limit) {
            return Ok(BTreeSet::new());
        }
        let goals: BTreeSet<_> = candidates.keys().cloned().collect();
        let valid = goals
            .intersection(&self.valid.lock().unwrap())
            .cloned()
            .collect();
        self.validated_batches.lock().unwrap().push(goals);
        Ok(valid)
    }
    fn reserve(&self, outputs: &Graph) -> Result<(), String> {
        if let Some(path) = &*self.observe_wal.lock().unwrap() {
            let wal = std::fs::read_to_string(path).unwrap();
            self.first_receipt_batches
                .lock()
                .unwrap()
                .push(serde_json::from_str(wal.lines().next().unwrap()).unwrap());
        }
        self.reserved
            .lock()
            .unwrap()
            .push(outputs.keys().cloned().collect());
        Ok(())
    }
    fn realise(&self, dispatch: &Dispatch) -> Result<(), String> {
        self.started
            .lock()
            .unwrap()
            .push(dispatch.goal.derivation.clone());
        if dispatch.goal == goal("busy") {
            let mut released = self.released.lock().unwrap();
            while !*released {
                released = self.gate.wait(released).unwrap();
            }
        }
        if self.fail_before_materialize.load(Ordering::Relaxed) {
            return Err("backend failure before materialization".into());
        }
        self.valid.lock().unwrap().insert(dispatch.goal.clone());
        if dispatch.goal.derivation == "multi" {
            let mut other = dispatch.goal.clone();
            other.output = if other.output == "out" { "dev" } else { "out" }.into();
            self.valid.lock().unwrap().insert(other);
        }
        if self.fail_after_materialize.load(Ordering::Relaxed) {
            return Err("backend failure with materialized output".into());
        }
        Ok(())
    }
    fn release(&self, request: &Request, graph: &Graph) -> Result<(), String> {
        let mut owned = self.retained.lock().unwrap();
        if owned
            .get(&request.attempt)
            .is_some_and(|paths| paths.iter().any(|goal| !graph.contains_key(goal)))
        {
            return Err("retained graph evidence missing".into());
        }
        if self.release_fails.load(Ordering::Relaxed) {
            return Err("injected root release failure".into());
        }
        self.released_requests
            .lock()
            .unwrap()
            .push(request.attempt.clone());
        owned.remove(&request.attempt);
        Ok(())
    }
    fn prune(&self, train: &Train) -> Result<(), String> {
        self.pruned
            .lock()
            .unwrap()
            .push(train.requests.keys().cloned().collect());
        Ok(())
    }
}

fn eventually(mut predicate: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !predicate() {
        assert!(
            Instant::now() < deadline,
            "coordinator did not reach expected state"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

struct Server {
    config: Config,
    stop: Arc<AtomicBool>,
    worker: Option<std::thread::JoinHandle<Result<(), String>>>,
    backend: Arc<TestBackend>,
    temp: tempfile::TempDir,
}
impl Server {
    fn start() -> Self {
        Self::with_limit(8)
    }
    fn with_limit(queue_limit: usize) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let config = Config {
            socket: temp.path().join("runtime/coordinator.sock"),
            state_dir: temp.path().join("state"),
            policy: "exact-policy".into(),
            workers: 1,
            queue_limit,
            aging_seconds: 60,
            planning_workers: 1,
            planning_timeout_seconds: 10,
            fence_seconds: 3600,
            healing: HealingConfig::default(),
        };
        let backend = Arc::new(TestBackend::default());
        let mut server = Self {
            config,
            stop: Arc::new(AtomicBool::new(false)),
            worker: None,
            backend,
            temp,
        };
        server.restart();
        server
    }
    fn client(&self) -> Client {
        Client {
            socket: self.config.socket.clone(),
            policy: self.config.policy.clone(),
        }
    }
    fn restart(&mut self) {
        self.stop.store(false, Ordering::Relaxed);
        let config = self.config.clone();
        let backend = self.backend.clone();
        let stop = self.stop.clone();
        self.worker = Some(std::thread::spawn(move || serve(config, backend, stop)));
        eventually(|| self.client().call(Command::Inspect).is_ok());
    }
    fn shutdown(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        *self.backend.released.lock().unwrap() = true;
        self.backend.gate.notify_all();
        *self.backend.plan_released.lock().unwrap() = true;
        self.backend.plan_gate.notify_all();
        *self.backend.retain_released.lock().unwrap() = true;
        self.backend.retain_gate.notify_all();
        self.worker.take().unwrap().join().unwrap().unwrap();
    }
}

fn responsive(client: &Client, command: Command) -> Reply {
    let (tx, rx) = std::sync::mpsc::channel();
    let client = client.clone();
    std::thread::spawn(move || {
        let _ = tx.send(client.call(command));
    });
    rx.recv_timeout(Duration::from_secs(1))
        .expect("control plane blocked behind graph preparation")
        .unwrap()
}

#[test]
fn invalid_or_unjournaled_intake_never_creates_preparation_roots() {
    let server = Server::start();
    let client = server.client();
    let mut invalid = request("invalid", "murph");
    invalid.target.clear();
    assert!(
        client
            .call(Command::Register(invalid))
            .unwrap_err()
            .contains("nonempty")
    );
    assert!(server.backend.initial_retains.lock().unwrap().is_empty());

    let path = server.config.state_dir.join("train.json");
    let saved = server.config.state_dir.join("train.saved");
    std::fs::rename(&path, &saved).unwrap();
    std::fs::create_dir(&path).unwrap();
    let result = client.call(Command::Register(request("unsaved", "murph")));
    std::fs::remove_dir(&path).unwrap();
    std::fs::rename(&saved, &path).unwrap();
    assert!(result.is_err());
    assert!(server.backend.initial_retains.lock().unwrap().is_empty());
    assert!(
        client
            .call(Command::Status("unsaved".into()))
            .unwrap_err()
            .contains("unknown")
    );
}

#[test]
fn partial_initial_retention_failure_keeps_retirable_intake_after_restart() {
    let mut server = Server::start();
    let client = server.client();
    server
        .backend
        .initial_retain_fails
        .store(true, Ordering::Relaxed);
    assert!(
        client
            .call(Command::Register(request("m", "murph")))
            .unwrap_err()
            .contains("initial retention")
    );
    assert!(matches!(
        client.call(Command::Status("m".into())).unwrap().outcome,
        Some(Outcome::Failed(_))
    ));
    server.shutdown();
    server
        .backend
        .initial_retain_fails
        .store(false, Ordering::Relaxed);
    server.restart();
    // Startup prunes against the journal, and so does every retirement.
    let last_pruned = || server.backend.pruned.lock().unwrap().last().cloned();
    assert_eq!(last_pruned(), Some(BTreeSet::from(["m".into()])));
    client.call(Command::Retire("m".into())).unwrap();
    assert_eq!(*server.backend.released_requests.lock().unwrap(), ["m"]);
    assert_eq!(last_pruned(), Some(BTreeSet::new()));
    assert!(server.backend.started.lock().unwrap().is_empty());
}

#[test]
fn oversized_root_evidence_fails_before_admission_and_keeps_status_available() {
    let server = Server::start();
    let client = server.client();
    let error = client
        .call(Command::Register(request("oversized", "oversized-output")))
        .unwrap_err();
    assert!(
        error.contains("root output evidence exceeds protocol limit"),
        "{error}"
    );
    let status = responsive(&client, Command::Status("oversized".into()));
    assert!(matches!(status.outcome, Some(Outcome::Failed(_))));
    assert!(status.outputs.is_empty());
    assert!(server.backend.started.lock().unwrap().is_empty());
    responsive(&client, Command::Inspect);
}

#[test]
fn accepted_multi_root_frame_cannot_create_an_undeliverable_reply() {
    let server = Server::start();
    let client = server.client();
    let mut request = request("many", "many-roots");
    request.roots = (0..10_000)
        .map(|i| {
            goal(&format!(
                "/nix/store/00000000000000000000000000000000-package-{i:05}.drv"
            ))
        })
        .collect();
    let envelope = serde_json::json!({
        "version": VERSION, "policy": client.policy, "command": Command::Register(request.clone())
    });
    assert!(serde_json::to_vec(&envelope).unwrap().len() + 1 < 1024 * 1024);
    let error = client.call(Command::Register(request)).unwrap_err();
    assert!(
        error.contains("root output evidence exceeds protocol limit"),
        "{error}"
    );
    let status = responsive(&client, Command::Status("many".into()));
    assert!(matches!(status.outcome, Some(Outcome::Failed(_))));
    assert!(status.outputs.is_empty());
    assert!(server.backend.started.lock().unwrap().is_empty());
}

#[test]
fn oversized_failure_details_are_bounded_without_losing_terminal_status() {
    let server = Server::start();
    let client = server.client();
    let error = client
        .call(Command::Register(request("verbose", "verbose-failure")))
        .unwrap_err();
    assert!(error.starts_with("backend diagnostic:"), "{error}");
    assert!(error.contains("truncated"));
    assert!(error.len() < 8192);
    let status = responsive(&client, Command::Status("verbose".into()));
    let Some(Outcome::Failed(detail)) = status.outcome else {
        panic!("missing terminal failure");
    };
    assert!(detail.starts_with("backend diagnostic:"));
    assert!(detail.contains("truncated"));
    assert!(detail.len() < 8192);
    let state: Train =
        serde_json::from_slice(&std::fs::read(server.config.state_dir.join("train.json")).unwrap())
            .unwrap();
    assert!(
        state.requests["verbose"]
            .preparation_error
            .as_ref()
            .unwrap()
            .len()
            > 1024 * 1024
    );
    responsive(&client, Command::Inspect);
}

#[test]
fn detached_registration_waiters_release_connection_and_reattachment_capacity() {
    let mut server = Server::with_limit(8);
    server.shutdown();
    server.config.planning_timeout_seconds = 60;
    server.backend.block_plan.store(true, Ordering::Relaxed);
    *server.backend.plan_released.lock().unwrap() = false;
    server.restart();
    let client = server.client();
    let stop = AtomicBool::new(false);
    // Fill both the eight-per-attempt waiter budget and the global 64-socket
    // budget with detached clients while the first planner remains blocked.
    for attempt in 0..8 {
        let request = request(&format!("detached-{attempt}"), "murph");
        for _ in 0..8 {
            let error = client
                .register_for(request.clone(), Duration::from_millis(60), &stop)
                .unwrap_err();
            assert!(
                error.contains("deadline"),
                "unexpected registration error: {error}"
            );
        }
    }
    responsive(&client, Command::Inspect);
    for attempt in 0..8 {
        assert_eq!(
            responsive(&client, Command::Status(format!("detached-{attempt}"))).outcome,
            Some(Outcome::Pending)
        );
    }
    let error = client
        .register_for(
            request("detached-0", "murph"),
            Duration::from_millis(60),
            &stop,
        )
        .unwrap_err();
    assert!(
        error.contains("deadline"),
        "reattachment slots were not freed: {error}"
    );
    responsive(&client, Command::Cancel("detached-7".into()));
    assert_eq!(
        responsive(&client, Command::Status("detached-7".into())).outcome,
        Some(Outcome::Cancelled)
    );
    responsive(&client, Command::Retry("detached-7".into()));
    assert_eq!(
        responsive(&client, Command::Status("detached-7".into())).outcome,
        Some(Outcome::Pending)
    );
    assert!(server.backend.started.lock().unwrap().is_empty());
}

#[test]
fn unread_reply_does_not_block_other_control_clients() {
    use std::io::Write;
    use std::os::unix::net::UnixStream;

    let mut server = Server::start();
    let client = server.client();
    client
        .call(Command::Submit(request("large", "large")))
        .unwrap();
    client.wait("large", &AtomicBool::new(false)).unwrap();
    let mut unread = UnixStream::connect(&server.config.socket).unwrap();
    let mut raw = serde_json::to_vec(&serde_json::json!({
        "version": VERSION, "policy": client.policy, "command": Command::Status("large".into())
    }))
    .unwrap();
    raw.push(b'\n');
    unread.write_all(&raw).unwrap();
    std::thread::sleep(Duration::from_millis(400));
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(client.call(Command::Inspect));
    });
    let result = rx.recv_timeout(Duration::from_secs(1));
    drop(unread);
    server.shutdown();
    assert!(
        result.is_ok(),
        "control plane blocked behind unread reply: {result:?}"
    );
    result.unwrap().unwrap();
}

#[test]
fn oversized_legacy_fence_returns_a_diagnostic_and_survives_restart() {
    let mut server = Server::start();
    server.shutdown();
    let mut state = Train::new(server.config.policy.clone(), server.config.aging_seconds);
    // Version 2 previously accepted this identity within a one-MiB request.
    // Its fence repeats the identity, so the retained reply no longer fits.
    let mut legacy = request("legacy", "atlas");
    legacy.attempt = "x".repeat(600_000);
    state.register(legacy.clone(), false).unwrap();
    let token = state.fence(&legacy.attempt, unix_now(), 3600).unwrap();
    std::fs::write(
        server.config.state_dir.join("train.json"),
        serde_json::to_vec(&state).unwrap(),
    )
    .unwrap();
    server.stop.store(false, Ordering::Relaxed);
    let config = server.config.clone();
    let backend = server.backend.clone();
    let stop = server.stop.clone();
    let worker = std::thread::spawn(move || serve(config, backend, stop));
    eventually(|| server.config.socket.exists());
    let first = server.client().call(Command::Inspect);
    let second = server.client().call(Command::Inspect);
    server.stop.store(true, Ordering::Relaxed);
    let exit = worker.join().unwrap();
    for response in [first, second] {
        let error = response.unwrap_err();
        assert!(
            error.contains("coordinator reply exceeds protocol limit"),
            "{error}"
        );
        assert!(error.contains("journal"), "{error}");
    }
    exit.unwrap();
    let retained: Train =
        serde_json::from_slice(&std::fs::read(server.config.state_dir.join("train.json")).unwrap())
            .unwrap();
    assert_eq!(retained.fence.unwrap().token, token);
    assert!(server.backend.started.lock().unwrap().is_empty());
}

#[test]
fn partial_request_does_not_block_status_cancellation_fences_or_worker_completion() {
    use std::io::Write;
    use std::os::unix::net::UnixStream;

    let mut server = Server::start();
    let client = server.client();
    client.call(Command::Submit(request("a", "atlas"))).unwrap();
    eventually(|| server.backend.started.lock().unwrap().as_slice() == ["busy"]);
    client
        .call(Command::Register(request("m", "murph")))
        .unwrap();
    let mut partial = UnixStream::connect(&server.config.socket).unwrap();
    partial.write_all(b"{").unwrap();
    std::thread::sleep(Duration::from_millis(100));
    let (tx, rx) = std::sync::mpsc::channel();
    let inspecting = client.clone();
    std::thread::spawn(move || {
        let _ = tx.send(inspecting.call(Command::Status("a".into())));
    });
    let status = rx.recv_timeout(Duration::from_secs(1));
    if status.is_err() {
        drop(partial);
        server.shutdown();
        panic!("status blocked behind a partial request: {status:?}");
    }
    assert_eq!(status.unwrap().unwrap().outcome, Some(Outcome::Pending));
    assert_eq!(
        responsive(&client, Command::Cancel("m".into())).outcome,
        Some(Outcome::Cancelled)
    );
    let fence = responsive(&client, Command::Fence("a".into()))
        .fence
        .unwrap();
    *server.backend.released.lock().unwrap() = true;
    server.backend.gate.notify_all();
    eventually(|| responsive(&client, Command::Inspect).running == 0);
    responsive(&client, Command::ReleaseFence(fence.token));
    drop(partial);
    server.shutdown();
}

#[test]
fn trickling_request_has_one_absolute_delivery_deadline() {
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream;

    let mut server = Server::start();
    let mut stream = UnixStream::connect(&server.config.socket).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(7)))
        .unwrap();
    let mut sending = stream.try_clone().unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let stopping = stop.clone();
    let writer = std::thread::spawn(move || {
        while !stopping.load(Ordering::Relaxed) && sending.write_all(b" ").is_ok() {
            std::thread::sleep(Duration::from_millis(100));
        }
    });
    let started = Instant::now();
    let result = stream.read(&mut [0u8; 1]);
    let elapsed = started.elapsed();
    stop.store(true, Ordering::Relaxed);
    writer.join().unwrap();
    drop(stream);
    server.shutdown();
    // Closing with unread bytes may deliver ECONNRESET rather than clean EOF.
    // Either proves expiry; a timeout or a protocol response does not.
    let closed = match &result {
        Ok(0) => true,
        Err(error) => error.kind() == std::io::ErrorKind::ConnectionReset,
        _ => false,
    };
    assert!(closed, "trickling request was never expired: {result:?}");
    assert!(
        elapsed < Duration::from_secs(6),
        "delivery deadline reset: {elapsed:?}"
    );
}

#[test]
fn blocked_planning_does_not_block_completion_status_cancellation_or_fences() {
    let server = Server::start();
    let client = server.client();
    client.call(Command::Submit(request("a", "atlas"))).unwrap();
    eventually(|| server.backend.started.lock().unwrap().as_slice() == ["busy"]);
    server.backend.block_plan.store(true, Ordering::Relaxed);
    let joining = client.clone();
    let registration =
        std::thread::spawn(move || joining.call(Command::Register(request("m", "murph"))));
    eventually(|| server.backend.plan_entered.load(Ordering::Relaxed));
    assert_eq!(
        responsive(&client, Command::Status("m".into())).outcome,
        Some(Outcome::Pending)
    );
    assert_eq!(
        responsive(&client, Command::Cancel("m".into())).outcome,
        Some(Outcome::Cancelled)
    );
    let fence = responsive(&client, Command::Fence("a".into()))
        .fence
        .unwrap();
    *server.backend.released.lock().unwrap() = true;
    server.backend.gate.notify_all();
    eventually(|| responsive(&client, Command::Inspect).running == 0);
    responsive(&client, Command::ReleaseFence(fence.token));
    *server.backend.plan_released.lock().unwrap() = true;
    server.backend.plan_gate.notify_all();
    assert_eq!(
        registration.join().unwrap().unwrap().outcome,
        Some(Outcome::Cancelled)
    );
    assert!(
        !server
            .backend
            .started
            .lock()
            .unwrap()
            .iter()
            .any(|target| target == "murph")
    );
}

#[test]
fn terminal_history_does_not_exhaust_active_request_capacity() {
    let server = Server::with_limit(1);
    let client = server.client();
    client
        .call(Command::Submit(request("first", "murph")))
        .unwrap();
    eventually(|| {
        client
            .call(Command::Status("first".into()))
            .unwrap()
            .outcome
            == Some(Outcome::Ready)
    });
    client
        .call(Command::Submit(request("second", "murph")))
        .unwrap();
    eventually(|| {
        client
            .call(Command::Status("second".into()))
            .unwrap()
            .outcome
            == Some(Outcome::Ready)
    });
    assert_eq!(
        client
            .call(Command::Status("first".into()))
            .unwrap()
            .outcome,
        Some(Outcome::Ready)
    );
}

#[test]
fn shared_failure_retry_preserves_capacity_and_other_outcomes_after_restart() {
    let mut server = Server::with_limit(1);
    server.shutdown();
    let state_path = server.config.state_dir.join("train.json");
    let mut state: Train =
        serde_json::from_reader(std::fs::File::open(&state_path).unwrap()).unwrap();
    for attempt in ["first", "second"] {
        let request = request(attempt, "murph");
        let graph = server.backend.plan(&request).unwrap();
        state.submit(request, graph, 0).unwrap();
    }
    let work = state.dispatch(0).unwrap().unwrap();
    state.finish(&work, Err("shared compiler failure".into()));
    let first_failure = state.outcome("first").unwrap();
    assert!(matches!(first_failure, Outcome::Failed(_)));
    std::fs::write(&state_path, serde_json::to_vec(&state).unwrap()).unwrap();
    server.restart();
    let client = server.client();

    client.call(Command::Retry("second".into())).unwrap();
    assert_eq!(
        client
            .call(Command::Status("first".into()))
            .unwrap()
            .outcome,
        Some(first_failure.clone())
    );
    assert_eq!(
        client
            .call(Command::Status("second".into()))
            .unwrap()
            .outcome,
        Some(Outcome::Pending)
    );
    assert!(server.backend.started.lock().unwrap().is_empty());
    assert!(
        client
            .call(Command::Register(request("third", "atlas")))
            .unwrap_err()
            .contains("request limit")
    );

    server.shutdown();
    server.restart();
    assert_eq!(
        client
            .call(Command::Status("first".into()))
            .unwrap()
            .outcome,
        Some(first_failure.clone())
    );
    assert!(server.backend.started.lock().unwrap().is_empty());
    client.call(Command::Admit("second".into())).unwrap();
    eventually(|| {
        client
            .call(Command::Status("second".into()))
            .unwrap()
            .outcome
            == Some(Outcome::Ready)
    });
    assert_eq!(
        client
            .call(Command::Status("first".into()))
            .unwrap()
            .outcome,
        Some(first_failure.clone())
    );

    server.shutdown();
    server.restart();
    assert_eq!(
        client
            .call(Command::Status("first".into()))
            .unwrap()
            .outcome,
        Some(first_failure)
    );
    client.call(Command::Retry("first".into())).unwrap();
    assert_eq!(
        client
            .call(Command::Status("first".into()))
            .unwrap()
            .outcome,
        Some(Outcome::Ready)
    );
    assert!(
        client
            .call(Command::AuthorizeActivation("first".into()))
            .unwrap_err()
            .contains("admission")
    );
}

#[test]
fn retirement_archives_before_root_release_and_retries_after_restart() {
    let mut server = Server::start();
    let client = server.client();
    client
        .call(Command::Submit(request("old", "murph")))
        .unwrap();
    eventually(|| {
        client.call(Command::Status("old".into())).unwrap().outcome == Some(Outcome::Ready)
    });
    client
        .call(Command::Submit(request("new", "murph")))
        .unwrap();
    eventually(|| {
        client.call(Command::Status("new".into())).unwrap().outcome == Some(Outcome::Ready)
    });
    server.backend.release_fails.store(true, Ordering::Relaxed);
    assert!(
        client
            .call(Command::Retire("new".into()))
            .unwrap_err()
            .contains("root release")
    );
    let state: Train = serde_json::from_reader(
        std::fs::File::open(server.config.state_dir.join("train.json")).unwrap(),
    )
    .unwrap();
    assert!(!state.requests.contains_key("new"));
    assert!(state.requests.contains_key("old"));
    assert!(server.backend.released_requests.lock().unwrap().is_empty());
    server.shutdown();
    server.restart();
    assert_eq!(
        client.call(Command::Status("new".into())).unwrap().outcome,
        Some(Outcome::Ready)
    );
    assert!(
        client
            .call(Command::AuthorizeActivation("old".into()))
            .unwrap_err()
            .contains("superseded")
    );
    assert!(
        client
            .call(Command::Submit(request("new", "murph")))
            .unwrap_err()
            .contains("retired")
    );
    server.backend.release_fails.store(false, Ordering::Relaxed);
    client.call(Command::Retire("new".into())).unwrap();
    client.call(Command::Retire("new".into())).unwrap();
    assert_eq!(*server.backend.released_requests.lock().unwrap(), ["new"]);
    assert_eq!(
        client.call(Command::Status("old".into())).unwrap().outcome,
        Some(Outcome::Ready)
    );
}

#[test]
#[cfg(target_os = "linux")]
fn graceful_stop_releases_leases_even_with_inherited_file_descriptions() {
    use std::os::fd::{AsRawFd, FromRawFd};
    let mut server = Server::start();
    // A concurrent fork inherits the open file description until exec, even
    // with CLOEXEC set. Duplicate those exact descriptions deterministically.
    let locks = [
        server.config.state_dir.join("coordinator.lock"),
        server.config.socket.with_extension("lock"),
    ];
    let descriptors: Vec<i32> = std::fs::read_dir("/proc/self/fd")
        .unwrap()
        .map(|entry| entry.unwrap())
        .filter(|entry| {
            std::fs::read_link(entry.path()).is_ok_and(|target| locks.contains(&target))
        })
        .map(|entry| entry.file_name().to_str().unwrap().parse().unwrap())
        .collect();
    let mut inherited = Vec::new();
    for fd in descriptors {
        let duplicate = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 0) };
        assert!(duplicate >= 0);
        inherited.push(unsafe { std::fs::File::from_raw_fd(duplicate) });
    }
    assert_eq!(inherited.len(), 2);
    server.shutdown();
    for file in &inherited {
        // A separately opened description must now be able to lock the anchor;
        // the inherited descriptions remain open for this entire assertion.
        let path = std::fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd())).unwrap();
        let fresh = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .unwrap();
        fs2::FileExt::try_lock_exclusive(&fresh)
            .expect("stopped coordinator left a lease in an inherited descriptor");
    }
    server.restart();
    responsive(&server.client(), Command::Inspect);
}

#[test]
fn materialized_output_does_not_clear_a_worker_failure_on_completion_or_restart() {
    let mut server = Server::start();
    server
        .backend
        .fail_after_materialize
        .store(true, Ordering::Relaxed);
    let client = server.client();
    client
        .call(Command::Submit(request("failed", "multi")))
        .unwrap();
    eventually(|| {
        matches!(
            client
                .call(Command::Status("failed".into()))
                .unwrap()
                .outcome,
            Some(Outcome::Failed(_))
        )
    });
    // Startup pruned once; the failed completion reconciled roots again.
    assert!(server.backend.pruned.lock().unwrap().len() >= 2);
    let failure = client
        .call(Command::Status("failed".into()))
        .unwrap()
        .outcome;
    assert!(
        client
            .call(Command::AuthorizeActivation("failed".into()))
            .is_err()
    );
    server.shutdown();
    server.restart();
    assert_eq!(
        client
            .call(Command::Status("failed".into()))
            .unwrap()
            .outcome,
        failure
    );
    assert_eq!(server.backend.started.lock().unwrap().len(), 1);
    client.call(Command::Retry("failed".into())).unwrap();
    assert_eq!(
        client
            .call(Command::Status("failed".into()))
            .unwrap()
            .outcome,
        Some(Outcome::Ready)
    );
    assert!(
        client
            .call(Command::AuthorizeActivation("failed".into()))
            .is_err()
    );
    client.call(Command::Admit("failed".into())).unwrap();
    client
        .call(Command::AuthorizeActivation("failed".into()))
        .unwrap();
    server.shutdown();
}

#[test]
fn retirement_requires_terminal_state_drained_interest_and_no_owned_fence() {
    let server = Server::start();
    let client = server.client();
    client
        .call(Command::Register(request("a", "atlas")))
        .unwrap();
    assert!(
        client
            .call(Command::Retire("a".into()))
            .unwrap_err()
            .contains("pending")
    );
    client.call(Command::Admit("a".into())).unwrap();
    eventually(|| client.call(Command::Inspect).unwrap().running == 1);
    client.call(Command::Cancel("a".into())).unwrap();
    assert!(
        client
            .call(Command::Retire("a".into()))
            .unwrap_err()
            .contains("running work")
    );
    let fence = client
        .call(Command::Fence("a".into()))
        .unwrap()
        .fence
        .unwrap();
    *server.backend.released.lock().unwrap() = true;
    server.backend.gate.notify_all();
    eventually(|| client.call(Command::Inspect).unwrap().running == 0);
    assert!(
        client
            .call(Command::Retire("a".into()))
            .unwrap_err()
            .contains("fence owner")
    );
    client.call(Command::ReleaseFence(fence.token)).unwrap();
    assert_eq!(
        client.call(Command::Retire("a".into())).unwrap().outcome,
        Some(Outcome::Cancelled)
    );
    // The archive is gone with the release, so later status is unknown.
    assert!(client.call(Command::Status("a".into())).is_err());
}

#[test]
fn durable_unprepared_intake_resumes_after_restart_in_held_admission() {
    let mut server = Server::start();
    server.shutdown();
    let mut state: Train = serde_json::from_reader(
        std::fs::File::open(server.config.state_dir.join("train.json")).unwrap(),
    )
    .unwrap();
    state.register(request("m", "murph"), false).unwrap();
    std::fs::write(
        server.config.state_dir.join("train.json"),
        serde_json::to_vec(&state).unwrap(),
    )
    .unwrap();
    server.restart();
    let client = server.client();
    client
        .call(Command::Register(request("m", "murph")))
        .unwrap();
    assert!(server.backend.started.lock().unwrap().is_empty());
    client.call(Command::Admit("m".into())).unwrap();
    eventually(|| {
        client.call(Command::Status("m".into())).unwrap().outcome == Some(Outcome::Ready)
    });
}

#[test]
fn preparation_deadline_retains_planner_capacity_and_requires_explicit_retry() {
    let mut server = Server::start();
    server.shutdown();
    server.config.planning_timeout_seconds = 1;
    server.backend.block_plan.store(true, Ordering::Relaxed);
    *server.backend.plan_released.lock().unwrap() = false;
    server.restart();
    let client = server.client();
    let joining = client.clone();
    let registration =
        std::thread::spawn(move || joining.call(Command::Register(request("m", "murph"))));
    eventually(|| server.backend.plan_entered.load(Ordering::Relaxed));
    assert!(
        registration
            .join()
            .unwrap()
            .unwrap_err()
            .contains("deadline")
    );
    responsive(&client, Command::Inspect);
    assert!(
        client
            .call(Command::Retry("m".into()))
            .unwrap_err()
            .contains("planner has not exited")
    );
    assert!(
        client
            .call(Command::Retire("m".into()))
            .unwrap_err()
            .contains("planner has not exited")
    );
    *server.backend.plan_released.lock().unwrap() = true;
    server.backend.plan_gate.notify_all();
    eventually(|| client.call(Command::Retry("m".into())).is_ok());
    client
        .call(Command::Register(request("m", "murph")))
        .unwrap();
    assert!(server.backend.started.lock().unwrap().is_empty());
    client.call(Command::Admit("m".into())).unwrap();
    eventually(|| {
        client.call(Command::Status("m".into())).unwrap().outcome == Some(Outcome::Ready)
    });
}

#[test]
fn discarded_and_partially_retained_plans_remain_retirable_after_restart() {
    for reason in ["cancelled", "timed-out", "partial-retention"] {
        let mut server = Server::start();
        server.shutdown();
        server.config.planning_timeout_seconds = 1;
        server.backend.block_plan.store(true, Ordering::Relaxed);
        *server.backend.plan_released.lock().unwrap() = false;
        server.restart();
        let client = server.client();
        let joining = client.clone();
        let registration =
            std::thread::spawn(move || joining.call(Command::Register(request("m", "murph"))));
        eventually(|| server.backend.plan_entered.load(Ordering::Relaxed));
        if reason == "cancelled" {
            client.call(Command::Cancel("m".into())).unwrap();
        } else if reason == "timed-out" {
            eventually(|| {
                matches!(
                    client.call(Command::Status("m".into())).unwrap().outcome,
                    Some(Outcome::Failed(_))
                )
            });
        } else {
            server.backend.retain_fails.store(true, Ordering::Relaxed);
        }
        *server.backend.plan_released.lock().unwrap() = true;
        server.backend.plan_gate.notify_all();
        let result = registration.join().unwrap();
        if reason == "cancelled" {
            assert_eq!(result.unwrap().outcome, Some(Outcome::Cancelled));
        } else {
            assert!(result.is_err());
        }
        server.shutdown();
        server.backend.retain_fails.store(false, Ordering::Relaxed);
        server.restart();
        assert!(
            client.call(Command::Retire("m".into())).is_ok(),
            "cannot retire {reason}"
        );
        assert_eq!(*server.backend.released_requests.lock().unwrap(), ["m"]);
        assert!(server.backend.retained.lock().unwrap().is_empty());
        assert!(server.backend.started.lock().unwrap().is_empty());
    }
}

#[test]
fn retention_journals_ownership_before_roots_and_remains_held_on_cancellation_or_timeout() {
    for cancelled in [true, false] {
        let mut server = Server::start();
        server.shutdown();
        server.config.planning_timeout_seconds = 1;
        server.backend.block_retain.store(true, Ordering::Relaxed);
        *server.backend.retain_released.lock().unwrap() = false;
        server.restart();
        let client = server.client();
        let joining = client.clone();
        let registration =
            std::thread::spawn(move || joining.call(Command::Register(request("m", "murph"))));
        eventually(|| server.backend.retain_entered.load(Ordering::Relaxed));
        let state: Train = serde_json::from_reader(
            std::fs::File::open(server.config.state_dir.join("train.json")).unwrap(),
        )
        .unwrap();
        assert!(!state.requests["m"].prepared);
        assert!(
            state
                .retained_graph("m")
                .unwrap()
                .contains_key(&goal("shared"))
        );
        if cancelled {
            client.call(Command::Cancel("m".into())).unwrap();
        } else {
            eventually(|| {
                matches!(
                    client.call(Command::Status("m".into())).unwrap().outcome,
                    Some(Outcome::Failed(_))
                )
            });
        }
        assert!(
            client
                .call(Command::Retire("m".into()))
                .unwrap_err()
                .contains("planner has not exited")
        );
        assert!(server.backend.started.lock().unwrap().is_empty());
        *server.backend.retain_released.lock().unwrap() = true;
        server.backend.retain_gate.notify_all();
        let result = registration.join().unwrap();
        if cancelled {
            assert_eq!(result.unwrap().outcome, Some(Outcome::Cancelled));
        } else {
            assert!(result.unwrap_err().contains("deadline"));
        }
        server.shutdown();
        server.backend.block_retain.store(false, Ordering::Relaxed);
        server.restart();
        client.call(Command::Retire("m".into())).unwrap();
        assert!(server.backend.retained.lock().unwrap().is_empty());
        assert!(server.backend.started.lock().unwrap().is_empty());
    }
}
impl Drop for Server {
    fn drop(&mut self) {
        if self.worker.is_some() {
            self.shutdown();
        }
    }
}

#[test]
fn disconnected_request_continues_and_late_join_changes_actual_worker_order() {
    let server = Server::start();
    server
        .client()
        .call(Command::Submit(request("a", "atlas")))
        .unwrap();
    eventually(|| server.backend.started.lock().unwrap().as_slice() == ["busy"]);
    let client = server.client();
    // Submitting from another connection attaches to the existing coordinator.
    client.call(Command::Submit(request("m", "murph"))).unwrap();
    *server.backend.released.lock().unwrap() = true;
    server.backend.gate.notify_all();
    eventually(|| {
        client.call(Command::Status("m".into())).unwrap().outcome == Some(Outcome::Ready)
    });
    let started = server.backend.started.lock().unwrap().clone();
    assert_eq!(&started[..3], ["busy", "shared", "murph"]);
    assert_eq!(started.iter().filter(|s| *s == "shared").count(), 1);
}

#[cfg(all(feature = "cli", feature = "build-train-cli"))]
#[test]
fn standalone_registration_deadline_detaches_and_allows_explicit_reattachment() {
    let server = Server::start();
    server.backend.block_plan.store(true, Ordering::Relaxed);
    let connection = server.temp.path().join("connection.json");
    let request_path = server.temp.path().join("request.json");
    std::fs::write(&connection, serde_json::to_vec(&serde_json::json!({
        "builder": "builder", "socket": server.config.socket, "policy": server.config.policy,
        "preparation_dir": server.temp.path().join("preparation"), "gc_roots": "/nix/var/nix/gcroots/per-user/operator/fleetix-train"
    })).unwrap()).unwrap();
    std::fs::write(
        &request_path,
        serde_json::to_vec(&request("m", "murph")).unwrap(),
    )
    .unwrap();
    let invoke = |seconds: &str| {
        std::process::Command::new(env!("CARGO_BIN_EXE_fleetix"))
            .args([
                "build-train",
                "register",
                "--wait-seconds",
                seconds,
                "--connection",
            ])
            .arg(&connection)
            .arg("--request")
            .arg(&request_path)
            .output()
            .unwrap()
    };
    let started = Instant::now();
    let expired = invoke("1");
    assert!(!expired.status.success());
    assert!(started.elapsed() < Duration::from_secs(3));
    assert!(
        String::from_utf8_lossy(&expired.stderr).contains("detached"),
        "{}",
        String::from_utf8_lossy(&expired.stderr)
    );
    assert_eq!(
        server
            .client()
            .call(Command::Status("m".into()))
            .unwrap()
            .outcome,
        Some(Outcome::Pending)
    );
    let backend = Arc::clone(&server.backend);
    let release = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(200));
        *backend.plan_released.lock().unwrap() = true;
        backend.plan_gate.notify_all();
    });
    let reattached = invoke("620");
    release.join().unwrap();
    assert!(
        reattached.status.success(),
        "{}",
        String::from_utf8_lossy(&reattached.stderr)
    );
    let reply: Reply = serde_json::from_slice(&reattached.stdout).unwrap();
    assert!(reply.outputs.contains_key(&goal("murph")));
    assert!(server.backend.started.lock().unwrap().is_empty());
}

#[cfg(all(feature = "cli", feature = "build-train-cli"))]
#[test]
fn standalone_registration_reattachment_rejects_failed_and_cancelled_outcomes() {
    let server = Server::start();
    let directory = server.temp.path();
    let connection = directory.join("connection.json");
    std::fs::write(&connection, serde_json::to_vec(&serde_json::json!({
        "builder": "builder", "socket": server.config.socket, "policy": server.config.policy,
        "preparation_dir": directory.join("preparation"), "gc_roots": "/nix/var/nix/gcroots/per-user/operator/fleetix-train"
    })).unwrap()).unwrap();
    for (id, cancelled) in [("cancelled", true), ("failed", false)] {
        let request = request(id, "murph");
        if cancelled {
            server
                .client()
                .call(Command::Register(request.clone()))
                .unwrap();
            server.client().call(Command::Cancel(id.into())).unwrap();
        } else {
            server
                .backend
                .initial_retain_fails
                .store(true, Ordering::Relaxed);
            assert!(
                server
                    .client()
                    .call(Command::Register(request.clone()))
                    .is_err()
            );
        }
        let path = directory.join(format!("{id}.json"));
        std::fs::write(&path, serde_json::to_vec(&request).unwrap()).unwrap();
        let result = std::process::Command::new(env!("CARGO_BIN_EXE_fleetix"))
            .args(["build-train", "register", "--connection"])
            .arg(&connection)
            .arg("--request")
            .arg(&path)
            .output()
            .unwrap();
        assert!(
            !result.status.success(),
            "terminal {id} registration reported success"
        );
        let status = server.client().call(Command::Status(id.into())).unwrap();
        assert!(matches!(
            status.outcome,
            Some(Outcome::Cancelled | Outcome::Failed(_))
        ));
    }
}

#[cfg(all(feature = "cli", feature = "build-train-cli"))]
#[test]
fn standalone_cli_joins_held_admission_waits_independently_and_reports_cancellation() {
    let server = Server::start();
    let directory = server.temp.path();
    let connection = directory.join("connection.json");
    std::fs::write(&connection, serde_json::to_vec(&serde_json::json!({
        "builder": "builder", "socket": server.config.socket, "policy": server.config.policy,
        "preparation_dir": directory.join("preparation"), "gc_roots": "/nix/var/nix/gcroots/per-user/operator/fleetix-train"
    })).unwrap()).unwrap();
    let invoke = |args: &[&str]| {
        std::process::Command::new(env!("CARGO_BIN_EXE_fleetix"))
            .args(["build-train"])
            .args(args)
            .arg("--connection")
            .arg(&connection)
            .output()
            .unwrap()
    };
    for (id, target) in [("a", "atlas"), ("m", "murph")] {
        let path = directory.join(format!("{id}.json"));
        std::fs::write(&path, serde_json::to_vec(&request(id, target)).unwrap()).unwrap();
        let result = invoke(&["register", "--request", path.to_str().unwrap()]);
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        if id == "a" {
            assert_eq!(server.client().call(Command::Inspect).unwrap().running, 0);
            assert!(invoke(&["admit", "--attempt", id]).status.success());
            eventually(|| server.backend.started.lock().unwrap().as_slice() == ["busy"]);
        }
    }
    let timed_out = invoke(&["wait", "--attempt", "m", "--wait-seconds", "1"]);
    assert!(!timed_out.status.success());
    assert!(String::from_utf8_lossy(&timed_out.stderr).contains("detached"));
    assert_eq!(
        server
            .client()
            .call(Command::Status("m".into()))
            .unwrap()
            .outcome,
        Some(Outcome::Pending)
    );
    assert!(invoke(&["admit", "--attempt", "m"]).status.success());
    *server.backend.released.lock().unwrap() = true;
    server.backend.gate.notify_all();
    assert!(
        invoke(&["wait", "--attempt", "m", "--wait-seconds", "5"])
            .status
            .success()
    );
    let started = server.backend.started.lock().unwrap().clone();
    assert_eq!(&started[..3], ["busy", "shared", "murph"]);
    assert_eq!(started.iter().filter(|s| *s == "shared").count(), 1);
    server
        .client()
        .call(Command::Register(request("cancelled", "murph")))
        .unwrap();
    assert!(
        invoke(&["cancel", "--attempt", "cancelled"])
            .status
            .success()
    );
    let cancelled = invoke(&["wait", "--attempt", "cancelled", "--wait-seconds", "5"]);
    assert!(!cancelled.status.success());
    assert!(String::from_utf8_lossy(&cancelled.stderr).contains("cancelled"));
    server
        .backend
        .fail_after_materialize
        .store(true, Ordering::Relaxed);
    server
        .client()
        .call(Command::Register(request("failed", "multi")))
        .unwrap();
    assert!(invoke(&["admit", "--attempt", "failed"]).status.success());
    let failed = invoke(&["wait", "--attempt", "failed", "--wait-seconds", "5"]);
    assert!(!failed.status.success());
    assert!(String::from_utf8_lossy(&failed.stderr).contains("construction failed"));
    assert!(invoke(&["status", "--attempt", "failed"]).status.success());
    assert!(invoke(&["retry", "--attempt", "failed"]).status.success());
    let unadmitted = invoke(&["authorize-activation", "--attempt", "failed"]);
    assert!(!unadmitted.status.success());
    assert!(String::from_utf8_lossy(&unadmitted.stderr).contains("admission"));
    assert!(invoke(&["cancel", "--attempt", "failed"]).status.success());
}

#[test]
fn socket_ownership_is_exclusive_even_with_another_state_directory() {
    let server = Server::start();
    let mut config = server.config.clone();
    config.state_dir = server.temp.path().join("another-state");
    let error = serve(
        config,
        server.backend.clone(),
        Arc::new(AtomicBool::new(true)),
    )
    .unwrap_err();
    assert!(error.contains("socket lease held"), "{error}");
    server.client().call(Command::Inspect).unwrap();
}

#[test]
fn one_builder_result_reconciles_all_valid_named_outputs() {
    let server = Server::start();
    let mut req = request("multi", "multi");
    let mut dev = goal("multi");
    dev.output = "dev".into();
    req.roots.insert(dev);
    server.client().call(Command::Submit(req)).unwrap();
    eventually(|| {
        server
            .client()
            .call(Command::Status("multi".into()))
            .unwrap()
            .outcome
            == Some(Outcome::Ready)
    });
    assert_eq!(server.backend.started.lock().unwrap().len(), 1);
    // Both named outputs were reserved before the one build produced them.
    let mut dev = goal("multi");
    dev.output = "dev".into();
    assert_eq!(
        *server.backend.reserved.lock().unwrap(),
        [BTreeSet::from([goal("multi"), dev])]
    );
}

#[test]
fn restoring_one_named_output_reserves_only_that_output() {
    let server = Server::start();
    let mut req = request("multi-restore", "multi-restore");
    req.roots = BTreeSet::from([goal("multi")]);
    server.client().call(Command::Submit(req)).unwrap();
    eventually(|| {
        server
            .client()
            .call(Command::Status("multi-restore".into()))
            .unwrap()
            .outcome
            == Some(Outcome::Ready)
    });
    assert_eq!(
        *server.backend.reserved.lock().unwrap(),
        [BTreeSet::from([goal("multi")])]
    );
}

#[test]
fn held_intake_cannot_dispatch_before_live_preparation_and_explicit_admission() {
    let server = Server::start();
    let client = server.client();
    client
        .call(Command::Register(request("m", "murph")))
        .unwrap();
    assert_eq!(client.call(Command::Inspect).unwrap().running, 0);
    client.call(Command::Admit("m".into())).unwrap();
    eventually(|| {
        client.call(Command::Status("m".into())).unwrap().outcome == Some(Outcome::Ready)
    });
    assert_eq!(
        server.backend.started.lock().unwrap().as_slice(),
        ["shared", "murph"]
    );
}

#[test]
fn live_preparation_and_startup_batch_validate_restores_without_admitting() {
    let mut server = Server::start();
    let client = server.client();
    server.backend.valid.lock().unwrap().insert(goal("cached"));
    client
        .call(Command::Register(request("held", "batch-restore")))
        .unwrap();
    assert_eq!(
        server
            .backend
            .validated_batches
            .lock()
            .unwrap()
            .last()
            .unwrap(),
        &BTreeSet::from([goal("cached"), goal("missing")])
    );
    let snapshot = || {
        serde_json::from_reader::<_, Train>(
            std::fs::File::open(server.config.state_dir.join("train.json")).unwrap(),
        )
        .unwrap()
    };
    let state = snapshot();
    assert_eq!(state.nodes[&goal("cached")].state, NodeState::Complete);
    assert_eq!(state.nodes[&goal("missing")].state, NodeState::Pending);
    assert!(!state.requests["held"].admitted);
    server.shutdown();
    server.restart();
    assert_eq!(
        server
            .backend
            .validated_batches
            .lock()
            .unwrap()
            .last()
            .unwrap(),
        &BTreeSet::from([goal("cached"), goal("missing"), goal("batch-restore")])
    );
    assert!(server.backend.started.lock().unwrap().is_empty());
    client.call(Command::Admit("held".into())).unwrap();
    eventually(|| {
        client.call(Command::Status("held".into())).unwrap().outcome == Some(Outcome::Ready)
    });
    assert_eq!(
        server.backend.started.lock().unwrap().as_slice(),
        ["missing", "batch-restore"]
    );
}

#[test]
fn preparation_does_not_replace_a_failed_restore_with_valid_store_evidence() {
    let server = Server::start();
    let client = server.client();
    server
        .backend
        .fail_before_materialize
        .store(true, Ordering::Relaxed);
    let request = |id| {
        let mut req = request(id, "multi-restore");
        req.roots = BTreeSet::from([goal("multi")]);
        req
    };
    client.call(Command::Submit(request("failed"))).unwrap();
    eventually(|| {
        matches!(
            client
                .call(Command::Status("failed".into()))
                .unwrap()
                .outcome,
            Some(Outcome::Failed(_))
        )
    });
    server.backend.valid.lock().unwrap().insert(goal("multi"));
    assert!(
        client
            .call(Command::Register(request("late")))
            .unwrap_err()
            .contains("before materialization")
    );
    assert!(matches!(
        client
            .call(Command::Status("failed".into()))
            .unwrap()
            .outcome,
        Some(Outcome::Failed(_))
    ));
    assert_eq!(server.backend.started.lock().unwrap().as_slice(), ["multi"]);
}

#[test]
fn concurrent_plan_cannot_replan_restore_owned_by_plan_awaiting_retention() {
    let mut server = Server::start();
    server.shutdown();
    server.config.planning_workers = 2;
    server.backend.block_retain.store(true, Ordering::Relaxed);
    *server.backend.retain_released.lock().unwrap() = false;
    server.restart();
    let client = server.client();

    let joining = client.clone();
    let held_a =
        std::thread::spawn(move || joining.call(Command::Register(request("a", "batch-restore"))));
    eventually(|| server.backend.retain_entered.load(Ordering::Relaxed));

    // While A has journaled its Restore plan for `missing` and is blocked in retention
    // (`prepared == false`), a concurrent held request B plans `missing` as Build.
    server.backend.block_retain.store(false, Ordering::Relaxed);
    client
        .call(Command::Register(request("b", "build-missing")))
        .unwrap();

    let state: Train = serde_json::from_reader(
        std::fs::File::open(server.config.state_dir.join("train.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(
        state.nodes[&goal("missing")].definition.operation,
        Operation::Restore
    );

    *server.backend.retain_released.lock().unwrap() = true;
    server.backend.retain_gate.notify_all();
    held_a.join().unwrap().unwrap();

    let state: Train = serde_json::from_reader(
        std::fs::File::open(server.config.state_dir.join("train.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(
        state.nodes[&goal("missing")].definition.operation,
        Operation::Restore
    );
}

#[test]
fn batch_preparation_refreshes_timestamp_for_other_request_made_ready_by_shared_restore() {
    let mut server = Server::start();
    server.shutdown();
    server.config.healing = HealingConfig {
        terminal_ttl_seconds: 5,
        heal_interval_seconds: 60,
        ..HealingConfig::default()
    };
    server.restart();
    let client = server.client();
    let shared_req = |id| {
        let mut req = request(id, "multi-restore");
        req.roots = BTreeSet::from([goal("multi")]);
        req
    };
    // Register `first` held while `multi` is still absent from the store.
    client.call(Command::Register(shared_req("first"))).unwrap();
    // Backdate `first` older than terminal_ttl_seconds so an unrefreshed transition to
    // Ready would be immediately reaped by the next healing sweep.
    server.shutdown();
    let journal_path = server.config.state_dir.join("train.json");
    let mut state: Train =
        serde_json::from_reader(std::fs::File::open(&journal_path).unwrap()).unwrap();
    state.touch_request("first", unix_now().saturating_sub(30));
    std::fs::write(&journal_path, serde_json::to_vec(&state).unwrap()).unwrap();
    server.restart();

    // Now the shared Restore becomes valid, and `second`'s batch preparation marks it Complete.
    server.backend.valid.lock().unwrap().insert(goal("multi"));
    client
        .call(Command::Register(shared_req("second")))
        .unwrap();
    assert_eq!(
        client
            .call(Command::Status("first".into()))
            .unwrap()
            .outcome,
        Some(Outcome::Ready)
    );
    let report = client
        .call(Command::Heal)
        .unwrap()
        .healed
        .expect("missing heal report");
    assert!(
        report.retired_terminal.is_empty(),
        "request just made Ready must not be retired immediately: {:?}",
        report.retired_terminal
    );
    assert_eq!(
        client
            .call(Command::Status("first".into()))
            .unwrap()
            .outcome,
        Some(Outcome::Ready)
    );
}

#[test]
fn batched_dispatch_receipts_are_live_before_workers_and_recover_after_restart() {
    use std::os::unix::fs::OpenOptionsExt;
    let mut server = Server::start();
    server.shutdown();
    server.config.workers = 2;
    *server.backend.released.lock().unwrap() = false;
    let snapshot_path = server.config.state_dir.join("train.json");
    let wal_path = server.config.state_dir.join("train.wal");
    let wal_commit_path = server.config.state_dir.join("train.wal.commit");
    *server.backend.observe_wal.lock().unwrap() = Some(wal_path.clone());
    server.restart();
    let client = server.client();
    client
        .call(Command::Submit(request("batch", "atlas")))
        .unwrap();
    eventually(|| {
        let Ok(wal) = std::fs::read_to_string(&wal_path) else {
            return false;
        };
        let Ok(commit) = std::fs::read_to_string(&wal_commit_path) else {
            return false;
        };
        let committed_len = serde_json::from_str::<serde_json::Value>(&commit)
            .ok()
            .and_then(|value| value["len"].as_u64())
            .unwrap_or(0);
        wal.contains("\"shared^out\":\"Complete\"") && committed_len == wal.len() as u64
    });
    let snapshot = std::fs::read(&snapshot_path).unwrap();
    let wal = std::fs::read(&wal_path).unwrap();
    let wal_commit = std::fs::read(&wal_commit_path).unwrap();
    let state: Train = serde_json::from_slice(&snapshot).unwrap();
    assert_eq!(state.nodes[&goal("busy")].state, NodeState::Pending);
    assert_eq!(state.nodes[&goal("shared")].state, NodeState::Pending);
    let reads = server.backend.first_receipt_batches.lock().unwrap();
    assert_eq!(reads.len(), 3);
    for first in &*reads {
        assert_eq!(
            first["delta"]["Dispatched"]["nodes"],
            serde_json::json!([["busy^out", 1], ["exclusive^out", 2]])
        );
    }
    drop(reads);

    // Restore the exact live state rather than the graceful shutdown snapshot, with a
    // torn power-loss tail beyond the committed offset that still ends in a newline.
    *server.backend.observe_wal.lock().unwrap() = None;
    server.shutdown();
    std::fs::write(&snapshot_path, snapshot).unwrap();
    let mut crash_wal = wal;
    crash_wal.extend_from_slice(b"{torn-tail-with-newline\n");
    let write_private = |path: &std::path::Path, bytes: &[u8]| {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
            .unwrap();
        std::io::Write::write_all(&mut file, bytes).unwrap();
    };
    write_private(&wal_path, &crash_wal);
    write_private(&wal_commit_path, &wal_commit);
    server.backend.reserved.lock().unwrap().clear();
    *server.backend.valid.lock().unwrap() = BTreeSet::from([goal("exclusive"), goal("shared")]);
    server.backend.started.lock().unwrap().clear();
    server.restart();
    eventually(|| {
        client
            .call(Command::Status("batch".into()))
            .unwrap()
            .outcome
            == Some(Outcome::Ready)
    });
    assert_eq!(
        server.backend.reserved.lock().unwrap().first(),
        Some(&BTreeSet::from([goal("busy")]))
    );
    assert_eq!(
        server.backend.started.lock().unwrap().as_slice(),
        ["busy", "atlas"]
    );

    // Corruption inside the committed WAL prefix discards the journal and cleans up both files.
    server.shutdown();
    let snapshot_json: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&snapshot_path).unwrap()).unwrap();
    assert_eq!(
        snapshot_json["version"].as_u64(),
        Some(u64::from(JOURNAL_VERSION))
    );
    assert_ne!(JOURNAL_VERSION, VERSION);
    let epoch = snapshot_json["wal_epoch"].as_u64().unwrap();
    write_private(&wal_path, b"{bad}\n");
    write_private(
        &wal_commit_path,
        format!(r#"{{"epoch":{epoch},"len":6}}"#).as_bytes(),
    );
    server.restart();
    assert!(
        client
            .call(Command::Status("batch".into()))
            .unwrap_err()
            .contains("unknown")
    );
    assert!(!wal_path.exists());
    assert!(!wal_commit_path.exists());

    // A legacy version-2 snapshot is discarded cleanly while wire protocol VERSION stays 2.
    server.shutdown();
    let mut legacy: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&snapshot_path).unwrap()).unwrap();
    legacy["version"] = serde_json::json!(VERSION);
    std::fs::write(&snapshot_path, serde_json::to_vec(&legacy).unwrap()).unwrap();
    server.restart();
    let inspected = client.call(Command::Inspect).unwrap();
    assert_eq!(inspected.version, VERSION);
    let refreshed: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&snapshot_path).unwrap()).unwrap();
    assert_eq!(
        refreshed["version"].as_u64(),
        Some(u64::from(JOURNAL_VERSION))
    );
}

#[test]
fn durable_fence_survives_service_restart_and_rejects_wrong_policy() {
    let mut server = Server::start();
    let client = server.client();
    client
        .call(Command::Register(request("m", "murph")))
        .unwrap();
    let fence = client.drain("m", Duration::from_secs(1)).unwrap();
    client.call(Command::Admit("m".into())).unwrap();
    server.shutdown();
    server.restart();
    assert_eq!(
        client.call(Command::Inspect).unwrap().fence.unwrap().token,
        fence.token
    );
    assert!(server.backend.started.lock().unwrap().is_empty());
    let wrong = Client {
        socket: client.socket.clone(),
        policy: "other-policy".into(),
    };
    assert!(wrong.call(Command::Cancel("m".into())).is_err());
    client.call(Command::ReleaseFence(fence.token)).unwrap();
    eventually(|| {
        client.call(Command::Status("m".into())).unwrap().outcome == Some(Outcome::Ready)
    });
}

#[test]
fn bounded_drain_keeps_fence_and_cancellation_removes_only_one_interest() {
    let server = Server::start();
    let client = server.client();
    client.call(Command::Submit(request("a", "atlas"))).unwrap();
    eventually(|| client.call(Command::Inspect).unwrap().running == 1);
    client.call(Command::Submit(request("m", "murph"))).unwrap();
    assert!(
        client
            .drain("a", Duration::ZERO)
            .unwrap_err()
            .contains("fence")
    );
    client.call(Command::Cancel("m".into())).unwrap();
    assert_eq!(
        client.call(Command::Status("m".into())).unwrap().outcome,
        Some(Outcome::Cancelled)
    );
    let fence = client.call(Command::Inspect).unwrap().fence.unwrap();
    assert!(
        client
            .call(Command::ReleaseFence(fence.token.clone()))
            .is_err()
    );
    *server.backend.released.lock().unwrap() = true;
    server.backend.gate.notify_all();
    eventually(|| client.call(Command::Inspect).unwrap().running == 0);
    client.call(Command::ReleaseFence(fence.token)).unwrap();
    eventually(|| {
        client.call(Command::Status("a".into())).unwrap().outcome == Some(Outcome::Ready)
    });
    assert!(
        !server
            .backend
            .started
            .lock()
            .unwrap()
            .iter()
            .any(|s| s == "murph")
    );
}

#[test]
fn drain_deadline_bounds_a_stalled_status_reply_and_reports_its_fence() {
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixListener;
    let temp = tempfile::tempdir().unwrap();
    let socket = temp.path().join("coordinator.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let client = Client {
        socket,
        policy: "p".into(),
    };
    let peer = std::thread::spawn(move || {
        for running in [1, 0] {
            let (mut stream, _) = listener.accept().unwrap();
            let mut command = String::new();
            BufReader::new(&stream).read_line(&mut command).unwrap();
            if running == 0 {
                std::thread::sleep(Duration::from_secs(1));
            }
            let mut wire = serde_json::to_vec(&Reply {
                version: VERSION,
                policy: "p".into(),
                outcome: None,
                fence: Some(Fence {
                    token: "a-1".into(),
                    attempt: "a".into(),
                    expires_at: u64::MAX,
                }),
                running,
                error: None,
                outputs: BTreeMap::new(),
                healed: None,
            })
            .unwrap();
            wire.push(b'\n');
            let _ = stream.write_all(&wire);
        }
    });
    let started = Instant::now();
    let result = client.drain("a", Duration::from_millis(300));
    let elapsed = started.elapsed();
    peer.join().unwrap();
    assert!(
        elapsed < Duration::from_millis(800),
        "drain took {elapsed:?}"
    );
    let error = result.unwrap_err();
    assert!(
        error.contains("a-1") && error.contains("retained"),
        "{error}"
    );
}

#[test]
fn bounded_wait_detaches_without_cancelling_held_work() {
    let server = Server::start();
    let client = server.client();
    client
        .call(Command::Register(request("m", "murph")))
        .unwrap();
    let stop = AtomicBool::new(false);
    let error = client
        .wait_for("m", Duration::from_millis(50), &stop)
        .unwrap_err();
    assert!(
        error.contains("detached") && error.contains("timed out"),
        "{error}"
    );
    assert_eq!(
        client.call(Command::Status("m".into())).unwrap().outcome,
        Some(Outcome::Pending)
    );
    client.call(Command::Admit("m".into())).unwrap();
    assert_eq!(
        client.wait_for("m", Duration::from_secs(5), &stop).unwrap(),
        Outcome::Ready
    );
}

#[test]
fn bounded_wait_caps_stalled_socket_delivery_and_preserves_interrupt_semantics() {
    use std::io::{BufRead, BufReader};
    use std::os::unix::net::UnixListener;
    let temp = tempfile::tempdir().unwrap();
    let socket = temp.path().join("coordinator.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let client = Client {
        socket,
        policy: "p".into(),
    };
    let peer = std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let mut command = String::new();
        BufReader::new(&stream).read_line(&mut command).unwrap();
        assert!(command.contains("status"));
        std::thread::sleep(Duration::from_secs(1));
    });
    let started = Instant::now();
    let error = client
        .wait_for("a", Duration::from_millis(100), &AtomicBool::new(false))
        .unwrap_err();
    assert!(started.elapsed() < Duration::from_millis(800));
    assert!(error.contains("detached"), "{error}");
    peer.join().unwrap();
    let error = client
        .wait_for("a", Duration::from_secs(5), &AtomicBool::new(true))
        .unwrap_err();
    assert!(error.contains("cancel explicitly"), "{error}");
}

#[test]
fn wait_interrupt_detaches_during_stalled_socket_delivery() {
    use std::io::{BufRead, BufReader};
    use std::os::unix::net::UnixListener;
    let temp = tempfile::tempdir().unwrap();
    let socket = temp.path().join("coordinator.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let client = Client {
        socket,
        policy: "p".into(),
    };
    let stop = Arc::new(AtomicBool::new(false));
    let interrupt = Arc::clone(&stop);
    let peer = std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let mut command = String::new();
        BufReader::new(&stream).read_line(&mut command).unwrap();
        interrupt.store(true, Ordering::Relaxed);
        std::thread::sleep(Duration::from_secs(1));
    });
    let started = Instant::now();
    let error = client
        .wait_for("a", Duration::from_secs(5), &stop)
        .unwrap_err();
    let elapsed = started.elapsed();
    peer.join().unwrap();
    assert!(
        elapsed < Duration::from_millis(800),
        "interrupt took {elapsed:?}"
    );
    assert!(error.contains("detached") && error.contains("cancel explicitly"));
}

#[test]
fn legacy_wait_interrupt_detaches_during_stalled_socket_delivery() {
    use std::io::{BufRead, BufReader};
    use std::os::unix::net::UnixListener;
    let temp = tempfile::tempdir().unwrap();
    let socket = temp.path().join("coordinator.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let client = Client {
        socket,
        policy: "p".into(),
    };
    let stop = Arc::new(AtomicBool::new(false));
    let interrupt = Arc::clone(&stop);
    let peer = std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let mut command = String::new();
        BufReader::new(&stream).read_line(&mut command).unwrap();
        interrupt.store(true, Ordering::Relaxed);
        std::thread::sleep(Duration::from_secs(1));
    });
    let started = Instant::now();
    let error = client.wait("a", &stop).unwrap_err();
    let elapsed = started.elapsed();
    peer.join().unwrap();
    assert!(
        elapsed < Duration::from_millis(800),
        "legacy wait interrupt took {elapsed:?}"
    );
    assert!(error.contains("detached") && error.contains("cancel explicitly"));
}

#[test]
fn unrepresentable_drain_duration_fails_without_fencing() {
    let server = Server::start();
    let client = server.client();
    client
        .call(Command::Register(request("a", "atlas")))
        .unwrap();
    let error = client.drain("a", Duration::MAX).unwrap_err();
    assert!(error.contains("invalid drain wait duration"), "{error}");
    let status = client.call(Command::Inspect).unwrap();
    assert!(status.fence.is_none());
    assert_eq!(
        client.call(Command::Status("a".into())).unwrap().outcome,
        Some(Outcome::Pending)
    );
}

#[test]
fn preparation_is_process_shared_exact_keyed_and_caches_only_passes() {
    use preparation::{Evidence, Key};
    let temp = tempfile::tempdir().unwrap();
    let directory = temp.path().join("preparation");
    let key = Key::Evaluation {
        source: "frozen".into(),
        inputs: "lock-hash".into(),
        attribute: "out".into(),
        evaluator: "nix-2.34".into(),
        settings: BTreeMap::new(),
    };
    assert_eq!(
        preparation::run(&directory, &key, Duration::ZERO, || Ok(Evidence::Passed(
            "drv".to_string()
        )))
        .unwrap(),
        Evidence::Passed("drv".into())
    );
    assert_eq!(
        preparation::run::<String>(&directory, &key, Duration::ZERO, || panic!(
            "exact evaluation should be reused"
        ))
        .unwrap(),
        Evidence::Passed("drv".into())
    );
    let cargo = Key::Cargo {
        source: "src".into(),
        lockfile: "lock".into(),
        toolchain: "rust".into(),
        target: "host".into(),
        features: vec![],
        command: vec!["check".into()],
        environment: "drv-env".into(),
    };
    assert!(
        preparation::run::<()>(&directory, &cargo, Duration::ZERO, || Err("failed".into()))
            .is_err()
    );
    assert_eq!(
        preparation::run::<()>(&directory, &cargo, Duration::ZERO, || Ok(
            Evidence::Skipped("missing cargo".into())
        ))
        .unwrap(),
        Evidence::Skipped("missing cargo".into())
    );
    assert_eq!(
        preparation::run(&directory, &cargo, Duration::ZERO, || Ok(Evidence::Passed(
            ()
        )))
        .unwrap(),
        Evidence::Passed(())
    );
}

#[test]
fn restart_reserves_every_output_an_interrupted_build_may_produce() {
    let mut server = Server::start();
    let client = server.client();
    let mut req = request("multi", "multi");
    req.roots = BTreeSet::from([goal("multi")]);
    client.call(Command::Submit(req)).unwrap();
    eventually(|| {
        client
            .call(Command::Status("multi".into()))
            .unwrap()
            .outcome
            == Some(Outcome::Ready)
    });
    server.shutdown();
    // A coordinator that stopped while the Nix worker for multi^out was
    // running; its dev sibling was still pending.
    let path = server.config.state_dir.join("train.json");
    let mut journal: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    let nodes = journal["nodes"].as_object_mut().unwrap();
    for (key, node) in nodes.iter_mut() {
        node["state"] = if key.ends_with("^out") {
            serde_json::json!({"Running": {"serial": 1}})
        } else {
            serde_json::json!("Pending")
        };
    }
    std::fs::write(&path, serde_json::to_vec(&journal).unwrap()).unwrap();
    server.backend.reserved.lock().unwrap().clear();
    server.restart();
    let mut dev = goal("multi");
    dev.output = "dev".into();
    assert_eq!(
        server.backend.reserved.lock().unwrap().first(),
        Some(&BTreeSet::from([goal("multi"), dev]))
    );
}

#[test]
fn foreign_journal_is_discarded_with_its_history_and_roots() {
    let mut server = Server::start();
    server.shutdown();
    let mut foreign = Train::new("other-policy".into(), server.config.aging_seconds);
    foreign.register(request("legacy", "atlas"), false).unwrap();
    foreign.fence("legacy", unix_now(), 3600).unwrap();
    std::fs::write(
        server.config.state_dir.join("train.json"),
        serde_json::to_vec(&foreign).unwrap(),
    )
    .unwrap();
    let archive = server.config.state_dir.join("archive");
    let rollovers = server.config.state_dir.join("rollovers");
    std::fs::create_dir_all(&archive).unwrap();
    std::fs::write(archive.join("retired.json"), "{}").unwrap();
    std::fs::create_dir_all(&rollovers).unwrap();
    std::fs::write(rollovers.join("receipt.json"), "{}").unwrap();
    server.backend.pruned.lock().unwrap().clear();
    server.restart();
    assert_eq!(std::fs::read_dir(&archive).unwrap().count(), 0);
    assert!(!rollovers.exists());
    // Startup pruned every coordinator root against the fresh empty journal.
    assert_eq!(
        server.backend.pruned.lock().unwrap().last().cloned(),
        Some(BTreeSet::new())
    );
    let client = server.client();
    assert!(client.call(Command::Inspect).unwrap().fence.is_none());
    assert!(client.call(Command::Status("legacy".into())).is_err());
    client
        .call(Command::Register(request("fresh", "murph")))
        .unwrap();
}

#[test]
fn startup_drops_an_expired_fence_and_resumes_dispatch() {
    let mut server = Server::start();
    server.shutdown();
    let path = server.config.state_dir.join("train.json");
    let mut state: Train = serde_json::from_reader(std::fs::File::open(&path).unwrap()).unwrap();
    let request = request("m", "murph");
    let graph = server.backend.plan(&request).unwrap();
    state.submit(request, graph, 0).unwrap();
    // Its owner died before releasing it; the deadline is already behind us.
    state.fence("m", unix_now() - 60, 30).unwrap();
    std::fs::write(&path, serde_json::to_vec(&state).unwrap()).unwrap();
    server.restart();
    let client = server.client();
    assert!(client.call(Command::Inspect).unwrap().fence.is_none());
    eventually(|| {
        client.call(Command::Status("m".into())).unwrap().outcome == Some(Outcome::Ready)
    });
}

#[test]
fn retire_drops_its_archive_after_release_and_unknown_attempt_is_ok() {
    let server = Server::start();
    let client = server.client();
    client
        .call(Command::Submit(request("old", "murph")))
        .unwrap();
    eventually(|| {
        client.call(Command::Status("old".into())).unwrap().outcome == Some(Outcome::Ready)
    });
    let archive = server.config.state_dir.join("archive");
    server.backend.release_fails.store(true, Ordering::Relaxed);
    assert!(
        client
            .call(Command::Retire("old".into()))
            .unwrap_err()
            .contains("root release")
    );
    // The archive exists only while the root release is outstanding.
    assert_eq!(std::fs::read_dir(&archive).unwrap().count(), 1);
    server.backend.release_fails.store(false, Ordering::Relaxed);
    assert_eq!(
        client.call(Command::Retire("old".into())).unwrap().outcome,
        Some(Outcome::Ready)
    );
    assert_eq!(std::fs::read_dir(&archive).unwrap().count(), 0);
    for attempt in ["old", "never-known"] {
        assert_eq!(
            client
                .call(Command::Retire(attempt.into()))
                .unwrap()
                .outcome,
            None,
            "{attempt}"
        );
    }
}

#[test]
fn client_policy_mismatch_is_typed_but_transport_failure_is_not() {
    let server = Server::start();
    let wrong = Client {
        socket: server.config.socket.clone(),
        policy: "other-policy".into(),
    };
    let error = wrong.call(Command::Inspect).unwrap_err();
    assert!(is_policy_changed(&error), "{error}");
    // Helpers wrap the sentinel with context; it must still be recognised.
    let error = wrong.drain("any", Duration::from_secs(1)).unwrap_err();
    assert!(is_policy_changed(&error), "{error}");
    let absent = Client {
        socket: server.temp.path().join("absent.sock"),
        policy: server.config.policy.clone(),
    };
    let error = absent.call(Command::Inspect).unwrap_err();
    assert!(!is_policy_changed(&error), "{error}");
}

#[derive(Default)]
struct CancellableBackend {
    valid: Mutex<BTreeSet<Goal>>,
    started: Mutex<Vec<String>>,
    cancelled: Mutex<Vec<String>>,
    block_goals: Mutex<BTreeSet<String>>,
}

impl Backend for CancellableBackend {
    fn plan(&self, request: &Request) -> Result<Graph, String> {
        let mut graph = Graph::new();
        for root in &request.roots {
            graph.insert(
                root.clone(),
                Definition {
                    output_path: format!("/store/{}", root.derivation),
                    dependencies: BTreeSet::new(),
                    operation: Operation::Build,
                },
            );
        }
        Ok(graph)
    }

    fn retain(&self, _: &Request, _: &Graph) -> Result<(), String> {
        Ok(())
    }

    fn valid(&self, goal: &Goal, _: &Definition) -> Result<bool, String> {
        Ok(self.valid.lock().unwrap().contains(goal))
    }

    fn realise(&self, _: &Dispatch) -> Result<(), String> {
        unreachable!("runtime should call realise_cancellable")
    }

    fn realise_cancellable(&self, dispatch: &Dispatch, cancel: &AtomicBool) -> Result<(), String> {
        self.started
            .lock()
            .unwrap()
            .push(dispatch.goal.derivation.clone());
        while self
            .block_goals
            .lock()
            .unwrap()
            .contains(&dispatch.goal.derivation)
        {
            if cancel.load(Ordering::SeqCst) {
                self.cancelled
                    .lock()
                    .unwrap()
                    .push(dispatch.goal.derivation.clone());
                return Err("cancelled by coordinator".into());
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        self.valid.lock().unwrap().insert(dispatch.goal.clone());
        Ok(())
    }
}

#[test]
fn auto_cancel_superseded_cancels_orphaned_worker_without_poisoning_and_completes_newer() {
    let temp = tempfile::tempdir().unwrap();
    let config = Config {
        socket: temp.path().join("runtime/coordinator.sock"),
        state_dir: temp.path().join("state"),
        policy: "heal-policy".into(),
        workers: 1,
        queue_limit: 8,
        aging_seconds: 60,
        planning_workers: 1,
        planning_timeout_seconds: 10,
        fence_seconds: 3600,
        healing: HealingConfig {
            auto_cancel_superseded: true,
            cancel_orphaned_workers: true,
            heal_interval_seconds: 1,
            ..HealingConfig::default()
        },
    };
    let backend = Arc::new(CancellableBackend::default());
    backend.block_goals.lock().unwrap().insert("old-drv".into());
    let stop = Arc::new(AtomicBool::new(false));
    let worker = std::thread::spawn({
        let config = config.clone();
        let backend = Arc::clone(&backend);
        let stop = Arc::clone(&stop);
        move || serve(config, backend, stop)
    });
    let client = Client {
        socket: config.socket.clone(),
        policy: config.policy,
    };
    eventually(|| client.call(Command::Inspect).is_ok());

    let mut old = request("old", "atlas");
    old.roots = BTreeSet::from([goal("old-drv")]);
    client.call(Command::Submit(old)).unwrap();
    eventually(|| backend.started.lock().unwrap().as_slice() == ["old-drv"]);

    // Submitting a newer activation for the same target supersedes `old` and
    // cancels its orphaned running worker so `new-drv` runs immediately.
    let mut newer = request("new", "atlas");
    newer.roots = BTreeSet::from([goal("new-drv")]);
    client.call(Command::Submit(newer)).unwrap();

    eventually(|| {
        client.call(Command::Status("new".into())).unwrap().outcome == Some(Outcome::Ready)
    });
    assert_eq!(
        client.call(Command::Status("old".into())).unwrap().outcome,
        Some(Outcome::Cancelled)
    );
    assert_eq!(backend.cancelled.lock().unwrap().as_slice(), ["old-drv"]);

    // The cancelled node was returned to Pending, never poisoned as Failed:
    // a fresh request wanting `old-drv` succeeds once unblocked.
    backend.block_goals.lock().unwrap().remove("old-drv");
    let mut fresh = request("fresh", "murph");
    fresh.roots = BTreeSet::from([goal("old-drv")]);
    client.call(Command::Submit(fresh)).unwrap();
    eventually(|| {
        client
            .call(Command::Status("fresh".into()))
            .unwrap()
            .outcome
            == Some(Outcome::Ready)
    });

    stop.store(true, Ordering::Relaxed);
    worker.join().unwrap().unwrap();
}

#[test]
fn heal_command_reaps_abandoned_held_and_expired_terminal_requests() {
    let mut server = Server::start();
    server.shutdown();
    server.config.healing = HealingConfig {
        held_ttl_seconds: 1,
        terminal_ttl_seconds: 1,
        heal_interval_seconds: 60,
        ..HealingConfig::default()
    };
    server.restart();
    let client = server.client();

    // Register a held request that is never admitted.
    client
        .call(Command::Register(request("abandoned", "murph")))
        .unwrap();
    // Backdate updated_at in journal by restarting with an aged timestamp.
    server.shutdown();
    let journal_path = server.config.state_dir.join("train.json");
    let mut state: Train =
        serde_json::from_reader(std::fs::File::open(&journal_path).unwrap()).unwrap();
    state.touch_request("abandoned", unix_now().saturating_sub(10));
    std::fs::write(&journal_path, serde_json::to_vec(&state).unwrap()).unwrap();
    server.restart();

    // First heal expires the abandoned held request -> Cancelled.
    let reply = client.call(Command::Heal).unwrap();
    let report = reply.healed.expect("missing heal report");
    assert_eq!(report.expired_held, vec!["abandoned"]);
    assert_eq!(
        client
            .call(Command::Status("abandoned".into()))
            .unwrap()
            .outcome,
        Some(Outcome::Cancelled)
    );

    // Backdate the now-terminal request and heal again -> auto-retired and roots pruned.
    server.shutdown();
    let mut state: Train =
        serde_json::from_reader(std::fs::File::open(&journal_path).unwrap()).unwrap();
    state.touch_request("abandoned", unix_now().saturating_sub(10));
    std::fs::write(&journal_path, serde_json::to_vec(&state).unwrap()).unwrap();
    server.restart();

    let reply = client.call(Command::Heal).unwrap();
    let report = reply.healed.expect("missing heal report");
    assert_eq!(report.retired_terminal, vec!["abandoned"]);
    assert!(client.call(Command::Status("abandoned".into())).is_err());
    assert!(
        server
            .backend
            .released_requests
            .lock()
            .unwrap()
            .contains(&"abandoned".to_owned())
    );
}

#[test]
fn coordinator_worker_deadline_and_clean_shutdown_cancel_hung_workers() {
    let temp = tempfile::tempdir().unwrap();
    let config = Config {
        socket: temp.path().join("runtime/coordinator.sock"),
        state_dir: temp.path().join("state"),
        policy: "deadline-policy".into(),
        workers: 1,
        queue_limit: 8,
        aging_seconds: 60,
        planning_workers: 1,
        planning_timeout_seconds: 10,
        fence_seconds: 3600,
        healing: HealingConfig {
            worker_max_seconds: 1,
            heal_interval_seconds: 1,
            ..HealingConfig::default()
        },
    };
    let backend = Arc::new(CancellableBackend::default());
    backend.block_goals.lock().unwrap().insert("hung".into());
    backend
        .block_goals
        .lock()
        .unwrap()
        .insert("shutdown-hung".into());
    let stop = Arc::new(AtomicBool::new(false));
    let worker = std::thread::spawn({
        let config = config.clone();
        let backend = Arc::clone(&backend);
        let stop = Arc::clone(&stop);
        move || serve(config, backend, stop)
    });
    let client = Client {
        socket: config.socket.clone(),
        policy: config.policy.clone(),
    };
    eventually(|| client.call(Command::Inspect).is_ok());

    // 1. Worker deadline terminates hung dispatch cleanly and fails request.
    let mut hung = request("hung-req", "atlas");
    hung.roots = BTreeSet::from([goal("hung")]);
    client.call(Command::Submit(hung)).unwrap();
    eventually(|| {
        matches!(
            client
                .call(Command::Status("hung-req".into()))
                .unwrap()
                .outcome,
            Some(Outcome::Failed(ref msg)) if msg.contains("deadline exceeded")
        )
    });
    stop.store(true, Ordering::Relaxed);
    worker.join().unwrap().unwrap();

    // 2. Clean shutdown cancels an in-flight hung worker immediately instead of
    //    blocking until TimeoutStopSec, and leaves it Pending on disk. Use a
    //    coordinator without a short worker deadline so slow CI scheduling
    //    never races deadline failure against clean shutdown.
    let shutdown_temp = tempfile::tempdir().unwrap();
    let shutdown_config = Config {
        socket: shutdown_temp.path().join("runtime/coordinator.sock"),
        state_dir: shutdown_temp.path().join("state"),
        healing: HealingConfig::default(),
        ..config
    };
    let shutdown_stop = Arc::new(AtomicBool::new(false));
    let shutdown_worker = std::thread::spawn({
        let config = shutdown_config.clone();
        let backend = Arc::clone(&backend);
        let stop = Arc::clone(&shutdown_stop);
        move || serve(config, backend, stop)
    });
    let shutdown_client = Client {
        socket: shutdown_config.socket.clone(),
        policy: shutdown_config.policy.clone(),
    };
    eventually(|| shutdown_client.call(Command::Inspect).is_ok());

    let mut stopping = request("stop-req", "murph");
    stopping.roots = BTreeSet::from([goal("shutdown-hung")]);
    shutdown_client.call(Command::Submit(stopping)).unwrap();
    eventually(|| {
        backend
            .started
            .lock()
            .unwrap()
            .contains(&"shutdown-hung".to_owned())
    });

    let before = Instant::now();
    shutdown_stop.store(true, Ordering::Relaxed);
    shutdown_worker.join().unwrap().unwrap();
    assert!(before.elapsed() < Duration::from_secs(5));

    let state: Train = serde_json::from_reader(
        std::fs::File::open(shutdown_config.state_dir.join("train.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(
        state.nodes[&goal("shutdown-hung")].state,
        NodeState::Pending
    );
}

#[test]
fn timed_out_planner_does_not_starve_unrelated_registrations() {
    let mut server = Server::start();
    server.shutdown();
    server.config.planning_timeout_seconds = 1;
    server.backend.block_plan.store(true, Ordering::Relaxed);
    *server.backend.plan_released.lock().unwrap() = false;
    server.restart();
    let client = server.client();

    let joining = client.clone();
    let hung = std::thread::spawn(move || joining.call(Command::Register(request("m", "murph"))));
    eventually(|| server.backend.plan_entered.load(Ordering::Relaxed));
    assert!(hung.join().unwrap().unwrap_err().contains("deadline"));

    // While murph's timed-out planner is still draining, an unrelated request
    // for atlas still plans and registers cleanly instead of wedging forever.
    client
        .call(Command::Register(request("a", "atlas")))
        .unwrap();
    assert_eq!(
        client.call(Command::Status("a".into())).unwrap().outcome,
        Some(Outcome::Pending)
    );
    client.call(Command::Admit("a".into())).unwrap();
    *server.backend.released.lock().unwrap() = true;
    server.backend.gate.notify_all();
    eventually(|| {
        client.call(Command::Status("a".into())).unwrap().outcome == Some(Outcome::Ready)
    });

    // Release the hung planner so shutdown drains cleanly.
    *server.backend.plan_released.lock().unwrap() = true;
    server.backend.plan_gate.notify_all();
    server.shutdown();
}
