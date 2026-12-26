use std::any::Any;
use std::panic::{catch_unwind, resume_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread::{self, JoinHandle};

type Job = Box<dyn FnOnce() + Send + 'static>;

struct PoolState {
    queue: Vec<Job>,
    shutdown: bool,
}

/// RAII barrier ensuring all dispatched worker jobs finish before `execute_indexed` can return
/// OR unwind due to a panic on the calling thread, preventing dangling pointer dereferences.
struct WaitGuard {
    remaining: Arc<(Mutex<usize>, Condvar)>,
}

impl WaitGuard {
    fn wait_now(&self) {
        let (lock, cvar) = &*self.remaining;
        let mut r = lock.lock().unwrap_or_else(|e| e.into_inner());
        while *r > 0 {
            r = cvar.wait(r).unwrap_or_else(|e| e.into_inner());
        }
    }
}

impl Drop for WaitGuard {
    fn drop(&mut self) {
        self.wait_now();
    }
}

/// Reusable scoped thread pool for parallel page scans, vectorized GROUP BY,
/// parallel PAX page compression, and parallel index builds.
pub struct ParallelPool {
    state: Arc<(Mutex<PoolState>, Condvar)>,
    /// Started by the first parallel job, so that opening a file for a point lookup starts none.
    workers: OnceLock<Vec<JoinHandle<()>>>,
    num_threads: usize,
}

impl ParallelPool {
    pub fn new(requested: usize) -> Self {
        let num_threads = if requested == 0 {
            thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(1)
                .clamp(1, 8)
        } else {
            requested.clamp(1, 32)
        };

        let state = Arc::new((
            Mutex::new(PoolState {
                queue: Vec::new(),
                shutdown: false,
            }),
            Condvar::new(),
        ));

        ParallelPool {
            state,
            workers: OnceLock::new(),
            num_threads,
        }
    }

    /// Starts the workers if needed and returns the number of threads, with the calling one.
    fn start(&self) -> usize {
        let workers = self.workers.get_or_init(|| {
            // Leader thread participates too, so spawn num_threads - 1 background workers.
            // Under OS thread limits the pool falls back to the workers that did start.
            (1..self.num_threads)
                .map_while(|idx| {
                    let st = Arc::clone(&self.state);
                    thread::Builder::new()
                        .name(format!("squishdb-worker-{}", idx - 1))
                        .spawn(move || worker_loop(st))
                        .ok()
                })
                .collect()
        });
        1 + workers.len()
    }

    #[inline]
    pub fn worker_count(&self) -> usize {
        self.num_threads
    }

    /// Executes `f` across `items` in parallel (with the calling thread executing shard 0)
    /// and returns results in input order. Propagates any panic from either the calling thread
    /// or a worker thread only after all dispatched workers have finished.
    pub fn execute_indexed<T, R, F>(&self, items: &[T], f: F) -> Vec<R>
    where
        T: Sync,
        R: Send,
        F: Fn(usize, &T) -> R + Sync,
    {
        if items.is_empty() {
            return Vec::new();
        }
        let threads = if items.len() <= 1 { 1 } else { self.start() };
        if threads <= 1 {
            return items
                .iter()
                .enumerate()
                .map(|(i, item)| f(i, item))
                .collect();
        }

        let n = items.len();
        let workers = threads.min(n);
        let base = n / workers;
        let rem = n % workers;
        let num_chunks = workers;

        let mut slots: Vec<Mutex<Option<Vec<R>>>> =
            (0..num_chunks).map(|_| Mutex::new(None)).collect();
        // Initialize remaining to 0 and increment only for each enqueued job so a panic before
        // enqueue can never deadlock `WaitGuard::drop`.
        let remaining = Arc::new((Mutex::new(0usize), Condvar::new()));
        let worker_panic: Arc<Mutex<Option<Box<dyn Any + Send>>>> = Arc::new(Mutex::new(None));

        let f_ref: &F = &f;
        let items_ptr = items.as_ptr() as usize;
        let items_len = items.len();
        let f_ptr = f_ref as *const F as usize;
        let slots_ptr = slots.as_ptr() as usize;

        // Guard declared AFTER `slots` so Drop runs BEFORE `slots` is dropped (LIFO drop order).
        let guard = WaitGuard {
            remaining: Arc::clone(&remaining),
        };

        if num_chunks > 1 {
            let (lock, cvar) = &*self.state;
            let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
            let mut offset = base + usize::from(0 < rem);
            for chunk_idx in 1..num_chunks {
                let len = base + usize::from(chunk_idx < rem);
                let start = offset;
                let end = start + len;
                offset = end;
                let rem_ctr = Arc::clone(&remaining);
                let panic_slot = Arc::clone(&worker_panic);
                // SAFETY: `guard` drops before `slots` and before `execute_indexed` returns or
                // unwinds, blocking until every dispatched worker has completed and released
                // all references to `items`, `f`, and `slots`.
                let job: Job = Box::new(move || {
                    let result = catch_unwind(AssertUnwindSafe(|| {
                        let slice =
                            unsafe { std::slice::from_raw_parts(items_ptr as *const T, items_len) };
                        let func = unsafe { &*(f_ptr as *const F) };
                        let mut local = Vec::with_capacity(end - start);
                        for i in start..end {
                            local.push(func(i, &slice[i]));
                        }
                        let slot =
                            unsafe { &*(slots_ptr as *const Mutex<Option<Vec<R>>>).add(chunk_idx) };
                        *slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(local);
                    }));
                    if let Err(payload) = result {
                        let mut p = panic_slot.lock().unwrap_or_else(|e| e.into_inner());
                        if p.is_none() {
                            *p = Some(payload);
                        }
                    }
                    let (rlock, rcvar) = &*rem_ctr;
                    let mut r = rlock.lock().unwrap_or_else(|e| e.into_inner());
                    *r -= 1;
                    if *r == 0 {
                        rcvar.notify_all();
                    }
                });
                {
                    let (rlock, _) = &*remaining;
                    let mut r = rlock.lock().unwrap_or_else(|e| e.into_inner());
                    *r += 1;
                }
                st.queue.push(job);
            }
            if num_chunks == 2 {
                cvar.notify_one();
            } else {
                cvar.notify_all();
            }
        }

        // Leader executes chunk 0; catch any panic so we wait for workers before re-raising.
        let end0 = base + usize::from(0 < rem);
        let leader_res = catch_unwind(AssertUnwindSafe(|| {
            let mut local0 = Vec::with_capacity(end0);
            for i in 0..end0 {
                local0.push(f(i, &items[i]));
            }
            *slots[0].lock().unwrap_or_else(|e| e.into_inner()) = Some(local0);
        }));

        // Wait for all workers to finish before inspecting panics or touching `slots`.
        guard.wait_now();
        drop(guard);

        if let Err(payload) = leader_res {
            resume_unwind(payload);
        }
        if let Some(payload) = worker_panic
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            resume_unwind(payload);
        }

        let mut out = Vec::with_capacity(n);
        for slot in &mut slots {
            if let Some(chunk_out) = slot.get_mut().unwrap_or_else(|e| e.into_inner()).take() {
                out.extend(chunk_out);
            }
        }
        out
    }

    /// Like `execute_indexed`, but a worker takes the next item when it is done with one. Use it if
    /// items or processor cores differ in speed.
    pub(crate) fn execute_each<T, R, F>(&self, items: &[T], f: F) -> Vec<R>
    where
        T: Sync,
        R: Send,
        F: Fn(&T) -> R + Sync,
    {
        let next = AtomicUsize::new(0);
        let parts = self.execute_shards(self.num_threads.min(items.len()), |_, _| {
            let mut out = Vec::new();
            loop {
                let i = next.fetch_add(1, Ordering::Relaxed);
                let Some(item) = items.get(i) else { return out };
                out.push((i, f(item)));
            }
        });
        let mut out: Vec<(usize, R)> = parts.into_iter().flatten().collect();
        out.sort_unstable_by_key(|&(i, _)| i);
        out.into_iter().map(|(_, r)| r).collect()
    }

    /// Runs `num_shards` independent shard closures in parallel, returning each shard's output.
    pub fn execute_shards<R, F>(&self, num_shards: usize, f: F) -> Vec<R>
    where
        R: Send,
        F: Fn(usize, usize) -> R + Sync,
    {
        if num_shards == 0 {
            return Vec::new();
        }
        if self.num_threads <= 1 || num_shards == 1 {
            return (0..num_shards).map(|s| f(s, num_shards)).collect();
        }
        let unit = vec![(); num_shards];
        self.execute_indexed(&unit, |shard_id, _| f(shard_id, num_shards))
    }
}

