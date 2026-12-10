/*
 * Copyright 2017 The Closure Compiler Authors.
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
// Ported from Closure Compiler (https://github.com/google/closure-compiler), commit ab8910a:
//   src/com/google/javascript/jscomp/CrossChunkReferenceCollector.java.

//! Port of CrossChunkReferenceCollector.java: collects global variable references for use by
//! CrossChunkCodeMotion.

use crate::abstract_compiler::AbstractCompiler;
use crate::basic_block::BasicBlock;
use crate::compiler_input::CompilerInput;
use crate::compiler_pass::CompilerPass;
use crate::cross_chunk_method_motion::CrossChunkMethodMotion;
use crate::evaluation_order::EvaluationOrder;
use crate::js_chunk::JSChunk;
use crate::node_traversal::NodeTraversal;
use crate::node_util::NodeUtil;
use crate::parallel_parse;
use crate::reference::Reference;
use crate::reference_collection::ReferenceCollection;
use crate::reference_collector::{Behavior, CacheOf, LeafScreen, ReferenceCollector};
use crate::reference_map::ReferenceMap;
use crate::scope::ScopeId;
use crate::scope_creator::ScopeCreator;
use crate::syntactic_scope_creator::SyntacticScopeCreator;
use crate::var::VarId;
use closure_rhino::fast_hash::{IndexMap, LookupMap, LookupSet};
use closure_rhino::input_id::InputKey;
use closure_rhino::js_string::JsString;
use closure_rhino::node::{Ast, NodeId};
use closure_rhino::token::Token;
use closure_rhino::{check_argument, check_not_null, check_state};
use std::rc::Rc;
use std::sync::LazyLock;
use std::sync::atomic::{AtomicBool, Ordering};

/// Rust-only (performance divergence): controls fast early-skip in `CrossChunkCodeMotion` and
/// selective global-name + parallel function-skip collection in `CrossChunkReferenceCollector`
/// (`CLOSURE_RS_CCCM_FAST=off|verify`).
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum CccmFastMode {
    On,
    Off,
    Verify,
}

static CCCM_FAST_MODE: LazyLock<CccmFastMode> =
    LazyLock::new(|| match std::env::var("CLOSURE_RS_CCCM_FAST").as_deref() {
        Ok("off") => CccmFastMode::Off,
        Ok("verify") => CccmFastMode::Verify,
        _ => CccmFastMode::On,
    });

#[inline]
pub(crate) fn cccm_fast_mode() -> CccmFastMode {
    *CCCM_FAST_MODE
}

#[inline]
fn bloom_word_bit(name: &JsString) -> (usize, u64) {
    let h = (name.hash_code() as u32).wrapping_mul(0x9e37_79b1);
    (((h >> 26) & 63) as usize, 1u64 << ((h >> 20) & 63))
}

#[inline]
fn bloom_insert(bloom: &mut [u64; 64], name: &JsString) {
    let (word, bit) = bloom_word_bit(name);
    bloom[word] |= bit;
}

#[inline]
fn bloom_contains(bloom: &[u64; 64], name: &JsString) -> bool {
    let (word, bit) = bloom_word_bit(name);
    bloom[word] & bit != 0
}

#[derive(Clone, Copy)]
struct ScanUnit {
    first: NodeId,
    count: u32,
}

const CCCM_SPLIT_CHARS: usize = 128_000;
const CCCM_CHUNK_CHARS: usize = 64_000;
const CCCM_PARALLEL_MIN_CHARS: usize = 750_000;

#[inline]
fn node_should_split(ast: &Ast, n: NodeId) -> bool {
    if n.get_length(ast).max(0) as usize >= CCCM_SPLIT_CHARS {
        return true;
    }
    if matches!(
        n.get_token(ast),
        Token::EXPR_RESULT
            | Token::CALL
            | Token::NOT
            | Token::VOID
            | Token::ASSIGN
            | Token::VAR
            | Token::LET
            | Token::CONST
    ) {
        let mut c = n.get_first_child(ast);
        while let Some(ch) = c {
            if ch.get_length(ast).max(0) as usize >= CCCM_SPLIT_CHARS {
                return true;
            }
            c = ch.get_next(ast);
        }
    }
    false
}

fn push_scan_siblings(
    ast: &Ast,
    first_child: Option<NodeId>,
    depth: u8,
    direct_hits: &mut Vec<NodeId>,
    units: &mut Vec<ScanUnit>,
    node_matches: &impl Fn(&Ast, NodeId) -> bool,
) {
    let mut chunk_first: Option<NodeId> = None;
    let mut chunk_count: u32 = 0;
    let mut chunk_chars: usize = 0;
    let flush = |first: &mut Option<NodeId>,
                 count: &mut u32,
                 chars: &mut usize,
                 units: &mut Vec<ScanUnit>| {
        if let Some(f) = first.take() {
            units.push(ScanUnit {
                first: f,
                count: *count,
            });
            *count = 0;
            *chars = 0;
        }
    };
    let mut cur = first_child;
    while let Some(n) = cur {
        let len = n.get_length(ast).max(0) as usize;
        if depth < 8 && n.has_children(ast) && node_should_split(ast, n) {
            flush(&mut chunk_first, &mut chunk_count, &mut chunk_chars, units);
            if node_matches(ast, n) {
                direct_hits.push(n);
            }
            push_scan_siblings(
                ast,
                n.get_first_child(ast),
                depth + 1,
                direct_hits,
                units,
                node_matches,
            );
            cur = n.get_next(ast);
            continue;
        }
        if len >= CCCM_CHUNK_CHARS {
            flush(&mut chunk_first, &mut chunk_count, &mut chunk_chars, units);
            units.push(ScanUnit { first: n, count: 1 });
            cur = n.get_next(ast);
            continue;
        }
        if chunk_first.is_some() && chunk_chars + len > CCCM_CHUNK_CHARS {
            flush(&mut chunk_first, &mut chunk_count, &mut chunk_chars, units);
        }
        if chunk_first.is_none() {
            chunk_first = Some(n);
        }
        chunk_count += 1;
        chunk_chars += len.max(64);
        cur = n.get_next(ast);
    }
    flush(&mut chunk_first, &mut chunk_count, &mut chunk_chars, units);
}

fn scan_subtree_hits(
    ast: &Ast,
    start: NodeId,
    out: &mut Vec<NodeId>,
    node_matches: &impl Fn(&Ast, NodeId) -> bool,
) {
    let mut stack = vec![start];
    while let Some(n) = stack.pop() {
        if node_matches(ast, n) {
            out.push(n);
        }
        let mut child = n.get_first_child(ast);
        while let Some(c) = child {
            stack.push(c);
            child = c.get_next(ast);
        }
    }
}

/// Rust-only (performance divergence): selective filter restricting `CrossChunkReferenceCollector`
/// to non-exported global names declared in `root`, skipping functions whose subtrees mention none
/// of them (while always keeping direct top-level `FUNCTION` statements so `top_level_statements`
/// stays exact).
struct SelectiveGlobalFilter {
    needed_names: LookupSet<JsString>,
    bloom: [u64; 64],
    fns_to_enter: LookupSet<NodeId>,
}

impl SelectiveGlobalFilter {
    fn build(compiler: &mut AbstractCompiler, root: NodeId) -> Self {
        let mut scope_creator = SyntacticScopeCreator::new();
        let global_scope = scope_creator.create_scope(compiler, root, None);
        let symbols = global_scope.get_all_symbols(compiler);
        let mut needed_names: LookupSet<JsString> = LookupSet::with_capacity(symbols.len());
        let mut bloom = [0u64; 64];
        for var in symbols {
            let name = var.get_name(compiler);
            if !compiler
                .get_coding_convention()
                .is_exported(&name, /* local= */ false)
            {
                bloom_insert(&mut bloom, &name);
                needed_names.insert(name);
            }
        }

        let ast: &Ast = compiler;
        let node_matches = |ast: &Ast, n: NodeId| -> bool {
            match n.get_token(ast) {
                Token::NAME | Token::IMPORT_STAR => {
                    let s = n.get_string_ref(ast);
                    !s.is_empty() && bloom_contains(&bloom, s) && needed_names.contains(s)
                }
                Token::FUNCTION => n
                    .get_parent(ast)
                    .is_some_and(|p| NodeUtil::is_top_level(ast, p)),
                _ => false,
            }
        };

        let mut hits: Vec<NodeId> = Vec::new();
        let root_chars = parallel_parse::root_source_chars(ast, root);
        if root_chars >= CCCM_PARALLEL_MIN_CHARS {
            let mut work_units: Vec<ScanUnit> = Vec::new();
            if root.is_root(ast) {
                let mut script = root.get_first_child(ast);
                while let Some(s) = script {
                    if s.is_script(ast) {
                        let container = s
                            .get_first_child(ast)
                            .filter(|c| c.is_module_body(ast))
                            .unwrap_or(s);
                        push_scan_siblings(
                            ast,
                            container.get_first_child(ast),
                            0,
                            &mut hits,
                            &mut work_units,
                            &node_matches,
                        );
                    } else {
                        work_units.push(ScanUnit { first: s, count: 1 });
                    }
                    script = s.get_next(ast);
                }
            } else {
                if node_matches(ast, root) {
                    hits.push(root);
                }
                push_scan_siblings(
                    ast,
                    root.get_first_child(ast),
                    0,
                    &mut hits,
                    &mut work_units,
                    &node_matches,
                );
            }

            let threads = parallel_parse::parallel_thread_count_for_chars(
                work_units.len(),
                4,
                root_chars,
                500_000,
                8,
            );
            if threads >= 2 {
                let buckets = parallel_parse::run_scoped_indexed(
                    "cccm-ref-scan",
                    threads,
                    &work_units,
                    |_idx, &unit| {
                        let mut local = Vec::new();
                        let mut cur = Some(unit.first);
                        for _ in 0..unit.count {
                            let Some(n) = cur else {
                                break;
                            };
                            scan_subtree_hits(ast, n, &mut local, &node_matches);
                            cur = n.get_next(ast);
                        }
                        if local.is_empty() { None } else { Some(local) }
                    },
                );
                for bucket in buckets {
                    for (_, local) in bucket {
                        hits.extend(local);
                    }
                }
            } else {
                for &unit in &work_units {
                    let mut cur = Some(unit.first);
                    for _ in 0..unit.count {
                        let Some(n) = cur else {
                            break;
                        };
                        scan_subtree_hits(ast, n, &mut hits, &node_matches);
                        cur = n.get_next(ast);
                    }
                }
            }
        } else {
            scan_subtree_hits(ast, root, &mut hits, &node_matches);
        }

        let mut fns_to_enter: LookupSet<NodeId> = LookupSet::default();
        for hit in hits {
            if hit.is_function(ast) {
                fns_to_enter.insert(hit);
            }
            let mut cur = hit.get_parent(ast);
            while let Some(p) = cur {
                if p.is_function(ast) && !fns_to_enter.insert(p) {
                    break;
                }
                cur = p.get_parent(ast);
            }
        }

        Self {
            needed_names,
            bloom,
            fns_to_enter,
        }
    }
}

