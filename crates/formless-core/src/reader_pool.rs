//! The availability lock protects only checkout and return, never a query.
//! Maintenance reserves every idle reader or immediately falls back to PASSIVE.

use crate::Store;
use anyhow::{ensure, Result};
use formless_runtime::LockExt as _;
use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex};

pub(super) struct ReaderPool {
    size: usize,
    state: Mutex<State>,
}

struct State {
    idle: VecDeque<Box<Store>>,
    // Waiters have separate condition variables so a return can wake the
    // oldest request without waking every blocked thread.
    waiting: VecDeque<Arc<Condvar>>,
}

impl State {
    fn wake_next(&self) {
        if !self.idle.is_empty() {
            if let Some(next) = self.waiting.front() {
                next.notify_one();
            }
        }
    }
}

pub(super) struct Lease<'a> {
    pool: &'a ReaderPool,
    reader: Option<Box<Store>>,
}

impl Drop for Lease<'_> {
    fn drop(&mut self) {
        if let Some(reader) = self.reader.take() {
            let mut state = self.pool.state.locked();
            state.idle.push_back(reader);
            state.wake_next();
        }
    }
}

impl ReaderPool {
    pub(super) fn new(readers: Vec<Store>) -> Result<Self> {
        ensure!(!readers.is_empty(), "no store readers");
        Ok(Self {
            size: readers.len(),
            state: Mutex::new(State {
                idle: readers.into_iter().map(Box::new).collect(),
                waiting: VecDeque::new(),
            }),
        })
    }

