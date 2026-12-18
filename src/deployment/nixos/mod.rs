//! Conventional NixOS rebuilds. Callers own inventory, admission, publication and UI.
use anyhow::{Result, ensure};
use std::path::Path;
use std::process::{Command, Stdio};

pub mod attempt;
pub mod checkpoint;
pub mod probe;
pub mod reconcile;
pub mod train;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RebuildPlan {
    Local {
        target_host: String,
        build_host: String,
        use_substitutes: bool,
    },
    LocalWithBuilder {
        target_host: String,
        build_host: String,
        use_substitutes: bool,
    },
    DelegateToBuildHost {
        target_host: String,
        build_host: String,
        repo_dir: String,
        use_substitutes: bool,
    },
    RemoteTargetFromBuildHost {
        target_host: String,
        build_host: String,
        use_substitutes: bool,
    },
}

/// Resolve the builder checkout only when work must be delegated to it.
pub fn plan(
    current_host: &str,
    target_host: &str,
    build_host: &str,
    use_substitutes: bool,
    checkout: impl FnOnce(&str) -> Result<String>,
) -> Result<RebuildPlan> {
    if current_host == target_host && current_host == build_host {
        return Ok(RebuildPlan::Local {
            target_host: target_host.to_string(),
            build_host: build_host.to_string(),
            use_substitutes,
        });
    }

    if current_host == target_host {
        return Ok(RebuildPlan::LocalWithBuilder {
            target_host: target_host.to_string(),
            build_host: build_host.to_string(),
            use_substitutes,
        });
    }

    if current_host != build_host {
        let flake_root = checkout(build_host)?;
        return Ok(RebuildPlan::DelegateToBuildHost {
            target_host: target_host.to_string(),
            build_host: build_host.to_string(),
            repo_dir: flake_root,
            use_substitutes,
        });
    }

    Ok(RebuildPlan::RemoteTargetFromBuildHost {
        target_host: target_host.to_string(),
        build_host: build_host.to_string(),
        use_substitutes,
    })
}

/// All safety hooks are mandatory, including on prepared activation.
pub trait Run {
    type Artifact;

    fn realise(&mut self) -> Result<Self::Artifact>;
    fn publish(&mut self, candidate: &Self::Artifact) -> Result<()>;
    fn database_cutover_preflight(&mut self) -> Result<()>;
    fn token_check(&mut self) -> Result<()>;
    fn pre_hooks(&mut self) -> Result<()>;
    fn dry_activate(&mut self, candidate: &Self::Artifact) -> Result<()>;
    fn migration_guard(&mut self, candidate: &Self::Artifact) -> Result<()>;
    fn activation_audit(&mut self, candidate: &Self::Artifact) -> Result<()>;
    fn activate(&mut self, candidate: &Self::Artifact) -> Result<()>;
}

pub fn prepare<R: Run>(run: &mut R) -> Result<R::Artifact> {
    let candidate = run.realise()?;
    run.publish(&candidate)?;
    Ok(candidate)
}

pub fn activate_prepared<R: Run>(run: &mut R, candidate: &R::Artifact) -> Result<()> {
    run.database_cutover_preflight()?;
    run.token_check()?;
    run.pre_hooks()?;
    run.publish(candidate)?;
    activate(run, candidate)
}

pub fn activate<R: Run>(run: &mut R, candidate: &R::Artifact) -> Result<()> {
    run.dry_activate(candidate)?;
    run.migration_guard(candidate)?;
    run.activation_audit(candidate)?;
    run.activate(candidate)
}

pub fn realise_drv_args(
    drv: &str,
    gc_root: &Path,
    builder: Option<&str>,
) -> Vec<std::ffi::OsString> {
    let mut args: Vec<std::ffi::OsString> = Vec::new();
    if let Some(builder) = builder {
        args.extend(
            remote_builder_args(builder)
                .into_iter()
                .map(std::ffi::OsString::from),
        );
    }
    // Publication belongs to the explicit private stage, never an ambient hook.
    args.extend(["--option".into(), "post-build-hook".into(), "".into()]);
    args.extend([
        "--add-root".into(),
        gc_root.as_os_str().to_os_string(),
        "--indirect".into(),
    ]);
    args.push("--realise".into());
    args.push(drv.into());
    args
}

pub fn remote_builder_args(builder: &str) -> [String; 6] {
    [
        "--option".into(),
        "builders".into(),
        builder.into(),
        "--option".into(),
        "max-jobs".into(),
        "0".into(),
    ]
}

pub fn timed<T>(millis: &mut u128, operation: impl FnOnce() -> T) -> T {
    let start = std::time::Instant::now();
    let result = operation();
    *millis += start.elapsed().as_millis();
    result
}

pub fn transfer_candidate_verified(
    candidate: &str,
    target: &str,
    already_prepared: bool,
    copy: impl FnOnce(&str, &str) -> Result<()>,
    verify: impl Fn(&str, &str) -> Result<bool>,
    ssh_copy_ms: &mut u128,
    target_verify_ms: &mut u128,
) -> Result<bool> {
    if already_prepared && timed(target_verify_ms, || verify(candidate, target))? {
        return Ok(false);
    }
    timed(ssh_copy_ms, || copy(candidate, target))?;
    ensure!(
        timed(target_verify_ms, || verify(candidate, target))?,
        "candidate closure is incomplete on {target} after copy"
    );
    Ok(true)
}

/// The caller must trust the candidate before allowing unsigned copies.
pub fn copy_args<'a>(store_url: &'a str, candidate: &'a str) -> [&'a str; 5] {
    ["copy", "--to", store_url, candidate, "--no-check-sigs"]
}

pub fn remote_path_info_command(path: &str, store_url: &str, deadline: &str) -> Command {
    let mut command = Command::new("timeout");
    command
        .args([
            "--kill-after=1s",
            deadline,
            "nix",
            "path-info",
            "--store",
            store_url,
            "--recursive",
            path,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null());
    command
}

pub fn remote_store_url(target: &str, daemon: &str) -> String {
    use std::fmt::Write;
    let mut url = format!("ssh-ng://{target}?remote-program=");
    for byte in daemon.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                url.push(char::from(byte));
            }
            _ => write!(url, "%{byte:02X}").expect("writing to String cannot fail"),
        }
    }
    url
}

/// A failed persistence step is terminal. A failed activation may still be running.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Activation {
    BuildOnly,
    Trial,
    Persistent,
}

pub fn activate_with(
    mode: Activation,
    persist: impl FnOnce() -> Result<()>,
    switch: impl FnOnce() -> Result<()>,
    record_failure: impl FnOnce() -> Result<()>,
) -> Result<()> {
    match mode {
        Activation::BuildOnly => return Ok(()),
        Activation::Trial => (),
        Activation::Persistent => {
            if let Err(error) = persist() {
                if let Err(write) = record_failure() {
                    return Err(
                        error.context(format!("cannot record the failed activation: {write:#}"))
                    );
                }
                return Err(error);
            }
        }
    }
    switch()
}

/// Serialize activation against the same target lock used by local frontends.
pub fn locked_command(primary: &str, fallback: &str, wait_seconds: u64, script: &str) -> String {
    let quote = |value: &str| format!("'{}'", value.replace('\'', "'\\''"));
    let mode = if wait_seconds == 0 {
        "-n".to_owned()
    } else {
        format!("-w {wait_seconds}")
    };
    format!(
        "lock={}; if [ ! -e \"$lock\" ]; then lock={}; fi; exec flock {mode} \"$lock\" sh -c {}",
        quote(primary),
        quote(fallback),
        quote(script)
    )
}