/// Rust-only (shared with `CrossChunkCodeMotion`): extracts `(declared_name_node, declared_value_node)`
/// for a top-level statement using the exact rules of `initializeDraftStatement`.
pub(crate) fn extract_declaration_draft(
    compiler: &AbstractCompiler,
    statement_node: NodeId,
) -> Option<(NodeId, Option<NodeId>)> {
    if NodeUtil::is_name_declaration(compiler, Some(statement_node)) {
        // variable declaration
        let name = statement_node.get_first_child(compiler)?;
        let value = statement_node.get_first_first_child(compiler);
        return Some((name, value));
    } else if statement_node.is_class(compiler) || statement_node.is_function(compiler) {
        let name = statement_node.get_first_child(compiler)?;
        return Some((name, Some(statement_node)));
    } else if statement_node.is_expr_result(compiler) {
        let expr = check_not_null!(statement_node.get_first_child(compiler));
        if expr.is_assign(compiler) {
            let lhs = check_not_null!(expr.get_first_child(compiler));
            let rhs = check_not_null!(expr.get_second_child(compiler));
            if lhs.is_name(compiler) {
                // `varName = value;`
                return Some((lhs, Some(rhs)));
            } else if lhs.is_get_prop(compiler)
                || CrossChunkReferenceCollector::is_potentially_moveable_get_elem(compiler, lhs)
            {
                let mut name_node = check_not_null!(lhs.get_first_child(compiler));
                while name_node.is_get_prop(compiler) {
                    name_node = check_not_null!(name_node.get_first_child(compiler));
                }
                if name_node.is_name(compiler) {
                    // `varName.some.property = value;` OR `varName[someProperty] = value;`
                    return Some((name_node, Some(rhs)));
                }
            }
        } else if expr.is_call(compiler) {
            let mut name_node = None;
            let mut value_node = None;
            let relationship = compiler
                .get_coding_convention()
                .get_classes_defined_by_call(compiler, expr);
            if let Some(relationship) = relationship {
                let declared_name = relationship.subclass_name.clone();
                let mut call_arg = expr.get_second_child(compiler);
                while let Some(arg) = call_arg {
                    if arg.is_name(compiler) && declared_name == arg.get_string(compiler) {
                        name_node = Some(arg);
                        break;
                    }
                    call_arg = arg.get_next(compiler);
                }
            } else if NodeUtil::is_object_define_properties_definition(compiler, expr) {
                let target_object = expr.get_second_child(compiler).unwrap();
                name_node = if target_object.is_name(compiler) {
                    Some(target_object)
                } else {
                    target_object.get_first_child(compiler)
                };
                value_node = target_object.get_next(compiler);
            }

            if let Some(name_node) = name_node {
                return Some((name_node, value_node));
            }
        }
    }
    None
}

/// Rust-only (shared with `CrossChunkCodeMotion`): optimistic upper bound of `canMoveValue` on
/// `&Ast` without reference counts (treating any global `NAME` in `non_exported_globals` as
/// potentially movable).
pub(crate) fn can_move_value_optimistic(
    ast: &Ast,
    value_node: Option<NodeId>,
    non_exported_globals: &LookupSet<JsString>,
) -> bool {
    let Some(value_node) = value_node else {
        return true;
    };
    if NodeUtil::is_literal_value(ast, value_node, true) || value_node.is_function(ast) {
        return true;
    }
    if NodeUtil::get_best_jsdoc_info(ast, value_node)
        .is_some_and(|info| info.is_pure_or_break_my_code())
    {
        return true;
    }
    match value_node.get_token(ast) {
        Token::CLASS => {
            let class_members = value_node.get_last_child(ast).unwrap();
            let mut member = class_members.get_first_child(ast);
            while let Some(m) = member {
                if m.is_computed_prop(ast) || m.is_computed_field_def(ast) {
                    if !can_move_value_optimistic(ast, m.get_first_child(ast), non_exported_globals)
                    {
                        return false;
                    }
                } else if m.is_member_field_def(ast) {
                    if m.is_static_member(ast)
                        && !can_move_value_optimistic(
                            ast,
                            m.get_first_child(ast),
                            non_exported_globals,
                        )
                    {
                        return false;
                    }
                } else if m.is_block(ast) {
                    return false;
                }
                member = m.get_next(ast);
            }
            true
        }
        Token::CALL => {
            let function_name = check_not_null!(value_node.get_first_child(ast));
            function_name.is_name(ast)
                && function_name.get_string_ref(ast) == CrossChunkMethodMotion::STUB_METHOD_NAME
        }
        Token::ARRAYLIT => {
            let mut child = value_node.get_first_child(ast);
            while let Some(c) = child {
                if !can_move_value_optimistic(ast, Some(c), non_exported_globals) {
                    return false;
                }
                child = c.get_next(ast);
            }
            true
        }
        Token::OBJECTLIT => {
            let mut child = value_node.get_first_child(ast);
            while let Some(c) = child {
                match c.get_token(ast) {
                    Token::MEMBER_FUNCTION_DEF | Token::GETTER_DEF | Token::SETTER_DEF => {}
                    Token::COMPUTED_PROP => {
                        if !can_move_value_optimistic(
                            ast,
                            c.get_first_child(ast),
                            non_exported_globals,
                        ) || !can_move_value_optimistic(
                            ast,
                            c.get_last_child(ast),
                            non_exported_globals,
                        ) {
                            return false;
                        }
                    }
                    Token::STRING_KEY | Token::OBJECT_SPREAD => {
                        if !can_move_value_optimistic(
                            ast,
                            Some(c.get_only_child(ast)),
                            non_exported_globals,
                        ) {
                            return false;
                        }
                    }
                    _ => return false,
                }
                child = c.get_next(ast);
            }
            true
        }
        Token::NAME => non_exported_globals.contains(value_node.get_string_ref(ast)),
        Token::TEMPLATELIT => {
            let mut child = value_node.get_first_child(ast);
            while let Some(c) = child {
                if c.is_template_lit_sub(ast)
                    && !can_move_value_optimistic(ast, c.get_first_child(ast), non_exported_globals)
                {
                    return false;
                }
                child = c.get_next(ast);
            }
            true
        }
        Token::GETPROP => value_node
            .get_first_child(ast)
            .is_some_and(|c| c.is_name(ast) && c.get_string_ref(ast) == "Symbol"),
        _ => false,
    }
}

/// Rust-only (shared with `CrossChunkCodeMotion`): checks on `&Ast` (in parallel for large roots)
/// whether any `Token::INSTANCEOF` in `root` has a right-hand-side `Token::NAME` in `names`.
pub(crate) fn has_instanceof_rhs_in_set(
    ast: &Ast,
    root: NodeId,
    names_list: &[JsString],
    names: &LookupSet<JsString>,
) -> bool {
    let mut bloom = [0u64; 64];
    for name in names_list {
        bloom_insert(&mut bloom, name);
    }
    let matches_instanceof = |ast: &Ast, n: NodeId| -> bool {
        if n.get_token(ast) != Token::INSTANCEOF {
            return false;
        }
        let Some(rhs) = n.get_last_child(ast) else {
            return false;
        };
        if !rhs.is_name(ast) {
            return false;
        }
        let s = rhs.get_string_ref(ast);
        bloom_contains(&bloom, s) && names.contains(s)
    };

    let root_chars = parallel_parse::root_source_chars(ast, root);
    if root_chars >= CCCM_PARALLEL_MIN_CHARS {
        let mut direct_hits = Vec::new();
        let mut work_units = Vec::new();
        if root.is_root(ast) {
            let mut script = root.get_first_child(ast);
            while let Some(s) = script {
                if s.is_script(ast) {
                    let container = s
                        .get_first_child(ast)
                        .filter(|c| c.is_module_body(ast))
                        .unwrap_or(s);
                    push_scan_siblings(
                        ast,
                        container.get_first_child(ast),
                        0,
                        &mut direct_hits,
                        &mut work_units,
                        &matches_instanceof,
                    );
                } else {
                    work_units.push(ScanUnit { first: s, count: 1 });
                }
                script = s.get_next(ast);
            }
        } else {
            if matches_instanceof(ast, root) {
                return true;
            }
            push_scan_siblings(
                ast,
                root.get_first_child(ast),
                0,
                &mut direct_hits,
                &mut work_units,
                &matches_instanceof,
            );
        }
        if !direct_hits.is_empty() {
            return true;
        }
        let threads = parallel_parse::parallel_thread_count_for_chars(
            work_units.len(),
            4,
            root_chars,
            500_000,
            8,
        );
        if threads >= 2 {
            let found = std::sync::atomic::AtomicBool::new(false);
            let found_ref = &found;
            parallel_parse::run_scoped_for_each(
                "cccm-instof",
                threads,
                &work_units,
                |_idx, &unit| {
                    if found_ref.load(std::sync::atomic::Ordering::Relaxed) {
                        return;
                    }
                    let mut cur = Some(unit.first);
                    for _ in 0..unit.count {
                        let Some(start) = cur else {
                            break;
                        };
                        let mut stack = vec![start];
                        while let Some(n) = stack.pop() {
                            if matches_instanceof(ast, n) {
                                found_ref.store(true, std::sync::atomic::Ordering::Relaxed);
                                return;
                            }
                            let mut child = n.get_first_child(ast);
                            while let Some(c) = child {
                                stack.push(c);
                                child = c.get_next(ast);
                            }
                        }
                        if found_ref.load(std::sync::atomic::Ordering::Relaxed) {
                            return;
                        }
                        cur = start.get_next(ast);
                    }
                },
            );
            return found.load(std::sync::atomic::Ordering::Relaxed);
        }
    }

    let mut stack = vec![root];
    while let Some(n) = stack.pop() {
        if matches_instanceof(ast, n) {
            return true;
        }
        let mut child = n.get_first_child(ast);
        while let Some(c) = child {
            stack.push(c);
            child = c.get_next(ast);
        }
    }
    false
}

