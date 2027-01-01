//! Synchronous client contract. Constructors select a target without connecting.

use std::path::PathBuf;
use std::sync::atomic::AtomicBool;

use super::{
    DaemonEvent, NetworkExecError, NetworkExecEvidence, NetworkExecRequest, NetworkExecTarget,
    ProfileHealthReport,
};

/// Default endpoint of the operator's network execution service.
pub const DEFAULT_SOCKET: &str = "/run/fleetix-network-exec/daemon.sock";

#[cfg(unix)]
pub use transport::connect_socket;

/// Neither transport falls back to running a command on the controller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetworkExecClient {
    pub target: NetworkExecTarget,
}

impl NetworkExecClient {
    /// Address a local daemon socket.
    pub fn local(socket_path: impl Into<PathBuf>) -> Self {
        Self {
            target: NetworkExecTarget::Local {
                socket_path: socket_path.into(),
            },
        }
    }

    /// Address a remote daemon via the named bridge executable.
    pub fn ssh(
        target: impl Into<String>,
        user: impl Into<String>,
        remote_bin: impl Into<PathBuf>,
    ) -> Self {
        Self {
            target: NetworkExecTarget::Ssh {
                target: target.into(),
                user: user.into(),
                remote_bin: remote_bin.into(),
            },
        }
    }
}

#[cfg(not(unix))]
impl NetworkExecClient {
    pub fn inspect(&self, _: &str) -> Result<ProfileHealthReport, NetworkExecError> {
        Err(NetworkExecError::unavailable("Unix socket transport"))
    }

    pub fn exec_streaming(
        &self,
        _: NetworkExecRequest,
        _: impl FnMut(&DaemonEvent),
        _: &AtomicBool,
    ) -> Result<NetworkExecEvidence, NetworkExecError> {
        Err(NetworkExecError::unavailable("Unix socket transport"))
    }
}

#[cfg(unix)]
mod transport {
    use std::io::{self, BufRead, BufReader, Write};
    use std::os::{fd::OwnedFd, unix::net::UnixStream};
    use std::path::Path;
    use std::process::{Child, Command, Stdio};
    use std::sync::atomic::Ordering;
    use std::time::{Duration, Instant};

    use super::{
        AtomicBool, DaemonEvent, NetworkExecClient, NetworkExecError, NetworkExecEvidence,
        NetworkExecRequest, NetworkExecTarget, ProfileHealthReport,
    };
    use crate::network_exec::{DaemonRequest, NetworkExecErrorCode as Code};

    impl NetworkExecClient {
        /// An unhealthy report is a successful inspection, not permission to execute.
        pub fn inspect(&self, profile: &str) -> Result<ProfileHealthReport, NetworkExecError> {
            let mut session = Session::connect(&self.target, 0, Duration::from_secs(30))?;
            let cancel = AtomicBool::new(false);
            session.send(
                &DaemonRequest::Inspect {
                    profile: profile.to_owned(),
                },
                &cancel,
            )?;
            match session.receive(&cancel)? {
                DaemonEvent::InspectResult(report) => Ok(report),
                DaemonEvent::Error { code, message } => Err(NetworkExecError { code, message }),
                _ => Err(protocol("expected an inspection result")),
            }
        }

        /// Deliver every received event in order, including the terminal event.
        /// `true` requests cancellation. A timeout or cancellation before `Started`
        /// returns `Err`; after `Started`, return `Ok` with the `Completed` evidence.
        pub fn exec_streaming(
            &self,
            req: NetworkExecRequest,
            mut on_event: impl FnMut(&DaemonEvent),
            cancel_token: &AtomicBool,
        ) -> Result<NetworkExecEvidence, NetworkExecError> {
            check_cancel(cancel_token)?;
            let timeout = Duration::from_secs(req.timeout_secs);
            let mut session = Session::connect(&self.target, req.max_output_bytes, timeout)?;
            session.send(&DaemonRequest::Exec(req), cancel_token)?;
            loop {
                let event = session.receive(cancel_token)?;
                match &event {
                    DaemonEvent::Started { exec_id, .. } if session.active.is_none() => {
                        session.active = Some(exec_id.clone());
                    }
                    DaemonEvent::Stdout { .. } | DaemonEvent::Stderr { .. }
                        if session.active.is_some() => {}
                    DaemonEvent::Completed(evidence)
                        if session.active.as_ref() == Some(&evidence.exec_id) =>
                    {
                        session.active = None;
                    }
                    DaemonEvent::Error { .. } if session.active.is_none() => {}
                    _ => return Err(protocol("unexpected network execution event")),
                }
                on_event(&event);
                match event {
                    DaemonEvent::Completed(evidence) => return Ok(evidence),
                    DaemonEvent::Error { code, message } => {
                        return Err(NetworkExecError { code, message });
                    }
                    _ => {}
                }
            }
        }
    }

