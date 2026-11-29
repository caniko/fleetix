//! Private, builder-local coordinator. Requests contain data, never commands.
//!
//! Disconnect detaches. Cancellation removes one request's interests and lets
//! already-running Nix work finish. A graceful service stop drains workers. On
//! restart, the backend rechecks the store; Nix retains ownership of its own output
//! locks if an old daemon worker outlives the coordinator.

use super::{
    BTreeMap, BTreeSet, Definition, Deserialize, Dispatch, Fence, Goal, Graph, HealReport,
    JOURNAL_VERSION, NodeState, Operation, Outcome, Request, RequestRecord, Serialize, Train,
    VERSION,
};
use fs2::FileExt;
use std::fs::{self, File, OpenOptions};
use std::os::fd::AsRawFd;
use std::os::unix::{
    fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    net::{UnixListener, UnixStream},
};
use std::path::{Path, PathBuf};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
    mpsc,
};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const MAX_FRAME: usize = 1024 * 1024;

mod ipc;
mod journal;
pub mod preparation;
mod wire;

use journal::{Completion, Delta, Journal, WAL, WAL_COMMIT};

/// Prefix clients use to tell a protocol/policy change from an I/O failure.
pub const POLICY_CHANGED: &str = "coordinator protocol or policy changed";

/// Whether a client error, including one wrapped with context, means the
/// coordinator runs another policy or protocol.
pub fn is_policy_changed(error: &str) -> bool {
    error.contains(POLICY_CHANGED)
}

/// Specialist backend owns graph discovery, substitution, GC roots and realization.
pub trait Backend: Send + Sync + 'static {
    /// Side-effect-free identity validation before durable intake. Retention
    /// runs only after the journal owns the request; deterministic malformed
    /// identities must never become recovery obligations. Existing specialist
    /// backends may rely solely on the coordinator's generic validation.
    fn validate_request(&self, _request: &Request) -> Result<(), String> {
        Ok(())
    }
    /// Bounded graph inspection. The coordinator runs this on dedicated planners.
    fn plan(&self, request: &Request) -> Result<Graph, String>;
    fn retain(&self, request: &Request, graph: &Graph) -> Result<(), String>;
    /// Protect every live named output a dispatch may produce, before it runs.
    fn reserve(&self, _outputs: &Graph) -> Result<(), String> {
        Ok(())
    }
    fn valid(&self, goal: &Goal, definition: &Definition) -> Result<bool, String>;
    fn valid_batch(
        &self,
        candidates: &Graph,
        deadline: Option<std::time::Instant>,
    ) -> Result<BTreeSet<Goal>, String> {
        // Optional deadline-bound pre-validation requires a backend that
        // enforces the deadline; the default loop over `valid` is unbounded.
        if deadline.is_some() {
            return Ok(BTreeSet::new());
        }
        let mut valid = BTreeSet::new();
        for (goal, definition) in candidates {
            if self.valid(goal, definition)? {
                valid.insert(goal.clone());
            }
        }
        Ok(valid)
    }
    fn realise(&self, dispatch: &Dispatch) -> Result<(), String>;
    /// Cooperative cancellable realization. Backends that own child process
    /// groups override this so shutdown, orphaned-work pruning, and worker
    /// deadlines terminate hung builds promptly instead of waiting hours.
    fn realise_cancellable(&self, dispatch: &Dispatch, cancel: &AtomicBool) -> Result<(), String> {
        let _ = cancel;
        self.realise(dispatch)
    }
    /// Release only this request's roots; other owners must retain their own pins.
    /// Backends without request-scoped roots conservatively retain them.
    fn release(&self, _request: &Request, _graph: &Graph) -> Result<(), String> {
        Ok(())
    }
    /// Drop roots no journaled request or node still owns. Runs at startup and
    /// after every retirement, so abandoned and shared roots never outlive
    /// their owners.
    fn prune(&self, _train: &Train) -> Result<(), String> {
        Ok(())
    }
}

/// Optional lifecycle auto-healing settings for the build-train coordinator.
///
/// Zero/false values disable each individual guard so existing tests and
/// v2 service contracts retain exact historical behavior until opted in.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HealingConfig {
    /// Auto-cancel abandoned unadmitted (held) requests after this many seconds (`0` disables).
    #[serde(default)]
    pub held_ttl_seconds: u64,
    /// Auto-retire terminal requests and prune their GC roots after this many seconds (`0` disables).
    #[serde(default)]
    pub terminal_ttl_seconds: u64,
    /// Automatically cancel pending activating requests superseded by a newer
    /// activating request for the same target.
    #[serde(default)]
    pub auto_cancel_superseded: bool,
    /// Automatically cancel running workers whose outputs no longer have any
    /// live interested request.
    #[serde(default)]
    pub cancel_orphaned_workers: bool,
    /// Optional coordinator-side hard deadline per worker dispatch (`0` disables).
    #[serde(default)]
    pub worker_max_seconds: u64,
    /// How often the coordinator runs background healing sweeps (`0` defaults to 5 s).
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub heal_interval_seconds: u64,
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "Serde predicates take the field by reference"
)]
fn is_zero_u64(value: &u64) -> bool {
    *value == 0
}

impl HealingConfig {
    /// Whether every auto-healing knob is at its disabled default.
    pub fn is_disabled(&self) -> bool {
        *self == Self::default()
    }

    /// Common-sense production auto-healing defaults for deployed coordinators.
    pub const fn recommended() -> Self {
        Self {
            held_ttl_seconds: 1800,
            terminal_ttl_seconds: 3600,
            auto_cancel_superseded: true,
            cancel_orphaned_workers: true,
            worker_max_seconds: 0,
            heal_interval_seconds: 5,
        }
    }

    fn sweep_interval(&self) -> Duration {
        let secs = if self.heal_interval_seconds == 0 {
            5
        } else {
            self.heal_interval_seconds
        };
        Duration::from_secs(secs)
    }
}

/// Configuration is deployment-owned and immutable for this coordinator lifetime.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub socket: PathBuf,
    pub state_dir: PathBuf,
    pub policy: String,
    pub workers: usize,
    pub queue_limit: usize,
    pub aging_seconds: u64,
    /// Separate bounded capacity for graph preparation, never build-worker slots.
    #[serde(default = "default_planning_workers")]
    pub planning_workers: usize,
    /// Reply deadline. A tardy backend still occupies its slot until it exits.
    #[serde(default = "default_planning_timeout")]
    pub planning_timeout_seconds: u64,
    /// Activation fence lifetime. An expired fence no longer closes dispatch.
    #[serde(default = "default_fence_seconds")]
    pub fence_seconds: u64,
    /// Optional automatic self-healing policy (omitted from JSON when disabled).
    #[serde(default, skip_serializing_if = "HealingConfig::is_disabled")]
    pub healing: HealingConfig,
}