/// Rust-only (performance divergence): direct `&Ast` statement record produced by
/// `FastCrossChunkCollector` for `CrossChunkCodeMotion`, bypassing `ReferenceCollector` /
/// `NodeTraversal` / `BasicBlock` on normalized non-module programs with no local shadowing of
/// non-exported globals.
pub(crate) struct FastTopLevelStatement {
    pub(crate) original_order: i32,
    pub(crate) chunk: JSChunk,
    input_key: InputKey,
    pub(crate) statement_node: NodeId,
    declared_name_node: Option<NodeId>,
    pub(crate) declared_var: Option<VarId>,
    pub(crate) declared_value_node: Option<NodeId>,
    pub(crate) non_declaration_refs: Vec<(NodeId, VarId)>,
}

/// Rust-only (performance divergence): parallel `&Ast` reference collector for
/// `CrossChunkCodeMotion` (`CLOSURE_RS_CCCM_FAST`).
pub(crate) struct FastCrossChunkCollector {
    pub(crate) top_level_statements: Vec<FastTopLevelStatement>,
    non_exported_globals: LookupMap<JsString, VarId>,
    well_defined_and_assigned_once: LookupSet<VarId>,
}

#[derive(Clone, Copy)]
struct StmtScanUnit {
    stmt_idx: usize,
    first: NodeId,
    /// `0` means visit `first` itself only (post-order self visit for a split `NAME` node);
    /// `> 0` means visit `count` siblings starting at `first` in full post-order.
    count: u32,
}

fn is_local_binding_decl(ast: &Ast, n: NodeId) -> bool {
    let Some(parent) = n.get_parent(ast) else {
        return false;
    };
    match parent.get_token(ast) {
        Token::FUNCTION => {
            if parent.get_first_child(ast) == Some(n) {
                return NodeUtil::is_function_expression(ast, parent)
                    || !parent.get_parent(ast).is_some_and(|gp| gp.is_script(ast));
            }
            return false;
        }
        Token::CLASS => {
            if parent.get_first_child(ast) == Some(n) {
                return NodeUtil::is_class_expression(ast, parent)
                    || !parent.get_parent(ast).is_some_and(|gp| gp.is_script(ast));
            }
            return false;
        }
        _ => {}
    }
    if !Reference::is_declaration_node(ast, n) {
        return false;
    }
    let mut cur = parent;
    loop {
        match cur.get_token(ast) {
            Token::PARAM_LIST | Token::CATCH => return true,
            Token::LET | Token::CONST => {
                return !cur.get_parent(ast).is_some_and(|gp| gp.is_script(ast));
            }
            Token::VAR => {
                let mut anc = cur.get_parent(ast);
                while let Some(a) = anc {
                    if a.is_function(ast) || NodeUtil::is_class_static_block(ast, a) {
                        return true;
                    }
                    if a.is_script(ast) {
                        return false;
                    }
                    anc = a.get_parent(ast);
                }
                return false;
            }
            Token::DESTRUCTURING_LHS
            | Token::ARRAY_PATTERN
            | Token::OBJECT_PATTERN
            | Token::STRING_KEY
            | Token::COMPUTED_PROP
            | Token::DEFAULT_VALUE
            | Token::ITER_REST
            | Token::OBJECT_REST => {
                let Some(p) = cur.get_parent(ast) else {
                    return true;
                };
                cur = p;
            }
            _ => return true,
        }
    }
}

#[inline]
fn can_split_node_preserving_postorder(ast: &Ast, n: NodeId) -> bool {
    let tok = n.get_token(ast);
    if matches!(
        tok,
        Token::CLASS | Token::CLASS_MEMBERS | Token::DEFAULT_VALUE | Token::DESTRUCTURING_LHS
    ) {
        return false;
    }
    if tok == Token::ASSIGN && EvaluationOrder::evaluates_last_child_first(ast, n) {
        return false;
    }
    node_should_split(ast, n)
}

fn push_stmt_scan_siblings(
    ast: &Ast,
    stmt_idx: usize,
    first_child: Option<NodeId>,
    depth: u8,
    units: &mut Vec<StmtScanUnit>,
) {
    let mut chunk_first: Option<NodeId> = None;
    let mut chunk_count: u32 = 0;
    let mut chunk_chars: usize = 0;
    let flush = |first: &mut Option<NodeId>,
                 count: &mut u32,
                 chars: &mut usize,
                 units: &mut Vec<StmtScanUnit>| {
        if let Some(f) = first.take() {
            units.push(StmtScanUnit {
                stmt_idx,
                first: f,
                count: *count,
            });
            *count = 0;
            *chars = 0;
        }
    };

    let mut cur = first_child;
    while let Some(n) = cur {
        let len = n.get_length(ast).max(0) as usize;
        if depth < 8 && n.has_children(ast) && can_split_node_preserving_postorder(ast, n) {
            flush(&mut chunk_first, &mut chunk_count, &mut chunk_chars, units);
            push_stmt_scan_siblings(ast, stmt_idx, n.get_first_child(ast), depth + 1, units);
            if n.is_name(ast) {
                units.push(StmtScanUnit {
                    stmt_idx,
                    first: n,
                    count: 0,
                });
            }
            cur = n.get_next(ast);
            continue;
        }
        if len >= CCCM_CHUNK_CHARS {
            flush(&mut chunk_first, &mut chunk_count, &mut chunk_chars, units);
            units.push(StmtScanUnit {
                stmt_idx,
                first: n,
                count: 1,
            });
            cur = n.get_next(ast);
            continue;
        }
        if chunk_first.is_some() && chunk_chars + len > CCCM_CHUNK_CHARS {
            flush(&mut chunk_first, &mut chunk_count, &mut chunk_chars, units);
        }
        if chunk_first.is_none() {
            chunk_first = Some(n);
        }
        chunk_count += 1;
        chunk_chars += len.max(64);
        cur = n.get_next(ast);
    }
    flush(&mut chunk_first, &mut chunk_count, &mut chunk_chars, units);
}

enum PostOrderFrame {
    Node(NodeId),
    EmitName(NodeId),
}

#[inline]
fn check_and_record_name(
    ast: &Ast,
    n: NodeId,
    bloom: &[u64; 64],
    globals: &LookupMap<JsString, VarId>,
    saw_shadowing: &AtomicBool,
    out: &mut Vec<(NodeId, VarId)>,
) -> bool {
    let s = n.get_string_ref(ast);
    if s.is_empty() || !bloom_contains(bloom, s) {
        return true;
    }
    let Some(&var_id) = globals.get(s) else {
        return true;
    };
    if is_local_binding_decl(ast, n) {
        saw_shadowing.store(true, Ordering::Relaxed);
        return false;
    }
    out.push((n, var_id));
    true
}

/// Scans `start` in exact `NodeTraversal` post-order, recording `(NodeId, VarId)` hits for
/// `globals` and setting `saw_shadowing` if any matched `NAME` is a local binding declaration.
#[allow(clippy::too_many_arguments)]
fn scan_postorder_subtree(
    ast: &Ast,
    start: NodeId,
    bloom: &[u64; 64],
    globals: &LookupMap<JsString, VarId>,
    saw_shadowing: &AtomicBool,
    stack: &mut Vec<PostOrderFrame>,
    children_buf: &mut Vec<NodeId>,
    out: &mut Vec<(NodeId, VarId)>,
) -> bool {
    stack.clear();
    stack.push(PostOrderFrame::Node(start));
    while let Some(frame) = stack.pop() {
        let n = match frame {
            PostOrderFrame::EmitName(n) => {
                if !check_and_record_name(ast, n, bloom, globals, saw_shadowing, out) {
                    return false;
                }
                continue;
            }
            PostOrderFrame::Node(n) => n,
        };
        let tok = n.get_token(ast);
        match tok {
            Token::NAME => {
                if !n.has_children(ast) {
                    if !check_and_record_name(ast, n, bloom, globals, saw_shadowing, out) {
                        return false;
                    }
                    continue;
                }
                stack.push(PostOrderFrame::EmitName(n));
                children_buf.clear();
                let mut c = n.get_first_child(ast);
                while let Some(ch) = c {
                    children_buf.push(ch);
                    c = ch.get_next(ast);
                }
                for &ch in children_buf.iter().rev() {
                    stack.push(PostOrderFrame::Node(ch));
                }
            }
            Token::CLASS => {
                // `NodeTraversal::handle_class` visits `extends_clause`, then `class_name`, then `body`.
                if let Some(class_name) = n.get_first_child(ast)
                    && let Some(extends_clause) = class_name.get_next(ast)
                    && let Some(body) = extends_clause.get_next(ast)
                {
                    stack.push(PostOrderFrame::Node(body));
                    stack.push(PostOrderFrame::Node(class_name));
                    stack.push(PostOrderFrame::Node(extends_clause));
                }
            }
            Token::CLASS_MEMBERS => {
                // `NodeTraversal::handle_class_members` visits all computed keys first, then member bodies.
                children_buf.clear();
                let mut c = n.get_first_child(ast);
                while let Some(ch) = c {
                    children_buf.push(ch);
                    c = ch.get_next(ast);
                }
                // Push phase 2 (member bodies) in reverse first so it pops AFTER phase 1.
                for &ch in children_buf.iter().rev() {
                    match ch.get_token(ast) {
                        Token::COMPUTED_PROP => {
                            if let Some(val) = ch.get_last_child(ast) {
                                stack.push(PostOrderFrame::Node(val));
                            }
                        }
                        Token::COMPUTED_FIELD_DEF => {
                            if ch.has_two_children(ast)
                                && let Some(val) = ch.get_last_child(ast)
                            {
                                stack.push(PostOrderFrame::Node(val));
                            }
                        }
                        _ => {
                            stack.push(PostOrderFrame::Node(ch));
                        }
                    }
                }
                // Push phase 1 (computed keys) in reverse so they pop FIRST left-to-right.
                for &ch in children_buf.iter().rev() {
                    if (ch.is_computed_prop(ast) || ch.is_computed_field_def(ast))
                        && let Some(key) = ch.get_first_child(ast)
                    {
                        stack.push(PostOrderFrame::Node(key));
                    }
                }
            }
            Token::DEFAULT_VALUE | Token::DESTRUCTURING_LHS | Token::ASSIGN
                if EvaluationOrder::evaluates_last_child_first(ast, n) =>
            {
                if let Some(first) = n.get_first_child(ast) {
                    stack.push(PostOrderFrame::Node(first));
                    if let Some(second) = first.get_next(ast) {
                        stack.push(PostOrderFrame::Node(second));
                    }
                }
            }
            _ => {
                let first = n.get_first_child(ast);
                if let Some(first) = first {
                    let second = first.get_next(ast);
                    if let Some(second) = second {
                        if let Some(third) = second.get_next(ast) {
                            children_buf.clear();
                            children_buf.push(first);
                            children_buf.push(second);
                            let mut c = Some(third);
                            while let Some(ch) = c {
                                children_buf.push(ch);
                                c = ch.get_next(ast);
                            }
                            for &ch in children_buf.iter().rev() {
                                stack.push(PostOrderFrame::Node(ch));
                            }
                        } else {
                            stack.push(PostOrderFrame::Node(second));
                            stack.push(PostOrderFrame::Node(first));
                        }
                    } else {
                        stack.push(PostOrderFrame::Node(first));
                    }
                }
            }
        }
    }
    true
}

