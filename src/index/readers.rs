//! The threads that parse transcripts, a batch of files at a time.
//!
//! They live as long as one batch. An allocator keeps freed memory per thread, so a thread that
//! sleeps keeps what its largest file took: with one per core, kept for the life of the
//! dashboard, that was over 100 MB after a busy hour. One thread writes to the index and is the
//! slower part, so more than a few readers gain nothing.

use rayon::prelude::*;

/// Threads that read at once.
const READERS: usize = 4;

/// Fewer files than this, or no more bytes than `SMALL`, are read faster on the calling thread
/// than by starting the readers (every second in the dashboard).
const FEW: usize = 8;
const SMALL: u64 = 2 << 20;

/// `read` of every item, in order; `bytes` says how much one has to read.
pub(super) fn read_all<T: Sync, R: Send>(
    items: &[T],
    bytes: impl Fn(&T) -> u64,
    read: impl Fn(&T) -> R + Sync + Send,
) -> Vec<R> {
    if items.len() < FEW || items.iter().map(&bytes).sum::<u64>() <= SMALL {
        return items.iter().map(read).collect();
    }
    match rayon::ThreadPoolBuilder::new().num_threads(READERS).build() {
        Ok(pool) => pool.install(|| items.par_iter().map(&read).collect()),
        // No thread to be had: slower, not wrong.
        Err(_) => items.iter().map(read).collect(),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::thread::ThreadId;
    use std::time::{Duration, Instant};

    use super::*;

    static ENDED: AtomicUsize = AtomicUsize::new(0);
    struct Ends;
    impl Drop for Ends {
        fn drop(&mut self) {
            ENDED.fetch_add(1, Ordering::SeqCst);
        }
    }
    thread_local!(static AT_END: Ends = const { Ends });

    /// Which threads read `n` items of `size` bytes each.
    fn threads(n: u64, size: u64) -> HashSet<ThreadId> {
        let seen = Mutex::new(HashSet::new());
        let items: Vec<u64> = (0..n).collect();
        let out = read_all(
            &items,
            |_| size,
            |i| {
                AT_END.with(|_| ());
                std::thread::sleep(Duration::from_millis(1));
                seen.lock().unwrap().insert(std::thread::current().id());
                i * 2
            },
        );
        assert_eq!(out, items.iter().map(|i| i * 2).collect::<Vec<_>>());
        seen.into_inner().unwrap()
    }

    /// A large batch is read by a few threads that are gone afterwards, with the memory they
    /// kept; a small one by the caller itself.
    #[test]
    fn readers_are_few_and_do_not_outlive_their_batch() {
        let me = HashSet::from([std::thread::current().id()]);
        assert_eq!(threads(7, 1 << 30), me, "a few files");
        assert_eq!(threads(48, 1000), me, "many small ones");
        let readers = threads(200, 1 << 20);
        assert!(!readers.contains(&std::thread::current().id()));
        assert!((1..=READERS).contains(&readers.len()), "{}", readers.len());
        // The pool's threads end a moment after it is dropped.
        let until = Instant::now() + Duration::from_secs(20);
        while ENDED.load(Ordering::SeqCst) < readers.len() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(ENDED.load(Ordering::SeqCst), readers.len());
    }
}