fn default_planning_workers() -> usize {
    1
}
fn default_planning_timeout() -> u64 {
    180
}
fn default_fence_seconds() -> u64 {
    3600
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(
    tag = "operation",
    content = "arguments",
    rename_all = "kebab-case",
    deny_unknown_fields
)]
pub enum Command {
    Submit(Request),
    Register(Request),
    Admit(String),
    Retry(String),
    Retire(String),
    Status(String),
    Cancel(String),
    Fence(String),
    ReleaseFence(String),
    AuthorizeActivation(String),
    Inspect,
    Heal,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Envelope {
    version: u32,
    policy: String,
    command: Command,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Reply {
    pub version: u32,
    pub policy: String,
    pub outcome: Option<Outcome>,
    pub fence: Option<Fence>,
    pub running: usize,
    pub error: Option<String>,
    pub outputs: BTreeMap<Goal, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub healed: Option<Box<HealReport>>,
}

/// Stateless library client. Every reconnect validates protocol and policy.
#[derive(Clone)]
pub struct Client {
    pub socket: PathBuf,
    pub policy: String,
}

impl Client {
    pub fn call(&self, command: Command) -> Result<Reply, String> {
        self.call_until(
            command,
            std::time::Instant::now() + Duration::from_secs(300),
        )
    }

    fn call_until(&self, command: Command, deadline: std::time::Instant) -> Result<Reply, String> {
        self.call_until_stoppable(
            command,
            deadline.min(std::time::Instant::now() + Duration::from_secs(300)),
            None,
        )
    }

    fn call_until_stoppable(
        &self,
        command: Command,
        deadline: std::time::Instant,
        stop: Option<&AtomicBool>,
    ) -> Result<Reply, String> {
        let mut raw = serde_json::to_vec(&Envelope {
            version: VERSION,
            policy: self.policy.clone(),
            command,
        })
        .map_err(|e| e.to_string())?;
        if raw.len() >= MAX_FRAME {
            return Err("request exceeds protocol limit".into());
        }
        raw.push(b'\n');
        let reply: Reply =
            serde_json::from_slice(&ipc::exchange(&self.socket, &raw, deadline, stop)?)
                .map_err(|e| e.to_string())?;
        if reply.version != VERSION || reply.policy != self.policy {
            return Err(POLICY_CHANGED.into());
        }
        if let Some(error) = &reply.error {
            return Err(error.clone());
        }
        Ok(reply)
    }

    /// Await held registration and graph preparation under the caller's explicit
    /// deadline. Delivery failure only detaches; inspect the durable attempt before
    /// retrying, because the coordinator may have accepted it.
    pub fn register_for(
        &self,
        request: Request,
        wait: Duration,
        stop: &AtomicBool,
    ) -> Result<Reply, String> {
        let deadline = std::time::Instant::now()
            .checked_add(wait)
            .ok_or("invalid registration wait duration")?;
        let attempt = request.attempt.clone();
        self.call_until_stoppable(Command::Register(request), deadline, Some(stop))
            .map_err(|error| format!(
                "registration outcome uncertain for request {attempt}; detached; inspect before retry: {error}"
            ))
    }

    pub fn wait(&self, attempt: &str, stop: &AtomicBool) -> Result<Outcome, String> {
        loop {
            if stop.load(Ordering::Relaxed) {
                return Err("detached; construction continues; cancel explicitly".into());
            }
            let outcome = self
                .call_until_stoppable(
                    Command::Status(attempt.into()),
                    std::time::Instant::now() + Duration::from_secs(300),
                    Some(stop),
                )
                .map_err(|error| {
                    format!(
                        "wait failed; detached; construction continues; cancel explicitly: {error}"
                    )
                })?
                .outcome
                .ok_or("missing outcome; detached; construction continues; cancel explicitly")?;
            if outcome != Outcome::Pending {
                return Ok(outcome);
            }
            thread::sleep(Duration::from_millis(100));
        }
    }

    /// Wait under one absolute deadline, including socket delivery. Expiry and
    /// interruption only detach; the durable request must be cancelled explicitly.
    pub fn wait_for(
        &self,
        attempt: &str,
        wait: Duration,
        stop: &AtomicBool,
    ) -> Result<Outcome, String> {
        let deadline = std::time::Instant::now()
            .checked_add(wait)
            .ok_or("invalid completion wait duration")?;
        loop {
            if stop.load(Ordering::Relaxed) {
                return Err("detached; construction continues; cancel explicitly".into());
            }
            if std::time::Instant::now() >= deadline {
                return Err(
                    "wait timed out; detached; construction continues; cancel explicitly".into(),
                );
            }
            let outcome = self
                .call_until_stoppable(
                    Command::Status(attempt.into()),
                    deadline.min(std::time::Instant::now() + Duration::from_secs(300)),
                    Some(stop),
                )
                .map_err(|error| {
                    let reason = if std::time::Instant::now() >= deadline {
                        "wait timed out"
                    } else {
                        "wait failed"
                    };
                    format!(
                        "{reason}; detached; construction continues; cancel explicitly: {error}"
                    )
                })?
                .outcome
                .ok_or("missing outcome; detached; construction continues; cancel explicitly")?;
            if outcome != Outcome::Pending {
                return Ok(outcome);
            }
            thread::sleep(
                deadline
                    .saturating_duration_since(std::time::Instant::now())
                    .min(Duration::from_millis(100)),
            );
        }
    }

    /// Close dispatch atomically before waiting. Timeout leaves the named fence
    /// intact so a disconnected activation cannot accidentally restart builders.
    pub fn drain(&self, attempt: &str, wait: Duration) -> Result<Fence, String> {
        let deadline = std::time::Instant::now()
            .checked_add(wait)
            .ok_or("invalid drain wait duration")?;
        // Zero means inspect-and-fail without waiting for workers. Allow only a
        // bounded control-plane round trip to establish the durable fence.
        let fence_deadline = if wait.is_zero() {
            std::time::Instant::now() + Duration::from_secs(5)
        } else {
            deadline
        };
        let reply = self
            .call_until(Command::Fence(attempt.into()), fence_deadline)
            .map_err(|error| {
                format!(
                    "fence outcome uncertain for request {attempt}; inspect before retry: {error}"
                )
            })?;
        let fence = reply.fence.ok_or("missing fence")?;
        if fence.attempt != attempt {
            return Err("coordinator returned another request's fence".into());
        }
        let mut fence = fence;
        let mut running = reply.running;
        loop {
            // A reply delivered after the deadline proves nothing: dispatch reopened.
            if fence.expires_at <= now() {
                return Err(format!("fence {} expired while draining", fence.token));
            }
            if running == 0 {
                return Ok(fence);
            }
            if std::time::Instant::now() >= deadline {
                return Err(format!(
                    "drain timed out; fence {} retained for request {}",
                    fence.token, attempt
                ));
            }
            thread::sleep(
                deadline
                    .saturating_duration_since(std::time::Instant::now())
                    .min(Duration::from_millis(100)),
            );
            let reply = self
                .call_until(Command::Inspect, deadline)
                .map_err(|error| {
                    format!(
                        "drain failed; fence {} retained for request {attempt}: {error}",
                        fence.token
                    )
                })?;
            // An expired fence reopened dispatch; draining under it proves nothing.
            match reply.fence {
                Some(latest) if latest.token == fence.token => fence = latest,
                _ => return Err(format!("fence {} expired while draining", fence.token)),
            }
            running = reply.running;
        }
    }
}

fn same_uid(stream: &UnixStream) -> Result<(), String> {
    #[cfg(target_os = "linux")]
    {
        let mut credential = libc::ucred {
            pid: 0,
            uid: 0,
            gid: 0,
        };
        let mut size = libc::socklen_t::try_from(size_of::<libc::ucred>()).unwrap();
        // SAFETY: credential and size are writable, correctly sized buffers. The
        // live stream owns the descriptor. getsockopt initializes no references.
        let result = unsafe {
            libc::getsockopt(
                stream.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                (&raw mut credential).cast(),
                &raw mut size,
            )
        };
        if result != 0 || size as usize != size_of::<libc::ucred>() {
            return Err("cannot authenticate coordinator peer".into());
        }
        // SAFETY: geteuid has no preconditions.
        if credential.uid != unsafe { libc::geteuid() } {
            return Err("peer is outside the operator domain".into());
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = stream;
        return Err("coordinator peer authentication requires Linux".into());
    }
    Ok(())
}

fn private_dir(path: &Path) -> Result<(), String> {
    if !path.is_absolute() {
        return Err("coordinator paths must be absolute".into());
    }
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            // SAFETY: geteuid has no preconditions.
            if !metadata.is_dir()
                || metadata.uid() != unsafe { libc::geteuid() }
                || metadata.mode() & 0o077 != 0
            {
                return Err(format!(
                    "{} must be an euid-owned private directory",
                    path.display()
                ));
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            fs::DirBuilder::new()
                .mode(0o700)
                .create(path)
                .map_err(|e| e.to_string())?;
        }
        Err(error) => return Err(error.to_string()),
    }
    Ok(())
}

use std::os::unix::fs::DirBuilderExt;

fn remove_tree(path: &Path) -> Result<(), String> {
    match fs::remove_dir_all(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.to_string()),
    }
}

/// Discard a journal the current coordinator must not inherit, with the
/// scheduling history that only described it. Coordinate roots are pruned
/// after startup by the backend against the fresh journal.
fn discard_journal(config: &Config, detail: &str) -> Result<(), String> {
    eprintln!("build-train: discarding journal: {detail}");
    // History first: the journal and marker are the retry trigger if this stops.
    remove_tree(&config.state_dir.join("archive"))?;
    remove_tree(&config.state_dir.join("rollovers"))?;
    // Journal before marker: always sync snapshot deletion before removing
    // sidecars, even on NotFound, in case an earlier crash unlinked train.json
    // without syncing the directory.
    match fs::remove_file(config.state_dir.join("train.json")) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.to_string()),
    }
    File::open(&config.state_dir)
        .and_then(|dir| dir.sync_all())
        .map_err(|e| e.to_string())?;
    for name in [WAL, WAL_COMMIT, "rollover.json"] {
        match fs::remove_file(config.state_dir.join(name)) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.to_string()),
        }
    }
    File::open(&config.state_dir)
        .and_then(|dir| dir.sync_all())
        .map_err(|e| e.to_string())?;
    private_dir(&config.state_dir.join("archive"))
}

