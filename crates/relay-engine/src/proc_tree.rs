//! Process-tree termination for agent-run commands.
//!
//! A shell command can spawn grandchildren (`npm run dev`, `sleep 1000 &`, build
//! workers) that outlive the shell and keep its pipes open. Killing only the
//! shell leaves them running, so the runner terminates the whole tree.
//!
//! * Unix: the shell is spawned as the leader of a new process group; the group
//!   gets SIGTERM, a bounded grace period, then SIGKILL.
//! * Windows: the tree is terminated with `taskkill /T /F`. (A Job Object would
//!   need `unsafe` Win32 calls, which the workspace forbids.)

use std::time::Duration;
use tokio::process::{Child, Command};

/// How long processes get to exit after SIGTERM before SIGKILL.
#[cfg(unix)]
pub(crate) const TERM_GRACE: Duration = Duration::from_secs(2);
/// Upper bound on reaping the child after the final kill.
const REAP_LIMIT: Duration = Duration::from_secs(2);

/// Configure `command` so its child leads a fresh process group (unix).
pub(crate) fn configure(command: &mut Command) {
    #[cfg(unix)]
    command.process_group(0);
    #[cfg(not(unix))]
    let _ = command;
}

/// Kills the command's process tree on drop unless disarmed, so a dropped
/// future cannot leak grandchildren.
pub(crate) struct TreeGuard {
    pid: Option<u32>,
}

impl TreeGuard {
    pub(crate) fn new(child: &Child) -> Self {
        Self { pid: child.id() }
    }

    /// The tree is gone or was handled; do nothing on drop.
    pub(crate) fn disarm(&mut self) {
        self.pid = None;
    }

    /// Terminate the tree gracefully, escalate to a kill, and reap `child`.
    pub(crate) async fn terminate(&mut self, child: &mut Child) {
        let Some(pid) = self.pid.take() else {
            let _ = child.kill().await;
            return;
        };
        imp::terminate(pid, child).await;
    }
}

impl Drop for TreeGuard {
    fn drop(&mut self) {
        if let Some(pid) = self.pid.take() {
            imp::kill_now(pid);
        }
    }
}

#[cfg(unix)]
mod imp {
    use super::{Child, Duration, REAP_LIMIT, TERM_GRACE};
    use rustix::process::{Pid, Signal, kill_process_group, test_kill_process_group};

    fn group(pid: u32) -> Option<Pid> {
        Pid::from_raw(i32::try_from(pid).ok()?)
    }

    fn signal(pid: u32, sig: Signal) {
        if let Some(pgid) = group(pid) {
            // ESRCH (group already gone) is expected and harmless.
            let _ = kill_process_group(pgid, sig);
        }
    }

    fn group_alive(pid: u32) -> bool {
        group(pid).is_some_and(|pgid| test_kill_process_group(pgid).is_ok())
    }

    pub(super) fn kill_now(pid: u32) {
        signal(pid, Signal::KILL);
    }

    pub(super) async fn terminate(pid: u32, child: &mut Child) {
        signal(pid, Signal::TERM);
        // Wait for the shell to be reaped and the whole group to empty, bounded.
        let graceful = async {
            let _ = child.wait().await;
            while group_alive(pid) {
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        };
        let _ = tokio::time::timeout(TERM_GRACE, graceful).await;
        // Always escalate: the leader may be gone while members ignore SIGTERM.
        signal(pid, Signal::KILL);
        let _ = tokio::time::timeout(REAP_LIMIT, child.wait()).await;
    }
}

#[cfg(windows)]
mod imp {
    use super::{Child, REAP_LIMIT};

    fn taskkill() -> std::process::Command {
        use std::os::windows::process::CommandExt as _;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let mut cmd = std::process::Command::new("taskkill");
        cmd.creation_flags(CREATE_NO_WINDOW)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        cmd
    }

    pub(super) fn kill_now(pid: u32) {
        let _ = taskkill()
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .spawn();
    }

    pub(super) async fn terminate(pid: u32, child: &mut Child) {
        let mut cmd = tokio::process::Command::from(taskkill());
        cmd.args(["/PID", &pid.to_string(), "/T", "/F"]);
        let _ = tokio::time::timeout(REAP_LIMIT, cmd.status()).await;
        // Fallback in case taskkill is unavailable.
        let _ = child.start_kill();
        let _ = tokio::time::timeout(REAP_LIMIT, child.wait()).await;
    }
}
