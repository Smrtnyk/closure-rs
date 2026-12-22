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

//! Rust-only, not in Java (crates/DESIGN.md, "Performance divergences"): syntactic scopes are
//! reused across passes.
//!
//! Java's `SyntacticScopeCreator` scans a scope root anew every time a pass asks for its scope,
//! and the garbage collector frees the scopes after the pass; a compilation of a large bundle
//! creates hundreds of thousands of scopes this way, most of them for code no pass has changed
//! since the previous scan. Here a scope made by a `SyntacticScopeCreator` with the default
//! redeclaration handler (which has no effects), or with another handler that the scan did not
//! call, is remembered by its root node and handed out again (to a creator with another handler
//! only when its scan called no handler, so that the handler would not have been called) while
//!
//! - nothing in the code it was scanned from has changed: the AST records every node whose
//!   children, token or string change (`Ast::track_changes`), whether or not a pass reports the
//!   change to the compiler, and no such node lies in the root's change scope (the function or
//!   script around it, or every script for a global scope) since the scan; the root is still in
//!   the same script, of the same kind (a function or class expression or not, a function body
//!   or not), and each declared name is still that of its NAME node, which is still in the tree
//!   (a function declaration's name lies in the function's change scope, not in the declaring
//!   scope's);
//! - nobody has declared or undeclared a name in it since (`note_mutation` evicts it);
//! - it was not handed out yet in the current pass: within a pass every request makes a new
//!   scope, as in Java, so a pass never sees one scope object where Java has two;
//! - it had a parent and one is requested (a scope of an unchanged function whose enclosing scope
//!   was scanned anew, or that lies at another depth now), or neither; it is moved to the
//!   requested parent, at the depth below it. A kept scope is handed out only through `reuse`,
//!   after its parent, so no pass sees a depth from before such a move.
//!
//! In a function's change scope, a change makes only the scopes stale whose scan could see it
//! (`stamp_declaration_change`): a scan reads the statement lists of blocks and control
//! structures, declarations with their binding patterns, parameter lists, and the names of
//! functions and classes, never what lies inside an expression. In a script's change scope every
//! change counts.
//!
//! The scope's contents are then exactly what a new scan would produce. A scope's vars hold no
//! state that passes change (their constness, types and references are read from the AST or kept
//! by the passes themselves), so a reused scope behaves as a new one. Setting
//! `CLOSURE_RS_SCOPE_CACHE=off` makes every request scan anew; `CLOSURE_RS_SCOPE_CACHE=verify`
//! scans anew on every reuse too and panics when the two scopes differ.
//! `CLOSURE_RS_SCOPE_DECLARATION_STAMPS=off` makes every change in a function's change scope count
//! and moves a scope only to a parent at the depth of its old one;
//! `CLOSURE_RS_SCOPE_REDECLARATION_FREE_REUSE=off` keeps creators with a handler of their own out
//! of the cache.

use crate::{
    abstract_compiler::AbstractCompiler,
    compiler_input::CompilerInput,
    node_util::NodeUtil,
    scope::{RescannedVar, ScopeId},
    var::VarId,
};
use closure_rhino::{
    fast_hash::{IndexMap, IndexSet, LookupMap},
    js_string::JsString,
    node::{Ast, AstChangeCursor, NodeId},
    token::Token,
};
use std::{
    collections::VecDeque,
    num::NonZeroU32,
    ops::Range,
    sync::{Arc, LazyLock},
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Off,
    On,
    Verify,
}

static MODE: LazyLock<Mode> =
    LazyLock::new(
        || match std::env::var("CLOSURE_RS_SCOPE_CACHE").as_deref() {
            Ok("off") => Mode::Off,
            Ok("verify") => Mode::Verify,
            _ => Mode::On,
        },
    );

/// Whether creators with a redeclaration handler of their own reuse and keep scopes whose scan
/// called no handler (`SyntacticScopeCreator::default_handler`).
pub(crate) static REDECLARATION_FREE_REUSE: LazyLock<bool> = LazyLock::new(|| {
    std::env::var("CLOSURE_RS_SCOPE_REDECLARATION_FREE_REUSE").as_deref() != Ok("off")
});

/// Whether only the changes a scan can see make the scopes of a function stale (see
/// `stamp_declaration_change`), and a scope may move to a parent at another depth.
static DECLARATION_STAMPS: LazyLock<bool> =
    LazyLock::new(|| std::env::var("CLOSURE_RS_SCOPE_DECLARATION_STAMPS").as_deref() != Ok("off"));

/// `CLOSURE_RS_COARSE_CHANGE_ROUNDS`, see `SyntacticScopeCache::drain_changes_coarsely`.
static COARSE_ROUNDS: LazyLock<Mode> =
    LazyLock::new(
        || match std::env::var("CLOSURE_RS_COARSE_CHANGE_ROUNDS").as_deref() {
            Ok("off") => Mode::Off,
            Ok("verify") => Mode::Verify,
            _ => Mode::On,
        },
    );

/// Whether `changes` to the tree are so many for its `nodes` (without those of the bundled
/// externs) that hardly a function is without one.
fn is_coarse_enough(changes: usize, nodes: usize) -> bool {
    changes >= 64 && changes >= nodes / 16
}

/// Rust-only (performance divergence): calls `stamp` with every scope root whose scan can see the
/// change recorded at `n` (to its children, token or string), so that only the scopes of these
/// roots become stale. `stamp` returns `true` when the root was newly stamped in this round and
/// `false` if it was already stamped (in which case every enclosing scope root reachable from it
/// was already stamped too, so the walk stops immediately).
///
/// A scan (`ScopeScanner`) starts at a scope root and reads the children of statement blocks and
/// control structures, declarations (`var`, `let`, `const`, `import`, `export`, `catch`) with the
/// targets of their binding patterns, parameter lists, and the first child (the name) of functions
/// and classes; of other nodes it reads only the token, and the string of a name only where it is
/// declared. A change at `n` is seen when the scan reads `n`'s children or string and reaches `n`
/// from its root through nodes it reads;
/// every scope root on that path is stamped, which also covers the hoisting of `var` into a
/// function body from nested blocks. A token change is recorded at the parent too, so it needs no
/// reading of `n`'s token. When an edit moves `n` out of what a scan reads, the edit is recorded at
/// a node on the old path, and the topmost such node is still reached from the root. A function's
/// body reads the function's parameters (`ScopeScanner::is_shadowing_allowed`), so a stamp of a
/// function stamps its body. A function or class declaration's name is read by the enclosing scope
/// too, which is checked on reuse instead (`ScopeId::declared_names_unchanged`) for a function,
/// whose name is in its own change scope.
/// Rust-only (performance divergence): single-byte token classification table for
/// `stamp_declaration_change`, replacing multi-way `matches!` switches on every changed node and
/// ancestor with one L1 table lookup.
const DC_SCOPE_ROOT: u8 = 1 << 0;
const DC_STMT_LIST: u8 = 1 << 1;
const DC_DECL_LIST: u8 = 1 << 2;
const DC_READS_FIRST: u8 = 1 << 3;
const DC_READS_LAST: u8 = 1 << 4;
const DC_NAME: u8 = 1 << 5;

const DECL_TOKEN_CLASS: [u8; 256] = {
    let mut t = [0u8; 256];
    // Scope roots.
    t[Token::FUNCTION as usize] |= DC_SCOPE_ROOT;
    t[Token::CLASS as usize] |= DC_SCOPE_ROOT | DC_READS_FIRST;
    t[Token::BLOCK as usize] |= DC_SCOPE_ROOT | DC_STMT_LIST;
    t[Token::FOR as usize] |= DC_SCOPE_ROOT | DC_STMT_LIST;
    t[Token::FOR_IN as usize] |= DC_SCOPE_ROOT | DC_STMT_LIST;
    t[Token::FOR_OF as usize] |= DC_SCOPE_ROOT | DC_STMT_LIST;
    t[Token::FOR_AWAIT_OF as usize] |= DC_SCOPE_ROOT | DC_STMT_LIST;
    t[Token::SWITCH_BODY as usize] |= DC_SCOPE_ROOT | DC_STMT_LIST;
    t[Token::MODULE_BODY as usize] |= DC_SCOPE_ROOT | DC_STMT_LIST;
    t[Token::SCRIPT as usize] |= DC_SCOPE_ROOT | DC_STMT_LIST;
    t[Token::ROOT as usize] |= DC_SCOPE_ROOT | DC_STMT_LIST;
    t[Token::MEMBER_FIELD_DEF as usize] |= DC_SCOPE_ROOT;
    t[Token::COMPUTED_FIELD_DEF as usize] |= DC_SCOPE_ROOT;

    // Non-scope-root statement lists (`NodeUtil::is_shallow_statement_tree`).
    t[Token::DO as usize] |= DC_STMT_LIST;
    t[Token::WHILE as usize] |= DC_STMT_LIST;
    t[Token::WITH as usize] |= DC_STMT_LIST;
    t[Token::IF as usize] |= DC_STMT_LIST;
    t[Token::LABEL as usize] |= DC_STMT_LIST;
    t[Token::TRY as usize] |= DC_STMT_LIST;
    t[Token::CATCH as usize] |= DC_STMT_LIST;
    t[Token::SWITCH as usize] |= DC_STMT_LIST;
    t[Token::CASE as usize] |= DC_STMT_LIST;
    t[Token::DEFAULT_CASE as usize] |= DC_STMT_LIST;

    // Declarations and binding patterns (`NodeUtil::visit_lhs_nodes_in_node`).
    t[Token::VAR as usize] |= DC_DECL_LIST;
    t[Token::LET as usize] |= DC_DECL_LIST;
    t[Token::CONST as usize] |= DC_DECL_LIST;
    t[Token::IMPORT as usize] |= DC_DECL_LIST;
    t[Token::IMPORT_SPECS as usize] |= DC_DECL_LIST;
    t[Token::EXPORT as usize] |= DC_DECL_LIST;
    t[Token::ARRAY_PATTERN as usize] |= DC_DECL_LIST;
    t[Token::OBJECT_PATTERN as usize] |= DC_DECL_LIST;
    t[Token::PARAM_LIST as usize] |= DC_DECL_LIST;

    // Reads first child only.
    t[Token::DESTRUCTURING_LHS as usize] |= DC_READS_FIRST;
    t[Token::DEFAULT_VALUE as usize] |= DC_READS_FIRST;
    t[Token::ITER_REST as usize] |= DC_READS_FIRST;
    t[Token::OBJECT_REST as usize] |= DC_READS_FIRST;
    t[Token::CAST as usize] |= DC_READS_FIRST;

    // Reads last child only.
    t[Token::STRING_KEY as usize] |= DC_READS_LAST;
    t[Token::COMPUTED_PROP as usize] |= DC_READS_LAST;
    t[Token::IMPORT_SPEC as usize] |= DC_READS_LAST;

    // Names.
    t[Token::NAME as usize] |= DC_NAME;
    t[Token::IMPORT_STAR as usize] |= DC_NAME;
    t
};

#[inline(always)]
fn decl_token_class(token: Token) -> u8 {
    DECL_TOKEN_CLASS.get(token as usize).copied().unwrap_or(0)
}

/// `stamp_declaration_change` as `record_changes` does it, for tests and `verify`.
fn stamp_declaration_change_with_token(
    ast: &Ast,
    n: NodeId,
    mut token: Token,
    mut cls: u8,
    mut stamp: impl FnMut(NodeId) -> bool,
) {
    let mut current = n;
    if (cls & DC_NAME) != 0 {
        let Some(parent) = n.get_parent(ast) else {
            return;
        };
        let parent_token = parent.get_token(ast);
        let pcls = decl_token_class(parent_token);
        if pcls == 0 {
            return;
        }
        let ok = if (pcls & DC_DECL_LIST) != 0 {
            true
        } else if parent_token == Token::CATCH {
            parent.get_first_child(ast) == Some(n)
        } else if (pcls & DC_STMT_LIST) != 0 {
            // A name directly in a statement (an `if` condition, a `for-in` target) declares
            // nothing; only a `catch` declares its first child.
            false
        } else if (pcls & DC_READS_FIRST) != 0 {
            parent.get_first_child(ast) == Some(n)
        } else if (pcls & DC_READS_LAST) != 0 {
            parent.get_last_child(ast) == Some(n)
        } else if parent_token == Token::FUNCTION {
            // The name and the parameters; the body is a scope root of its own.
            parent.get_last_child(ast) != Some(n)
        } else {
            false
        };
        if !ok {
            return;
        }
        current = parent;
        token = parent_token;
        cls = pcls;
    }
    loop {
        if (cls & DC_SCOPE_ROOT) != 0 {
            if !stamp(current) {
                return;
            }
            if token == Token::FUNCTION {
                if let Some(body) = current.get_last_child(ast) {
                    let _ = stamp(body);
                }
                // Above lies another change scope.
                return;
            }
        }
        let Some(parent) = current.get_parent(ast) else {
            return;
        };
        let parent_token = parent.get_token(ast);
        let pcls = decl_token_class(parent_token);
        let reads = if (pcls & (DC_STMT_LIST | DC_DECL_LIST)) != 0 {
            true
        } else if (pcls & DC_READS_FIRST) != 0 {
            parent.get_first_child(ast) == Some(current)
        } else if (pcls & DC_READS_LAST) != 0 {
            parent.get_last_child(ast) == Some(current)
        } else if parent_token == Token::FUNCTION {
            parent.get_last_child(ast) != Some(current)
        } else {
            false
        };
        if !reads {
            return;
        }
        current = parent;
        token = parent_token;
        cls = pcls;
    }
}