#[derive(Serialize, Deserialize)]
struct Archive {
    version: u32,
    policy: String,
    record: RequestRecord,
    outcome: Outcome,
    graph: Graph,
    roots_released: bool,
}

fn archive_path(config: &Config, attempt: &str) -> PathBuf {
    use sha2::{Digest, Sha256};
    config
        .state_dir
        .join("archive")
        .join(format!("{:x}.json", Sha256::digest(attempt.as_bytes())))
}

fn read_archive(config: &Config, attempt: &str) -> Result<Option<Archive>, String> {
    match File::open(archive_path(config, attempt)) {
        Ok(file) => {
            let archive: Archive = serde_json::from_reader(file).map_err(|e| e.to_string())?;
            if archive.version != VERSION
                || archive.policy != config.policy
                || archive.record.request.attempt != attempt
            {
                return Err("archive identity mismatch".into());
            }
            Ok(Some(archive))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.to_string()),
    }
}

fn save_archive(config: &Config, archive: &Archive) -> Result<(), String> {
    crate::fsutil::atomic_write(
        &archive_path(config, &archive.record.request.attempt),
        &serde_json::to_vec(archive).map_err(|e| e.to_string())?,
    )
    .map_err(|e| e.to_string())
}

fn retire(
    config: &Config,
    journal: &Journal<'_>,
    train: &mut Train,
    backend: &dyn Backend,
    attempt: &str,
) -> Result<Reply, String> {
    let mut archive = if train.requests.contains_key(attempt) {
        let outcome = train.outcome(attempt)?;
        let graph = train.retained_graph(attempt)?;
        let mut next = train.clone();
        let record = next.retire(attempt)?;
        let archive = Archive {
            version: VERSION,
            policy: config.policy.clone(),
            record,
            outcome,
            graph,
            roots_released: false,
        };
        // Evidence first, membership second, roots last. Every interrupted phase is retryable.
        save_archive(config, &archive)?;
        journal.save(&mut next)?;
        *train = next;
        archive
    } else {
        // No request and no archive: already retired or never known. Retirement
        // is idempotent, so this is a successful no-op.
        let Some(archive) = read_archive(config, attempt)? else {
            return Ok(reply(config, train, None, None));
        };
        archive
    };
    if !archive.roots_released {
        backend.release(&archive.record.request, &archive.graph)?;
        archive.roots_released = true;
        save_archive(config, &archive)?;
    }
    backend.prune(train)?;
    // The archive only makes Retire idempotent until its cleanup is durable;
    // after that it is redundant history, not recovery evidence.
    match fs::remove_file(archive_path(config, attempt)) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.to_string()),
    }
    Ok(archive_reply(config, train, &archive))
}

/// Outputs a dispatch may produce: substitution fetches only the requested
/// output; a build makes every named output of its derivation.
fn reservation(train: &Train, goal: &Goal, definition: &Definition) -> Graph {
    if definition.operation == Operation::Restore {
        return Graph::from([(goal.clone(), definition.clone())]);
    }
    train
        .nodes
        .iter()
        .filter(|(sibling, _)| sibling.derivation == goal.derivation)
        .map(|(sibling, node)| (sibling.clone(), node.definition.clone()))
        .collect()
}