fn collect_value_name_vars(
    ast: &Ast,
    value_node: Option<NodeId>,
    non_exported_globals: &LookupMap<JsString, VarId>,
    out: &mut LookupSet<VarId>,
    has_any: &mut bool,
) {
    let Some(value_node) = value_node else {
        return;
    };
    if NodeUtil::is_literal_value(ast, value_node, true) || value_node.is_function(ast) {
        return;
    }
    if NodeUtil::get_best_jsdoc_info(ast, value_node)
        .is_some_and(|info| info.is_pure_or_break_my_code())
    {
        return;
    }
    match value_node.get_token(ast) {
        Token::CLASS => {
            let class_members = value_node.get_last_child(ast).unwrap();
            let mut member = class_members.get_first_child(ast);
            while let Some(m) = member {
                if m.is_computed_prop(ast)
                    || m.is_computed_field_def(ast)
                    || (m.is_member_field_def(ast) && m.is_static_member(ast))
                {
                    collect_value_name_vars(
                        ast,
                        m.get_first_child(ast),
                        non_exported_globals,
                        out,
                        has_any,
                    );
                }
                member = m.get_next(ast);
            }
        }
        Token::ARRAYLIT => {
            let mut child = value_node.get_first_child(ast);
            while let Some(c) = child {
                collect_value_name_vars(ast, Some(c), non_exported_globals, out, has_any);
                child = c.get_next(ast);
            }
        }
        Token::OBJECTLIT => {
            let mut child = value_node.get_first_child(ast);
            while let Some(c) = child {
                match c.get_token(ast) {
                    Token::COMPUTED_PROP => {
                        collect_value_name_vars(
                            ast,
                            c.get_first_child(ast),
                            non_exported_globals,
                            out,
                            has_any,
                        );
                        collect_value_name_vars(
                            ast,
                            c.get_last_child(ast),
                            non_exported_globals,
                            out,
                            has_any,
                        );
                    }
                    Token::STRING_KEY | Token::OBJECT_SPREAD => {
                        collect_value_name_vars(
                            ast,
                            Some(c.get_only_child(ast)),
                            non_exported_globals,
                            out,
                            has_any,
                        );
                    }
                    _ => {}
                }
                child = c.get_next(ast);
            }
        }
        Token::NAME => {
            if let Some(&var_id) = non_exported_globals.get(value_node.get_string_ref(ast)) {
                out.insert(var_id);
                *has_any = true;
            }
        }
        Token::TEMPLATELIT => {
            let mut child = value_node.get_first_child(ast);
            while let Some(c) = child {
                if c.is_template_lit_sub(ast) {
                    collect_value_name_vars(
                        ast,
                        c.get_first_child(ast),
                        non_exported_globals,
                        out,
                        has_any,
                    );
                }
                child = c.get_next(ast);
            }
        }
        _ => {}
    }
}

fn intern_basic_block(
    ast: &Ast,
    parent: Option<usize>,
    block_root: NodeId,
    blocks: &mut Vec<Rc<BasicBlock>>,
    cache: &mut IndexMap<(Option<usize>, NodeId), usize>,
) -> usize {
    if let Some(&idx) = cache.get(&(parent, block_root)) {
        return idx;
    }
    let parent_rc = parent.map(|i| Rc::clone(&blocks[i]));
    let block = BasicBlock::new(ast, parent_rc, block_root);
    let idx = blocks.len();
    blocks.push(block);
    cache.insert((parent, block_root), idx);
    idx
}

fn basic_block_for_node(
    ast: &Ast,
    root: NodeId,
    n: NodeId,
    ancestors: &mut Vec<NodeId>,
    blocks: &mut Vec<Rc<BasicBlock>>,
    cache: &mut IndexMap<(Option<usize>, NodeId), usize>,
) -> usize {
    ancestors.clear();
    let mut cur = Some(n);
    while let Some(node) = cur {
        ancestors.push(node);
        if node == root {
            break;
        }
        cur = node.get_parent(ast);
    }
    ancestors.reverse();
    let mut block_idx = intern_basic_block(ast, None, root, blocks, cache);
    for i in 1..ancestors.len() {
        let a = ancestors[i];
        let p = Some(ancestors[i - 1]);
        if BasicBlock::is_block_boundary(ast, a, p) {
            block_idx = intern_basic_block(ast, Some(block_idx), a, blocks, cache);
        }
        if i + 1 < ancestors.len() {
            if a.is_function(ast) {
                let next_child = ancestors[i + 1];
                let is_fn_decl_name = a.get_first_child(ast) == Some(next_child)
                    && NodeUtil::is_function_declaration(ast, a);
                if !is_fn_decl_name {
                    block_idx = intern_basic_block(ast, Some(block_idx), a, blocks, cache);
                }
            } else if NodeUtil::is_function_block(ast, a) {
                block_idx = intern_basic_block(ast, Some(block_idx), a, blocks, cache);
            }
        }
    }
    block_idx
}

fn is_well_defined_and_assigned_once_from_refs(
    ast: &Ast,
    root: NodeId,
    refs: &[(NodeId, InputKey)],
    ancestors: &mut Vec<NodeId>,
    blocks: &mut Vec<Rc<BasicBlock>>,
    cache: &mut IndexMap<(Option<usize>, NodeId), usize>,
) -> bool {
    if refs.is_empty() {
        return false;
    }

    // 1. `is_assigned_once_in_lifetime`: exactly one lvalue or initializing declaration,
    //    not inside any function or loop BasicBlock.
    let mut one_assign: Option<NodeId> = None;
    for &(node, _) in refs {
        if Reference::is_lvalue_node(ast, node)
            || Reference::is_initializing_declaration_node(ast, node)
        {
            if one_assign.is_some() {
                return false;
            }
            one_assign = Some(node);
        }
    }
    let Some(assign_node) = one_assign else {
        return false;
    };
    let assign_block_idx = basic_block_for_node(ast, root, assign_node, ancestors, blocks, cache);
    let mut blk: Option<Rc<BasicBlock>> = Some(Rc::clone(&blocks[assign_block_idx]));
    while let Some(b) = blk {
        if b.is_function() {
            // Global symbol's hoist scope is `root`, never a function scope.
            return false;
        }
        if b.get_root() == root {
            break;
        }
        if b.is_loop() {
            return false;
        }
        blk = b.get_parent().cloned();
    }

    // 2. `is_well_defined`: initializing declaration at 0 or initializing assignment at 1 in same
    //    file, and its BasicBlock provably executes before all subsequent references.
    let init_idx = if Reference::is_initializing_declaration_node(ast, refs[0].0) {
        Some(0)
    } else if refs.len() > 1 && refs[0].1 == refs[1].1 {
        let p0 = refs[0].0.get_parent(ast).unwrap();
        let p1 = refs[1].0.get_parent(ast).unwrap();
        if (p0.is_var(ast) || p0.is_let(ast))
            && p1.is_assign(ast)
            && p1.get_first_child(ast) == Some(refs[1].0)
        {
            Some(1)
        } else {
            None
        }
    } else {
        None
    };
    let Some(init_idx) = init_idx else {
        return false;
    };
    check_state!(Reference::is_declaration_node(ast, refs[0].0));
    let init_block_idx =
        basic_block_for_node(ast, root, refs[init_idx].0, ancestors, blocks, cache);
    for &(rnode, _) in &refs[1..] {
        let ref_block_idx = basic_block_for_node(ast, root, rnode, ancestors, blocks, cache);
        if !blocks[init_block_idx].provably_executes_before(&blocks[ref_block_idx]) {
            return false;
        }
    }
    true
}

