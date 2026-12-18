//! Bubblewrap runs the app in a new session. Interrupting its monitor
//! instead would kill the sandbox before the app can clean up.
use super::runtime::Lease;
use crate::cmd::RunningPidGuard;
use eyre::{Result, ensure};
use rustix::process::{Pid, PidfdFlags, Signal, pidfd_open, pidfd_send_signal};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::process::ExitStatusExt;
use std::process::{Child, ExitStatus};
use std::time::Duration;

pub(super) fn run(lease: &Lease, spawn: impl FnOnce() -> Result<Child>) -> Result<ExitStatus> {
    let result = wait(lease, spawn);
    if mise_util::cancel::is_cancelled() {
        return Err(crate::request_exit(130));
    }
    result
}

fn wait(lease: &Lease, spawn: impl FnOnce() -> Result<Child>) -> Result<ExitStatus> {
    let running = lease.before_launch()?;
    if mise_util::cancel::is_cancelled() {
        running.finish()?;
        return Err(crate::request_exit(130));
    }
    let mut child = match spawn() {
        Ok(child) => child,
        Err(err) => {
            running.finish()?;
            return Err(err);
        }
    };
    // Keep the collection blocker on an uncertain wait, as for host apps.
    let mut pinned = None;
    let status =
        RunningPidGuard::wait_supervised(&mut child, Duration::from_millis(500), |monitor| {
            interrupt(monitor, &mut pinned)
        })?;
    // Killing the monitor initiates namespace teardown but does not wait
    // for it. Keep the marker if we cannot establish both processes exited.
    if let Some((init, app)) = pinned {
        ensure!(
            exited(&app) && exited(&init),
            "sandbox processes still running"
        );
    } else {
        ensure!(
            status.signal() != Some(nix::libc::SIGKILL),
            "sandbox monitor killed before payload was identified"
        );
    }
    running.finish()?;
    Ok(status)
}

// With --unshare-pid Bubblewrap creates an init process under the monitor,
// then runs the app under init. Never trust a bare PID across a race with
// exit. Pin the app first, then recheck the chain up to our unreaped child.
fn interrupt(monitor: u32, pinned: &mut Option<(OwnedFd, OwnedFd)>) -> bool {
    let Some((init, app)) = payload(monitor) else {
        return false;
    };
    let open = |pid| pidfd_open(Pid::from_raw(pid)?, PidfdFlags::empty()).ok();
    let (Some(init_fd), Some(app_fd)) = (open(init as i32), open(app as i32)) else {
        return false;
    };
    if single_child(init) != Some(app) || single_child(monitor) != Some(init) {
        return false;
    }
    let delivered = pidfd_send_signal(&app_fd, Signal::INT).is_ok();
    *pinned = Some((init_fd, app_fd));
    delivered
}

// A pidfd becomes readable on exit, including when a different process
// owns the zombie. No PID lookup after the monitor has been reaped.
fn exited(pidfd: &OwnedFd) -> bool {
    use nix::libc;
    let mut fd = libc::pollfd {
        fd: pidfd.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: fd is a single writable pollfd and pidfd stays open for the call.
    let ready = unsafe { libc::poll(&mut fd, 1, 35) };
    ready == 1 && fd.revents & libc::POLLIN != 0
}

fn payload(monitor: u32) -> Option<(u32, u32)> {
    let init = single_child(monitor)?;
    Some((init, single_child(init)?))
}

fn single_child(parent: u32) -> Option<u32> {
    std::fs::read_to_string(format!("/proc/{parent}/task/{parent}/children"))
        .ok()?
        .trim()
        .parse()
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn killed_monitor_without_pinned_payload_keeps_blocker() -> Result<()> {
        let root = tempfile::tempdir()?;
        let cache = super::super::runtime::Runtime::open(root.path(), "test")?;
        let err = wait(&cache.lease, || {
            Ok(std::process::Command::new("/bin/sh")
                .args(["-c", "kill -KILL $$"])
                .spawn()?)
        })
        .unwrap_err();
        assert!(err.to_string().contains("monitor killed"));
        assert!(std::fs::read_dir(&cache.store)?.any(|entry| {
            entry
                .unwrap()
                .file_name()
                .as_encoded_bytes()
                .starts_with(b".mise-running-")
        }));
        Ok(())
    }

    #[test]
    fn live_payload_blocks_cleanup_until_exit() -> Result<()> {
        let mut child = std::process::Command::new("/bin/sh")
            .args(["-c", "read -r line"])
            .stdin(std::process::Stdio::piped())
            .spawn()?;
        let fd = pidfd_open(
            Pid::from_raw(child.id() as i32).unwrap(),
            PidfdFlags::empty(),
        )?;
        assert!(!exited(&fd));
        child.kill()?;
        child.wait()?;
        assert!(exited(&fd));
        Ok(())
    }
}
