/*
 * Copyright 2026 The closure-rs Authors.
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 * You may obtain a copy of the License at
 *
 *     http://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 */

//! Rust-only, not in Java (crates/DESIGN.md, "Performance divergences"): threads that help the
//! calling thread with a part of its work.
//!
//! A system may refuse to start a thread (a limit on the address space or on the number of tasks).
//! That must never end a compilation that one thread can do, so the calling thread always takes
//! part here, and does alone what no helper does.

use std::collections::VecDeque;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread::Builder;

/// Stack size for persistent worker threads, matching `CompilerExecutor::COMPILER_STACK_SIZE` so
/// deep recursive AST/parser/codegen tasks cannot overflow the stack.
const POOL_STACK_SIZE: usize = 1 << 26;
const POOL_FALLBACK_STACK_SIZES: [usize; 3] = [POOL_STACK_SIZE, 1 << 24, 1 << 23];
const MAX_POOL_WORKERS: usize = 8;

/// Whether the process has a finite virtual-address or data-size limit (`ulimit -v` / `-d`),
/// asked once per process on Linux.
pub fn has_memory_limit() -> bool {
    static LIMITED: OnceLock<bool> = OnceLock::new();
    *LIMITED.get_or_init(|| {
        // Linux; elsewhere there is no such file.
        std::fs::read_to_string("/proc/self/limits").is_ok_and(|limits| limits_memory(&limits))
    })
}

/// Remaining virtual address space in bytes when `RLIMIT_AS` is finite (Linux `/proc/self/`),
/// or `None` when unlimited or not on Linux. Not cached because `VmSize` changes at runtime.
pub fn remaining_address_space_bytes() -> Option<usize> {
    if !has_memory_limit() {
        return None;
    }
    let limits = std::fs::read_to_string("/proc/self/limits").ok()?;
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    parse_remaining_address_space(&limits, &status)
}

fn parse_remaining_address_space(limits: &str, status: &str) -> Option<usize> {
    let limit_bytes: u64 = limits
        .lines()
        .find_map(|line| line.strip_prefix("Max address space"))
        .and_then(|values| values.split_ascii_whitespace().next())
        .and_then(|soft| soft.parse().ok())?;
    let vm_size_kib: u64 = status
        .lines()
        .find_map(|line| line.strip_prefix("VmSize:"))
        .and_then(|values| values.split_ascii_whitespace().next())
        .and_then(|kib| kib.parse().ok())?;
    let vm_size_bytes = vm_size_kib.saturating_mul(1024);
    Some(usize::try_from(limit_bytes.saturating_sub(vm_size_bytes)).unwrap_or(usize::MAX))
}

/// `std::thread::available_parallelism`, asked once per process (on Linux it reads the process's
/// affinity and cgroup quota files each time, and the parallel sections ask before each pass).
/// One if memory is limited by address: the stacks of helpers would then use up, unused, what the
/// compilation needs.
pub fn available_cpus() -> usize {
    static CPUS: OnceLock<usize> = OnceLock::new();
    *CPUS.get_or_init(|| {
        if has_memory_limit() {
            1
        } else {
            std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get)
        }
    })
}

/// Rust-only (performance divergence): `CLOSURE_RS_POOL=off` disables the persistent worker pool
/// so `'static` parallel phases fall back to scoped threads (for A/B comparison and debugging).
pub fn persistent_pool_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var("CLOSURE_RS_POOL").as_deref() != Ok("off"))
}

/// Whether the text of `/proc/self/limits` has a limit that counts reserved memory.
fn limits_memory(limits: &str) -> bool {
    limits.lines().any(|line| {
        ["Max address space", "Max data size"]
            .iter()
            .filter_map(|name| line.strip_prefix(name))
            .any(|values| values.split_ascii_whitespace().next() != Some("unlimited"))
    })
}

/// Runs `work` on the calling thread and on up to `threads - 1` helpers, each made by `helper`, and
/// returns what every run returned, the calling thread's first. `work` takes its items from a
/// source that all runs share until none is left: the runs that take place then do all of them,
/// however many helpers could be started.
pub fn run_on_threads<R: Send>(
    threads: usize,
    helper: impl Fn() -> Builder,
    work: impl Fn() -> R + Sync,
) -> Vec<R> {
    if threads <= 1 {
        return vec![work()];
    }
    std::thread::scope(|scope| {
        let mut helpers = Vec::with_capacity(threads.saturating_sub(1));
        for _ in 1..threads {
            match helper().spawn_scoped(scope, || {
                crate::rhino_string_pool::RhinoStringPool::with_thread_cache(&work)
            }) {
                Ok(helper) => helpers.push(helper),
                // Another one would not start either.
                Err(_) => break,
            }
        }
        let mut results = Vec::with_capacity(helpers.len() + 1);
        results.push(work());
        for helper in helpers {
            results.push(helper.join().expect("helper thread panicked"));
        }
        results
    })
}

