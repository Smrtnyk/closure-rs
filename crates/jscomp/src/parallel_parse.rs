/*
 * Copyright 2009 The Closure Compiler Authors.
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
// Ported from Closure Compiler (https://github.com/google/closure-compiler), commit 9e36fe5:
//   src/com/google/javascript/jscomp/CompilerInput.java.

//! Rust-only, not in Java (crates/DESIGN.md, "Performance divergences"): parses the inputs of a
//! compilation on worker threads while the compiler asks for their ASTs one by one.
//!
//! Java parses each input when `CompilerInput#getAstRoot` first needs it, on the compiler thread
//! (or, with `--num_parallel_threads`, in `PrebuildAst`). Here `start` sets worker threads to
//! parse inputs that the compiler may ask for, each into an arena of its own
//! (`Ast::new_for_preparse`). When `CompilerInput#parse` then runs for an input, `take` waits for
//! that input's parse and moves its nodes into the compiler's arena (`Ast::append_preparsed`)
//! instead of parsing, provided the parse used the same code, parser configuration and source
//! kind that parsing now would. The appended nodes get the ids, and the errors the order, that
//! parsing at that point would have given them, so the compilation is unchanged. An input no
//! worker has started yet, or whose parse failed or panicked on a worker, is parsed by the
//! compiler itself; inputs the compiler never asks for are dropped by `finish`.

use crate::{
    abstract_compiler::{AbstractCompiler, ConfigContext},
    compiler::Compiler,
    compiler_input::CompilerInput,
    js_error::JSError,
};
use closure_parsing::{config::Config, parser_runner::ParseResult, parser_runner::ParserRunner};
use closure_rhino::{
    fast_hash::IndexMap,
    helper_threads::{available_cpus, run_on_threads},
    js_string::JsString,
    node::{Ast, NodeId},
    static_source_file::{SourceKind, StaticSourceFile},
};
use std::collections::VecDeque;
use std::sync::{
    Arc, Condvar, Mutex, Once,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};

/// The most worker threads one compilation uses.
const MAX_THREADS: usize = 8;
/// Rust-only (performance divergence): the estimated node count from which a preparse arena is
/// reserved before parsing (an arena of about 1.4 MB, a file of about 100 KB). The arenas of
/// smaller files grow as before: their growth copies little, while the room reserved beyond what
/// they use stays allocated, beside hundreds of other arenas, until the compiler takes each
/// parse, and with the allocator's default settings (transparent huge pages, freed memory kept
/// for a second) such room is resident. The estimate is twice the nodes of a module with comments
/// (one node per 12 to 13.5 code units in three.js and lodash-es): reserving it raised peak memory
/// on inputs of hundreds of modules by up to 28 MB.
const MIN_RESERVED_PREPARSE_NODES: usize = 1 << 14;
const THREAD_NAME: &str = "closure-preparse";

/// Rust-only (performance divergence): allows disabling multi-threaded helpers via environment.
static PARALLEL_ENABLED: std::sync::LazyLock<bool> =
    std::sync::LazyLock::new(|| std::env::var("CLOSURE_RS_PARALLEL").as_deref() != Ok("off"));

/// Rust-only (performance divergence): `CLOSURE_RS_PARALLEL=force` starts worker threads on a busy
/// machine too, so that tests of the parallel paths do not depend on what else runs.
static PARALLEL_FORCED: std::sync::LazyLock<bool> =
    std::sync::LazyLock::new(|| std::env::var("CLOSURE_RS_PARALLEL").as_deref() == Ok("force"));

/// Rust-only (performance divergence): `CLOSURE_RS_PARALLEL_ANALYSIS` for the read-only analyses
/// that passes run on worker threads before they do their work serially (`off`: never; `verify`:
/// also do the work the analysis lets them skip, and check that it changes nothing).
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ParallelAnalysisMode {
    Off,
    On,
    Verify,
}

pub(crate) static PARALLEL_ANALYSIS: std::sync::LazyLock<ParallelAnalysisMode> =
    std::sync::LazyLock::new(
        || match std::env::var("CLOSURE_RS_PARALLEL_ANALYSIS").as_deref() {
            Ok("off") => ParallelAnalysisMode::Off,
            Ok("verify") => ParallelAnalysisMode::Verify,
            _ => ParallelAnalysisMode::On,
        },
    );

/// Rust-only (performance divergence): the source length, in UTF-16 units, from which
/// `parallel_thread_count_for_long_pass` starts a thread.
pub(crate) const LONG_PASS_MIN_CHARS: usize = 500_000;

/// Rust-only (performance divergence): controls unified preparse (shared `JsString` / dependency
/// info between `start_early` and `parse_inputs`, O(1) `ptr_eq`, and `start_early` on `PRUNE`).
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum UnifiedPreparseMode {
    Off,
    On,
    Verify,
}

pub(crate) fn unified_preparse_mode() -> UnifiedPreparseMode {
    static MODE: std::sync::LazyLock<UnifiedPreparseMode> = std::sync::LazyLock::new(|| {
        match std::env::var("CLOSURE_RS_UNIFIED_PREPARSE").as_deref() {
            Ok("off") => UnifiedPreparseMode::Off,
            Ok("verify") => UnifiedPreparseMode::Verify,
            _ => UnifiedPreparseMode::On,
        }
    });
    *MODE
}

/// Rust-only (performance divergence): count of `Preparser` worker threads currently executing a
/// parse job, subtracted from `/proc/loadavg` runnable count by helper guards so our own early
/// parse workers do not suppress background input-sourcemap decoding or parallel regex prebuild.
static ACTIVE_PREPARSE_WORKERS: AtomicUsize = AtomicUsize::new(0);

struct ActivePreparseGuard;
impl ActivePreparseGuard {
    fn enter() -> Self {
        ACTIVE_PREPARSE_WORKERS.fetch_add(1, Ordering::Relaxed);
        Self
    }
}
impl Drop for ActivePreparseGuard {
    fn drop(&mut self) {
        ACTIVE_PREPARSE_WORKERS.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Rust-only (performance divergence): threads of `head_start` that may be running; the
/// busy-machine check of the compiler thread does not take them for other programs.
static HEAD_START_THREADS: AtomicUsize = AtomicUsize::new(0);

/// Counts the threads of `head_start` while it exists.
pub(crate) struct OwnHelpers(usize);
impl OwnHelpers {
    pub(crate) fn enter(threads: usize) -> Self {
        HEAD_START_THREADS.fetch_add(threads, Ordering::Relaxed);
        Self(threads)
    }
}
impl Drop for OwnHelpers {
    fn drop(&mut self) {
        HEAD_START_THREADS.fetch_sub(self.0, Ordering::Relaxed);
    }
}

/// Rust-only (performance divergence): how many CPUs `head_start` and the compiler thread, which is
/// running already, may use together.
pub(crate) fn head_start_cpus() -> usize {
    let cpus = available_cpus();
    if !*PARALLEL_ENABLED || cpus < 2 || machine_is_busy_excluding(cpus, 1) {
        0
    } else {
        cpus
    }
}

/// Rust-only (performance divergence): whether the thread that waits for the compiler thread can
/// work beside it.
pub(crate) fn has_cpu_for_waiting_thread() -> bool {
    *PARALLEL_ENABLED && available_cpus() >= 2
}

/// Rust-only (performance divergence): whether spawning one background helper thread is permitted
/// by `CLOSURE_RS_PARALLEL`, CPU count, and the busy-machine guard.
pub(crate) fn can_spawn_background_worker() -> bool {
    if !*PARALLEL_ENABLED {
        return false;
    }
    let cpus = available_cpus();
    let own = ACTIVE_PREPARSE_WORKERS.load(Ordering::Relaxed);
    cpus >= 2 && !machine_is_busy_excluding(cpus, own)
}

/// Rust-only (performance divergence): worker thread budget for `prebuild_dependency_info_parallel`,
/// gated by source volume when on-disk sizes are known (so small jobs stay serial) and excluding
/// active `Preparser` workers from the busy-machine check.
pub(crate) fn parallel_thread_count_for_prebuild(
    work_items: usize,
    total_bytes: u64,
    all_sized: bool,
    max_threads: usize,
) -> usize {
    if !*PARALLEL_ENABLED || work_items < 2 {
        return 1;
    }
    let cpus = available_cpus();
    let own = ACTIVE_PREPARSE_WORKERS.load(Ordering::Relaxed);
    let threads = if all_sized {
        const MIN_PREBUILD_BYTES: u64 = 200_000;
        const PREBUILD_BYTES_PER_WORKER: u64 = 128_000;
        if total_bytes < MIN_PREBUILD_BYTES {
            return 1;
        }
        cpus.min(max_threads)
            .min(work_items)
            .min(((total_bytes / PREBUILD_BYTES_PER_WORKER) as usize).max(2))
    } else {
        if work_items < 16 {
            return 1;
        }
        cpus.min(max_threads).min(work_items / 8)
    };
    if threads < 2 || machine_is_busy_excluding(cpus, own) {
        1
    } else {
        threads
    }
}

/// Rust-only (performance divergence): total source character length of the non-empty scripts
/// under `root` (or `root.get_length(ast)` for a single script/block). Excludes bundled browser
/// externs (which inflate `Ast::node_count()` to ~300K even on tiny compiles), so intra-pass
/// parallel thresholds scale with actual user-code volume.
pub(crate) fn root_source_chars(ast: &Ast, root: NodeId) -> usize {
    if root.is_root(ast) {
        let mut total = 0usize;
        let mut child = root.get_first_child(ast);
        while let Some(c) = child {
            if c.get_first_child(ast).is_some() {
                total = total.saturating_add(c.get_length(ast).max(0) as usize);
            }
            child = c.get_next(ast);
        }
        total
    } else {
        root.get_length(ast).max(0) as usize
    }
}

/// Rust-only (performance divergence): worker thread budget for scoped intra-pass parallelism,
/// scaled by `work_items / min_per_thread` and using the same busy-machine guard as `Preparser`.
pub(crate) fn parallel_thread_count(
    work_items: usize,
    min_per_thread: usize,
    max_threads: usize,
) -> usize {
    if !*PARALLEL_ENABLED || min_per_thread == 0 || work_items < min_per_thread.saturating_mul(2) {
        return 1;
    }
    let cpus = available_cpus();
    let threads = cpus.min(max_threads).min(work_items / min_per_thread);
    if threads < 2 || machine_is_busy(cpus) {
        1
    } else {
        threads
    }
}

/// Rust-only (performance divergence): worker thread budget gated on BOTH item count and actual
/// source volume (`work_chars`), preventing thread-spawn and per-thread allocator heap overhead on
/// small inputs while scaling smoothly across cores on large builds.
pub(crate) fn parallel_thread_count_for_chars(
    work_items: usize,
    min_items_per_thread: usize,
    work_chars: usize,
    min_chars_per_thread: usize,
    max_threads: usize,
) -> usize {
    if !*PARALLEL_ENABLED
        || min_items_per_thread == 0
        || min_chars_per_thread == 0
        || work_items < min_items_per_thread.saturating_mul(2)
        || work_chars < min_chars_per_thread.saturating_mul(2)
    {
        return 1;
    }
    let cpus = available_cpus();
    let by_items = work_items / min_items_per_thread;
    let by_chars = work_chars / min_chars_per_thread;
    let threads = cpus.min(max_threads).min(by_items).min(by_chars);
    if threads < 2 || machine_is_busy(cpus) {
        1
    } else {
        threads
    }
}

/// Rust-only (performance divergence): `parallel_thread_count_for_chars` for the analyses that take
/// longest for their input. They save a millisecond or more with one more thread for a program of
/// `LONG_PASS_MIN_CHARS` (a library bundled in one file, say), while starting the thread costs 0.1 to
/// 0.3 ms and the memory of a new allocator heap; other analyses save less than that there. A
/// third thread waits for the volume that any analysis asks for.
pub(crate) fn parallel_thread_count_for_long_pass(
    work_items: usize,
    min_items_per_thread: usize,
    work_chars: usize,
) -> usize {
    let (min_chars_per_thread, max_threads) = long_pass_budget(work_chars);
    parallel_thread_count_for_chars(
        work_items,
        min_items_per_thread,
        work_chars,
        min_chars_per_thread,
        max_threads,
    )
}

/// The source length per thread and the most threads for a long pass over `work_chars`.
fn long_pass_budget(work_chars: usize) -> (usize, usize) {
    if work_chars < 2 * LONG_PASS_MIN_CHARS {
        (LONG_PASS_MIN_CHARS / 2, 2)
    } else {
        (LONG_PASS_MIN_CHARS, 8)
    }
}

/// Rust-only (performance divergence): executes `work(index, item)` across up to `threads` scoped
/// worker threads with atomic work stealing and `COMPILER_STACK_SIZE` stacks, collecting `Some`
/// results per worker. The calling thread participates as one worker so `threads` spawns only
/// `threads - 1` OS threads, and does the work of those that cannot be started. Falls back to
/// inline execution when `threads < 2` or `items.len() < 2`.
pub(crate) fn run_scoped_indexed<T: Sync, R: Send>(
    thread_name: &str,
    threads: usize,
    items: &[T],
    work: impl Fn(usize, &T) -> Option<R> + Sync,
) -> Vec<Vec<(usize, R)>> {
    if items.is_empty() {
        return Vec::new();
    }
    let worker_count = threads.min(items.len());
    if worker_count < 2 {
        let mut local = Vec::new();
        for (idx, item) in items.iter().enumerate() {
            if let Some(res) = work(idx, item) {
                local.push((idx, res));
            }
        }
        return vec![local];
    }
    let next = AtomicUsize::new(0);
    run_on_threads(
        worker_count,
        || worker_thread(thread_name),
        || {
            let mut local = Vec::new();
            loop {
                let idx = next.fetch_add(1, Ordering::Relaxed);
                let Some(item) = items.get(idx) else {
                    break;
                };
                if let Some(res) = work(idx, item) {
                    local.push((idx, res));
                }
            }
            local
        },
    )
}

/// A helper thread for work that recurses like the compiler thread's.
pub(crate) fn worker_thread(name: &str) -> std::thread::Builder {
    std::thread::Builder::new()
        .name(name.into())
        .stack_size(crate::compiler_executor::COMPILER_STACK_SIZE)
}

/// Rust-only (performance divergence): executes `work(index, item)` across up to `threads` scoped
/// worker threads with atomic work stealing and `COMPILER_STACK_SIZE` stacks. Falls back to inline
/// execution when `threads < 2` or `items.len() < 2`.
/// Rust-only (performance divergence): the statements below `root` (a ROOT, SCRIPT or
/// MODULE_BODY) in traversal order: the children of each SCRIPT, or of its MODULE_BODY. Walking
/// them in this order walks every node below `root` other than ROOT, SCRIPT and MODULE_BODY nodes
/// in the order a walk of `root` would.
pub(crate) fn statement_units(ast: &Ast, root: NodeId) -> Vec<NodeId> {
    fn push_children(ast: &Ast, n: NodeId, out: &mut Vec<NodeId>) {
        let mut child = n.get_first_child(ast);
        while let Some(c) = child {
            out.push(c);
            child = c.get_next(ast);
        }
    }
    fn script(ast: &Ast, script: NodeId, out: &mut Vec<NodeId>) {
        match script.get_first_child(ast) {
            Some(body) if body.is_module_body(ast) => push_children(ast, body, out),
            _ => push_children(ast, script, out),
        }
    }
    let mut units = Vec::new();
    if root.is_root(ast) {
        let mut child = root.get_first_child(ast);
        while let Some(c) = child {
            if c.is_script(ast) {
                script(ast, c, &mut units);
            } else {
                units.push(c);
            }
            child = c.get_next(ast);
        }
    } else if root.is_script(ast) {
        script(ast, root, &mut units);
    } else if root.is_module_body(ast) {
        push_children(ast, root, &mut units);
    } else {
        units.push(root);
    }
    units
}

/// Rust-only (performance divergence): runs `walk(unit, out)` for the `units` on up to `threads`
/// worker threads, in runs of consecutive units, and returns what the walks pushed, in the order
/// of the units (the order one thread walking them one after another would push it). `None` when
/// a walk panicked: the caller then walks on the compiler thread, where the panic surfaces.
pub(crate) fn collect_in_unit_order<R: Send>(
    thread_name: &str,
    threads: usize,
    units: &[NodeId],
    walk: impl Fn(NodeId, &mut Vec<R>) + Sync,
) -> Option<Vec<R>> {
    let runs: Vec<&[NodeId]> = units
        .chunks(units.len().div_ceil((threads * 4).max(1)).max(1))
        .collect();
    let mut outputs: Vec<Option<Vec<R>>> = (0..runs.len()).map(|_| None).collect();
    let batches = run_scoped_indexed(thread_name, threads, &runs, |_, run| {
        Some(catch_unwind_quietly(|| {
            let mut out = Vec::new();
            for &unit in *run {
                walk(unit, &mut out);
            }
            out
        }))
    });
    for (idx, out) in batches.into_iter().flatten() {
        outputs[idx] = Some(out?);
    }
    let mut all = Vec::new();
    for out in outputs {
        all.extend(out?);
    }
    Some(all)
}

pub(crate) fn run_scoped_for_each<T: Sync>(
    thread_name: &str,
    threads: usize,
    items: &[T],
    work: impl Fn(usize, &T) + Sync,
) {
    if items.is_empty() {
        return;
    }
    let worker_count = threads.min(items.len());
    if worker_count < 2 {
        for (idx, item) in items.iter().enumerate() {
            work(idx, item);
        }
        return;
    }
    let next = AtomicUsize::new(0);
    run_on_threads(
        worker_count,
        || worker_thread(thread_name),
        || {
            loop {
                let idx = next.fetch_add(1, Ordering::Relaxed);
                let Some(item) = items.get(idx) else {
                    break;
                };
                work(idx, item);
            }
        },
    );
}

/// The parsing of a compilation's inputs on worker threads (`start` ... `finish`).
pub(crate) struct Preparser {
    shared: Arc<Shared>,
    /// The job of each input.
    jobs: IndexMap<CompilerInput, usize>,
    /// Dedicated parse worker threads that exit in `finish` so their per-thread allocator parse
    /// heaps are released before typechecking and optimization reach peak RSS.
    workers: Vec<std::thread::JoinHandle<()>>,
    /// Started by `start_early` for the externs and the inputs together: `start` and
    /// `finish_unless_early` keep it for the rest of `parse_inputs`.
    early: bool,
}

/// Workers of a compiler dropped without `finish` (one initialized but never parsed, as after
/// initialization errors) stop at their next job instead of parsing every input.
impl Drop for Preparser {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Relaxed);
        if let Some(imports) = &self.shared.imports {
            let _state = imports.state.lock().unwrap();
            imports.ready.notify_all();
        }
    }
}

/// Rust-only (performance divergence): `CLOSURE_RS_EARLY_PREPARSE=off` starts the parse workers
/// only when `parse_inputs` asks for them, as before `start_early` existed.
static EARLY_PREPARSE: std::sync::LazyLock<bool> =
    std::sync::LazyLock::new(|| std::env::var("CLOSURE_RS_EARLY_PREPARSE").as_deref() != Ok("off"));

pub(crate) type PrebuiltDepInfo = (
    crate::deps::simple_dependency_info::SimpleDependencyInfo,
    bool,
    Vec<(crate::check_level::CheckLevel, JSError)>,
);

struct RecordingDepErrorManager {
    errors: Vec<(crate::check_level::CheckLevel, JSError)>,
}
impl crate::error_handler::ErrorHandler for RecordingDepErrorManager {
    fn report(&mut self, level: crate::check_level::CheckLevel, error: JSError) {
        self.errors.push((level, error));
    }
}
impl crate::error_manager::ErrorManager for RecordingDepErrorManager {
    fn generate_report(&mut self, _ast: &Ast) {}
    fn get_error_count(&self) -> i32 {
        0
    }
    fn get_warning_count(&self) -> i32 {
        0
    }
    fn get_errors(&self) -> Vec<JSError> {
        Vec::new()
    }
    fn get_warnings(&self) -> Vec<JSError> {
        Vec::new()
    }
    fn set_typed_percent(&mut self, _typed_percent: f64) {}
    fn get_typed_percent(&self) -> f64 {
        0.0
    }
}

struct Shared {
    jobs: Vec<Job>,
    /// Rust-only (performance divergence): worker claim order when `imports` is `None`. Large
    /// inputs (>= 200 KiB) are promoted to the front in descending size order so workers start
    /// stragglers immediately instead of leaving them at the tail of the parse phase.
    order: Vec<usize>,
    next: AtomicUsize,
    imports: Option<ImportQueue>,
    stop: AtomicBool,
    slots: Vec<(Mutex<Slot>, Condvar)>,
    /// Rust-only (performance divergence): `JsString` published by each worker right after
    /// `read_source_uncached` so `prebuild_dependency_info_parallel` / `generate_dependency_info`
    /// can reuse the exact decoded buffer without re-reading disk, and cleared on `take`.
    codes: Vec<Mutex<Option<JsString>>>,
    /// Rust-only (performance divergence): regex `SimpleDependencyInfo` precomputed by `start_early`
    /// workers when the `ModuleLoader` is already known before `parse_inputs`.
    dep_slots: Vec<Mutex<Option<PrebuiltDepInfo>>>,
    annotate_source_info: bool,
    regex_dep_loader: Option<crate::deps::module_loader::ModuleLoader>,
}

/// For builds that prune from file entry points, follow relative imports on the workers.
/// Only the compiler decides which modules are dependencies and which diagnostics to report.
struct ImportQueue {
    paths: IndexMap<String, usize>,
    state: Mutex<PendingImports>,
    ready: Condvar,
}

struct PendingImports {
    pending: VecDeque<usize>,
    seen: Vec<bool>,
}

impl ImportQueue {
    fn for_inputs(compiler: &AbstractCompiler, jobs: &[Job], threads: usize) -> Option<Self> {
        let deps = compiler.get_options().get_dependency_options();
        // When all inputs fit in one wave, every parse can start immediately.
        if jobs.len() <= threads
            || !deps.should_drop_moochers()
            || deps.entry_points().is_empty()
            || compiler.get_options().get_process_common_js_modules()
        {
            return None;
        }
        let paths: IndexMap<_, _> = jobs
            .iter()
            .enumerate()
            .map(|(i, job)| (job.input.get_name().trim_start_matches("./").to_owned(), i))
            .collect();
        let mut pending = PendingImports {
            pending: VecDeque::new(),
            seen: vec![false; jobs.len()],
        };
        for entry in deps.entry_points() {
            pending.enqueue(Self::job_for_path(&paths, entry.name())?);
        }
        // Rust-only (performance divergence): seed the queue with reachable modules from any
        // already-cached DependencyInfo so all worker threads start immediately without stalling
        // behind the single entry-point parse.
        let mut by_provide: IndexMap<String, Vec<usize>> = IndexMap::default();
        for (i, job) in jobs.iter().enumerate() {
            for provide in job.input.get_known_provides() {
                by_provide.entry(provide).or_default().push(i);
            }
        }
        if !by_provide.is_empty() {
            let mut cursor = 0usize;
            while cursor < pending.pending.len() {
                let i = pending.pending[cursor];
                cursor += 1;
                for req in jobs[i].input.get_known_requires() {
                    if let Some(targets) = by_provide.get(req.get_symbol()) {
                        for &target in targets {
                            pending.enqueue(target);
                        }
                    }
                }
            }
        }
        for (i, job) in jobs.iter().enumerate() {
            if job.input.get_source_file().is_extern() {
                pending.enqueue(i);
            }
        }
        Some(Self {
            paths,
            state: Mutex::new(pending),
            ready: Condvar::new(),
        })
    }

    fn job_for_path(paths: &IndexMap<String, usize>, path: &str) -> Option<usize> {
        let path = path.trim_start_matches("./");
        paths
            .get(path)
            .copied()
            .or_else(|| paths.get(&format!("{path}.js")).copied())
    }

    fn next(&self, stop: &AtomicBool) -> Option<usize> {
        let mut state = self.state.lock().unwrap();
        loop {
            if stop.load(Ordering::Relaxed) {
                return None;
            }
            if let Some(i) = state.pending.pop_front() {
                return Some(i);
            }
            state = self.ready.wait(state).unwrap();
        }
    }

    fn follow(&self, filename: &str, parsed: &Preparsed) {
        let ast = &parsed.ast;
        let Some(body) = parsed
            .result
            .ast
            .and_then(|script| script.get_first_child(ast))
            .filter(|body| body.is_module_body(ast))
        else {
            return;
        };
        let mut imports = Vec::new();
        for node in body.children(ast) {
            if !(node.is_import(ast) || (node.is_export(ast) && node.has_two_children(ast))) {
                continue;
            }
            let Some(name) = node.get_last_child(ast).and_then(|n| n.string_payload(ast)) else {
                continue;
            };
            let path = name.to_string_lossy();
            if (path.starts_with("./") || path.starts_with("../"))
                && let Some(i) =
                    Self::job_for_path(&self.paths, &Compiler::resolve_sibling(filename, &path))
            {
                imports.push(i);
            }
        }
        self.enqueue(imports.into_iter());
    }

    fn enqueue(&self, mut jobs: impl Iterator<Item = usize>) {
        let Some(first) = jobs.next() else { return };
        let mut state = self.state.lock().unwrap();
        let was_empty = state.pending.is_empty();
        state.enqueue(first);
        for i in jobs {
            state.enqueue(i);
        }
        if was_empty && !state.pending.is_empty() {
            drop(state);
            self.ready.notify_all();
        }
    }
}

impl Preparser {
    /// The compiler's resolver also discovers Closure imports, type-only imports and aliases.
    pub(crate) fn schedule_imports<'a>(&self, inputs: impl Iterator<Item = &'a CompilerInput>) {
        if let Some(imports) = &self.shared.imports {
            imports.enqueue(inputs.filter_map(|input| self.jobs.get(input).copied()));
        }
    }
}

impl PendingImports {
    fn enqueue(&mut self, i: usize) {
        if !std::mem::replace(&mut self.seen[i], true) {
            self.pending.push_back(i);
        }
    }
}

struct Job {
    input: CompilerInput,
    config: Config,
    kind: SourceKind,
}

enum Slot {
    Waiting,
    Parsing,
    Parsed(Option<Box<Preparsed>>),
    Taken,
}

/// One input parsed on a worker thread.
struct Preparsed {
    ast: Ast,
    result: ParseResult,
    errors: Vec<JSError>,
    code: JsString,
    from_uncached_load: bool,
    srcinfo_annotated: bool,
}

fn compiler_wants_srcinfo(compiler: &AbstractCompiler) -> bool {
    let options = compiler.get_options();
    options.get_dev_mode() == crate::compiler_options::DevMode::OFF
        && (options.should_gather_source_map_info()
            || options.get_extern_exports_path().is_some()
            || !options
                .get_replace_strings_function_descriptions()
                .is_empty())
}

fn early_regex_dep_loader(
    compiler: &AbstractCompiler,
) -> Option<crate::deps::module_loader::ModuleLoader> {
    use crate::deps::module_loader::{
        ModuleLoader, ModuleResolverFactory, PathResolver, ResolutionMode,
    };
    use closure_parsing::parser::feature_set::Feature;
    if !compiler.prefer_regex_parser()
        || !crate::deps::js_file_regex_parser::JsFileRegexParser::is_supported()
    {
        return None;
    }
    let options = compiler.get_options();
    if !options
        .get_language_in()
        .to_feature_set()
        .has(Feature::MODULES)
        && !options.get_process_common_js_modules()
    {
        return Some(crate::deps::module_loader::EMPTY.clone());
    }
    let factory: Arc<dyn ModuleResolverFactory> = match options.get_module_resolution_mode() {
        ResolutionMode::BROWSER => {
            Arc::clone(crate::deps::browser_module_resolver::BrowserModuleResolver::FACTORY)
        }
        ResolutionMode::BROWSER_WITH_TRANSFORMED_PREFIXES => Arc::new(
            crate::deps::browser_with_transformed_prefixes_module_resolver::Factory::new(
                options.get_browser_resolver_prefix_replacements().clone(),
            ),
        ),
        ResolutionMode::NODE => {
            if compiler
                .get_inputs_in_order()
                .iter()
                .any(|input| input.get_name().ends_with(".json"))
            {
                return None;
            }
            Arc::new(crate::deps::node_module_resolver::Factory::new())
        }
        ResolutionMode::WEBPACK => return None,
    };
    let inputs = compiler
        .get_inputs_in_order()
        .iter()
        .map(|input| {
            crate::deps::simple_dependency_info::SimpleDependencyInfo::builder(
                input.get_name(),
                input.get_name(),
            )
            .build()
        })
        .collect::<Vec<_>>();
    Some(
        ModuleLoader::builder()
            .set_module_roots(options.get_module_roots().clone())
            .set_inputs(inputs)
            .set_factory(factory)
            .set_path_resolver(PathResolver::RELATIVE)
            .set_path_escaper(options.get_path_escaper())
            .build(),
    )
}

/// Starts parsing `inputs` that have no AST yet on worker threads, unless there is too little
/// to do or the machine is busy. Keeps the workers `start_early` started: inputs they do not
/// parse are parsed by the compiler.
pub(crate) fn start(compiler: &mut AbstractCompiler, inputs: &[CompilerInput]) {
    if compiler.preparser.as_ref().is_some_and(|p| p.early) {
        return;
    }
    finish(compiler);
    let mut configs = [None, None];
    let config_of = |compiler: &mut AbstractCompiler, context: ConfigContext| {
        Some(compiler.get_parser_config(context))
    };
    start_jobs(compiler, inputs, false, &mut configs, config_of);
}

/// Rust-only (performance divergence): starts parsing the externs and the inputs on worker
/// threads as soon as the compiler knows them and its options (`Compiler#initChunks`), so that the
/// workers parse while the compiler thread still initializes (input source maps) and loads the
/// externs; `parse_inputs` then finds parses that would otherwise only start there.
pub(crate) fn start_early(compiler: &mut AbstractCompiler) {
    if !*EARLY_PREPARSE || compiler.has_errors() {
        return;
    }
    finish(compiler);
    let unified = unified_preparse_mode() != UnifiedPreparseMode::Off;
    let deps = compiler.get_options().get_dependency_options();
    if !unified
        && deps.should_drop_moochers()
        && !deps.entry_points().is_empty()
        && !compiler.get_options().get_process_common_js_modules()
    {
        return;
    }
    let mut inputs = compiler.get_externs_in_order().to_vec();
    inputs.extend(compiler.get_inputs_in_order());
    let mut configs = [None, None];
    start_jobs(
        compiler,
        &inputs,
        true,
        &mut configs,
        |compiler, context| catch_unwind_quietly(|| compiler.uncached_parser_config(context)),
    );
}

fn start_jobs(
    compiler: &mut AbstractCompiler,
    inputs: &[CompilerInput],
    early: bool,
    configs: &mut [Option<Option<Config>>; 2],
    config_of: impl Fn(&mut AbstractCompiler, ConfigContext) -> Option<Config>,
) {
    if !*PARALLEL_ENABLED {
        return;
    }
    let unified = unified_preparse_mode() != UnifiedPreparseMode::Off;
    let cpus = available_cpus();
    let threads = cpus.min(MAX_THREADS);
    // ASTs that come from a TypedAST filesystem are not parsed.
    let min_inputs = if early && unified { 1 } else { 2 };
    if threads < 2
        || inputs.len() < min_inputs
        || compiler.has_typed_ast_filesystem()
        || machine_is_busy(cpus)
    {
        return;
    }
    let mut jobs = Vec::with_capacity(inputs.len());
    let mut job_of = IndexMap::<_, _>::default();
    let mut total_bytes: u64 = 0;
    let mut all_sized = true;
    let mut sizes: Vec<u64> = Vec::with_capacity(inputs.len());
    for input in inputs {
        if input.is_parsed() || job_of.contains_key(input) {
            continue;
        }
        let source_file = input.get_source_file();
        // JSON inputs are wrapped in `(...)` by `process_json_inputs` before parsing.
        if early && unified && source_file.get_name().ends_with(".json") {
            continue;
        }
        let (context, slot) = if source_file.is_extern() {
            (ConfigContext::EXTERNS, 1)
        } else {
            (ConfigContext::DEFAULT, 0)
        };
        let config = match &configs[slot] {
            Some(config) => config.clone(),
            None => {
                let config = config_of(compiler, context);
                configs[slot] = Some(config.clone());
                config
            }
        };
        let Some(config) = config else {
            continue;
        };
        if source_file.is_bundled_browser_extern()
            && source_file.has_bundled_extern_snapshot(&config)
        {
            continue;
        }
        // Rust-only (performance divergence): combine `can_be_read_again()` and on-disk byte-size
        // probing into a single `std::fs::metadata` syscall per file.
        if let Some(path) = source_file.file_read() {
            let Ok(meta) = std::fs::metadata(path) else {
                continue;
            };
            if !meta.is_file() {
                continue;
            }
            if all_sized {
                if !source_file.is_zip_entry() {
                    let len = meta.len();
                    sizes.push(len);
                    total_bytes = total_bytes.saturating_add(len);
                } else {
                    all_sized = false;
                }
            }
        } else {
            all_sized = false;
        }
        let kind = StaticSourceFile::get_kind(source_file);
        job_of.insert(input.clone(), jobs.len());
        jobs.push(Job {
            input: input.clone(),
            config,
            kind,
        });
    }
    if jobs.is_empty() || (!early && jobs.len() < 2) || (!unified && jobs.len() < 2) {
        return;
    }
    // Rust-only (performance divergence): avoid spawning background parse worker threads (and
    // their stacks/allocator heaps) when the total on-disk source volume is small (~< 200 KiB),
    // and scale worker count smoothly with source bytes up to `threads`. Unknown-size/in-memory
    // inputs fall back to the existing count-based behavior (except single-job or early-PRUNE
    // spawns, which strictly require known on-disk bytes >= 200 KiB).
    const MIN_PARALLEL_PARSE_BYTES: u64 = 200_000;
    const PARSE_BYTES_PER_WORKER: u64 = 128_000;
    let deps = compiler.get_options().get_dependency_options();
    let is_prune_early = early
        && deps.should_drop_moochers()
        && !deps.entry_points().is_empty()
        && !compiler.get_options().get_process_common_js_modules();
    let mut threads = threads;
    if all_sized {
        if total_bytes < MIN_PARALLEL_PARSE_BYTES {
            return;
        }
        if jobs.len() == 1 {
            threads = 1;
        } else {
            threads = threads.min(((total_bytes / PARSE_BYTES_PER_WORKER) as usize).max(2));
        }
    } else if jobs.len() < 2 || is_prune_early {
        return;
    }
    silence_worker_panics();
    let imports = ImportQueue::for_inputs(compiler, &jobs, threads);
    // On early PRUNE with more jobs than one wave, only run if entry points resolved to file
    // paths in `ImportQueue` so workers never speculatively parse hundreds of pruned inputs.
    if is_prune_early && jobs.len() > threads && imports.is_none() {
        return;
    }
    let order = if imports.is_none() && jobs.len() >= 4 {
        let size_of = |i: usize, job: &Job| {
            sizes.get(i).copied().unwrap_or_else(|| {
                std::fs::metadata(job.input.get_name())
                    .map(|m| m.len())
                    .unwrap_or(0)
            })
        };
        if jobs.len() <= threads.saturating_mul(2) {
            // Few large files (e.g. bundles-chunks): schedule largest files first so the
            // single-file critical path starts immediately.
            let mut large: Vec<(u64, usize)> = Vec::new();
            let mut rest: Vec<usize> = Vec::with_capacity(jobs.len());
            for (i, job) in jobs.iter().enumerate() {
                let size = size_of(i, job);
                if size >= 200_000 {
                    large.push((size, i));
                } else {
                    rest.push(i);
                }
            }
            large.sort_unstable_by_key(|&(sz, _)| std::cmp::Reverse(sz));
            let mut order = Vec::with_capacity(jobs.len());
            order.extend(large.into_iter().map(|(_, i)| i));
            order.extend(rest);
            order
        } else {
            // Many files (e.g. onlyoffice-cell): feed the main thread's consumer queue from
            // the front so `append_preparsed` pipelines continuously with worker parsing instead
            // of starving head files behind tail files and causing serial main-thread parses.
            // Externs go first (consumed first), then the head wave of code files, then any
            // giant tail stragglers (>= 800 KiB), then the rest in exact consumer order.
            let head_wave = threads.saturating_mul(3);
            let mut ext_jobs: Vec<usize> = Vec::new();
            let mut head_code: Vec<usize> = Vec::with_capacity(head_wave);
            let mut giant_tail: Vec<(u64, usize)> = Vec::new();
            let mut rest_code: Vec<usize> = Vec::with_capacity(jobs.len());
            for (i, job) in jobs.iter().enumerate() {
                if job.input.get_source_file().is_extern() {
                    ext_jobs.push(i);
                } else if head_code.len() < head_wave {
                    head_code.push(i);
                } else {
                    let size = size_of(i, job);
                    if size >= 800_000 {
                        giant_tail.push((size, i));
                    } else {
                        rest_code.push(i);
                    }
                }
            }
            giant_tail.sort_unstable_by_key(|&(sz, _)| std::cmp::Reverse(sz));
            let mut order = Vec::with_capacity(jobs.len());
            order.extend(ext_jobs);
            order.extend(head_code);
            order.extend(giant_tail.into_iter().map(|(_, i)| i));
            order.extend(rest_code);
            order
        }
    } else {
        (0..jobs.len()).collect()
    };
    let annotate_source_info = compiler_wants_srcinfo(compiler)
        && crate::source_information_annotator::parallel_srcinfo_mode()
            != crate::source_information_annotator::ParallelSrcInfoMode::Off;
    let regex_dep_loader = if early && unified {
        early_regex_dep_loader(compiler)
    } else {
        None
    };
    let job_count = jobs.len();
    let shared = Arc::new(Shared {
        imports,
        slots: (0..job_count)
            .map(|_| (Mutex::new(Slot::Waiting), Condvar::new()))
            .collect(),
        codes: (0..job_count).map(|_| Mutex::new(None)).collect(),
        dep_slots: (0..job_count).map(|_| Mutex::new(None)).collect(),
        annotate_source_info,
        regex_dep_loader,
        jobs,
        order,
        next: AtomicUsize::new(0),
        stop: AtomicBool::new(false),
    });
    // A worker that cannot be started leaves its share to the others or to the compiler.
    // Spawn dedicated OS threads rather than using the persistent output worker pool so their
    // mimalloc parse heaps are freed in `finish()` before typechecking and optimization passes
    // reach peak RSS.
    let workers = (0..threads.min(shared.jobs.len()))
        .filter_map(|_| {
            let shared = Arc::clone(&shared);
            worker_thread(THREAD_NAME).spawn(move || work(&shared)).ok()
        })
        .collect();
    compiler.preparser = Some(Preparser {
        shared,
        jobs: job_of,
        workers,
        early,
    });
}

/// Rust-only: whether other threads already keep the CPUs busy, so that parse workers would only
/// compete with them (and with each other) for CPUs and caches: at least half as many runnable
/// threads as the CPUs available to this process, not counting this one (Linux `/proc/loadavg`;
/// elsewhere never). Parsing on the compiler thread gives the same output.
fn machine_is_busy(cpus: usize) -> bool {
    machine_is_busy_excluding(cpus, 0)
}

fn machine_is_busy_excluding(cpus: usize, own_active: usize) -> bool {
    let own_active = own_active + HEAD_START_THREADS.load(Ordering::Relaxed);
    !*PARALLEL_FORCED
        && runnable_threads()
            .is_some_and(|running| running.saturating_sub(1 + own_active) * 2 >= cpus)
}

// Rust-only (performance divergence): Linux reports the runnable count before
// the slash in field four. Read only the prefix we need. Reading this virtual
// file to EOF allocates a string and performs extra reads on every budget check.
fn runnable_threads() -> Option<usize> {
    use std::io::Read;
    let mut buf = [0; 128];
    let n = std::fs::File::open("/proc/loadavg")
        .ok()?
        .read(&mut buf)
        .ok()?;
    let loadavg = std::str::from_utf8(&buf[..n]).ok()?;
    let (running, _) = loadavg.split_ascii_whitespace().nth(3)?.split_once('/')?;
    running.parse().ok()
}

fn work(shared: &Shared) {
    // Rust-only (performance divergence): keep one thread-local string-pool cache across all jobs
    // on this worker instead of creating and dropping an empty cache for every parsed file.
    closure_rhino::rhino_string_pool::RhinoStringPool::with_thread_cache(|| {
        let mut configs: Vec<(Config, Config)> = Vec::new();
        let mut regex_state = shared.regex_dep_loader.as_ref().map(|loader| {
            let recorder = Arc::new(Mutex::new(RecordingDepErrorManager { errors: Vec::new() }));
            let shared_em: crate::deps::js_file_line_parser::SharedErrorManager = recorder.clone();
            let mut parser = crate::deps::js_file_regex_parser::JsFileRegexParser::new(shared_em);
            parser
                .set_module_loader(loader.clone())
                .set_include_goog_base(true);
            (parser, recorder)
        });
        while !shared.stop.load(Ordering::Relaxed) {
            let i = if let Some(imports) = &shared.imports {
                let Some(i) = imports.next(&shared.stop) else {
                    break;
                };
                i
            } else {
                let pos = shared.next.fetch_add(1, Ordering::Relaxed);
                let Some(&i) = shared.order.get(pos) else {
                    break;
                };
                i
            };
            let Some(job) = shared.jobs.get(i) else {
                break;
            };
            let (slot, ready) = &shared.slots[i];
            {
                let mut slot = slot.lock().unwrap();
                if !matches!(*slot, Slot::Waiting) {
                    continue; // The compiler parses it itself.
                }
                *slot = Slot::Parsing;
            }
            let _active = ActivePreparseGuard::enter();
            let parsed = catch_unwind_quietly(|| {
                let parsed = parse(
                    job,
                    &mut configs,
                    shared.annotate_source_info,
                    Some(&shared.codes[i]),
                    regex_state.as_mut(),
                    Some(&shared.dep_slots[i]),
                )?;
                if let Some(imports) = &shared.imports {
                    imports.follow(job.input.get_name(), &parsed);
                }
                Some(parsed)
            })
            .flatten()
            .map(Box::new);
            *slot.lock().unwrap() = Slot::Parsed(parsed);
            ready.notify_all();
        }
    });
}

/// `finish`, unless `start_early` started the workers (`parse_inputs` after the externs).
pub(crate) fn finish_unless_early(compiler: &mut AbstractCompiler) {
    if !compiler.preparser.as_ref().is_some_and(|p| p.early) {
        finish(compiler);
    }
}

/// Stops the workers and drops what they parsed and the compiler did not take.
pub(crate) fn finish(compiler: &mut AbstractCompiler) {
    if let Some(mut preparser) = compiler.preparser.take() {
        let workers = std::mem::take(&mut preparser.workers);
        drop(preparser);
        for worker in workers {
            let _ = worker.join();
        }
    }
}

// port: CompilerInput.JsAst#parse (the ParserRunner call, into an arena of its own)
fn parse(
    job: &Job,
    configs: &mut Vec<(Config, Config)>,
    annotate_source_info: bool,
    code_slot: Option<&Mutex<Option<JsString>>>,
    regex_state: Option<&mut (
        crate::deps::js_file_regex_parser::JsFileRegexParser,
        Arc<Mutex<RecordingDepErrorManager>>,
    )>,
    dep_slot: Option<&Mutex<Option<PrebuiltDepInfo>>>,
) -> Option<Preparsed> {
    let source_file = job.input.get_source_file();
    let was_in_memory = source_file.has_source_in_memory();
    let source_code = source_file.read_source_uncached().ok()?;
    let is_text = matches!(source_code, crate::source_file::SourceCode::Text(_));
    let bundled_dep = source_file.bundled_dependency_info(&source_code);
    let code = source_code.into_text();
    let from_uncached_load = !was_in_memory && is_text && !source_file.has_source_in_memory();
    if let Some(slot) = code_slot
        && unified_preparse_mode() != UnifiedPreparseMode::Off
    {
        *slot.lock().unwrap() = Some(code.clone());
    }
    // Rust-only (performance divergence): compute regex DependencyInfo BEFORE full JS parsing so
    // `prebuild_dependency_info_parallel` on the compiler thread hits `dep_slots` immediately
    // even while the worker is still mid-parse.
    if let (Some((parser, recorder)), Some(dep_slot)) = (regex_state, dep_slot)
        && !source_file.is_extern()
    {
        recorder.lock().unwrap().errors.clear();
        let info = if let Some(info) = bundled_dep {
            info
        } else {
            parser.parse_file(job.input.get_name(), job.input.get_name(), code.clone())
        };
        let errs = std::mem::take(&mut recorder.lock().unwrap().errors);
        *dep_slot.lock().unwrap() = Some((info, true, errs));
    }
    let mut ast = Ast::new_for_preparse();
    // Rust-only (performance divergence): room for the nodes the parse of a large file makes
    // (see `Ast::estimated_parse_nodes`, and a fifth more: one file can be denser than the
    // program); only capacity changes. A small file's arena grows as before (see
    // `MIN_RESERVED_PREPARSE_NODES`).
    let nodes = Ast::estimated_parse_nodes(code.length());
    if nodes >= MIN_RESERVED_PREPARSE_NODES {
        ast.reserve_nodes(nodes + nodes / 5);
    }
    let index = configs
        .iter()
        .position(|(config, _)| *config == job.config)
        .unwrap_or_else(|| {
            configs.push((job.config.clone(), job.config.unshared_copy()));
            configs.len() - 1
        });
    let unshared_config = &configs[index].1;
    let mut errors = crate::rhino_error_reporter::RecordingErrorHandler::default();
    let mut reporter = crate::rhino_error_reporter::RhinoErrorReporter::for_old_rhino(&mut errors);
    let result = ParserRunner::try_parse(
        &mut ast,
        job.input.get_source_file_arc(),
        code.clone(),
        unshared_config,
        &mut reporter,
    )
    .ok()?;
    let mut srcinfo_annotated = false;
    if annotate_source_info
        && !source_file.is_extern()
        && let Some(script) = result.ast
        && !script
            .get_jsdoc_info(&ast)
            .is_some_and(|info| info.is_externs())
    {
        crate::source_information_annotator::SourceInformationAnnotator::annotate_ast(
            &mut ast, script,
        );
        srcinfo_annotated = true;
    }
    Some(Preparsed {
        ast,
        result,
        errors: errors.errors,
        code,
        from_uncached_load,
        srcinfo_annotated,
    })
}

/// Rust-only (performance divergence): returns the `JsString` already loaded by a preparse worker
/// for `input`, if any, so `prebuild_dependency_info_parallel` and `generate_dependency_info`
/// avoid a second disk read and UTF-16 decode.
pub(crate) fn get_loaded_code(
    compiler: &AbstractCompiler,
    input: &CompilerInput,
) -> Option<JsString> {
    if unified_preparse_mode() == UnifiedPreparseMode::Off {
        return None;
    }
    let preparser = compiler.preparser.as_ref()?;
    let &i = preparser.jobs.get(input)?;
    preparser.shared.codes[i].lock().unwrap().clone()
}

/// Rust-only (performance divergence): takes any `SimpleDependencyInfo` precomputed by a
/// `start_early` worker for `input`.
pub(crate) fn take_dep_info(
    compiler: &AbstractCompiler,
    input: &CompilerInput,
) -> Option<PrebuiltDepInfo> {
    if unified_preparse_mode() == UnifiedPreparseMode::Off {
        return None;
    }
    let preparser = compiler.preparser.as_ref()?;
    let &i = preparser.jobs.get(input)?;
    preparser.shared.dep_slots[i].lock().unwrap().take()
}

/// Rust-only (performance divergence): takes the preparsed AST AND its decoded `JsString` for
/// `input` when the `SourceFile` has no in-memory code and the worker loaded it uncached,
/// avoiding a second disk read, second UTF-16 decode, and O(N) string compare.
pub(crate) fn take_unified(
    compiler: &mut AbstractCompiler,
    input: &CompilerInput,
    config: &Config,
) -> Option<(ParseResult, Vec<JSError>, JsString, bool)> {
    if unified_preparse_mode() == UnifiedPreparseMode::Off {
        return None;
    }
    let wants_srcinfo = compiler_wants_srcinfo(compiler);
    let preparser = compiler.preparser.as_ref()?;
    let i = *preparser.jobs.get(input)?;
    let job = &preparser.shared.jobs[i];
    let kind = StaticSourceFile::get_kind(input.get_source_file());
    if job.config != *config || job.kind != kind {
        return None;
    }
    let (slot, ready) = &preparser.shared.slots[i];
    let mut slot = slot.lock().unwrap();
    while matches!(*slot, Slot::Parsing) {
        slot = ready.wait(slot).unwrap();
    }
    match &*slot {
        Slot::Parsed(Some(preparsed)) => {
            if !preparsed.from_uncached_load
                || preparsed.code.as_units().first() == Some(&0xfeff)
                || (preparsed.srcinfo_annotated && !wants_srcinfo)
            {
                // Leave the slot intact for the normal `read_source()` + `take()` path.
                return None;
            }
        }
        Slot::Waiting => {
            // No worker started it yet; claim it so a worker doesn't race the main thread.
            *slot = Slot::Taken;
            return None;
        }
        Slot::Parsed(None) | Slot::Taken | Slot::Parsing => return None,
    }
    let Slot::Parsed(Some(preparsed)) = std::mem::replace(&mut *slot, Slot::Taken) else {
        unreachable!();
    };
    drop(slot);
    *preparser.shared.codes[i].lock().unwrap() = None;
    let map = compiler.ast.append_preparsed(preparsed.ast);
    let mut result = preparsed.result;
    result.ast = result.ast.map(|root| map.map(root));
    Some((
        result,
        preparsed.errors,
        preparsed.code,
        preparsed.srcinfo_annotated,
    ))
}

/// The preparsed AST of `input`, moved into the compiler's arena, with the errors its parse
/// reported, if `input` was preparsed with this `config`, its current source kind and `code`.
pub(crate) fn take(
    compiler: &mut AbstractCompiler,
    input: &CompilerInput,
    config: &Config,
    code: &JsString,
) -> Option<(ParseResult, Vec<JSError>, bool)> {
    let wants_srcinfo = compiler_wants_srcinfo(compiler);
    let preparser = compiler.preparser.as_ref()?;
    let i = *preparser.jobs.get(input)?;
    let job = &preparser.shared.jobs[i];
    let kind = StaticSourceFile::get_kind(input.get_source_file());
    if job.config != *config || job.kind != kind {
        return None;
    }
    let (slot, ready) = &preparser.shared.slots[i];
    let mut slot = slot.lock().unwrap();
    while matches!(*slot, Slot::Parsing) {
        slot = ready.wait(slot).unwrap();
    }
    // Waiting: no worker has started it, so the compiler parses it now.
    let Slot::Parsed(preparsed) = std::mem::replace(&mut *slot, Slot::Taken) else {
        return None;
    };
    drop(slot);
    *preparser.shared.codes[i].lock().unwrap() = None;
    let preparsed = preparsed?;
    if (!preparsed.code.ptr_eq(code) && preparsed.code != *code)
        || (preparsed.srcinfo_annotated && !wants_srcinfo)
    {
        return None;
    }
    let map = compiler.ast.append_preparsed(preparsed.ast);
    let mut result = preparsed.result;
    result.ast = result.ast.map(|root| map.map(root));
    Some((result, preparsed.errors, preparsed.srcinfo_annotated))
}

/// A panic on a worker only means that the compiler parses that input itself (and meets the
/// same panic there, reported as usual), so the panic hook stays silent for workers.
fn silence_worker_panics() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            if std::thread::current().name() != Some(THREAD_NAME)
                && !QUIET_PANICS.with(std::cell::Cell::get)
            {
                previous(info);
            }
        }));
    });
}

thread_local! {
    /// Whether the current thread is inside `catch_unwind_quietly`.
    static QUIET_PANICS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Rust-only (performance divergence): runs `f` and returns `None` if it panics, without the
/// panic hook printing anything. For read-only work on the worker threads of an intra-pass
/// parallel section whose caller then does that work itself on the compiler thread (where the
/// same panic surfaces as usual, at the point the Java pass would throw).
pub(crate) fn catch_unwind_quietly<R>(f: impl FnOnce() -> R) -> Option<R> {
    silence_worker_panics();
    let was_quiet = QUIET_PANICS.with(|quiet| quiet.replace(true));
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
    QUIET_PANICS.with(|quiet| quiet.set(was_quiet));
    result.ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compiler_options::{CompilerOptions, LanguageMode};
    use crate::dependency_options::DependencyOptions;
    use crate::module_identifier::ModuleIdentifier;
    use crate::source_file::SourceFile;

    #[test]
    fn a_long_pass_starts_one_thread_below_the_volume_that_any_analysis_asks_for() {
        let threads = |chars: usize| {
            let (per_thread, most) = long_pass_budget(chars);
            // As `parallel_thread_count_for_chars` divides on a machine with many processors.
            if chars < 2 * per_thread {
                1
            } else {
                (chars / per_thread).min(most)
            }
        };
        assert_eq!(threads(0), 1);
        assert_eq!(threads(LONG_PASS_MIN_CHARS - 1), 1);
        assert_eq!(threads(LONG_PASS_MIN_CHARS), 2);
        assert_eq!(threads(999_999), 2);
        assert_eq!(threads(1_000_000), 2);
        assert_eq!(threads(1_500_000), 3);
        assert_eq!(threads(10_000_000), 8);
    }

    fn job(config: &Config, name: &str, text: &str) -> Job {
        let input = CompilerInput::new(SourceFile::from_code(name, text));
        Job {
            kind: StaticSourceFile::get_kind(input.get_source_file()),
            input,
            config: config.clone(),
        }
    }

    #[test]
    fn workers_follow_imports_and_reexports_once() {
        let mut compiler = Compiler::new();
        let mut options = CompilerOptions::new();
        options.set_language_in(LanguageMode::ECMASCRIPT_NEXT);
        options.set_dependency_options(DependencyOptions::prune_for_entry_points([
            ModuleIdentifier::for_file("./src/main"),
        ]));
        compiler.init_options(options);
        let config = compiler.get_parser_config(ConfigContext::DEFAULT);
        let jobs = [
            job(
                &config,
                "src/main.js",
                "import './lib/a'; export * from './b.js';",
            ),
            job(
                &config,
                "src/lib/a.js",
                "import '../main.js'; import '../b.js';",
            ),
            job(&config, "src/b.js", "export default 1;"),
            job(&config, "src/unused.js", "throw 2;"),
        ];
        let queue = ImportQueue::for_inputs(&compiler, &jobs, 2).unwrap();
        let stop = AtomicBool::new(false);
        let mut configs = Vec::new();
        for expected in 0..3 {
            assert_eq!(queue.state.lock().unwrap().pending.front(), Some(&expected));
            let i = queue.next(&stop).unwrap();
            queue.follow(
                jobs[i].input.get_name(),
                &parse(&jobs[i], &mut configs, false, None, None, None).unwrap(),
            );
        }
        let state = queue.state.lock().unwrap();
        assert!(state.pending.is_empty());
        assert!(!state.seen[3]);
        assert!(ImportQueue::for_inputs(&compiler, &jobs, jobs.len()).is_none());
    }

    #[test]
    fn a_source_edit_invalidates_a_finished_worker_parse() {
        let mut compiler = Compiler::new();
        compiler.init_compiler_options_if_testing();
        let config = compiler.get_parser_config(ConfigContext::DEFAULT);
        let job = job(&config, "input.js", "var oldCode;");
        let input = job.input.clone();
        let parsed = parse(&job, &mut Vec::new(), false, None, None, None).unwrap();
        compiler.preparser = Some(Preparser {
            shared: Arc::new(Shared {
                jobs: vec![job],
                order: vec![0],
                next: AtomicUsize::new(1),
                imports: None,
                stop: AtomicBool::new(false),
                slots: vec![(
                    Mutex::new(Slot::Parsed(Some(Box::new(parsed)))),
                    Condvar::new(),
                )],
                codes: vec![Mutex::new(None)],
                dep_slots: vec![Mutex::new(None)],
                annotate_source_info: false,
                regex_dep_loader: None,
            }),
            jobs: [(input.clone(), 0)].into_iter().collect(),
            workers: Vec::new(),
            early: false,
        });
        input.get_source_file().set_code_deprecated("var newCode;");
        let current = input.get_source_file().get_code().unwrap();
        let count = compiler.node_count();
        assert!(take(&mut compiler, &input, &config, &current).is_none());
        assert_eq!(compiler.node_count(), count);
        finish(&mut compiler);
    }
}
