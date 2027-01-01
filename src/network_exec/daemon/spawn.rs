//! Linux child setup and process-group supervision.

use std::ffi::CString;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::os::unix::net::UnixStream;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use super::linux::{Connection, Policy, error};
use crate::network_exec::{
    DaemonEvent, NetworkExecError, NetworkExecErrorCode as Code, NetworkExecEvidence,
    NetworkExecRequest, VpnExecProfile, preflight::redact_sensitive_text,
};

pub(super) fn subreaper() -> io::Result<()> {
    // SAFETY: scalar prctl; adopted children are waited for by group, never globally.
    checked(unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) })
}

fn checked(rc: i32) -> io::Result<()> {
    if rc == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn allowed_env(key: &str) -> bool {
    if key == "LD_LIBRARY_PATH" {
        return true;
    }
    let name = key.to_ascii_uppercase();
    !key.is_empty()
        && !key.contains('=')
        && name != "PATH"
        && !name.starts_with("LD_")
        && ![
            "SECRET",
            "TOKEN",
            "PASSWORD",
            "PRIVATE_KEY",
            "CREDENTIAL",
            "AUTH_SOCK",
            "API_KEY",
        ]
        .iter()
        .any(|needle| name.contains(needle))
}

pub(super) struct Launch {
    cmd: Command,
    gate: UnixStream,
    notifier: UnixStream,
}

fn command(req: &NetworkExecRequest) -> io::Result<Launch> {
    let (gate, child) = UnixStream::pair()?;
    let notifier = child.try_clone()?;
    let mut cmd = Command::new(&req.program);
    cmd.args(&req.args)
        .env_clear()
        .env("PATH", "/run/current-system/sw/bin:/usr/bin:/bin")
        .envs(req.env.iter().filter(|(k, _)| allowed_env(k)))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // Command::spawn waits for exec. Announce the fork before *any* namespace
    // or filesystem setup, and require the supervisor to pin a pidfd first.
    // SAFETY: the live endpoint is captured by value; the two stack buffers
    // have the exact lengths passed to write/read. No allocation after fork.
    unsafe {
        cmd.pre_exec(move || {
            let pid = libc::getpid().to_ne_bytes();
            let mut grant = 0_u8;
            if libc::write(child.as_raw_fd(), pid.as_ptr().cast(), 4) != 4
                || libc::read(child.as_raw_fd(), (&raw mut grant).cast(), 1) != 1
                || grant != 1
            {
                return Err(io::Error::from_raw_os_error(libc::ECANCELED));
            }
            Ok(())
        });
    }
    Ok(Launch {
        cmd,
        gate,
        notifier,
    })
}

// Keep every descendant in the dedicated session's original process group.
// No other session can move one of its members. Reject alternate syscall
// ABIs rather than letting a compatibility binary bypass the two restrictions.
fn confine_group() -> io::Result<()> {
    const fn op(code: u16, k: u32, jt: u8, jf: u8) -> libc::sock_filter {
        libc::sock_filter { code, k, jt, jf }
    }
    const LOAD: u16 = 0x20; // BPF_LD | BPF_W | BPF_ABS
    const EQ: u16 = 0x15; // BPF_JMP | BPF_JEQ | BPF_K
    const RET: u16 = 0x06;
    let arch = if cfg!(target_arch = "x86_64") {
        0xc000_003e
    } else if cfg!(target_arch = "aarch64") {
        0xc000_00b7
    } else {
        return Err(io::Error::from_raw_os_error(libc::ENOTSUP));
    };
    let syscall = |nr| u32::try_from(nr).map_err(|_| io::Error::from_raw_os_error(libc::ENOTSUP));
    let mut rules = [
        op(LOAD, 4, 0, 0), // seccomp_data.arch
        op(EQ, arch, 0, 5),
        op(LOAD, 0, 0, 0),            // seccomp_data.nr
        op(0x54, !0x4000_0000, 0, 0), // BPF_AND: strip the x32 syscall bit
        op(EQ, syscall(libc::SYS_setsid)?, 2, 0),
        op(EQ, syscall(libc::SYS_setpgid)?, 1, 0),
        op(RET, libc::SECCOMP_RET_ALLOW, 0, 0),
        op(RET, libc::SECCOMP_RET_ERRNO | 1, 0, 0), // EPERM
    ];
    let filter = libc::sock_fprog {
        len: 8,
        filter: rules.as_mut_ptr(),
    };
    // SAFETY: filter points to all eight initialized instructions until prctl returns.
    unsafe {
        checked(libc::prctl(
            libc::PR_SET_SECCOMP,
            libc::SECCOMP_MODE_FILTER,
            &raw const filter,
            0,
            0,
        ))
    }
}

#[cfg(test)]
pub(super) fn local(
    req: &NetworkExecRequest,
    _: &VpnExecProfile,
    _: &Policy,
) -> io::Result<Launch> {
    let mut launch = command(req)?;
    // The test shell needs the build sandbox's coreutils, not the NixOS workload PATH.
    launch.cmd.env("PATH", std::env::var_os("PATH").unwrap());
    // SAFETY: same scalar syscalls and group confinement as production.
    unsafe {
        launch.cmd.pre_exec(|| {
            checked(libc::setsid())?;
            checked(libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0))?;
            confine_group()
        });
    }
    Ok(launch)
}

