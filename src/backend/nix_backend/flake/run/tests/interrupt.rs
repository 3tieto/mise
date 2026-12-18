use super::*;
use crate::cmd::{CmdLineRunner, track_sigint};
use nix::sys::signal::{SIGINT, kill};
use nix::unistd::{Pid, getpgid, getpgrp, getsid};
use std::process::Stdio;
use std::thread;
use std::time::Instant;

const MODE: &str = "__MISE_TEST_FLAKE_INTERRUPT";

// Install real signal handlers only in a disposable test process. Hold its
// stdin open so even a broken waiter cannot leave the test app behind on EOF.
#[test]
fn parent_only_interrupt() -> Result<()> {
    if let Some(marker) = std::env::var_os(MODE) {
        let marker = Path::new(&marker);
        let mode = marker.file_name().unwrap().to_str().unwrap();
        let code = exercise(mode)?;
        fs::write(marker, code.to_string())?;
        return Ok(());
    }
    #[cfg(target_os = "linux")]
    interrupt_cases(&["late", "worker"])?;
    interrupt_cases(&["early", "cleanup", "missed", "stuck", "wrapper", "delayed"])
}

#[cfg(target_os = "linux")]
#[test]
fn sandbox_parent_only_interrupt() -> Result<()> {
    if let Err(err) = mise_pkg_nix_build::check_sandbox() {
        eprintln!("skipping sandbox interrupts because Bubblewrap is unavailable: {err}");
        return Ok(());
    }
    interrupt_cases(&[
        "sandbox-early",
        "sandbox-cleanup",
        "sandbox-missed",
        "sandbox-stuck",
    ])
}

fn interrupt_cases(modes: &[&str]) -> Result<()> {
    let name = concat!(module_path!(), "::parent_only_interrupt");
    let (_, name) = name.split_once("::").unwrap();
    for &mode in modes {
        let tmp = tempfile::tempdir()?;
        let marker = tmp.path().join(mode);
        // The app may still need its controlling terminal with piped stdin.
        let terminal = nix::pty::openpty(None, None)?;
        let mut helper = Command::new(std::env::current_exe()?)
            .args(["--exact", name, "--nocapture"])
            .env_remove("MISE_TASK_PGID_MANAGED")
            .env(MODE, &marker)
            .stdin(Stdio::piped())
            .stdout(Stdio::from(terminal.slave))
            .spawn()?;
        #[cfg(target_os = "linux")]
        if mode == "cleanup" {
            nix::unistd::write(&terminal.master, b"answer\n")?;
        }
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            if let Some(status) = helper.try_wait()? {
                assert!(status.success(), "{mode}: {status}");
                let expected = if matches!(mode, "late" | "delayed") {
                    "0"
                } else {
                    "130"
                };
                assert_eq!(fs::read_to_string(&marker)?, expected, "{mode}");
                break;
            }
            if Instant::now() >= deadline {
                let _ = helper.kill();
                let _ = helper.wait();
                eyre::bail!("{mode}: app did not stop");
            }
            thread::sleep(Duration::from_millis(10));
        }
    }
    Ok(())
}

