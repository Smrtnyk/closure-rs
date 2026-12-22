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

use std::panic::resume_unwind;
use std::sync::{Mutex, OnceLock};
use std::thread::Builder;

/// `std::thread::available_parallelism`, asked once per process (on Linux it reads the process's
/// affinity and cgroup quota files each time, and the parallel sections ask before each pass).
/// One if memory is limited by address: the stacks of helpers would then use up, unused, what the
/// compilation needs.
pub fn available_cpus() -> usize {
    static CPUS: OnceLock<usize> = OnceLock::new();
    *CPUS.get_or_init(|| {
        // Linux; elsewhere there is no such file.
        if std::fs::read_to_string("/proc/self/limits").is_ok_and(|limits| limits_memory(&limits)) {
            1
        } else {
            std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get)
        }
    })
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
    std::thread::scope(|scope| {
        let mut helpers = Vec::with_capacity(threads.saturating_sub(1));
        for _ in 1..threads {
            match helper().spawn_scoped(scope, &work) {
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
        beside.expect("run once")()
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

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
}