#[cfg(test)]
pub(super) fn stalled(
    req: &NetworkExecRequest,
    _: &VpnExecProfile,
    _: &Policy,
) -> io::Result<Launch> {
    let mut launch = command(req)?;
    // SAFETY: simulate a slow child-side setup with a bounded syscall.
    unsafe {
        launch.cmd.pre_exec(|| {
            libc::sleep(4);
            Ok(())
        });
    }
    Ok(launch)
}

fn redacted_command(req: &NetworkExecRequest) -> Vec<String> {
    let mut hide_next = false;
    std::iter::once(&req.program)
        .chain(&req.args)
        .map(|arg| {
            let text = if hide_next {
                "[REDACTED]".into()
            } else {
                redact_sensitive_text(arg)
            };
            hide_next = matches!(
                arg.to_ascii_lowercase()
                    .replace(['-', '_', ' '], "")
                    .as_str(),
                "privatekey" | "presharedkey" | "password" | "secret" | "token"
            );
            text
        })
        .collect()
}

// Linux capability ABI v3: {version,pid}, two triples of
// {effective,permitted,inheritable}. PID zero selects the calling thread.
const CAP_HEADER: [u32; 2] = [0x2008_0522, 0];

fn require_signal_permission() -> io::Result<()> {
    const CAP_KILL: u32 = 1 << 5;
    let mut header = CAP_HEADER;
    let mut caps = [0_u32; 6];
    // SAFETY: capget receives writable v3 header and data buffers.
    unsafe {
        if libc::syscall(libc::SYS_capget, header.as_mut_ptr(), caps.as_mut_ptr()) < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    if caps[0] & CAP_KILL == 0 {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(())
}

pub(super) fn prepare(
    req: &NetworkExecRequest,
    profile: &VpnExecProfile,
    policy: &Policy,
) -> io::Result<Launch> {
    let uid = policy.workload_uid;
    let gid = policy.workload_gid;
    let cwd = req.cwd.as_deref().unwrap_or(Path::new("/"));
    if !cwd.is_absolute() || matches!(uid, 0 | u32::MAX) || matches!(gid, 0 | u32::MAX) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    // A daemon unable to signal the dropped UID cannot enforce its deadline.
    require_signal_permission()?;
    let cwd = CString::new(cwd.as_os_str().as_bytes())?;
    let net_path = format!("/var/run/netns/{}", profile.namespace);
    let dns_path = CString::new(format!("/etc/netns/{}/resolv.conf", profile.namespace))?;
    let net = File::options()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(&net_path)?;
    // A bind source reached through /proc/self/fd would still belong to the
    // original mount namespace after unshare. Pin a detached clone instead.
    // SAFETY: dns_path is NUL-terminated and remains live through open_tree.
    let fd = unsafe {
        libc::syscall(
            libc::SYS_open_tree,
            libc::AT_FDCWD,
            dns_path.as_ptr(),
            libc::OPEN_TREE_CLONE | libc::OPEN_TREE_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: open_tree returned a new descriptor owned by this launch.
    let dns = unsafe { File::from_raw_fd(i32::try_from(fd).unwrap()) };
    let host = fs::metadata("/proc/self/ns/net")?;
    let target = net.metadata()?;
    if (host.dev(), host.ino()) == (target.dev(), target.ino()) || !dns.metadata()?.is_file() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let net_path = CString::new(net_path)?;
    let mut launch = command(req)?;
    // SAFETY: the files and C strings live in the closure. After fork only
    // syscall wrappers and errno conversion run. Never allocate, log or unwind.
    unsafe {
        launch.cmd.pre_exec(move || {
            // Refuse a replacement between opening the handles and preflight.
            for (file, path) in [(&net, &net_path), (&dns, &dns_path)] {
                let mut pinned = std::mem::zeroed::<libc::stat>();
                let mut current = std::mem::zeroed::<libc::stat>();
                checked(libc::fstat(file.as_raw_fd(), &raw mut pinned))?;
                checked(libc::stat(path.as_ptr(), &raw mut current))?;
                if (pinned.st_dev, pinned.st_ino) != (current.st_dev, current.st_ino) {
                    return Err(io::Error::from_raw_os_error(libc::ESTALE));
                }
            }
            checked(libc::setns(net.as_raw_fd(), libc::CLONE_NEWNET))?;
            checked(libc::unshare(libc::CLONE_NEWNS))?;
            checked(libc::mount(
                std::ptr::null(),
                c"/".as_ptr(),
                std::ptr::null(),
                libc::MS_REC | libc::MS_PRIVATE,
                std::ptr::null(),
            ))?;
            // Attach the exact resolver checked above only to the private tree.
            if libc::syscall(
                libc::SYS_move_mount,
                dns.as_raw_fd(),
                c"".as_ptr(),
                libc::AT_FDCWD,
                c"/etc/resolv.conf".as_ptr(),
                libc::MOVE_MOUNT_F_EMPTY_PATH,
            ) < 0
            {
                return Err(io::Error::last_os_error());
            }
            checked(libc::setsid())?;
            // Preserve Rust's exec-error pipe up to exec, not beyond it.
            if libc::syscall(
                libc::SYS_close_range,
                3_u32,
                u32::MAX,
                libc::CLOSE_RANGE_CLOEXEC,
            ) < 0
            {
                return Err(io::Error::last_os_error());
            }
            checked(libc::setgroups(0, std::ptr::null()))?;
            checked(libc::setresgid(gid, gid, gid))?;
            checked(libc::setresuid(uid, uid, uid))?;
            checked(libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0))?;
            // Clearing permitted and inheritable also clears ambient caps.
            let empty = [0_u32; 6];
            if libc::syscall(libc::SYS_capset, CAP_HEADER.as_ptr(), empty.as_ptr()) < 0 {
                return Err(io::Error::last_os_error());
            }
            confine_group()?;
            // Never resolve a controller-supplied path with daemon privileges.
            checked(libc::chdir(cwd.as_ptr()))
        });
    }
    Ok(launch)
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[derive(PartialEq, Eq)]
enum Stop {
    Exited,
    Cancelled,
    Timeout,
    Disconnected,
    Failed,
}

pub(super) struct Group {
    child: Child,
    pid: i32,
    leader: OwnedFd,
    reaped: bool,
}

impl Drop for Group {
    fn drop(&mut self) {
        if !self.reaped {
            let _ = self.terminate();
        }
    }
}

impl Launch {
    pub(super) fn start(
        self,
        wire: &mut Connection,
        since: Instant,
        timeout: Duration,
    ) -> Result<Group, NetworkExecError> {
        let Self {
            mut cmd,
            mut gate,
            notifier,
        } = self;
        let failed = || error(Code::SpawnFailed, "cannot start isolated workload");
        thread::scope(|scope| {
            let worker = thread::Builder::new()
                .spawn_scoped(scope, move || {
                    let result = cmd.spawn();
                    // Concurrent forks may briefly hold CLOEXEC duplicates.
                    // Signal explicitly rather than waiting on their exec.
                    let _ = notifier.shutdown(std::net::Shutdown::Write);
                    result
                })
                .map_err(|_| failed())?;
            let mut bytes = [0; 4];
            gate.read_exact(&mut bytes).map_err(|_| failed())?;
            let pid = i32::from_ne_bytes(bytes);
            // SAFETY: the fork is blocked on the grant. No exec is allowed
            // until its unique kernel handle is available for cancellation.
            let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
            if fd < 0 {
                let _ = gate.write_all(&[0]);
                return Err(failed());
            }
            // SAFETY: pidfd_open returned a new descriptor owned only here.
            let leader = unsafe { OwnedFd::from_raw_fd(i32::try_from(fd).unwrap()) };
            gate.write_all(&[1]).map_err(|_| failed())?;
            let result = wait_for_exec(&gate, wire, since, timeout);
            if result.is_err() {
                // SIGKILL by pidfd cannot hit a reused PID if spawn already
                // collected a failed exec. A successful racing spawn is owned
                // by Group below and its entire PGID is cleaned up by Drop.
                // SAFETY: live pidfd, no siginfo, no flags.
                unsafe {
                    libc::syscall(
                        libc::SYS_pidfd_send_signal,
                        leader.as_raw_fd(),
                        libc::SIGKILL,
                        std::ptr::null::<libc::siginfo_t>(),
                        0,
                    );
                }
            }
            let child = worker.join().map_err(|_| failed())?;
            let group = child.map(|child| Group {
                child,
                pid,
                leader,
                reaped: false,
            });
            result?;
            group.map_err(|_| failed())
        })
    }
}

fn wait_for_exec(
    gate: &UnixStream,
    wire: &mut Connection,
    since: Instant,
    timeout: Duration,
) -> Result<(), NetworkExecError> {
    loop {
        let remaining = timeout.saturating_sub(since.elapsed());
        if remaining.is_zero() {
            return Err(error(Code::Timeout, "execution deadline expired"));
        }
        let mut fds = [
            watch(gate.as_raw_fd(), libc::POLLIN),
            watch(wire.socket().as_raw_fd(), libc::POLLIN),
        ];
        poll(&mut fds, remaining).map_err(|_| error(Code::SpawnFailed, "cannot monitor exec"))?;
        if fds[1].revents != 0 {
            wire.cancelled(None)
                .map_err(|_| error(Code::ControllerDisconnected, "controller disconnected"))?;
        }
        if fds[0].revents != 0 {
            return Ok(());
        }
    }
}

impl Group {
    fn terminate(&mut self) -> io::Result<ExitStatus> {
        // Do not reap the leader before the last signal: its zombie pins the
        // numeric PGID even when it exits before a TERM-resistant descendant.
        // SAFETY: pid is the positive PID of our still-unreaped group leader.
        unsafe {
            libc::kill(-self.pid, libc::SIGKILL);
        }
        let status = self.child.wait()?;
        self.reaped = true;
        // The daemon is a subreaper. Collect even grandchildren orphaned by
        // TERM, without racing a different worker's wait for its own children.
        loop {
            // SAFETY: the negative group selector is scoped to this job; no status buffer.
            if unsafe { libc::waitpid(-self.pid, std::ptr::null_mut(), 0) } < 0 {
                let e = io::Error::last_os_error();
                if e.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                if e.raw_os_error() != Some(libc::ECHILD) {
                    return Err(e);
                }
                break;
            }
        }
        Ok(status)
    }

    pub(super) fn supervise(
        mut self,
        wire: &mut Connection,
        req: &NetworkExecRequest,
        profile: &VpnExecProfile,
        grace_ms: u64,
        timeout: Duration,
    ) -> NetworkExecEvidence {
        let started_at_unix = now();
        let since = Instant::now();
        let pid = self.child.id();
        let exec_id = format!("{started_at_unix}-{pid}");
        let mut output = [
            Pipe::new(
                self.child.stdout.take().unwrap().into(),
                req.max_output_bytes,
            ),
            Pipe::new(
                self.child.stderr.take().unwrap().into(),
                req.max_output_bytes,
            ),
        ];
        wire.queue(&DaemonEvent::Started {
            exec_id: exec_id.clone(),
            pid,
            started_at_unix,
        });
        let cause = monitor(&self.leader, wire, &exec_id, &mut output, since, timeout)
            .unwrap_or(Stop::Failed);
        if cause != Stop::Exited {
            // SAFETY: the unreaped leader pins the PGID through both signals.
            unsafe { libc::kill(-self.pid, libc::SIGTERM) };
            let grace = Duration::from_millis(grace_ms);
            let sent = Instant::now();
            drain_grace(wire, &mut output, grace);
            thread::sleep(grace.saturating_sub(sent.elapsed()));
        }
        let status = self.terminate().ok();
        let finished_at_unix = now();
        let duration_ms = u64::try_from(since.elapsed().as_millis()).unwrap_or(u64::MAX);
        if cause != Stop::Disconnected {
            for (index, pipe) in output.iter_mut().enumerate() {
                pipe.finish(wire, index);
            }
        }
        NetworkExecEvidence {
            exec_id,
            host: profile.host.clone(),
            profile: profile.profile.clone(),
            namespace: profile.namespace.clone(),
            interface: profile.interface.clone(),
            command: redacted_command(req),
            exit_code: status.as_ref().and_then(ExitStatus::code),
            signal: status.as_ref().and_then(ExitStatusExt::signal),
            timed_out: cause == Stop::Timeout,
            cancelled: matches!(cause, Stop::Cancelled | Stop::Disconnected),
            started_at_unix,
            finished_at_unix,
            duration_ms,
            stdout_truncated: output[0].truncated || !output[0].closed,
            stderr_truncated: output[1].truncated || !output[1].closed,
        }
    }
}

fn monitor(
    leader: &OwnedFd,
    wire: &mut Connection,
    id: &str,
    output: &mut [Pipe; 2],
    since: Instant,
    timeout: Duration,
) -> io::Result<Stop> {
    loop {
        let Ok(ready) = wire.flush() else {
            return Ok(Stop::Disconnected);
        };
        let remaining = timeout.saturating_sub(since.elapsed());
        if remaining.is_zero() {
            return Ok(Stop::Timeout);
        }
        let mut fds = [
            watch(
                wire.socket().as_raw_fd(),
                libc::POLLIN | if ready { 0 } else { libc::POLLOUT },
            ),
            watch(leader.as_raw_fd(), libc::POLLIN),
            output[0].watch(ready),
            output[1].watch(ready),
        ];
        poll(&mut fds, remaining)?;
        if fds[0].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0 {
            match wire.cancelled(Some(id)) {
                Ok(true) => return Ok(Stop::Cancelled),
                Err(_) => return Ok(Stop::Disconnected),
                Ok(false) => {}
            }
        }
        if since.elapsed() >= timeout {
            return Ok(Stop::Timeout);
        }
        if fds[1].revents != 0 {
            return Ok(Stop::Exited);
        }
        read_ready(output, wire, &fds[2..])?;
    }
}

fn watch(fd: RawFd, events: i16) -> libc::pollfd {
    libc::pollfd {
        fd,
        events,
        revents: 0,
    }
}

fn poll(fds: &mut [libc::pollfd], remaining: Duration) -> io::Result<()> {
    let ms = i32::try_from(remaining.as_millis())
        .unwrap_or(i32::MAX)
        .max(1);
    // SAFETY: poll can write revents for exactly the live entries in the slice.
    let rc = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, ms) };
    if rc < 0 {
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::Interrupted {
            return Err(e);
        }
    }
    Ok(())
}

fn drain_grace(wire: &mut Connection, output: &mut [Pipe; 2], budget: Duration) {
    let start = Instant::now();
    while output.iter().any(|p| !p.closed) && start.elapsed() < budget {
        let Ok(ready) = wire.flush() else { break };
        let mut fds = [
            watch(
                if ready { -1 } else { wire.socket().as_raw_fd() },
                libc::POLLOUT,
            ),
            output[0].watch(ready),
            output[1].watch(ready),
        ];
        if poll(&mut fds, budget.saturating_sub(start.elapsed())).is_err()
            || read_ready(output, wire, &fds[1..]).is_err()
        {
            break;
        }
    }
}

fn read_ready(
    output: &mut [Pipe; 2],
    wire: &mut Connection,
    fds: &[libc::pollfd],
) -> io::Result<()> {
    for (index, pipe) in output.iter_mut().enumerate() {
        if fds[index].revents != 0 {
            queue_output(wire, index, pipe.read()?);
        }
    }
    Ok(())
}

fn queue_output(wire: &mut Connection, index: usize, chunk: String) {
    if !chunk.is_empty() {
        wire.queue(&if index == 0 {
            DaemonEvent::Stdout { chunk }
        } else {
            DaemonEvent::Stderr { chunk }
        });
    }
}

struct Pipe {
    file: File,
    remaining: usize,
    closed: bool,
    truncated: bool,
    line: Vec<u8>,
    in_pem: bool,
}

impl Pipe {
    fn new(fd: OwnedFd, remaining: usize) -> Self {
        Self {
            file: fd.into(),
            remaining,
            closed: false,
            truncated: false,
            line: Vec::new(),
            in_pem: false,
        }
    }

    fn watch(&self, ready: bool) -> libc::pollfd {
        watch(
            if ready && !self.closed {
                self.file.as_raw_fd()
            } else {
                -1
            },
            libc::POLLIN,
        )
    }

    fn finish(&mut self, wire: &mut Connection, index: usize) {
        if self.closed {
            return;
        }
        // All group members have been reaped. A simultaneous fork can still
        // hold a CLOEXEC writer. Drain only the bytes queued at this instant,
        // never wait for that unrelated fork or a passed fd to close.
        let mut pending = 0_i32;
        // SAFETY: this live pipe supports FIONREAD into a writable int.
        if unsafe { libc::ioctl(self.file.as_raw_fd(), libc::FIONREAD, &raw mut pending) } < 0 {
            return;
        }
        let mut buf = [0; 8192];
        let mut left = pending.cast_unsigned() as usize;
        while left > 0 {
            let count = left.min(buf.len());
            let Ok(n) = self.file.read(&mut buf[..count]) else {
                return;
            };
            if n == 0 {
                return;
            }
            queue_output(wire, index, self.consume(&buf[..n]));
            left -= n;
        }
        queue_output(wire, index, self.consume(&[]));
    }

    // This is the only reader, and is called only on POLLIN/HUP. Redact
    // logical lines, not read boundaries; never cut a secret at a byte limit.
    fn read(&mut self) -> io::Result<String> {
        let mut buf = [0; 8192];
        let n = self.file.read(&mut buf)?;
        Ok(self.consume(&buf[..n]))
    }

    fn consume(&mut self, bytes: &[u8]) -> String {
        self.closed = bytes.is_empty();
        let mut chunk = String::new();
        for part in bytes.split_inclusive(|b| *b == b'\n') {
            if self.remaining == 0 {
                self.truncated = true;
                break;
            }
            self.line.extend_from_slice(part);
            if part.ends_with(b"\n") {
                self.emit(&mut chunk, 0);
            } else if self.line.len() >= self.remaining.saturating_add(256) {
                // Only truncate past the requested budget. Keep enough lookahead
                // to redact a key or PEM header crossing the output boundary.
                self.emit(&mut chunk, 256);
                self.remaining = 0;
                self.truncated = true;
                break;
            }
        }
        if self.closed && !self.line.is_empty() {
            self.emit(&mut chunk, 0);
        }
        chunk
    }

    fn emit(&mut self, out: &mut String, withhold: usize) {
        let line = String::from_utf8_lossy(&self.line);
        let begins = line.contains("-----BEGIN ") && line.contains("PRIVATE KEY-----");
        let ends = line.contains("-----END ") && line.contains("PRIVATE KEY-----");
        let text = if self.in_pem || begins {
            self.in_pem = !ends;
            if begins {
                "[REDACTED]\n".to_owned()
            } else {
                String::new()
            }
        } else {
            redact_sensitive_text(&line)
        };
        let mut count = self.remaining.min(text.len().saturating_sub(withhold));
        while !text.is_char_boundary(count) {
            count -= 1;
        }
        out.push_str(&text[..count]);
        self.remaining -= count;
        if count < text.len() {
            self.truncated = true;
            self.remaining = 0;
        }
        self.line.clear();
    }
}
