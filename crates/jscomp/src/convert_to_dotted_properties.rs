/*
 * Copyright 2004 The Closure Compiler Authors.
 * Copyright 2007 The Closure Compiler Authors.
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
//   src/com/google/javascript/jscomp/ConvertToDottedProperties.java,
//   src/com/google/javascript/jscomp/NodeTraversal.java.

//! Port of ConvertToDottedProperties.java.
//!
//! Converts property accesses from quoted string or bracket access syntax to dot or unquoted
//! string syntax, where possible. Dot syntax is more compact.
#![allow(clippy::collapsible_if, clippy::collapsible_match)] // Retain Java control flow.
use crate::{
    AbstractCompiler,
    accessor_summary::PropertyAccessKind,
    compiler_pass::CompilerPass,
    function_vars::{
        IIFE_SPLIT_MAX_DEPTH, IIFE_SPLIT_MIN_CHARS, callee_iife_function, lpt_char_runs,
        splittable_iife_body, unwrap_iife_call,
    },
    gather_getter_and_setter_properties::GatherGetterAndSetterProperties,
    node_traversal::{Callback, NodeTraversal},
    node_util::NodeUtil,
    parallel_parse::{parallel_thread_count_for_chars, root_source_chars, run_scoped_indexed},
};
use closure_parsing::parser::feature_set::{Feature, FeatureSet};
use closure_rhino::check_state;
use closure_rhino::{
    ir::IR,
    js_string::JsString,
    node::{Ast, NodeId},
    token::Token,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum QuickPassFastMode {
    Off,
    On,
    Verify,
}

/// `CLOSURE_RS_QUICK_PASSES_FAST=off` disables the Round 2 fast/parallel quick-pass paths;
/// `=verify` runs both the fast/parallel path and the legacy serial path and asserts 100% parity.
pub(crate) fn quick_pass_fast_mode() -> QuickPassFastMode {
    static MODE: std::sync::LazyLock<QuickPassFastMode> = std::sync::LazyLock::new(|| {
        match std::env::var("CLOSURE_RS_QUICK_PASSES_FAST").as_deref() {
            Ok("off") => QuickPassFastMode::Off,
            Ok("verify") => QuickPassFastMode::Verify,
            _ => QuickPassFastMode::On,
        }
    });
    *MODE
}

/// Rust-only (performance divergence): a work unit in exact post-order across scripts and split
/// giant IIFEs/UMD wrappers so read-only AST discovery can run in parallel across `&Ast` without
/// missing or reordering any node.
#[derive(Clone, Copy, Debug)]
pub(crate) struct PostOrderWalkItem {
    pub(crate) node: NodeId,
    /// When `true`, walk the entire subtree rooted at `node`. When `false`, visit only `node`
    /// itself (its children were already emitted as preceding items).
    pub(crate) descend: bool,
    /// Whether `node` is in global hoist scope (not inside a `FUNCTION`, `MODULE_BODY`, or
    /// class static block).
    pub(crate) in_global_hoist: bool,
    /// Enclosing `SCRIPT` node, if any.
    pub(crate) script: Option<NodeId>,
    /// Approximate character weight for LPT work chunking.
    pub(crate) chars: usize,
}

pub(crate) fn push_split_stmt_postorder(
    ast: &Ast,
    stmt: NodeId,
    in_global_hoist: bool,
    script: Option<NodeId>,
    depth: u8,
    out: &mut Vec<PostOrderWalkItem>,
) {
    let stmt_chars = stmt.get_length(ast).max(0) as usize;
    if depth < IIFE_SPLIT_MAX_DEPTH
        && stmt_chars >= IIFE_SPLIT_MIN_CHARS
        && let Some((call, _)) = unwrap_iife_call(ast, stmt)
        && let Some(callee) = call.get_first_child(ast)
    {
        let callee_fn = callee_iife_function(ast, callee)
            .and_then(|f| splittable_iife_body(ast, f).map(|body| (f, body)));
        let mut any_splittable_arg = false;
        if callee_fn.is_none() {
            let mut arg = callee.get_next(ast);
            while let Some(a) = arg {
                if a.is_function(ast) && splittable_iife_body(ast, a).is_some() {
                    any_splittable_arg = true;
                    break;
                }
                arg = a.get_next(ast);
            }
        }
        if callee_fn.is_some() || any_splittable_arg {
            // Walk from `stmt` down to `call`, emitting any `ASSIGN` LHS before `call` and
            // recording outer wrapper nodes to emit in inner-to-outer post-order after `call`.
            let mut wrappers = Vec::with_capacity(6);
            wrappers.push(stmt);
            let mut cur = match stmt.get_token(ast) {
                Token::EXPR_RESULT => stmt.get_first_child(ast).unwrap(),
                Token::VAR | Token::LET | Token::CONST => {
                    let name = stmt.get_first_child(ast).unwrap();
                    wrappers.push(name);
                    name.get_first_child(ast).unwrap()
                }
                _ => unreachable!("unwrap_iife_call only matches EXPR_RESULT/VAR/LET/CONST"),
            };
            while cur != call {
                wrappers.push(cur);
                if cur.is_assign(ast) {
                    let lhs = cur.get_first_child(ast).unwrap();
                    out.push(PostOrderWalkItem {
                        node: lhs,
                        descend: true,
                        in_global_hoist,
                        script,
                        chars: lhs.get_length(ast).max(0) as usize,
                    });
                    cur = cur.get_last_child(ast).unwrap();
                } else {
                    cur = cur.get_first_child(ast).unwrap();
                }
            }

            if let Some((fn_node, body)) = callee_fn {
                push_split_fn_postorder(ast, fn_node, body, in_global_hoist, script, depth, out);
                if callee != fn_node {
                    out.push(PostOrderWalkItem {
                        node: callee,
                        descend: false,
                        in_global_hoist,
                        script,
                        chars: 1,
                    });
                }
            } else {
                out.push(PostOrderWalkItem {
                    node: callee,
                    descend: true,
                    in_global_hoist,
                    script,
                    chars: callee.get_length(ast).max(0) as usize,
                });
            }

            let mut arg = callee.get_next(ast);
            while let Some(a) = arg {
                if a.is_function(ast)
                    && let Some(arg_body) = splittable_iife_body(ast, a)
                {
                    push_split_fn_postorder(ast, a, arg_body, in_global_hoist, script, depth, out);
                } else {
                    out.push(PostOrderWalkItem {
                        node: a,
                        descend: true,
                        in_global_hoist,
                        script,
                        chars: a.get_length(ast).max(0) as usize,
                    });
                }
                arg = a.get_next(ast);
            }

            out.push(PostOrderWalkItem {
                node: call,
                descend: false,
                in_global_hoist,
                script,
                chars: 1,
            });
            for w in wrappers.into_iter().rev() {
                out.push(PostOrderWalkItem {
                    node: w,
                    descend: false,
                    in_global_hoist,
                    script,
                    chars: 1,
                });
            }
            return;
        }
    }
    out.push(PostOrderWalkItem {
        node: stmt,
        descend: true,
        in_global_hoist,
        script,
        chars: stmt_chars,
    });
}

fn push_split_fn_postorder(
    ast: &Ast,
    fn_node: NodeId,
    body: NodeId,
    outer_global_hoist: bool,
    script: Option<NodeId>,
    depth: u8,
    out: &mut Vec<PostOrderWalkItem>,
) {
    let fn_name = fn_node.get_first_child(ast).unwrap();
    let params = fn_name.get_next(ast).unwrap();
    out.push(PostOrderWalkItem {
        node: fn_name,
        descend: true,
        in_global_hoist: false,
        script,
        chars: fn_name.get_length(ast).max(0) as usize,
    });
    out.push(PostOrderWalkItem {
        node: params,
        descend: true,
        in_global_hoist: false,
        script,
        chars: params.get_length(ast).max(0) as usize,
    });
    let mut child = body.get_first_child(ast);
    while let Some(c) = child {
        push_split_stmt_postorder(ast, c, false, script, depth + 1, out);
        child = c.get_next(ast);
    }
    out.push(PostOrderWalkItem {
        node: body,
        descend: false,
        in_global_hoist: false,
        script,
        chars: 1,
    });
    out.push(PostOrderWalkItem {
        node: fn_node,
        descend: false,
        in_global_hoist: outer_global_hoist,
        script,
        chars: 1,
    });
}

pub(crate) fn collect_split_postorder_units(
    ast: &Ast,
    root: NodeId,
    in_global_hoist: bool,
) -> Vec<PostOrderWalkItem> {
    fn push_script(
        ast: &Ast,
        script: NodeId,
        in_global_hoist: bool,
        out: &mut Vec<PostOrderWalkItem>,
    ) {
        match script.get_first_child(ast) {
            Some(body) if body.is_module_body(ast) => {
                let mut child = body.get_first_child(ast);
                while let Some(c) = child {
                    push_split_stmt_postorder(ast, c, false, Some(script), 0, out);
                    child = c.get_next(ast);
                }
                out.push(PostOrderWalkItem {
                    node: body,
                    descend: false,
                    in_global_hoist,
                    script: Some(script),
                    chars: 1,
                });
            }
            _ => {
                let mut child = script.get_first_child(ast);
                while let Some(c) = child {
                    push_split_stmt_postorder(ast, c, in_global_hoist, Some(script), 0, out);
                    child = c.get_next(ast);
                }
            }
        }
        out.push(PostOrderWalkItem {
            node: script,
            descend: false,
            in_global_hoist,
            script: Some(script),
            chars: 1,
        });
    }

    let mut units = Vec::new();
    if root.is_root(ast) {
        // Count scripts and total chars first: when a compilation already has many balanced scripts
        // (e.g. 394 scripts in onlyoffice-cell), emit each non-dominant SCRIPT as a single coarse
        // unit instead of splitting all scripts' IIFEs into tens of thousands of items serially on
        // the main thread. Still split dominant giant scripts (e.g. single-bundle IIFEs).
        let mut script_count = 0usize;
        let mut total_chars = 0usize;
        let mut child = root.get_first_child(ast);
        while let Some(c) = child {
            if c.is_script(ast) {
                if c.get_first_child(ast).is_some() {
                    script_count += 1;
                    total_chars = total_chars.saturating_add(c.get_length(ast).max(0) as usize);
                }
            } else {
                script_count += 1;
                total_chars = total_chars.saturating_add(c.get_length(ast).max(0) as usize);
            }
            child = c.get_next(ast);
        }
        let mut child = root.get_first_child(ast);
        while let Some(c) = child {
            if c.is_script(ast) {
                let c_chars = c.get_length(ast).max(0) as usize;
                let should_split = c.get_first_child(ast).is_some()
                    && (script_count < 32
                        || (c_chars >= 64_000 && c_chars.saturating_mul(8) >= total_chars));
                if should_split {
                    push_script(ast, c, in_global_hoist, &mut units);
                } else {
                    units.push(PostOrderWalkItem {
                        node: c,
                        descend: true,
                        in_global_hoist,
                        script: Some(c),
                        chars: c_chars,
                    });
                }
            } else {
                push_split_stmt_postorder(ast, c, in_global_hoist, None, 0, &mut units);
            }
            child = c.get_next(ast);
        }
        units.push(PostOrderWalkItem {
            node: root,
            descend: false,
            in_global_hoist,
            script: None,
            chars: 1,
        });
    } else if root.is_script(ast) {
        push_script(ast, root, in_global_hoist, &mut units);
    } else if root.is_module_body(ast) {
        let mut child = root.get_first_child(ast);
        while let Some(c) = child {
            push_split_stmt_postorder(ast, c, false, root.get_parent(ast), 0, &mut units);
            child = c.get_next(ast);
        }
        units.push(PostOrderWalkItem {
            node: root,
            descend: false,
            in_global_hoist,
            script: root.get_parent(ast),
            chars: 1,
        });
    } else {
        units.push(PostOrderWalkItem {
            node: root,
            descend: true,
            in_global_hoist,
            script: None,
            chars: root.get_length(ast).max(0) as usize,
        });
    }
    units
}

/// Runs `walk_item` over `units` in exact unit order, parallelizing with LPT char-balanced runs
/// when `threads >= 2`.
pub(crate) fn collect_postorder_in_parallel<R: Send>(
    thread_name: &str,
    threads: usize,
    units: &[PostOrderWalkItem],
    walk_item: impl Fn(&PostOrderWalkItem, &mut Vec<R>) + Sync,
) -> Vec<R> {
    if threads < 2 || units.len() < 2 {
        let mut out = Vec::new();
        for item in units {
            walk_item(item, &mut out);
        }
        return out;
    }
    let total_chars: usize = units.iter().map(|u| u.chars).sum();
    let target_runs = (threads * 4).max(1);
    let max_items = units.len().div_ceil(target_runs).max(1);
    let max_chars = total_chars.div_ceil(target_runs).max(16_384);
    let runs = lpt_char_runs(units.len(), max_items, max_chars, |i| units[i].chars);
    let mut ordered: Vec<Vec<R>> = (0..runs.len()).map(|_| Vec::new()).collect();
    let batches = run_scoped_indexed(thread_name, threads, &runs, |_, &(run_idx, start, end)| {
        let mut local = Vec::new();
        for item in &units[start..end] {
            walk_item(item, &mut local);
        }
        (!local.is_empty()).then_some((run_idx, local))
    });
    for batch in batches {
        for (_, (run_idx, local)) in batch {
            ordered[run_idx] = local;
        }
    }
    let total: usize = ordered.iter().map(Vec::len).sum();
    let mut out = Vec::with_capacity(total);
    for local in ordered {
        out.extend(local);
    }
    out
}

pub struct ConvertToDottedProperties;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DottedCandidateKind {
    ComputedPropOrField,
    QuotedProp,
    GetElem,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DottedCandidate {
    node: NodeId,
    script: Option<NodeId>,
    kind: DottedCandidateKind,
}

enum ScanEvent {
    Candidate(DottedCandidate),
    Accessor(JsString, PropertyAccessKind),
}

impl ConvertToDottedProperties {
    // port: ConvertToDottedProperties#ConvertToDottedProperties
    pub fn new() -> Self {
        Self
    }

    #[inline]
    fn classify_node(ast: &Ast, n: NodeId, parent: Option<NodeId>) -> Option<DottedCandidateKind> {
        match n.get_token(ast) {
            Token::COMPUTED_PROP | Token::COMPUTED_FIELD_DEF => {
                let left_elem = n.get_first_child(ast).unwrap();
                if left_elem.is_string_lit(ast) {
                    let s = left_elem.get_string_ref(ast);
                    if NodeUtil::is_valid_property_name(FeatureSet::ES3, s)
                        && s != "constructor"
                        && !(parent.unwrap().is_object_lit(ast) && s == "__proto__")
                    {
                        return Some(DottedCandidateKind::ComputedPropOrField);
                    }
                }
                None
            }
            Token::GETTER_DEF | Token::SETTER_DEF | Token::STRING_KEY => {
                if n.get_boolean_prop(ast, NodeId::QUOTED_PROP)
                    && NodeUtil::is_valid_property_name(FeatureSet::ES3, n.get_string_ref(ast))
                {
                    Some(DottedCandidateKind::QuotedProp)
                } else {
                    None
                }
            }
            Token::OPTCHAIN_GETELEM | Token::GETELEM => {
                let left = n.get_first_child(ast).unwrap();
                let right = left.get_next(ast).unwrap();
                if right.is_string_lit(ast)
                    && NodeUtil::is_valid_property_name(FeatureSet::ES3, right.get_string_ref(ast))
                {
                    Some(DottedCandidateKind::GetElem)
                } else {
                    None
                }
            }
            _ => None,
        }
    }

    fn walk_scan_subtree(
        ast: &Ast,
        n: NodeId,
        parent: Option<NodeId>,
        script: Option<NodeId>,
        collect_accessors: bool,
        out: &mut Vec<ScanEvent>,
    ) {
        let tok = n.get_token(ast);
        let cur_script = if tok == Token::SCRIPT {
            Some(n)
        } else {
            script
        };
        if tok == Token::CLASS_MEMBERS {
            // Exact `NodeTraversal::handle_class_members` order: computed keys first, then each
            // member's value and the member itself.
            let mut child = n.get_first_child(ast);
            while let Some(c) = child {
                let next = c.get_next(ast);
                if c.is_computed_prop(ast) || c.is_computed_field_def(ast) {
                    Self::walk_scan_subtree(
                        ast,
                        c.get_first_child(ast).unwrap(),
                        Some(c),
                        cur_script,
                        collect_accessors,
                        out,
                    );
                }
                child = next;
            }
            let mut child = n.get_first_child(ast);
            while let Some(c) = child {
                let next = c.get_next(ast);
                match c.get_token(ast) {
                    Token::COMPUTED_PROP => {
                        Self::walk_scan_subtree(
                            ast,
                            c.get_last_child(ast).unwrap(),
                            Some(c),
                            cur_script,
                            collect_accessors,
                            out,
                        );
                        Self::visit_scan_node(
                            ast,
                            c,
                            Token::COMPUTED_PROP,
                            Some(n),
                            cur_script,
                            collect_accessors,
                            out,
                        );
                    }
                    Token::COMPUTED_FIELD_DEF => {
                        if c.has_two_children(ast) {
                            Self::walk_scan_subtree(
                                ast,
                                c.get_last_child(ast).unwrap(),
                                Some(c),
                                cur_script,
                                collect_accessors,
                                out,
                            );
                        }
                        Self::visit_scan_node(
                            ast,
                            c,
                            Token::COMPUTED_FIELD_DEF,
                            Some(n),
                            cur_script,
                            collect_accessors,
                            out,
                        );
                    }
                    _ => {
                        Self::walk_scan_subtree(
                            ast,
                            c,
                            Some(n),
                            cur_script,
                            collect_accessors,
                            out,
                        );
                    }
                }
                child = next;
            }
            return;
        }
        let mut child = n.get_first_child(ast);
        while let Some(c) = child {
            let next = c.get_next(ast);
            Self::walk_scan_subtree(ast, c, Some(n), cur_script, collect_accessors, out);
            child = next;
        }
        Self::visit_scan_node(ast, n, tok, parent, cur_script, collect_accessors, out);
    }

    #[inline]
    fn visit_scan_node(
        ast: &Ast,
        n: NodeId,
        tok: Token,
        parent: Option<NodeId>,
        script: Option<NodeId>,
        collect_accessors: bool,
        out: &mut Vec<ScanEvent>,
    ) {
        match tok {
            Token::COMPUTED_PROP | Token::COMPUTED_FIELD_DEF => {
                let left_elem = n.get_first_child(ast).unwrap();
                if left_elem.is_string_lit(ast) {
                    let s = left_elem.get_string_ref(ast);
                    if NodeUtil::is_valid_property_name(FeatureSet::ES3, s)
                        && s != "constructor"
                        && !(parent.unwrap().is_object_lit(ast) && s == "__proto__")
                    {
                        out.push(ScanEvent::Candidate(DottedCandidate {
                            node: n,
                            script,
                            kind: DottedCandidateKind::ComputedPropOrField,
                        }));
                    }
                }
            }
            Token::GETTER_DEF => {
                if n.get_boolean_prop(ast, NodeId::QUOTED_PROP)
                    && NodeUtil::is_valid_property_name(FeatureSet::ES3, n.get_string_ref(ast))
                {
                    out.push(ScanEvent::Candidate(DottedCandidate {
                        node: n,
                        script,
                        kind: DottedCandidateKind::QuotedProp,
                    }));
                }
                if collect_accessors {
                    out.push(ScanEvent::Accessor(
                        n.get_string(ast),
                        PropertyAccessKind::GETTER_ONLY,
                    ));
                }
            }
            Token::SETTER_DEF => {
                if n.get_boolean_prop(ast, NodeId::QUOTED_PROP)
                    && NodeUtil::is_valid_property_name(FeatureSet::ES3, n.get_string_ref(ast))
                {
                    out.push(ScanEvent::Candidate(DottedCandidate {
                        node: n,
                        script,
                        kind: DottedCandidateKind::QuotedProp,
                    }));
                }
                if collect_accessors {
                    out.push(ScanEvent::Accessor(
                        n.get_string(ast),
                        PropertyAccessKind::SETTER_ONLY,
                    ));
                }
            }
            Token::STRING_KEY => {
                if n.get_boolean_prop(ast, NodeId::QUOTED_PROP)
                    && NodeUtil::is_valid_property_name(FeatureSet::ES3, n.get_string_ref(ast))
                {
                    out.push(ScanEvent::Candidate(DottedCandidate {
                        node: n,
                        script,
                        kind: DottedCandidateKind::QuotedProp,
                    }));
                }
            }
            Token::OPTCHAIN_GETELEM | Token::GETELEM => {
                let left = n.get_first_child(ast).unwrap();
                let right = left.get_next(ast).unwrap();
                if right.is_string_lit(ast)
                    && NodeUtil::is_valid_property_name(FeatureSet::ES3, right.get_string_ref(ast))
                {
                    out.push(ScanEvent::Candidate(DottedCandidate {
                        node: n,
                        script,
                        kind: DottedCandidateKind::GetElem,
                    }));
                }
            }
            Token::CALL if collect_accessors => {
                GatherGetterAndSetterProperties::collect_accessors_from_call(
                    ast,
                    n,
                    &mut |k, v| {
                        out.push(ScanEvent::Accessor(k, v));
                    },
                );
            }
            _ => {}
        }
    }

    fn apply_candidate(compiler: &mut AbstractCompiler, cand: DottedCandidate) -> (bool, bool) {
        let n = cand.node;
        match cand.kind {
            DottedCandidateKind::ComputedPropOrField => {
                let left_elem = n.get_first_child(compiler).unwrap();
                let right_elem = left_elem.get_next(compiler);
                left_elem.detach(compiler);
                if let Some(right_elem) = right_elem {
                    right_elem.detach(compiler);
                }
                let is_computed_prop = n.is_computed_prop(compiler);
                let temp;
                if is_computed_prop {
                    let right_elem = right_elem.expect("NullPointerException");
                    if right_elem.is_function(compiler) {
                        if n.get_boolean_prop(compiler, NodeId::COMPUTED_PROP_GETTER) {
                            let name = left_elem.get_string(compiler);
                            temp = IR::getter_def(compiler, name, right_elem);
                        } else if n.get_boolean_prop(compiler, NodeId::COMPUTED_PROP_SETTER) {
                            let name = left_elem.get_string(compiler);
                            temp = IR::setter_def(compiler, name, right_elem);
                        } else if n.get_parent(compiler).unwrap().is_class_members(compiler) {
                            let name = left_elem.get_string(compiler);
                            temp = IR::member_function_def(compiler, name, right_elem);
                            let script = cand.script.unwrap();
                            NodeUtil::add_feature_to_script(
                                compiler,
                                script,
                                Feature::MEMBER_DECLARATIONS,
                            );
                        } else {
                            let name = left_elem.get_string(compiler);
                            temp = IR::string_key_with_value(compiler, name, right_elem);
                        }
                    } else {
                        let name = left_elem.get_string(compiler);
                        temp = IR::string_key_with_value(compiler, name, right_elem);
                    }
                } else if right_elem.is_none() {
                    let name = left_elem.get_string(compiler);
                    temp = compiler.new_string_with_token(Token::MEMBER_FIELD_DEF, name);
                } else {
                    let name = left_elem.get_string(compiler);
                    temp = IR::member_field_def(compiler, name, right_elem.unwrap());
                }
                let is_static_member = n.is_static_member(compiler);
                temp.set_static_member(compiler, is_static_member);
                n.replace_with(compiler, temp);
                compiler.report_change_to_enclosing_scope(temp);
                (is_computed_prop, false)
            }
            DottedCandidateKind::QuotedProp => {
                n.put_boolean_prop(compiler, NodeId::QUOTED_PROP, false);
                compiler.report_change_to_enclosing_scope(n);
                (false, false)
            }
            DottedCandidateKind::GetElem => {
                let left = n.get_first_child(compiler).unwrap();
                let right = left.get_next(compiler).unwrap();
                let right_name = right.get_string_ref(compiler);
                let may_create_define_call = n.is_get_elem(compiler)
                    && (right_name == "defineProperty"
                        || right_name == "defineProperties"
                        || right_name == "create")
                    && n.get_parent(compiler).is_some_and(|p| {
                        p.is_call(compiler) && p.get_first_child(compiler) == Some(n)
                    });
                left.detach(compiler);
                right.detach(compiler);
                let prop = right.get_string(compiler);
                let new_get_prop = if n.is_get_elem(compiler) {
                    IR::getprop(compiler, left, prop)
                } else if n.is_optional_chain_start(compiler) {
                    IR::start_opt_chain_getprop(compiler, left, prop)
                } else {
                    IR::continue_opt_chain_getprop(compiler, left, prop)
                };
                n.replace_with(compiler, new_get_prop);
                compiler.report_change_to_enclosing_scope(new_get_prop);
                (false, may_create_define_call)
            }
        }
    }

    // port: ConvertToDottedProperties#process
    pub fn process(&mut self, compiler: &mut AbstractCompiler, externs: NodeId, root: NodeId) {
        check_state!(compiler.get_life_cycle_stage().is_normalized());
        let mode = quick_pass_fast_mode();
        if mode == QuickPassFastMode::Off {
            NodeTraversal::traverse(compiler, root, self);
            GatherGetterAndSetterProperties::update(compiler, externs, root);
            return;
        }

        let statically_analyzable = compiler
            .get_options()
            .get_assume_properties_are_statically_analyzable();
        let collect_accessors = statically_analyzable;

        let (candidates, js_accessors) = {
            let ast = &compiler.ast;
            let work_chars = root_source_chars(ast, root);
            let events = if work_chars < 500_000 {
                let mut ev = Vec::new();
                Self::walk_scan_subtree(
                    ast,
                    root,
                    root.get_parent(ast),
                    None,
                    collect_accessors,
                    &mut ev,
                );
                ev
            } else {
                let units = collect_split_postorder_units(ast, root, true);
                let threads =
                    parallel_thread_count_for_chars(units.len(), 4, work_chars, 250_000, 8);
                collect_postorder_in_parallel("closure-dotted", threads, &units, |item, out| {
                    if item.descend {
                        Self::walk_scan_subtree(
                            ast,
                            item.node,
                            item.node.get_parent(ast),
                            item.script,
                            collect_accessors,
                            out,
                        );
                    } else {
                        Self::visit_scan_node(
                            ast,
                            item.node,
                            item.node.get_token(ast),
                            item.node.get_parent(ast),
                            item.script,
                            collect_accessors,
                            out,
                        );
                    }
                })
            };
            let mut candidates = Vec::new();
            let mut accessors = Vec::new();
            for ev in events {
                match ev {
                    ScanEvent::Candidate(c) => candidates.push(c),
                    ScanEvent::Accessor(k, v) => accessors.push((k, v)),
                }
            }
            (candidates, accessors)
        };

        if mode == QuickPassFastMode::Verify {
            struct VerifyCollector {
                candidates: Vec<DottedCandidate>,
            }
            impl Callback for VerifyCollector {
                fn should_traverse(
                    &mut self,
                    _t: &mut NodeTraversal<'_>,
                    _n: NodeId,
                    _parent: Option<NodeId>,
                ) -> bool {
                    true
                }
                fn visit(&mut self, t: &mut NodeTraversal<'_>, n: NodeId, parent: Option<NodeId>) {
                    if let Some(kind) = ConvertToDottedProperties::classify_node(t, n, parent) {
                        self.candidates.push(DottedCandidate {
                            node: n,
                            script: t.get_current_script(),
                            kind,
                        });
                    }
                }
            }
            let mut verifier = VerifyCollector {
                candidates: Vec::new(),
            };
            NodeTraversal::traverse(compiler, root, &mut verifier);
            assert_eq!(
                candidates, verifier.candidates,
                "CLOSURE_RS_QUICK_PASSES_FAST=verify: ConvertToDottedProperties candidate mismatch"
            );
        }

        let mut changed_computed_prop = false;
        let mut changed_define_getelem = false;
        for cand in candidates {
            let (cp, dg) = Self::apply_candidate(compiler, cand);
            changed_computed_prop |= cp;
            changed_define_getelem |= dg;
        }

        if !changed_computed_prop && !changed_define_getelem && statically_analyzable {
            GatherGetterAndSetterProperties::update_with_precomputed_js(
                compiler,
                externs,
                root,
                js_accessors,
            );
            if mode == QuickPassFastMode::Verify {
                let actual = compiler.get_accessor_summary().cloned();
                GatherGetterAndSetterProperties::update(compiler, externs, root);
                let expected = compiler.get_accessor_summary().cloned();
                assert_eq!(
                    actual, expected,
                    "CLOSURE_RS_QUICK_PASSES_FAST=verify: ConvertToDottedProperties accessor summary mismatch"
                );
            }
        } else {
            GatherGetterAndSetterProperties::update(compiler, externs, root);
        }
    }
}

impl Default for ConvertToDottedProperties {
    fn default() -> Self {
        Self::new()
    }
}

impl CompilerPass for ConvertToDottedProperties {
    fn process(&mut self, compiler: &mut AbstractCompiler, externs: NodeId, root: NodeId) {
        ConvertToDottedProperties::process(self, compiler, externs, root);
    }
}

impl Callback for ConvertToDottedProperties {
    // port: NodeTraversal.AbstractPostOrderCallback#shouldTraverse
    fn should_traverse(
        &mut self,
        _t: &mut NodeTraversal<'_>,
        _n: NodeId,
        _parent: Option<NodeId>,
    ) -> bool {
        true
    }

    // port: ConvertToDottedProperties#visit
    fn visit(&mut self, t: &mut NodeTraversal<'_>, n: NodeId, parent: Option<NodeId>) {
        match n.get_token(t) {
            Token::COMPUTED_PROP | Token::COMPUTED_FIELD_DEF => {
                let left_elem = n.get_first_child(t).unwrap();
                let right_elem = left_elem.get_next(t);

                // not convert property named constructor or __proto__ in object literals.
                // ['constructor']() and constructor() are different.
                // {['__proto__']: v} defines an own property; {__proto__: v} sets prototype.
                if left_elem.is_string_lit(t) {
                    let s = left_elem.get_string_ref(t);
                    if NodeUtil::is_valid_property_name(FeatureSet::ES3, s)
                        && s != "constructor"
                        && !(parent.unwrap().is_object_lit(t) && s == "__proto__")
                    {
                        left_elem.detach(t);
                        if let Some(right_elem) = right_elem {
                            // A COMPUTED_FIELD_DEF has no second child when the field has no initializer.
                            right_elem.detach(t);
                        }
                        let temp;
                        if n.is_computed_prop(t) {
                            let right_elem = right_elem.expect("NullPointerException");
                            if right_elem.is_function(t) {
                                if n.get_boolean_prop(t, NodeId::COMPUTED_PROP_GETTER) {
                                    let name = left_elem.get_string(t);
                                    temp = IR::getter_def(t, name, right_elem);
                                } else if n.get_boolean_prop(t, NodeId::COMPUTED_PROP_SETTER) {
                                    let name = left_elem.get_string(t);
                                    temp = IR::setter_def(t, name, right_elem);
                                } else if n.get_parent(t).unwrap().is_class_members(t) {
                                    let name = left_elem.get_string(t);
                                    temp = IR::member_function_def(t, name, right_elem);
                                    let script = t.get_current_script().unwrap();
                                    NodeUtil::add_feature_to_script(
                                        t.get_compiler(),
                                        script,
                                        Feature::MEMBER_DECLARATIONS,
                                    );
                                } else {
                                    // TODO - further optimize this code to a member function
                                    let name = left_elem.get_string(t);
                                    temp = IR::string_key_with_value(t, name, right_elem);
                                }
                            } else {
                                let name = left_elem.get_string(t);
                                temp = IR::string_key_with_value(t, name, right_elem);
                            }
                        } else if right_elem.is_none() {
                            // An uninitialized field, e.g. `class C { ['x']; }`, becomes a 0-child
                            // MEMBER_FIELD_DEF, matching how the parser represents `class C { x; }`.
                            let name = left_elem.get_string(t);
                            temp = t.new_string_with_token(Token::MEMBER_FIELD_DEF, name);
                        } else {
                            let name = left_elem.get_string(t);
                            temp = IR::member_field_def(t, name, right_elem.unwrap());
                        }

                        let is_static_member = n.is_static_member(t);
                        temp.set_static_member(t, is_static_member);
                        n.replace_with(t, temp);
                        t.get_compiler().report_change_to_enclosing_scope(temp);
                    }
                }
            }
            Token::GETTER_DEF | Token::SETTER_DEF | Token::STRING_KEY => {
                if n.get_boolean_prop(t, NodeId::QUOTED_PROP)
                    && NodeUtil::is_valid_property_name(FeatureSet::ES3, n.get_string_ref(t))
                {
                    n.put_boolean_prop(t, NodeId::QUOTED_PROP, false);
                    t.get_compiler().report_change_to_enclosing_scope(n);
                }
            }
            Token::OPTCHAIN_GETELEM | Token::GETELEM => {
                let left = n.get_first_child(t).unwrap();
                let right = left.get_next(t).unwrap();
                if right.is_string_lit(t)
                    && NodeUtil::is_valid_property_name(FeatureSet::ES3, right.get_string_ref(t))
                {
                    left.detach(t);
                    right.detach(t);
                    let prop = right.get_string(t);
                    let new_get_prop = if n.is_get_elem(t) {
                        IR::getprop(t, left, prop)
                    } else if n.is_optional_chain_start(t) {
                        IR::start_opt_chain_getprop(t, left, prop)
                    } else {
                        IR::continue_opt_chain_getprop(t, left, prop)
                    };
                    n.replace_with(t, new_get_prop);
                    t.get_compiler()
                        .report_change_to_enclosing_scope(new_get_prop);
                }
            }
            _ => {}
        }
    }
}
