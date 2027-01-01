//! Operator CLI and foreground SSH bridge for the network execution daemon.

use std::fs::File;
use std::io::{self, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use clap::Parser;
use fleetix::network_exec::{
    DaemonConfig, DaemonEvent, NetworkExecError, NetworkExecErrorCode as Code, NetworkExecEvidence,
    NetworkExecRequest,
    client::{DEFAULT_SOCKET, NetworkExecClient},
    daemon,
};

#[derive(Parser)]
#[command(
    name = "fleetix-network",
    about = "Inspect and run commands in Fleetix network profiles"
)]
enum Cli {
    /// Check a profile without starting a workload.
    Inspect {
        #[arg(long, value_name = "NAME")]
        profile: String,
        #[arg(long, value_name = "PATH")]
        socket: Option<PathBuf>,
        /// Print the full health report as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Run a program directly, without a shell.
    Exec {
        #[arg(long, value_name = "NAME")]
        profile: String,
        #[arg(long, default_value_t = 300, value_name = "N")]
        timeout_secs: u64,
        #[arg(long, value_name = "K=V")]
        env: Vec<String>,
        #[arg(long, value_name = "DIR")]
        cwd: Option<PathBuf>,
        #[arg(long, value_name = "PATH")]
        socket: Option<PathBuf>,
        /// Emit all events as newline-delimited JSON on stdout.
        #[arg(long)]
        json_events: bool,
        #[arg(last = true, required = true, num_args = 1.., value_name = "PROGRAM")]
        command: Vec<String>,
    },
    #[cfg(unix)]
    /// Bridge stdin/stdout to the daemon until either end closes.
    Proxy {
        #[arg(long, value_name = "PATH")]
        socket: Option<PathBuf>,
    },
    /// Serve the local network execution socket.
    Daemon {
        #[arg(long, value_name = "JSON_PATH")]
        config: PathBuf,
    },
}

fn invalid(message: &str) -> NetworkExecError {
    NetworkExecError {
        code: Code::ProtocolError,
        message: message.to_owned(),
    }
}

fn json_line(value: &impl serde::Serialize) -> io::Result<()> {
    let mut out = io::stdout().lock();
    serde_json::to_writer(&mut out, value)?;
    out.write_all(b"\n")?;
    out.flush()
}

#[cfg(unix)]
fn stream_events(
    client: &NetworkExecClient,
    request: NetworkExecRequest,
    json: bool,
    cancel: &AtomicBool,
) -> Result<u8, NetworkExecError> {
    use std::os::fd::AsFd;
    use std::sync::mpsc::{self, RecvTimeoutError};
    use std::time::Duration;

    // Keep at most one write in flight. A slow consumer applies backpressure,
    // but a full pipe cannot trap the controller in write(2) after SIGINT.
    // Use independent descriptors so process exit never needs a stdio lock
    // held by a blocked writer.
    let mut stdout = File::from(
        io::stdout()
            .as_fd()
            .try_clone_to_owned()
            .map_err(|_| invalid("cannot open stdout"))?,
    );
    let mut stderr = File::from(
        io::stderr()
            .as_fd()
            .try_clone_to_owned()
            .map_err(|_| invalid("cannot open stderr"))?,
    );
    let (send, events) = mpsc::sync_channel::<(bool, Vec<u8>)>(1);
    let (ack, written) = mpsc::channel();
    std::thread::spawn(move || {
        for (is_err, bytes) in events {
            let out = if is_err { &mut stderr } else { &mut stdout };
            if ack.send(out.write_all(&bytes)).is_err() {
                break;
            }
        }
    });
    let emit = |event: &DaemonEvent| -> io::Result<()> {
        let frame = match event {
            // The top-level error path emits daemon and local errors once.
            DaemonEvent::Error { .. } => return Ok(()),
            _ if json => {
                let mut bytes = serde_json::to_vec(event)?;
                bytes.push(b'\n');
                (false, bytes)
            }
            DaemonEvent::Stdout { chunk } => (false, chunk.as_bytes().to_vec()),
            DaemonEvent::Stderr { chunk } => (true, chunk.as_bytes().to_vec()),
            _ => return Ok(()),
        };
        send.send(frame).map_err(|_| io::ErrorKind::BrokenPipe)?;
        loop {
            match written.recv_timeout(Duration::from_millis(50)) {
                Ok(result) => return result,
                Err(RecvTimeoutError::Timeout) if !cancel.load(Ordering::Acquire) => {}
                Err(_) => return Err(io::ErrorKind::BrokenPipe.into()),
            }
        }
    };
    let mut output_failed = false;
    let mut interrupted = false;
    let result = client.exec_streaming(
        request,
        |event| {
            if !output_failed && emit(event).is_err() {
                output_failed = true;
                interrupted = cancel.swap(true, Ordering::AcqRel);
            }
        },
        cancel,
    );
    if interrupted {
        // Never try to print another frame to the same blocked pipe.
        return Ok(130);
    }
    if output_failed {
        return Err(invalid("could not write network execution output"));
    }
    result.map(|evidence| status(&evidence))
}

fn status(evidence: &NetworkExecEvidence) -> u8 {
    if evidence.timed_out {
        124
    } else if evidence.cancelled {
        130
    } else if let Some(signal) = evidence.signal {
        u8::try_from(signal.saturating_add(128)).unwrap_or(125)
    } else {
        evidence
            .exit_code
            .and_then(|n| u8::try_from(n).ok())
            .unwrap_or(125)
    }
}

fn execute(
    client: &NetworkExecClient,
    request: NetworkExecRequest,
    json: bool,
) -> Result<u8, NetworkExecError> {
    let cancel = Arc::new(AtomicBool::new(false));
    for signal in [signal_hook::consts::SIGINT, signal_hook::consts::SIGTERM] {
        signal_hook::flag::register(signal, Arc::clone(&cancel))
            .map_err(|_| invalid("could not register cancellation handler"))?;
    }
    #[cfg(unix)]
    {
        stream_events(client, request, json, &cancel)
    }
    #[cfg(not(unix))]
    client
        .exec_streaming(request, |_| {}, &cancel)
        .map(|evidence| status(&evidence))
}

#[cfg(unix)]
fn proxy(path: &std::path::Path) -> io::Result<()> {
    use std::os::fd::AsFd;
    use std::{sync::mpsc, thread};

    // Explicit reads avoid blocking a pipe reader behind another socket-to-pipe
    // splice while the daemon waits for the next controller frame.
    fn pump(mut input: impl io::Read, mut output: impl Write) -> io::Result<()> {
        let mut buf = [0; 8192];
        loop {
            match input.read(&mut buf) {
                Ok(0) => return Ok(()),
                Ok(n) => output.write_all(&buf[..n])?,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
    }

    let socket = fleetix::network_exec::client::connect_socket(path)?;
    let writer = socket.try_clone()?;
    // Use unbuffered descriptors: even a blocked stdout must not hold the
    // process open on stdin EOF. The CLI exits on the first finished pump.
    let input = File::from(io::stdin().as_fd().try_clone_to_owned()?);
    let output = File::from(io::stdout().as_fd().try_clone_to_owned()?);
    let (tx, rx) = mpsc::channel();
    let done = tx.clone();
    thread::spawn(move || {
        let _ = done.send(pump(input, writer));
    });
    thread::spawn(move || {
        let _ = tx.send(pump(socket, output));
    });
    rx.recv().map_err(io::Error::other)?
}

fn socket_path(explicit: Option<PathBuf>) -> Result<PathBuf, NetworkExecError> {
    if let Some(path) = explicit {
        return Ok(path);
    }
    match File::open("/etc/fleetix/network-exec.json") {
        Ok(file) => serde_json::from_reader::<_, DaemonConfig>(file)
            .map(|config| config.socket_path)
            .map_err(|_| invalid("invalid daemon config")),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(DEFAULT_SOCKET.into()),
        Err(_) => Err(invalid("cannot open daemon config")),
    }
}

fn run(cli: Cli) -> Result<u8, NetworkExecError> {
    match cli {
        Cli::Inspect {
            profile,
            socket,
            json,
        } => {
            let report = NetworkExecClient::local(socket_path(socket)?).inspect(&profile)?;
            if json {
                json_line(&report).map_err(|_| invalid("cannot write inspection report"))?;
            } else {
                let health = if report.healthy {
                    "healthy"
                } else {
                    "unhealthy"
                };
                println!("{profile}: {health}");
                for reason in report.failure_reasons {
                    println!("  {reason}");
                }
            }
            Ok(u8::from(!report.healthy))
        }
        Cli::Exec {
            profile,
            timeout_secs,
            env,
            cwd,
            socket,
            json_events,
            command,
        } => {
            let env = env
                .into_iter()
                .map(|entry| {
                    let (key, value) = entry
                        .split_once('=')
                        .filter(|(k, _)| !k.is_empty())
                        .ok_or_else(|| invalid("expected --env K=V"))?;
                    Ok((key.to_owned(), value.to_owned()))
                })
                .collect::<Result<_, NetworkExecError>>()?;
            let mut command = command.into_iter();
            let request = NetworkExecRequest {
                profile,
                program: command.next().ok_or_else(|| invalid("missing program"))?,
                args: command.collect(),
                env,
                cwd,
                timeout_secs,
                max_output_bytes: 1024 * 1024,
            };
            execute(
                &NetworkExecClient::local(socket_path(socket)?),
                request,
                json_events,
            )
        }
        #[cfg(unix)]
        Cli::Proxy { socket } => {
            proxy(&socket_path(socket)?).map_err(|_| NetworkExecError {
                code: Code::ControllerDisconnected,
                message: "daemon proxy connection failed".to_owned(),
            })?;
            Ok(0)
        }
        Cli::Daemon { config } => {
            let file = File::open(config).map_err(|_| invalid("cannot open daemon config"))?;
            let config: DaemonConfig =
                serde_json::from_reader(file).map_err(|_| invalid("invalid daemon config"))?;
            daemon::run_daemon(config)?;
            Ok(0)
        }
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let json = matches!(
        cli,
        Cli::Inspect { json: true, .. }
            | Cli::Exec {
                json_events: true,
                ..
            }
    );
    match run(cli) {
        Ok(code) => ExitCode::from(code),
        Err(err) => {
            let code = match err.code {
                Code::Timeout => 124,
                Code::Cancelled => 130,
                Code::SpawnFailed => 126,
                _ => 125,
            };
            if json {
                let _ = json_line(&DaemonEvent::Error {
                    code: err.code,
                    message: err.message,
                });
            } else {
                eprintln!("fleetix-network: {err}");
            }
            ExitCode::from(code)
        }
    }
}