impl FastCrossChunkCollector {
    /// Attempts direct parallel `&Ast` reference collection for `CrossChunkCodeMotion`.
    /// Returns `None` if the AST has modules, missing chunks, `arguments` global, or any local
    /// binding declaration shadowing a non-exported global (caller falls back to
    /// `CrossChunkReferenceCollector`).
    pub(crate) fn collect(compiler: &mut AbstractCompiler, root: NodeId) -> Option<Self> {
        if !root.is_root(compiler) {
            return None;
        }
        let mut scope_creator = SyntacticScopeCreator::new();
        let global_scope = scope_creator.create_scope(compiler, root, None);
        let symbols = global_scope.get_all_symbols(compiler);
        let mut non_exported_globals: LookupMap<JsString, VarId> =
            LookupMap::with_capacity(symbols.len());
        let mut bloom = [0u64; 64];
        for var in symbols {
            let name = var.get_name(compiler);
            if !compiler
                .get_coding_convention()
                .is_exported(&name, /* local= */ false)
            {
                if name == "arguments" {
                    return None;
                }
                bloom_insert(&mut bloom, &name);
                non_exported_globals.insert(name, var);
            }
        }

        let mut top_level_statements: Vec<FastTopLevelStatement> = Vec::new();
        let mut value_name_vars: LookupSet<VarId> = LookupSet::default();
        let mut has_value_name_vars = false;
        let mut stmt_counter: i32 = 0;

        let mut script = root.get_first_child(compiler);
        while let Some(s) = script {
            if !s.is_script(compiler) {
                return None;
            }
            if s.get_first_child(compiler)
                .is_some_and(|c| c.is_module_body(compiler))
            {
                return None;
            }
            let input_id = NodeUtil::get_input_id(compiler, s)?;
            let chunk = compiler
                .get_input(&input_id)
                .and_then(CompilerInput::get_chunk)?;
            let input_key = input_id.key();

            let mut stmt = s.get_first_child(compiler);
            while let Some(st) = stmt {
                let (declared_name_node, declared_value_node) =
                    match extract_declaration_draft(compiler, st) {
                        Some((n, v)) => (Some(n), v),
                        None => (None, None),
                    };
                if declared_name_node.is_some() {
                    collect_value_name_vars(
                        compiler,
                        declared_value_node,
                        &non_exported_globals,
                        &mut value_name_vars,
                        &mut has_value_name_vars,
                    );
                }
                top_level_statements.push(FastTopLevelStatement {
                    original_order: stmt_counter,
                    chunk: chunk.clone(),
                    input_key,
                    statement_node: st,
                    declared_name_node,
                    declared_var: None,
                    declared_value_node,
                    non_declaration_refs: Vec::new(),
                });
                stmt_counter += 1;
                stmt = st.get_next(compiler);
            }
            script = s.get_next(compiler);
        }

        let ast: &Ast = compiler;
        let saw_shadowing = AtomicBool::new(false);
        let mut var_refs: IndexMap<VarId, Vec<(NodeId, InputKey)>> = IndexMap::<_, _>::default();

        let root_chars = parallel_parse::root_source_chars(ast, root);
        if root_chars >= CCCM_PARALLEL_MIN_CHARS {
            let mut work_units: Vec<StmtScanUnit> = Vec::with_capacity(top_level_statements.len());
            for (stmt_idx, st) in top_level_statements.iter().enumerate() {
                let n = st.statement_node;
                if n.has_children(ast) && can_split_node_preserving_postorder(ast, n) {
                    push_stmt_scan_siblings(
                        ast,
                        stmt_idx,
                        n.get_first_child(ast),
                        0,
                        &mut work_units,
                    );
                    if n.is_name(ast) {
                        work_units.push(StmtScanUnit {
                            stmt_idx,
                            first: n,
                            count: 0,
                        });
                    }
                } else {
                    work_units.push(StmtScanUnit {
                        stmt_idx,
                        first: n,
                        count: 1,
                    });
                }
            }

            let threads = parallel_parse::parallel_thread_count_for_chars(
                work_units.len(),
                4,
                root_chars,
                500_000,
                8,
            );
            if threads >= 2 {
                let buckets = parallel_parse::run_scoped_indexed(
                    "cccm-fast-refs",
                    threads,
                    &work_units,
                    |_idx, &unit| {
                        if saw_shadowing.load(Ordering::Relaxed) {
                            return None;
                        }
                        let mut local = Vec::new();
                        let mut stack = Vec::new();
                        let mut children_buf = Vec::new();
                        if unit.count == 0 {
                            check_and_record_name(
                                ast,
                                unit.first,
                                &bloom,
                                &non_exported_globals,
                                &saw_shadowing,
                                &mut local,
                            );
                        } else {
                            let mut cur = Some(unit.first);
                            for _ in 0..unit.count {
                                let Some(n) = cur else {
                                    break;
                                };
                                if !scan_postorder_subtree(
                                    ast,
                                    n,
                                    &bloom,
                                    &non_exported_globals,
                                    &saw_shadowing,
                                    &mut stack,
                                    &mut children_buf,
                                    &mut local,
                                ) {
                                    return None;
                                }
                                cur = n.get_next(ast);
                            }
                        }
                        if local.is_empty() { None } else { Some(local) }
                    },
                );
                if saw_shadowing.load(Ordering::Relaxed) {
                    return None;
                }
                // Replay worker results in exact `unit_idx` (AST post-order) sequence.
                let mut ordered: Vec<(usize, Vec<(NodeId, VarId)>)> = Vec::new();
                for bucket in buckets {
                    ordered.extend(bucket);
                }
                ordered.sort_unstable_by_key(|&(idx, _)| idx);
                for (unit_idx, hits) in ordered {
                    let stmt = &mut top_level_statements[work_units[unit_idx].stmt_idx];
                    for (node, var_id) in hits {
                        if has_value_name_vars && value_name_vars.contains(&var_id) {
                            var_refs
                                .entry(var_id)
                                .or_default()
                                .push((node, stmt.input_key));
                        }
                        if Some(node) == stmt.declared_name_node {
                            stmt.declared_var = Some(var_id);
                        } else {
                            stmt.non_declaration_refs.push((node, var_id));
                        }
                    }
                }
            } else {
                let mut stack = Vec::new();
                let mut children_buf = Vec::new();
                let mut local = Vec::new();
                for stmt in &mut top_level_statements {
                    local.clear();
                    if !scan_postorder_subtree(
                        ast,
                        stmt.statement_node,
                        &bloom,
                        &non_exported_globals,
                        &saw_shadowing,
                        &mut stack,
                        &mut children_buf,
                        &mut local,
                    ) {
                        return None;
                    }
                    for &(node, var_id) in &local {
                        if has_value_name_vars && value_name_vars.contains(&var_id) {
                            var_refs
                                .entry(var_id)
                                .or_default()
                                .push((node, stmt.input_key));
                        }
                        if Some(node) == stmt.declared_name_node {
                            stmt.declared_var = Some(var_id);
                        } else {
                            stmt.non_declaration_refs.push((node, var_id));
                        }
                    }
                }
            }
        } else {
            let mut stack = Vec::new();
            let mut children_buf = Vec::new();
            let mut local = Vec::new();
            for stmt in &mut top_level_statements {
                local.clear();
                if !scan_postorder_subtree(
                    ast,
                    stmt.statement_node,
                    &bloom,
                    &non_exported_globals,
                    &saw_shadowing,
                    &mut stack,
                    &mut children_buf,
                    &mut local,
                ) {
                    return None;
                }
                for &(node, var_id) in &local {
                    if has_value_name_vars && value_name_vars.contains(&var_id) {
                        var_refs
                            .entry(var_id)
                            .or_default()
                            .push((node, stmt.input_key));
                    }
                    if Some(node) == stmt.declared_name_node {
                        stmt.declared_var = Some(var_id);
                    } else {
                        stmt.non_declaration_refs.push((node, var_id));
                    }
                }
            }
        }

        let mut well_defined_and_assigned_once: LookupSet<VarId> = LookupSet::default();
        if has_value_name_vars {
            let mut ancestors = Vec::new();
            let mut blocks = Vec::new();
            let mut cache = IndexMap::<_, _>::default();
            for (var_id, refs) in &var_refs {
                if is_well_defined_and_assigned_once_from_refs(
                    ast,
                    root,
                    refs,
                    &mut ancestors,
                    &mut blocks,
                    &mut cache,
                ) {
                    well_defined_and_assigned_once.insert(*var_id);
                }
            }
        }

        Some(Self {
            top_level_statements,
            non_exported_globals,
            well_defined_and_assigned_once,
        })
    }

    pub(crate) fn is_movable_declaration(
        &self,
        compiler: &AbstractCompiler,
        stmt_idx: usize,
    ) -> bool {
        let stmt = &self.top_level_statements[stmt_idx];
        stmt.declared_var.is_some() && self.can_move_value(compiler, stmt.declared_value_node)
    }

    fn can_move_value(&self, ast: &Ast, value_node: Option<NodeId>) -> bool {
        let Some(value_node) = value_node else {
            return true;
        };
        if NodeUtil::is_literal_value(ast, value_node, true) || value_node.is_function(ast) {
            return true;
        }
        let js_doc_info = NodeUtil::get_best_jsdoc_info(ast, value_node);
        if js_doc_info.is_some_and(|info| info.is_pure_or_break_my_code()) {
            return true;
        }
        match value_node.get_token(ast) {
            Token::CLASS => {
                let class_members = value_node.get_last_child(ast).unwrap();
                let mut member = class_members.get_first_child(ast);
                while let Some(m) = member {
                    if m.is_computed_prop(ast) {
                        let key_expr = m.get_first_child(ast);
                        let method = m.get_last_child(ast).unwrap();
                        check_state!(method.is_function(ast), "%s", method.to_string(ast));
                        if !self.can_move_value(ast, key_expr) {
                            return false;
                        }
                    } else if m.is_computed_field_def(ast) {
                        let key_expr = m.get_first_child(ast);
                        if !self.can_move_value(ast, key_expr) {
                            return false;
                        }
                    } else if m.is_member_field_def(ast) {
                        if m.is_static_member(ast)
                            && !self.can_move_value(ast, m.get_first_child(ast))
                        {
                            return false;
                        }
                    } else if m.is_block(ast) {
                        return false;
                    } else {
                        check_state!(
                            m.is_member_function_def(ast) || NodeUtil::is_get_or_set_key(ast, m),
                            "%s",
                            m.to_string(ast)
                        );
                    }
                    member = m.get_next(ast);
                }
                true
            }
            Token::CALL => {
                let function_name = check_not_null!(value_node.get_first_child(ast));
                function_name.is_name(ast)
                    && function_name.get_string_ref(ast) == CrossChunkMethodMotion::STUB_METHOD_NAME
            }
            Token::ARRAYLIT => {
                let mut child = value_node.get_first_child(ast);
                while let Some(c) = child {
                    if !self.can_move_value(ast, Some(c)) {
                        return false;
                    }
                    child = c.get_next(ast);
                }
                true
            }
            Token::OBJECTLIT => {
                let mut child = value_node.get_first_child(ast);
                while let Some(c) = child {
                    match c.get_token(ast) {
                        Token::MEMBER_FUNCTION_DEF | Token::GETTER_DEF | Token::SETTER_DEF => {}
                        Token::COMPUTED_PROP => {
                            if !self.can_move_value(ast, c.get_first_child(ast))
                                || !self.can_move_value(ast, c.get_last_child(ast))
                            {
                                return false;
                            }
                        }
                        Token::STRING_KEY | Token::OBJECT_SPREAD => {
                            if !self.can_move_value(ast, Some(c.get_only_child(ast))) {
                                return false;
                            }
                        }
                        _ => {
                            panic!("Unexpected child of OBJECTLIT: {}", c.to_string_tree(ast));
                        }
                    }
                    child = c.get_next(ast);
                }
                true
            }
            Token::NAME => self
                .non_exported_globals
                .get(value_node.get_string_ref(ast))
                .is_some_and(|var_id| self.well_defined_and_assigned_once.contains(var_id)),
            Token::TEMPLATELIT => {
                let mut child = value_node.get_first_child(ast);
                while let Some(c) = child {
                    if c.is_template_lit_sub(ast) {
                        if !self.can_move_value(ast, c.get_first_child(ast)) {
                            return false;
                        }
                    } else {
                        check_state!(c.is_template_lit_string(ast), "%s", c.to_string(ast));
                    }
                    child = c.get_next(ast);
                }
                true
            }
            Token::GETPROP => value_node
                .get_first_child(ast)
                .is_some_and(|c| c.is_name(ast) && c.get_string_ref(ast) == "Symbol"),
            _ => false,
        }
    }