/// Where a scope root is, which decides the scope's contents together with the code inside the
/// root's change scope.
pub(crate) struct ScopeContext {
    /// The script holding the root (the root itself for a script); None for a ROOT node.
    script: Option<NodeId>,
    /// The function or script whose change scope holds the code scanned for the scope; None for
    /// a ROOT node, whose scope covers the top level of every script below it.
    change_root: Option<NodeId>,
    /// FUNCTION: a function expression; CLASS: a class expression; BLOCK: a function body or
    /// class static block.
    kind: bool,
    /// For a ROOT node: the scripts below it.
    scripts: Option<Box<[NodeId]>>,
}

impl ScopeContext {
    /// Whether the scope is a global scope rooted at a ROOT node.
    pub(crate) fn is_global_root(&self) -> bool {
        self.scripts.is_some()
    }

    /// Rust-only (performance divergence): enclosing `SCRIPT` already located by
    /// `ScopeContext::of`, reused by `ScopeScanner` so `populate` avoids a second parent walk for
    /// `NodeUtil::get_input_id`.
    #[inline]
    pub(crate) fn script(&self) -> Option<NodeId> {
        self.script
    }

    /// The context of a scope rooted at `root`, or None when scopes of `root` are not kept (the
    /// cache is off, or the root is not in a script).
    pub(crate) fn of(
        compiler: &mut AbstractCompiler,
        root: NodeId,
        parent: Option<ScopeId>,
    ) -> Option<Self> {
        if *MODE == Mode::Off {
            return None;
        }
        compiler.ast.track_changes();
        SyntacticScopeCache::record_changes(compiler);
        if root.is_root(compiler) {
            let mut scripts = Vec::new();
            let mut child = root.get_first_child(compiler);
            while let Some(current) = child {
                if current.is_root(compiler) {
                    let mut script = current.get_first_child(compiler);
                    while let Some(s) = script {
                        scripts.push(s);
                        script = s.get_next(compiler);
                    }
                } else {
                    scripts.push(current);
                }
                child = current.get_next(compiler);
            }
            return Some(Self {
                script: None,
                change_root: None,
                kind: false,
                scripts: Some(scripts.into_boxed_slice()),
            });
        }
        // Rust-only (performance divergence): when the parent scope's context was verified in
        // this exact AST change round, stop walking parents once we reach the parent scope root.
        let parent_hint = parent.and_then(|parent_scope| {
            let cache = &compiler.syntactic_scope_cache;
            let current_tag = cache.round.wrapping_add(1);
            let entry = cache.entries.get(parent_scope.index())?;
            if entry.context_tag == current_tag
                && let (Some(script), Some(change_root)) = (entry.script, entry.change_root)
            {
                Some((parent_scope.get_root_node(compiler), script, change_root))
            } else {
                None
            }
        });
        let mut change_root = None;
        let mut script = None;
        let mut node = Some(root);
        while let Some(current) = node {
            if current.is_script(compiler) {
                script = Some(current);
                break;
            }
            if let Some((parent_root, parent_script, parent_change_root)) = parent_hint
                && current == parent_root
            {
                script = Some(parent_script);
                if change_root.is_none() {
                    change_root = Some(parent_change_root);
                }
                break;
            }
            if change_root.is_none() && current.is_function(compiler) {
                change_root = Some(current);
            }
            node = current.get_parent(compiler);
        }
        let script = script?;
        let kind = if root.is_function(compiler) {
            NodeUtil::is_function_expression(compiler, root)
        } else if root.is_class(compiler) {
            NodeUtil::is_class_expression(compiler, root)
        } else if root.is_block(compiler) {
            NodeUtil::is_function_block(compiler, root)
                || NodeUtil::is_class_static_block(compiler, root)
        } else {
            false
        };
        Some(Self {
            script: Some(script),
            change_root: Some(change_root.unwrap_or(script)),
            kind,
            scripts: None,
        })
    }
}

/// See `SyntacticScopeCache::copy_handed_out_global`.
static GLOBAL_SCOPE_COPY: LazyLock<bool> =
    LazyLock::new(|| std::env::var("CLOSURE_RS_GLOBAL_SCOPE_COPY").as_deref() != Ok("off"));

/// The bookkeeping of a kept scope.
#[derive(Clone, Copy, Default)]
struct Entry {
    /// The `scan_round` when the scope was scanned.
    scanned_at: u32,
    /// The pass, or round of a pass (`Compiler::scope_handout_round`), that last received the scope.
    handed_out_in: i32,
    /// `cache.round.wrapping_add(1)` when `script` and `change_root` were last verified; 0 = none.
    context_tag: u32,
    script: Option<NodeId>,
    change_root: Option<NodeId>,
    kind: bool,
    /// Whether the scope declares the name of a function declaration, which lies in the
    /// function's change scope rather than in the scope's (`ScopeId::declared_names_unchanged`).
    declares_functions: bool,
    /// Whether the scan called the redeclaration handler.
    redeclared: bool,
}

/// A declaration that a scan of the top level of a script makes in a global scope (see
/// `ScopeScanner::scan_script`).
#[derive(PartialEq, Eq)]
pub(crate) enum ScriptDeclaration {
    /// `declareVar(scope, name)`; `parent` is the name node's parent when scanned.
    Name {
        name: NodeId,
        parent: Option<NodeId>,
    },
    /// `declareImplicitGoogNamespaceFromCall(scope, exprCall)`.
    GoogNamespace(NodeId),
}

/// Rust-only (performance divergence): the deep change stamps of a node and its whole subtree,
/// including any functions nested inside it (`SyntacticScopeCache::deep_function_stamp`).
/// Maintained in O(1) per lookup in a dense node column by propagating `structural` and `flags`
/// up ancestor links in `record_changes` (stopping when an ancestor already carries the current
/// round).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct DeepFunctionStamp {
    structural: u32,
    flags: u32,
}
impl DeepFunctionStamp {
    /// Rust-only (performance divergence): whether no structural AST edit occurred in the
    /// subtree (ignoring in-place flag updates such as `SIDE_EFFECT_FLAGS`).
    #[inline]
    pub(crate) fn structural_eq(self, other: Self) -> bool {
        self.structural == other.structural
    }
}

/// Rust-only (performance divergence): rolling log of stamped change-scope roots (`FUNCTION`,
/// `SCRIPT`, `ROOT`, or parentless nodes) by round, so `nodes_changed_since` answers recent
/// queries in O(log N + changed roots) instead of scanning the entire node arena.
const ROOT_LOG_CAP: usize = 1 << 18;

#[derive(Default)]
struct RootLogStream {
    entries: VecDeque<(u32, NodeId)>,
    /// All rounds strictly greater than `min_round` are completely present in `entries`.
    min_round: u32,
}

impl RootLogStream {
    #[inline]
    fn push(&mut self, round: u32, node: NodeId) {
        if self.entries.len() >= ROOT_LOG_CAP {
            self.trim_oldest();
        }
        self.entries.push_back((round, node));
    }

    #[cold]
    #[inline(never)]
    fn trim_oldest(&mut self) {
        let target = ROOT_LOG_CAP / 2;
        let mut dropped_round = self.min_round;
        while self.entries.len() > target
            && let Some((r, _)) = self.entries.pop_front()
        {
            dropped_round = r;
        }
        while let Some(&(r, _)) = self.entries.front() {
            if r != dropped_round {
                break;
            }
            self.entries.pop_front();
        }
        self.min_round = dropped_round;
    }

    fn clear_at(&mut self, round: u32) {
        self.entries.clear();
        self.min_round = round;
    }

    fn since(&self, round: u32) -> Option<Vec<NodeId>> {
        if round < self.min_round {
            return None;
        }
        let pos = self.entries.partition_point(|&(r, _)| r <= round);
        let len = self.entries.len() - pos;
        let mut out = Vec::with_capacity(len);
        let (front, back) = self.entries.as_slices();
        if pos < front.len() {
            out.extend(front[pos..].iter().map(|&(_, n)| n));
            out.extend(back.iter().map(|&(_, n)| n));
        } else {
            out.extend(back[pos - front.len()..].iter().map(|&(_, n)| n));
        }
        Some(out)
    }
}

#[derive(Default)]
struct RootChangeLog {
    active: bool,
    structural: RootLogStream,
    flags: RootLogStream,
}

impl RootChangeLog {
    fn clear_at(&mut self, structural_round: u32, flag_round: u32) {
        self.structural.clear_at(structural_round);
        self.flags.clear_at(flag_round);
    }
}

/// Rust-only (performance divergence): a point in the changes of the tree (`change_mark`).
#[derive(Clone, Copy, Debug)]
pub(crate) struct ChangeMark {
    /// `change_rounds` at the mark.
    pub(crate) rounds: (u32, u32, u32),
}

/// The most changed functions `SyntacticScopeCache` lists between two `take_changed_functions`.
const MAX_CHANGED_FUNCTIONS: usize = 1 << 18;

/// Rust-only (performance divergence): grows a dense per-node column with ~1.25x geometric
/// headroom using `reserve_exact` instead of `Vec`'s 2x doubling, bounding peak RSS slack across
/// the cache's node-indexed columns (`stamps`, `declaration_stamps`, `flag_stamps`, `by_root`).
#[inline]
fn grow_column_compact<T: Clone>(col: &mut Vec<T>, needed: usize, fill: T) {
    if needed > col.capacity() {
        let target = if col.capacity() == 0 {
            (needed + (needed >> 3)).max(4096)
        } else {
            (needed + (needed >> 2)).max(needed + 4096)
        };
        col.reserve_exact(target - col.len());
    }
    col.resize(needed, fill);
}

/// Rust-only (performance divergence): paired change-scope (`shallow`) and full-subtree (`deep`)
/// stamps for one node stored adjacent in one 8-byte slot so `record_changes` updates both with a
/// single cache-line access instead of scattering writes across two separate arena-sized vectors.
#[derive(Clone, Copy, Default)]
struct NodeStamp {
    shallow: u32,
    deep: u32,
}

/// Rust-only (performance divergence): compact 4-byte paired flag stamp (`shallow` + `deep` `u16`
/// rounds within `flag_epoch`), cutting `flag_stamps` memory in half while preserving O(1) deep
/// flag-change checks. Wraparound at `u16::MAX` clears `flag_stamps` and increments `flag_epoch`
/// and `resets`.
#[derive(Clone, Copy, Default)]
struct NodeFlagStamp {
    shallow: u16,
    deep: u16,
}

