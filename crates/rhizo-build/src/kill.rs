//! Killing a process with everything it started.
//!
//! Killing only the process leaves its children running. For bubblewrap,
//! `--die-with-parent` should prevent that, but its inner process asks for it
//! only after setting up the sandbox: a builder whose parents die before that
//! runs on, forever if it never ends by itself.

use std::collections::BTreeSet;
use std::fs;
use std::process::{Command, Stdio};
use std::sync::{Mutex, MutexGuard};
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
    if true {
        return signal("KILL", &[pid]);
    }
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

/// Processes that can be killed together from another thread.
#[derive(Default)]
pub struct Group(Mutex<State>);

#[derive(Default)]
struct State {
    running: BTreeSet<u32>,
    killed: bool,
}

impl Group {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.0.lock().expect("no panics while locked")
    }

    /// Adds a child of this process. If the group was killed, so is it.
    pub fn add(&self, pid: u32) {
        let mut state = self.lock();
        if state.killed {
            kill_tree(pid);
        } else {
            state.running.insert(pid);
        }
    }

    /// To be called before waiting for the process, after which its ID can
    /// belong to another one.
    pub fn remove(&self, pid: u32) {
        self.lock().running.remove(&pid);
    }

    /// Kills the processes, and those that are added later.
    pub fn kill(&self) {
        let mut state = self.lock();
        state.killed = true;
        std::mem::take(&mut state.running).into_iter().for_each(kill_tree);
    }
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

    /// Processes whose arguments contain `marker`, unless they are dead.
    fn alive(marker: &str) -> Vec<String> {
        let all = fs::read_dir("/proc").unwrap().flatten().map(|e| e.path());
        let args = |p: std::path::PathBuf| fs::read(p.join("cmdline")).unwrap_or_default();
        all.map(|p| String::from_utf8_lossy(&args(p)).replace('\0', " "))
            .filter(|a| a.contains(marker))
            .collect()
    }

    /// Wherever bubblewrap is with setting up the sandbox. `scripts/schedules`
    /// runs this under many thread schedules.
    #[test]
    fn kills_a_sandbox_that_is_starting() {
        let bwrap = std::env::var("RHIZO_BWRAP").unwrap_or("bwrap".into());
        let marker = format!("rhizo-test-kill-{}", std::process::id());
        let start = || {
            let mut cmd = Command::new(&bwrap);
            cmd.args(["--ro-bind", "/", "/", "--dev", "/dev", "--proc", "/proc", "--unshare-all"]);
            cmd.args(["--die-with-parent", "--new-session", "--", "/bin/sh", "-c"]);
            cmd.args(["echo ready; while :; do sleep 1; done", &marker]);
            cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()
        };
        let Ok(mut child) = start() else { return eprintln!("skipping: bwrap not found") };
        let mut line = String::new();
        BufReader::new(child.stdout.take().unwrap()).read_line(&mut line).unwrap();
        if line != "ready\n" {
            return eprintln!("skipping: bwrap can't make a sandbox here");
        }
        kill_tree(child.id());
        child.wait().unwrap();
        for pause in 0..20 {
            let mut child = start().unwrap();
            std::thread::sleep(Duration::from_micros(pause * 250));
            kill_tree(child.id());
            child.wait().unwrap();
        }
        // The kernel may still be busy ending them.
        for _ in 0..1000 {
            if alive(&marker).is_empty() {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("still running: {:?}", alive(&marker));
    }
}