    /// Rust-only (`CLOSURE_RS_CCCM_FAST=verify`): asserts exact structural equivalence with a
    /// full unfiltered `CrossChunkReferenceCollector`.
    pub(crate) fn verify_against_full(
        &self,
        compiler: &mut AbstractCompiler,
        full: &CrossChunkReferenceCollector<'_>,
    ) {
        let full_stmts = full.get_top_level_statements();
        assert_eq!(
            self.top_level_statements.len(),
            full_stmts.len(),
            "CLOSURE_RS_CCCM_FAST=verify: fast top_level_statements count mismatch"
        );
        for (i, (fa, sb)) in self
            .top_level_statements
            .iter()
            .zip(full_stmts.iter())
            .enumerate()
        {
            assert_eq!(fa.original_order, sb.get_original_order());
            assert_eq!(Some(&fa.chunk), sb.get_chunk());
            assert_eq!(fa.statement_node, sb.get_statement_node());
            assert_eq!(fa.declared_value_node, sb.get_declared_value_node());
            let fa_decl = fa
                .declared_var
                .map(|v| (v.get_name(compiler), v.get_name_node(compiler)));
            let sb_decl = sb.is_declaration_statement().then(|| {
                let v = sb
                    .get_declared_name_reference()
                    .get_symbol(compiler)
                    .unwrap();
                (v.get_name(compiler), v.get_name_node(compiler))
            });
            assert_eq!(
                fa_decl, sb_decl,
                "CLOSURE_RS_CCCM_FAST=verify: fast declared_var mismatch at stmt {i}"
            );
            let fa_refs: Vec<_> = fa
                .non_declaration_refs
                .iter()
                .map(|&(node, v)| (node, v.get_name(compiler), v.get_name_node(compiler)))
                .collect();
            let sb_refs: Vec<_> = sb
                .get_non_declaration_references()
                .iter()
                .map(|r| {
                    let v = r.get_symbol(compiler).unwrap();
                    (
                        r.get_node(),
                        v.get_name(compiler),
                        v.get_name_node(compiler),
                    )
                })
                .collect();
            assert_eq!(
                fa_refs, sb_refs,
                "CLOSURE_RS_CCCM_FAST=verify: fast non_declaration_refs mismatch at stmt {i}"
            );
            assert_eq!(
                self.is_movable_declaration(compiler, i),
                sb.is_movable_declaration(compiler, full),
                "CLOSURE_RS_CCCM_FAST=verify: fast is_movable_declaration mismatch at stmt {i}"
            );
        }
    }
}

/// Collects global variable references for use by CrossChunkCodeMotion.
///
/// Java's `referenceCollector` field is made in the constructor and keeps the scope creator and the
/// inner `TopLevelStatementCollectingBehavior`, which writes the collector's
/// `topLevelStatements`, `statementCounter` and `topLevelStatementDraft`. Here those three fields
/// live in the behavior, and the `ReferenceCollector` borrows it and the scope creator while
/// `process` runs; its references are kept afterwards (`reference_map`).
pub struct CrossChunkReferenceCollector<'a> {
    /// The fields the behavior writes (see above).
    behavior: TopLevelStatementCollectingBehavior,

    /// Rust-only: the references `referenceCollector` collected (Java reads them from it).
    reference_map: IndexMap<VarId, ReferenceCollection>,

    scope_creator: Box<dyn ScopeCreator + 'a>,
}

impl<'a> CrossChunkReferenceCollector<'a> {
    /// Constructor initializes reference collector.
    // port: CrossChunkReferenceCollector#CrossChunkReferenceCollector
    pub fn new(creator: Box<dyn ScopeCreator + 'a>) -> Self {
        Self {
            behavior: TopLevelStatementCollectingBehavior {
                top_level_statements: Vec::new(),
                statement_counter: 0,
                top_level_statement_draft: None,
                selective: None,
            },
            reference_map: IndexMap::<_, _>::default(),
            scope_creator: creator,
        }
    }

    // port: CrossChunkReferenceCollector#shouldCollectVar
    fn should_collect_var(compiler: &AbstractCompiler, v: VarId) -> bool {
        // Only global, non-exported names can be moved
        v.is_global(compiler)
            && !compiler
                .get_coding_convention()
                .is_exported(&v.get_name(compiler), /* local= */ false)
    }

    /// Rust-only: Java's `referenceCollector`, made by the constructor
    /// (`new ReferenceCollector(compiler, new TopLevelStatementCollectingBehavior(), creator,
    /// this::shouldCollectVar, /* collectHoistedFunctionsInReferenceOrder= */ false)`), runs
    /// `collect` and leaves its references in `reference_map`.
    fn run_reference_collector(
        &mut self,
        compiler: &mut AbstractCompiler,
        collect: impl FnOnce(
            &mut ReferenceCollector<'_, &mut TopLevelStatementCollectingBehavior>,
            &mut AbstractCompiler,
        ),
    ) {
        let mut reference_collector = ReferenceCollector::new_with_hoisted_function_order(
            compiler,
            &mut self.behavior,
            &mut *self.scope_creator,
            Box::new(Self::should_collect_var),
            /* collectHoistedFunctionsInReferenceOrder= */ false,
        );
        collect(&mut reference_collector, compiler);
        self.reference_map = reference_collector.into_reference_map();
    }

    /// Rust-only (`CLOSURE_RS_CCCM_FAST=verify`): unfiltered reference collection without
    /// `SelectiveGlobalFilter`, used as the ground-truth baseline for verifying
    /// `FastCrossChunkCollector`.
    pub(crate) fn process_root_unfiltered(
        &mut self,
        compiler: &mut AbstractCompiler,
        root: NodeId,
    ) {
        check_state!(
            self.behavior.top_level_statements.is_empty(),
            "process() called more than once"
        );
        self.run_reference_collector(compiler, |reference_collector, compiler| {
            reference_collector.process(compiler, root);
        });
    }

    /// Collects references and top-level statements from the given root.
    // port: CrossChunkReferenceCollector#process(Node)
    pub fn process_root(&mut self, compiler: &mut AbstractCompiler, root: NodeId) {
        check_state!(
            self.behavior.top_level_statements.is_empty(),
            "process() called more than once"
        );
        let mode = cccm_fast_mode();
        if mode != CccmFastMode::Off {
            self.behavior.selective = Some(SelectiveGlobalFilter::build(compiler, root));
        }
        self.run_reference_collector(compiler, |reference_collector, compiler| {
            reference_collector.process(compiler, root);
        });
        if mode == CccmFastMode::Verify {
            self.verify_process_root(compiler, root);
        }
    }

    /// Rust-only (`CLOSURE_RS_CCCM_FAST=verify`): runs an unfiltered `CrossChunkReferenceCollector`
    /// and asserts identical top-level statements, declared/non-declared references, and reference
    /// maps.
    fn verify_process_root(&self, compiler: &mut AbstractCompiler, root: NodeId) {
        let mut reference =
            CrossChunkReferenceCollector::new(Box::new(SyntacticScopeCreator::new()));
        reference.run_reference_collector(compiler, |rc, compiler| {
            rc.process(compiler, root);
        });
        let a_stmts = &self.behavior.top_level_statements;
        let b_stmts = &reference.behavior.top_level_statements;
        assert_eq!(
            a_stmts.len(),
            b_stmts.len(),
            "CLOSURE_RS_CCCM_FAST=verify: top_level_statements count mismatch"
        );
        for (sa, sb) in a_stmts.iter().zip(b_stmts.iter()) {
            assert_eq!(sa.original_order, sb.original_order);
            assert_eq!(sa.chunk, sb.chunk);
            assert_eq!(sa.statement_node, sb.statement_node);
            assert_eq!(sa.declared_value_node, sb.declared_value_node);
            assert_eq!(
                sa.declared_name_reference.as_ref().map(|r| {
                    let v = r.get_symbol(compiler).unwrap();
                    (
                        r.get_node(),
                        v.get_name(compiler),
                        v.get_name_node(compiler),
                    )
                }),
                sb.declared_name_reference.as_ref().map(|r| {
                    let v = r.get_symbol(compiler).unwrap();
                    (
                        r.get_node(),
                        v.get_name(compiler),
                        v.get_name_node(compiler),
                    )
                }),
                "CLOSURE_RS_CCCM_FAST=verify: declared_name_reference mismatch"
            );
            let ra: Vec<_> = sa
                .non_declaration_references
                .iter()
                .map(|r| {
                    let v = r.get_symbol(compiler).unwrap();
                    (
                        r.get_node(),
                        v.get_name(compiler),
                        v.get_name_node(compiler),
                    )
                })
                .collect();
            let rb: Vec<_> = sb
                .non_declaration_references
                .iter()
                .map(|r| {
                    let v = r.get_symbol(compiler).unwrap();
                    (
                        r.get_node(),
                        v.get_name(compiler),
                        v.get_name_node(compiler),
                    )
                })
                .collect();
            assert_eq!(
                ra, rb,
                "CLOSURE_RS_CCCM_FAST=verify: non_declaration_references mismatch"
            );
        }
        assert_eq!(
            self.reference_map.len(),
            reference.reference_map.len(),
            "CLOSURE_RS_CCCM_FAST=verify: reference_map len mismatch"
        );
        for ((&va, rca), (&vb, rcb)) in self
            .reference_map
            .iter()
            .zip(reference.reference_map.iter())
        {
            assert_eq!(
                (va.get_name(compiler), va.get_name_node(compiler)),
                (vb.get_name(compiler), vb.get_name_node(compiler)),
                "CLOSURE_RS_CCCM_FAST=verify: reference_map key order mismatch"
            );
            let na: Vec<_> = rca.references.iter().map(Reference::get_node).collect();
            let nb: Vec<_> = rcb.references.iter().map(Reference::get_node).collect();
            assert_eq!(na, nb, "CLOSURE_RS_CCCM_FAST=verify: refs mismatch");
            assert_eq!(
                rca.is_well_defined(compiler),
                rcb.is_well_defined(compiler),
                "CLOSURE_RS_CCCM_FAST=verify: is_well_defined mismatch"
            );
            assert_eq!(
                rca.is_assigned_once_in_lifetime(compiler),
                rcb.is_assigned_once_in_lifetime(compiler),
                "CLOSURE_RS_CCCM_FAST=verify: is_assigned_once_in_lifetime mismatch"
            );
        }
    }

