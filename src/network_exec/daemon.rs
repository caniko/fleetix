//! One authenticated operation per connection. Only the daemon chooses the
//! namespace, workload credentials and upper timeout bound.

use super::{DaemonConfig, NetworkExecError};

#[cfg(target_os = "linux")]
mod spawn;

/// Serve the operator socket. `topology_path` names the trusted, host-local
/// execution policy, not a topology supplied over the socket.
pub fn run_daemon(config: DaemonConfig) -> Result<(), NetworkExecError> {
    #[cfg(target_os = "linux")]
    return linux::run(config);

    #[cfg(not(target_os = "linux"))]
    {
        let _ = config;
        Err(NetworkExecError::unavailable("Linux network execution"))
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use std::collections::BTreeMap;
    use std::fs;
    use std::io::{self, BufRead, BufReader, Read, Write};
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt};
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::path::Path;
    use std::sync::Arc;
    use std::thread;
    use std::time::{Duration, Instant};

    use super::{spawn, DaemonConfig, NetworkExecError};
    use crate::network_exec::{
        preflight, DaemonEvent, DaemonRequest, NetworkExecErrorCode as Code, NetworkExecRequest,
        ProfileHealthReport, VpnExecProfile,
    };

    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    pub(super) struct Policy {
        allowed_operator_uids: Vec<u32>,
        pub(super) workload_uid: u32,
        pub(super) workload_gid: u32,
        allowed_profiles: BTreeMap<String, VpnExecProfile>,
        max_timeout_secs: u64,
        pub(super) kill_grace_ms: u64,
    }

    pub(super) fn error(code: Code, message: &'static str) -> NetworkExecError {
        NetworkExecError {
            code,
            message: message.into(),
        }
    }

    impl Policy {
        fn load(config: &DaemonConfig) -> Result<Self, NetworkExecError> {
            let invalid = || error(Code::ProtocolError, "invalid network execution policy");
            let file = fs::File::open(&config.topology_path).map_err(|_| invalid())?;
            let policy: Self =
                serde_json::from_reader(BufReader::new(file)).map_err(|_| invalid())?;
            // -1 means "leave unchanged" to setresuid/setresgid.
            if policy.allowed_operator_uids.is_empty()
                || policy.allowed_operator_uids.contains(&u32::MAX)
                || matches!(policy.workload_uid, 0 | u32::MAX)
                || matches!(policy.workload_gid, 0 | u32::MAX)
                || policy.allowed_operator_uids.contains(&policy.workload_uid)
                || config.host.is_empty()
                || policy.allowed_profiles.iter().any(|(name, p)| {
                    p.host != config.host
                        || *name != p.profile
                        || name.is_empty()
                        || p.namespace.is_empty()
                        || matches!(p.namespace.as_str(), "." | "..")
                        || p.namespace.contains(['/', '\0'])
                })
            {
                return Err(invalid());
            }
            Ok(policy)
        }
    }

    fn bind(path: &Path, operator: u32) -> io::Result<UnixListener> {
        let parent = path
            .parent()
            .filter(|dir| dir.is_absolute())
            .ok_or(io::ErrorKind::InvalidInput)?;
        // This short-lived thread owns its fsuid and umask. Never chmod/chown
        // through a pathname the operator can replace while we are privileged.
        // SAFETY: unshare, umask and setfsuid take only scalar arguments.
        unsafe {
            if libc::unshare(libc::CLONE_FS) != 0 {
                return Err(io::Error::last_os_error());
            }
            libc::umask(0o077);
            libc::setfsuid(operator);
            if libc::setfsuid(u32::MAX).cast_unsigned() != operator {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
        }
        match fs::DirBuilder::new().mode(0o700).create(parent) {
            Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e),
            _ => {}
        }
        let dir = parent.symlink_metadata()?;
        if !dir.is_dir() || dir.uid() != operator || dir.mode() & 0o777 != 0o700 {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        match path.symlink_metadata() {
            Ok(meta) if meta.file_type().is_socket() && meta.uid() == operator => {
                match UnixStream::connect(path) {
                    Err(e) if e.kind() == io::ErrorKind::ConnectionRefused => {
                        fs::remove_file(path)?;
                    }
                    _ => return Err(io::ErrorKind::AddrInUse.into()),
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            _ => return Err(io::ErrorKind::AlreadyExists.into()),
        }
        // SAFETY: this thread unshared its fs context above.
        unsafe { libc::umask(0o177) };
        UnixListener::bind(path)
    }

    pub(super) fn run(config: DaemonConfig) -> Result<(), NetworkExecError> {
        let policy = Arc::new(Policy::load(&config)?);
        let operator = policy.allowed_operator_uids[0];
        let path = config.socket_path;
        let listener = thread::spawn(move || bind(&path, operator))
            .join()
            .map_err(|_| error(Code::SpawnFailed, "socket setup thread failed"))?
            .map_err(|_| error(Code::SpawnFailed, "cannot bind private operator socket"))?;
        spawn::subreaper().map_err(|_| error(Code::SpawnFailed, "cannot supervise descendants"))?;
        for result in listener.incoming() {
            let stream = result.map_err(|_| error(Code::ProtocolError, "socket accept failed"))?;
            if !authenticate(&stream, &policy.allowed_operator_uids) {
                continue;
            }
            if Arc::strong_count(&policy) > 32 {
                reject(&stream, Code::SpawnFailed, "daemon busy");
                continue;
            }
            let policy = Arc::clone(&policy);
            thread::Builder::new()
                .spawn(move || {
                    serve(
                        stream,
                        &policy,
                        preflight::check_profile_health,
                        spawn::prepare,
                    );
                })
                .map_err(|_| error(Code::SpawnFailed, "cannot start execution worker"))?;
        }
        Ok(())
    }

    fn authenticate(stream: &UnixStream, allowed: &[u32]) -> bool {
        let mut cred = libc::ucred {
            pid: 0,
            uid: 0,
            gid: 0,
        };
        let mut size = libc::socklen_t::try_from(size_of::<libc::ucred>()).unwrap();
        // SAFETY: the live stream owns the fd and both output buffers are
        // writable and sized for SO_PEERCRED.
        let rc = unsafe {
            libc::getsockopt(
                stream.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                (&raw mut cred).cast(),
                &raw mut size,
            )
        };
        if rc == 0 && size as usize == size_of::<libc::ucred>() && allowed.contains(&cred.uid) {
            return true;
        }
        reject(stream, Code::Unauthorized, "operator not authorized");
        false
    }

    fn reject(stream: &UnixStream, code: Code, message: &str) {
        let _ = send(
            stream,
            &DaemonEvent::Error {
                code,
                message: message.into(),
            },
        );
    }

    fn send(mut stream: &UnixStream, event: &DaemonEvent) -> io::Result<()> {
        let mut frame = serde_json::to_vec(event)?;
        frame.push(b'\n');
        stream.write_all(&frame)
    }

    type Prepare = fn(&NetworkExecRequest, &VpnExecProfile, &Policy) -> io::Result<spawn::Launch>;

    fn serve(
        stream: UnixStream,
        policy: &Policy,
        health: fn(&VpnExecProfile) -> ProfileHealthReport,
        prepare: Prepare,
    ) {
        let mut wire = Connection {
            reader: BufReader::new(stream),
            input: Vec::new(),
            pending: Vec::new(),
            written: 0,
        };
        if let Err(e) = dispatch(&mut wire, policy, health, prepare) {
            reject(wire.socket(), e.code, &e.message);
        }
    }

    fn dispatch(
        wire: &mut Connection,
        policy: &Policy,
        health: fn(&VpnExecProfile) -> ProfileHealthReport,
        prepare: Prepare,
    ) -> Result<(), NetworkExecError> {
        let protocol = |_| error(Code::ProtocolError, "invalid request frame");
        wire.socket()
            .set_read_timeout(Some(Duration::from_secs(5)))
            .map_err(protocol)?;
        wire.socket()
            .set_write_timeout(Some(Duration::from_secs(1)))
            .map_err(protocol)?;
        let frame = wire
            .receive(1024 * 1024)
            .map_err(protocol)?
            .ok_or_else(|| error(Code::ProtocolError, "incomplete request"))?;
        let name = match &frame {
            DaemonRequest::Inspect { profile } => profile,
            DaemonRequest::Exec(req) => &req.profile,
            DaemonRequest::Cancel { .. } => {
                return Err(error(Code::ProtocolError, "no active job"));
            }
        };
        let profile = policy
            .allowed_profiles
            .get(name)
            .ok_or_else(|| error(Code::ProfileUnknown, "profile not allowed"))?;
        let DaemonRequest::Exec(req) = frame else {
            return send(wire.socket(), &DaemonEvent::InspectResult(health(profile)))
                .map_err(protocol);
        };
        let since = Instant::now();
        let timeout = Duration::from_secs(req.timeout_secs.min(policy.max_timeout_secs));
        // Pin the namespace and DNS file before probing. Preparation never
        // forks; an unhealthy report takes precedence over a missing handle.
        let prepared = prepare(&req, profile, policy);
        let report = health(profile);
        if !report.healthy || !report.isolation_table_loaded {
            return Err(error(Code::ProfileUnhealthy, "profile failed preflight"));
        }
        if since.elapsed() >= timeout {
            return Err(error(Code::Timeout, "execution deadline expired"));
        }
        wire.socket().set_nonblocking(true).map_err(protocol)?;
        // A cancellation cannot name this operation until Started assigns its ID.
        wire.cancelled(None).map_err(protocol)?;
        let group = prepared
            .map_err(|_| error(Code::SpawnFailed, "cannot prepare isolated workload"))?
            .start(wire, since, timeout)?;
        let mut completed = DaemonEvent::Completed(group.supervise(
            wire,
            &req,
            profile,
            policy.kill_grace_ms,
            timeout.saturating_sub(since.elapsed()),
        ));
        if wire.finish(&completed).is_err() {
            // A disconnected controller cannot receive Completed. Record only
            // terminal metadata; even a redacted argv is not a daemon log.
            let DaemonEvent::Completed(record) = &mut completed else {
                unreachable!()
            };
            record.command.clear();
            if let Ok(json) = serde_json::to_string(record) {
                eprintln!("{json}");
            }
        }
        Ok(())
    }

    pub(super) struct Connection {
        reader: BufReader<UnixStream>,
        input: Vec<u8>,
        pending: Vec<u8>,
        written: usize,
    }

    impl Connection {
        pub(super) fn socket(&self) -> &UnixStream {
            self.reader.get_ref()
        }

        fn receive(&mut self, limit: usize) -> io::Result<Option<DaemonRequest>> {
            let left = limit.saturating_sub(self.input.len());
            match self
                .reader
                .by_ref()
                .take(left as u64)
                .read_until(b'\n', &mut self.input)
            {
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(None),
                Err(e) => return Err(e),
                Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
                Ok(_) if !self.input.ends_with(b"\n") => {
                    return Err(io::ErrorKind::InvalidData.into());
                }
                Ok(_) => {}
            }
            let result = serde_json::from_slice(&self.input)?;
            self.input.clear();
            Ok(Some(result))
        }

        pub(super) fn cancelled(&mut self, id: Option<&str>) -> io::Result<bool> {
            loop {
                match self.receive(4096)? {
                    None => return Ok(false),
                    Some(DaemonRequest::Cancel { exec_id }) if Some(exec_id.as_str()) == id => {
                        return Ok(true);
                    }
                    Some(DaemonRequest::Cancel { .. })
                        if !self.reader.buffer().contains(&b'\n') =>
                    {
                        return Ok(false);
                    }
                    Some(DaemonRequest::Cancel { .. }) => {}
                    Some(_) => return Err(io::ErrorKind::InvalidData.into()),
                }
            }
        }

        pub(super) fn queue(&mut self, event: &DaemonEvent) {
            serde_json::to_writer(&mut self.pending, event).expect("serializable daemon event");
            self.pending.push(b'\n');
        }

        // Never block a deadline or cancel behind a controller that stopped
        // reading. The producer pauses after one batch until it is flushed.
        pub(super) fn flush(&mut self) -> io::Result<bool> {
            while self.written < self.pending.len() {
                match self.socket().write(&self.pending[self.written..]) {
                    Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                    Ok(n) => self.written += n,
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(false),
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                    Err(e) => return Err(e),
                }
            }
            self.pending.clear();
            self.written = 0;
            Ok(true)
        }

        fn finish(&mut self, event: &DaemonEvent) -> io::Result<()> {
            // The group is already reaped. Preserve the final frame across
            // backpressure without accumulating more output or polling a timer.
            self.queue(event);
            self.socket().set_nonblocking(false)?;
            self.socket().set_write_timeout(None)?;
            self.socket().write_all(&self.pending[self.written..])
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::network_exec::NetworkExecEvidence;
        use std::process::Command;

        fn operator() -> u32 {
            // SAFETY: geteuid has no preconditions.
            unsafe { libc::geteuid() }
        }

        fn policy() -> Policy {
            let profile = VpnExecProfile {
                host: "node".into(),
                profile: "test".into(),
                namespace: "vpn-test".into(),
                interface: "wg-test".into(),
                dns_servers: vec!["192.0.2.1".into()],
            };
            Policy {
                allowed_operator_uids: vec![operator()],
                workload_uid: 65534,
                workload_gid: 65534,
                allowed_profiles: BTreeMap::from([(profile.profile.clone(), profile)]),
                max_timeout_secs: 5,
                kill_grace_ms: 30,
            }
        }

        fn healthy(profile: &VpnExecProfile) -> ProfileHealthReport {
            ProfileHealthReport {
                profile: profile.clone(),
                netns_exists: true,
                interface_up: true,
                default_route_v4: true,
                default_route_v6: false,
                dns_resolv_present: true,
                isolation_table_loaded: true,
                handshake_age_secs: None,
                rx_bytes: 0,
                tx_bytes: 0,
                healthy: true,
                failure_reasons: Vec::new(),
            }
        }

        fn request(script: &str) -> NetworkExecRequest {
            NetworkExecRequest {
                profile: "test".into(),
                program: "/bin/sh".into(),
                args: vec!["-c".into(), script.into()],
                env: BTreeMap::new(),
                cwd: None,
                timeout_secs: 30,
                max_output_bytes: 1024,
            }
        }

        fn write_frame(mut peer: &UnixStream, frame: &DaemonRequest) {
            let mut bytes = serde_json::to_vec(frame).unwrap();
            bytes.push(b'\n');
            peer.write_all(&bytes).unwrap();
        }

        fn event(peer: &mut BufReader<UnixStream>) -> DaemonEvent {
            let mut line = String::new();
            peer.read_line(&mut line).unwrap();
            assert!(line.ends_with('\n'), "missing complete event");
            serde_json::from_str(&line).unwrap()
        }

        fn connect(
            policy: Policy,
            health: fn(&VpnExecProfile) -> ProfileHealthReport,
            frame: &DaemonRequest,
        ) -> (BufReader<UnixStream>, thread::JoinHandle<()>) {
            let (peer, daemon) = UnixStream::pair().unwrap();
            peer.set_read_timeout(Some(Duration::from_secs(4))).unwrap();
            let worker = thread::spawn(move || {
                assert!(authenticate(&daemon, &policy.allowed_operator_uids));
                serve(daemon, &policy, health, spawn::local);
            });
            write_frame(&peer, frame);
            (BufReader::new(peer), worker)
        }

        #[test]
        fn private_socket_authenticates_before_any_request() {
            let tmp = tempfile::tempdir().unwrap();
            let path = tmp.path().join("private/daemon.sock");
            let listener =
                thread::scope(|s| s.spawn(|| bind(&path, operator())).join().unwrap().unwrap());
            assert_eq!(
                path.parent().unwrap().metadata().unwrap().mode() & 0o777,
                0o700
            );
            assert_eq!(path.metadata().unwrap().mode() & 0o777, 0o600);
            let mut peer = BufReader::new(UnixStream::connect(&path).unwrap());
            let (daemon, _) = listener.accept().unwrap();
            assert!(authenticate(&daemon, &[operator()]));
            assert!(!authenticate(&daemon, &[operator() ^ 1]));
            assert!(matches!(
                event(&mut peer),
                DaemonEvent::Error {
                    code: Code::Unauthorized,
                    ..
                }
            ));
        }

        #[test]
        fn root_and_unchanged_ids_cannot_be_used_for_workloads() {
            let tmp = tempfile::tempdir().unwrap();
            let config = DaemonConfig {
                host: "node".into(),
                topology_path: tmp.path().join("policy.json"),
                socket_path: tmp.path().join("socket"),
            };
            for (uid, gid) in [(0, 1000), (1000, 0), (u32::MAX, 1), (1, u32::MAX), (1, 1)] {
                let policy = serde_json::json!({
                    "allowed_operator_uids": [2], "workload_uid": uid, "workload_gid": gid,
                    "max_timeout_secs": 30, "kill_grace_ms": 50, "allowed_profiles": {}
                });
                fs::write(&config.topology_path, policy.to_string()).unwrap();
                assert_eq!(Policy::load(&config).is_ok(), (uid, gid) == (1, 1));
            }
        }

        #[test]
        fn inspect_reports_unhealthy_but_execution_never_starts() {
            fn unhealthy(p: &VpnExecProfile) -> ProfileHealthReport {
                ProfileHealthReport {
                    healthy: false,
                    ..healthy(p)
                }
            }
            let (mut peer, worker) = connect(
                policy(),
                unhealthy,
                &DaemonRequest::Inspect {
                    profile: "test".into(),
                },
            );
            assert!(matches!(event(&mut peer), DaemonEvent::InspectResult(r) if !r.healthy));
            worker.join().unwrap();
            let dir = tempfile::tempdir().unwrap();
            let sentinel = dir.path().join("spawned");
            for (name, code) in [
                ("test", Code::ProfileUnhealthy),
                ("other", Code::ProfileUnknown),
            ] {
                let mut req = request("echo started > \"$1\"");
                req.args
                    .extend(["sh".into(), sentinel.to_str().unwrap().into()]);
                req.profile = name.into();
                let (mut peer, worker) = connect(policy(), unhealthy, &DaemonRequest::Exec(req));
                assert!(
                    matches!(event(&mut peer), DaemonEvent::Error { code: actual, .. } if actual == code)
                );
                worker.join().unwrap();
                assert!(!sentinel.exists());
            }
        }

        fn collect(peer: &mut BufReader<UnixStream>) -> (String, String, NetworkExecEvidence) {
            let mut stdout = String::new();
            let mut stderr = String::new();
            loop {
                match event(peer) {
                    DaemonEvent::Stdout { chunk } => stdout.push_str(&chunk),
                    DaemonEvent::Stderr { chunk } => stderr.push_str(&chunk),
                    DaemonEvent::Completed(evidence) => return (stdout, stderr, evidence),
                    other => panic!("unexpected {other:?}"),
                }
            }
        }

        #[test]
        fn drains_both_pipes_past_independent_utf8_limits() {
            let mut req = request(
                "printf 'abcé\\n'; printf '123456' >&2; head -c 262144 /dev/zero; head -c 262144 /dev/zero >&2; exit 7",
            );
            req.max_output_bytes = 4;
            let (mut peer, worker) = connect(policy(), healthy, &DaemonRequest::Exec(req));
            assert!(matches!(event(&mut peer), DaemonEvent::Started { .. }));
            let (out, err, evidence) = collect(&mut peer);
            assert_eq!(out, "abc");
            assert_eq!(err, "1234");
            assert!(evidence.stdout_truncated && evidence.stderr_truncated);
            assert_eq!(evidence.exit_code, Some(7));
            worker.join().unwrap();
            assert!(peer.fill_buf().unwrap().is_empty());
        }

        #[test]
        fn long_lines_keep_the_requested_budget_and_redact_across_reads() {
            let mut req = request(concat!(
                "head -c 65536 /dev/zero | tr '\\000' a; ",
                "head -c 65530 /dev/zero | tr '\\000' b >&2; ",
                "printf ' PrivateKey = sensitive\\nnext\\n' >&2",
            ));
            req.max_output_bytes = 1024 * 1024;
            let (mut peer, worker) = connect(policy(), healthy, &DaemonRequest::Exec(req));
            assert!(matches!(event(&mut peer), DaemonEvent::Started { .. }));
            let (out, err, evidence) = collect(&mut peer);
            worker.join().unwrap();
            assert_eq!(out, "a".repeat(65536));
            assert_eq!(
                err,
                format!("{} PrivateKey = [REDACTED]\nnext\n", "b".repeat(65530))
            );
            assert!(!evidence.stdout_truncated && !evidence.stderr_truncated);
        }

        #[test]
        fn redacts_streams_and_argv_and_only_passes_safe_explicit_environment() {
            let mut req = request(concat!(
                "printf '%s:%s:%s:%s:%s\\n' \"$LD_LIBRARY_PATH\" \"$EXPLICIT\" \"$LD_PRELOAD\" \"$API_TOKEN\" \"$HOME\"; ",
                "printf 'Private'; printf 'Key = %s\\n' \"$2\"; ",
                "printf '%s\\n' '-----BEGIN PRIVATE KEY-----' \"$2\" '-----END PRIVATE KEY-----' >&2",
            ));
            req.args
                .extend(["sh".into(), "private-key".into(), "never-visible".into()]);
            for (name, value) in [
                ("LD_LIBRARY_PATH", "/staged"),
                ("EXPLICIT", "ok"),
                ("LD_PRELOAD", "/wrong"),
                ("API_TOKEN", "never-visible"),
            ] {
                req.env.insert(name.into(), value.into());
            }
            let (mut peer, worker) = connect(policy(), healthy, &DaemonRequest::Exec(req));
            assert!(matches!(event(&mut peer), DaemonEvent::Started { .. }));
            let (out, err, evidence) = collect(&mut peer);
            assert_eq!(out, "/staged:ok:::\nPrivateKey = [REDACTED]\n");
            assert_eq!(err, "[REDACTED]\n");
            assert!(
                !serde_json::to_string(&evidence)
                    .unwrap()
                    .contains("never-visible")
            );
            assert!(!evidence.stdout_truncated && !evidence.stderr_truncated);
            worker.join().unwrap();
        }

        #[test]
        fn unrelated_pipelined_cancel_does_not_target_a_future_execution() {
            let (peer, daemon) = UnixStream::pair().unwrap();
            write_frame(&peer, &DaemonRequest::Exec(request("exit 9")));
            write_frame(
                &peer,
                &DaemonRequest::Cancel {
                    exec_id: "stale".into(),
                },
            );
            serve(daemon, &policy(), healthy, spawn::local);
            let mut reader = BufReader::new(peer);
            assert!(matches!(event(&mut reader), DaemonEvent::Started { .. }));
            let (_, _, result) = collect(&mut reader);
            assert!(!result.cancelled);
            assert_eq!(result.exit_code, Some(9));
        }

        #[test]
        fn drains_term_handler_before_escalating() {
            let mut policy = policy();
            policy.kill_grace_ms = 500;
            let req = request(
                "trap 'head -c 262144 /dev/zero >&2; exit 23' TERM; echo ready; while :; do :; done",
            );
            let (mut peer, worker) = connect(policy, healthy, &DaemonRequest::Exec(req));
            let DaemonEvent::Started { exec_id, .. } = event(&mut peer) else {
                panic!("no start")
            };
            assert!(
                matches!(event(&mut peer), DaemonEvent::Stdout { chunk } if chunk == "ready\n")
            );
            write_frame(peer.get_ref(), &DaemonRequest::Cancel { exec_id });
            let (_, err, evidence) = collect(&mut peer);
            worker.join().unwrap();
            assert!(evidence.cancelled && evidence.stderr_truncated);
            assert_eq!(err.len(), 1024);
            assert_eq!(evidence.exit_code, Some(23));
        }

        #[test]
        fn stalled_setup_times_out_before_started() {
            let (peer, daemon) = UnixStream::pair().unwrap();
            let mut policy = policy();
            policy.max_timeout_secs = 1;
            write_frame(&peer, &DaemonRequest::Exec(request("exit 0")));
            let start = Instant::now();
            serve(daemon, &policy, healthy, spawn::stalled);
            assert!(start.elapsed() < Duration::from_secs(3));
            assert!(matches!(
                event(&mut BufReader::new(peer)),
                DaemonEvent::Error {
                    code: Code::Timeout,
                    ..
                }
            ));
        }

        #[test]
        fn cancellation_reaps_before_backpressured_completion() {
            let mut req = request("while :; do printf '%4096s\\n' data; done");
            req.max_output_bytes = 8 * 1024 * 1024;
            let (mut peer, worker) = connect(policy(), healthy, &DaemonRequest::Exec(req));
            let DaemonEvent::Started { exec_id, pid, .. } = event(&mut peer) else {
                panic!("no start")
            };
            assert!(matches!(event(&mut peer), DaemonEvent::Stdout { .. }));
            // Stop consuming output until the kernel send queue is full.
            thread::sleep(Duration::from_millis(100));
            write_frame(peer.get_ref(), &DaemonRequest::Cancel { exec_id });
            thread::sleep(Duration::from_millis(1600));
            assert_gone(-i32::try_from(pid).unwrap());
            let (_, _, result) = collect(&mut peer);
            assert!(result.cancelled);
            worker.join().unwrap();
        }

        #[test]
        fn descendants_cannot_leave_the_supervised_group() {
            const HELPER: &str = "FLEETIX_DAEMON_GROUP_HELPER";
            if std::env::var_os(HELPER).is_some() {
                // SAFETY: both calls target this test helper only.
                unsafe {
                    assert_eq!(libc::setsid(), -1);
                    assert_eq!(io::Error::last_os_error().raw_os_error(), Some(libc::EPERM));
                    assert_eq!(libc::setpgid(0, 0), -1);
                    assert_eq!(io::Error::last_os_error().raw_os_error(), Some(libc::EPERM));
                }
                return;
            }
            let mut req = request("\"$1\" --exact \"$2\"; exit $?");
            req.args.extend([
                "sh".into(),
                std::env::current_exe().unwrap().to_str().unwrap().into(),
                thread::current().name().unwrap().into(),
            ]);
            req.env.insert(HELPER.into(), "1".into());
            let (mut peer, worker) = connect(policy(), healthy, &DaemonRequest::Exec(req));
            assert!(matches!(event(&mut peer), DaemonEvent::Started { .. }));
            let (out, _, evidence) = collect(&mut peer);
            worker.join().unwrap();
            assert_eq!(evidence.exit_code, Some(0), "{out}");
            assert!(out.contains("1 passed"));
        }

        fn assert_gone(pid: i32) {
            // SAFETY: signal zero tests existence without delivering a signal.
            assert_eq!(unsafe { libc::kill(pid, 0) }, -1);
            assert_eq!(io::Error::last_os_error().raw_os_error(), Some(libc::ESRCH));
        }

        #[test]
        fn cancel_deadline_disconnect_and_leader_exit_leave_no_group() {
            // Subreaping is process-wide. Do not adopt other tests' children.
            const CHILD: &str = "FLEETIX_DAEMON_SUBREAPER_TEST";
            if std::env::var_os(CHILD).is_none() {
                let status = Command::new(std::env::current_exe().unwrap())
                    .args(["--exact", thread::current().name().unwrap()])
                    .env(CHILD, "1")
                    .status()
                    .unwrap();
                assert!(status.success());
                return;
            }
            spawn::subreaper().unwrap();
            for trigger in ["cancel", "timeout", "disconnect", "exit"] {
                let mut policy = policy();
                if trigger == "timeout" {
                    policy.max_timeout_secs = 1;
                }
                let mut req = request("trap '' TERM; sleep 30 & echo $!; wait");
                if trigger == "exit" {
                    req = request("sleep 30 & echo $!; exit 0");
                }
                let (mut peer, worker) = connect(policy, healthy, &DaemonRequest::Exec(req));
                let DaemonEvent::Started { exec_id, pid, .. } = event(&mut peer) else {
                    panic!("no start")
                };
                let DaemonEvent::Stdout { chunk } = event(&mut peer) else {
                    panic!("no live output")
                };
                let child = chunk.trim().parse::<i32>().unwrap();
                let start = Instant::now();
                if trigger == "disconnect" {
                    drop(peer);
                } else {
                    if trigger == "cancel" {
                        write_frame(
                            peer.get_ref(),
                            &DaemonRequest::Cancel {
                                exec_id: exec_id.clone(),
                            },
                        );
                    }
                    let (_, _, evidence) = collect(&mut peer);
                    assert_eq!(evidence.exec_id, exec_id);
                    assert_eq!(evidence.cancelled, trigger == "cancel");
                    assert_eq!(evidence.timed_out, trigger == "timeout");
                    if trigger == "exit" {
                        assert_eq!(evidence.exit_code, Some(0));
                    } else {
                        assert_eq!(evidence.signal, Some(libc::SIGKILL));
                    }
                }
                worker.join().unwrap();
                assert!(
                    start.elapsed() < Duration::from_secs(3),
                    "{trigger} delayed"
                );
                assert_gone(child);
                assert_gone(-i32::try_from(pid).unwrap());
            }
        }
    }
}