fn worker_loop(state: Arc<(Mutex<PoolState>, Condvar)>) {
    let (lock, cvar) = &*state;
    loop {
        let job = {
            let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
            while st.queue.is_empty() && !st.shutdown {
                st = cvar.wait(st).unwrap_or_else(|e| e.into_inner());
            }
            if st.shutdown && st.queue.is_empty() {
                return;
            }
            st.queue.pop()
        };
        if let Some(j) = job {
            j();
        }
    }
}

impl Drop for ParallelPool {
    fn drop(&mut self) {
        {
            let (lock, cvar) = &*self.state;
            let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
            st.shutdown = true;
            cvar.notify_all();
        }
        for h in self.workers.take().into_iter().flatten() {
            let _ = h.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_item_runs_once_and_keeps_its_place() {
        for threads in [1, 2, 8] {
            let pool = ParallelPool::new(threads);
            for n in [0usize, 1, 3, 100] {
                let items: Vec<usize> = (0..n).collect();
                let runs: Vec<AtomicUsize> = (0..n).map(|_| AtomicUsize::new(0)).collect();
                let out = pool.execute_each(&items, |&i| {
                    runs[i].fetch_add(1, Ordering::Relaxed);
                    if i % 7 == 0 {
                        thread::sleep(std::time::Duration::from_micros(200));
                    }
                    i * 3
                });
                assert_eq!(out, items.iter().map(|i| i * 3).collect::<Vec<_>>());
                assert!(runs.iter().all(|r| r.load(Ordering::Relaxed) == 1));
            }
            let panics = || pool.execute_each(&[1, 2, 3, 4], |&i| assert_ne!(i, 3));
            assert!(catch_unwind(AssertUnwindSafe(panics)).is_err());
        }
    }

    #[test]
    fn the_first_parallel_job_starts_the_workers() {
        let pool = ParallelPool::new(4);
        assert_eq!(pool.worker_count(), 4);
        assert_eq!(pool.execute_indexed(&[7], |i, x| i + x), [7]);
        assert!(pool.workers.get().is_none());
        let items: Vec<usize> = (0..100).collect();
        assert_eq!(pool.execute_indexed(&items, |_, x| x * 2), items.iter().map(|x| x * 2).collect::<Vec<_>>());
        assert_eq!(pool.workers.get().unwrap().len(), 3);
    }
}
