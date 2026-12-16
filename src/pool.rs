//! Runs work on a few threads at once and keeps the results in the order of the input.

use std::{
    num::NonZero,
    panic,
    sync::{
        Mutex, PoisonError,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread,
};

/// The most steps measured at once. Each one walks folders, so more threads only queue on the disk.
const MOST_PLANNERS: usize = 8;

/// How many steps run at once.
pub(crate) const RUNNERS: usize = 4;

/// Stops the pool handing out work when the thread that holds it panics.
struct StopOnPanic<'a>(&'a AtomicBool);

impl Drop for StopOnPanic<'_> {
    fn drop(&mut self) {
        if thread::panicking() {
            self.0.store(true, Ordering::Relaxed);
        }
    }
}

/// About one planner per core, at most [`MOST_PLANNERS`].
pub(crate) fn planners() -> usize {
    thread::available_parallelism()
        .map_or(RUNNERS, NonZero::get)
        .min(MOST_PLANNERS)
}

/// Calls `work` on every item with at most `workers` threads, and returns the results in the
/// order of `items`. After a panic in `work` no item starts, and the panic goes on from here
/// once every thread has stopped.
pub(crate) fn map<T, R, F>(items: &[T], workers: usize, work: F) -> Vec<R>
where
    T: Sync,
    R: Send,
    F: Fn(&T) -> R + Sync,
{
    let next = AtomicUsize::new(0);
    let stopped = AtomicBool::new(false);
    let done: Mutex<Vec<(usize, R)>> = Mutex::new(Vec::with_capacity(items.len()));
    thread::scope(|scope| {
        let handles: Vec<_> = (0..workers.clamp(1, items.len().max(1)))
            .map(|_| {
                scope.spawn(|| {
                    let _stop = StopOnPanic(&stopped);
                    while !stopped.load(Ordering::Relaxed) {
                        let index = next.fetch_add(1, Ordering::Relaxed);
                        let Some(item) = items.get(index) else {
                            break;
                        };
                        let result = work(item);
                        done.lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .push((index, result));
                    }
                })
            })
            .collect();
        for handle in handles {
            if let Err(payload) = handle.join() {
                panic::resume_unwind(payload);
            }
        }
    });
    let mut done = done.into_inner().unwrap_or_else(PoisonError::into_inner);
    done.sort_by_key(|(index, _)| *index);
    done.into_iter().map(|(_, result)| result).collect()
}

#[cfg(test)]
mod tests {
    use std::{panic::AssertUnwindSafe, time::Duration};

    use super::*;

    #[test]
    fn results_keep_the_order_of_the_input() {
        let items: Vec<u64> = (0..20).collect();
        // The first items take longest, so they finish last
        let results = map(&items, 4, |item| {
            thread::sleep(Duration::from_millis(20 - item));
            item * 10
        });
        let expected: Vec<u64> = (0..20).map(|item| item * 10).collect();
        assert_eq!(results, expected, "results came back out of order");
    }

    #[test]
    fn no_more_than_the_workers_run_at_once() {
        let running = AtomicUsize::new(0);
        let most = AtomicUsize::new(0);
        let items = [0; 12];
        map(&items, 3, |_| {
            let now = running.fetch_add(1, Ordering::SeqCst) + 1;
            most.fetch_max(now, Ordering::SeqCst);
            thread::sleep(Duration::from_millis(5));
            running.fetch_sub(1, Ordering::SeqCst);
        });
        assert!(most.load(Ordering::SeqCst) <= 3, "more than 3 ran at once");
    }

    #[test]
    fn a_panic_goes_on_and_stops_the_pool() {
        let started = AtomicUsize::new(0);
        let items: Vec<u64> = (0..100).collect();
        let result = panic::catch_unwind(AssertUnwindSafe(|| {
            map(&items, 2, |item| {
                started.fetch_add(1, Ordering::SeqCst);
                assert!(*item != 0, "the first item fails");
                thread::sleep(Duration::from_millis(5));
            })
        }));
        assert!(result.is_err(), "the panic was swallowed");
        assert!(
            started.load(Ordering::SeqCst) < 10,
            "{} items started after the panic",
            started.load(Ordering::SeqCst)
        );
    }

    #[test]
    fn no_items_give_no_results() {
        let items: [u8; 0] = [];
        assert!(map(&items, 4, |item| *item).is_empty(), "made up a result");
    }
}
