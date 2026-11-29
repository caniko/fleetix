//! Native Nix integration over the shared construction engine. Publication,
//! live admission checks and host activation remain caller-owned.
use super::{
    BTreeMap, BTreeSet, Definition, Dispatch, Goal, Graph, Operation, Request, Train,
    execution_goals,
    runtime::{self, Backend, Client, Config},
};
use nix_manager_core::build::frontier::{Native, Node as NativeNode, Output};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::sync::{Arc, atomic::AtomicBool};

/// Deployment-generated client contract; contains no credentials.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Connection {
    pub builder: String,
    pub socket: PathBuf,
    pub policy: String,
    pub preparation_dir: PathBuf,
    pub gc_roots: PathBuf,
}

impl Connection {
    /// An absent default permits standalone operation. Explicit, malformed,
    /// dangling or mismatched contracts fail closed.
    pub fn discover(
        builder: &str,
        explicit: Option<&Path>,
        default: &Path,
    ) -> Result<Option<Self>, String> {
        let path = explicit.unwrap_or(default);
        match std::fs::symlink_metadata(path) {
            Err(e) if explicit.is_none() && e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(None);
            }
            Err(e) => return Err(format!("inspect train connection {}: {e}", path.display())),
            Ok(_) => {}
        }
        let connection = Self::load(path)?;
        if connection.builder != builder {
            return Err("train connection does not match the selected build host".into());
        }
        Ok(Some(connection))
    }

    /// Load an explicitly selected connection; no consumer paths are assumed.
    pub fn load(path: &Path) -> Result<Self, String> {
        let config: Self =
            serde_json::from_reader(std::fs::File::open(path).map_err(|e| e.to_string())?)
                .map_err(|e| e.to_string())?;
        if config.builder.is_empty()
            || config.policy.is_empty()
            || !config.socket.is_absolute()
            || !config.preparation_dir.is_absolute()
            || !config.gc_roots.starts_with("/nix/var/nix/gcroots/")
        {
            return Err("invalid build train connection".into());
        }
        Ok(config)
    }

    pub fn client(&self) -> Client {
        Client {
            socket: self.socket.clone(),
            policy: self.policy.clone(),
        }
    }
}

/// Immutable service configuration supplied by the deployer. The admission
/// identity binds an external host policy; it is not a resource-admission engine.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Service {
    pub builder: String,
    pub admission_contract: String,
    pub coordinator: Config,
    pub native: Native,
    pub memory_max: String,
}

/// Version-2 positional JSON, mirrored by the `NixOS` module. Arrays remain stable
/// under `serde_json/preserve_order` feature unification.
pub fn policy_identity(service: &Service) -> Result<String, String> {
    let native = &service.native;
    let config = &service.coordinator;
    let value = (
        "fleetix-train-policy",
        2,
        &service.builder,
        &service.admission_contract,
        (
            &native.nix,
            &native.timeout,
            native.timeout_seconds,
            native.query_timeout_seconds,
            &native.system,
            &native.gc_roots,
            native.substitutes,
        ),
        (
            &config.socket,
            &config.state_dir,
            config.workers,
            config.planning_workers,
            config.queue_limit,
            config.aging_seconds,
            config.planning_timeout_seconds,
        ),
        &service.memory_max,
    );
    Ok(format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(&value).map_err(|e| e.to_string())?)
    ))
}

const BATCH_KILL_GRACE_SECONDS: u64 = 5;

struct NixBackend(Native);

