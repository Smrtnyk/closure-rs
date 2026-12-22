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

//! Rust-only, not in Java (crates/DESIGN.md, "Performance divergences"): prepares what every
//! compilation with the bundled browser externs needs while the compiler thread still reads its
//! options and looks for its inputs.
//!
//! The process's first thread only waits for the compiler thread
//! (`CompilerExecutor::run_process_on_compiler_thread`). `start` lets it, and a few short-lived
//! threads, do two things that are otherwise a tenth of the time of a small compilation:
//!
//! - Memory: the kernel clears each page at its first use, 0.1 to 0.2 ms for a huge page of 2 MiB.
//!   The compiler uses at least 36 MiB however small the program is. The threads touch the pages of
//!   one large allocation and free it before the compiler loads the externs, so that the allocator
//!   hands out memory that is in place already. That changes when pages are cleared, not how many:
//!   the blocks are smaller than what any such compilation allocates.
//! - Tables: the process-wide tables that are made from embedded data at their first use
//!   (`OnceLock`s). Whoever comes first makes a table, and what it holds does not depend on that.
//!
//! Nothing here can change what the compiler does: without `start`, when a thread cannot be started,
//! or with `CLOSURE_RS_HEAD_START=off`, the compiler gets fresh pages and makes the tables itself.

use crate::{compiler_executor::CompilerExecutor, parallel_parse};
use std::mem::MaybeUninit;
use std::sync::{Mutex, mpsc};

/// Half of what the compiler thread of the smallest compilation with the browser externs allocates.
/// In the first 32 MiB of mimalloc's arena, which the allocator fills before it goes on, the rest is
/// left to the threads that run meanwhile: the externs' JSDoc alone takes about 5 MiB there. What
/// does not fit goes behind the blocks, and the allocator then prefers that place, so that a larger
/// block raises the peak memory.
const FIRST_BLOCK: usize = 16 << 20;
/// Most of what type checking a small program allocates beyond the first 32 MiB.
const TYPED_BLOCK: usize = 20 << 20;
/// Memory is only prepared for programs of fewer bytes, whose inputs are parsed on the compiler
/// thread (`parallel_parse`). Parse threads use memory of their own, and what they leave of it would
/// be resident beside the blocks: 3 to 7% more in the benchmark bundles, to save a few milliseconds
/// of half a second.
const SMALL_PROGRAM: u64 = 150_000;
/// A program of more files is not small; their sizes are not looked at.
const SMALL_PROGRAM_FILES: usize = 400;
/// The most CPUs to use: two are for the compiler thread and for the tables, the others touch pages.
const MAX_CPUS: usize = 5;
/// Pages may be small ones where the system has no transparent huge pages.
const PAGE: usize = 4096;
const HUGE_PAGE: usize = 2 << 20;

/// Tells that the first block is free again; `None` when nobody prepares memory or the compiler has
/// waited for it.
static MEMORY: Mutex<Option<mpsc::Receiver<()>>> = Mutex::new(None);

/// Starts the preparations for a compilation of the files `sources` with the bundled browser
/// externs. `typed`: whether it will check types, as far as known; a wrong guess costs only time.
pub fn start<'a>(typed: bool, sources: impl ExactSizeIterator<Item = &'a str>) {
    if std::env::var("CLOSURE_RS_HEAD_START").as_deref() == Ok("off") {
        return;
    }
    let sources: Option<Vec<String>> =
        (sources.len() <= SMALL_PROGRAM_FILES).then(|| sources.map(Into::into).collect());
    let (done, ready) = mpsc::channel();
    *MEMORY.lock().unwrap() = Some(ready);
    CompilerExecutor::run_on_waiting_thread(move || prepare(typed, sources, done));
}

/// Waits until the first block that `start` prepares can be allocated. The compiler calls this
/// before its first large allocation (the node arena): going on earlier it would get fresh pages
/// beside those being prepared, and the process would use both.
pub(crate) fn wait_for_memory() {
    let ready = MEMORY.lock().unwrap().take();
    if let Some(ready) = ready {
        // An error means that the block is free, that the job was dropped, or that it ended early.
        let _ = ready.recv();
    }
}

