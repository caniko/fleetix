//! Daemon entry point. No socket is opened by the contract stub.

use super::{DaemonConfig, NetworkExecError};

/// Refuse startup until the daemon can enforce isolation and authorization.
pub fn run_daemon(_config: DaemonConfig) -> Result<(), NetworkExecError> {
    Err(NetworkExecError::unavailable("network execution daemon"))
}