    fn checkout(&self) -> Lease<'_> {
        let mut state = self.state.locked();
        if state.idle.is_empty() || !state.waiting.is_empty() {
            let turn = Arc::new(Condvar::new());
            state.waiting.push_back(turn.clone());
            state = turn
                .wait_while(state, |s| {
                    s.idle.is_empty() || !s.waiting.front().is_some_and(|q| Arc::ptr_eq(q, &turn))
                })
                .unwrap_or_else(|poison| poison.into_inner());
            state.waiting.pop_front();
        }
        let reader = state.idle.pop_front();
        // Several readers may have returned before this thread was scheduled.
        state.wake_next();
        Lease { pool: self, reader }
    }

    pub(super) fn with_reader<T>(&self, f: impl FnOnce(&Store) -> Result<T>) -> Result<T> {
        let lease = self.checkout();
        f(lease.reader.as_deref().expect("checked out a reader"))
    }

    pub(super) fn try_reserve_all(&self) -> Option<Vec<Lease<'_>>> {
        // Never wait while holding maintenance admission, or move ahead
        // of a client that has already been notified of an available reader.
        let mut state = self.state.try_lock().ok()?;
        if state.idle.len() != self.size || !state.waiting.is_empty() {
            return None;
        }
        Some(
            state
                .idle
                .drain(..)
                .map(|reader| Lease {
                    pool: self,
                    reader: Some(reader),
                })
                .collect(),
        )
    }

    #[cfg(test)]
    pub(super) fn idle_count(&self) -> usize {
        self.state.locked().idle.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::thread;
    use std::time::{Duration, Instant};

    const WAIT: Duration = Duration::from_secs(5);

    fn pool(size: usize) -> Arc<ReaderPool> {
        let readers = (0..size)
            .map(|id| {
                let store = Store::open_in_memory().unwrap();
                store
                    .kv_set("tool:fixture", "id", &serde_json::json!(id))
                    .unwrap();
                store
            })
            .collect();
        Arc::new(ReaderPool::new(readers).unwrap())
    }

    fn id(store: &Store) -> Result<u64> {
        Ok(store
            .kv_get("tool:fixture", "id")?
            .unwrap()
            .as_u64()
            .unwrap())
    }

    // Inspect the queue rather than sleeping or assuming a spawned thread
    // reached checkout before the test returns a reader.
    fn wait_for_queue(pool: &ReaderPool, expected: usize) {
        let deadline = Instant::now() + WAIT;
        loop {
            if pool
                .state
                .try_lock()
                .is_ok_and(|s| s.waiting.len() == expected)
            {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "waiting for {expected} queued reads"
            );
            thread::yield_now();
        }
    }

    #[test]
    fn rotates_idle_readers_and_wakes_on_the_first_nonzero_return() {
        let pool = pool(4);
        for expected in [0, 1, 2, 3, 0, 1, 2, 3] {
            assert_eq!(pool.with_reader(id).unwrap(), expected);
        }
        let mut held = pool.try_reserve_all().unwrap();
        let (tx, rx) = mpsc::channel();
        let client = pool.clone();
        let worker = thread::spawn(move || tx.send(client.with_reader(id).unwrap()).unwrap());
        wait_for_queue(&pool, 1);
        drop(held.remove(2));
        assert_eq!(
            rx.recv_timeout(WAIT).unwrap(),
            2,
            "reader zero is still held"
        );
        worker.join().unwrap();
        assert!(pool.try_reserve_all().is_none());
        drop(held);
        assert_eq!(pool.try_reserve_all().unwrap().len(), 4);
    }

    #[test]
    fn saturated_clients_queue_in_order_and_do_not_hold_the_availability_lock() {
        let pool = pool(1);
        let held = pool.try_reserve_all().unwrap();
        let (tx, rx) = mpsc::channel();
        let mut threads = Vec::new();
        for n in 0..8 {
            let client = pool.clone();
            let tx = tx.clone();
            threads.push(thread::spawn(move || {
                client
                    .with_reader(|store| {
                        assert_eq!(id(store)?, 0);
                        assert_eq!(client.idle_count(), 0);
                        assert!(client.try_reserve_all().is_none());
                        tx.send(n).unwrap();
                        Ok(())
                    })
                    .unwrap();
            }));
            wait_for_queue(&pool, n + 1);
        }
        drop(held);
        for n in 0..8 {
            assert_eq!(rx.recv_timeout(WAIT).unwrap(), n);
        }
        for worker in threads {
            worker.join().unwrap();
        }
        assert_eq!(pool.idle_count(), 1);
    }

    #[test]
    fn releasing_maintenance_wakes_all_queued_clients_with_available_readers() {
        let pool = pool(4);
        let held = pool.try_reserve_all().unwrap();
        let (tx, rx) = mpsc::channel();
        let mut clients = Vec::new();
        for n in 0..4 {
            let client = pool.clone();
            let tx = tx.clone();
            let (release, resume) = mpsc::channel();
            let worker = thread::spawn(move || {
                client
                    .with_reader(|store| {
                        tx.send((n, id(store)?)).unwrap();
                        resume.recv_timeout(WAIT).unwrap();
                        Ok(())
                    })
                    .unwrap();
            });
            clients.push((release, worker));
            wait_for_queue(&pool, n + 1);
        }
        for lease in held {
            drop(lease);
        }
        let mut admitted = (0..4)
            .map(|_| rx.recv_timeout(WAIT).unwrap())
            .collect::<Vec<_>>();
        admitted.sort_unstable();
        assert_eq!(admitted, [(0, 0), (1, 1), (2, 2), (3, 3)]);
        for (release, worker) in clients {
            release.send(()).unwrap();
            worker.join().unwrap();
        }
        assert_eq!(pool.idle_count(), 4);
    }

    #[test]
    fn maintenance_skips_a_busy_pool_lock_without_waiting() {
        let pool = pool(1);
        let guard = pool.state.locked();
        let (tx, rx) = mpsc::channel();
        let maintenance = pool.clone();
        let worker =
            thread::spawn(move || tx.send(maintenance.try_reserve_all().is_none()).unwrap());
        assert!(rx.recv_timeout(WAIT).unwrap());
        drop(guard);
        worker.join().unwrap();
        assert_eq!(pool.try_reserve_all().unwrap().len(), 1);
    }

    #[test]
    fn error_and_unwind_return_the_reader_to_waiting_clients() {
        let pool = pool(1);
        let error = pool.with_reader::<()>(|_| anyhow::bail!("fixture error"));
        assert_eq!(error.unwrap_err().to_string(), "fixture error");
        assert_eq!(pool.idle_count(), 1);
        let (started, entered) = mpsc::channel();
        let (release, resume) = mpsc::channel();
        let client = pool.clone();
        let panicking = thread::spawn(move || {
            client.with_reader::<()>(|_| {
                started.send(()).unwrap();
                resume.recv_timeout(WAIT).unwrap();
                panic!("fixture reader panic")
            })
        });
        entered.recv_timeout(WAIT).unwrap();
        let (tx, rx) = mpsc::channel();
        let client = pool.clone();
        let waiter = thread::spawn(move || tx.send(client.with_reader(id).unwrap()).unwrap());
        wait_for_queue(&pool, 1);
        release.send(()).unwrap();
        assert_eq!(rx.recv_timeout(WAIT).unwrap(), 0);
        assert!(panicking.join().is_err());
        waiter.join().unwrap();
        assert_eq!(pool.try_reserve_all().unwrap().len(), 1);
    }
}
