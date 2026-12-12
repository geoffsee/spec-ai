//! Process-group spawning and signalling (Unix).
//!
//! Every job runs as the leader of a new process group, so the whole tree it
//! starts (short of deliberate `setsid` escapes) can be signalled at once and
//! checked for emptiness after the leader exits.

use std::collections::BTreeMap;
use std::io;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};

use crate::contract::ExitInfo;

/// Spawns `program` as the leader of a new process group with exactly `env`.
pub(crate) fn spawn_group(
    program: &str,
    args: &[String],
    cwd: &Path,
    env: &BTreeMap<String, String>,
    stdin: Stdio,
    stdout: Stdio,
    stderr: Stdio,
) -> io::Result<Child> {
    let mut command = Command::new(program);
    command
        .args(args)
        .current_dir(cwd)
        .env_clear()
        .envs(env)
        .stdin(stdin)
        .stdout(stdout)
        .stderr(stderr)
        .process_group(0);
    command.spawn()
}

/// Sends `signal` to the process group `pgid`. Returns `false` when the
/// group no longer exists.
pub(crate) fn signal_group(pgid: i32, signal: i32) -> bool {
    if pgid <= 1 {
        return false;
    }
    // SAFETY: killpg has no memory-safety preconditions; pgid > 1 guarantees
    // we never address "every process" or our own group by accident.
    let rc = unsafe { libc::killpg(pgid, signal) };
    rc == 0 || io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
}

/// Whether any process remains in the group `pgid`.
pub(crate) fn group_alive(pgid: i32) -> bool {
    signal_group(pgid, 0)
}

/// Marks the current process (the guardian) as a child subreaper on Linux so
/// orphaned job descendants are reparented here instead of leaking as zombies
/// under a container's non-reaping PID 1.
pub(crate) fn enable_subreaper() {
    #[cfg(target_os = "linux")]
    // SAFETY: PR_SET_CHILD_SUBREAPER takes a single integer flag (1 = enable).
    // Failures (e.g. under restrictive seccomp) are benign and ignored.
    unsafe {
        let _ = libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0);
    }
}

/// Reaps any terminated, reparented descendants belonging to process group
/// `pgid` without blocking. Call only after the group's leader has already been
/// reaped so `waitpid(-pgid, ...)` cannot steal a live leader's exit status.
pub(crate) fn reap_group(pgid: i32) {
    if pgid <= 1 {
        return;
    }
    let mut status: libc::c_int = 0;
    loop {
        // SAFETY: pgid > 1 ensures `-pgid < -1`, targeting only process group `pgid`.
        let rc = unsafe { libc::waitpid(-pgid, &mut status, libc::WNOHANG) };
        if rc <= 0 {
            break;
        }
    }
}

/// Converts an exit status.
pub(crate) fn exit_info(status: ExitStatus) -> ExitInfo {
    ExitInfo {
        code: status.code(),
        signal: status.signal(),
    }
}

/// Closes every descriptor above 2 except `keep`, so nothing the launching
/// process leaked can be inherited further down the tree.
pub(crate) fn close_inherited_fds(keep: &[i32]) {
    // SAFETY: sysconf and close take plain integers; closing a descriptor
    // that is not open just returns EBADF.
    unsafe {
        let max = libc::sysconf(libc::_SC_OPEN_MAX);
        let max = if max <= 0 {
            1024
        } else {
            max.min(65_536) as i32
        };
        for fd in 3..max {
            if !keep.contains(&fd) {
                libc::close(fd);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn test_group_signal_reaches_descendants() {
        enable_subreaper();
        let env: BTreeMap<String, String> = crate::allowlisted_env();
        let mut child = spawn_group(
            "/bin/sh",
            &["-c".into(), "sleep 30 & sleep 30 & wait".into()],
            Path::new("/"),
            &env,
            Stdio::null(),
            Stdio::null(),
            Stdio::null(),
        )
        .unwrap();
        let pgid = child.id() as i32;
        std::thread::sleep(Duration::from_millis(100));
        assert!(group_alive(pgid));
        assert!(signal_group(pgid, libc::SIGKILL));
        let status = child.wait().unwrap();
        assert_eq!(exit_info(status).signal, Some(libc::SIGKILL));
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            reap_group(pgid);
            if !group_alive(pgid) || Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(!group_alive(pgid), "descendants survived the group kill");
    }

    #[test]
    fn test_env_is_exactly_what_was_given() {
        let mut env = BTreeMap::new();
        env.insert("PATH".to_string(), "/usr/bin:/bin".to_string());
        env.insert("ONLY_ME".to_string(), "1".to_string());
        let child = spawn_group(
            "/usr/bin/env",
            &[],
            Path::new("/"),
            &env,
            Stdio::null(),
            Stdio::piped(),
            Stdio::null(),
        )
        .unwrap();
        let out = child.wait_with_output().unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        let mut keys: Vec<&str> = text.lines().filter_map(|l| l.split('=').next()).collect();
        keys.sort();
        assert_eq!(keys, vec!["ONLY_ME", "PATH"]);
    }
}