/// Runs `beside` on the thread that `helper` describes while the calling thread runs `here`, or
/// after it on the calling thread if the helper cannot be started. A panic in `beside` goes on in
/// the calling thread.
pub fn run_beside<A: Send, B>(
    helper: Builder,
    beside: impl FnOnce() -> A + Send,
    here: impl FnOnce() -> B,
) -> (A, B) {
    // Kept here: what a helper that cannot be started is given is dropped.
    let beside = Mutex::new(Some(beside));
    let run_beside = || {
        let beside = beside.lock().unwrap().take();
        crate::rhino_string_pool::RhinoStringPool::with_thread_cache(beside.expect("run once"))
    };
    std::thread::scope(|scope| {
        let helper = helper.spawn_scoped(scope, run_beside);
        let here = here();
        let beside = match helper {
            Ok(helper) => helper.join().unwrap_or_else(|panic| resume_unwind(panic)),
            Err(_) => run_beside(),
        };
        (beside, here)
    })
}

// ---------------------------------------------------------------------------
// Safe persistent worker pool for `'static` jobs (`#![forbid(unsafe_code)]`)
// ---------------------------------------------------------------------------

type PoolJob = Box<dyn FnOnce() + Send + 'static>;

struct PoolState {
    /// Foreground jobs submitted by `run_on_pool` / `spawn_on_pool`. Eligible for cooperative
    /// execution by threads waiting on a batch or handle (prevents deadlock on nested pool calls).
    jobs: VecDeque<PoolJob>,
    workers: usize,
    spawn_failed: bool,
}

struct GlobalPool {
    state: Mutex<PoolState>,
    wake: Condvar,
}

impl GlobalPool {
    fn get() -> &'static Self {
        static POOL: OnceLock<GlobalPool> = OnceLock::new();
        POOL.get_or_init(|| GlobalPool {
            state: Mutex::new(PoolState {
                jobs: VecDeque::new(),
                workers: 0,
                spawn_failed: false,
            }),
            wake: Condvar::new(),
        })
    }

    fn worker_loop(&'static self) {
        crate::rhino_string_pool::RhinoStringPool::with_thread_cache(|| {
            loop {
                let job = {
                    let mut state = self.state.lock().unwrap();
                    loop {
                        if let Some(job) = state.jobs.pop_front() {
                            break job;
                        }
                        state = self.wake.wait(state).unwrap();
                    }
                };
                // Catch any stray panic so a persistent pool worker never dies; callers wrap their
                // closures to propagate panics back to the submitting thread.
                let _ = catch_unwind(AssertUnwindSafe(job));
            }
        });
    }

    /// Lazily ensures up to `desired` persistent workers exist (bounded by `available_cpus()` and
    /// `MAX_POOL_WORKERS`). Never spawns under `ulimit -v` (`available_cpus() == 1`). Returns the
    /// number of live pool workers available.
    fn ensure_workers(&'static self, desired: usize) -> usize {
        let cap = available_cpus().min(MAX_POOL_WORKERS);
        if cap < 2 {
            return 0;
        }
        let target = desired.min(cap);
        let mut state = self.state.lock().unwrap();
        if state.workers >= target || state.spawn_failed {
            return state.workers;
        }
        let to_spawn = target - state.workers;
        let mut spawned = 0;
        for _ in 0..to_spawn {
            let mut ok = false;
            for &stack_size in &POOL_FALLBACK_STACK_SIZES {
                if Builder::new()
                    .name("closure-worker".into())
                    .stack_size(stack_size)
                    .spawn(move || self.worker_loop())
                    .is_ok()
                {
                    ok = true;
                    break;
                }
            }
            if ok {
                spawned += 1;
            } else {
                state.spawn_failed = true;
                break;
            }
        }
        state.workers += spawned;
        state.workers
    }

    /// Pops one queued job if any is ready, for cooperative execution while waiting.
    fn try_pop(&'static self) -> Option<PoolJob> {
        self.state.lock().unwrap().jobs.pop_front()
    }
}