fn archive_reply(config: &Config, train: &Train, archive: &Archive) -> Reply {
    let mut result = reply(config, train, Some(archive.outcome.clone()), None);
    result.outputs = archive
        .record
        .request
        .roots
        .iter()
        .filter_map(|goal| {
            archive
                .graph
                .get(goal)
                .map(|d| (goal.clone(), d.output_path.clone()))
        })
        .collect();
    result
}

struct Planner {
    worker: thread::JoinHandle<()>,
    started: std::time::Instant,
    timed_out: bool,
}

enum Preparation {
    Planned(Result<Graph, String>),
    Retained(Result<BTreeSet<Goal>, String>),
}

fn queue_reply(
    outgoing: &mut Vec<ipc::Outgoing>,
    stream: UnixStream,
    result: &Reply,
) -> Result<(), String> {
    outgoing.push(ipc::Outgoing::new(stream, wire::encode(result)?));
    Ok(())
}

fn flush_waiters(
    config: &Config,
    train: &Train,
    waiters: &mut BTreeMap<String, Vec<UnixStream>>,
    outgoing: &mut Vec<ipc::Outgoing>,
    attempt: &str,
) -> Result<(), String> {
    if let Some(streams) = waiters.remove(attempt) {
        let outcome = train.outcome(attempt)?;
        let mut result = reply(config, train, Some(outcome.clone()), Some(attempt));
        if let Outcome::Failed(error) = outcome {
            result.error = Some(error);
        }
        for stream in streams {
            queue_reply(outgoing, stream, &result)?;
        }
    }
    Ok(())
}