fn exercise(mode: &str) -> Result<i32> {
    track_sigint();
    let sandboxed = mode.starts_with("sandbox-");
    let mode = mode.strip_prefix("sandbox-").unwrap_or(mode);
    // Only the monitor PID is host-visible for a sandboxed app.
    let pid_file = if sandboxed { "monitor" } else { "pid" };
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let cache = runtime::Runtime::open(root, "test")?;
    let mut dir = Prefix::new(root, &cache.lease)?;
    let path = dir.path.clone();
    drop(cache);
    let mut command = Command::new("/bin/sh");
    // Only this helper owns the private terminal. On Linux, a session
    // leader acquires a controlling terminal by reopening the slave.
    #[cfg(target_os = "linux")]
    if matches!(mode, "cleanup" | "late") && !sandboxed {
        nix::unistd::setsid()?;
        let _tty = fs::File::open(nix::unistd::ttyname(io::stdout())?)?;
        assert_eq!(nix::unistd::tcgetpgrp(io::stdout())?, getpgrp());
    }
    command.current_dir(root).args([
        "-c",
        r#"
        [ ! -t 0 ] && [ -t 1 ] || exit 88
        if [ "$2" = prompt ]; then
            read -r reply </dev/tty && [ "$reply" = answer ] || exit 89
        fi
        trap 'exit 99' TERM
        trap '/bin/sleep 0.1 && echo done > cleaned; exit 0' INT
        if [ "$1" = stuck ]; then trap '' TERM INT; fi
        echo "$$" > pid
        if [ "$1" = worker ]; then
            # The app handles INT and exits, leaving an interrupt-ignoring worker.
            /bin/sh -c 'trap "" INT; echo $$ > worker; : > ready; exec /bin/sleep 6' &
        elif [ "$1" = wrapper ]; then
            # Wait synchronously for a real external child. A PID-only
            # interrupt leaves this command blocked until escalation.
            /bin/sh -c '
                trap "echo done > child-cleaned; exit 0" INT
                : > ready
                read -r line
            '
        else
            : > ready
        fi
        read -r line
    "#,
        "sh",
        mode,
        if cfg!(target_os = "linux") && mode == "cleanup" && !sandboxed {
            "prompt"
        } else {
            ""
        },
    ]);
    if mode == "early" {
        interrupt_parent();
    }
    if matches!(mode, "late" | "delayed") {
        // Race a real, already running child with the sweep before registration.
        let mut child = command.spawn()?;
        let start = Instant::now();
        while !root.join("ready").exists() {
            assert!(start.elapsed() < Duration::from_secs(3));
            thread::sleep(Duration::from_millis(1));
        }
        interrupt_parent();
        CmdLineRunner::kill_all(SIGINT);
        let status = if mode == "late" {
            RunningPidGuard::wait_foreground(&mut child, Duration::from_millis(500))?
        } else {
            let start = Instant::now();
            RunningPidGuard::wait_supervised(&mut child, Duration::from_millis(500), |pid| {
                start.elapsed() >= Duration::from_millis(440)
                    && kill(Pid::from_raw(pid as i32), SIGINT).is_ok()
            })?
        };
        assert!(root.join("cleaned").exists());
        return Ok(status.code().unwrap());
    }
    let result = thread::scope(|scope| {
        if mode != "early" {
            scope.spawn(|| {
                let start = Instant::now();
                while !root.join("ready").exists() || !root.join(pid_file).exists() {
                    assert!(start.elapsed() < Duration::from_secs(3));
                    thread::sleep(Duration::from_millis(1));
                }
                let pid = Pid::from_raw(
                    fs::read_to_string(root.join(pid_file))
                        .unwrap()
                        .trim()
                        .parse()
                        .unwrap(),
                );
                let group = getpgid(Some(pid)).unwrap();
                let session = getsid(Some(pid)).unwrap();
                interrupt_parent();
                // The two dispatches made by exit_signal and main on Ctrl-C.
                // A child registered between the two misses the first pass.
                if mode != "missed" {
                    CmdLineRunner::kill_all(SIGINT);
                }
                crate::exit::kill_all();
                assert_eq!(group, if sandboxed { pid } else { getpgrp() });
                assert_eq!(session, getsid(None).unwrap());
            });
        }
        #[cfg(target_os = "linux")]
        if sandboxed {
            return sandbox::run(&dir.lease, || launch_sandbox(root, command));
        }
        run_app(command, &mut dir).wrap_err("running verified flake app")
    });
    drop(dir);
    let code = crate::exit::requested_exit_code(&result.unwrap_err()).unwrap();
    assert!(!path.exists());
    assert_eq!(fs::read_dir(root.join("runtime/store"))?.count(), 0);
    if mode == "early" {
        assert!(!root.join(pid_file).exists());
    } else {
        let pid = Pid::from_raw(fs::read_to_string(root.join(pid_file))?.trim().parse()?);
        assert_eq!(kill(pid, None), Err(nix::errno::Errno::ESRCH));
        #[cfg(target_os = "linux")]
        if mode == "worker" {
            let worker: u32 = fs::read_to_string(root.join("worker"))?.trim().parse()?;
            // An orphan can still be waiting for init to reap it.
            if let Ok(stat) = fs::read_to_string(format!("/proc/{worker}/stat")) {
                assert!(stat.contains(") Z "), "{stat}");
            }
        }
        if mode == "wrapper" {
            assert!(root.join("child-cleaned").exists());
        }
        if mode != "stuck" {
            assert!(root.join("cleaned").exists());
        }
    }
    Ok(code)
}

fn interrupt_parent() {
    kill(Pid::this(), SIGINT).unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while !mise_util::cancel::is_cancelled() {
        assert!(Instant::now() < deadline);
        thread::yield_now();
    }
}

// Exercise real Bubblewrap signal routing with a disposable writable
// marker directory. The production cached program only mounts its store.
#[cfg(target_os = "linux")]
fn launch_sandbox(root: &Path, command: Command) -> Result<std::process::Child> {
    use std::os::unix::process::CommandExt;

    let child = Command::new("/usr/bin/bwrap")
        .env_clear()
        .process_group(0)
        .args([
            "--die-with-parent",
            "--new-session",
            "--unshare-all",
            "--dev",
            "/dev",
            "--proc",
            "/proc",
        ])
        .args([
            "--ro-bind",
            "/bin/sh",
            "/bin/sh",
            "--ro-bind",
            "/bin/sleep",
            "/bin/sleep",
        ])
        .args([
            "--ro-bind-try",
            "/lib",
            "/lib",
            "--ro-bind-try",
            "/lib64",
            "/lib64",
        ])
        .arg("--bind")
        .arg(root)
        .args(["/work", "--chdir", "/work", "--"])
        .arg(command.get_program())
        .args(command.get_args())
        .spawn()?;
    fs::write(root.join("monitor"), child.id().to_string()).unwrap();
    Ok(child)
}
