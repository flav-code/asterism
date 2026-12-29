//! The same work on many files, shared between threads.
use std::sync::atomic::{AtomicUsize, Ordering};

/// All the threads the computer can run but two, left to the rest of it.
pub(crate) fn most() -> usize {
    std::thread::available_parallelism().map_or(1, |n| n.get().saturating_sub(2).max(1))
}

/// `f` of each item, in the items' order, on this many threads at most, this one included.
pub(crate) fn each<T: Sync, R: Send>(threads: usize, items: &[T], f: impl Fn(&T) -> R + Sync) -> Vec<R> {
    let next = AtomicUsize::new(0);
    let work = || {
        let mine = std::iter::from_fn(|| {
            let i = next.fetch_add(1, Ordering::Relaxed);
            Some((i, f(items.get(i)?)))
        });
        mine.collect::<Vec<_>>()
    };
    let mut done = std::thread::scope(|s| {
        let others: Vec<_> = (1..threads.min(items.len())).map(|_| s.spawn(work)).collect();
        let mut done = work();
        for other in others {
            done.extend(other.join().unwrap_or_else(|e| std::panic::resume_unwind(e)));
        }
        done
    });
    done.sort_unstable_by_key(|(i, _)| *i);
    done.into_iter().map(|(_, r)| r).collect()
}
