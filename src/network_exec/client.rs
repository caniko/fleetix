//! Synchronous client contract. Constructors select a target without connecting.

use std::path::PathBuf;
use std::sync::atomic::AtomicBool;

use super::{
    DaemonEvent, NetworkExecError, NetworkExecEvidence, NetworkExecRequest, NetworkExecTarget,
    ProfileHealthReport,
};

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

    /// An unhealthy report is a successful inspection, not permission to execute.
    pub fn inspect(&self, _profile: &str) -> Result<ProfileHealthReport, NetworkExecError> {
        Err(NetworkExecError::unavailable("network inspection"))
    }

    /// Deliver every received event in order, including the terminal event.
    /// `true` requests cancellation. A timeout or cancellation before `Started`
    /// returns `Err`; after `Started`, return `Ok` with the `Completed` evidence.
    pub fn exec_streaming(
        &self,
        _req: NetworkExecRequest,
        _on_event: impl FnMut(&DaemonEvent),
        _cancel_token: &AtomicBool,
    ) -> Result<NetworkExecEvidence, NetworkExecError> {
        Err(NetworkExecError::unavailable("network execution"))
    }
}