/// Run one exclusive coordinator. No evaluation lease is held by this service.
#[expect(
    clippy::needless_pass_by_value,
    reason = "keep the owned coordinator entry point for callers that move their inputs into a thread"
)]
pub fn serve(
    config: Config,
    backend: Arc<dyn Backend>,
    stop: Arc<AtomicBool>,
) -> Result<(), String> {
    use std::os::unix::fs::FileTypeExt;

    if config.workers == 0
        || config.workers > 64
        || config.queue_limit == 0
        || config.policy.is_empty()
        || config.policy.len() > wire::FIELD_LIMIT
        || !(1..=16).contains(&config.planning_workers)
        || !(1..=86_400).contains(&config.planning_timeout_seconds)
        || !(1..=86_400).contains(&config.fence_seconds)
    {
        return Err("invalid coordinator capacity or policy".into());
    }
    private_dir(&config.state_dir)?;
    private_dir(&config.state_dir.join("archive"))?;
    private_dir(config.socket.parent().ok_or("socket has no parent")?)?;
    let lease = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(config.state_dir.join("coordinator.lock"))
        .map_err(|e| e.to_string())?;
    lease
        .try_lock_exclusive()
        .map_err(|e| format!("coordinator lease held: {e}"))?;
    let socket_lease = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(config.socket.with_extension("lock"))
        .map_err(|e| e.to_string())?;
    socket_lease
        .try_lock_exclusive()
        .map_err(|e| format!("coordinator socket lease held: {e}"))?;
    // Crash-only startup: a journal is a cache of scheduling state, so a
    // journal from another protocol or policy, an unparsable one, or an
    // interrupted handover marker is discarded rather than repaired. Nix still
    // deduplicates the store outputs the old journal used to root.
    let handover = config
        .state_dir
        .join("rollover.json")
        .try_exists()
        .map_err(|e| e.to_string())?;
    let persisted = match fs::read(config.state_dir.join("train.json")) {
        Ok(raw) => {
            Some(serde_json::from_slice::<Train>(&raw).map_err(|e| format!("unparsable: {e}")))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error.to_string()),
    };
    let journal = Journal::new(&config.state_dir);
    let mut train = match persisted {
        Some(Ok(mut train))
            if !handover
                && train.version == JOURNAL_VERSION
                && train.policy == config.policy
                && train.aging_seconds == config.aging_seconds =>
        {
            match journal::replay(&config.state_dir, &mut train) {
                Ok(()) => train,
                Err(e) if e.kind() == std::io::ErrorKind::InvalidData => {
                    discard_journal(&config, &format!("unparsable WAL: {e}"))?;
                    Train::new(config.policy.clone(), config.aging_seconds)
                }
                Err(e) => return Err(format!("read build-train WAL: {e}")),
            }
        }
        Some(Ok(old)) => {
            discard_journal(
                &config,
                &format!(
                    "version {}, policy {}, {} requests, fence {}",
                    old.version,
                    old.policy,
                    old.requests.len(),
                    old.fence
                        .as_ref()
                        .map_or("none", |fence| fence.token.as_str())
                ),
            )?;
            Train::new(config.policy.clone(), config.aging_seconds)
        }
        Some(Err(error)) => {
            discard_journal(&config, &error)?;
            Train::new(config.policy.clone(), config.aging_seconds)
        }
        None if handover
            || config
                .state_dir
                .join(WAL)
                .try_exists()
                .map_err(|e| e.to_string())?
            || config
                .state_dir
                .join(WAL_COMMIT)
                .try_exists()
                .map_err(|e| e.to_string())? =>
        {
            discard_journal(&config, "rollover marker or WAL without snapshot")?;
            Train::new(config.policy.clone(), config.aging_seconds)
        }
        None => Train::new(config.policy.clone(), config.aging_seconds),
    };
    // Legacy offline-handover history has no remaining reader.
    remove_tree(&config.state_dir.join("rollovers"))?;
    train.expire_fence(now());
    for (attempt, record) in &train.requests {
        let graph = train.retained_graph(attempt)?;
        backend.retain(&record.request, &graph)?;
    }
    // An interrupted dispatch's Nix worker may still finish after reconcile
    // returns its node to pending; keep its outputs reserved.
    let interrupted: Graph = train
        .nodes
        .iter()
        .filter(|(_, node)| matches!(node.state, NodeState::Running { .. }))
        .flat_map(|(goal, node)| reservation(&train, goal, &node.definition))
        .collect();
    if !interrupted.is_empty() {
        backend.reserve(&interrupted)?;
    }
    let candidates = train
        .nodes
        .iter()
        .map(|(goal, node)| (goal.clone(), node.definition.clone()))
        .collect();
    let valid = backend.valid_batch(&candidates, None)?;
    train.reconcile(&valid);
    train.touch_missing_timestamps(now());
    journal.save(&mut train)?;
    backend.prune(&train)?;
    if config.socket.exists() {
        if UnixStream::connect(&config.socket).is_ok() {
            return Err("a live coordinator already owns this socket".into());
        }
        let metadata = fs::symlink_metadata(&config.socket).map_err(|e| e.to_string())?;
        if !metadata.file_type().is_socket() {
            return Err("refusing to replace a non-socket endpoint".into());
        }
        fs::remove_file(&config.socket).map_err(|e| e.to_string())?;
    }
    let listener = UnixListener::bind(&config.socket).map_err(|e| e.to_string())?;
    fs::set_permissions(&config.socket, fs::Permissions::from_mode(0o600))
        .map_err(|e| e.to_string())?;
    listener.set_nonblocking(true).map_err(|e| e.to_string())?;
    let _ = crate::healing::sd_notify("READY=1");
    let (completed_tx, completed_rx) =
        mpsc::channel::<(Dispatch, Result<(), String>, BTreeSet<Goal>)>();
    let (planned_tx, planned_rx) = mpsc::channel::<(String, Preparation)>();
    let mut planners: BTreeMap<String, Planner> = BTreeMap::new();
    let mut waiters: BTreeMap<String, Vec<UnixStream>> = BTreeMap::new();
    let mut incoming = Vec::<ipc::Incoming>::new();
    let mut outgoing = Vec::<ipc::Outgoing>::new();
    let mut workers: Vec<ActiveWorker> = Vec::new();
    let mut last_heal = std::time::Instant::now();
    let mut last_watchdog = std::time::Instant::now();
    let mut shutdown_signalled = false;
    while !stop.load(Ordering::Relaxed) || train.running() != 0 || !planners.is_empty() {
        if last_watchdog.elapsed() >= Duration::from_secs(15) {
            let _ = crate::healing::sd_notify("WATCHDOG=1");
            last_watchdog = std::time::Instant::now();
        }
        if stop.load(Ordering::Relaxed) && !shutdown_signalled {
            shutdown_signalled = true;
            let _ = crate::healing::sd_notify("STOPPING=1");
            for worker in &mut workers {
                worker.cancel.store(true, Ordering::SeqCst);
                worker.cancelled_by_coordinator = true;
            }
        }
        // A fence must never outlive its owner's deadline and block dispatch.
        if train.expire_fence(now()) {
            journal.save(&mut train)?;
        }
        if !stop.load(Ordering::Relaxed) && last_heal.elapsed() >= config.healing.sweep_interval() {
            let _ = heal_train(
                &config,
                &journal,
                &mut train,
                backend.as_ref(),
                &planners,
                &mut workers,
            )?;
            last_heal = std::time::Instant::now();
        }
        if !stop.load(Ordering::Relaxed) && config.healing.worker_max_seconds > 0 {
            let limit = Duration::from_secs(config.healing.worker_max_seconds);
            for worker in &mut workers {
                if !worker.cancelled_by_coordinator
                    && !worker.timed_out_by_coordinator
                    && worker.started.elapsed() >= limit
                {
                    worker.cancel.store(true, Ordering::SeqCst);
                    worker.timed_out_by_coordinator = true;
                }
            }
        }
        while let Ok((attempt, receipt)) = planned_rx.try_recv() {
            let planner = planners.remove(&attempt).ok_or("unknown planner receipt")?;
            let _ = planner.worker.join();
            let mut next = train.clone();
            if !planner.timed_out && !next.requests[&attempt].cancelled {
                let result = match receipt {
                    Preparation::Planned(result) => result.and_then(|graph| {
                        let request = next.requests[&attempt].request.clone();
                        next.submit(request.clone(), graph.clone(), now())?;
                        // Journal the complete ownership closure before retention can
                        // create even one root. Keep dispatch held until retention
                        // succeeds; cancellation, timeout, panic and restart can all
                        // retire partial roots using this version-2 journal evidence.
                        next.requests
                            .get_mut(&attempt)
                            .ok_or("missing request")?
                            .prepared = false;
                        journal.save(&mut next)?;
                        let restore_candidates: Graph = next
                            .needed(&request.roots)
                            .into_iter()
                            .filter_map(|goal| {
                                let node = &next.nodes[&goal];
                                (node.definition.operation == Operation::Restore
                                    && node.state == NodeState::Pending)
                                    .then(|| (goal, node.definition.clone()))
                            })
                            .collect();
                        let backend = Arc::clone(&backend);
                        let tx = planned_tx.clone();
                        let id = attempt.clone();
                        let plan_deadline =
                            planner.started + Duration::from_secs(config.planning_timeout_seconds);
                        let reserve =
                            Duration::from_secs((config.planning_timeout_seconds / 5).min(15));
                        let worker = thread::spawn(move || {
                            let result =
                                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                    backend.retain(&request, &graph)?;
                                    if restore_candidates.is_empty() {
                                        return Ok(BTreeSet::new());
                                    }
                                    let now = std::time::Instant::now();
                                    let budget = plan_deadline
                                        .saturating_duration_since(now)
                                        .saturating_sub(reserve)
                                        .min(Duration::from_secs(30));
                                    if budget.is_zero() {
                                        return Ok(BTreeSet::new());
                                    }
                                    backend.valid_batch(&restore_candidates, Some(now + budget))
                                }))
                                .unwrap_or_else(|_| Err("backend retention panicked".into()));
                            let _ = tx.send((id, Preparation::Retained(result)));
                        });
                        planners.insert(
                            attempt.clone(),
                            Planner {
                                worker,
                                started: planner.started,
                                timed_out: false,
                            },
                        );
                        Ok(())
                    }),
                    Preparation::Retained(result) => result.and_then(|valid| {
                        let pending_before: BTreeSet<String> =
                            if config.healing.terminal_ttl_seconds > 0 {
                                next.requests
                                    .keys()
                                    .filter(|id| {
                                        *id != &attempt
                                            && next.outcome(id).ok() == Some(Outcome::Pending)
                                    })
                                    .cloned()
                                    .collect()
                            } else {
                                BTreeSet::new()
                            };
                        for goal in valid {
                            if let Some(node) = next.nodes.get_mut(&goal) {
                                if node.state == NodeState::Pending {
                                    node.state = NodeState::Complete;
                                }
                            }
                        }
                        let ts = now();
                        for id in pending_before {
                            if next
                                .outcome(&id)
                                .is_ok_and(|outcome| outcome != Outcome::Pending)
                            {
                                next.touch_request(&id, ts);
                            }
                        }
                        let record = next.requests.get_mut(&attempt).ok_or("missing request")?;
                        record.prepared = true;
                        record.updated_at = ts;
                        Ok(())
                    }),
                };
                journal.check()?;
                if let Err(error) = result {
                    next = train.clone();
                    next.preparation_failed(&attempt, error)?;
                    next.touch_request(&attempt, now());
                }
                if !planners.contains_key(&attempt) {
                    journal.save(&mut next)?;
                }
                train = next;
            }
            if !planners.contains_key(&attempt) {
                flush_waiters(&config, &train, &mut waiters, &mut outgoing, &attempt)?;
            }
        }
        for (attempt, planner) in &mut planners {
            if !planner.timed_out
                && planner.started.elapsed() >= Duration::from_secs(config.planning_timeout_seconds)
            {
                planner.timed_out = true;
                train.preparation_failed(
                    attempt,
                    "graph preparation deadline exceeded; retry after the planner exits".into(),
                )?;
                train.touch_request(attempt, now());
                journal.save(&mut train)?;
                flush_waiters(&config, &train, &mut waiters, &mut outgoing, attempt)?;
            }
        }
        // Journal one delta per turn, not one snapshot per worker.
        let mut completion = Completion::default();
        let mut failed = false;
        let mut receipts = completed_rx.try_iter().peekable();
        let pending_before: BTreeSet<String> =
            if config.healing.terminal_ttl_seconds > 0 && receipts.peek().is_some() {
                train
                    .requests
                    .keys()
                    .filter(|id| train.outcome(id).ok() == Some(Outcome::Pending))
                    .cloned()
                    .collect()
            } else {
                BTreeSet::new()
            };
        for (dispatch, result, valid) in receipts {
            let live = train.nodes.get(&dispatch.goal).is_some_and(|node| {
                node.state
                    == (NodeState::Running {
                        serial: dispatch.serial,
                    })
            });
            let worker_state = workers
                .iter()
                .position(|w| {
                    w.dispatch.goal == dispatch.goal && w.dispatch.serial == dispatch.serial
                })
                .map(|index| workers.remove(index));
            let (cancelled_by_coordinator, timed_out_by_coordinator) = match worker_state {
                Some(worker) => {
                    let _ = worker.handle.join();
                    (
                        worker.cancelled_by_coordinator,
                        worker.timed_out_by_coordinator,
                    )
                }
                None => (false, false),
            };
            if result.is_err() && cancelled_by_coordinator && !valid.contains(&dispatch.goal) {
                // Coordinator-initiated teardown (shutdown or orphaned work)
                // returns the node to Pending rather than poisoning shared work.
                train.requeue_cancelled(&dispatch);
            } else {
                let final_result = if timed_out_by_coordinator {
                    match result {
                        Ok(()) => Ok(()),
                        Err(err) => Err(format!("coordinator worker deadline exceeded: {err}")),
                    }
                } else {
                    result
                };
                failed |= final_result.is_err();
                completion
                    .captured_failures
                    .extend(train.finish_with_failures(&dispatch, final_result));
            }
            if live {
                completion.updates.insert(
                    dispatch.goal.clone(),
                    train.nodes[&dispatch.goal].state.clone(),
                );
            }
            // One native builder may have produced multiple selected outputs.
            // Store evidence, rather than the worker's exit code, satisfies them.
            for goal in valid {
                if let Some(node) = train.nodes.get_mut(&goal) {
                    node.state = NodeState::Complete;
                    completion.updates.insert(goal, NodeState::Complete);
                }
            }
        }
        if !completion.updates.is_empty() {
            if !pending_before.is_empty() {
                let ts = now();
                for id in pending_before {
                    if train
                        .outcome(&id)
                        .is_ok_and(|outcome| outcome != Outcome::Pending)
                    {
                        train.touch_request(&id, ts);
                        completion.touched_requests.insert(id, ts);
                    }
                }
            }
            journal.append(&mut train, Delta::Completed(completion))?;
        }
        if failed {
            // A failed realisation may still have fetched other live
            // outputs; nothing else checks them until their own dispatch.
            backend.prune(&train)?;
        }
        outgoing.retain_mut(ipc::Outgoing::pending);
        waiters.retain(|_, streams| {
            streams.retain(ipc::connected);
            !streams.is_empty()
        });
        if !stop.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((stream, _)) => {
                    let connections = incoming.len()
                        + outgoing.len()
                        + waiters.values().map(Vec::len).sum::<usize>();
                    if connections < ipc::MAX_CONNECTIONS {
                        if let Ok(connection) = ipc::Incoming::new(stream) {
                            incoming.push(connection);
                        }
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(error) => return Err(error.to_string()),
            }
            let mut pending = Vec::new();
            for mut connection in incoming.drain(..) {
                let raw = match connection.receive() {
                    Ok(Some(raw)) => raw,
                    Ok(None) => {
                        pending.push(connection);
                        continue;
                    }
                    Err(_) => continue,
                };
                let result = serde_json::from_slice::<Envelope>(&raw)
                    .map_err(|e| e.to_string())
                    .and_then(|envelope| {
                        if envelope.version != VERSION {
                            return Err(
                                "incompatible coordinator protocol or execution policy".into()
                            );
                        }
                        if envelope.policy != config.policy {
                            return Err(
                                "incompatible coordinator execution policy; a foreign journal is discarded at startup".into(),
                            );
                        }
                        if matches!(envelope.command, Command::Heal) {
                            let report = heal_train(
                                &config,
                                &journal,
                                &mut train,
                                backend.as_ref(),
                                &planners,
                                &mut workers,
                            )?;
                            let mut response = reply(&config, &train, None, None);
                            response.healed = Some(Box::new(report));
                            return Ok((response, None));
                        }
                        let subject = match &envelope.command {
                            Command::Submit(request) | Command::Register(request) => {
                                Some(request.attempt.clone())
                            }
                            _ => None,
                        };
                        if let Command::Retry(attempt) | Command::Retire(attempt) =
                            &envelope.command
                        {
                            if planners.contains_key(attempt) {
                                return Err("request graph planner has not exited".into());
                            }
                        }
                        if subject.as_ref().is_some_and(|id| {
                            waiters.get(id).is_some_and(|streams| streams.len() >= 8)
                        }) {
                            return Err("too many waiting registration clients".into());
                        }
                        let is_cancel = matches!(envelope.command, Command::Cancel(_));
                        let is_intake = matches!(
                            envelope.command,
                            Command::Submit(_) | Command::Register(_)
                        );
                        let applied =
                            apply(&config, &journal, &mut train, backend.as_ref(), envelope.command)?;
                        if is_intake && config.healing.auto_cancel_superseded {
                            let cancelled = train.cancel_superseded(now());
                            if !cancelled.is_empty() {
                                journal.save_live(&mut train)?;
                                if config.healing.cancel_orphaned_workers {
                                    cancel_orphaned_workers(&train, &mut workers);
                                }
                            }
                        } else if is_cancel && config.healing.cancel_orphaned_workers {
                            cancel_orphaned_workers(&train, &mut workers);
                        }
                        Ok((applied, subject))
                    });
                journal.check()?;
                let mut endpoint = Some(connection.stream);
                let reply = match result {
                    Ok((result, subject)) => {
                        if let Some(attempt) = subject {
                            let record = &train.requests[&attempt];
                            if !record.prepared && train.outcome(&attempt)? == Outcome::Pending {
                                waiters
                                    .entry(attempt)
                                    .or_default()
                                    .push(endpoint.take().ok_or("missing registration endpoint")?);
                            }
                        }
                        result
                    }
                    Err(error) => Reply {
                        version: VERSION,
                        policy: config.policy.clone(),
                        outcome: None,
                        fence: train.fence.clone(),
                        running: train.running(),
                        error: Some(error),
                        outputs: BTreeMap::new(),
                        healed: None,
                    },
                };
                if let Some(stream) = endpoint {
                    queue_reply(&mut outgoing, stream, &reply)?;
                }
            }
            incoming = pending;
            for attempt in waiters.keys().cloned().collect::<Vec<_>>() {
                if train.requests[&attempt].prepared || train.outcome(&attempt)? != Outcome::Pending
                {
                    flush_waiters(&config, &train, &mut waiters, &mut outgoing, &attempt)?;
                }
            }
            // A timed-out planner stays in `planners` to block premature Retry/Retire
            // of its own attempt, but must not permanently starve unrelated requests.
            let planner_cap = config
                .planning_workers
                .saturating_mul(2)
                .max(config.planning_workers);
            while planners
                .values()
                .filter(|planner| !planner.timed_out)
                .count()
                < config.planning_workers
                && planners.len() < planner_cap
            {
                let attempt = train
                    .requests
                    .iter()
                    .filter(|(id, record)| {
                        !record.prepared
                            && !planners.contains_key(*id)
                            && train.outcome(id).ok() == Some(Outcome::Pending)
                    })
                    .min_by_key(|(_, record)| record.sequence)
                    .map(|(id, _)| id.clone());
                let Some(attempt) = attempt else {
                    break;
                };
                let request = train.requests[&attempt].request.clone();
                let backend = Arc::clone(&backend);
                let tx = planned_tx.clone();
                let id = attempt.clone();
                let worker = thread::spawn(move || {
                    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        let graph = backend.plan(&request)?;
                        if graph.len() > 200_000 {
                            return Err("backend graph limit exceeded".into());
                        }
                        wire::validate_outputs(&request, &graph)?;
                        Ok(graph)
                    }))
                    .unwrap_or_else(|_| Err("backend planner panicked".into()));
                    let _ = tx.send((id, Preparation::Planned(result)));
                });
                planners.insert(
                    attempt,
                    Planner {
                        worker,
                        started: std::time::Instant::now(),
                        timed_out: false,
                    },
                );
            }
            let mut dispatches = Vec::new();
            for _ in train.running()..config.workers {
                let Some(dispatch) = train.dispatch(now())? else {
                    break;
                };
                dispatches.push(dispatch);
            }
            if !dispatches.is_empty() {
                // Every receipt in the batch is durable before any worker starts.
                journal.append(
                    &mut train,
                    Delta::Dispatched {
                        nodes: dispatches
                            .iter()
                            .map(|work| (work.goal.clone(), work.serial))
                            .collect(),
                    },
                )?;
            }
            for dispatch in dispatches {
                let backend = Arc::clone(&backend);
                let tx = completed_tx.clone();
                let cancel = Arc::new(AtomicBool::new(false));
                let worker_cancel = Arc::clone(&cancel);
                let siblings: Graph = train
                    .nodes
                    .iter()
                    .filter(|(goal, _)| goal.derivation == dispatch.goal.derivation)
                    .map(|(goal, node)| (goal.clone(), node.definition.clone()))
                    .collect();
                let reserved = reservation(&train, &dispatch.goal, &dispatch.definition);
                let tracked_dispatch = dispatch.clone();
                let handle = thread::spawn(move || {
                    let (result, valid) =
                        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            let mut result = backend.reserve(&reserved).and_then(|()| {
                                backend.realise_cancellable(&dispatch, &worker_cancel)
                            });
                            let mut valid = BTreeSet::new();
                            for (goal, definition) in siblings {
                                match backend.valid(&goal, &definition) {
                                    Ok(true) => {
                                        valid.insert(goal);
                                    }
                                    Ok(false) => {}
                                    Err(error) => result = Err(error),
                                }
                            }
                            if result.is_ok() && !valid.contains(&dispatch.goal) {
                                result =
                                    Err("backend returned success without valid output evidence"
                                        .into());
                            }
                            (result, valid)
                        }))
                        .unwrap_or_else(|_| {
                            (Err("backend worker panicked".into()), BTreeSet::new())
                        });
                    let _ = tx.send((dispatch, result, valid));
                });
                workers.push(ActiveWorker {
                    dispatch: tracked_dispatch,
                    handle,
                    cancel,
                    started: std::time::Instant::now(),
                    cancelled_by_coordinator: false,
                    timed_out_by_coordinator: false,
                });
            }
        }
        thread::sleep(Duration::from_millis(10));
    }
    journal.compact(&mut train)?;
    for attempt in waiters.keys().cloned().collect::<Vec<_>>() {
        flush_waiters(&config, &train, &mut waiters, &mut outgoing, &attempt)?;
    }
    while !outgoing.is_empty() {
        outgoing.retain_mut(ipc::Outgoing::pending);
        thread::sleep(Duration::from_millis(10));
    }
    for worker in workers {
        let _ = worker.handle.join();
    }
    // The lease anchor is deliberately retained.
    fs::remove_file(&config.socket).map_err(|e| e.to_string())?;
    // A concurrent fork can temporarily inherit even CLOEXEC descriptions.
    // After draining and removing the endpoint, release our kernel locks
    // explicitly so those copies cannot delay a legitimate service restart.
    FileExt::unlock(&socket_lease).map_err(|e| e.to_string())?;
    FileExt::unlock(&lease).map_err(|e| e.to_string())?;
    Ok(())
}

