//! Shared bounded-concurrency helpers for fleet query operations.
//!
//! Operations that touch many hosts share one small primitive instead of
//! hand-rolling semaphores. Results are returned in input order regardless of
//! completion order, so output stays deterministic while work runs in parallel.

use std::future::Future;
use std::sync::Arc;
use std::time::Instant;

use tokio::sync::Semaphore;
use tokio::task::JoinSet;

/// Default bound for host query operations that have no caller-supplied
/// concurrency option.
pub const DEFAULT_QUERY_CONCURRENCY: usize = 4;

/// Milliseconds elapsed since `started`, saturating at `u64::MAX`.
pub fn elapsed_ms(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

/// Maps `items` through `f` with at most `limit` futures in flight.
///
/// The returned vector is in input order even when tasks complete in another
/// order. A `limit` of zero is treated as one. At most `items.len()` results
/// are held in memory, so the helper stays bounded for large fleets.
pub async fn map_bounded<T, R, F, Fut>(items: Vec<T>, limit: usize, f: F) -> Vec<R>
where
    T: Send + 'static,
    R: Send + 'static,
    F: Fn(T) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = R> + Send + 'static,
{
    if items.is_empty() {
        return Vec::new();
    }
    let permits = Arc::new(Semaphore::new(limit.max(1)));
    let function = Arc::new(f);
    let mut slots: Vec<Option<R>> = (0..items.len()).map(|_| None).collect();
    let mut set = JoinSet::new();
    for (index, item) in items.into_iter().enumerate() {
        let permits = permits.clone();
        let function = function.clone();
        set.spawn(async move {
            let _permit = permits.acquire().await.ok();
            (index, function(item).await)
        });
    }
    while let Some(joined) = set.join_next().await {
        let (index, value) = joined.expect("bounded task panicked");
        slots[index] = Some(value);
    }
    slots
        .into_iter()
        .map(|slot| slot.expect("bounded task returned no result"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;
    use tokio::sync::{Barrier, Notify};

    #[tokio::test]
    async fn bounded_map_runs_concurrently_up_to_the_limit() {
        let active = Arc::new(AtomicUsize::new(0));
        let maximum = Arc::new(AtomicUsize::new(0));
        let barrier = Arc::new(Barrier::new(2));
        let active_task = active.clone();
        let maximum_task = maximum.clone();
        let barrier_task = barrier.clone();

        let result = tokio::time::timeout(
            Duration::from_secs(2),
            map_bounded((0..8).collect::<Vec<_>>(), 2, move |index| {
                let active = active_task.clone();
                let maximum = maximum_task.clone();
                let barrier = barrier_task.clone();
                async move {
                    let current = active.fetch_add(1, Ordering::SeqCst) + 1;
                    maximum.fetch_max(current, Ordering::SeqCst);
                    barrier.wait().await;
                    active.fetch_sub(1, Ordering::SeqCst);
                    index
                }
            }),
        )
        .await
        .expect("the limit must allow two tasks to run together");

        assert_eq!(result, (0..8).collect::<Vec<_>>());
        assert_eq!(maximum.load(Ordering::SeqCst), 2);
        assert_eq!(active.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn bounded_map_limit_one_runs_serially() {
        let active = Arc::new(AtomicUsize::new(0));
        let maximum = Arc::new(AtomicUsize::new(0));
        let active_task = active.clone();
        let maximum_task = maximum.clone();
        let result = tokio::time::timeout(
            Duration::from_secs(2),
            map_bounded((0..4).collect::<Vec<_>>(), 1, move |index| {
                let active = active_task.clone();
                let maximum = maximum_task.clone();
                async move {
                    let current = active.fetch_add(1, Ordering::SeqCst) + 1;
                    maximum.fetch_max(current, Ordering::SeqCst);
                    tokio::task::yield_now().await;
                    active.fetch_sub(1, Ordering::SeqCst);
                    index
                }
            }),
        )
        .await
        .expect("serial map completes");
        assert_eq!(result, vec![0, 1, 2, 3]);
        assert_eq!(maximum.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn bounded_map_preserves_input_order_for_out_of_order_completion() {
        let gates: Vec<Arc<Notify>> = (0..3).map(|_| Arc::new(Notify::new())).collect();
        let gates_task = gates.clone();
        let handle = tokio::spawn(map_bounded((0..3).collect::<Vec<_>>(), 3, move |index| {
            let gate = gates_task[index].clone();
            async move {
                gate.notified().await;
                index
            }
        }));
        // Release the later indices first; the returned order must still be
        // the input order.
        gates[2].notify_one();
        gates[1].notify_one();
        gates[0].notify_one();
        let result = tokio::time::timeout(Duration::from_secs(2), handle)
            .await
            .expect("map completes")
            .unwrap();
        assert_eq!(result, vec![0, 1, 2]);
    }

    #[tokio::test]
    async fn empty_input_needs_no_tasks() {
        let result: Vec<u8> = map_bounded(Vec::<u8>::new(), 0, |value| async move { value }).await;
        assert!(result.is_empty());
    }
}