/// The scopes kept for reuse.
#[derive(Default)]
pub(crate) struct SyntacticScopeCache {
    /// The declarations of the top level of each script that a global scope was scanned from,
    /// with the `scan_round` of that scan.
    script_declarations: IndexMap<NodeId, (u32, Arc<[ScriptDeclaration]>)>,
    /// Per node: the last structural `record_changes` round in its change scope (`shallow`) and
    /// anywhere in its full subtree including nested change scopes (`deep`).
    stamps: Vec<NodeStamp>,
    /// The number of `record_changes` rounds that found changed nodes.
    round: u32,
    /// Rust-only (performance divergence): per scope root, the last round of `record_changes` that
    /// found a change a scan of it can see (`stamp_declaration_change`).
    declaration_stamps: Vec<u32>,
    /// Rust-only (performance divergence): per node, the last round of `record_changes` (within
    /// `flag_epoch`) that found an in-place change to `JSDOC_INFO`, `SIDE_EFFECT_FLAGS`,
    /// `IS_CONSTANT_NAME`, or `CONSTANT_VAR_FLAGS` in its change scope (`shallow`) and full
    /// subtree (`deep`).
    flag_stamps: Vec<NodeFlagStamp>,
    /// The number of `record_changes` rounds that found flag-changed nodes within `flag_epoch`.
    flag_round: u32,
    /// Epoch counter incremented whenever `flag_stamps` is cleared (non-continuous log or `u16`
    /// wraparound), packed into the high 16 bits of `DeepFunctionStamp::flags` and flag tuples.
    flag_epoch: u32,
    /// Rust-only (performance divergence): how often `record_changes` dropped the kept analyses
    /// for a change log that was not continuous (`change_rounds`).
    resets: u32,
    /// Rust-only (performance divergence): rolling log of stamped change-scope roots.
    root_log: RootChangeLog,
    /// Rust-only (performance divergence): the last round of `record_changes` that did not follow
    /// each change up the tree (`drain_changes_coarsely`): every node from the arena index
    /// `coarse_from` on counts as changed in it (`stamp_of`). 0 when there was none.
    coarse_round: u32,
    coarse_from: usize,
    cursor: AstChangeCursor,
    /// Rust-only (performance divergence): the functions whose change scope a `record_changes`
    /// round stamped since `take_changed_functions` last ran, once per round; `None` when the list
    /// is not complete (never taken yet, stamps reset, or too long to keep).
    changed_functions: Option<Vec<NodeId>>,
    /// Scratch list of changed nodes.
    changed: Vec<NodeId>,
    /// Scratch list of flag-changed nodes.
    changed_flags: Vec<NodeId>,
    /// The kept scope of each root node, by node: 0 for none, else the scope's index + 1.
    by_root: Vec<u32>,
    /// The bookkeeping of each kept scope, by scope.
    entries: Vec<Entry>,
    /// The scripts below the root of each kept scope rooted at a ROOT node.
    global_scripts: IndexMap<ScopeId, Box<[NodeId]>>,
    /// Rust-only (performance divergence): for each kept scope rooted at a ROOT node, the
    /// declarations made for each of its scripts (`None` when not recorded), in script order.
    global_declarations: IndexMap<ScopeId, GlobalDeclarations>,
    /// Rust-only (performance divergence): for kept non-global scopes with `declares_functions`,
    /// only the `(name_node, name)` pairs belonging to `Token::FUNCTION` declarations so `reuse`
    /// verifies them in O(num_fn_decls) instead of scanning every variable in `scope.vars`.
    fn_decl_names: LookupMap<ScopeId, Box<[(NodeId, JsString)]>>,
}

/// The declarations made for the scripts of a global scope, in script order.
type GlobalDeclarations = Box<[Option<Arc<[ScriptDeclaration]>>]>;

/// Makes the declarations a scan of a global scope makes for the top level of a script, without
/// making them (`ScopeScanner::script_declarations_now`).
pub(crate) type DeclarationsNow<'a> =
    &'a mut dyn FnMut(&mut AbstractCompiler, ScopeId, NodeId) -> Option<Vec<ScriptDeclaration>>;

impl SyntacticScopeCache {
    /// Stamps the change scope (function or script) of every node the AST recorded as changed
    /// since the last call with a new round number. Every change to the tree goes through the
    /// AST, so unlike the compiler's change reports this misses none.
    #[inline]
    fn record_changes(compiler: &mut AbstractCompiler) {
        Self::record_changes_as(compiler, false);
    }

    /// `record_changes`; `coarse` as `drain_changes_coarsely` says.
    fn record_changes_as(compiler: &mut AbstractCompiler, coarse: bool) {
        // Rust-only (performance divergence): most calls find nothing new to record.
        if compiler
            .ast
            .no_changes_since(&compiler.syntactic_scope_cache.cursor)
        {
            return;
        }
        let mut changed = std::mem::take(&mut compiler.syntactic_scope_cache.changed);
        let mut changed_flags = std::mem::take(&mut compiler.syntactic_scope_cache.changed_flags);
        let continuous = compiler
            .ast
            .take_changes_since(&mut compiler.syntactic_scope_cache.cursor, &mut changed);
        compiler.ast.take_changed_flag_nodes(&mut changed_flags);
        if !continuous {
            // Public callers can move whole arenas or drain the log between compiler passes.
            // In either case its old node IDs and stamps no longer identify reusable analyses.
            let old = std::mem::take(&mut compiler.syntactic_scope_cache.by_root);
            for scope in old.into_iter().filter_map(NonZeroU32::new) {
                ScopeId(scope).set_kept(compiler, false);
            }
            let cache = &mut compiler.syntactic_scope_cache;
            cache.entries.clear();
            cache.global_scripts.clear();
            cache.global_declarations.clear();
            cache.fn_decl_names.clear();
            cache.script_declarations.clear();
            cache.stamps.clear();
            cache.declaration_stamps.clear();
            cache.flag_stamps.clear();
            cache.flag_epoch = cache.flag_epoch.wrapping_add(1);
            cache.flag_round = 0;
            cache.root_log.clear_at(cache.round, cache.flag_round);
            cache.changed_functions = None;
            changed_flags.clear();
            compiler.function_reference_sites = Default::default();
            compiler.remove_unused_code_cache = Default::default();
            compiler.flow_inline_clean_cache = Default::default();
            compiler.inline_vars_clean_cache = Default::default();
            compiler.inline_object_literals_clean_cache = Default::default();
            compiler.optimize_calls_unit_cache = Default::default();
            compiler.inline_functions_facts = Default::default();
            compiler.inline_simple_methods_cache = Default::default();
            compiler.dae_unit_cache = Default::default();
            compiler.fsiv_unit_cache = Default::default();
            compiler.syntactic_scope_cache.resets += 1;
        }
        if !changed.is_empty() {
            let ast = &compiler.ast;
            let needed = ast.node_count() as usize;
            let cache = &mut compiler.syntactic_scope_cache;
            if cache.stamps.len() < needed {
                grow_column_compact(&mut cache.stamps, needed, NodeStamp::default());
            }
            let decl_enabled = *DECLARATION_STAMPS;
            if decl_enabled && cache.declaration_stamps.len() < needed {
                grow_column_compact(&mut cache.declaration_stamps, needed, 0);
            }
            cache.round += 1;
            let round = cache.round;
            let log_active = cache.root_log.active;
            let stamps = cache.stamps.as_mut_slice();
            let decl_stamps = cache.declaration_stamps.as_mut_slice();
            let watched_end = ast.watched_nodes_end();
            let coarse = coarse && is_coarse_enough(changed.len(), needed - watched_end);
            // Of these nodes a coarse round follows no change.
            let coarse_from = if coarse { watched_end } else { usize::MAX };
            let generated = ast.generated_nodes();
            // The arena already coalesces consecutive edits to the same node.
            for &n in &changed {
                if n.arena_index() >= coarse_from && !generated.contains(&n.arena_index()) {
                    continue;
                }
                // Rust-only (performance divergence): fuse the change-scope stamp walk and the
                // declaration-visibility stamp walk (`stamp_declaration_change_with_token`) into a
                // single parent traversal so each changed node and ancestor reads `get_parent` and
                // `get_token` only once.
                let first_token = n.get_token(ast);
                let first_cls = if decl_enabled {
                    decl_token_class(first_token)
                } else {
                    0
                };
                let mut current = n;
                let mut token = first_token;
                let mut cls = first_cls;
                let mut stamp_live = true;
                let mut decl_live = first_cls != 0;
                let mut decl_from_name = (first_cls & DC_NAME) != 0;
                loop {
                    if stamp_live {
                        let slot = &mut stamps[current.arena_index()];
                        if slot.shallow == round {
                            stamp_live = false;
                        } else {
                            slot.shallow = round;
                            slot.deep = round;
                            if token == Token::FUNCTION || token == Token::SCRIPT {
                                if token == Token::FUNCTION
                                    && let Some(functions) = &mut cache.changed_functions
                                {
                                    functions.push(current);
                                }
                                if log_active {
                                    cache.root_log.structural.push(round, current);
                                }
                                let mut anc = current.get_parent(ast);
                                while let Some(a) = anc {
                                    let aslot = &mut stamps[a.arena_index()];
                                    if aslot.deep == round {
                                        break;
                                    }
                                    aslot.deep = round;
                                    anc = a.get_parent(ast);
                                }
                                stamp_live = false;
                            }
                        }
                    }
                    if decl_live && !decl_from_name && (cls & DC_SCOPE_ROOT) != 0 {
                        let dslot = &mut decl_stamps[current.arena_index()];
                        if *dslot == round {
                            decl_live = false;
                        } else {
                            *dslot = round;
                            if token == Token::FUNCTION {
                                if let Some(body) = current.get_last_child(ast) {
                                    decl_stamps[body.arena_index()] = round;
                                }
                                decl_live = false;
                            }
                        }
                    }
                    let need_parent_for_log = stamp_live && log_active;
                    if !stamp_live && !decl_live {
                        break;
                    }
                    let parent = current.get_parent(ast);
                    if need_parent_for_log && (token == Token::ROOT || parent.is_none()) {
                        cache.root_log.structural.push(round, current);
                    }
                    let Some(parent) = parent else {
                        break;
                    };
                    let parent_token = parent.get_token(ast);
                    if decl_live {
                        let pcls = decl_token_class(parent_token);
                        let reads = if decl_from_name {
                            decl_from_name = false;
                            if pcls == 0 {
                                false
                            } else if (pcls & DC_DECL_LIST) != 0 {
                                true
                            } else if parent_token == Token::CATCH {
                                parent.get_first_child(ast) == Some(current)
                            } else if (pcls & DC_STMT_LIST) != 0 {
                                false
                            } else if (pcls & DC_READS_FIRST) != 0 {
                                parent.get_first_child(ast) == Some(current)
                            } else if (pcls & DC_READS_LAST) != 0 {
                                parent.get_last_child(ast) == Some(current)
                            } else if parent_token == Token::FUNCTION {
                                parent.get_last_child(ast) != Some(current)
                            } else {
                                false
                            }
                        } else if (pcls & (DC_STMT_LIST | DC_DECL_LIST)) != 0 {
                            true
                        } else if (pcls & DC_READS_FIRST) != 0 {
                            parent.get_first_child(ast) == Some(current)
                        } else if (pcls & DC_READS_LAST) != 0 {
                            parent.get_last_child(ast) == Some(current)
                        } else if parent_token == Token::FUNCTION {
                            parent.get_last_child(ast) != Some(current)
                        } else {
                            false
                        };
                        if reads {
                            cls = pcls;
                        } else {
                            decl_live = false;
                        }
                    }
                    if !stamp_live && !decl_live {
                        break;
                    }
                    current = parent;
                    token = parent_token;
                }
            }
            if coarse {
                let mut fill = |nodes: Range<usize>| {
                    stamps[nodes.clone()].fill(NodeStamp {
                        shallow: round,
                        deep: round,
                    });
                    if decl_enabled {
                        decl_stamps[nodes].fill(round);
                    }
                };
                let mut from = 0;
                for sealed in ast.sealed_snapshots() {
                    fill(from..sealed.start);
                    from = sealed.end;
                }
                fill(from..watched_end);
                cache.coarse_from = if cache.coarse_round == 0 {
                    watched_end
                } else {
                    watched_end.min(cache.coarse_from)
                };
                cache.coarse_round = round;
                cache.root_log.structural.clear_at(round);
                cache.changed_functions = None;
                if *COARSE_ROUNDS == Mode::Verify {
                    cache.verify_coarse_round(ast, &changed);
                }
            } else if cache
                .changed_functions
                .as_ref()
                .is_some_and(|functions| functions.len() > MAX_CHANGED_FUNCTIONS)
            {
                cache.changed_functions = None;
            }
            changed.clear();
        }
        if !changed_flags.is_empty() {
            let ast = &compiler.ast;
            let needed = ast.node_count() as usize;
            let cache = &mut compiler.syntactic_scope_cache;
            if cache.flag_round == u16::MAX as u32 {
                cache.flag_epoch = cache.flag_epoch.wrapping_add(1);
                cache.flag_round = 0;
                cache.flag_stamps.clear();
                cache.root_log.flags.clear_at(0);
                cache.resets += 1;
            }
            if cache.flag_stamps.len() < needed {
                grow_column_compact(&mut cache.flag_stamps, needed, NodeFlagStamp::default());
            }
            cache.flag_round += 1;
            let round = cache.flag_round as u16;
            let round32 = cache.flag_round;
            let log_active = cache.root_log.active;
            let flag_stamps = cache.flag_stamps.as_mut_slice();
            // The arena already coalesces consecutive edits to the same node.
            for &n in &changed_flags {
                let mut node = Some(n);
                while let Some(current) = node {
                    let slot = &mut flag_stamps[current.arena_index()];
                    if slot.shallow == round {
                        break;
                    }
                    slot.shallow = round;
                    slot.deep = round;
                    let token = current.get_token(ast);
                    if token == Token::FUNCTION || token == Token::SCRIPT {
                        if log_active {
                            cache.root_log.flags.push(round32, current);
                        }
                        let mut anc = current.get_parent(ast);
                        while let Some(a) = anc {
                            let aslot = &mut flag_stamps[a.arena_index()];
                            if aslot.deep == round {
                                break;
                            }
                            aslot.deep = round;
                            anc = a.get_parent(ast);
                        }
                        break;
                    }
                    let parent = current.get_parent(ast);
                    if log_active && (token == Token::ROOT || parent.is_none()) {
                        cache.root_log.flags.push(round32, current);
                    }
                    node = parent;
                }
            }
            changed_flags.clear();
        }
        compiler.syntactic_scope_cache.changed = changed;
        compiler.syntactic_scope_cache.changed_flags = changed_flags;
    }