    /// Gets the reference collection for the given variable.
    // port: CrossChunkReferenceCollector#getReferences
    pub fn get_references(&self, v: VarId) -> Option<&ReferenceCollection> {
        self.reference_map.get(&v)
    }

    /// Rust-only: `referenceCollector.getAllSymbols()`, the variables that were referenced (unit
    /// replay field dump).
    pub fn get_all_collected_symbols(&self) -> impl Iterator<Item = VarId> + '_ {
        self.reference_map.keys().copied()
    }

    // port: CrossChunkReferenceCollector#getGlobalVariableNamesMap
    pub fn get_global_variable_names_map(
        &self,
        compiler: &AbstractCompiler,
    ) -> IndexMap<JsString, VarId> {
        let mut builder: IndexMap<JsString, VarId> = IndexMap::<_, _>::default();
        for v in self.get_all_collected_symbols() {
            let name = v.get_name(compiler);
            // ImmutableMap.Builder#buildOrThrow
            check_argument!(
                !builder.contains_key(&name),
                "Multiple entries with same key: %s",
                name
            );
            builder.insert(name, v);
        }
        builder
    }

    // port: CrossChunkReferenceCollector#isPotentiallyMoveableGetElem
    fn is_potentially_moveable_get_elem(ast: &Ast, maybe_get_elem: NodeId) -> bool {
        if !maybe_get_elem.is_get_elem(ast) {
            return false;
        }

        // We'll only consider a GETELEM as potentially moveable if the property being indexed is
        // on `Symbol` (e.g. `Symbol.iterator`). We don't generally want to consider GETELEM nodes
        // as moveable as registries (ex. `GlobalRegistry['Foo'] = Foo`) will create a reference
        // from `Foo` to `GlobalRegistry`. As other pieces of code reference `GlobalRegistry` this
        // will ultimately cause a large cluster of symbols that would have to be considered as
        // moving together, but likely will no to be able to.
        // Therefore, we we'll only consider a subset of cases, like `Symbol.iterator`, as
        // moveable as these large reference clusters are unlikely in this case. This should allow
        // classes that define these properties to potentialy be moved to later chunks.
        let property = maybe_get_elem.get_last_child(ast).unwrap();
        if !property.is_get_prop(ast) {
            return false;
        }
        let name = property.get_first_child(ast).unwrap();
        name.is_name(ast) && name.get_string_ref(ast) == "Symbol"
    }

    // port: CrossChunkReferenceCollector#getTopLevelStatements
    pub fn get_top_level_statements(&self) -> &[TopLevelStatement] {
        &self.behavior.top_level_statements
    }

    /// Rust-only read of the private `statementCounter` field (unit replay field dump).
    pub fn get_statement_counter(&self) -> i32 {
        self.behavior.statement_counter
    }

    /// Rust-only: whether the private `topLevelStatementDraft` field is set (unit replay field
    /// dump).
    pub fn has_top_level_statement_draft(&self) -> bool {
        self.behavior.top_level_statement_draft.is_some()
    }

    /// Determines whether the given value is eligible to be moved across chunks.
    // port: CrossChunkReferenceCollector#canMoveValue
    fn can_move_value(
        &self,
        compiler: &mut AbstractCompiler,
        scope: ScopeId,
        value_node: Option<NodeId>,
    ) -> bool {
        // the value is only movable if it's
        // - nothing,
        // - a constant literal,
        // - a function
        // - class without computed properties, or whose computed properties expressions are
        //   moveable
        // - an array/object literal of movable values
        // - a template literal with movable substitutions
        // - a function stub generated by CrossChunkMethodMotion.
        let Some(value_node) = value_node else {
            return true;
        };
        if NodeUtil::is_literal_value(compiler, value_node, true)
            || value_node.is_function(compiler)
        {
            return true;
        }

        // Consider the node eligible for move if the current statement or expression is annotated
        // with @pureOrBreakMyCode.
        let js_doc_info = NodeUtil::get_best_jsdoc_info(compiler, value_node);
        if js_doc_info.is_some_and(|info| info.is_pure_or_break_my_code()) {
            return true;
        }

        match value_node.get_token(compiler) {
            Token::CLASS => {
                // NOTE: Why aren't class extends expressions checked here?
                let class_members = value_node.get_last_child(compiler).unwrap();
                let mut member = class_members.get_first_child(compiler);
                while let Some(m) = member {
                    if m.is_computed_prop(compiler) {
                        let key_expr = m.get_first_child(compiler);
                        let method = m.get_last_child(compiler).unwrap();
                        check_state!(
                            method.is_function(compiler),
                            "%s",
                            method.to_string(compiler)
                        );
                        if !self.can_move_value(compiler, scope, key_expr) {
                            return false;
                        }
                    } else if m.is_computed_field_def(compiler) {
                        let key_expr = m.get_first_child(compiler);
                        if !self.can_move_value(compiler, scope, key_expr) {
                            return false;
                        }
                    } else if m.is_member_field_def(compiler) {
                        if m.is_static_member(compiler) {
                            let first = m.get_first_child(compiler);
                            if !self.can_move_value(compiler, scope, first) {
                                // Unlike non-static fields,the RHS of a static field is executed
                                // at class definition time. So, we must check canMoveValue for
                                // static fields.
                                return false;
                            }
                        }
                    } else if m.is_block(compiler) {
                        // TODO(bradfordcsmith): Ideally could move these in some cases, fix later
                        return false;
                    } else {
                        check_state!(
                            m.is_member_function_def(compiler)
                                || NodeUtil::is_get_or_set_key(compiler, m),
                            "%s",
                            m.to_string(compiler)
                        );
                    }
                    member = m.get_next(compiler);
                }
                return true;
            }
            Token::CALL => {
                // In general it is not safe to move function calls, but we carve out an exception
                // for the special stub method calls used for CrossChunkMethodMotion.
                // Case: `JSCompiler_stubMethod(x)`
                let function_name = check_not_null!(value_node.get_first_child(compiler));
                return function_name.is_name(compiler)
                    && function_name.get_string(compiler)
                        == CrossChunkMethodMotion::STUB_METHOD_NAME;
            }
            Token::ARRAYLIT => {
                // Movable if all of the array values are movable.
                let mut child = value_node.get_first_child(compiler);
                while let Some(c) = child {
                    if !self.can_move_value(compiler, scope, Some(c)) {
                        return false;
                    }
                    child = c.get_next(compiler);
                }

                return true;
            }
            Token::OBJECTLIT => {
                // Movable if all of the keys and values are movable.
                let mut child = value_node.get_first_child(compiler);
                while let Some(c) = child {
                    match c.get_token(compiler) {
                        Token::MEMBER_FUNCTION_DEF | Token::GETTER_DEF | Token::SETTER_DEF => {}

                        Token::COMPUTED_PROP => {
                            let first = c.get_first_child(compiler);
                            let last = c.get_last_child(compiler);
                            if !self.can_move_value(compiler, scope, first)
                                || !self.can_move_value(compiler, scope, last)
                            {
                                return false;
                            }
                        }

                        Token::STRING_KEY | Token::OBJECT_SPREAD => {
                            let only = c.get_only_child(compiler);
                            if !self.can_move_value(compiler, scope, Some(only)) {
                                return false;
                            }
                        }

                        _ => {
                            panic!(
                                "Unexpected child of OBJECTLIT: {}",
                                c.to_string_tree(compiler)
                            );
                        }
                    }
                    child = c.get_next(compiler);
                }

                return true;
            }
            Token::NAME => {
                // If the value is guaranteed to never be changed after
                // this reference, then we can move it.
                let name = value_node.get_string(compiler);
                let v = scope.get_var(compiler, name);
                if let Some(v) = v
                    && v.is_global(compiler)
                {
                    let ref_collection = self.get_references(v);
                    if let Some(ref_collection) = ref_collection
                        && ref_collection.is_well_defined(compiler)
                        && ref_collection.is_assigned_once_in_lifetime(compiler)
                    {
                        return true;
                    }
                }
            }
            Token::TEMPLATELIT => {
                // A template literal is movable if all of the substitutions it contains are
                // movable.
                let mut child = value_node.get_first_child(compiler);
                while let Some(c) = child {
                    if c.is_template_lit_sub(compiler) {
                        let first = c.get_first_child(compiler);
                        if !self.can_move_value(compiler, scope, first) {
                            return false;
                        }
                    } else {
                        check_state!(
                            c.is_template_lit_string(compiler),
                            "%s",
                            c.to_string(compiler)
                        );
                    }
                    child = c.get_next(compiler);
                }
                return true;
            }
            Token::GETPROP => {
                // `Symbol` is a built-in JavaScript object that is guaranteed to be unique.
                // Therefore it is movable. Any properties on `Symbol` are also movable (e.g
                // `Symbol.iterator`).
                let child = value_node.get_first_child(compiler);
                if let Some(child) = child
                    && child.is_name(compiler)
                {
                    let symbol = child.get_string(compiler);
                    if symbol == "Symbol" {
                        return true;
                    }
                }
                return false;
            }
            _ => {}
        }

        false
    }
}

