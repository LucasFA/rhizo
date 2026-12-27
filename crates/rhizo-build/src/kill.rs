//! Killing a process with everything it started.
//!
//! Killing only the process leaves its children running. For bubblewrap,
//! `--die-with-parent` should prevent that, but its inner process asks for it
//! only after setting up the sandbox: a builder whose parents die before that
//! runs on, forever if it never ends by itself.

use std::fs;
use std::process::{Command, Stdio};
use std::time::Duration;

/// Sends a signal with the shell's `kill`, as the standard library can only
/// kill, and only direct children.
fn signal(signal: &str, pids: &[u32]) {
    let pids = pids.iter().map(u32::to_string);
    let _ = Command::new("/bin/sh")
        .args(["-c", r#"for p in "$@"; do kill -s "$0" "$p"; done"#, signal])
        .args(pids)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

/// A field of `/proc/<pid>/status`, or `None` if there is no such process.
fn status(pid: u32, field: &str) -> Option<String> {
    let text = fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    let value = text.lines().find_map(|l| l.strip_prefix(field)?.strip_prefix(':'))?;
    Some(value.trim().to_owned())
}

/// Kills the process `pid` and all its descendants. `pid` must be a child of
/// this process that has not been waited for, so that it is not reused.
///
/// Each process is stopped before its children are listed, and all are
/// killed only at the end. So none can start another one unseen, and none
/// loses its parent, which is how descendants are found.
pub fn kill_tree(pid: u32) {
    let mut found = vec![pid];
    let mut next = 0;
    while let Some(&pid) = found.get(next) {
        next += 1;
        signal("STOP", &[pid]);
        // It stops soon, but not at once. Don't wait forever for a process
        // that is stuck in the kernel (state D).
        for _ in 0..1000 {
            match status(pid, "State") {
                Some(s) if !s.starts_with(['T', 't', 'Z', 'X']) => {
                    std::thread::sleep(Duration::from_millis(1))
                }
                _ => break,
            }
        }
        let parent = pid.to_string();
        let all = fs::read_dir("/proc").into_iter().flatten().flatten();
        let pids = all.filter_map(|e| e.file_name().to_str()?.parse::<u32>().ok());
        found.extend(pids.filter(|p| status(*p, "PPid").as_ref() == Some(&parent)));
    }
    signal("KILL", &found);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};

    #[test]
    fn kills_descendants() {
        // Each shell prints its process ID. The innermost loops.
        let script = "echo $$; sh -c 'echo $$; sh -c \"echo \\$\\$; while :; do :; done\"; :' & wait";
        let mut child = Command::new("sh").args(["-c", script]).stdout(Stdio::piped()).spawn().unwrap();
        let lines = BufReader::new(child.stdout.take().unwrap()).lines();
        let pids: Vec<u32> = lines.take(3).map(|l| l.unwrap().parse().unwrap()).collect();
        assert_eq!((pids.len(), pids[0]), (3, child.id()));
        kill_tree(child.id());
        child.wait().unwrap();
        for pid in pids {
            // Whoever inherits a killed process may take a while to reap it.
            let gone = || status(pid, "State").is_none_or(|s| s.starts_with(['Z', 'X']));
            assert!((0..1000).any(|_| gone() || {
                std::thread::sleep(Duration::from_millis(5));
                false
            }));
        }
    }
}