impl NixBackend {
    fn valid_chunk(
        &self,
        paths: &[String],
        deadline: Option<std::time::Instant>,
    ) -> Result<(BTreeSet<String>, bool), String> {
        use std::os::unix::process::ExitStatusExt;
        let timeout_seconds = match deadline {
            Some(limit) => {
                let remaining = limit
                    .saturating_duration_since(std::time::Instant::now())
                    .as_secs();
                let Some(soft) = remaining
                    .checked_sub(BATCH_KILL_GRACE_SECONDS)
                    .filter(|secs| *secs > 0)
                else {
                    return Ok((BTreeSet::new(), true));
                };
                self.0.query_timeout_seconds.min(soft)
            }
            None => self.0.query_timeout_seconds,
        };
        let result = std::process::Command::new(&self.0.timeout)
            .arg(format!("--kill-after={BATCH_KILL_GRACE_SECONDS}"))
            .arg(timeout_seconds.to_string())
            .arg(&self.0.nix)
            .args([
                "--extra-experimental-features",
                "nix-command",
                "path-info",
                "--no-allow-import-from-derivation",
                "--offline",
                "--json",
                "--option",
                "substitute",
                "false",
                "--option",
                "builders",
                "",
                "--option",
                "post-build-hook",
                "",
                "--",
            ])
            .args(paths)
            .env("LC_ALL", "C")
            .env("NO_COLOR", "1")
            .output()
            .map_err(|e| format!("run batch Nix path-info: {e}"))?;
        if result.status.success() {
            return parse_path_info(&result.stdout, paths).map(|valid| (valid, false));
        }
        if deadline.is_some()
            && (matches!(result.status.code(), Some(1 | 124 | 137))
                || matches!(result.status.signal(), Some(libc::SIGTERM | libc::SIGKILL)))
        {
            // Preparation pre-validation is a bounded optimization: on budget
            // expiry (including SIGTERM/SIGKILL from `timeout`) or legacy
            // exit-1 responses, stop early and leave remaining Restore nodes
            // pending for normal worker execution.
            return Ok((BTreeSet::new(), true));
        }
        // Older Nix exits 1 if any member is unregistered. Reuse the native
        // single-path diagnostic rather than treating a daemon error as a miss.
        if result.status.code() == Some(1) {
            return paths
                .iter()
                .filter_map(|path| match self.0.valid(path) {
                    Ok(false) => None,
                    Ok(true) => Some(Ok(path.clone())),
                    Err(e) => Some(Err(e.to_string())),
                })
                .collect::<Result<BTreeSet<_>, _>>()
                .map(|valid| (valid, false));
        }
        Err(format!(
            "batch Nix path-info failed ({}): {}",
            result.status,
            String::from_utf8_lossy(&result.stderr)
        ))
    }

    fn private_namespace(&self, paths: &[&Path], create: bool) -> Result<(), String> {
        use std::os::unix::fs::{DirBuilderExt, MetadataExt};
        let base = std::fs::symlink_metadata(&self.0.gc_roots).map_err(|e| e.to_string())?;
        if !base.is_dir() || base.mode() & 0o077 != 0 {
            return Err("train GC root base must be a private directory".into());
        }
        for path in paths {
            if create {
                match std::fs::DirBuilder::new().mode(0o700).create(path) {
                    Ok(()) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                    Err(e) => return Err(e.to_string()),
                }
            }
            match std::fs::symlink_metadata(path) {
                Ok(meta)
                    if meta.is_dir()
                        && meta.uid() == base.uid()
                        && meta.mode().trailing_zeros() >= 6 => {}
                Err(e) if !create && e.kind() == std::io::ErrorKind::NotFound => {}
                _ => return Err("unsafe request GC root namespace".into()),
            }
        }
        Ok(())
    }

    fn request_native(&self, request: &Request, create: bool) -> Result<Native, String> {
        let mut native = self.0.clone();
        let namespace = self.0.gc_roots.join("requests");
        native.gc_roots = namespace.join(digest(&request.attempt));
        self.private_namespace(&[&namespace, &native.gc_roots], create)?;
        Ok(native)
    }

    /// Output roots are shared by every request whose graph holds the output
    /// and live exactly as long as the train keeps that node.
    fn outputs(&self) -> Result<PathBuf, String> {
        let outputs = self.0.gc_roots.join("outputs");
        self.private_namespace(&[&outputs], true)?;
        Ok(outputs)
    }