    /// The structural stamps of the node with arena index `idx`, with those of the last coarse
    /// round (`drain_changes_coarsely`).
    #[inline]
    fn stamp_of(&self, idx: usize) -> NodeStamp {
        let stamp = self.stamps.get(idx).copied().unwrap_or_default();
        if idx < self.coarse_from {
            return stamp;
        }
        NodeStamp {
            shallow: stamp.shallow.max(self.coarse_round),
            deep: stamp.deep.max(self.coarse_round),
        }
    }

    /// `declaration_stamps` of the node with arena index `idx`, with those of the last coarse
    /// round.
    #[inline]
    fn declaration_stamp_of(&self, idx: usize) -> u32 {
        let stamp = self.declaration_stamps.get(idx).copied().unwrap_or(0);
        if idx < self.coarse_from {
            stamp
        } else {
            stamp.max(self.coarse_round)
        }
    }

    /// Whether the change scope rooted at `change_root` changed in a round at or after `round`.
    fn changed_since(&self, change_root: NodeId, round: u32) -> bool {
        self.stamp_of(change_root.arena_index()).shallow >= round
    }

    /// Whether the scope rooted at `root` in the change scope rooted at `change_root` may have
    /// changed in a round at or after `round`: in a function, by a change a scan of `root` can see.
    fn scope_changed_since(
        &self,
        ast: &Ast,
        root: NodeId,
        change_root: NodeId,
        round: u32,
    ) -> bool {
        if !*DECLARATION_STAMPS || !change_root.is_function(ast) {
            return self.changed_since(change_root, round);
        }
        self.declaration_stamp_of(root.arena_index()) >= round
    }

    /// The last round that changed this node or a descendant in its change scope. A caller
    /// relying on the whole subtree must exclude nested functions and scripts (each has its own
    /// change scope). As for syntactic scopes, this observes edits even during a running pass.
    pub(crate) fn subtree_stamp(compiler: &mut AbstractCompiler, root: NodeId) -> u32 {
        compiler.ast.track_changes();
        Self::record_changes(compiler);
        Self::cached_subtree_stamp(compiler, root)
    }

    /// Rust-only (performance divergence): the rounds of `record_changes` so far, structural and
    /// flag, and the number of resets, without draining pending changes. A node whose stamps are
    /// at most these rounds later, with no reset in between, has not changed since this call (an
    /// edit pending now is drained in a later round, so it can only make the node look changed).
    #[inline]
    pub(crate) fn change_clock(compiler: &AbstractCompiler) -> (u32, u32, u32) {
        let cache = &compiler.syntactic_scope_cache;
        (cache.round, cache.flag_round, cache.resets)
    }

    /// Rust-only (performance divergence): drains pending changes into the stamps, so that a
    /// `change_clock` taken next sees every edit made before it.
    #[inline]
    pub(crate) fn drain_changes(compiler: &mut AbstractCompiler) {
        compiler.ast.track_changes();
        Self::record_changes(compiler);
    }

    /// Rust-only (performance divergence): `drain_changes` for a pass that has just given new names
    /// to most local variables, or is about to look at a tree in which another one has. Hardly a
    /// statement is left unchanged then, so that following every name up the tree, a tenth of all
    /// nodes, only finds out what is not worth knowing. When the changes are that many, the round
    /// counts every node as changed (`coarse_round`) except those of the bundled externs. The
    /// stamps, which only ever say that nothing changed, are correct with any node in excess; it
    /// must miss none, however:
    /// - A change in a watched extern snapshot or in the statements generated for it is followed up
    ///   the tree as ever.
    /// - Any other change is at a node that counts as changed, as do its ancestors, unless one of
    ///   them is a node of a snapshot. `Ast::sealed_snapshots` tells the snapshots which have no
    ///   other node below them; all nodes of the others are stamped, and all nodes between the
    ///   snapshots.
    ///
    /// `CLOSURE_RS_COARSE_CHANGE_ROUNDS=off` follows every change; `=verify` follows them after the
    /// round to check that each node on the way has the stamps it should have.
    pub(crate) fn drain_changes_coarsely(compiler: &mut AbstractCompiler) {
        if *MODE == Mode::Off {
            return;
        }
        compiler.ast.track_changes();
        Self::record_changes_as(compiler, *COARSE_ROUNDS != Mode::Off);
    }

    /// `CLOSURE_RS_COARSE_CHANGE_ROUNDS=verify`: whether the last round, a coarse one, misses
    /// nothing `record_changes` would have stamped for `changed`.
    fn verify_coarse_round(&self, ast: &Ast, changed: &[NodeId]) {
        let check = |ok: bool, n: NodeId| {
            if !ok {
                // Not a panic, which a caller could catch.
                eprintln!(
                    "CLOSURE_RS_COARSE_CHANGE_ROUNDS=verify: no stamp for {}",
                    n.to_string(ast)
                );
                std::process::abort();
            }
        };
        for &n in changed {
            let mut in_change_scope = true;
            let mut node = Some(n);
            while let Some(current) = node {
                let stamp = self.stamp_of(current.arena_index());
                check(stamp.deep == self.round, current);
                if in_change_scope {
                    check(stamp.shallow == self.round, current);
                    in_change_scope = !current.is_function(ast) && !current.is_script(ast);
                }
                node = current.get_parent(ast);
            }
            let token = n.get_token(ast);
            let class = decl_token_class(token);
            if *DECLARATION_STAMPS && class != 0 {
                stamp_declaration_change_with_token(ast, n, token, class, |root| {
                    check(
                        self.declaration_stamp_of(root.arena_index()) == self.round,
                        root,
                    );
                    true
                });
            }
        }
    }

    /// Rust-only (performance divergence): whether neither `n` nor a node below it in its change
    /// scope changed (structurally, or in a recorded flag) since `change_clock` returned `clock`.
    /// Drains pending changes only when the stamps recorded so far do not answer already.
    #[inline]
    pub(crate) fn unchanged_since(
        compiler: &mut AbstractCompiler,
        n: NodeId,
        clock: (u32, u32, u32),
    ) -> bool {
        if !compiler
            .syntactic_scope_cache
            .recorded_unchanged_since(n, clock)
        {
            return false;
        }
        if compiler
            .ast
            .no_changes_since(&compiler.syntactic_scope_cache.cursor)
        {
            return true;
        }
        Self::record_changes(compiler);
        compiler
            .syntactic_scope_cache
            .recorded_unchanged_since(n, clock)
    }

    /// `unchanged_since` as of the last `record_changes`. (The flag rounds of a clock are those of
    /// one `flag_epoch`, which the resets tell apart; the flag stamps of
    /// `cached_subtree_stamp_with_flags` have the epoch in them and do not compare with a clock.)
    #[inline]
    pub(crate) fn recorded_unchanged_since(&self, n: NodeId, clock: (u32, u32, u32)) -> bool {
        let idx = n.arena_index();
        self.resets == clock.2
            && self.stamp_of(idx).shallow <= clock.0
            && (self.flag_round == clock.1
                || u32::from(self.flag_stamps.get(idx).map_or(0, |s| s.shallow)) <= clock.1)
    }

    /// Reads the recorded stamp of `root` after `subtree_stamp` has already drained pending
    /// changes.
    #[inline]
    pub(crate) fn cached_subtree_stamp(compiler: &AbstractCompiler, root: NodeId) -> u32 {
        compiler
            .syntactic_scope_cache
            .stamp_of(root.arena_index())
            .shallow
    }

    /// Rust-only (performance divergence): `(structural_stamp, flag_stamp)` for `root`'s change
    /// scope, advancing on either structural edits or in-place `JSDOC_INFO`, `SIDE_EFFECT_FLAGS`,
    /// `IS_CONSTANT_NAME`, or `CONSTANT_VAR_FLAGS` updates inside `root`.
    pub(crate) fn subtree_stamp_with_flags(
        compiler: &mut AbstractCompiler,
        root: NodeId,
    ) -> (u32, u32) {
        compiler.ast.track_changes();
        Self::record_changes(compiler);
        let cache = &compiler.syntactic_scope_cache;
        let idx = root.arena_index();
        (
            cache.stamp_of(idx).shallow,
            (cache.flag_epoch << 16)
                | u32::from(cache.flag_stamps.get(idx).map_or(0, |s| s.shallow)),
        )
    }

    /// Rust-only (performance divergence): O(1) full-subtree change stamp of `root`, covering
    /// structural and flag changes in `root` and every descendant (including nested functions).
    #[inline]
    pub(crate) fn deep_function_stamp(
        compiler: &mut AbstractCompiler,
        root: NodeId,
    ) -> DeepFunctionStamp {
        compiler.ast.track_changes();
        Self::record_changes(compiler);
        compiler.syntactic_scope_cache.recorded_deep_stamp(root)
    }

    /// Rust-only (performance divergence): whether neither `root` nor any descendant (including
    /// nested functions) changed since `stamp` was taken.
    #[inline]
    pub(crate) fn deep_function_stamp_is_current(
        compiler: &mut AbstractCompiler,
        root: NodeId,
        stamp: DeepFunctionStamp,
    ) -> bool {
        Self::deep_function_stamp(compiler, root) == stamp
    }

    /// Rust-only (performance divergence): whether `CLOSURE_RS_SCOPE_CACHE=verify` is active.
    #[inline]
    pub(crate) fn is_verifying() -> bool {
        *MODE == Mode::Verify
    }

    #[inline]
    pub(crate) fn recorded_subtree_stamp(&self, root: NodeId) -> u32 {
        self.stamp_of(root.arena_index()).shallow
    }

    #[inline]
    pub(crate) fn recorded_deep_stamp(&self, root: NodeId) -> DeepFunctionStamp {
        let idx = root.arena_index();
        DeepFunctionStamp {
            structural: self.stamp_of(idx).deep,
            flags: (self.flag_epoch << 16)
                | u32::from(self.flag_stamps.get(idx).map_or(0, |s| s.deep)),
        }
    }

    /// Reads what `subtree_stamp_with_flags` returns for `root` after a call of it has already
    /// drained pending changes.
    #[inline]
    pub(crate) fn cached_subtree_stamp_with_flags(
        compiler: &AbstractCompiler,
        root: NodeId,
    ) -> (u32, u32) {
        compiler
            .syntactic_scope_cache
            .recorded_stamp_with_flags(root)
    }

    /// The `(structural_stamp, flag_stamp)` of `root` as of the last `record_changes`.
    #[inline]
    fn recorded_stamp_with_flags(&self, root: NodeId) -> (u32, u32) {
        let idx = root.arena_index();
        (
            self.stamp_of(idx).shallow,
            (self.flag_epoch << 16) | u32::from(self.flag_stamps.get(idx).map_or(0, |s| s.shallow)),
        )
    }

    /// Rust-only (performance divergence): the functions whose change scope changed since the last
    /// call, or `None` when that list is not complete and the caller has to look at every function.
    /// Either way the list starts anew. A function may be listed more than once, and one that was
    /// created since may be missing: the list serves to refresh caches early, never to trust them.
    pub(crate) fn take_changed_functions(compiler: &mut AbstractCompiler) -> Option<Vec<NodeId>> {
        compiler.ast.track_changes();
        Self::record_changes(compiler);
        compiler
            .syntactic_scope_cache
            .changed_functions
            .replace(Vec::new())
    }

    /// Rust-only (performance divergence): the last rounds of `record_changes` that found a
    /// structural change and an in-place flag change, after recording what the AST logged since,
    /// and how often the kept analyses were dropped for a log that was not continuous. Equal values
    /// at two points mean that the tree did not change in between.
    pub(crate) fn change_rounds(compiler: &mut AbstractCompiler) -> (u32, u32, u32) {
        compiler.ast.track_changes();
        Self::record_changes(compiler);
        let cache = &compiler.syntactic_scope_cache;
        (cache.round, cache.flag_round, cache.resets)
    }

    /// Rust-only (performance divergence): a point in the changes of the tree, for
    /// `nodes_changed_since`.
    pub(crate) fn change_mark(compiler: &mut AbstractCompiler) -> ChangeMark {
        let rounds = Self::change_rounds(compiler);
        let log = &mut compiler.syntactic_scope_cache.root_log;
        if !log.active {
            log.active = true;
            log.clear_at(rounds.0, rounds.1);
        }
        ChangeMark { rounds }
    }