/// `done` is dropped, and so ends the compiler's wait, on every way out.
fn prepare(typed: bool, sources: Option<Vec<String>>, done: mpsc::Sender<()>) {
    let cpus = parallel_parse::head_start_cpus().min(MAX_CPUS);
    if cpus < 2 {
        return;
    }
    let threads = cpus.saturating_sub(2).max(1);
    // These threads are not another program's load.
    let _own = parallel_parse::OwnHelpers::enter(threads + 1);
    std::thread::scope(|scope| {
        let _ = std::thread::Builder::new().spawn_scoped(scope, move || tables(typed));
        if !sources.is_some_and(|sources| is_small_program(&sources)) {
            return drop(done);
        }
        let mut first = block(FIRST_BLOCK);
        // While the first block is taken, this one lies behind it.
        let mut second = block(if typed { TYPED_BLOCK } else { 0 });
        touch(&mut first, threads);
        drop(first);
        drop(done);
        touch(&mut second, threads);
    });
}

fn is_small_program(sources: &[String]) -> bool {
    let sizes = sources.iter().map(std::fs::metadata);
    sizes.flatten().map(|file| file.len()).sum::<u64>() < SMALL_PROGRAM
}

/// An allocation without content; empty if there is no memory for it.
fn block(size: usize) -> Vec<u8> {
    let mut block = Vec::new();
    // Measured on Linux alone.
    if cfg!(target_os = "linux") {
        let _ = block.try_reserve_exact(size);
    }
    block
}

/// Writes to every page of `block`, on `threads` threads including this one.
fn touch(block: &mut Vec<u8>, threads: usize) {
    fn pages(part: &mut [MaybeUninit<u8>]) {
        for byte in part.iter_mut().step_by(PAGE) {
            byte.write(0);
        }
    }
    let spare = block.spare_capacity_mut();
    let part = spare.len().div_ceil(threads).next_multiple_of(HUGE_PAGE);
    let mut parts = spare.chunks_mut(part.max(1));
    let own = parts.next();
    std::thread::scope(|scope| {
        for part in parts {
            // The compiler touches the pages of a thread that cannot be started.
            let _ = std::thread::Builder::new().spawn_scoped(scope, move || pages(part));
        }
        if let Some(part) = own {
            pages(part);
        }
    });
}

/// Makes the tables that the compiler would make at their first use.
fn tables(typed: bool) {
    crate::source_file::bundled_externs::prepare_tables();
    closure_parsing::parser_runner::ParserRunner::prepare_tables();
    crate::source_file::bundled_externs::read_ahead();
    crate::polyfill_usage_finder::Polyfills::from_jar_table();
    if typed {
        crate::serialization::runtime_libraries::prepare_types();
    } else {
        // Half a percent of the time with types, but there the peak memory of some programs grew.
        crate::source_file::bundled_externs::prepare_parameter_names();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn touching_covers_blocks_of_any_size() {
        for (size, threads) in [
            (0, 3),
            (1, 3),
            (PAGE + 1, 2),
            (5 << 20, 1),
            (HUGE_PAGE, 4),
            (5 << 20, 4),
        ] {
            let mut block = vec![7u8; size];
            block.clear();
            touch(&mut block, threads);
            assert_eq!(block.len(), 0);
            assert!(block.capacity() >= size);
        }
    }

    #[test]
    fn the_compiler_does_not_wait_without_a_thread_that_prepares() {
        // No thread waits for a compiler thread in a test: the job, and with it the sender, is gone.
        wait_for_memory();
        start(true, ["a.js"].into_iter());
        wait_for_memory();
        wait_for_memory();
    }

    #[test]
    fn preparations_end_and_can_be_repeated() {
        for sources in [None, Some(vec!["missing.js".to_owned()])] {
            let (done, ready) = mpsc::channel();
            prepare(true, sources, done);
            assert!(ready.recv().is_err());
        }
        tables(true);
        tables(false);
    }

    #[test]
    fn small_programs_are_told_by_the_size_of_their_files() {
        assert!(is_small_program(&[]));
        assert!(is_small_program(&["missing.js".to_owned()]));
        let own = concat!(env!("CARGO_MANIFEST_DIR"), "/src/head_start.rs").to_owned();
        assert!(is_small_program(std::slice::from_ref(&own)));
        assert!(!is_small_program(&vec![own; 100]));
    }
}