    /// Idempotent and safe against concurrent writers: fixed-output
    /// derivations can share an output path across workers.
    fn root_outputs(&self, paths: BTreeSet<String>) -> Result<(), String> {
        if paths.is_empty() {
            return Ok(());
        }
        let outputs = self.outputs()?;
        let mut created = false;
        for path in paths {
            let root = outputs.join(
                Path::new(&path)
                    .file_name()
                    .ok_or("store path has no basename")?,
            );
            // A second attempt covers a root pruned between the two calls.
            let mut attempts = 0;
            loop {
                attempts += 1;
                match std::os::unix::fs::symlink(&path, &root) {
                    Ok(()) => created = true,
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                        match std::fs::read_link(&root) {
                            Ok(target) if target == Path::new(&path) => {}
                            Err(e) if e.kind() == std::io::ErrorKind::NotFound && attempts < 2 => {
                                continue;
                            }
                            _ => {
                                return Err(format!(
                                    "output GC root collision: {}",
                                    root.display()
                                ));
                            }
                        }
                    }
                    Err(e) => return Err(format!("output GC root {}: {e}", root.display())),
                }
                break;
            }
        }
        if created {
            std::fs::File::open(&outputs)
                .and_then(|file| file.sync_all())
                .map_err(|e| e.to_string())?;
        }
        Ok(())
    }
}

fn parse_path_info(raw: &[u8], paths: &[String]) -> Result<BTreeSet<String>, String> {
    #[derive(Deserialize)]
    struct Entry {
        path: String,
        valid: Option<bool>,
        #[serde(rename = "narHash")]
        nar_hash: Option<String>,
    }
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum PathInfo {
        Map(BTreeMap<String, Option<serde_json::Map<String, serde_json::Value>>>),
        Array(Vec<Entry>),
    }
    let entries = match serde_json::from_slice(raw)
        .map_err(|e| format!("invalid Nix path-info JSON: {e}"))?
    {
        PathInfo::Map(map) => map
            .into_iter()
            .map(|(path, info)| (path, info.is_some()))
            .collect(),
        PathInfo::Array(array) => array
            .into_iter()
            .map(|entry| {
                // Nix <= 2.18 and Lix omit `valid` on valid array entries and
                // populate store metadata (`narHash`, ...), emitting `valid: false`
                // only for invalid paths. Reject bare `{"path": ...}` entries.
                let is_valid = match entry.valid {
                    Some(valid) => valid,
                    None if entry.nar_hash.is_some() => true,
                    None => {
                        return Err(format!(
                            "legacy Nix path-info entry missing validity evidence: {}",
                            entry.path
                        ));
                    }
                };
                Ok((entry.path, is_valid))
            })
            .collect::<Result<Vec<_>, String>>()?,
    };
    let mut valid = BTreeSet::new();
    for (path, present) in entries {
        if paths.binary_search(&path).is_err() {
            return Err(format!("unexpected Nix path-info result: {path}"));
        }
        if present {
            valid.insert(path);
        }
    }
    Ok(valid)
}

fn execution_graph(roots: &BTreeSet<Goal>, mut graph: Graph) -> Graph {
    let selected = execution_goals(roots, &graph);
    let builders: BTreeSet<_> = selected
        .iter()
        .filter(|goal| {
            graph
                .get(*goal)
                .is_some_and(|def| def.operation == Operation::Build)
        })
        .map(|goal| &goal.derivation)
        .collect();
    graph.retain(|goal, definition| {
        if definition.operation == Operation::Restore {
            definition.dependencies.clear();
        }
        selected.contains(goal) || builders.contains(&goal.derivation)
    });
    graph
}

fn digest(attempt: &str) -> String {
    format!("{:x}", Sha256::digest(attempt.as_bytes()))
}