struct ActiveWorker {
    dispatch: Dispatch,
    handle: thread::JoinHandle<()>,
    cancel: Arc<AtomicBool>,
    started: std::time::Instant,
    cancelled_by_coordinator: bool,
    timed_out_by_coordinator: bool,
}

fn cancel_orphaned_workers(train: &Train, workers: &mut [ActiveWorker]) -> usize {
    let mut cancelled = 0;
    for worker in workers.iter_mut() {
        if !worker.cancelled_by_coordinator
            && !worker.timed_out_by_coordinator
            && !train.has_live_interest(&worker.dispatch.goal)
        {
            worker.cancel.store(true, Ordering::SeqCst);
            worker.cancelled_by_coordinator = true;
            cancelled += 1;
        }
    }
    cancelled
}

fn heal_train(
    config: &Config,
    journal: &Journal<'_>,
    train: &mut Train,
    backend: &dyn Backend,
    planners: &BTreeMap<String, Planner>,
    workers: &mut [ActiveWorker],
) -> Result<HealReport, String> {
    let ts = now();
    let mut report = HealReport::default();
    let mut mutated = false;

    if train.expire_fence(ts) {
        report.expired_fences += 1;
        mutated = true;
    }
    if config.healing.auto_cancel_superseded {
        let cancelled = train.cancel_superseded(ts);
        if !cancelled.is_empty() {
            report.cancelled_superseded = cancelled;
            mutated = true;
        }
    }
    if config.healing.held_ttl_seconds > 0 {
        let expired = train.expire_held(ts, config.healing.held_ttl_seconds);
        if !expired.is_empty() {
            report.expired_held = expired;
            mutated = true;
        }
    }
    if mutated {
        journal.save_live(train)?;
    }
    if config.healing.terminal_ttl_seconds > 0 {
        let to_retire: Vec<String> = train
            .expired_terminal(ts, config.healing.terminal_ttl_seconds)
            .into_iter()
            .filter(|id| !planners.contains_key(id))
            .collect();
        for id in to_retire {
            if retire(config, journal, train, backend, &id).is_ok() {
                report.retired_terminal.push(id);
            }
            journal.check()?;
        }
    }
    if config.healing.cancel_orphaned_workers {
        report.cancelled_orphan_dispatches = cancel_orphaned_workers(train, workers);
    }
    if config.healing.worker_max_seconds > 0 {
        let limit = Duration::from_secs(config.healing.worker_max_seconds);
        for worker in workers.iter_mut() {
            if !worker.cancelled_by_coordinator
                && !worker.timed_out_by_coordinator
                && worker.started.elapsed() >= limit
            {
                worker.cancel.store(true, Ordering::SeqCst);
                worker.timed_out_by_coordinator = true;
                report.timed_out_dispatches += 1;
            }
        }
    }
    Ok(report)
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn apply(
    config: &Config,
    journal: &Journal<'_>,
    train: &mut Train,
    backend: &dyn Backend,
    command: Command,
) -> Result<Reply, String> {
    // Polling must not clone/rewrite a large graph or contend with worker IO.
    match &command {
        Command::Inspect => return Ok(reply(config, train, None, None)),
        Command::Status(attempt) => {
            if !train.requests.contains_key(attempt) {
                return read_archive(config, attempt)?
                    .map(|archive| archive_reply(config, train, &archive))
                    .ok_or("unknown request".into());
            }
            return Ok(reply(
                config,
                train,
                Some(train.outcome(attempt)?),
                Some(attempt),
            ));
        }
        Command::AuthorizeActivation(attempt) => {
            train.authorize_activation(attempt)?;
            return Ok(reply(config, train, None, None));
        }
        Command::Retire(attempt) => return retire(config, journal, train, backend, attempt),
        _ => {}
    }
    // Failed persistence never makes a new operation visible to dispatch.
    let mut next = train.clone();
    let mut outcome = None;
    let held = matches!(&command, Command::Register(_));
    let subject = match &command {
        Command::Submit(request) | Command::Register(request) => Some(request.attempt.clone()),
        Command::Status(attempt) | Command::Cancel(attempt) => Some(attempt.clone()),
        _ => None,
    };
    match command {
        Command::Submit(request) | Command::Register(request) => {
            if [&request.attempt, &request.target, &request.source]
                .iter()
                .any(|field| field.len() > wire::FIELD_LIMIT)
            {
                return Err("request identity exceeds protocol limit".into());
            }
            if !next.requests.contains_key(&request.attempt)
                && active_requests(&next)? >= config.queue_limit
            {
                return Err("coordinator request limit reached".into());
            }
            if let Some(record) = next.requests.get(&request.attempt) {
                if record.request != request {
                    return Err("attempt has a different frozen identity".into());
                }
            } else {
                if read_archive(config, &request.attempt)?.is_some() {
                    return Err(
                        "retired attempt cannot be resubmitted; use a new attempt identity".into(),
                    );
                }
                backend.validate_request(&request)?;
                next.register(request.clone(), !held)?;
                next.touch_request(&request.attempt, now());
                // Intake owns source/derivation roots too. Validate and journal
                // its immutable identity before retention can create any root;
                // a partial retention failure remains a known terminal request.
                journal.save(&mut next)?;
                *train = next.clone();
                if let Err(error) = backend.retain(&request, &Graph::new()) {
                    next.preparation_failed(&request.attempt, error.clone())?;
                    next.touch_request(&request.attempt, now());
                    journal.save(&mut next)?;
                    *train = next;
                    return Err(error);
                }
                return Ok(reply(
                    config,
                    train,
                    Some(train.outcome(&request.attempt)?),
                    Some(&request.attempt),
                ));
            }
            outcome = Some(next.outcome(&request.attempt)?);
        }
        Command::Status(attempt) => outcome = Some(next.outcome(&attempt)?),
        Command::Admit(attempt) => {
            next.admit(&attempt)?;
            next.touch_request(&attempt, now());
        }
        Command::Retry(attempt) => {
            if next.outcome(&attempt)? != Outcome::Pending
                && active_requests(&next)? >= config.queue_limit
            {
                return Err("coordinator request limit reached".into());
            }
            backend.retain(
                &next.requests[&attempt].request,
                &next.retained_graph(&attempt)?,
            )?;
            next.retry(&attempt)?;
            next.touch_request(&attempt, now());
        }
        Command::Cancel(attempt) => {
            next.cancel(&attempt)?;
            next.touch_request(&attempt, now());
            outcome = Some(next.outcome(&attempt)?);
        }
        Command::Fence(attempt) => {
            next.fence(&attempt, now(), config.fence_seconds)?;
        }
        Command::ReleaseFence(token) => next.release_fence(&token)?,
        Command::AuthorizeActivation(attempt) => next.authorize_activation(&attempt)?,
        Command::Inspect => {}
        Command::Retire(_) | Command::Heal => unreachable!("handled before mutation"),
    }
    journal.save(&mut next)?;
    *train = next;
    Ok(reply(config, train, outcome, subject.as_deref()))
}

fn active_requests(train: &Train) -> Result<usize, String> {
    train
        .requests
        .keys()
        .map(|id| train.outcome(id))
        .collect::<Result<Vec<_>, _>>()
        .map(|outcomes| {
            outcomes
                .into_iter()
                .filter(|outcome| *outcome == Outcome::Pending)
                .count()
        })
}

fn reply(config: &Config, train: &Train, outcome: Option<Outcome>, subject: Option<&str>) -> Reply {
    let outputs = subject
        .and_then(|id| train.requests.get(id))
        .filter(|record| record.prepared)
        .map(|record| {
            record
                .request
                .roots
                .iter()
                .filter_map(|goal| {
                    train
                        .nodes
                        .get(goal)
                        .map(|node| (goal.clone(), node.definition.output_path.clone()))
                })
                .collect()
        })
        .unwrap_or_default();
    Reply {
        version: VERSION,
        policy: config.policy.clone(),
        outcome,
        fence: train.fence.clone(),
        running: train.running(),
        error: None,
        outputs,
        healed: None,
    }
}