    /// Rust-only (performance divergence): nodes from which every structural change (or with
    /// `flags`, every in-place flag change) made since `mark` is found by walking up the tree: a change below a
    /// node `root` puts a node that is `root` or below it among them. These are the nodes a round
    /// since stamped that are SCRIPT, FUNCTION or ROOT nodes or have no parent (a stamped node's
    /// ancestors up to its change scope root are stamped too), answered from the rolling
    /// `RootChangeLog` when `mark` is within its window and by scanning `stamps` otherwise. None
    /// when the kept analyses were dropped since, or nearly all code changed
    /// (`drain_changes_coarsely`).
    pub(crate) fn nodes_changed_since(
        compiler: &mut AbstractCompiler,
        mark: &ChangeMark,
        flags: bool,
    ) -> Option<Vec<NodeId>> {
        let rounds = mark.rounds;
        let now = Self::change_rounds(compiler);
        if now.2 != rounds.2 {
            return None;
        }
        let cache = &compiler.syntactic_scope_cache;
        let (round, now_round, stream) = if flags {
            (rounds.1, now.1, &cache.root_log.flags)
        } else {
            (rounds.0, now.0, &cache.root_log.structural)
        };
        if now_round == round {
            return Some(Vec::new());
        }
        if !flags && cache.coarse_round > round {
            // Nearly every function changed.
            return None;
        }
        if cache.root_log.active
            && let Some(logged) = stream.since(round)
        {
            return Some(logged);
        }
        let mut nodes = Vec::new();
        let ast = &compiler.ast;
        // Most of the arena is unchanged: blocks without a later stamp are passed over at once.
        const BLOCK: usize = 64;
        if flags {
            for (block, chunk) in cache.flag_stamps.chunks(BLOCK).enumerate() {
                if chunk
                    .iter()
                    .map(|s| u32::from(s.shallow))
                    .max()
                    .is_some_and(|stamp| stamp > round)
                {
                    nodes.extend(
                        chunk
                            .iter()
                            .enumerate()
                            .filter(|&(_, s)| u32::from(s.shallow) > round)
                            .map(|(i, _)| NodeId::from_arena_index(block * BLOCK + i))
                            .filter(|n| {
                                n.is_script(ast)
                                    || n.is_function(ast)
                                    || n.is_root(ast)
                                    || n.get_parent(ast).is_none()
                            }),
                    );
                }
            }
        } else {
            for (block, chunk) in cache.stamps.chunks(BLOCK).enumerate() {
                if chunk
                    .iter()
                    .map(|s| s.shallow)
                    .max()
                    .is_some_and(|stamp| stamp > round)
                {
                    nodes.extend(
                        chunk
                            .iter()
                            .enumerate()
                            .filter(|&(_, s)| s.shallow > round)
                            .map(|(i, _)| NodeId::from_arena_index(block * BLOCK + i))
                            .filter(|n| {
                                n.is_script(ast)
                                    || n.is_function(ast)
                                    || n.is_root(ast)
                                    || n.get_parent(ast).is_none()
                            }),
                    );
                }
            }
        }
        Some(nodes)
    }

    /// The round from which a change makes a scope scanned now stale.
    pub(crate) fn scan_round(compiler: &mut AbstractCompiler) -> u32 {
        compiler.ast.track_changes();
        Self::record_changes(compiler);
        compiler.syntactic_scope_cache.round + 1
    }

    /// Rust-only (performance divergence): `scan_round` when `ScopeContext::of` has already
    /// drained AST changes with no intervening mutations.
    #[inline]
    pub(crate) fn scan_round_recorded(compiler: &AbstractCompiler) -> u32 {
        compiler.syntactic_scope_cache.round + 1
    }

    /// A kept scope for `root` that may be handed out with parent `parent`, moved to that parent
    /// if needed; when `without_redeclarations`, only one whose scan called no redeclaration
    /// handler. Caller (`ScopeContext::of`) has already called `record_changes`.
    pub(crate) fn reuse(
        compiler: &mut AbstractCompiler,
        root: NodeId,
        parent: Option<ScopeId>,
        context: &ScopeContext,
        without_redeclarations: bool,
    ) -> Option<ScopeId> {
        let cache = &compiler.syntactic_scope_cache;
        let slot = *cache.by_root.get(root.arena_index())?;
        let scope = ScopeId(NonZeroU32::new(slot)?);
        let entry = cache.entries[scope.index()];
        if (without_redeclarations && entry.redeclared)
            || entry.handed_out_in == compiler.scope_handout_round()
            || entry.script != context.script
            || entry.change_root != context.change_root
            || entry.kind != context.kind
        {
            return None;
        }
        let changed = match (&context.scripts, context.change_root) {
            (Some(scripts), _) => {
                cache.global_scripts.get(&scope) != Some(scripts)
                    || scripts
                        .iter()
                        .any(|script| cache.changed_since(*script, entry.scanned_at))
            }
            (None, Some(change_root)) => {
                cache.scope_changed_since(&compiler.ast, root, change_root, entry.scanned_at)
            }
            (None, None) => true,
        };
        if changed {
            return None;
        }
        // Rust-only (performance divergence): a function name belongs to the function's
        // change scope, but its structural edits also stamp every enclosing subtree.
        // Without any such edits there is no need to re-read the declared names.
        let fn_names_ok = if !entry.declares_functions
            || cache.stamp_of(root.arena_index()).deep < entry.scanned_at
        {
            true
        } else if let Some(fn_decls) = cache.fn_decl_names.get(&scope) {
            let ast = &compiler.ast;
            fn_decls.iter().all(|(node, name)| {
                node.get_parent(ast).is_some() && node.get_string_ref(ast) == name
            })
        } else {
            scope.declared_names_unchanged(compiler)
        };
        if !fn_names_ok {
            return None;
        }
        let current_parent = scope.get_parent(compiler);
        match (current_parent, parent) {
            (None, None) => {}
            (Some(current_parent), Some(parent)) => {
                if !*DECLARATION_STAMPS
                    && parent.get_depth(compiler).wrapping_add(1) != scope.get_depth(compiler)
                {
                    return None;
                }
                if current_parent != parent {
                    scope.set_parent(compiler, parent);
                } else if parent.get_depth(compiler).wrapping_add(1) != scope.get_depth(compiler) {
                    // The parent was moved to another depth since this scope was kept (a module
                    // body that was rewritten into its script took a scope out of the chain).
                    scope.set_depth_below_parent(compiler);
                }
            }
            _ => return None,
        }
        let pass_index = compiler.scope_handout_round();
        let current_tag = compiler.syntactic_scope_cache.round.wrapping_add(1);
        let entry = &mut compiler.syntactic_scope_cache.entries[scope.index()];
        entry.handed_out_in = pass_index;
        entry.context_tag = current_tag;
        Some(scope)
    }

    /// Rust-only (performance divergence): when the kept global scope of `root` was handed out in
    /// this pass already, but is still what a scan makes, keeps a copy of it in its place, which
    /// `reuse` then hands out: Java scans the global scope anew for every request, so a pass that
    /// asks twice gets two scopes, each with vars of its own. Whether the scope is still what a
    /// scan makes is decided by the rules of `reuse`. A pass that declared or undeclared a name in
    /// the scope it received has evicted it (`note_mutation`), so the copied vars are the scanned
    /// ones; implicit vars and the closure-jstype view are made anew on first use, as in a new
    /// scope. `CLOSURE_RS_GLOBAL_SCOPE_COPY=off` leaves the request to a scan;
    /// `CLOSURE_RS_SCOPE_CACHE=verify` checks the copy against a new scan.
    pub(crate) fn copy_handed_out_global(
        compiler: &mut AbstractCompiler,
        root: NodeId,
        context: &ScopeContext,
        without_redeclarations: bool,
    ) {
        let Some(scripts) = &context.scripts else {
            return;
        };
        let round = compiler.scope_handout_round();
        let cache = &compiler.syntactic_scope_cache;
        let Some(scope) = cache
            .by_root
            .get(root.arena_index())
            .and_then(|slot| NonZeroU32::new(*slot))
            .map(ScopeId)
        else {
            return;
        };
        let entry = cache.entries[scope.index()];
        if !*GLOBAL_SCOPE_COPY
            || entry.handed_out_in != round
            || (without_redeclarations && entry.redeclared)
            || entry.script.is_some()
            || entry.change_root.is_some()
            || scope.get_parent(compiler).is_some()
            || cache.global_scripts.get(&scope) != Some(scripts)
            || scripts
                .iter()
                .any(|script| cache.changed_since(*script, entry.scanned_at))
            || (entry.declares_functions && !scope.declared_names_unchanged(compiler))
        {
            return;
        }
        let scripts = scripts.clone();
        let vars = scope.get_var_count(compiler) as usize;
        let copy = scope.copy_as_rescanned(compiler, root, vars);
        let cache = &mut compiler.syntactic_scope_cache;
        let lists = cache.global_declarations.swap_remove(&scope);
        cache.global_scripts.swap_remove(&scope);
        scope.set_kept(compiler, false);
        Self::keep_copy(compiler, root, copy, entry, scripts, lists);
    }

    /// Rust-only (performance divergence): when no scope is kept for the ROOT node `root` (the
    /// externs), but one for its parent (the externs and the code), whose first scripts are those of
    /// `root`, keeps a scope for `root` with a copy of the vars that those scripts declare: a scan
    /// of the parent declares the names of its scripts in order, so its first vars are, in the same
    /// order and with the same numbers, those a scan of `root` makes. They end before the first var
    /// whose name node lies in another script. Only if a scan would still make them (the rules of
    /// `reuse`, for the scripts of `root`; the others do not matter), no script of `root` declares a
    /// Closure namespace, and it is known that the scan of `root` calls no redeclaration handler:
    /// that of the parent called none, or the scripts make as many declarations as vars.
    /// `CLOSURE_RS_GLOBAL_SCOPE_COPY=off` leaves the request to a scan;
    /// `CLOSURE_RS_SCOPE_CACHE=verify` checks the copy against a new scan. Returns whether `reuse`
    /// can hand out a copy now.
    pub(crate) fn copy_first_scripts_of_parent(
        compiler: &mut AbstractCompiler,
        root: NodeId,
        context: &ScopeContext,
    ) -> bool {
        let Some(scripts) = &context.scripts else {
            return false;
        };
        let Some(parent) = root.get_parent(compiler) else {
            return false;
        };
        let cache = &compiler.syntactic_scope_cache;
        let kept_of = |root: NodeId| {
            cache
                .by_root
                .get(root.arena_index())
                .and_then(|slot| NonZeroU32::new(*slot))
                .map(ScopeId)
        };
        let (Some(scope), None) = (kept_of(parent), kept_of(root)) else {
            return false;
        };
        let entry = cache.entries[scope.index()];
        let (Some(all_scripts), Some(all_lists)) = (
            cache.global_scripts.get(&scope),
            cache.global_declarations.get(&scope),
        ) else {
            return false;
        };
        if !*GLOBAL_SCOPE_COPY
            || scripts.is_empty()
            || !parent.is_root(compiler)
            || !all_scripts.starts_with(scripts)
            || all_lists.len() != all_scripts.len()
            || scope.get_parent(compiler).is_some()
            || scripts
                .iter()
                .any(|script| cache.changed_since(*script, entry.scanned_at))
            || (entry.declares_functions && !scope.declared_names_unchanged(compiler))
        {
            return false;
        }
        let lists = &all_lists[..scripts.len()];
        let mut declarations = 0;
        for list in lists {
            let Some(list) = list else {
                return false;
            };
            if list
                .iter()
                .any(|declaration| matches!(declaration, ScriptDeclaration::GoogNamespace(_)))
            {
                return false;
            }
            declarations += list.len();
        }
        // Any var after the first `vars` was made by a script that is not below `root`.
        let vars = scope.count_first_vars(compiler, |name_node| {
            let mut node = name_node;
            while let Some(parent) = node.and_then(|node| node.get_parent(compiler)) {
                if parent == root {
                    return true;
                }
                node = Some(parent);
            }
            false
        });
        if entry.redeclared && declarations != vars {
            return false;
        }
        let entry = Entry {
            redeclared: false,
            ..entry
        };
        let (scripts, lists) = (scripts.clone(), lists.into());
        let copy = scope.copy_as_rescanned(compiler, root, vars);
        Self::keep_copy(compiler, root, copy, entry, scripts, Some(lists));
        true
    }

    /// Keeps `copy` as the scope of the ROOT node `root`, not handed out yet.
    fn keep_copy(
        compiler: &mut AbstractCompiler,
        root: NodeId,
        copy: ScopeId,
        entry: Entry,
        scripts: Box<[NodeId]>,
        lists: Option<GlobalDeclarations>,
    ) {
        let round = compiler.scope_handout_round();
        let cache = &mut compiler.syntactic_scope_cache;
        if cache.by_root.len() <= root.arena_index() {
            grow_column_compact(&mut cache.by_root, root.arena_index() + 1, 0);
        }
        cache.by_root[root.arena_index()] = u32::try_from(copy.index() + 1).unwrap();
        if cache.entries.len() <= copy.index() {
            cache.entries.resize(copy.index() + 1, Entry::default());
        }
        cache.entries[copy.index()] = Entry {
            handed_out_in: round.wrapping_sub(1),
            ..entry
        };
        if let Some(lists) = lists {
            cache.global_declarations.insert(copy, lists);
        }
        cache.global_scripts.insert(copy, scripts);
        copy.set_kept(compiler, true);
    }