/// Remove direct store roots selected by `drop`. Anything that is not such a
/// root is left in place for inspection rather than deleted.
fn remove_roots(directory: &Path, drop: impl Fn(&str) -> bool) -> Result<(), String> {
    let entries = match std::fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.to_string()),
    };
    for entry in entries {
        let path = entry.map_err(|e| e.to_string())?.path();
        let Ok(target) = std::fs::read_link(&path) else {
            continue;
        };
        if target.parent() == Some(Path::new("/nix/store"))
            && path.file_name() == target.file_name()
            && target.to_str().is_some_and(&drop)
        {
            std::fs::remove_file(path).map_err(|e| e.to_string())?;
        }
    }
    std::fs::File::open(directory)
        .and_then(|file| file.sync_all())
        .map_err(|e| e.to_string())
}

fn output(goal: &Goal) -> Output {
    Output {
        derivation: goal.derivation.clone(),
        name: goal.output.clone(),
    }
}

fn native_node(goal: &Goal, definition: &Definition) -> NativeNode {
    NativeNode {
        output: output(goal),
        path: definition.output_path.clone(),
        dependencies: definition.dependencies.iter().map(output).collect(),
        restore_only: definition.operation == Operation::Restore,
    }
}

/// Archive and root-release ownership covers the request's evidence closure,
/// including build-only dependencies, rather than unrelated sibling outputs.
fn request_paths(request: &Request, graph: &Graph) -> BTreeSet<String> {
    let source = request
        .source
        .split_once('#')
        .map_or(request.source.as_str(), |(path, _)| path);
    let mut paths = BTreeSet::from([source.to_owned()]);
    paths.extend(request.roots.iter().map(|goal| goal.derivation.clone()));
    let mut visited = BTreeSet::new();
    let mut pending: Vec<_> = request.roots.iter().collect();
    while let Some(goal) = pending.pop() {
        if !visited.insert(goal) {
            continue;
        }
        if let Some(definition) = graph.get(goal) {
            paths.insert(goal.derivation.clone());
            paths.insert(definition.output_path.clone());
            pending.extend(&definition.dependencies);
        }
    }
    paths
}

fn validated_request_paths(request: &Request, graph: &Graph) -> Result<BTreeSet<String>, String> {
    let paths = request_paths(request, graph);
    // The engine's parser also accepts store basenames in derivation JSON.
    // Root targets must already be absolute, canonical store children: never
    // pass a relative basename through to the root symlink writer. Match Nix's
    // checkName/StorePath::MaxPathLen as well: overlong root filenames are a
    // deterministic retention error, not a transient filesystem failure.
    // https://github.com/NixOS/nix/blob/2.28.5/src/libstore/path.cc
    for path in &paths {
        let (hash, name) = path
            .strip_prefix("/nix/store/")
            .and_then(|s| s.split_once('-'))
            .ok_or("root evidence must be an exact absolute store path")?;
        if hash.len() != 32
            || !hash
                .bytes()
                .all(|c| b"0123456789abcdfghijklmnpqrsvwxyz".contains(&c))
            || name.is_empty()
            || name.len() > 211
            || matches!(name.split('-').next(), Some("." | ".."))
            || !name
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"+-._?=".contains(&c))
        {
            return Err("root evidence must be an exact absolute store path".into());
        }
    }
    for goal in request.roots.iter().chain(graph.keys()) {
        output(goal).installable().map_err(|e| e.to_string())?;
    }
    Ok(paths)
}