impl CompilerPass for CrossChunkReferenceCollector<'_> {
    /// Collects references and top-level statements from the given externs and root.
    // port: CrossChunkReferenceCollector#process(Node,Node)
    fn process(&mut self, compiler: &mut AbstractCompiler, externs: NodeId, root: NodeId) {
        check_state!(
            self.behavior.top_level_statements.is_empty(),
            "process() called more than once"
        );
        self.run_reference_collector(compiler, |reference_collector, compiler| {
            CompilerPass::process(reference_collector, compiler, externs, root);
        });
    }
}

/// Java's inner class `TopLevelStatementCollectingBehavior` together with the fields of the
/// collector it writes.
// port: CrossChunkReferenceCollector.TopLevelStatementCollectingBehavior
struct TopLevelStatementCollectingBehavior {
    /// List of all top-level statements in the order they appear in the AST.
    top_level_statements: Vec<TopLevelStatement>,

    statement_counter: i32,
    top_level_statement_draft: Option<TopLevelStatementDraft>,

    /// Rust-only (performance divergence): selective filter over non-exported globals declared in
    /// `root` (`CLOSURE_RS_CCCM_FAST`).
    selective: Option<SelectiveGlobalFilter>,
}

impl TopLevelStatementCollectingBehavior {
    // port: CrossChunkReferenceCollector#initializeDraftStatement
    fn initialize_draft_statement(
        &mut self,
        compiler: &AbstractCompiler,
        chunk: Option<JSChunk>,
        statement_node: NodeId,
    ) -> TopLevelStatementDraft {
        let original_order = self.statement_counter;
        self.statement_counter += 1;
        let mut draft = TopLevelStatementDraft::new(original_order, chunk, statement_node);
        // Determine whether this statement declares a name or not.
        // If so, save its name node and value node, if any.
        if let Some((name_node, value_node)) = extract_declaration_draft(compiler, statement_node) {
            draft.declared_name_node = Some(name_node);
            draft.declared_value_node = value_node;
        }
        draft
    }
}

impl Behavior for TopLevelStatementCollectingBehavior {
    fn needs_name(&self, ast: &Ast, node: NodeId) -> bool {
        match &self.selective {
            None => true,
            Some(sel) => {
                let s = node.get_string_ref(ast);
                !s.is_empty() && bloom_contains(&sel.bloom, s) && sel.needed_names.contains(s)
            }
        }
    }

    fn can_skip_entire_function_subtree(&self, fn_node: NodeId) -> bool {
        self.selective
            .as_ref()
            .is_some_and(|sel| !sel.fns_to_enter.contains(&fn_node))
    }

    // Rust-only (performance divergence): the references of a function body come from its cached
    // sites. The variable filter depends only on the binding, and inside a function body this
    // behavior reads nothing but the references added.
    fn can_reuse_function_reference_sites(&self) -> bool {
        self.selective.is_none()
    }

    fn observes_replayed_references(&self) -> bool {
        true
    }

    // Rust-only (performance divergence): the scope exits do nothing, and the filter depends on
    // the variable alone (whether it is global, and its name). Of what a function subtree holds,
    // this behavior reads the references added (`after_replayed_reference` stands in for
    // `after_visit_node`) and acts on no other node but the function itself, which it is told
    // about. Of a reference, it reads the scope to find the variable (`Reference::get_symbol`),
    // of a declared name (never inside a function) to look up names in `can_move_value`, and in
    // `ReferenceCollection::is_well_defined` and `is_assigned_once_in_lifetime` as
    // InlineVariables does (see there).
    fn clean_subtree_cache(&self) -> Option<CacheOf> {
        self.selective
            .is_none()
            .then_some(|compiler: &mut AbstractCompiler| {
                &mut compiler.function_reference_sites.cross_chunk_subtrees
            })
    }

    // Rust-only (performance divergence): the scope exits do nothing, so a leaf function is clean
    // whatever its variables (`leaf_screen`).
    fn leaf_screen(&self) -> LeafScreen {
        if self.selective.is_some() {
            LeafScreen::None
        } else {
            LeafScreen::FreeReferencesOnly
        }
    }

    // InlineVariables keeps clean functions in which it found nothing to change.
    fn clean_subtree_fallback(&self) -> Option<CacheOf> {
        self.selective
            .is_none()
            .then_some(|compiler: &mut AbstractCompiler| {
                &mut compiler.inline_vars_clean_cache.clean_subtrees
            })
    }

    fn after_replayed_reference(&mut self, t: &mut NodeTraversal<'_>, reference: &Reference) {
        if let Some(draft) = &mut self.top_level_statement_draft
            && reference.get_node().is_name(t)
        {
            if Some(reference.get_node()) == draft.declared_name_node {
                draft.declared_name_reference = Some(reference.clone());
            } else {
                draft.non_declaration_references.push(reference.clone());
            }
        }
    }

    // port: CrossChunkReferenceCollector.TopLevelStatementCollectingBehavior#beforeTraverseNode
    fn before_traverse_node(
        &mut self,
        t: &mut NodeTraversal<'_>,
        n: NodeId,
        parent: Option<NodeId>,
    ) {
        if let Some(parent) = parent
            && NodeUtil::is_top_level(t, parent)
        {
            check_state!(
                self.top_level_statement_draft.is_none(),
                "%s",
                n.to_string(t)
            );
            let chunk = t.get_chunk();
            let draft = self.initialize_draft_statement(t.get_compiler(), chunk, n);
            self.top_level_statement_draft = Some(draft);
        }
    }

    // port: CrossChunkReferenceCollector.TopLevelStatementCollectingBehavior#afterVisitNode
    fn after_visit_node(
        &mut self,
        t: &mut NodeTraversal<'_>,
        n: NodeId,
        _parent: Option<NodeId>,
        added_reference: Option<&Reference>,
    ) {
        let Some(draft) = &self.top_level_statement_draft else {
            return;
        };
        if n == draft.statement_node {
            let draft = self.top_level_statement_draft.take().unwrap();
            self.top_level_statements
                .push(TopLevelStatement::new(draft));
        } else if let Some(added_reference) = added_reference
            && n.is_name(t)
        {
            let draft = self.top_level_statement_draft.as_mut().unwrap();
            if Some(added_reference.get_node()) == draft.declared_name_node {
                draft.declared_name_reference = Some(added_reference.clone());
            } else {
                draft
                    .non_declaration_references
                    .push(added_reference.clone());
            }
        }
    }

    // port: CrossChunkReferenceCollector.TopLevelStatementCollectingBehavior#afterExitScope
    fn after_exit_scope(&mut self, _t: &mut NodeTraversal<'_>, _reference_map: &dyn ReferenceMap) {}
}

/// Represents a top-level statement and the references to global names it contains.
pub struct TopLevelStatement {
    /// 0-based index indicating original order of this statement in the source.
    original_order: i32,

    chunk: Option<JSChunk>,
    statement_node: NodeId,
    non_declaration_references: Vec<Reference>,
    declared_name_reference: Option<Reference>,
    declared_value_node: Option<NodeId>,
}

impl TopLevelStatement {
    // port: CrossChunkReferenceCollector.TopLevelStatement#TopLevelStatement
    fn new(draft: TopLevelStatementDraft) -> Self {
        Self {
            original_order: draft.original_order,
            chunk: draft.chunk,
            statement_node: draft.statement_node,
            non_declaration_references: draft.non_declaration_references,
            declared_name_reference: draft.declared_name_reference,
            declared_value_node: draft.declared_value_node,
        }
    }

    // port: CrossChunkReferenceCollector.TopLevelStatement#getOriginalOrder
    pub fn get_original_order(&self) -> i32 {
        self.original_order
    }

    // port: CrossChunkReferenceCollector.TopLevelStatement#getChunk
    pub fn get_chunk(&self) -> Option<&JSChunk> {
        self.chunk.as_ref()
    }

    // port: CrossChunkReferenceCollector.TopLevelStatement#getStatementNode
    pub fn get_statement_node(&self) -> NodeId {
        self.statement_node
    }

    // port: CrossChunkReferenceCollector.TopLevelStatement#getNonDeclarationReferences
    pub fn get_non_declaration_references(&self) -> &[Reference] {
        &self.non_declaration_references
    }

    // port: CrossChunkReferenceCollector.TopLevelStatement#isDeclarationStatement
    pub fn is_declaration_statement(&self) -> bool {
        self.declared_name_reference.is_some()
    }

    // port: CrossChunkReferenceCollector.TopLevelStatement#getDeclaredNameReference
    pub fn get_declared_name_reference(&self) -> &Reference {
        check_not_null!(self.declared_name_reference.as_ref())
    }

    // port: CrossChunkReferenceCollector.TopLevelStatement#getDeclaredValueNode
    pub fn get_declared_value_node(&self) -> Option<NodeId> {
        self.declared_value_node
    }

    /// Java's inner class reads the enclosing collector; Rust passes it explicitly.
    // port: CrossChunkReferenceCollector.TopLevelStatement#isMovableDeclaration
    pub fn is_movable_declaration(
        &self,
        compiler: &mut AbstractCompiler,
        collector: &CrossChunkReferenceCollector<'_>,
    ) -> bool {
        self.is_declaration_statement()
            && collector.can_move_value(
                compiler,
                self.declared_name_reference
                    .as_ref()
                    .unwrap()
                    .get_scope()
                    .unwrap(),
                self.declared_value_node,
            )
    }
}

/// Holds statement info temporarily while the statement is being traversed.
struct TopLevelStatementDraft {
    /// 0-based index indicating original order of this statement in the source.
    original_order: i32,

    chunk: Option<JSChunk>,
    statement_node: NodeId,
    non_declaration_references: Vec<Reference>,
    declared_value_node: Option<NodeId>,
    declared_name_node: Option<NodeId>,
    declared_name_reference: Option<Reference>,
}

impl TopLevelStatementDraft {
    // port: CrossChunkReferenceCollector.TopLevelStatementDraft#TopLevelStatementDraft
    fn new(original_order: i32, chunk: Option<JSChunk>, statement_node: NodeId) -> Self {
        Self {
            original_order,
            chunk,
            statement_node,
            non_declaration_references: Vec::new(),
            declared_value_node: None,
            declared_name_node: None,
            declared_name_reference: None,
        }
    }
}
