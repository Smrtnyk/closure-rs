/*
 * Copyright 2004 The Closure Compiler Authors.
 * Copyright 2008 The Closure Compiler Authors.
 * Copyright 2014 The Closure Compiler Authors.
 * Copyright 2018 The Closure Compiler Authors.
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
//   src/com/google/javascript/jscomp/AbstractVar.java,
//   src/com/google/javascript/jscomp/DataFlowAnalysis.java,
//   src/com/google/javascript/jscomp/NodeTraversal.java,
//   src/com/google/javascript/jscomp/SyntacticScopeCreator.java.

//! Rust-only, not in Java (crates/DESIGN.md, "Performance divergences"): the variables that
//! `NodeUtil::get_all_vars_declared_in_function` finds for a function, found from the `Ast` alone,
//! so that the per-function data-flow passes can analyse a function on a worker thread before
//! they create its scopes (which live in the compiler).
//!
//! `get_all_vars_declared_in_function` traverses the function (not the functions in it) and, for
//! every scope the traversal enters, lists the scope's variables in the order
//! `SyntacticScopeCreator` declared them. `FunctionVars::collect` enters the same scopes in the
//! same order and declares what `ScopeScanner` declares there, with the same tests for a
//! redeclaration. For a function with functions in it, it also finds what
//! `DataFlowAnalysis.computeEscaped` finds by closure capture: the variables of the function that
//! a name in a function below it resolves to, through the same scopes. It handles no function
//! with a CLASS or a synthetic block below it, or a name that may be an implicit variable
//! (`arguments`, `exports`, `super`, `this`): `None` for those, which the passes leave to the
//! scopes.
//!
//! The `VarId`s it hands out are not the compiler's: they stand for the variables of one function
//! (distinct variables have distinct ids), for analyses that compare variables but never look one
//! up in the compiler. They must not reach code that does.

use crate::{
    AbstractCompiler, AllVarsDeclaredInFunction, coding_convention::CodingConvention,
    live_variables_analysis::MAX_VARIABLES_TO_ANALYZE, node_util::NodeUtil, var::VarId,
};
use closure_rhino::{
    fast_hash::{IndexMap, LookupMap, LookupSet},
    js_string::JsString,
    node::{Ast, NodeId},
    token::Token,
};
use std::num::NonZeroU32;

/// One variable of a function, as `FunctionVars::collect` declared it.
pub(crate) struct FunctionVar {
    pub(crate) name: JsString,
    pub(crate) name_node: NodeId,
    /// The index of the variable's scope in `FunctionVars::scopes`.
    pub(crate) scope: usize,
    /// `AbstractVar#declarationType`.
    pub(crate) declaration_type: Token,
}

impl FunctionVar {
    // port: AbstractVar#isParam
    pub(crate) fn is_param(&self) -> bool {
        self.declaration_type == Token::PARAM_LIST
    }

    // port: AbstractVar#isCatch
    pub(crate) fn is_catch(&self) -> bool {
        self.declaration_type == Token::CATCH
    }

    pub(crate) fn is_let_or_const(&self) -> bool {
        matches!(self.declaration_type, Token::LET | Token::CONST)
    }
}

/// Outcome of `FunctionVars::collect_for_fsiv` / `collect_for_coalesce` / `collect_for_dae`:
/// allows early exit on variable-count limits or trivial no-op functions BEFORE running
/// `capture_walk` over nested functions.
pub(crate) enum CollectedVars {
    Vars(FunctionVars),
    TooManyVars,
    NoMerge,
}

/// The variables of a function, as `get_all_vars_declared_in_function` lists them.
#[derive(Default)]
pub(crate) struct FunctionVars {
    /// The scope roots in the order the traversal enters them: the FUNCTION, then (for a body
    /// that is a block) the function block, then the block scopes in it.
    pub(crate) scopes: Vec<NodeId>,
    /// The number of variables of each scope (`AbstractScope#getVarCount`).
    pub(crate) scope_var_counts: Vec<usize>,
    /// `AllVarsDeclaredInFunction#getAllVariablesInOrder`.
    pub(crate) ordered: Vec<FunctionVar>,
    /// `AllVarsDeclaredInFunction#getAllVariables`, as indexes into `ordered`.
    pub(crate) all: IndexMap<JsString, usize>,
    /// The variables (indexes into `ordered`) that a name in a function below this one resolves
    /// to, in the order `computeEscaped` meets them (with repeats).
    captured: Vec<usize>,
    /// Whether this function contains any nested `FUNCTION` node.
    has_nested_function: bool,
}

#[inline]
fn name_bit(name: &JsString) -> u64 {
    1u64 << (name.hash_bits_u32() & 63)
}

impl FunctionVars {
    /// The variables of `function`, or `None` for a function this collector leaves to the scopes
    /// (see the module comment).
    pub(crate) fn collect(ast: &Ast, function: NodeId) -> Option<Self> {
        if !function.is_function(ast) {
            return None;
        }
        let collector = Collector::scan_function(ast, function)?;
        Self::finish_collect(ast, function, collector)
    }

    /// Rust-only (performance divergence): `collect` for `FlowSensitiveInlineVariables`, returning
    /// `TooManyVars` before `capture_walk` when the function block scope already exceeds
    /// `MAX_VARIABLES_TO_ANALYZE` (exact match with `block_scope.get_var_count()`).
    pub(crate) fn collect_for_fsiv(ast: &Ast, function: NodeId) -> Option<CollectedVars> {
        if !function.is_function(ast) {
            return None;
        }
        let collector = Collector::scan_function(ast, function)?;
        let block_count = collector.vars.scope_var_counts.get(1).copied().unwrap_or(0) as i32;
        if block_count > MAX_VARIABLES_TO_ANALYZE {
            return Some(CollectedVars::TooManyVars);
        }
        Self::finish_collect(ast, function, collector).map(CollectedVars::Vars)
    }

    /// Rust-only (performance divergence): `collect` for `CoalesceVariableNames`, returning
    /// `TooManyVars` or `NoMerge` before `capture_walk` when the shallow
    /// function scan already settles the function.
    pub(crate) fn collect_for_coalesce(ast: &Ast, function: NodeId) -> Option<CollectedVars> {
        if !function.is_function(ast) {
            return None;
        }
        // Rust-only (performance divergence): a function with only parameter
        // variables cannot merge any of them. A named expression also declares
        // its own name. Leave patterns, defaults and the variable limit to the
        // usual scan, since TooManyVars affects the enclosing traversal.
        let name = function.get_first_child(ast)?;
        let params = name.get_next(ast)?;
        let body = params.get_next(ast)?;
        let tokens = body.subtree_tokens(ast);
        if (!body.has_children(ast)
            || (!tokens.may_have_function_or_class() && !tokens.may_have_declaration()))
            && (name.get_string_ref(ast).is_empty()
                || !NodeUtil::is_function_expression(ast, function))
            && params.is_param_list(ast)
            && params.children(ast).enumerate().all(|(i, p)| {
                i + 1 < MAX_VARIABLES_TO_ANALYZE as usize
                    && p.is_name(ast)
                    && !p.has_children(ast)
                    && *p.get_string_ref(ast) != VarId::ARGUMENTS
            })
        {
            return Some(CollectedVars::NoMerge);
        }
        let collector = Collector::scan_function(ast, function)?;
        let total = collector.vars.ordered.len();
        if total as i32 >= MAX_VARIABLES_TO_ANALYZE {
            return Some(CollectedVars::TooManyVars);
        }
        if total < 2 || collector.vars.ordered.iter().all(FunctionVar::is_param) {
            return Some(CollectedVars::NoMerge);
        }
        // Rust-only (performance divergence): before running `capture_walk` over nested functions,
        // rule out functions that already have fewer than 2 variables eligible for coalescing
        // (e.g. wrapper functions declaring only nested functions/classes or multi-lvalue decls).
        if collector.vars.has_nested_function {
            let mut elig_count = 0usize;
            let mut non_param_elig = false;
            for v in &collector.vars.ordered {
                let parent = v.name_node.get_parent(ast)?;
                if parent.is_function(ast) || parent.is_class(ast) {
                    continue;
                }
                if matches!(v.declaration_type, Token::LET | Token::CONST | Token::VAR) {
                    let name_decl = NodeUtil::get_enclosing_node(ast, v.name_node, &|ast, n| {
                        NodeUtil::is_name_declaration(ast, Some(n))
                    })?;
                    let mut count = 0usize;
                    NodeUtil::visit_lhs_nodes_in_node_readonly(ast, name_decl, &mut |_| count += 1);
                    if count > 1 {
                        continue;
                    }
                }
                elig_count += 1;
                if !v.is_param() {
                    non_param_elig = true;
                }
                if elig_count >= 2 && non_param_elig {
                    break;
                }
            }
            if elig_count < 2 || !non_param_elig {
                return Some(CollectedVars::NoMerge);
            }
        }
        Self::finish_collect(ast, function, collector).map(CollectedVars::Vars)
    }

    /// Rust-only (performance divergence): conservative fast check whether `function` could be
    /// skipped by `CoalesceVariableNames` (`>= MAX_VARIABLES_TO_ANALYZE` declared variables).
    /// Returns `true` if `Collector::scan_function` declines or counts `>= MAX_VARIABLES_TO_ANALYZE`.
    pub(crate) fn might_be_too_many_for_coalesce(ast: &Ast, function: NodeId) -> bool {
        let Some(collector) = Collector::scan_function(ast, function) else {
            return true;
        };
        let total = collector.vars.ordered.len();
        total as i32 >= MAX_VARIABLES_TO_ANALYZE
    }

    /// Rust-only (performance divergence): `collect` for `DeadAssignmentsElimination`, returning
    /// `TooManyVars` before `capture_walk` when `function_scope + block_scope` exceeds
    /// `MAX_VARIABLES_TO_ANALYZE`.
    pub(crate) fn collect_for_dae(ast: &Ast, function: NodeId) -> Option<CollectedVars> {
        if !function.is_function(ast) {
            return None;
        }
        let collector = Collector::scan_function(ast, function)?;
        let fn_and_block = collector.vars.scope_var_counts[0]
            + collector.vars.scope_var_counts.get(1).copied().unwrap_or(0);
        if fn_and_block as i32 > MAX_VARIABLES_TO_ANALYZE {
            return Some(CollectedVars::TooManyVars);
        }
        Self::finish_collect(ast, function, collector).map(CollectedVars::Vars)
    }

    fn finish_collect(ast: &Ast, function: NodeId, collector: Collector<'_>) -> Option<Self> {
        let mut vars = collector.vars;
        if vars.has_nested_function {
            let nested_fns = collector.nested_fns;
            let nested_scope_pool = collector.nested_scope_pool;
            let own_name_bits = vars
                .ordered
                .iter()
                .fold(0, |bits, v| bits | name_bit(&v.name));
            let mut inner_shadows: LookupMap<NodeId, LookupSet<JsString>> = LookupMap::default();
            let mut captured = Vec::new();
            if vars.has_unique_names() {
                // Rust-only (performance divergence): in normalized code every variable in the
                // function has a distinct name, so resolve captures directly via `vars.all` +
                // enclosing own-scope membership without allocating `own_frames` or re-walking
                // the outer function body.
                let mut inner_chain: Vec<NodeId> = Vec::new();
                for (nested_fn, scope_start, scope_len) in nested_fns {
                    let own_scopes = &nested_scope_pool
                        [scope_start as usize..(scope_start + scope_len) as usize];
                    let mut own_scope_mask = 0u64;
                    for &sc in own_scopes {
                        if sc < 64 {
                            own_scope_mask |= 1u64 << sc;
                        }
                    }
                    inner_chain.clear();
                    Self::capture_walk_unique(
                        ast,
                        nested_fn,
                        false,
                        own_name_bits,
                        &vars.all,
                        &vars.ordered,
                        own_scope_mask,
                        own_scopes,
                        &mut inner_shadows,
                        &mut inner_chain,
                        0,
                        false,
                        &mut captured,
                    )?;
                }
            } else {
                let mut own_frames: LookupMap<NodeId, LookupMap<JsString, usize>> =
                    LookupMap::with_capacity(vars.scopes.len());
                for &scope_root in &vars.scopes {
                    own_frames.insert(scope_root, LookupMap::default());
                }
                for (idx, var) in vars.ordered.iter().enumerate() {
                    own_frames
                        .get_mut(&vars.scopes[var.scope])
                        .unwrap()
                        .insert(var.name.clone(), idx);
                }
                let mut chain: Vec<(NodeId, bool)> = Vec::new();
                for (nested_fn, scope_start, scope_len) in nested_fns {
                    chain.clear();
                    for &sc in
                        &nested_scope_pool[scope_start as usize..(scope_start + scope_len) as usize]
                    {
                        chain.push((vars.scopes[sc], true));
                    }
                    Self::capture_walk(
                        ast,
                        function,
                        nested_fn,
                        own_name_bits,
                        &vars.all,
                        &own_frames,
                        &mut inner_shadows,
                        &mut chain,
                        0,
                        false,
                        &mut captured,
                    )?;
                }
            }
            vars.captured = captured;
        }
        Some(vars)
    }

    /// Rust-only (performance divergence): specialized `capture_walk` starting directly at a
    /// nested `FUNCTION` when `vars.has_unique_names()`, eliminating outer-body re-walks and
    /// `own_frames` allocations, with leaf/`GETPROP`/childless-`NAME` fast paths.
    #[allow(clippy::too_many_arguments)]
    fn capture_walk_unique(
        ast: &Ast,
        n: NodeId,
        parent_is_function: bool,
        own_name_bits: u64,
        own_all: &IndexMap<JsString, usize>,
        ordered: &[FunctionVar],
        own_scope_mask: u64,
        own_scopes: &[usize],
        inner_shadows: &mut LookupMap<NodeId, LookupSet<JsString>>,
        inner_chain: &mut Vec<NodeId>,
        depth: usize,
        in_non_arrow_inner: bool,
        captured: &mut Vec<usize>,
    ) -> Option<()> {
        let token = n.get_token(ast);
        match token {
            Token::NUMBER
            | Token::STRINGLIT
            | Token::THIS
            | Token::TRUE
            | Token::FALSE
            | Token::NULL
            | Token::EMPTY
            | Token::REGEXP
            | Token::TEMPLATELIT_STRING
            | Token::BIGINT
            | Token::BREAK
            | Token::CONTINUE
            | Token::DEBUGGER => return Some(()),
            Token::GETPROP | Token::OPTCHAIN_GETPROP => {
                if let Some(c) = n.get_first_child(ast) {
                    Self::capture_walk_unique(
                        ast,
                        c,
                        false,
                        own_name_bits,
                        own_all,
                        ordered,
                        own_scope_mask,
                        own_scopes,
                        inner_shadows,
                        inner_chain,
                        depth,
                        in_non_arrow_inner,
                        captured,
                    )?;
                }
                return Some(());
            }
            Token::NAME => {
                if let Some(mut c) = n.get_first_child(ast) {
                    loop {
                        Self::capture_walk_unique(
                            ast,
                            c,
                            false,
                            own_name_bits,
                            own_all,
                            ordered,
                            own_scope_mask,
                            own_scopes,
                            inner_shadows,
                            inner_chain,
                            depth,
                            in_non_arrow_inner,
                            captured,
                        )?;
                        let Some(next) = c.get_next(ast) else {
                            break;
                        };
                        c = next;
                    }
                }
                if !in_non_arrow_inner {
                    InnerShadowCollector::check_implicit_name(ast, n)?;
                }
                if !parent_is_function {
                    let name = n.get_string_ref(ast);
                    if own_name_bits & name_bit(name) != 0
                        && let Some(&index) = own_all.get(name)
                    {
                        let var_scope = ordered[index].scope;
                        let in_own = if var_scope < 64 {
                            (own_scope_mask & (1u64 << var_scope)) != 0
                        } else {
                            own_scopes.contains(&var_scope)
                        };
                        if in_own {
                            let shadowed = !inner_shadows.is_empty()
                                && inner_chain.iter().rev().any(|root| {
                                    inner_shadows
                                        .get(root)
                                        .is_some_and(|names| names.contains(name))
                                });
                            if !shadowed {
                                captured.push(index);
                            }
                        }
                    }
                }
                return Some(());
            }
            Token::CLASS => return None,
            _ => {}
        }
        let mut depth = depth;
        let mut in_non_arrow_inner = in_non_arrow_inner;
        let mut added_shadow_roots: Vec<NodeId> = Vec::new();
        let enters_scope = match token {
            Token::FUNCTION => {
                depth += 1;
                if !n.is_arrow_function(ast) {
                    in_non_arrow_inner = true;
                }
                if own_name_bits != 0 {
                    InnerShadowCollector::scan_function(
                        ast,
                        n,
                        own_name_bits,
                        own_all,
                        in_non_arrow_inner,
                        inner_shadows,
                        &mut added_shadow_roots,
                    )?;
                } else {
                    let fn_name = n.get_first_child(ast)?;
                    if !in_non_arrow_inner {
                        InnerShadowCollector::check_implicit_name(ast, fn_name)?;
                    }
                    let args = fn_name.get_next(ast)?;
                    if !args.is_param_list(ast) {
                        return None;
                    }
                }
                true
            }
            Token::BLOCK => {
                if n.is_synthetic_block(ast) {
                    return None;
                }
                n.get_parent(ast)
                    .is_some_and(|p| !NodeUtil::is_switch_case(ast, p) && !p.is_catch(ast))
            }
            Token::FOR
            | Token::FOR_IN
            | Token::FOR_OF
            | Token::FOR_AWAIT_OF
            | Token::SWITCH_BODY => true,
            _ => false,
        };
        if enters_scope {
            inner_chain.push(n);
        }
        let is_fn = token == Token::FUNCTION;
        let mut child = n.get_first_child(ast);
        while let Some(c) = child {
            Self::capture_walk_unique(
                ast,
                c,
                is_fn,
                own_name_bits,
                own_all,
                ordered,
                own_scope_mask,
                own_scopes,
                inner_shadows,
                inner_chain,
                depth,
                in_non_arrow_inner,
                captured,
            )?;
            child = c.get_next(ast);
        }
        if enters_scope {
            inner_chain.pop();
        }
        for root in added_shadow_roots {
            inner_shadows.remove(&root);
        }
        Some(())
    }

    pub(crate) fn has_nested_function(&self) -> bool {
        self.has_nested_function
    }

    // port: DataFlowAnalysis#computeEscaped (the traversal)
    /// The traversal of `computeEscaped` below `function` (the function of these variables):
    /// `chain` holds the roots of the scopes it is in, innermost last (`true` = own scope of
    /// `function`, `false` = inner scope below a nested function), `depth` the number of
    /// functions below `function` it is in, `in_non_arrow_inner` whether any enclosing nested
    /// function strictly below `function` is a non-arrow function (which shadows `arguments`,
    /// `this`, and `super`). A name below a nested function (not the name of a function) that
    /// resolves, through `chain`, to a variable of `function` is captured.
    #[allow(clippy::too_many_arguments)]
    fn capture_walk(
        ast: &Ast,
        function: NodeId,
        n: NodeId,
        own_name_bits: u64,
        own_all: &IndexMap<JsString, usize>,
        own_frames: &LookupMap<NodeId, LookupMap<JsString, usize>>,
        inner_shadows: &mut LookupMap<NodeId, LookupSet<JsString>>,
        chain: &mut Vec<(NodeId, bool)>,
        depth: usize,
        in_non_arrow_inner: bool,
        captured: &mut Vec<usize>,
    ) -> Option<()> {
        let token = n.get_token(ast);
        if token == Token::CLASS {
            return None;
        }
        let mut depth = depth;
        let mut in_non_arrow_inner = in_non_arrow_inner;
        let mut added_shadow_roots: Vec<NodeId> = Vec::new();
        let enters_scope = match token {
            Token::FUNCTION => {
                if n != function {
                    depth += 1;
                    if !n.is_arrow_function(ast) {
                        in_non_arrow_inner = true;
                    }
                    if own_name_bits != 0 {
                        // Scan only this inner function's shallow statement tree for declarations
                        // whose names also appear in `own_all` (the only names that can shadow outer
                        // captures).
                        InnerShadowCollector::scan_function(
                            ast,
                            n,
                            own_name_bits,
                            own_all,
                            in_non_arrow_inner,
                            inner_shadows,
                            &mut added_shadow_roots,
                        )?;
                    } else {
                        let fn_name = n.get_first_child(ast)?;
                        if !in_non_arrow_inner {
                            InnerShadowCollector::check_implicit_name(ast, fn_name)?;
                        }
                        let args = fn_name.get_next(ast)?;
                        if !args.is_param_list(ast) {
                            return None;
                        }
                    }
                }
                true
            }
            Token::BLOCK => {
                if n.is_synthetic_block(ast) {
                    return None;
                }
                n.get_parent(ast)
                    .is_some_and(|p| !NodeUtil::is_switch_case(ast, p) && !p.is_catch(ast))
            }
            Token::FOR
            | Token::FOR_IN
            | Token::FOR_OF
            | Token::FOR_AWAIT_OF
            | Token::SWITCH_BODY => true,
            _ => false,
        };
        if enters_scope {
            let is_own = depth == 0;
            if is_own && !own_frames.contains_key(&n) {
                return None;
            }
            chain.push((n, is_own));
        }
        let mut child = n.get_first_child(ast);
        while let Some(c) = child {
            Self::capture_walk(
                ast,
                function,
                c,
                own_name_bits,
                own_all,
                own_frames,
                inner_shadows,
                chain,
                depth,
                in_non_arrow_inner,
                captured,
            )?;
            child = c.get_next(ast);
        }
        if token == Token::NAME && depth > 0 {
            if !in_non_arrow_inner {
                InnerShadowCollector::check_implicit_name(ast, n)?;
            }
            if !n.get_parent(ast)?.is_function(ast) {
                let name = n.get_string_ref(ast);
                let bit = name_bit(name);
                if own_name_bits & bit != 0 && own_all.contains_key(name) {
                    // `scope.getVar(n)`: the innermost scope that declares the name.
                    let has_inner_shadows = !inner_shadows.is_empty();
                    for &(root, is_own) in chain.iter().rev() {
                        if !is_own {
                            if has_inner_shadows
                                && inner_shadows
                                    .get(&root)
                                    .is_some_and(|names| names.contains(name))
                            {
                                break;
                            }
                        } else if let Some(&index) = own_frames.get(&root).unwrap().get(name) {
                            captured.push(index);
                            break;
                        }
                    }
                }
            }
        }
        if enters_scope {
            chain.pop();
        }
        for root in added_shadow_roots {
            inner_shadows.remove(&root);
        }
        Some(())
    }

    /// The stand-in id of `ordered[index]`.
    pub(crate) fn id(index: usize) -> VarId {
        VarId(NonZeroU32::new(u32::try_from(index + 1).unwrap()).unwrap())
    }

    /// The index into `ordered` of a stand-in id.
    pub(crate) fn index(id: VarId) -> usize {
        id.0.get() as usize - 1
    }

    /// `getAllVariables` with stand-in ids.
    pub(crate) fn all_vars_in_fn(&self) -> IndexMap<JsString, VarId> {
        self.all
            .iter()
            .map(|(name, &index)| (name.clone(), Self::id(index)))
            .collect()
    }

    /// `getAllVariablesInOrder` with stand-in ids.
    pub(crate) fn ordered_ids(&self) -> Vec<VarId> {
        (0..self.ordered.len()).map(Self::id).collect()
    }

    /// The root of the scope of `ordered[index]`.
    pub(crate) fn scope_root(&self, index: usize) -> NodeId {
        self.scopes[self.ordered[index].scope]
    }

    /// The variable count of the function block scope.
    pub(crate) fn block_var_count(&self) -> usize {
        self.scope_var_counts.get(1).copied().unwrap_or(0)
    }

    /// Whether every variable declared in the function has a distinct name (always true for
    /// normalized code).
    pub(crate) fn has_unique_names(&self) -> bool {
        self.all.len() == self.ordered.len()
    }

    /// What `DataFlowAnalysis.computeEscaped` finds, in its order: the captured variables, then
    /// those of `getAllVariables` that are catch variables or have an exported name.
    pub(crate) fn escaped(&self, convention: &dyn CodingConvention) -> Vec<usize> {
        if self.captured.is_empty() {
            let mut escaped = Vec::new();
            for &index in self.all.values() {
                let var = &self.ordered[index];
                if var.is_catch() || convention.is_exported_name(&var.name) {
                    escaped.push(index);
                }
            }
            return escaped;
        }
        let mut seen = LookupSet::with_capacity(self.captured.len());
        let mut escaped = Vec::with_capacity(self.captured.len());
        for &index in &self.captured {
            if seen.insert(index) {
                escaped.push(index);
            }
        }
        for &index in self.all.values() {
            let var = &self.ordered[index];
            if (var.is_catch() || convention.is_exported_name(&var.name)) && seen.insert(index) {
                escaped.push(index);
            }
        }
        escaped
    }

    /// For `CLOSURE_RS_PARALLEL_ANALYSIS=verify`: panics unless these are the variables that the
    /// scopes give for the function: `all_vars` (`get_all_vars_declared_in_function`) and, when
    /// given, the variable counts of the function scope and the function block scope.
    pub(crate) fn verify(
        &self,
        compiler: &AbstractCompiler,
        all_vars: &AllVarsDeclaredInFunction,
        counts: Option<(i32, i32)>,
        escaped: &closure_rhino::fast_hash::IndexSet<VarId>,
    ) {
        let ordered = all_vars.get_all_variables_in_order();
        let describe = || {
            format!(
                "CLOSURE_RS_PARALLEL_ANALYSIS=verify: FunctionVars differ for {} at {}",
                self.scopes[0].to_string(compiler),
                self.scopes[0].get_lineno(compiler)
            )
        };
        assert_eq!(ordered.len(), self.ordered.len(), "{}", describe());
        for (var, mine) in ordered.iter().zip(&self.ordered) {
            assert!(
                var.get_name(compiler) == mine.name
                    && var.get_name_node(compiler) == Some(mine.name_node)
                    && var.get_scope_root(compiler) == self.scopes[mine.scope]
                    && var.is_param(compiler) == mine.is_param()
                    && var.is_catch(compiler) == mine.is_catch(),
                "{} (variable {})",
                describe(),
                mine.name
            );
        }
        let all = all_vars.get_all_variables();
        assert_eq!(all.len(), self.all.len(), "{}", describe());
        for ((name, var), (my_name, &index)) in all.iter().zip(&self.all) {
            assert!(
                name == my_name && ordered.get(index) == Some(var),
                "{} (getAllVariables {})",
                describe(),
                name
            );
        }
        if let Some((function_count, block_count)) = counts {
            assert!(
                function_count as usize == self.scope_var_counts[0]
                    && block_count as usize == self.block_var_count(),
                "{} (counts)",
                describe()
            );
        }
        // `AbstractVar#equals`: the scopes may hand out another id for the same variable.
        let key = |var: &VarId| (var.get_name(compiler), var.get_scope_root(compiler));
        let mine: closure_rhino::fast_hash::IndexSet<(JsString, NodeId)> = self
            .escaped(compiler.get_coding_convention())
            .into_iter()
            .map(|index| key(&ordered[index]))
            .collect();
        let theirs: closure_rhino::fast_hash::IndexSet<(JsString, NodeId)> =
            escaped.iter().map(key).collect();
        assert!(
            mine.len() == theirs.len() && mine.iter().all(|var| theirs.contains(var)),
            "{} (escaped: {:?}, scopes: {:?})",
            describe(),
            mine.iter().map(|var| var.0.to_string()).collect::<Vec<_>>(),
            theirs
                .iter()
                .map(|var| var.0.to_string())
                .collect::<Vec<_>>()
        );
    }
}

/// Rust-only (performance divergence): fast shallow scope scanner for nested functions inside
/// `FunctionVars::capture_walk`. Records ONLY inner variable names that actually appear in the
/// outer function's `own_all` (guarded by `own_name_bits`), avoiding per-inner-function
/// `IndexMap` allocations and string clones. Also allows inner non-arrow functions to reference
/// `arguments`/`exports`/`this`/`super` since those cannot capture variables of the outer
/// function (which passed `Collector::scan_function` and thus has no such variables itself).
struct InnerShadowCollector<'a> {
    ast: &'a Ast,
    own_name_bits: u64,
    own_all: &'a IndexMap<JsString, usize>,
    in_non_arrow: bool,
    inner_shadows: &'a mut LookupMap<NodeId, LookupSet<JsString>>,
    added_shadow_roots: &'a mut Vec<NodeId>,
}

impl<'a> InnerShadowCollector<'a> {
    #[allow(clippy::too_many_arguments)]
    fn scan_function(
        ast: &'a Ast,
        function: NodeId,
        own_name_bits: u64,
        own_all: &'a IndexMap<JsString, usize>,
        in_non_arrow: bool,
        inner_shadows: &'a mut LookupMap<NodeId, LookupSet<JsString>>,
        added_shadow_roots: &'a mut Vec<NodeId>,
    ) -> Option<()> {
        let mut collector = InnerShadowCollector {
            ast,
            own_name_bits,
            own_all,
            in_non_arrow,
            inner_shadows,
            added_shadow_roots,
        };
        let fn_name = function.get_first_child(ast)?;
        if !in_non_arrow {
            Self::check_implicit_name(ast, fn_name)?;
        }
        let args = fn_name.get_next(ast)?;
        if !args.is_param_list(ast) {
            return None;
        }
        collector.declare_lhs(function, args)?;
        if !fn_name.get_string_ref(ast).is_empty()
            && NodeUtil::is_function_expression(ast, function)
        {
            collector.declare_var(function, fn_name)?;
        }
        let body = args.get_next(ast)?;
        collector.walk_statements(body)?;
        Some(())
    }

    #[inline]
    fn check_implicit_name(ast: &Ast, n: NodeId) -> Option<()> {
        if n.is_name(ast) {
            let s = n.get_string_ref(ast);
            if matches!(s.length(), 4 | 5 | 9)
                && matches!(
                    crate::abstract_scope::ImplicitVar::of(s),
                    Some(
                        crate::abstract_scope::ImplicitVar::ARGUMENTS
                            | crate::abstract_scope::ImplicitVar::SUPER
                            | crate::abstract_scope::ImplicitVar::THIS
                    )
                )
            {
                return None;
            }
        }
        Some(())
    }

    /// Walks ONLY the shallow statement tree of an inner function body to discover block scopes
    /// and declarations that could shadow `own_all`. Expression subtrees are skipped here because
    /// `capture_walk` itself visits every expression node and checks `CLASS` / synthetic blocks /
    /// arrow-function implicit variables in a single pass.
    fn walk_statements(&mut self, n: NodeId) -> Option<()> {
        let ast = self.ast;
        match n.get_token(ast) {
            Token::FUNCTION => return Some(()),
            Token::CLASS => return None,
            _ => {}
        }
        if Collector::traversal_creates_block_scope(ast, n)? {
            if NodeUtil::is_function_block(ast, n) {
                self.scan_vars(n, Some(n), Some(n), n)?;
            } else {
                self.scan_vars(n, None, Some(n), n)?;
            }
        }
        if NodeUtil::is_shallow_statement_tree(ast, Some(n)) {
            let mut child = n.get_first_child(ast);
            while let Some(c) = child {
                self.walk_statements(c)?;
                child = c.get_next(ast);
            }
        }
        Some(())
    }

    fn declare_lhs(&mut self, scope_root: NodeId, n: NodeId) -> Option<()> {
        let ast = self.ast;
        if n.has_one_child(ast) && n.get_first_child(ast)?.is_name(ast) {
            return self.declare_var(scope_root, n.get_first_child(ast)?);
        }
        if n.is_param_list(ast) {
            let mut all_plain = true;
            let mut c = n.get_first_child(ast);
            while let Some(ch) = c {
                if !ch.is_name(ast) {
                    all_plain = false;
                    break;
                }
                c = ch.get_next(ast);
            }
            if all_plain {
                let mut c = n.get_first_child(ast);
                while let Some(ch) = c {
                    self.declare_var(scope_root, ch)?;
                    c = ch.get_next(ast);
                }
                return Some(());
            }
        }
        let mut lhs_nodes = Vec::new();
        NodeUtil::visit_lhs_nodes_in_node_readonly(ast, n, &mut |lhs| lhs_nodes.push(lhs));
        for lhs in lhs_nodes {
            self.declare_var(scope_root, lhs)?;
        }
        Some(())
    }

    fn scan_vars(
        &mut self,
        n: NodeId,
        hoist_root: Option<NodeId>,
        block_root: Option<NodeId>,
        root: NodeId,
    ) -> Option<()> {
        let ast = self.ast;
        match n.get_token(ast) {
            Token::RETURN
            | Token::THROW
            | Token::BREAK
            | Token::CONTINUE
            | Token::EMPTY
            | Token::DEBUGGER => return Some(()),
            Token::EXPR_RESULT => {
                return if n.get_parent(ast)?.is_script(ast) {
                    None
                } else {
                    Some(())
                };
            }
            Token::VAR => {
                if let Some(hoist_root) = hoist_root {
                    self.declare_lhs(hoist_root, n)?;
                }
                return Some(());
            }
            Token::LET | Token::CONST => {
                if let Some(block_root) = block_root {
                    self.declare_lhs(block_root, n)?;
                }
                return Some(());
            }
            Token::IMPORT | Token::EXPORT | Token::SCRIPT | Token::MODULE_BODY | Token::CLASS => {
                return None;
            }
            Token::FUNCTION => {
                if NodeUtil::is_function_expression(ast, n) || block_root.is_none() {
                    return Some(());
                }
                let fn_name_node = n.get_first_child(ast)?;
                if fn_name_node.get_string_ref(ast).is_empty() {
                    return Some(());
                }
                return self.declare_var(block_root?, fn_name_node);
            }
            Token::CATCH => {
                if !n.has_two_children(ast) {
                    return None;
                }
                if let Some(block_root) = block_root {
                    self.declare_lhs(block_root, n)?;
                }
                let block = n.get_second_child(ast)?;
                return self.scan_vars(block, hoist_root, block_root, root);
            }
            _ => {}
        }
        let is_block_start = block_root.is_some() && n == root;
        let entering_new_block = !is_block_start && NodeUtil::creates_block_scope(ast, n);
        if entering_new_block && hoist_root.is_none() {
            return Some(());
        }
        if NodeUtil::is_shallow_statement_tree(ast, Some(n)) {
            let mut child = n.get_first_child(ast);
            while let Some(current) = child {
                let next = current.get_next(ast);
                if entering_new_block {
                    self.scan_vars(current, hoist_root, None, root)?;
                } else {
                    self.scan_vars(current, hoist_root, block_root, root)?;
                }
                child = next;
            }
        }
        Some(())
    }

    fn declare_var(&mut self, scope_root: NodeId, n: NodeId) -> Option<()> {
        let ast = self.ast;
        if !n.is_name(ast) {
            return None;
        }
        let name_ref = n.get_string_ref(ast);
        if name_ref == VarId::ARGUMENTS {
            return if self.in_non_arrow { Some(()) } else { None };
        }
        if (self.own_name_bits & name_bit(name_ref)) != 0 && self.own_all.contains_key(name_ref) {
            match self.inner_shadows.get_mut(&scope_root) {
                Some(set) => {
                    if !set.contains(name_ref) {
                        set.insert(name_ref.clone());
                    }
                }
                None => {
                    let mut set = LookupSet::default();
                    set.insert(name_ref.clone());
                    self.inner_shadows.insert(scope_root, set);
                    self.added_shadow_roots.push(scope_root);
                }
            }
        }
        Some(())
    }
}

/// The scopes `get_all_vars_declared_in_function` enters for one function, and their variables.
struct Collector<'a> {
    ast: &'a Ast,
    /// Rust-only (performance divergence): a scope's declarations are complete before the
    /// next scope is entered. Build the final declaration order and name index directly,
    /// avoiding a temporary ordered map for each scope and a second round of insertions.
    vars: FunctionVars,
    /// The index of the function block scope.
    function_block: Option<usize>,
    /// Active stack of own scope indices (into `scopes`) during `walk`. Inline storage avoids
    /// per-function heap allocations for typical nesting depths.
    scope_stack_inline: [usize; 16],
    scope_depth: usize,
    scope_stack_spill: Vec<usize>,
    /// Direct nested `FUNCTION` nodes discovered during `walk`, with `(fn_node, pool_start, pool_len)`
    /// referencing their enclosing own scope stack snapshot in `nested_scope_pool`.
    nested_fns: Vec<(NodeId, u32, u32)>,
    nested_scope_pool: Vec<usize>,
}

impl<'a> Collector<'a> {
    /// The scopes of `function`, or `None` when this collector leaves it to the scopes: when the
    /// function (not counting the functions in it) holds a CLASS, a synthetic block, or declares
    /// `arguments` (plain reads of `arguments`/`exports`/`this`/`super` in expressions never
    /// affect `get_all_vars_declared_in_function` or `compute_escaped` inside the function's own
    /// CFG, while nested arrow functions still check implicit names during `capture_walk`).
    fn scan_function(ast: &'a Ast, function: NodeId) -> Option<Self> {
        let mut collector = Collector {
            ast,
            vars: FunctionVars::default(),
            function_block: None,
            scope_stack_inline: [0; 16],
            scope_depth: 0,
            scope_stack_spill: Vec::new(),
            nested_fns: Vec::new(),
            nested_scope_pool: Vec::new(),
        };
        let fn_name = function.get_first_child(ast)?;
        let params = fn_name.get_next(ast)?;
        let body = params.get_next(ast)?;
        collector.enter_function_scope(function, fn_name, params)?;
        collector.walk(body)?;
        Some(collector)
    }

    #[inline]
    fn push_scope_idx(&mut self, scope: usize) {
        if self.scope_depth < self.scope_stack_inline.len() {
            self.scope_stack_inline[self.scope_depth] = scope;
        } else {
            self.scope_stack_spill.push(scope);
        }
        self.scope_depth += 1;
    }

    #[inline]
    fn pop_scope_idx(&mut self) {
        self.scope_depth -= 1;
        if self.scope_depth >= self.scope_stack_inline.len() {
            self.scope_stack_spill.pop();
        }
    }

    #[inline]
    fn snapshot_scope_stack(&mut self) -> (u32, u32) {
        let start = self.nested_scope_pool.len() as u32;
        let inline_len = self.scope_depth.min(self.scope_stack_inline.len());
        self.nested_scope_pool
            .extend_from_slice(&self.scope_stack_inline[..inline_len]);
        if !self.scope_stack_spill.is_empty() {
            self.nested_scope_pool
                .extend_from_slice(&self.scope_stack_spill);
        }
        (start, self.scope_depth as u32)
    }

    fn new_scope(&mut self, root: NodeId) -> usize {
        self.vars.scopes.push(root);
        self.vars.scope_var_counts.push(0);
        self.vars.scopes.len() - 1
    }

    // port: SyntacticScopeCreator.ScopeScanner#populate (FUNCTION)
    fn enter_function_scope(
        &mut self,
        function: NodeId,
        fn_name: NodeId,
        args: NodeId,
    ) -> Option<()> {
        let ast = self.ast;
        let scope = self.new_scope(function);
        self.push_scope_idx(scope);
        if !args.is_param_list(ast) {
            return None;
        }
        // Rust-only (performance divergence): leaf parameters can be declared directly; defaults
        // and patterns only need `walk(args)` if they may contain a nested function or class.
        let plain = args
            .children(ast)
            .all(|p| p.is_name(ast) && !p.has_children(ast));
        if plain {
            for param in args.children(ast) {
                self.declare_var(scope, param)?;
            }
        } else {
            self.declare_lhs(scope, args)?;
        }
        if !fn_name.get_string_ref(ast).is_empty()
            && NodeUtil::is_function_expression(ast, function)
        {
            self.declare_var(scope, fn_name)?;
        }
        if !plain && args.subtree_tokens(ast).may_have_function_or_class() {
            self.walk(args)?;
        }
        Some(())
    }

    // port: NodeTraversal#createsBlockScope
    /// `None` for a synthetic block (left to the scopes); no CLASS is below the function.
    fn traversal_creates_block_scope(ast: &Ast, n: NodeId) -> Option<bool> {
        Some(match n.get_token(ast) {
            Token::BLOCK => {
                if n.is_synthetic_block(ast) {
                    return None;
                }
                n.get_parent(ast)
                    .is_some_and(|p| !NodeUtil::is_switch_case(ast, p) && !p.is_catch(ast))
            }
            Token::FOR
            | Token::FOR_IN
            | Token::FOR_OF
            | Token::FOR_AWAIT_OF
            | Token::SWITCH_BODY => true,
            _ => false,
        })
    }

    /// The traversal below the function scope (it does not enter the functions below): every
    /// scope it enters, in order (a pre-order walk; with no FUNCTION entered and no CLASS, all
    /// scope roots are statements and the traversal visits the children of each node in order).
    fn walk(&mut self, mut n: NodeId) -> Option<()> {
        let ast = self.ast;
        // Rust-only (performance divergence): non-statement subtrees cannot contain block scopes,
        // so any expression/statement-without-blocks that lacks nested FUNCTION/CLASS nodes skips
        // descending entirely in one `subtree_tokens` bit test.
        'descend: loop {
            let token = n.get_token(ast);
            match token {
                Token::NUMBER
                | Token::STRINGLIT
                | Token::THIS
                | Token::TRUE
                | Token::FALSE
                | Token::NULL
                | Token::EMPTY
                | Token::REGEXP
                | Token::TEMPLATELIT_STRING
                | Token::BIGINT
                | Token::BREAK
                | Token::CONTINUE
                | Token::DEBUGGER => return Some(()),
                Token::FUNCTION => {
                    self.vars.has_nested_function = true;
                    let (start, len) = self.snapshot_scope_stack();
                    self.nested_fns.push((n, start, len));
                    return Some(());
                }
                Token::CLASS => return None,
                Token::BLOCK
                | Token::FOR
                | Token::FOR_IN
                | Token::FOR_OF
                | Token::FOR_AWAIT_OF
                | Token::SWITCH_BODY => {
                    if Self::traversal_creates_block_scope(ast, n)? {
                        let scope = self.enter_block_scope(n)?;
                        self.push_scope_idx(scope);
                        let mut child = n.get_first_child(ast);
                        while let Some(c) = child {
                            self.walk(c)?;
                            child = c.get_next(ast);
                        }
                        self.pop_scope_idx();
                        return Some(());
                    }
                }
                Token::IF
                | Token::WHILE
                | Token::DO
                | Token::SWITCH
                | Token::CASE
                | Token::DEFAULT_CASE
                | Token::TRY
                | Token::CATCH
                | Token::LABEL
                | Token::WITH => {}
                Token::GETPROP | Token::OPTCHAIN_GETPROP => {
                    if !n.subtree_tokens(ast).may_have_function_or_class() {
                        return Some(());
                    }
                    let Some(receiver) = n.get_first_child(ast) else {
                        return Some(());
                    };
                    n = receiver;
                    continue;
                }
                _ => {
                    if !n.subtree_tokens(ast).may_have_function_or_class() {
                        return Some(());
                    }
                }
            }
            let mut child = n.get_first_child(ast);
            while let Some(c) = child {
                child = c.get_next(ast);
                if child.is_none() {
                    n = c;
                    continue 'descend;
                }
                self.walk(c)?;
            }
            return Some(());
        }
    }

    // port: SyntacticScopeCreator.ScopeScanner#populate (BLOCK, FOR, FOR_OF, FOR_AWAIT_OF, FOR_IN,
    // SWITCH_BODY)
    fn enter_block_scope(&mut self, root: NodeId) -> Option<usize> {
        let ast = self.ast;
        let scope = self.new_scope(root);
        if NodeUtil::is_function_block(ast, root) {
            self.function_block = Some(scope);
            self.scan_vars(root, Some(scope), Some(scope), root)?;
        } else {
            self.scan_vars(root, None, Some(scope), root)?;
        }
        Some(scope)
    }

    // port: SyntacticScopeCreator.ScopeScanner#declareLHS
    fn declare_lhs(&mut self, s: usize, n: NodeId) -> Option<()> {
        let ast = self.ast;
        if n.has_one_child(ast) && n.get_first_child(ast)?.is_name(ast) {
            return self.declare_var(s, n.get_first_child(ast)?);
        }
        let mut lhs_nodes = Vec::new();
        NodeUtil::visit_lhs_nodes_in_node_readonly(ast, n, &mut |lhs| lhs_nodes.push(lhs));
        for lhs in lhs_nodes {
            self.declare_var(s, lhs)?;
        }
        Some(())
    }

    // port: SyntacticScopeCreator.ScopeScanner#scanVars
    /// `block_root` is the root of `block_scope` (when that is set).
    fn scan_vars(
        &mut self,
        n: NodeId,
        hoist_scope: Option<usize>,
        block_scope: Option<usize>,
        block_root: NodeId,
    ) -> Option<()> {
        let ast = self.ast;
        match n.get_token(ast) {
            Token::RETURN
            | Token::THROW
            | Token::BREAK
            | Token::CONTINUE
            | Token::EMPTY
            | Token::DEBUGGER => return Some(()),
            // The goog.provide and goog.module cases need a SCRIPT parent.
            Token::EXPR_RESULT => {
                return if n.get_parent(ast)?.is_script(ast) {
                    None
                } else {
                    Some(())
                };
            }
            Token::VAR => {
                if let Some(hoist_scope) = hoist_scope {
                    self.declare_lhs(hoist_scope, n)?;
                }
                return Some(());
            }
            Token::LET | Token::CONST => {
                if let Some(block_scope) = block_scope {
                    self.declare_lhs(block_scope, n)?;
                }
                return Some(());
            }
            // Never in a function body.
            Token::IMPORT | Token::EXPORT | Token::SCRIPT | Token::MODULE_BODY => return None,
            Token::FUNCTION => {
                if NodeUtil::is_function_expression(ast, n) || block_scope.is_none() {
                    return Some(());
                }
                let fn_name_node = n.get_first_child(ast)?;
                if fn_name_node.get_string_ref(ast).is_empty() {
                    return Some(());
                }
                return self.declare_var(block_scope?, fn_name_node);
            }
            // No CLASS is below the function.
            Token::CLASS => return None,
            Token::CATCH => {
                if !n.has_two_children(ast) {
                    return None;
                }
                if let Some(block_scope) = block_scope {
                    self.declare_lhs(block_scope, n)?;
                }
                let block = n.get_second_child(ast)?;
                return self.scan_vars(block, hoist_scope, block_scope, block_root);
            }
            _ => {}
        }
        self.scan_vars_of_children(n, hoist_scope, block_scope, block_root)
    }

    // port: SyntacticScopeCreator.ScopeScanner#scanVars (the children)
    fn scan_vars_of_children(
        &mut self,
        n: NodeId,
        hoist_scope: Option<usize>,
        block_scope: Option<usize>,
        block_root: NodeId,
    ) -> Option<()> {
        let ast = self.ast;
        let toks = n.subtree_tokens(ast);
        if !toks.may_have_declaration() && !toks.may_have_function_or_class() {
            return Some(());
        }
        let is_block_start = block_scope.is_some() && n == block_root;
        let entering_new_block = !is_block_start && NodeUtil::creates_block_scope(ast, n);
        if entering_new_block && hoist_scope.is_none() {
            return Some(());
        }
        if NodeUtil::is_shallow_statement_tree(ast, Some(n)) {
            let mut child = n.get_first_child(ast);
            while let Some(current) = child {
                let next = current.get_next(ast);
                if entering_new_block {
                    self.scan_vars(current, hoist_scope, None, block_root)?;
                } else {
                    self.scan_vars(current, hoist_scope, block_scope, block_root)?;
                }
                child = next;
            }
        }
        Some(())
    }

    // port: SyntacticScopeCreator.ScopeScanner#declareVar
    fn declare_var(&mut self, s: usize, n: NodeId) -> Option<()> {
        let ast = self.ast;
        if !n.is_name(ast) {
            return None;
        }
        let name_ref = n.get_string_ref(ast);
        if name_ref == VarId::ARGUMENTS {
            return None;
        }
        debug_assert_eq!(s + 1, self.vars.scopes.len());
        let index = self.vars.ordered.len();
        if let Some(existing_idx_ref) = self.vars.all.get_mut(name_ref) {
            let existing = &self.vars.ordered[*existing_idx_ref];
            // port: SyntacticScopeCreator.ScopeScanner#isShadowingAllowed
            // The latest declaration is in this scope for a redeclaration. The function
            // body is populated immediately after the parameters, which it cannot shadow.
            if existing.scope == s
                || (Some(s) == self.function_block && existing.scope == 0 && existing.is_param())
            {
                return Some(());
            }
            let declaration_type = Self::declaration_type(ast, n)?;
            // NodeUtil.getAllVarsDeclaredInFunction keeps the first key's position on shadowing.
            *existing_idx_ref = index;
            self.vars.scope_var_counts[s] += 1;
            self.vars.ordered.push(FunctionVar {
                name: name_ref.clone(),
                name_node: n,
                scope: s,
                declaration_type,
            });
            return Some(());
        }
        let declaration_type = Self::declaration_type(ast, n)?;
        let owned = name_ref.clone();
        self.vars.all.insert(owned.clone(), index);
        self.vars.scope_var_counts[s] += 1;
        self.vars.ordered.push(FunctionVar {
            name: owned,
            name_node: n,
            scope: s,
            declaration_type,
        });
        Some(())
    }

    // port: AbstractVar#declarationType
    fn declaration_type(ast: &Ast, name_node: NodeId) -> Option<Token> {
        let mut current = Some(name_node);
        while let Some(n) = current {
            let token = n.get_token(ast);
            if matches!(
                token,
                Token::VAR
                    | Token::LET
                    | Token::CONST
                    | Token::FUNCTION
                    | Token::CLASS
                    | Token::CATCH
                    | Token::IMPORT
                    | Token::PARAM_LIST
            ) {
                return Some(token);
            }
            current = n.get_parent(ast);
        }
        None
    }
}

/// Rust-only (performance divergence): minimum source character length before splitting a giant
/// top-level IIFE into per-statement work units.
pub(crate) const IIFE_SPLIT_MIN_CHARS: usize = 16_000;
/// Rust-only (performance divergence): maximum nested IIFE recursion depth when splitting.
pub(crate) const IIFE_SPLIT_MAX_DEPTH: u8 = 3;

/// Rust-only (performance divergence): returns whether a top-level statement should be split
/// inside `UnitCache`. Splitting helps when one or a few giant bundle wrappers dominate the
/// program (e.g. single-IIFE bundles), while avoiding blowing up `UnitCache` into tens of
/// thousands of tiny entries on multi-script inputs that already have thousands of statements.
#[inline]
pub(crate) fn should_split_cached_iife(
    stmt_chars: usize,
    raw_unit_count: usize,
    total_chars: usize,
) -> bool {
    stmt_chars >= 64_000 && (raw_unit_count < 2048 || stmt_chars.saturating_mul(8) >= total_chars)
}

/// Rust-only (performance divergence): partitions `len` items into contiguous `(start, end)`
/// runs bounded by both `max_items` and `max_chars`, then orders those runs largest-first (LPT)
/// by total character volume so giant statements/IIFEs start on separate threads at `t = 0`
/// instead of bunching into one straggler chunk. Returns `(run_index, start, end)` in LPT order.
pub(crate) fn lpt_char_runs(
    len: usize,
    max_items: usize,
    max_chars: usize,
    item_chars: impl Fn(usize) -> usize,
) -> Vec<(usize, usize, usize)> {
    if len == 0 {
        return Vec::new();
    }
    let max_items = max_items.max(1);
    let max_chars = max_chars.max(1);
    let mut runs: Vec<(usize, usize, usize, usize)> = Vec::new();
    let mut start = 0usize;
    let mut acc_chars = 0usize;
    for idx in 0..len {
        let c = item_chars(idx);
        if idx > start && (idx - start >= max_items || acc_chars + c > max_chars) {
            let run_idx = runs.len();
            runs.push((run_idx, start, idx, acc_chars));
            start = idx;
            acc_chars = 0;
        }
        acc_chars += c;
    }
    if start < len {
        let run_idx = runs.len();
        runs.push((run_idx, start, len, acc_chars));
    }
    runs.sort_unstable_by_key(|a| std::cmp::Reverse(a.3));
    runs.into_iter().map(|(r, s, e, _)| (r, s, e)).collect()
}

/// Rust-only (performance divergence): returns item indices `0..len` ordered largest-first (LPT)
/// by `item_chars` so worker threads start on the largest functions immediately instead of
/// hitting a single giant IIFE straggler near the end of the array.
pub(crate) fn lpt_indices(len: usize, item_chars: impl Fn(usize) -> usize) -> Vec<usize> {
    let mut keyed: Vec<(usize, usize)> = (0..len).map(|i| (i, item_chars(i))).collect();
    keyed.sort_unstable_by_key(|a| std::cmp::Reverse(a.1));
    keyed.into_iter().map(|(i, _)| i).collect()
}

/// Rust-only (performance divergence): unwraps common top-level IIFE statement patterns
/// (`(function(){})()`, `!function(){}()`, `var x = (function(){})()`, `x = (function(){})()`,
/// `(function(){}).call(...)`) into `(call_node, optional_assign_lhs)` without skipping any
/// sibling expressions.
pub(crate) fn unwrap_iife_call(ast: &Ast, stmt: NodeId) -> Option<(NodeId, Option<NodeId>)> {
    let expr = match stmt.get_token(ast) {
        Token::EXPR_RESULT => stmt.get_first_child(ast)?,
        Token::VAR | Token::LET | Token::CONST => {
            let name = stmt.get_first_child(ast)?;
            if name.get_next(ast).is_some() || !name.is_name(ast) {
                return None;
            }
            name.get_first_child(ast)?
        }
        _ => return None,
    };
    let mut cur = expr;
    let mut assign_lhs = None;
    for _ in 0..3 {
        match cur.get_token(ast) {
            Token::NOT | Token::VOID | Token::POS | Token::NEG | Token::BITNOT => {
                cur = cur.get_first_child(ast)?;
            }
            Token::ASSIGN => {
                if assign_lhs.is_some() {
                    return None;
                }
                assign_lhs = cur.get_first_child(ast);
                cur = cur.get_last_child(ast)?;
            }
            Token::CALL => return Some((cur, assign_lhs)),
            _ => return None,
        }
    }
    cur.is_call(ast).then_some((cur, assign_lhs))
}

/// Rust-only (performance divergence): extracts the `FUNCTION` node from an IIFE callee
/// (`(function(){})()` or `(function(){}).call/apply(...)`).
pub(crate) fn callee_iife_function(ast: &Ast, callee: NodeId) -> Option<NodeId> {
    if callee.is_function(ast) {
        Some(callee)
    } else if callee.is_get_prop(ast) {
        let prop = callee.get_string_ref(ast);
        if prop == "call" || prop == "apply" {
            callee.get_first_child(ast).filter(|r| r.is_function(ast))
        } else {
            None
        }
    } else {
        None
    }
}

/// Rust-only (performance divergence): returns `Some(body)` if `f` is a large `FUNCTION` whose
/// `BLOCK` body has at least 4 top-level statements.
pub(crate) fn splittable_iife_body(ast: &Ast, f: NodeId) -> Option<NodeId> {
    if (f.get_length(ast).max(0) as usize) < IIFE_SPLIT_MIN_CHARS {
        return None;
    }
    let body = f.get_last_child(ast).filter(|b| b.is_block(ast))?;
    body.get_first_child(ast)
        .and_then(|c| c.get_next(ast))
        .and_then(|c| c.get_next(ast))
        .and_then(|c| c.get_next(ast))?;
    Some(body)
}

#[cfg(test)]
mod tests {
    use super::FunctionVars;
    use crate::{
        Compiler,
        compiler_options::CompilerOptions,
        node_util::NodeUtil,
        syntactic_scope_creator::{SyntacticScopeCreator, ensure_ancestor_scope},
    };
    use closure_rhino::{fast_hash::IndexMap, input_id::InputId, node::NodeId};
    use std::sync::Arc;

    /// Checks `FunctionVars::collect` against the scopes for every function of `src` that it
    /// handles, and returns how many it handled and how many there are.
    fn check(src: &str) -> (usize, usize) {
        let mut compiler = Compiler::new();
        compiler.init_options(CompilerOptions::new());
        let script = compiler.parse_test_code(src);
        script.set_input_id(&mut compiler, Some(Arc::new(InputId::new("test"))));
        assert!(compiler.get_errors().is_empty(), "{src}");
        let mut functions = Vec::new();
        let mut stack = vec![script];
        while let Some(n) = stack.pop() {
            if n.is_function(&compiler) {
                functions.push(n);
            }
            let mut children: Vec<NodeId> = n.children(&compiler).collect();
            children.reverse();
            stack.extend(children);
        }
        let mut handled = 0;
        let mut scope_creator = SyntacticScopeCreator::new();
        let mut memo = IndexMap::default();
        for &function in &functions {
            let Some(vars) = FunctionVars::collect(&compiler.ast, function) else {
                continue;
            };
            handled += 1;
            let scope = ensure_ancestor_scope(
                &mut compiler,
                &mut scope_creator,
                &mut memo,
                script,
                function,
            );
            let all_vars = NodeUtil::get_all_vars_declared_in_function(
                &mut compiler,
                &mut scope_creator,
                scope,
            );
            let counts = NodeUtil::get_function_body(&compiler, function)
                .is_block(&compiler)
                .then(|| {
                    let body = NodeUtil::get_function_body(&compiler, function);
                    let block = scope_creator.create_scope(&mut compiler, body, Some(scope));
                    (
                        scope.get_var_count(&compiler),
                        block.get_var_count(&compiler),
                    )
                });
            let mut escaped = closure_rhino::fast_hash::IndexSet::default();
            crate::data_flow_analysis::compute_escaped(
                &mut compiler,
                scope,
                &mut escaped,
                &mut scope_creator,
                all_vars.get_all_variables(),
            );
            vars.verify(&compiler, &all_vars, counts, &escaped);
        }
        (handled, functions.len())
    }

    #[test]
    fn matches_the_scopes() {
        let cases = [
            "function f(a, b) { var c = a; let d = b; const e = c + d; return e; }",
            "function f(a) { var a; return a; }",
            "function f(a = 0) { if (p) { var a; var b; } var b; return a + b; }",
            "function f(a) { { let a; { let a; (() => a)(); } } { let a; } return a; }",
            "function f(a = 1, {b, c: [d, ...e]} = {}, ...g) { var b2 = a + b + d; return g; }",
            "var x = function g(a) { var g; return a; };",
            "function f() { if (x) { let a = 1; var b = a; function h() {} } else { const c = 2; } }",
            "function f() { for (let i = 0; i < 3; i++) { let j = i; } for (var k in o) {} \
             for (const v of w) { var u = v; } }",
            "function f(p) { switch (p) { case 1: let a = 1; var b = a; break; default: const c = 3; } }",
            "function f() { try { var a = 1; let b = 2; } catch ({message: m, stack}) { let c = m; \
             var d = stack; } finally { let e = 3; } }",
            "function f() { try { g(); } catch (e) { var e; } }",
            "function f() { try { g(); } catch { let x = 1; } }",
            "function f() { label: { let a = 1; break label; } do { let b; } while (c); \
             while (d) { var e; let f2; } }",
            "function f(a) { var b = 1; return function(c) { return a + b + c; }; }",
            "function f(a) { var b = 1; var c = 2; function g() { var b = 3; return b; } \
             return () => c + g(); }",
            "function f() { for (let i = 0; i < 3; i++) { setTimeout(() => i); } let j; \
             { let k; (function() { k = j; })(); } }",
            "function f(a) { return (b = a) => b + a; }",
            "function f() { var x = 1; if (y) { function x() {} } return x; }",
            "function f(a) { { let a = 1; } var b = function c() { return c; }; }",
            "function f() { let a = 1; { let b = a; { let c = b; (() => a + b + c)(); } } }",
            "function f() { var a; var a = 1; let [b, c] = [1, 2]; const {d, e: {f: g}} = h; }",
            "const f = (a, b) => a + b;",
            "function f() { var _private = 1; var $super = 2; return _private + $super; }",
            "function f(x) { x = x + 1; var y = x, z = y; return function() { return z; }; }",
            "function f(x) { var y = x; return function() { return arguments.length + y; }; }",
            "function f(x) { var y = x; return function(exports) { return exports + y; }; }",
            "function f(x) { var y = x; return function() { return () => arguments[0] + y; }; }",
            "function f(x) { var y = x; return function(a = y) { var y = 2; return a + y + arguments.length; }; }",
            "function f() { return arguments.length; }",
            "function f(x) { var y = x + arguments.length; return y; }",
            "function f(exports) { return exports; }",
        ];
        for src in cases {
            let (handled, total) = check(src);
            assert!(
                handled > 0,
                "no function handled in {src} ({total} functions)"
            );
        }
    }

    #[test]
    fn coalesce_shortcut_respects_bindings_and_the_variable_limit() {
        fn screen(src: &str) -> Option<super::CollectedVars> {
            let mut compiler = Compiler::new();
            compiler.init_options(CompilerOptions::new());
            let script = compiler.parse_test_code(src);
            assert!(compiler.get_errors().is_empty(), "{src}");
            compiler.cached_subtree_size(script);
            let mut function = script.get_first_child(&compiler).unwrap();
            if function.is_expr_result(&compiler) {
                function = function.get_first_child(&compiler).unwrap();
            }
            FunctionVars::collect_for_coalesce(&compiler, function)
        }
        use super::CollectedVars::{NoMerge, TooManyVars, Vars};
        for src in [
            "function f(x,y) {return x+y;}",
            "function f(x) {function g() {} return g(x);}",
        ] {
            assert!(matches!(screen(src), Some(NoMerge)), "{src}");
        }
        for src in [
            "(function inner(x) {return inner(x);});",
            "function f(x) {try {g(x);} catch (err) {g(err);} }",
            "function f(x) {let {a,b} = x; return a+b;}",
            "function f(x) {function g() {} var y = x; return g(y);}",
            "function f(x) {if (x) {var y = x;} return y;}",
        ] {
            assert!(matches!(screen(src), Some(Vars(_))), "{src}");
        }
        let params = (0..super::MAX_VARIABLES_TO_ANALYZE)
            .map(|i| format!("v{i}"))
            .collect::<Vec<_>>();
        let function = |p: &[String]| format!("function f({}) {{ return v0; }}", p.join(","));
        assert!(matches!(
            screen(&function(&params[..params.len() - 1])),
            Some(NoMerge)
        ));
        assert!(matches!(screen(&function(&params)), Some(TooManyVars)));
    }

    #[test]
    fn leaves_some_functions_to_the_scopes() {
        for src in [
            "function f(arguments) { return arguments; }",
            "function f() { class C {} return C; }",
        ] {
            assert_eq!(check(src).0, 0, "{src}");
        }
        // Outer function leaves arrow-captured `arguments` to scopes; inner arrow is handled.
        assert_eq!(check("function f() { return () => arguments[0]; }"), (1, 2));
    }
}