    fn error(code: Code, message: &str) -> NetworkExecError {
        NetworkExecError {
            code,
            message: message.to_owned(),
        }
    }

    fn protocol(message: &str) -> NetworkExecError {
        error(Code::ProtocolError, message)
    }

    fn check_cancel(token: &AtomicBool) -> Result<(), NetworkExecError> {
        if token.load(Ordering::Acquire) {
            return Err(error(Code::Cancelled, "cancelled before execution started"));
        }
        Ok(())
    }

    fn ssh_command(
        target: &str,
        user: &str,
        remote_bin: &Path,
    ) -> Result<Command, NetworkExecError> {
        // Keep both fields safe even when ssh_config expands %h or %r in a shell.
        let valid = |s: &str| {
            !s.is_empty()
                && !s.starts_with('-')
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        };
        if !valid(user) || !(valid(target) || target.parse::<std::net::Ipv6Addr>().is_ok()) {
            return Err(protocol("invalid SSH user or destination"));
        }
        let bin = remote_bin
            .to_str()
            .filter(|s| !s.is_empty() && !s.contains('\0'))
            .ok_or_else(|| NetworkExecError::unavailable("UTF-8 SSH bridge path"))?;
        // OpenSSH passes the remote command to the login shell as a single string.
        // Let the bridge resolve the socket on its own host. Workload argv and
        // environment never leave stdin.
        let quoted = bin.replace('\'', "'\\''");
        let mut command = Command::new("ssh");
        command
            .args(["-T", "-o", "BatchMode=yes", "-o", "ServerAliveInterval=5"])
            .args(["-o", "ServerAliveCountMax=3", "-o", "ConnectTimeout=10"])
            .args(["-o", "ControlPath=none", "-o", "ForkAfterAuthentication=no"])
            .args(["-o", "StdinNull=no"])
            .args(["-l", user, "--", target])
            .arg(format!("'{quoted}' proxy"));
        Ok(command)
    }