/// Rust-only (performance divergence): runs `work` on the calling thread and up to `threads - 1`
/// persistent worker threads with warm allocator heaps and persistent `RhinoStringPool` TLS
/// caches, returning each run's result (calling thread's first).
///
/// Safe for nested calls: while waiting for helpers to complete, the calling thread cooperatively
/// executes queued foreground jobs rather than blocking indefinitely. Spawns zero threads when
/// `threads <= 1` or under `ulimit -v`.
pub fn run_on_pool<R: Send + 'static>(
    threads: usize,
    work: Arc<impl Fn() -> R + Send + Sync + 'static>,
) -> Vec<R> {
    if threads <= 1 || available_cpus() < 2 {
        return vec![work()];
    }
    if !persistent_pool_enabled() {
        return run_on_threads(
            threads,
            || {
                Builder::new()
                    .name("closure-worker".into())
                    .stack_size(POOL_STACK_SIZE)
            },
            || work(),
        );
    }
    let pool = GlobalPool::get();
    let helpers = (threads - 1).min(pool.ensure_workers(threads - 1));
    if helpers == 0 {
        return vec![work()];
    }
    struct Batch<R> {
        results: Mutex<Vec<std::thread::Result<R>>>,
        remaining: AtomicUsize,
        done: Condvar,
    }
    let batch = Arc::new(Batch::<R> {
        results: Mutex::new(Vec::with_capacity(helpers)),
        remaining: AtomicUsize::new(helpers),
        done: Condvar::new(),
    });
    {
        let mut state = pool.state.lock().unwrap();
        for _ in 0..helpers {
            let work = Arc::clone(&work);
            let batch = Arc::clone(&batch);
            state.jobs.push_back(Box::new(move || {
                let res = catch_unwind(AssertUnwindSafe(|| work()));
                // Drop this worker's `Arc<work>` BEFORE signaling completion so callers using
                // `Arc::try_unwrap` on resources captured inside `work` right after `run_on_pool`
                // returns cannot race with closure teardown on a preempted worker.
                drop(work);
                let mut guard = batch.results.lock().unwrap();
                guard.push(res);
                let last = batch.remaining.fetch_sub(1, Ordering::AcqRel) == 1;
                drop(guard);
                if last {
                    batch.done.notify_one();
                }
            }));
        }
    }
    pool.wake.notify_all();

    let here_res = catch_unwind(AssertUnwindSafe(|| work()));
    drop(work);

    // Wait for all helpers, cooperatively executing any pending foreground jobs so nested calls
    // on the pool can never deadlock.
    while batch.remaining.load(Ordering::Acquire) > 0 {
        if let Some(job) = pool.try_pop() {
            let _ = catch_unwind(AssertUnwindSafe(job));
            continue;
        }
        let guard = batch.results.lock().unwrap();
        if batch.remaining.load(Ordering::Acquire) == 0 {
            break;
        }
        // Re-check queue briefly after waking in case another thread enqueued nested work.
        let _ = batch
            .done
            .wait_timeout(guard, std::time::Duration::from_micros(200))
            .unwrap();
    }

    let helper_results = std::mem::take(&mut *batch.results.lock().unwrap());
    let first = here_res.unwrap_or_else(|panic| resume_unwind(panic));
    let mut out = Vec::with_capacity(1 + helper_results.len());
    out.push(first);
    for res in helper_results {
        out.push(res.unwrap_or_else(|panic| resume_unwind(panic)));
    }
    out
}

type PoolSlot<T> = (Mutex<Option<std::thread::Result<T>>>, Condvar);

/// Rust-only (performance divergence): submits a `'static` foreground job onto the persistent
/// worker pool, returning a handle that waits cooperatively (never deadlocking on nested calls).
/// If no pool worker is available, runs the job inline when `join()` is called. Dropping an
/// unjoined handle (for instance while unwinding from a panic) still waits for the worker to
/// complete so any `Arc`s captured by the job are released before the caller resumes.
pub struct PoolHandle<T> {
    state: Option<Arc<PoolSlot<T>>>,
    inline: Option<Box<dyn FnOnce() -> T + Send + 'static>>,
}

