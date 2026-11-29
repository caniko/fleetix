use super::{BTreeMap, Deserialize, Goal, NodeState, Operation, Serialize, Train};
use std::cell::Cell;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;

pub(super) const WAL: &str = "train.wal";
pub(super) const WAL_COMMIT: &str = "train.wal.commit";
const COMPACT_BYTES: u64 = 4 * 1024 * 1024;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct WalCommit {
    epoch: u64,
    len: u64,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Completion {
    pub(super) updates: BTreeMap<Goal, NodeState>,
    pub(super) touched_requests: BTreeMap<String, u64>,
    pub(super) captured_failures: BTreeMap<String, String>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    epoch: u64,
    delta: Delta,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) enum Delta {
    Dispatched { nodes: Vec<(Goal, u64)> },
    Completed(Completion),
}

impl Delta {
    fn apply(self, train: &mut Train) -> Result<(), &'static str> {
        match self {
            Self::Dispatched { nodes } => {
                if nodes.is_empty() || train.fence.is_some() {
                    return Err("unexpected dispatch batch");
                }
                for (goal, serial) in nodes {
                    let start = Goal {
                        derivation: goal.derivation.clone(),
                        output: String::new(),
                    };
                    if train.dispatch_serial.checked_add(1) != Some(serial)
                        || train
                            .nodes
                            .range(start..)
                            .take_while(|(sibling, _)| sibling.derivation == goal.derivation)
                            .any(|(_, node)| matches!(node.state, NodeState::Running { .. }))
                    {
                        return Err("invalid dispatch receipt");
                    }
                    let node = train.nodes.get(&goal).ok_or("unknown dispatch goal")?;
                    if node.state != NodeState::Pending
                        || (node.definition.operation == Operation::Build
                            && !node.definition.dependencies.iter().all(|dep| {
                                train
                                    .nodes
                                    .get(dep)
                                    .is_some_and(|node| node.state == NodeState::Complete)
                            }))
                    {
                        return Err("dispatch goal is not ready");
                    }
                    train
                        .nodes
                        .get_mut(&goal)
                        .ok_or("unknown dispatch goal")?
                        .state = NodeState::Running { serial };
                    train.dispatch_serial = serial;
                }
            }
            Self::Completed(completion) => {
                for (goal, state) in completion.updates {
                    let node = train.nodes.get_mut(&goal).ok_or("unknown completed goal")?;
                    match state {
                        NodeState::Complete => {} // May be an undispatched sibling.
                        NodeState::Pending | NodeState::Failed(_)
                            if matches!(node.state, NodeState::Running { .. }) => {}
                        _ => return Err("invalid completion state"),
                    }
                    node.state = state;
                }
                for (id, timestamp) in completion.touched_requests {
                    train
                        .requests
                        .get_mut(&id)
                        .ok_or("unknown touched request")?
                        .updated_at = timestamp;
                }
                for (id, failure) in completion.captured_failures {
                    let record = train
                        .requests
                        .get_mut(&id)
                        .ok_or("unknown failed request")?;
                    if record.preparation_error.is_some() {
                        return Err("attempt to overwrite a durable request failure");
                    }
                    record.preparation_error = Some(failure);
                }
            }
        }
        Ok(())
    }
}

fn open_private_file(dir: &Path, name: &str, write: bool) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    if write {
        options.write(true).create(true).mode(0o600);
    }
    let file = options.open(dir.join(name))?;
    let metadata = file.metadata()?;
    // SAFETY: geteuid has no preconditions.
    if !metadata.is_file()
        || metadata.mode() & 0o777 != 0o600
        || metadata.uid() != unsafe { libc::geteuid() }
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("unsafe build-train journal file {name}"),
        ));
    }
    Ok(file)
}

pub(super) fn replay(dir: &Path, train: &mut Train) -> io::Result<()> {
    let mut commit_file = match open_private_file(dir, WAL_COMMIT, false) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    let mut raw_commit = Vec::new();
    commit_file.read_to_end(&mut raw_commit)?;
    let commit: WalCommit = serde_json::from_slice(&raw_commit)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    if commit.len == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "empty build-train WAL commit length",
        ));
    }
    if commit.epoch > train.wal_epoch {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "build-train WAL commit epoch exceeds snapshot epoch",
        ));
    }
    if commit.epoch < train.wal_epoch {
        return Ok(());
    }
    let file = match open_private_file(dir, WAL, false) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "missing committed build-train WAL",
            ));
        }
        Err(e) => return Err(e),
    };
    if file.metadata()?.len() < commit.len {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "truncated committed build-train WAL",
        ));
    }
    let mut reader = BufReader::new(file.take(commit.len));
    let mut line = Vec::new();
    loop {
        line.clear();
        reader.read_until(b'\n', &mut line)?;
        if line.is_empty() {
            return Ok(());
        }
        if !line.ends_with(b"\n") {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unterminated committed WAL record",
            ));
        }
        let entry: Entry = serde_json::from_slice(&line)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        if entry.epoch != train.wal_epoch {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "WAL record epoch mismatch",
            ));
        }
        entry
            .delta
            .apply(train)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    }
}