    /// Connect without waiting for space in a saturated Linux accept queue.
    /// Both the proxy and the synchronous client must remain interruptible.
    #[cfg(target_os = "linux")]
    pub fn connect_socket(path: &Path) -> io::Result<UnixStream> {
        use std::os::{fd::FromRawFd, unix::ffi::OsStrExt};

        let bytes = path.as_os_str().as_bytes();
        // SAFETY: sockaddr_un consists entirely of integer fields. Zeroing
        // also supplies the trailing NUL for the filesystem socket path.
        let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
        if bytes.is_empty() || bytes.contains(&0) || bytes.len() >= addr.sun_path.len() {
            return Err(io::Error::from(io::ErrorKind::InvalidInput));
        }
        addr.sun_family = libc::sa_family_t::try_from(libc::AF_UNIX).unwrap();
        for (dst, src) in addr.sun_path.iter_mut().zip(bytes) {
            *dst = libc::c_char::from_ne_bytes([*src]);
        }
        let flags = libc::SOCK_STREAM | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK;
        // SAFETY: socket returns a new descriptor or -1. Transfer ownership
        // immediately so every subsequent error path closes the descriptor.
        let fd = unsafe { libc::socket(libc::AF_UNIX, flags, 0) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: fd is exclusively owned and is a Unix stream socket.
        let stream = unsafe { UnixStream::from_raw_fd(fd) };
        let len = libc::socklen_t::try_from(size_of_val(&addr)).unwrap();
        // SAFETY: addr is initialized and valid for len bytes. On Linux a
        // full AF_UNIX backlog returns EAGAIN instead of blocking connect.
        if unsafe { libc::connect(fd, std::ptr::from_ref(&addr).cast(), len) } < 0 {
            return Err(io::Error::last_os_error());
        }
        stream.set_nonblocking(false)?;
        Ok(stream)
    }

    #[cfg(not(target_os = "linux"))]
    pub fn connect_socket(path: &Path) -> io::Result<UnixStream> {
        UnixStream::connect(path)
    }

    const POLL: Duration = Duration::from_millis(50);
    // The local daemon owns TERM/KILL timing. Only the foreground SSH
    // bridge needs a bounded fallback when the remote end stops responding.
    const SSH_CANCEL_GRACE: Duration = Duration::from_secs(5);

    fn disconnected(message: impl Into<String>) -> NetworkExecError {
        NetworkExecError {
            code: Code::ControllerDisconnected,
            message: message.into(),
        }
    }

    fn start_ssh(mut command: Command) -> Result<(UnixStream, Child), NetworkExecError> {
        let unavailable =
            |err: io::Error| disconnected(format!("ssh_bridge_unavailable ({:?})", err.kind()));
        // A socketpair gives both transports identical full-duplex I/O,
        // including cancellable reads without a blocked reader thread.
        let (local, remote) = UnixStream::pair().map_err(unavailable)?;
        let input = remote.try_clone().map_err(unavailable)?;
        let child = command
            .stdin(Stdio::from(OwnedFd::from(input)))
            .stdout(Stdio::from(OwnedFd::from(remote)))
            .spawn()
            .map_err(unavailable)?;
        Ok((local, child))
    }

    fn retryable(err: &io::Error) -> bool {
        matches!(
            err.kind(),
            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut | io::ErrorKind::Interrupted
        )
    }

    /// Owns one operation, including cleanup if the caller's callback unwinds.
    struct Session {
        reader: BufReader<UnixStream>,
        child: Option<Child>,
        opened: Instant,
        start_timeout: Duration,
        active: Option<String>,
        cancelled_at: Option<Instant>,
        frame_limit: usize,
        frame: Vec<u8>,
    }

    impl Session {
        fn connect(
            target: &NetworkExecTarget,
            max_output: usize,
            start_timeout: Duration,
        ) -> Result<Self, NetworkExecError> {
            let opened = Instant::now();
            let (stream, child) = match target {
                NetworkExecTarget::Local { socket_path } => {
                    let stream = connect_socket(socket_path).map_err(|err| {
                        // Only display the character set allowed by networkExec.socketPath.
                        let path = socket_path
                            .to_str()
                            .filter(|s| {
                                s.bytes()
                                    .all(|b| b.is_ascii_alphanumeric() || b"/._-".contains(&b))
                            })
                            .unwrap_or("[REDACTED]");
                        disconnected(format!(
                            "daemon_socket_unavailable ({:?}): {path}",
                            err.kind()
                        ))
                    })?;
                    (stream, None)
                }
                NetworkExecTarget::Ssh {
                    target,
                    user,
                    remote_bin,
                } => {
                    let (local, child) = start_ssh(ssh_command(target, user, remote_bin)?)?;
                    (local, Some(child))
                }
            };
            let session = Self {
                reader: BufReader::new(stream),
                child,
                opened,
                start_timeout,
                active: None,
                cancelled_at: None,
                // JSON can escape a byte as six bytes. Allow room for metadata
                // even when output is disabled, but bound malformed input.
                frame_limit: max_output.saturating_mul(6).saturating_add(1024 * 1024),
                frame: Vec::new(),
            };
            let stream = session.reader.get_ref();
            stream
                .set_read_timeout(Some(POLL))
                .and_then(|()| stream.set_write_timeout(Some(POLL)))
                .map_err(|_| disconnected("session_disconnected: setup"))?;
            Ok(session)
        }

        fn check_start(&self, token: &AtomicBool) -> Result<(), NetworkExecError> {
            check_cancel(token)?;
            if self.opened.elapsed() >= self.start_timeout {
                return Err(error(
                    Code::Timeout,
                    "daemon did not respond before deadline",
                ));
            }
            Ok(())
        }

        fn send(
            &self,
            request: &DaemonRequest,
            token: &AtomicBool,
        ) -> Result<(), NetworkExecError> {
            let mut frame = serde_json::to_vec(request).map_err(|_| protocol("invalid request"))?;
            frame.push(b'\n');
            let mut rest = frame.as_slice();
            let start = Instant::now();
            while !rest.is_empty() {
                self.check_start(token)?;
                if start.elapsed() >= Duration::from_secs(15) {
                    return Err(error(Code::Timeout, "request write timed out"));
                }
                match self.reader.get_ref().write(rest) {
                    Err(e) if retryable(&e) => {}
                    Ok(0) | Err(_) => return Err(disconnected("session_disconnected: write")),
                    Ok(n) => rest = &rest[n..],
                }
            }
            Ok(())
        }

        fn cancel(&mut self) {
            if let Some(exec_id) = &self.active {
                self.cancelled_at = Some(Instant::now());
                let request = DaemonRequest::Cancel {
                    exec_id: exec_id.clone(),
                };
                // Completion can race cancellation. Still drain queued evidence
                // if the daemon has already closed its end of the stream.
                if let Ok(mut frame) = serde_json::to_vec(&request) {
                    frame.push(b'\n');
                    let _ = self.reader.get_ref().write_all(&frame);
                }
            }
        }

        fn receive(&mut self, token: &AtomicBool) -> Result<DaemonEvent, NetworkExecError> {
            self.frame.clear();
            loop {
                if self.active.is_none() {
                    self.check_start(token)?;
                } else if let Some(sent) = self.cancelled_at {
                    if self.child.is_some() && sent.elapsed() >= SSH_CANCEL_GRACE {
                        return Err(disconnected("session_disconnected: cancellation"));
                    }
                } else if token.load(Ordering::Acquire) {
                    self.cancel();
                }
                let buf = match self.reader.fill_buf() {
                    Ok([]) if !self.frame.is_empty() => {
                        return Err(protocol("unterminated event frame"));
                    }
                    Err(e) if retryable(&e) => continue,
                    Ok([]) | Err(_) => return Err(disconnected("session_disconnected: read")),
                    Ok(buf) => buf,
                };
                let end = buf.iter().position(|&b| b == b'\n');
                let n = end.unwrap_or(buf.len());
                if n > self.frame_limit - self.frame.len() {
                    return Err(protocol("event exceeds frame limit"));
                }
                self.frame.extend_from_slice(&buf[..n]);
                self.reader.consume(n + usize::from(end.is_some()));
                if end.is_some() {
                    return serde_json::from_slice(&self.frame)
                        .map_err(|_| protocol("invalid event frame"));
                }
            }
        }
    }

    impl Drop for Session {
        fn drop(&mut self) {
            if self.active.is_some() && self.cancelled_at.is_none() {
                self.cancel();
                if self.child.is_some() {
                    // Already-buffered output is not an ACK. Give SSH a real
                    // forwarding interval even on callback unwind.
                    std::thread::sleep(POLL);
                }
            }
            let _ = self.reader.get_ref().shutdown(std::net::Shutdown::Both);
            if let Some(child) = &mut self.child {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use serde_json::json;
        use std::os::unix::net::UnixListener;
        use std::sync::mpsc;
        use std::thread;

        fn with_daemon<T>(
            serve: impl FnOnce(BufReader<UnixStream>, DaemonRequest) + Send,
            run: impl FnOnce(NetworkExecClient) -> T,
        ) -> T {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("daemon.sock");
            let listener = UnixListener::bind(&path).unwrap();
            thread::scope(|scope| {
                scope.spawn(move || {
                    let (stream, _) = listener.accept().unwrap();
                    stream
                        .set_read_timeout(Some(Duration::from_secs(3)))
                        .unwrap();
                    let mut peer = BufReader::new(stream);
                    let req = request(&mut peer);
                    serve(peer, req);
                });
                run(NetworkExecClient::local(path))
            })
        }

        fn request(peer: &mut BufReader<UnixStream>) -> DaemonRequest {
            let mut line = String::new();
            peer.read_line(&mut line).unwrap();
            assert!(line.ends_with('\n'));
            serde_json::from_str(&line).unwrap()
        }

        fn exec() -> NetworkExecRequest {
            NetworkExecRequest {
                profile: "vpn".into(),
                program: "tool".into(),
                args: vec!["a\nb".into(), String::new()],
                env: [("K".into(), "x=y".into())].into(),
                cwd: Some("/tmp".into()),
                timeout_secs: 30,
                max_output_bytes: 4096,
            }
        }

        const START: &str = r#"{"type":"started","exec_id":"job","pid":42,"started_at_unix":1}"#;

        fn completed(cancelled: bool) -> serde_json::Value {
            json!({
                "type":"completed","exec_id":"job","host":"node","profile":"vpn",
                "namespace":"ns","interface":"wg0","command":["tool"],
                "exit_code":if cancelled { None } else { Some(7) },
                "signal":if cancelled { Some(15) } else { None },
                "timed_out":false,"cancelled":cancelled,"started_at_unix":1,
                "finished_at_unix":2,"duration_ms":900,
                "stdout_truncated":false,"stderr_truncated":false
            })
        }

        #[test]
        fn missing_socket_reports_kind_and_endpoint() {
            // TMPDIR may contain characters that require masking the whole endpoint.
            let dir = tempfile::tempdir_in("/tmp").unwrap();
            let path = dir.path().join("daemon.sock");
            let err = NetworkExecClient::local(&path).inspect("vpn").unwrap_err();
            assert_eq!(err.code, Code::ControllerDisconnected);
            assert_eq!(
                err.message,
                format!("daemon_socket_unavailable (NotFound): {}", path.display())
            );
        }

        #[test]
        fn socket_diagnostic_redacts_key_material() {
            let dir = tempfile::tempdir_in("/tmp").unwrap();
            let path = dir.path().join("PrivateKey=secret");
            let err = NetworkExecClient::local(path).inspect("vpn").unwrap_err();
            assert_eq!(
                err.message,
                "daemon_socket_unavailable (NotFound): [REDACTED]"
            );
        }

        #[test]
        fn missing_ssh_reports_only_the_launch_error_kind() {
            let dir = tempfile::tempdir().unwrap();
            let mut command = ssh_command("node", "operator", Path::new("private")).unwrap();
            command.env("PATH", dir.path());
            let err = start_ssh(command).unwrap_err();
            assert_eq!(err.code, Code::ControllerDisconnected);
            assert_eq!(err.message, "ssh_bridge_unavailable (NotFound)");
        }

        #[test]
        fn closed_peer_before_request_is_a_session_disconnect() {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("daemon.sock");
            let listener = UnixListener::bind(&path).unwrap();
            let target = NetworkExecClient::local(path).target;
            let session = Session::connect(&target, 0, Duration::from_secs(3)).unwrap();
            drop(listener.accept().unwrap());
            let request = DaemonRequest::Inspect {
                profile: "vpn".into(),
            };
            let err = session.send(&request, &AtomicBool::new(false)).unwrap_err();
            assert_eq!(err.code, Code::ControllerDisconnected);
            assert_eq!(err.message, "session_disconnected: write");
        }

        #[test]
        fn eof_after_started_is_a_session_disconnect() {
            let err = with_daemon(
                |peer, _| writeln!(peer.get_ref(), "{START}").unwrap(),
                |client| client.exec_streaming(exec(), |_| {}, &AtomicBool::new(false)),
            )
            .unwrap_err();
            assert_eq!(err.code, Code::ControllerDisconnected);
            assert_eq!(err.message, "session_disconnected: read");
        }

        #[test]
        fn inspect_returns_unhealthy_report_and_preserves_wire_errors() {
            let report = with_daemon(
                |peer, req| {
                    assert_eq!(
                        req,
                        DaemonRequest::Inspect {
                            profile: "a\nb".into()
                        }
                    );
                    let frame = json!({
                        "type":"inspect_result",
                        "profile":{"profile":"a\nb","host":"node","namespace":"ns",
                                   "interface":"wg0","dns_servers":[]},
                        "netns_exists":true,"interface_up":true,"default_route_v4":true,
                        "default_route_v6":false,"dns_resolv_present":true,
                        "isolation_table_loaded":false,"handshake_age_secs":null,
                        "rx_bytes":5,"tx_bytes":6,"healthy":false,"failure_reasons":["isolation"]
                    });
                    writeln!(peer.get_ref(), "{frame}").unwrap();
                },
                |client| client.inspect("a\nb"),
            )
            .unwrap();
            assert!(!report.healthy);
            assert_eq!(report.failure_reasons, ["isolation"]);

            let err = with_daemon(
                |peer, _| {
                    writeln!(
                        peer.get_ref(),
                        "{}",
                        json!({"type":"error","code":"profile_unknown","message":"unknown"})
                    )
                    .unwrap();
                },
                |client| client.inspect("missing"),
            )
            .unwrap_err();
            assert_eq!(err.code, Code::ProfileUnknown);
        }

        #[test]
        fn streams_both_channels_before_the_daemon_completes() {
            let (tx, rx) = mpsc::channel();
            let mut received = Vec::new();
            let evidence = with_daemon(
                move |peer, req| {
                    assert_eq!(req, DaemonRequest::Exec(exec()));
                    let mut socket = peer.get_ref();
                    writeln!(socket, "{START}").unwrap();
                    writeln!(socket, "{}", json!({"type":"stdout","chunk":"one\ntwo"})).unwrap();
                    writeln!(socket, "{}", json!({"type":"stderr","chunk":"err"})).unwrap();
                    rx.recv_timeout(Duration::from_secs(2)).unwrap();
                    writeln!(socket, "{}", completed(false)).unwrap();
                },
                |client| {
                    client.exec_streaming(
                        exec(),
                        |event| {
                            received.push(event.clone());
                            if matches!(event, DaemonEvent::Stderr { .. }) {
                                tx.send(()).unwrap();
                            }
                        },
                        &AtomicBool::new(false),
                    )
                },
            )
            .unwrap();
            assert_eq!(evidence.exit_code, Some(7));
            assert!(matches!(received.as_slice(),
            [DaemonEvent::Started { .. }, DaemonEvent::Stdout { chunk: out },
             DaemonEvent::Stderr { chunk: err }, DaemonEvent::Completed(last)]
             if out == "one\ntwo" && err == "err" && last == &evidence));
        }

        #[test]
        fn cancel_during_partial_frame_drains_output_and_returns_evidence() {
            let token = AtomicBool::new(false);
            let (tx, rx) = mpsc::channel();
            let flag = &token;
            let mut output = String::new();
            let evidence = with_daemon(
                move |mut peer, _| {
                    write!(peer.get_ref(), "{START}\n{{\"type\":\"std").unwrap();
                    rx.recv_timeout(Duration::from_secs(2)).unwrap();
                    flag.store(true, Ordering::Release);
                    assert_eq!(
                        request(&mut peer),
                        DaemonRequest::Cancel {
                            exec_id: "job".into()
                        }
                    );
                    writeln!(
                        peer.get_ref(),
                        "out\",\"chunk\":\"tail\"}}\n{}",
                        completed(true)
                    )
                    .unwrap();
                    let mut rest = String::new();
                    assert_eq!(peer.read_line(&mut rest).unwrap(), 0);
                },
                |client| {
                    client.exec_streaming(
                        exec(),
                        |event| match event {
                            DaemonEvent::Started { .. } => tx.send(()).unwrap(),
                            DaemonEvent::Stdout { chunk } => output.push_str(chunk),
                            _ => {}
                        },
                        &token,
                    )
                },
            )
            .unwrap();
            assert_eq!(output, "tail");
            assert!(evidence.cancelled);
            assert_eq!(evidence.signal, Some(15));
        }

        #[test]
        fn cancellation_before_started_closes_stream_without_an_id() {
            let token = AtomicBool::new(false);
            let err = with_daemon(
                |mut peer, _| {
                    token.store(true, Ordering::Release);
                    assert_eq!(peer.read_line(&mut String::new()).unwrap(), 0);
                },
                |client| client.exec_streaming(exec(), |_| panic!("unexpected event"), &token),
            )
            .unwrap_err();
            assert_eq!(err.code, Code::Cancelled);
        }

        #[test]
        fn rejects_truncated_frames_and_mismatched_completions() {
            let mut wrong = completed(false);
            wrong["exec_id"] = json!("other");
            for frame in [format!("{START}\n{wrong}\n"), START.to_owned()] {
                let err = with_daemon(
                    |peer, _| {
                        peer.get_ref().write_all(frame.as_bytes()).unwrap();
                    },
                    |client| client.exec_streaming(exec(), |_| {}, &AtomicBool::new(false)),
                )
                .unwrap_err();
                assert_eq!(err.code, Code::ProtocolError);
            }
        }

        #[test]
        fn callback_unwind_sends_cancel_before_eof() {
            with_daemon(
                |mut peer, _| {
                    let frames = format!("{START}\n{{\"type\":\"stdout\",\"chunk\":\"a\"}}\n");
                    peer.get_ref().write_all(frames.as_bytes()).unwrap();
                    assert_eq!(
                        request(&mut peer),
                        DaemonRequest::Cancel {
                            exec_id: "job".into()
                        }
                    );
                    assert_eq!(peer.read_line(&mut String::new()).unwrap(), 0);
                },
                |client| {
                    assert!(
                        std::panic::catch_unwind(|| {
                            client.exec_streaming(
                                exec(),
                                |_| panic!("stop"),
                                &AtomicBool::new(false),
                            )
                        })
                        .is_err()
                    );
                },
            );
        }

        #[test]
        fn bridge_gets_cancel_on_drop_even_with_buffered_output() {
            let (local, remote) = UnixStream::pair().unwrap();
            let mut child = Command::new("sh")
                .args([
                    "-c",
                    "printf 'ready\\nqueued\\n'; read -r frame; echo \"$frame\" >&2",
                ])
                .stdin(Stdio::from(OwnedFd::from(remote.try_clone().unwrap())))
                .stdout(Stdio::from(OwnedFd::from(remote)))
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            let captured = child.stderr.take().unwrap();
            let mut session = Session {
                reader: BufReader::new(local),
                child: Some(child),
                opened: Instant::now(),
                start_timeout: Duration::from_secs(5),
                active: Some("job".into()),
                cancelled_at: None,
                frame_limit: 4096,
                frame: Vec::new(),
            };
            session.reader.read_line(&mut String::new()).unwrap();
            assert!(session.reader.fill_buf().unwrap().starts_with(b"queued"));
            drop(session);
            assert_eq!(
                serde_json::from_reader::<_, DaemonRequest>(captured).unwrap(),
                DaemonRequest::Cancel {
                    exec_id: "job".into()
                }
            );
        }

        #[test]
        fn ssh_keeps_the_bridge_path_one_literal_shell_word() {
            let path = "/opt/a b/'quoted'; $(printf injected)\n$HOME";
            let command = ssh_command("node-1", "operator", Path::new(path)).unwrap();
            assert_eq!(command.get_program(), "ssh");
            let args: Vec<_> = command.get_args().map(|a| a.to_str().unwrap()).collect();
            for option in [
                "BatchMode=yes",
                "ServerAliveInterval=5",
                "ServerAliveCountMax=3",
                "ConnectTimeout=10",
            ] {
                assert!(args.windows(2).any(|pair| pair == ["-o", option]));
            }
            assert!(!args.contains(&"-f"));
            let remote = args.last().unwrap();
            assert!(args.ends_with(&["-l", "operator", "--", "node-1", remote]));
            let output = Command::new("sh")
                .arg("-c")
                .arg(format!("set -- {remote}; printf '%s\\0' \"$@\""))
                .output()
                .unwrap();
            assert!(output.status.success());
            assert_eq!(output.stdout, format!("{path}\0proxy\0").as_bytes());
        }

        #[test]
        fn ssh_rejects_option_and_destination_injection() {
            let bin = Path::new("fleetix-network");
            for invalid in [
                "",
                "-oProxyCommand=bad",
                "user@host",
                "a;id",
                "x\nbad",
                "$(id)",
            ] {
                assert!(ssh_command(invalid, "operator", bin).is_err());
                assert!(ssh_command("node", invalid, bin).is_err());
            }
            assert!(ssh_command("::1", "operator", bin).is_ok());
            assert!(ssh_command("node", "operator", Path::new("bad\0path")).is_err());
        }
    }
}
