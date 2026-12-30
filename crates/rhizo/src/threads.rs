//! Doing the same with many files on a few threads.

use std::sync::atomic::{AtomicUsize, Ordering};

/// The parser and the checker need more stack than a thread has, but only for
/// files that are nested deeply. What isn't used costs nothing.
pub const STACK: usize = 256 << 20;

/// What `work` gives for each item, in their order. Every thread has something
/// of its own from `new`, which `work` can use again.
pub fn each<T: Sync, S, R: Send>(
    items: &[T],
    new: impl Fn() -> S + Sync,
    work: impl Fn(&mut S, &T) -> R + Sync,
) -> Result<Vec<R>, String> {
    let next = AtomicUsize::new(0);
    let thread = || {
        let (mut own, mut done) = (new(), Vec::new());
        loop {
            let i = next.fetch_add(1, Ordering::Relaxed);
            let Some(item) = items.get(i) else { return done };
            done.push((i, work(&mut own, item)));
        }
    };
    let jobs = std::thread::available_parallelism().map_or(1, |n| n.get()).min(items.len());
    let mut done: Vec<(usize, R)> = std::thread::scope(|s| {
        let spawn = |_| std::thread::Builder::new().stack_size(STACK).spawn_scoped(s, thread);
        let threads: Result<Vec<_>, _> = (0..jobs).map(spawn).collect();
        let threads = threads.map_err(|e| format!("cannot start a thread: {e}"))?;
        Ok::<_, String>(threads.into_iter().flat_map(|t| t.join().expect("a thread panicked")).collect())
    })?;
    done.sort_by_key(|(i, _)| *i);
    Ok(done.into_iter().map(|(_, r)| r).collect())
}