pub(super) struct Journal<'a> {
    dir: &'a Path,
    poisoned: Cell<bool>,
    committed_len: Cell<u64>,
}

impl<'a> Journal<'a> {
    pub(super) fn new(dir: &'a Path) -> Self {
        Self {
            dir,
            poisoned: Cell::new(false),
            committed_len: Cell::new(0),
        }
    }

    pub(super) fn check(&self) -> Result<(), String> {
        if self.poisoned.get() {
            return Err("build-train journal persistence failed; restart required".into());
        }
        Ok(())
    }

    pub(super) fn save(&self, train: &mut Train) -> Result<(), String> {
        self.check()?;
        let previous_epoch = train.wal_epoch;
        train.wal_epoch = previous_epoch
            .checked_add(1)
            .ok_or("journal epoch exhausted")?;
        // A snapshot error after rename is ambiguous. Stop the coordinator
        // instead of appending under an epoch that may no longer be current.
        let written = serde_json::to_vec(train)
            .map_err(|e| e.to_string())
            .and_then(|raw| {
                crate::fsutil::atomic_write_with_rename(&self.dir.join("train.json"), &raw, || {
                    self.poisoned.set(true);
                })
                .map_err(|e| e.to_string())
            });
        if written.is_err() {
            train.wal_epoch = previous_epoch;
            return written;
        }
        let mut removed = false;
        for name in [WAL_COMMIT, WAL] {
            match fs::remove_file(self.dir.join(name)) {
                Ok(()) => removed = true,
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.to_string()),
            }
        }
        if removed {
            File::open(self.dir)
                .and_then(|dir| dir.sync_all())
                .map_err(|e| e.to_string())?;
        }
        self.committed_len.set(0);
        self.poisoned.set(false);
        Ok(())
    }

    // Unlike transactional command clones, live mutations cannot be rolled
    // back on a pre-rename error. Also fail-stop in that case.
    pub(super) fn save_live(&self, train: &mut Train) -> Result<(), String> {
        self.save(train).inspect_err(|_| self.poisoned.set(true))
    }

    pub(super) fn append(&self, train: &mut Train, delta: Delta) -> Result<(), String> {
        self.check()?;
        let offset = self.committed_len.get();
        let append = || -> Result<u64, String> {
            let mut raw = serde_json::to_vec(&Entry {
                epoch: train.wal_epoch,
                delta,
            })
            .map_err(|e| format!("append build-train WAL: {e}"))?;
            raw.push(b'\n');
            let new_len = offset
                .checked_add(raw.len() as u64)
                .ok_or_else(|| "append build-train WAL: WAL length overflow".to_owned())?;
            (|| -> io::Result<()> {
                let mut file = open_private_file(self.dir, WAL, true)?;
                if file.metadata()?.len() < offset {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "truncated build-train WAL",
                    ));
                }
                file.set_len(offset)?;
                file.seek(SeekFrom::Start(offset))?;
                file.write_all(&raw)?;
                file.sync_data()?;
                if offset == 0 {
                    // The inode and its first batch must both survive a crash.
                    File::open(self.dir)?.sync_all()?;
                }
                Ok(())
            })()
            .map_err(|e| format!("append build-train WAL: {e}"))?;
            let commit = serde_json::to_vec(&WalCommit {
                epoch: train.wal_epoch,
                len: new_len,
            })
            .map_err(|e| format!("commit build-train WAL: {e}"))?;
            crate::fsutil::atomic_write_with_rename(&self.dir.join(WAL_COMMIT), &commit, || {
                self.poisoned.set(true);
            })
            .map_err(|e| format!("commit build-train WAL: {e}"))?;
            self.committed_len.set(new_len);
            self.poisoned.set(false);
            Ok(new_len)
        };
        let new_len = append().inspect_err(|_| self.poisoned.set(true))?;
        if new_len >= COMPACT_BYTES {
            self.save_live(train)?;
        }
        Ok(())
    }

    pub(super) fn compact(&self, train: &mut Train) -> Result<(), String> {
        if self.dir.join(WAL).try_exists().map_err(|e| e.to_string())?
            || self
                .dir
                .join(WAL_COMMIT)
                .try_exists()
                .map_err(|e| e.to_string())?
        {
            self.save(train)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::build_train::{Definition, Graph, Outcome, Request};
    use std::collections::BTreeSet;

    #[test]
    fn replay_restores_exact_completion_deltas_ignores_torn_tail_and_stale_epochs() {
        let dir = tempfile::tempdir().unwrap();
        let journal = Journal::new(dir.path());
        let mut train = Train::new("policy".into(), 60);
        let out = Goal {
            derivation: "demo.drv".into(),
            output: "out".into(),
        };
        let dev = Goal {
            output: "dev".into(),
            ..out.clone()
        };
        let roots = BTreeSet::from([out.clone()]);
        let graph: Graph = [&out, &dev]
            .into_iter()
            .map(|goal| {
                (
                    goal.clone(),
                    Definition {
                        operation: Operation::Build,
                        output_path: format!("/store/demo-{}", goal.output),
                        dependencies: BTreeSet::new(),
                    },
                )
            })
            .collect();
        train
            .submit(
                Request {
                    attempt: "job".into(),
                    target: "host".into(),
                    source: "source".into(),
                    roots,
                    activates: false,
                },
                graph,
                1,
            )
            .unwrap();
        journal.save(&mut train).unwrap();
        let mut recovered = train.clone();
        let work = train.dispatch(1).unwrap().unwrap();
        journal
            .append(
                &mut train,
                Delta::Dispatched {
                    nodes: vec![(out.clone(), work.serial)],
                },
            )
            .unwrap();
        let failures = train.finish_with_failures(&work, Err("builder failed".into()));
        for goal in [&out, &dev] {
            train.nodes.get_mut(goal).unwrap().state = NodeState::Complete;
        }
        train.touch_request("job", 42);
        journal
            .append(
                &mut train,
                Delta::Completed(Completion {
                    updates: BTreeMap::from([
                        (out, NodeState::Complete),
                        (dev, NodeState::Complete),
                    ]),
                    touched_requests: BTreeMap::from([("job".into(), 42)]),
                    captured_failures: failures.into_iter().collect(),
                }),
            )
            .unwrap();
        // A torn power-loss tail beyond the committed offset can still end in a newline.
        let mut torn = open_private_file(dir.path(), WAL, true).unwrap();
        torn.seek(SeekFrom::End(0)).unwrap();
        torn.write_all(b"{torn-power-loss-garbage\n").unwrap();
        drop(torn);

        replay(dir.path(), &mut recovered).unwrap();
        assert_eq!(
            serde_json::to_value(&recovered).unwrap(),
            serde_json::to_value(&train).unwrap()
        );
        assert!(matches!(
            recovered.outcome("job").unwrap(),
            Outcome::Failed(_)
        ));

        // Stale WAL + commit from an earlier snapshot epoch are ignored after a new snapshot.
        let stale_wal = fs::read(dir.path().join(WAL)).unwrap();
        let stale_commit = fs::read(dir.path().join(WAL_COMMIT)).unwrap();
        journal.save(&mut train).unwrap();
        let mut file = open_private_file(dir.path(), WAL, true).unwrap();
        file.write_all(&stale_wal).unwrap();
        let mut commit_file = open_private_file(dir.path(), WAL_COMMIT, true).unwrap();
        commit_file.write_all(&stale_commit).unwrap();
        replay(dir.path(), &mut train).unwrap();
        assert_eq!(train.dispatch_serial, recovered.dispatch_serial);

        // Reapplying the old committed receipts onto a snapshot whose state already moved fails.
        train.wal_epoch = recovered.wal_epoch;
        assert_eq!(
            replay(dir.path(), &mut train).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );

        // Zero-length commits and future-epoch commits cannot come from the writer and fail.
        for bad_commit in [
            format!(r#"{{"epoch":{},"len":0}}"#, train.wal_epoch),
            format!(r#"{{"epoch":{},"len":1}}"#, train.wal_epoch + 1),
        ] {
            let mut commit_file = open_private_file(dir.path(), WAL_COMMIT, true).unwrap();
            commit_file.set_len(0).unwrap();
            commit_file.write_all(bad_commit.as_bytes()).unwrap();
            drop(commit_file);
            assert_eq!(
                replay(dir.path(), &mut train).unwrap_err().kind(),
                io::ErrorKind::InvalidData,
                "{bad_commit}"
            );
        }
    }
}