impl Backend for NixBackend {
    fn validate_request(&self, request: &Request) -> Result<(), String> {
        validated_request_paths(request, &Graph::new()).map(|_| ())
    }
    fn plan(&self, request: &Request) -> Result<Graph, String> {
        self.0
            .plan(&request.roots.iter().map(output).collect::<Vec<_>>())
            .map(|nodes| {
                let graph = nodes
                    .into_iter()
                    .map(|node| {
                        (
                            Goal {
                                derivation: node.output.derivation,
                                output: node.output.name,
                            },
                            Definition {
                                output_path: node.path,
                                dependencies: node
                                    .dependencies
                                    .into_iter()
                                    .map(|o| Goal {
                                        derivation: o.derivation,
                                        output: o.name,
                                    })
                                    .collect(),
                                operation: if node.restore_only {
                                    Operation::Restore
                                } else {
                                    Operation::Build
                                },
                            },
                        )
                    })
                    .collect();
                execution_graph(&request.roots, graph)
            })
            .map_err(|e| e.to_string())
    }
    fn retain(&self, request: &Request, graph: &Graph) -> Result<(), String> {
        validated_request_paths(request, graph)?;
        // The source and the requested derivations suffice for the request
        // itself: every graph derivation is in a requested derivation's
        // closure. Outputs are rooted only once they exist; a root to a
        // missing path is what generic cleaners (nh clean) delete as orphaned.
        let native = self.request_native(request, true)?;
        nix_manager_core::build::frontier::retain_paths(
            &native.gc_roots,
            &request_paths(request, &Graph::new()),
        )
        .map_err(|e| e.to_string())?;
        self.root_outputs(
            graph
                .values()
                .map(|definition| definition.output_path.clone())
                .filter(|path| std::fs::symlink_metadata(path).is_ok())
                .collect(),
        )
    }
    fn release(&self, request: &Request, graph: &Graph) -> Result<(), String> {
        let native = self.request_native(request, false)?;
        let owned = request_paths(request, graph);
        let entries = match std::fs::read_dir(&native.gc_roots) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e.to_string()),
        };
        let mut paths = Vec::new();
        for entry in entries {
            let path = entry.map_err(|e| e.to_string())?.path();
            let target = std::fs::read_link(&path).map_err(|e| e.to_string())?;
            if !target.starts_with("/nix/store")
                || target.parent() != Some(Path::new("/nix/store"))
                || path.file_name() != target.file_name()
                || !target.to_str().is_some_and(|p| owned.contains(p))
            {
                return Err("unexpected request GC root entry; retained for inspection".into());
            }
            paths.push(path);
        }
        for path in paths {
            std::fs::remove_file(path).map_err(|e| e.to_string())?;
        }
        std::fs::remove_dir(&native.gc_roots).map_err(|e| e.to_string())?;
        std::fs::File::open(native.gc_roots.parent().ok_or("missing root namespace")?)
            .and_then(|file| file.sync_all())
            .map_err(|e| e.to_string())
    }
    fn valid(&self, _: &Goal, definition: &Definition) -> Result<bool, String> {
        // Root before validating, never after: a reservation a cleaner removed
        // mid-build must be back before the train relies on the output.
        if std::fs::symlink_metadata(&definition.output_path).is_ok() {
            self.root_outputs([definition.output_path.clone()].into())?;
        }
        self.0
            .valid(&definition.output_path)
            .map_err(|e| e.to_string())
    }
    fn valid_batch(
        &self,
        candidates: &Graph,
        deadline: Option<std::time::Instant>,
    ) -> Result<BTreeSet<Goal>, String> {
        let within_budget = || {
            !deadline.is_some_and(|limit| {
                limit
                    .saturating_duration_since(std::time::Instant::now())
                    .as_secs()
                    <= BATCH_KILL_GRACE_SECONDS
            })
        };
        if !within_budget() {
            return Ok(BTreeSet::new());
        }
        let unique_paths: Vec<&str> = candidates
            .values()
            .map(|def| def.output_path.as_str())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let mut valid = BTreeSet::new();
        for group in unique_paths.chunks(256) {
            if !within_budget() {
                break;
            }
            let mut present = BTreeSet::new();
            for path in group {
                match std::fs::symlink_metadata(path) {
                    Ok(_) => {
                        present.insert((*path).to_owned());
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => return Err(format!("inspect output entry {path}: {e}")),
                }
            }
            if present.is_empty() {
                continue;
            }
            if !within_budget() {
                break;
            }
            self.root_outputs(present.clone())?;
            let chunk: Vec<_> = present.into_iter().collect();
            let (chunk_valid, stopped) = self.valid_chunk(&chunk, deadline)?;
            valid.extend(chunk_valid);
            if stopped {
                break;
            }
        }
        Ok(candidates
            .iter()
            .filter(|(_, def)| valid.contains(&def.output_path))
            .map(|(goal, _)| goal.clone())
            .collect())
    }
    fn reserve(&self, outputs: &Graph) -> Result<(), String> {
        // Dangling only while the build runs, so every output it produces,
        // siblings included, is rooted from the moment it exists.
        self.root_outputs(
            outputs
                .values()
                .map(|definition| definition.output_path.clone())
                .collect(),
        )
    }
    fn realise(&self, dispatch: &Dispatch) -> Result<(), String> {
        self.0
            .realise(&native_node(&dispatch.goal, &dispatch.definition))
            .map_err(|e| e.to_string())
    }
    fn realise_cancellable(&self, dispatch: &Dispatch, cancel: &AtomicBool) -> Result<(), String> {
        self.0
            .realise_cancellable(&native_node(&dispatch.goal, &dispatch.definition), cancel)
            .map_err(|e| e.to_string())
    }
    fn prune(&self, train: &Train) -> Result<(), String> {
        let outputs: BTreeSet<_> = train
            .nodes
            .values()
            .map(|node| node.definition.output_path.as_str())
            .collect();
        // A live output can appear without its own validity check, e.g.
        // fetched in another request's closure. Root it before any
        // request's roots go.
        self.root_outputs(
            outputs
                .iter()
                .filter(|path| std::fs::symlink_metadata(path).is_ok())
                .map(ToString::to_string)
                .collect(),
        )?;
        let live: BTreeMap<_, _> = train
            .requests
            .values()
            .map(|record| (digest(&record.request.attempt), &record.request))
            .collect();
        let requests = self.0.gc_roots.join("requests");
        let entries = match std::fs::read_dir(&requests) {
            Ok(entries) => entries.collect::<Result<Vec<_>, _>>(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(e) => Err(e),
        }
        .map_err(|e| e.to_string())?;
        for entry in entries {
            let directory = entry.path();
            if !entry.file_type().map_err(|e| e.to_string())?.is_dir() {
                continue;
            }
            if let Some(request) = entry.file_name().to_str().and_then(|name| live.get(name)) {
                // Also compacts per-path request roots written by older trains.
                let keep = request_paths(request, &Graph::new());
                remove_roots(&directory, |target| !keep.contains(target))?;
            } else {
                // Abandoned: its request left the journal without release.
                remove_roots(&directory, |_| true)?;
                let _ = std::fs::remove_dir(&directory);
            }
        }
        remove_roots(&self.0.gc_roots.join("outputs"), |target| {
            !outputs.contains(target)
        })
    }
}

pub fn serve(service: Service, stop: Arc<AtomicBool>) -> Result<(), String> {
    validate_service(&service)?;
    runtime::serve(
        service.coordinator,
        Arc::new(NixBackend(service.native)),
        stop,
    )
}

fn validate_service(service: &Service) -> Result<(), String> {
    if service.coordinator.policy != policy_identity(service)? {
        return Err("build train policy digest does not match its backend contract".into());
    }
    if service.native.query_timeout_seconds == 0
        || service.native.query_timeout_seconds > 300
        || service.coordinator.planning_timeout_seconds
            < service
                .native
                .query_timeout_seconds
                .saturating_mul(2)
                .saturating_add(20)
    {
        return Err(
            "planning deadline must cover two bounded native queries and kill grace periods".into(),
        );
    }
    Ok(())
}

#[cfg(test)]
#[path = "native_tests.rs"]
mod tests;