impl<T> PoolHandle<T> {
    fn wait_state(state: &PoolSlot<T>) -> std::thread::Result<T> {
        let pool = GlobalPool::get();
        let (lock, cvar) = state;
        loop {
            {
                let mut guard = lock.lock().unwrap();
                if let Some(res) = guard.take() {
                    return res;
                }
            }
            if let Some(job) = pool.try_pop() {
                let _ = catch_unwind(AssertUnwindSafe(job));
                continue;
            }
            let mut guard = lock.lock().unwrap();
            if let Some(res) = guard.take() {
                return res;
            }
            let (mut guard, _) = cvar
                .wait_timeout(guard, std::time::Duration::from_micros(200))
                .unwrap();
            if let Some(res) = guard.take() {
                return res;
            }
        }
    }
}

impl<T> Drop for PoolHandle<T> {
    fn drop(&mut self) {
        if let Some(state) = self.state.take() {
            let _ = Self::wait_state(&state);
        }
    }
}

impl<T: Send + 'static> PoolHandle<T> {
    pub fn join(mut self) -> T {
        if let Some(job) = self.inline.take() {
            self.state = None;
            return job();
        }
        let state = self.state.take().expect("PoolHandle joined once");
        Self::wait_state(&state).unwrap_or_else(|panic| resume_unwind(panic))
    }
}

/// Spawns one `'static` foreground task on the persistent worker pool (falling back to inline
/// execution on `join` if the pool cannot start a worker or is disabled).
pub fn spawn_on_pool<T: Send + 'static>(
    min_workers: usize,
    job: impl FnOnce() -> T + Send + 'static,
) -> PoolHandle<T> {
    if !persistent_pool_enabled() || available_cpus() < 2 {
        return PoolHandle {
            state: None,
            inline: Some(Box::new(job)),
        };
    }
    let pool = GlobalPool::get();
    if pool.ensure_workers(min_workers.max(1)) == 0 {
        return PoolHandle {
            state: None,
            inline: Some(Box::new(job)),
        };
    }
    let state = Arc::new((Mutex::new(None), Condvar::new()));
    let slot = Arc::clone(&state);
    {
        let mut guard = pool.state.lock().unwrap();
        guard.jobs.push_back(Box::new(move || {
            let res = catch_unwind(AssertUnwindSafe(job));
            let (lock, cvar) = &*slot;
            {
                *lock.lock().unwrap() = Some(res);
            }
            cvar.notify_one();
        }));
    }
    pool.wake.notify_one();
    PoolHandle {
        state: Some(state),
        inline: None,
    }
}