    /// Keeps `scope`, just scanned from `root` in `scan_round` `scanned_at`, for reuse;
    /// `redeclared`: whether the scan called the redeclaration handler; `fn_decls`: `(name_node,
    /// name)` pairs for any `Token::FUNCTION`-parented vars declared directly in `scope` by the
    /// scanner (empty for global scopes, which track `declares_functions` via `declares_fn`).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn keep(
        compiler: &mut AbstractCompiler,
        root: NodeId,
        scope: ScopeId,
        scanned_at: u32,
        context: ScopeContext,
        redeclared: bool,
        script_lists: Vec<Option<Arc<[ScriptDeclaration]>>>,
        fn_decls: Vec<(NodeId, JsString)>,
        declares_fn: bool,
    ) {
        let is_global_root = context.scripts.is_some();
        let declares_functions = if is_global_root {
            declares_fn
        } else {
            !fn_decls.is_empty()
        };
        let context_tag = compiler.syntactic_scope_cache.round.wrapping_add(1);
        let entry = Entry {
            scanned_at,
            handed_out_in: compiler.scope_handout_round(),
            context_tag,
            script: context.script,
            change_root: context.change_root,
            kind: context.kind,
            declares_functions,
            redeclared,
        };
        let cache = &mut compiler.syntactic_scope_cache;
        let index = root.arena_index();
        if cache.by_root.len() <= index {
            grow_column_compact(&mut cache.by_root, index + 1, 0);
        }
        let previous = std::mem::replace(
            &mut cache.by_root[index],
            u32::try_from(scope.index() + 1).unwrap(),
        );
        if cache.entries.len() <= scope.index() {
            cache.entries.resize(scope.index() + 1, Entry::default());
        }
        cache.entries[scope.index()] = entry;
        if !fn_decls.is_empty() {
            cache
                .fn_decl_names
                .insert(scope, fn_decls.into_boxed_slice());
        }
        if let Some(scripts) = context.scripts {
            // One list per script, unless a script was not scanned through `scan_script`.
            if script_lists.len() == scripts.len() {
                cache
                    .global_declarations
                    .insert(scope, script_lists.into_boxed_slice());
            }
            cache.global_scripts.insert(scope, scripts);
        }
        if let Some(previous) = NonZeroU32::new(previous) {
            let previous = ScopeId(previous);
            cache.global_scripts.swap_remove(&previous);
            cache.global_declarations.swap_remove(&previous);
            cache.fn_decl_names.remove(&previous);
            previous.set_kept(compiler, false);
        }
        scope.set_kept(compiler, true);
    }

    /// Forgets the kept `scope` (rooted at `root`), whose names were changed by a pass.
    pub(crate) fn evict(compiler: &mut AbstractCompiler, root: NodeId, scope: ScopeId) {
        let cache = &mut compiler.syntactic_scope_cache;
        let slot = &mut cache.by_root[root.arena_index()];
        if *slot as usize == scope.index() + 1 {
            *slot = 0;
        }
        if let Some(entry) = cache.entries.get_mut(scope.index()) {
            entry.context_tag = 0;
        }
        cache.global_scripts.swap_remove(&scope);
        cache.global_declarations.swap_remove(&scope);
        cache.fn_decl_names.remove(&scope);
        scope.set_kept(compiler, false);
    }

    /// Rust-only (performance divergence): the kept global scope of `root`, updated, when the
    /// scripts that changed since it was scanned make the declarations they made then less
    /// some. A scan of the global scope makes the declarations of the top level of each script
    /// in script order (`ScopeScanner::scan_script`): the first declaration of a name makes its
    /// var, the others change nothing. When every changed script declares a subsequence of the
    /// name nodes it declared at the scan, the vars of the declarations left are those of a new
    /// scan, in the same order, except the vars made by the declarations that are gone, which
    /// are removed (`ScopeId::remove_vars_as_rescanned` numbers the vars as a scan would), as
    /// long as no declaration left has the name of one of them and every declared name node left
    /// still has its var's name and is in the tree. `declarations_now` makes the declarations of
    /// a script without making them (`None` when one would go to another scope). A script with a
    /// Closure namespace, whose name is not a NAME, is scanned anew.
    /// `CLOSURE_RS_GLOBAL_SCOPE_UPDATE=off` scans the global scope anew whenever a script changed.
    pub(crate) fn reuse_global_after_removals(
        compiler: &mut AbstractCompiler,
        root: NodeId,
        context: &ScopeContext,
        without_redeclarations: bool,
        declarations_now: DeclarationsNow<'_>,
    ) -> Option<ScopeId> {
        static ENABLED: LazyLock<bool> = LazyLock::new(|| {
            std::env::var("CLOSURE_RS_GLOBAL_SCOPE_UPDATE").as_deref() != Ok("off")
        });
        let scripts = context.scripts.as_ref()?;
        if !*ENABLED {
            return None;
        }
        Self::record_changes(compiler);
        let cache = &compiler.syntactic_scope_cache;
        let slot = *cache.by_root.get(root.arena_index())?;
        let scope = ScopeId(NonZeroU32::new(slot)?);
        let entry = cache.entries[scope.index()];
        if entry.handed_out_in == compiler.scope_handout_round()
            || entry.script.is_some()
            || entry.change_root.is_some()
            || cache.global_scripts.get(&scope) != Some(scripts)
            || scope.get_parent(compiler).is_some()
        {
            return None;
        }
        let lists = cache.global_declarations.get(&scope)?.clone();
        let changed: Vec<usize> = (0..scripts.len())
            .filter(|&i| cache.changed_since(scripts[i], entry.scanned_at))
            .collect();
        let names = |list: &[ScriptDeclaration]| -> Option<Vec<NodeId>> {
            list.iter()
                .map(|declaration| match *declaration {
                    ScriptDeclaration::Name { name, .. } => Some(name),
                    ScriptDeclaration::GoogNamespace(_) => None,
                })
                .collect()
        };
        let mut renewed = Vec::with_capacity(changed.len());
        let mut gone: Vec<NodeId> = Vec::new();
        for i in changed {
            let kept = names(lists[i].as_deref()?)?;
            let now = declarations_now(compiler, scope, scripts[i])?;
            let now_names = names(&now)?;
            // `now_names` must be a subsequence of `kept`.
            let mut k = 0;
            for &name in &now_names {
                while k < kept.len() && kept[k] != name {
                    gone.push(kept[k]);
                    k += 1;
                }
                if k == kept.len() {
                    return None;
                }
                k += 1;
            }
            gone.extend_from_slice(&kept[k..]);
            renewed.push((i, now));
        }
        // The vars made by declarations that are gone, by name, and whether a declaration that is
        // gone found its name declared (it called the redeclaration handler).
        let mut removed_names: IndexMap<JsString, VarId> = IndexMap::default();
        let mut gone_redeclaration = false;
        for &node in &gone {
            let name = node.get_string(compiler);
            let var = scope.get_own_slot(compiler, &name)?;
            if var.get_name_node(compiler) == Some(node) {
                removed_names.insert(name, var);
            } else {
                gone_redeclaration = true;
            }
        }
        // Whether a scan now calls the redeclaration handler: a later declaration of a name finds
        // it declared (the global scope allows shadowing, and the declarations hold no Closure
        // namespace).
        let mut redeclared = entry.redeclared;
        if !removed_names.is_empty() || (redeclared && gone_redeclaration) {
            let renewed_at: IndexMap<usize, &Vec<ScriptDeclaration>> =
                renewed.iter().map(|(i, now)| (*i, now)).collect();
            let mut declared: IndexMap<&JsString, NodeId> = IndexMap::default();
            redeclared = false;
            for (i, list) in lists.iter().enumerate() {
                let declarations: &[ScriptDeclaration] = match renewed_at.get(&i) {
                    Some(now) => now,
                    None => list.as_deref()?,
                };
                for declaration in declarations {
                    let ScriptDeclaration::Name { name, .. } = *declaration else {
                        return None;
                    };
                    let spelling = name.get_string_ref(compiler);
                    if removed_names.contains_key(spelling) {
                        return None;
                    }
                    if let Some(&first) = declared.get(spelling) {
                        redeclared |= first != name;
                    } else {
                        declared.insert(spelling, name);
                    }
                }
            }
        }
        if without_redeclarations && redeclared {
            return None;
        }
        let removed: IndexSet<VarId> = removed_names.into_values().collect();
        // Every declared name left must still be the name of its node.
        if !scope.declared_names_unchanged_except(compiler, &removed) {
            return None;
        }
        if !removed.is_empty() {
            scope.remove_vars_as_rescanned(compiler, &removed);
        }
        let scanned_at = Self::scan_round(compiler);
        let pass_index = compiler.scope_handout_round();
        let cache = &mut compiler.syntactic_scope_cache;
        let current_tag = cache.round.wrapping_add(1);
        let mut lists = lists.into_vec();
        for (i, now) in renewed {
            let now: Arc<[ScriptDeclaration]> = now.into();
            cache
                .script_declarations
                .insert(scripts[i], (scanned_at, Arc::clone(&now)));
            lists[i] = Some(now);
        }
        cache
            .global_declarations
            .insert(scope, lists.into_boxed_slice());
        let entry = &mut cache.entries[scope.index()];
        entry.scanned_at = scanned_at;
        entry.handed_out_in = pass_index;
        entry.context_tag = current_tag;
        entry.redeclared = redeclared;
        Some(scope)
    }

    /// Rust-only (performance divergence): the kept global scope of `root`, updated to what a scan
    /// of it makes now, without making again the vars that a scan would make the same (Java scans
    /// the global scope anew for every request; a loop pass changes a few scripts, while each
    /// scan declares every extern and program global).
    ///
    /// A scan of a global scope rooted at a ROOT node makes the declarations of the top level of
    /// each of its scripts, in script order (`ScopeScanner::scan_script`), each through
    /// `declareVar`: the first declaration of a name makes a var of that name for the name node,
    /// with the input of its script and the next number; a later one finds the name declared and
    /// calls the redeclaration handler, unless the name's var is for the same node (a global scope
    /// allows shadowing and has no `arguments`). The declarations of each script are those kept
    /// for it while it is unchanged (no change recorded in its change scope since the scope was
    /// scanned, and each declared name node still in place under the same parent with a name),
    /// else those a scan of its top level makes now (`declarations_now`, `None` when one would go
    /// to another scope); the string of each name node is read now (the name of a function
    /// declaration lies in the function's change scope). Going through them in order, this finds
    /// the vars the scan makes, in its order: where the scope has a var of the name that no
    /// earlier declaration took, for the same node and with the same input, that var (renumbered;
    /// its fields are those a new var would have), else a new var; and whether the scan calls the
    /// redeclaration handler. A var of the scope that no declaration takes is dropped. A Closure
    /// namespace (an implicit var, which later declarations change or undeclare) in any script
    /// leaves the scope to a new scan. When `without_redeclarations` and the scan calls the
    /// handler, nothing is changed. `CLOSURE_RS_GLOBAL_SCOPE_MERGE=off` leaves the update to the
    /// other ways; `CLOSURE_RS_SCOPE_CACHE=verify` checks the result against a new scan.
    pub(crate) fn reuse_global_merged(
        compiler: &mut AbstractCompiler,
        root: NodeId,
        context: &ScopeContext,
        without_redeclarations: bool,
        declarations_now: DeclarationsNow<'_>,
    ) -> Option<ScopeId> {
        static ENABLED: LazyLock<bool> = LazyLock::new(|| {
            std::env::var("CLOSURE_RS_GLOBAL_SCOPE_MERGE").as_deref() != Ok("off")
        });
        let scripts = context.scripts.as_ref()?;
        if !*ENABLED {
            return None;
        }
        Self::record_changes(compiler);
        let cache = &compiler.syntactic_scope_cache;
        let slot = *cache.by_root.get(root.arena_index())?;
        let scope = ScopeId(NonZeroU32::new(slot)?);
        let entry = cache.entries[scope.index()];
        if entry.handed_out_in == compiler.scope_handout_round()
            || entry.script.is_some()
            || entry.change_root.is_some()
            || scope.get_parent(compiler).is_some()
        {
            return None;
        }
        let old_scripts = cache.global_scripts.get(&scope)?;
        let old_lists = cache.global_declarations.get(&scope)?;
        let same_scripts = **old_scripts == **scripts;
        let old_positions: IndexMap<NodeId, usize> = if same_scripts {
            IndexMap::default()
        } else {
            old_scripts
                .iter()
                .enumerate()
                .map(|(i, &script)| (script, i))
                .collect()
        };
        // The declarations of each script now: the kept ones of an unchanged script, else `None`
        // (found below).
        let ast = &compiler.ast;
        let mut lists: Vec<Option<Arc<[ScriptDeclaration]>>> = Vec::with_capacity(scripts.len());
        for (i, &script) in scripts.iter().enumerate() {
            let old = if same_scripts {
                Some(i)
            } else {
                old_positions.get(&script).copied()
            };
            let kept = old
                .and_then(|old| old_lists.get(old))
                .and_then(Option::as_ref)
                .filter(|list| {
                    !cache.changed_since(script, entry.scanned_at)
                        && list.iter().all(|declaration| match *declaration {
                            ScriptDeclaration::Name { name, parent } => {
                                name.get_parent(ast) == parent
                                    && (!name.is_name(ast) || !name.get_string_ref(ast).is_empty())
                            }
                            ScriptDeclaration::GoogNamespace(_) => false,
                        })
                })
                .cloned();
            lists.push(kept);
        }
        let mut renewed = Vec::new();
        for (i, &script) in scripts.iter().enumerate() {
            if lists[i].is_none() {
                let now: Arc<[ScriptDeclaration]> =
                    declarations_now(compiler, scope, script)?.into();
                if now
                    .iter()
                    .any(|declaration| matches!(declaration, ScriptDeclaration::GoogNamespace(_)))
                {
                    return None;
                }
                lists[i] = Some(Arc::clone(&now));
                renewed.push((i, now));
            }
        }
        let inputs: Vec<Option<CompilerInput>> = scripts
            .iter()
            .map(|script| {
                script
                    .get_input_id(compiler)
                    .and_then(|id| compiler.get_input(&id).cloned())
            })
            .collect();
        // The vars the scan makes, in order, and whether it calls the redeclaration handler.
        let ast = &compiler.ast;
        let arena = crate::scope::ScopeArena::read(compiler);
        let vars = &arena.scopes[scope.index()].abstract_scope.vars;
        // Per var of the scope: the name node of the var the scan makes for its name, once a
        // declaration made it.
        let mut taken: Vec<Option<NodeId>> = vec![None; vars.len()];
        let mut new_names: IndexMap<&JsString, NodeId> = IndexMap::default();
        let mut order: Vec<RescannedVar> = Vec::with_capacity(vars.len());
        let mut redeclared = false;
        // The position after the last var kept so far: in code that changed little, the next
        // declaration that makes a var makes the var at this position, which is checked first.
        let mut next = 0;
        for (i, list) in lists.iter().enumerate() {
            for declaration in list.as_deref().unwrap() {
                let ScriptDeclaration::Name { name: node, .. } = *declaration else {
                    return None;
                };
                let name = node.get_string_ref(ast);
                // The var at `next` has this name (so a lookup of the name finds it there) and
                // this node: unless an earlier declaration took it, it is kept.
                if let Some((next_name, next_var)) = vars.get_index(next)
                    && taken[next].is_none()
                    && let var = &arena.vars[next_var.index()]
                    && var.name_node == Some(node)
                    && next_name == name
                    && var.input == inputs[i]
                    && var.implicit_goog_namespace_strength.is_none()
                {
                    taken[next] = Some(node);
                    order.push(RescannedVar::Kept(next));
                    next += 1;
                    continue;
                }
                if let Some(position) = vars.get_index_of(name) {
                    if let Some(made_for) = taken[position] {
                        redeclared |= made_for != node;
                        continue;
                    }
                    taken[position] = Some(node);
                    let var = &arena.vars[vars.get_index(position).unwrap().1.index()];
                    if var.name_node == Some(node)
                        && var.input == inputs[i]
                        && var.implicit_goog_namespace_strength.is_none()
                    {
                        order.push(RescannedVar::Kept(position));
                        next = next.max(position + 1);
                    } else {
                        order.push(RescannedVar::New {
                            name_node: node,
                            input: inputs[i].clone(),
                        });
                    }
                } else if let Some(&made_for) = new_names.get(name) {
                    redeclared |= made_for != node;
                    continue;
                } else {
                    new_names.insert(name, node);
                    order.push(RescannedVar::New {
                        name_node: node,
                        input: inputs[i].clone(),
                    });
                }
            }
        }
        if without_redeclarations && redeclared {
            return None;
        }
        let declares_new_function = order.iter().any(|var| match var {
            RescannedVar::New { name_node, .. } => name_node
                .get_parent(ast)
                .is_some_and(|parent| parent.is_function(ast)),
            RescannedVar::Kept(_) => false,
        });
        scope.rebuild_vars_as_rescanned(compiler, &order);
        let scanned_at = Self::scan_round(compiler);
        let pass_index = compiler.scope_handout_round();
        let cache = &mut compiler.syntactic_scope_cache;
        let current_tag = cache.round.wrapping_add(1);
        for (i, now) in renewed {
            cache
                .script_declarations
                .insert(scripts[i], (scanned_at, now));
        }
        cache
            .global_declarations
            .insert(scope, lists.into_boxed_slice());
        if !same_scripts {
            cache.global_scripts.insert(scope, scripts.clone());
        }
        let entry = &mut cache.entries[scope.index()];
        entry.scanned_at = scanned_at;
        entry.handed_out_in = pass_index;
        entry.context_tag = current_tag;
        entry.redeclared = redeclared;
        entry.declares_functions |= declares_new_function;
        Some(scope)
    }

    /// The declarations recorded for the top level of `script`, while nothing in it changed and
    /// every declared name node is still in place with a name.
    pub(crate) fn script_declarations(
        compiler: &mut AbstractCompiler,
        script: NodeId,
    ) -> Option<Arc<[ScriptDeclaration]>> {
        Self::record_changes(compiler);
        let cache = &compiler.syntactic_scope_cache;
        let (scanned_at, declarations) = cache.script_declarations.get(&script)?;
        if cache.changed_since(script, *scanned_at) {
            return None;
        }
        // A function declaration's name node lies in the function's change scope.
        let in_place = declarations.iter().all(|declaration| match *declaration {
            ScriptDeclaration::Name { name, parent } => {
                name.get_parent(compiler) == parent
                    && (!name.is_name(compiler) || !name.get_string_ref(compiler).is_empty())
            }
            ScriptDeclaration::GoogNamespace(_) => true,
        });
        in_place.then(|| Arc::clone(declarations))
    }

    /// Keeps the declarations of the top level of `script`, scanned in `scan_round` `scanned_at`.
    pub(crate) fn keep_script_declarations(
        compiler: &mut AbstractCompiler,
        script: NodeId,
        scanned_at: u32,
        declarations: Arc<[ScriptDeclaration]>,
    ) {
        compiler
            .syntactic_scope_cache
            .script_declarations
            .insert(script, (scanned_at, declarations));
    }

    /// Whether reused scopes are checked against a new scan.
    pub(crate) fn verifying() -> bool {
        *MODE == Mode::Verify
    }

    /// Panics unless `reused` declares the same vars, in the same order, as the new scan `fresh`,
    /// at the same depth, and its scan called a redeclaration handler as `fresh_redeclared` says.
    pub(crate) fn verify(
        compiler: &AbstractCompiler,
        reused: ScopeId,
        fresh: ScopeId,
        fresh_redeclared: bool,
    ) {
        if let Some(entry) = compiler.syntactic_scope_cache.entries.get(reused.index()) {
            assert!(
                entry.redeclared == fresh_redeclared,
                "syntactic scope cache: reused scope of {} redeclared {}, a new scan {}",
                reused.get_root_node(compiler).to_string(compiler),
                entry.redeclared,
                fresh_redeclared
            );
        }
        assert!(
            reused.get_depth(compiler) == fresh.get_depth(compiler),
            "syntactic scope cache: reused scope of {} at depth {}, a new scan at depth {}",
            reused.get_root_node(compiler).to_string(compiler),
            reused.get_depth(compiler),
            fresh.get_depth(compiler)
        );
        let describe = |scope: ScopeId| -> Vec<String> {
            scope
                .get_var_iterable(compiler)
                .into_iter()
                .map(|var| {
                    format!(
                        "{}@{:?}#{} in {:?} goog:{}",
                        var.get_name(compiler),
                        var.get_name_node(compiler),
                        var.get_index(compiler),
                        var.get_input(compiler)
                            .map(|input| input.get_name().to_owned()),
                        var.is_implicit_goog_namespace(compiler)
                    )
                })
                .collect()
        };
        let (a, b) = (describe(reused), describe(fresh));
        assert!(
            a == b,
            "syntactic scope cache: reused scope of {} differs from a new scan:\nreused {a:?}\nnew    {b:?}",
            reused.get_root_node(compiler).to_string(compiler)
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recheck_global_function_names_after_an_edit_inside_the_function() {
        use crate::{
            compiler::Compiler, compiler_options::CompilerOptions, source_file::SourceFile,
            syntactic_scope_creator::SyntacticScopeCreator,
        };
        let mut compiler = Compiler::new();
        let file = SourceFile::from_code("input.js", "function before() {}");
        compiler.init(&[], &[Arc::new(file)], CompilerOptions::new());
        compiler.parse_inputs();
        let root = compiler.get_root().unwrap();
        let script = compiler.get_script_node("input.js").unwrap();
        let function = script.get_first_child(&compiler).unwrap();
        let name = function.get_first_child(&compiler).unwrap();
        let mut creator = SyntacticScopeCreator::new();
        let before = JsString::from("before");
        let after = JsString::from("after");
        for _ in 0..2 {
            compiler.start_scope_handout_round();
            let scope = creator.create_scope(&mut compiler, root, None);
            assert!(scope.get_own_slot(&mut compiler, &before).is_some());
        }
        // This edits the function's change scope without editing the script's.
        name.set_string(&mut compiler, &after);
        compiler.start_scope_handout_round();
        let scope = creator.create_scope(&mut compiler, root, None);
        assert!(scope.get_own_slot(&mut compiler, &before).is_none());
        assert!(scope.get_own_slot(&mut compiler, &after).is_some());
    }

    fn compiler_of(externs: &[&str], inputs: &[&str]) -> crate::compiler::Compiler {
        use crate::source_file::SourceFile;
        let files = |prefix: &str, codes: &[&str]| -> Vec<_> {
            codes
                .iter()
                .enumerate()
                .map(|(i, code)| Arc::new(SourceFile::from_code(&format!("{prefix}{i}.js"), *code)))
                .collect()
        };
        let mut compiler = crate::compiler::Compiler::new();
        compiler.init(
            &files("extern", externs),
            &files("input", inputs),
            crate::compiler_options::CompilerOptions::new(),
        );
        compiler.parse_inputs();
        compiler
    }

    fn names(compiler: &crate::compiler::Compiler, scope: ScopeId) -> Vec<String> {
        let vars = scope.get_var_iterable(compiler).into_iter().enumerate();
        vars.map(|(i, var)| {
            assert_eq!(var.get_index(compiler), i32::try_from(i).unwrap());
            assert_eq!(var.get_scope(compiler), scope);
            var.get_name(compiler).to_string()
        })
        .collect()
    }

    #[test]
    fn a_pass_gets_a_global_scope_of_its_own_for_every_request() {
        use crate::syntactic_scope_creator::SyntacticScopeCreator;
        let mut compiler = compiler_of(
            &["var e1; function e2() {} var e1;"],
            &["var a; function b() {} let c;"],
        );
        let root = compiler.get_root().unwrap();
        let mut creator = SyntacticScopeCreator::new();
        compiler.start_scope_handout_round();
        let scopes: Vec<_> = (0..3)
            .map(|_| creator.create_scope(&mut compiler, root, None))
            .collect();
        let a = JsString::from("a");
        for (i, scope) in scopes.iter().enumerate() {
            assert_eq!(names(&compiler, *scope), ["e1", "e2", "a", "b", "c"]);
            for other in &scopes[..i] {
                assert_ne!(scope, other);
                assert_ne!(
                    scope.get_own_slot(&mut compiler, &a),
                    other.get_own_slot(&mut compiler, &a)
                );
            }
        }
        // What the pass does to a scope shows in no other scope.
        let var = scopes[2].get_own_slot(&mut compiler, &a).unwrap();
        scopes[2].undeclare(&mut compiler, var);
        assert_eq!(names(&compiler, scopes[1]), ["e1", "e2", "a", "b", "c"]);
        let scope = creator.create_scope(&mut compiler, root, None);
        assert_eq!(names(&compiler, scope), ["e1", "e2", "a", "b", "c"]);
        // Nor is a scope copied that no longer is what a scan makes.
        let function = compiler.get_script_node("input0.js").unwrap();
        let function = function.get_second_child(&compiler).unwrap();
        let name = function.get_first_child(&compiler).unwrap();
        name.set_string(&mut compiler, &JsString::from("d"));
        let scope = creator.create_scope(&mut compiler, root, None);
        assert_eq!(names(&compiler, scope), ["e1", "e2", "a", "d", "c"]);
    }

    #[test]
    fn the_scope_of_the_externs_is_the_start_of_the_global_scope() {
        use crate::syntactic_scope_creator::SyntacticScopeCreator;
        for (externs, inputs, expected) in [
            // The code declares names of the externs again.
            (
                &["var e1;", "function e2() {} var e3;"][..],
                &["var e2; var a;", "var e1;"][..],
                &["e1", "e2", "e3"][..],
            ),
            // The externs do.
            (&["var e1; var e2;", "var e1;"], &["var a;"], &["e1", "e2"]),
            (&["var e1; var e1;", "var e2;"], &[""], &["e1", "e2"]),
            (&["", ""], &["var a;"], &[]),
        ] {
            let mut compiler = compiler_of(externs, inputs);
            let root = compiler.get_root().unwrap();
            let externs_root = compiler.get_externs_root().unwrap();
            let mut creator = SyntacticScopeCreator::new();
            compiler.start_scope_handout_round();
            creator.create_scope(&mut compiler, root, None);
            let scope = creator.create_scope(&mut compiler, externs_root, None);
            assert_eq!(names(&compiler, scope), expected);
            assert_eq!(scope.get_root_node(&compiler), externs_root);
        }
    }

    #[test]
    fn a_flag_change_leaves_other_statements_unchanged_since_a_clock() {
        let mut compiler = crate::compiler::Compiler::new();
        let script = compiler.parse_test_code("f(); g();");
        let first = script.get_first_child(&compiler).unwrap();
        let second = first.get_next(&compiler).unwrap();
        SyntacticScopeCache::drain_changes(&mut compiler);
        // The first drain starts a new epoch, which is no part of a clock.
        let old = SyntacticScopeCache::change_clock(&compiler);
        let call = second.get_first_child(&compiler).unwrap();
        let no_side_effects = closure_rhino::node::SideEffectFlags::NO_SIDE_EFFECTS;
        call.set_side_effect_flags(&mut compiler, no_side_effects);
        SyntacticScopeCache::drain_changes(&mut compiler);
        let new = SyntacticScopeCache::change_clock(&compiler);
        assert_ne!(old, new);
        let cache = &compiler.syntactic_scope_cache;
        assert!(cache.recorded_unchanged_since(first, old));
        assert!(!cache.recorded_unchanged_since(second, old));
        assert!(cache.recorded_unchanged_since(second, new));
        // A clock from before a reset says nothing.
        assert!(!cache.recorded_unchanged_since(first, (old.0, old.1, old.2.wrapping_sub(1))));

        first.detach(&mut compiler);
        SyntacticScopeCache::drain_changes(&mut compiler);
        let cache = &compiler.syntactic_scope_cache;
        assert!(!cache.recorded_unchanged_since(script, new));
        assert!(cache.recorded_unchanged_since(second, new));
    }

    /// A watched snapshot `function e() { p; }` in a ROOT, and a SCRIPT of `count` statements
    /// `a;` in another.
    fn snapshot_and_program(count: usize) -> (crate::compiler::Compiler, [NodeId; 5]) {
        let mut compiler = crate::compiler::Compiler::new();
        let ast = &mut compiler.ast;
        ast.track_changes();
        let start = ast.node_count();
        let snapshot = ast.new_node(Token::SCRIPT);
        let name = ast.new_string_with_token(Token::NAME, "e");
        let params = ast.new_node(Token::PARAM_LIST);
        let p = ast.new_string_with_token(Token::NAME, "p");
        let statement = ast.new_node_with_child(Token::EXPR_RESULT, p);
        let body = ast.new_node_with_child(Token::BLOCK, statement);
        let function = ast.new_node_with_children3(Token::FUNCTION, name, params, body);
        snapshot.add_child_to_back(ast, function);
        ast.watch_parsed_nodes(start, snapshot, &7u8);
        let program = ast.new_node(Token::SCRIPT);
        for _ in 0..count {
            let a = ast.new_string_with_token(Token::NAME, "a");
            let statement = ast.new_node_with_child(Token::EXPR_RESULT, a);
            program.add_child_to_back(ast, statement);
        }
        let externs = ast.new_node_with_child(Token::ROOT, snapshot);
        let root = ast.new_node_with_child(Token::ROOT, program);
        SyntacticScopeCache::drain_changes(&mut compiler);
        (compiler, [snapshot, function, p, externs, root])
    }

    fn rename_all(compiler: &mut crate::compiler::Compiler, root: NodeId) {
        let mut next = root
            .get_first_child(compiler)
            .and_then(|script| script.get_first_child(compiler));
        while let Some(statement) = next {
            next = statement.get_next(compiler);
            let name = statement.get_first_child(compiler).unwrap();
            name.set_string(compiler, "b");
        }
    }

    #[test]
    fn a_coarse_round_changes_all_nodes_but_those_of_untouched_snapshots() {
        let (mut compiler, [snapshot, function, p, externs, root]) = snapshot_and_program(200);
        let before = SyntacticScopeCache::change_clock(&compiler);
        let mark = SyntacticScopeCache::change_mark(&mut compiler);
        rename_all(&mut compiler, root);
        // One node of the program does not change, and counts as changed nevertheless.
        let statement = compiler.ast.new_node(Token::EMPTY);
        SyntacticScopeCache::drain_changes_coarsely(&mut compiler);
        let cache = &compiler.syntactic_scope_cache;
        cache.verify_coarse_round(&compiler.ast, &[root.get_first_child(&compiler).unwrap()]);
        for n in [snapshot, function, p] {
            assert!(cache.recorded_unchanged_since(n, before));
        }
        assert!(!cache.recorded_unchanged_since(statement, before));
        assert!(!cache.recorded_unchanged_since(root.get_first_child(&compiler).unwrap(), before));
        assert!(cache.recorded_deep_stamp(root).structural > before.0);
        assert!(SyntacticScopeCache::take_changed_functions(&mut compiler).is_none());
        assert!(SyntacticScopeCache::nodes_changed_since(&mut compiler, &mark, false).is_none());
        // The rounds after it are ordinary ones.
        let after = SyntacticScopeCache::change_clock(&compiler);
        p.set_string(&mut compiler, "q");
        SyntacticScopeCache::drain_changes(&mut compiler);
        let cache = &compiler.syntactic_scope_cache;
        assert!(!cache.recorded_unchanged_since(function, after));
        assert!(cache.recorded_unchanged_since(root, after));
        assert!(cache.recorded_deep_stamp(externs).structural > after.0);
    }

    #[test]
    fn a_coarse_round_stamps_what_changed_in_a_snapshot() {
        let (mut compiler, [snapshot, function, p, externs, root]) = snapshot_and_program(200);
        let before = SyntacticScopeCache::change_clock(&compiler);
        rename_all(&mut compiler, root);
        p.set_string(&mut compiler, "q");
        SyntacticScopeCache::drain_changes_coarsely(&mut compiler);
        let cache = &compiler.syntactic_scope_cache;
        assert!(!cache.recorded_unchanged_since(function, before));
        assert!(cache.recorded_unchanged_since(snapshot, before));
        assert!(cache.recorded_deep_stamp(snapshot).structural > before.0);
        assert!(cache.recorded_deep_stamp(externs).structural > before.0);
    }

    #[test]
    fn a_coarse_round_stamps_snapshots_with_other_nodes_in_them() {
        let (mut compiler, [snapshot, function, p, _, root]) = snapshot_and_program(200);
        let ast = &mut compiler.ast;
        let own = ast.new_string_with_token(Token::NAME, "own");
        let statement = ast.new_node_with_child(Token::EXPR_RESULT, own);
        let body = function.get_last_child(ast).unwrap();
        body.add_child_to_back(ast, statement);
        SyntacticScopeCache::drain_changes(&mut compiler);
        let before = SyntacticScopeCache::change_clock(&compiler);
        rename_all(&mut compiler, root);
        own.set_string(&mut compiler, "other");
        SyntacticScopeCache::drain_changes_coarsely(&mut compiler);
        let cache = &compiler.syntactic_scope_cache;
        cache.verify_coarse_round(&compiler.ast, &[own]);
        for n in [snapshot, function, p] {
            assert!(!cache.recorded_unchanged_since(n, before));
        }
    }

    #[test]
    fn a_few_changes_are_followed_one_by_one() {
        let (mut compiler, [.., root]) = snapshot_and_program(2000);
        let program = root.get_first_child(&compiler).unwrap();
        let first = program.get_first_child(&compiler).unwrap();
        let second = first.get_next(&compiler).unwrap();
        let before = SyntacticScopeCache::change_clock(&compiler);
        let name = first.get_first_child(&compiler).unwrap();
        name.set_string(&mut compiler, "b");
        SyntacticScopeCache::drain_changes_coarsely(&mut compiler);
        let cache = &compiler.syntactic_scope_cache;
        assert!(!cache.recorded_unchanged_since(first, before));
        assert!(cache.recorded_unchanged_since(second, before));
    }

    fn stamped(ast: &Ast, n: NodeId) -> Vec<NodeId> {
        let mut roots = Vec::new();
        let token = n.get_token(ast);
        let cls = decl_token_class(token);
        if cls != 0 {
            stamp_declaration_change_with_token(ast, n, token, cls, |root| {
                roots.push(root);
                true
            });
        }
        roots
    }

    /// `function f(p = d) { var x = init(); g(); if (c) { let y; } class C { m() {} } }`
    #[test]
    fn declaration_changes_stamp_the_scope_roots_that_read_them() {
        let mut ast = Ast::new();
        let name = |ast: &mut Ast, s: &str| ast.new_string_with_token(Token::NAME, s);
        let f = name(&mut ast, "f");
        let p = name(&mut ast, "p");
        let d = name(&mut ast, "d");
        let default_value = ast.new_node_with_children2(Token::DEFAULT_VALUE, p, d);
        let params = ast.new_node_with_child(Token::PARAM_LIST, default_value);
        let init_callee = name(&mut ast, "init");
        let init = ast.new_node_with_child(Token::CALL, init_callee);
        let x = name(&mut ast, "x");
        x.add_child_to_back(&mut ast, init);
        let var = ast.new_node_with_child(Token::VAR, x);
        let g = name(&mut ast, "g");
        let call = ast.new_node_with_child(Token::CALL, g);
        let expr = ast.new_node_with_child(Token::EXPR_RESULT, call);
        let c = name(&mut ast, "c");
        let y = name(&mut ast, "y");
        let let_node = ast.new_node_with_child(Token::LET, y);
        let inner_block = ast.new_node_with_child(Token::BLOCK, let_node);
        let if_node = ast.new_node_with_children2(Token::IF, c, inner_block);
        let class_name = name(&mut ast, "C");
        let extends = ast.new_node(Token::EMPTY);
        let method_name = name(&mut ast, "");
        let method_params = ast.new_node(Token::PARAM_LIST);
        let method_body = ast.new_node(Token::BLOCK);
        let method =
            ast.new_node_with_children3(Token::FUNCTION, method_name, method_params, method_body);
        let member = ast.new_string_with_token(Token::MEMBER_FUNCTION_DEF, "m");
        member.add_child_to_back(&mut ast, method);
        let members = ast.new_node_with_child(Token::CLASS_MEMBERS, member);
        let class = ast.new_node_with_children3(Token::CLASS, class_name, extends, members);
        let body = ast.new_node_with_child(Token::BLOCK, var);
        for statement in [expr, if_node, class] {
            body.add_child_to_back(&mut ast, statement);
        }
        let function = ast.new_node_with_children3(Token::FUNCTION, f, params, body);
        let script = ast.new_node_with_child(Token::SCRIPT, function);

        // Inside expressions: no scan reads them.
        for n in [init, init_callee, call, g, expr, c, d, members, member] {
            assert_eq!(stamped(&ast, n), [], "{}", n.to_string(&ast));
        }
        // A declared name, its declaration and the statement lists up to the function body.
        assert_eq!(stamped(&ast, x), [body]);
        assert_eq!(stamped(&ast, var), [body]);
        assert_eq!(stamped(&ast, body), [body]);
        assert_eq!(stamped(&ast, if_node), [body]);
        // A nested block, and the body that hoists `var`s out of it.
        assert_eq!(stamped(&ast, y), [inner_block, body]);
        // The class scope and the scope that declares the class.
        assert_eq!(stamped(&ast, class_name), [class, body]);
        assert_eq!(stamped(&ast, class), [class, body]);
        // Parameters and the function's name: the function and its body.
        assert_eq!(stamped(&ast, p), [function, body]);
        assert_eq!(stamped(&ast, default_value), [function, body]);
        assert_eq!(stamped(&ast, f), [function, body]);
        assert_eq!(stamped(&ast, function), [function, body]);
        // A method is a change scope of its own.
        assert_eq!(stamped(&ast, method_body), [method_body]);
        assert_eq!(stamped(&ast, method), [method, method_body]);
        // The top level of a script.
        assert_eq!(stamped(&ast, script), [script]);
        // A detached node.
        let detached = name(&mut ast, "z");
        assert_eq!(stamped(&ast, detached), []);
    }
}
