//! Running tasks that depend on each other on a few threads.

use std::sync::{Condvar, Mutex};

#[derive(Debug, Clone, Default)]
pub struct Task {
    /// Tasks (by index) that must have finished before this one starts.
    pub after: Vec<usize>,
    /// Which limit counts for this task: an index into `limits` of [`run`].
    pub kind: usize,
}

struct State<E> {
    /// For each task, how many of `after` are still to finish.
    waiting: Vec<usize>,
    /// Tasks that could start now, by kind; the lowest index goes first.
    ready: Vec<std::collections::BTreeSet<usize>>,
    /// How many more tasks of each kind may start.
    free: Vec<usize>,
    running: usize,
    failed: Option<E>,
}

/// Runs every task, at most `limits[kind]` of each kind at a time. After the
/// first failure no task is started any more, and `on_failure` is called once,
/// which may make running tasks end sooner. They are waited for, and the first
/// failure is returned.
///
/// Panics if a task can never start: a dependency cycle, or a limit of 0.
pub fn run<E: Send>(
    tasks: &[Task],
    limits: &[usize],
    work: impl Fn(usize) -> Result<(), E> + Sync,
    on_failure: impl Fn() + Sync,
) -> Result<(), E> {
    let mut dependents = vec![Vec::new(); tasks.len()];
    let mut state = State {
        waiting: tasks.iter().map(|t| t.after.len()).collect(),
        ready: vec![Default::default(); limits.len()],
        free: limits.to_vec(),
        running: 0,
        failed: None,
    };
    for (i, t) in tasks.iter().enumerate() {
        t.after.iter().for_each(|&a| dependents[a].push(i));
        if t.after.is_empty() {
            state.ready[t.kind].insert(i);
        }
    }
    let (state, changed) = (Mutex::new(state), Condvar::new());
    let lock = || state.lock().expect("no panics while locked");
    let threads = limits.iter().sum::<usize>().min(tasks.len());
    std::thread::scope(|s| {
        for _ in 0..threads {
            s.spawn(|| {
                let mut st = lock();
                loop {
                    let next = match st.failed {
                        Some(_) => None,
                        None => (0..limits.len())
                            .find_map(|k| if st.free[k] > 0 { st.ready[k].first().copied() } else { None }),
                    };
                    let Some(i) = next else {
                        if st.running == 0 {
                            return; // Nothing left that could make a task ready.
                        }
                        st = changed.wait(st).expect("no panics while locked");
                        continue;
                    };
                    let kind = tasks[i].kind;
                    st.ready[kind].remove(&i);
                    st.free[kind] -= 1;
                    st.running += 1;
                    drop(st);
                    let result = work(i);
                    st = lock();
                    st.free[kind] += 1;
                    st.running -= 1;
                    match result {
                        Ok(()) => {
                            for &d in &dependents[i] {
                                st.waiting[d] -= 1;
                                if st.waiting[d] == 0 {
                                    st.ready[tasks[d].kind].insert(d);
                                }
                            }
                        }
                        Err(e) if st.failed.is_none() => {
                            st.failed = Some(e);
                            drop(st);
                            on_failure();
                            st = lock();
                        }
                        Err(_) => {}
                    }
                    changed.notify_all();
                }
            });
        }
    });
    let state = state.into_inner().expect("no panics while locked");
    if let Some(e) = state.failed {
        return Err(e);
    }
    assert!(
        state.waiting.iter().all(|w| *w == 0) && state.ready.iter().all(|r| r.is_empty()),
        "some tasks could never start"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    /// Task i depends on i/2 and i/3, so there is both width and depth.
    fn tasks(n: usize) -> Vec<Task> {
        let after = |i: usize| if i == 0 { vec![] } else { vec![i / 2, i / 3] };
        (0..n).map(|i| Task { after: after(i), kind: i % 2 }).collect()
    }

    #[test]
    fn respects_order_and_limits() {
        let tasks = tasks(200);
        let done = Mutex::new(vec![false; tasks.len()]);
        let (running, peak) = ([AtomicUsize::new(0), AtomicUsize::new(0)], AtomicUsize::new(0));
        run(
            &tasks,
            &[1, 3],
            |i| {
                assert!(tasks[i].after.iter().all(|a| done.lock().unwrap()[*a]), "{i} started too early");
                let kind = tasks[i].kind;
                let now = running[kind].fetch_add(1, Ordering::SeqCst) + 1;
                assert!(now <= [1, 3][kind], "too many at once");
                peak.fetch_max(now, Ordering::SeqCst);
                std::thread::sleep(Duration::from_micros(200));
                running[kind].fetch_sub(1, Ordering::SeqCst);
                done.lock().unwrap()[i] = true;
                Ok::<_, ()>(())
            },
            || panic!("nothing failed"),
        )
        .unwrap();
        assert!(done.into_inner().unwrap().iter().all(|d| *d));
        assert!(peak.into_inner() > 1, "nothing ran in parallel");
        run(&[], &[1], |_| Err(()), || ()).unwrap();
    }

    #[test]
    fn a_failure_stops_what_has_not_started() {
        let (ran, failures) = (Mutex::new(Vec::new()), AtomicUsize::new(0));
        let r = run(
            &tasks(50),
            &[2, 2],
            |i| {
                ran.lock().unwrap().push(i);
                if i == 4 { Err(i) } else { Ok(()) }
            },
            || {
                failures.fetch_add(1, Ordering::SeqCst);
            },
        );
        assert_eq!(failures.into_inner(), 1);
        assert_eq!(r, Err(4));
        let ran = ran.into_inner().unwrap();
        assert!(!ran.contains(&8) && !ran.contains(&12), "these depend on 4: {ran:?}");
    }

    #[test]
    #[should_panic(expected = "could never start")]
    fn cycles_are_noticed() {
        let t = |a: usize| Task { after: vec![a], kind: 0 };
        let _ = run(&[t(1), t(0)], &[1], |_| Ok::<_, ()>(()), || ());
    }
}