/// Rust-only (performance divergence): submits a fire-and-forget `'static` job onto the
/// persistent worker pool without allocating a `PoolHandle` condvar/result slot. Returns `true`
/// if the job was queued onto the pool, or `false` if the pool is disabled or unavailable (so the
/// caller should execute the work inline).
pub fn spawn_detached_on_pool(min_workers: usize, job: impl FnOnce() + Send + 'static) -> bool {
    if !persistent_pool_enabled() || available_cpus() < 2 {
        return false;
    }
    let pool = GlobalPool::get();
    if pool.ensure_workers(min_workers.max(1)) == 0 {
        return false;
    }
    {
        let mut guard = pool.state.lock().unwrap();
        guard.jobs.push_back(Box::new(job));
    }
    pool.wake.notify_one();
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A thread that no system starts: its stack is larger than the address space. (Other systems
    /// than Linux may refuse the size itself.)
    fn unstartable() -> Builder {
        Builder::new().stack_size(1 << 60)
    }

    fn doubled_on_threads(threads: usize, helper: impl Fn() -> Builder) -> (usize, Vec<usize>) {
        let items: Vec<usize> = (0..1000).collect();
        let next = AtomicUsize::new(0);
        let runs = run_on_threads(threads, helper, || {
            let mut done = Vec::new();
            while let Some(item) = items.get(next.fetch_add(1, Ordering::Relaxed)) {
                done.push(item * 2);
            }
            done
        });
        let count = runs.len();
        let mut all: Vec<usize> = runs.into_iter().flatten().collect();
        all.sort_unstable();
        (count, all)
    }

    #[test]
    fn limits_that_count_reserved_memory_are_found() {
        let limits = |data: &str, space: &str| {
            format!(
                "Limit                     Soft Limit           Hard Limit           Units     \n\
                 Max cpu time              unlimited            unlimited            seconds   \n\
                 Max data size             {data}            unlimited            bytes     \n\
                 Max stack size            8388608              unlimited            bytes     \n\
                 Max address space         {space}            unlimited            bytes     \n"
            )
        };
        assert!(!limits_memory(&limits("unlimited", "unlimited")));
        assert!(limits_memory(&limits("unlimited", "524288000")));
        assert!(limits_memory(&limits("524288000", "unlimited")));
        assert!(!limits_memory(""));

        let status = "Name:\tclosure-rs\nVmSize:\t  1060000 kB\nVmRSS:\t   50000 kB\n";
        assert_eq!(
            parse_remaining_address_space(&limits("unlimited", "unlimited"), status),
            None
        );
        assert_eq!(
            parse_remaining_address_space(&limits("unlimited", "1132462080"), status),
            Some(1_132_462_080 - 1_060_000 * 1024)
        );
        assert_eq!(
            parse_remaining_address_space(&limits("unlimited", "524288000"), status),
            Some(0)
        );
    }

    #[test]
    fn every_item_is_done_by_the_threads_that_start() {
        let expected: Vec<usize> = (0..1000).map(|item| item * 2).collect();
        for threads in [0, 1, 2, 5] {
            let (runs, all) = doubled_on_threads(threads, Builder::new);
            assert_eq!((runs, all), (threads.max(1), expected.clone()));
        }
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn every_item_is_done_when_helpers_cannot_be_started() {
        assert!(unstartable().spawn(|| ()).is_err());
        let expected: Vec<usize> = (0..1000).map(|item| item * 2).collect();
        assert_eq!(doubled_on_threads(4, unstartable), (1, expected.clone()));
        // The first two start, the third does not.
        let made = AtomicUsize::new(0);
        let helper = || match made.fetch_add(1, Ordering::Relaxed) {
            0 | 1 => Builder::new(),
            _ => unstartable(),
        };
        assert_eq!(doubled_on_threads(6, helper), (3, expected));
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn work_beside_is_done_with_and_without_a_helper() {
        for helper in [Builder::new(), unstartable()] {
            let owned = String::from("beside");
            let result = run_beside(helper, move || owned + "!", || "here");
            assert_eq!(result, ("beside!".into(), "here"));
        }
    }

    #[test]
    fn pool_runs_work_nested_and_handles_panics() {
        let items: Arc<Vec<usize>> = Arc::new((0..500).collect());
        let next = Arc::new(AtomicUsize::new(0));
        let work = {
            let items = Arc::clone(&items);
            let next = Arc::clone(&next);
            Arc::new(move || {
                let mut local = Vec::new();
                while let Some(&v) = items.get(next.fetch_add(1, Ordering::Relaxed)) {
                    // Nested pool call inside a pool worker must never deadlock.
                    if v.is_multiple_of(100) {
                        let inner_next = Arc::new(AtomicUsize::new(0));
                        let inner = Arc::new(move || {
                            let mut s = 0usize;
                            while inner_next.fetch_add(1, Ordering::Relaxed) < 8 {
                                s += 1;
                            }
                            s
                        });
                        let sum: usize = run_on_pool(4, inner).into_iter().sum();
                        assert_eq!(sum, 8);
                    }
                    local.push(v * 3);
                }
                local
            })
        };
        let mut all: Vec<usize> = run_on_pool(4, work).into_iter().flatten().collect();
        all.sort_unstable();
        let expected: Vec<usize> = (0..500).map(|v| v * 3).collect();
        assert_eq!(all, expected);

        // Panic propagation leaves the pool healthy for subsequent work.
        let panicked = catch_unwind(AssertUnwindSafe(|| {
            let boom = Arc::new(|| -> usize { panic!("expected pool panic") });
            run_on_pool(2, boom)
        }));
        assert!(panicked.is_err());
        let ok = run_on_pool(2, Arc::new(|| 42usize));
        assert!(ok.iter().all(|&x| x == 42));

        // Workers must drop their captured Arcs before signaling completion so callers can
        // immediately reclaim sole ownership via `Arc::try_unwrap`.
        for _ in 0..200 {
            let shared = Arc::new(123usize);
            let work = {
                let shared = Arc::clone(&shared);
                Arc::new(move || *shared)
            };
            let vals = run_on_pool(4, work);
            assert!(vals.iter().all(|&v| v == 123));
            assert_eq!(Arc::try_unwrap(shared), Ok(123));
        }

        // Dropping an unjoined PoolHandle still waits for the worker to release its captured Arc.
        let shared = Arc::new(999usize);
        {
            let shared_clone = Arc::clone(&shared);
            let _handle = spawn_on_pool(2, move || *shared_clone);
        }
        assert_eq!(Arc::try_unwrap(shared), Ok(999));
    }
}
