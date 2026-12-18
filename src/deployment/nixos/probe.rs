//! Bounded transport selection and parsing for line-oriented host checks.
use nix_manager_core::ssh::SshTarget;
use serde::Serialize;
use std::net::{IpAddr, SocketAddr, TcpStream};
use std::process::Command;
use std::time::Duration;

pub fn endpoint_reachable(ip: &str, port: u16, timeout: Duration) -> bool {
    ip.parse::<IpAddr>()
        .is_ok_and(|ip| TcpStream::connect_timeout(&SocketAddr::new(ip, port), timeout).is_ok())
}

/// An explicit destination user takes precedence over the caller's default.
pub fn ssh(destination: &str, port: u16, default_user: &str, timeout: u64) -> Command {
    let (user, host) = destination
        .split_once('@')
        .unwrap_or((default_user, destination));
    SshTarget::new(host, port, user)
        .with_timeout(timeout)
        .command("bash -s")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Status {
    Pass,
    Fail,
    Skip,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TestResult {
    pub name: String,
    pub status: Status,
    pub detail: String,
}

pub fn parse_results(s: &str) -> Vec<TestResult> {
    let mut out = Vec::new();
    for line in s.lines() {
        let Some(rest) = line.trim_start().strip_prefix("TEST ") else {
            continue;
        };
        let mut parts = rest.splitn(3, ' ');
        let name = parts.next().unwrap_or("").trim().to_string();
        let status_str = parts.next().unwrap_or("").trim();
        let detail = parts.next().unwrap_or("").trim().to_string();
        let status = match status_str {
            "PASS" => Status::Pass,
            "FAIL" => Status::Fail,
            "SKIP" => Status::Skip,
            _ => continue,
        };
        if name.is_empty() {
            continue;
        }
        out.push(TestResult {
            name,
            status,
            detail,
        });
    }
    out
}
