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

//! Rust-only (performance divergence): clean leaf functions found without a traversal, from the
//! `Ast` alone, for InlineVariables in `Mode::ALL`.
//!
//! A function whose subtree is unchanged since a traversal found it clean is skipped
//! (`clean_subtree`), but the first run of the pass, and every run for the functions changed since
//! the last one, traverse each function on the compiler thread. Most of those traversals find the
//! function clean: none of its variables is inlined and no initial value names a variable. For a
//! leaf function (no function below it) with plain parameters and a body whose references have
//! sites (`FunctionBodySites`, so no class, catch clause, destructuring, default value or nested
//! `let`/`const` in it), `screen` decides that from the references of each variable alone, in the
//! order of the sites, and makes the free references the traversal's frame would note. Such a
//! function is then kept as if a traversal had found it clean, where the traversal reaches it
//! (`try_skip_clean_subtree`), and skipped.
//!
//! What a scope exit of InlineVariables decides about a variable of the function reads only the
//! variable's references and the subtree around them, apart from the checks that can only refuse
//! (an exported or extern variable, `@noinline`, a weak reference, a parameter changed through
//! `arguments`), from the alias lookup of an initial value that is a name, and from the side
//! effects that `canMoveModerately` asks for. The screen refuses a function in which a variable
//! may get past the refusals of `StandardVarExpert#analyze` and `#analyzeWithInitialValue`
//! towards an inlining (an immutable value of a constant, a variable read once whose value may
//! move to the read or never read, never assigned, or initialized with an immutable value or with
//! the `this` of the function, and an initial value that is a name) and keeps the others: those
//! refuse every variable whatever the refusals above, so the scope exits change nothing and look
//! up no variable outside the function. A name as initial value is let pass when the variable is
//! assigned twice, which rules out that it is inlined as an alias, and names a variable that is
//! declared for the whole function. Whether a value may move is asked only with an `AstAnalyzer`
//! that needs no types (`InliningBehavior::may_move_to_read`); the function is then kept as one
//! that depends on the side-effect flags in it, as a traversal keeps it. A parameter is refused at
//! once (`param_name`).
//!
//! The free references are those of the spellings that no scope of the function declares (a
//! parameter, or a `var`, `let` or `const` of the body or of a block in it, the only declarations
//! such a function holds), in the order of the sites, each with its basic block below the
//! function's block and the body's block. Whether a variable outside the function declares each
//! of them is known where the function is reached, from the scope around it: those that resolve
//! are the free references the traversal would note, the others its absent names (as
//! `try_skip_clean_subtree` checks again before it skips). Names that may be implicit variables
//! (`exports`, `super`, `this`, and `arguments` in an arrow function) are left to the traversal.

use super::clean_subtree::{BASE, CacheOf, CleanSubtreeCache, FREE_SITE_LVALUE_BIT, FreeSites};
use super::function_body::{FunctionBodySites, FunctionReferenceCache, SiteKind};
use super::tree_screen::Screened;
use crate::abstract_compiler::AbstractCompiler;
use crate::abstract_scope::ImplicitVar;
use crate::ast_analyzer::AstAnalyzer;
use crate::inline_variables::InliningBehavior;
use crate::node_util::NodeUtil;
use crate::reference::Reference;
use crate::scope::ScopeId;
use crate::syntactic_scope_cache::SyntacticScopeCache;
use crate::var::VarId;
use closure_rhino::js_string::JsString;
use closure_rhino::node::{Ast, NodeId};
use closure_rhino::token::Token;
use std::sync::Arc;

/// Which scope exits a leaf screen answers for (`Behavior::leaf_screen`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum LeafScreen {
    /// No leaf function is screened.
    None,
    /// Those of InlineVariables in `Mode::ALL` or `Mode::LOCALS_ONLY`: every variable of the
    /// function must be refused.
    InlineVariables,
    /// Those of InlineVariables in `Mode::CONSTANTS_ONLY`: every constant variable must be
    /// refused (non-constants are always refused immediately without alias lookups).
    InlineVariablesConstantsOnly,
    /// Scope exits that do nothing (CrossChunkReferenceCollector): every leaf with sites is clean.
    FreeReferencesOnly,
}

/// Rust-only (performance divergence): constant-var flag predicate read by `leaf_screen`.
#[inline]
pub(super) fn is_decl_constant(ast: &Ast, declaration: NodeId) -> bool {
    declaration.is_declared_constant_var(ast)
        || declaration.is_inferred_constant_var(ast)
        || declaration.get_boolean_prop(ast, NodeId::IS_CONSTANT_NAME)
}

pub(super) fn seeds_enabled() -> bool {
    *SEEDS
}

/// Whether `fn_node` may be screened: a function with plain parameters, no name of its own scope
/// (a function expression's name) and a body that is a block. The caller checks that no function
/// lies below it.
pub(super) fn may_screen(ast: &Ast, fn_node: NodeId) -> bool {
    let Some(name) = fn_node.get_first_child(ast) else {
        return false;
    };
    let Some(params) = name.get_next(ast) else {
        return false;
    };
    let Some(body) = params.get_next(ast) else {
        return false;
    };
    if !body.is_block(ast) || !params.is_param_list(ast) {
        return false;
    }
    if !name.get_string_ref(ast).is_empty() && !NodeUtil::is_function_declaration(ast, fn_node) {
        return false;
    }
    let mut param = params.get_first_child(ast);
    while let Some(p) = param {
        if param_name(ast, p).is_none_or(|n| n.string_payload(ast).is_none_or(|s| s.is_empty())) {
            return false;
        }
        param = p.get_next(ast);
    }
    true
}

/// The NAME of a parameter that is a name, a rest parameter or has a default value in which
/// there is no name and no function: then the parameter list holds no other reference, and
/// InlineVariables refuses the parameter whatever its references (a NAME below a PARAM_LIST, a
/// DEFAULT_VALUE or an ITER_REST is no declaration `isValidDeclaration` accepts and has no value).
pub(super) fn param_name(ast: &Ast, param: NodeId) -> Option<NodeId> {
    fn has_no_name(ast: &Ast, n: NodeId) -> bool {
        if matches!(
            n.get_token(ast),
            Token::NAME | Token::FUNCTION | Token::CLASS | Token::IMPORT_STAR
        ) {
            return false;
        }
        let mut child = n.get_first_child(ast);
        while let Some(c) = child {
            if !has_no_name(ast, c) {
                return false;
            }
            child = c.get_next(ast);
        }
        true
    }
    let name = match param.get_token(ast) {
        Token::NAME => param,
        Token::ITER_REST => param.get_first_child(ast)?,
        Token::DEFAULT_VALUE => {
            let name = param.get_first_child(ast)?;
            if !has_no_name(ast, name.get_next(ast)?) {
                return None;
            }
            name
        }
        _ => return None,
    };
    (name.is_name(ast) && !name.has_children(ast)).then_some(name)
}

/// In the block of a reference: it is in a function nested in the one being screened.
pub(super) const NESTED: u32 = 1 << 31;

/// What a screen reads besides the function.
#[derive(Clone, Copy)]
pub(super) struct ScreenEnv<'a> {
    pub(super) kind: LeafScreen,
    /// Whether every declared name is unique.
    pub(super) normalized: bool,
    /// `InliningBehavior::ast_analyzer_without_types`, for a screen that may ask it whether a value
    /// can move; otherwise a variable for which that decides is left to the traversal.
    pub(super) ast_analyzer: Option<&'a AstAnalyzer>,
}

/// What a spelling of a screened body is bound to.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Binding {
    /// A parameter, or the `arguments` of a function that is no arrow function: a variable of
    /// the function's scope that no scope exit inlines.
    Param,
    /// A variable of the body's scope or of a scope in it, with its declaring NAME (the first
    /// declaration).
    Declared(NodeId),
    /// No scope of the function declares it.
    Free,
}

/// Rust-only (performance divergence): reusable per-thread scratch buffers for
/// `leaf_screen::screen`, avoiding per-function `vec![Vec::new(); bindings.len()]` heap traffic.
#[derive(Default)]
struct ScreenScratch {
    slot_to_local: Vec<u32>,
    refs: Vec<Vec<(NodeId, u32)>>,
    blocks: Vec<u32>,
    names: Vec<NodeId>,
    absent: Vec<NodeId>,
    pending: Vec<NodeId>,
    free_blocks: Vec<(NodeId, u32)>,
    free: Vec<(NodeId, u32, u32)>,
}

thread_local! {
    static LEAF_SCRATCH: std::cell::Cell<Option<Box<ScreenScratch>>> =
        const { std::cell::Cell::new(None) };
}

/// The binding of each spelling of the body of the leaf function `fn_node` (see `may_screen`)
/// whose body has the sites `sites`, when the scope exits of InlineVariables in it change nothing
/// and look up no variable (see the module comment); `None` when that is not shown. `normalized`:
/// whether every declared name is unique, so that a spelling declared in a nested scope names one
/// variable. Also returns the `(declaration_node, is_constant)` list for flag-only cache survival,
/// or, with an empty list, that the answer depends on other flags too.
pub(super) type ScreenedDecls = Box<[(NodeId, bool)]>;

fn screen(
    ast: &Ast,
    fn_node: NodeId,
    sites: &FunctionBodySites,
    env: ScreenEnv<'_>,
) -> Option<(Vec<Binding>, ScreenedDecls, bool)> {
    let ScreenEnv {
        kind, normalized, ..
    } = env;
    if sites.has_delegates
        || (sites.declares_in_nested_scopes && (sites.nested_names_escape || !normalized))
    {
        return None;
    }
    let is_arrow = fn_node.is_arrow_function(ast);
    let params = fn_node.get_second_child(ast)?;
    let mut param_inline: [Option<&JsString>; 8] = [None; 8];
    let mut param_len = 0usize;
    let mut param_spill: Vec<&JsString> = Vec::new();
    let mut param = params.get_first_child(ast);
    while let Some(p) = param {
        let spelling = param_name(ast, p)?.get_string_ref(ast);
        if ImplicitVar::of(spelling).is_some() {
            return None;
        }
        if param_spill.is_empty() {
            if param_inline[..param_len].contains(&Some(spelling)) {
                return None;
            }
            if param_len < param_inline.len() {
                param_inline[param_len] = Some(spelling);
                param_len += 1;
            } else {
                param_spill.reserve(16);
                for p in param_inline.into_iter().flatten() {
                    param_spill.push(p);
                }
                param_spill.push(spelling);
            }
        } else {
            if param_spill.contains(&spelling) {
                return None;
            }
            param_spill.push(spelling);
        }
        param = p.get_next(ast);
    }

    let mut bindings = Vec::with_capacity(sites.first_names.len());
    for &first in &sites.first_names {
        let spelling = first.get_string_ref(ast);
        let is_param = if param_spill.is_empty() {
            param_len > 0 && param_inline[..param_len].contains(&Some(spelling))
        } else {
            param_spill.contains(&spelling)
        };
        bindings.push(if is_param {
            Binding::Param
        } else if let Some(implicit) = ImplicitVar::of(spelling) {
            // A plain function makes its own `arguments`, which a reference names without
            // looking outside; others may name a variable made on demand elsewhere.
            if implicit != ImplicitVar::ARGUMENTS || is_arrow {
                return None;
            }
            Binding::Param
        } else {
            Binding::Free
        });
    }
    // The declarations, in the order of the sites (the order `ScopeScanner` declares them in, as
    // no statement of such a body declares inside another). A `let` or `const` of a nested scope
    // is the only variable of its spelling in a normalized tree.
    let mut declared_count = 0usize;
    for site in &sites.sites {
        if let SiteKind::Reference(name, slot) = site.decode()
            && bindings[slot as usize] == Binding::Free
            && matches!(
                name.get_parent(ast)?.get_token(ast),
                Token::VAR | Token::LET | Token::CONST
            )
        {
            bindings[slot as usize] = Binding::Declared(name);
            declared_count += 1;
        }
    }

    if declared_count == 0 || matches!(kind, LeafScreen::FreeReferencesOnly | LeafScreen::None) {
        return Some((bindings, Box::new([]), false));
    }

    let mut scratch = LEAF_SCRATCH.take().unwrap_or_default();
    scratch.slot_to_local.clear();
    scratch.slot_to_local.resize(bindings.len(), u32::MAX);
    let mut screened_decls = Vec::with_capacity(declared_count);
    for (slot, &binding) in bindings.iter().enumerate() {
        if let Binding::Declared(decl) = binding {
            scratch.slot_to_local[slot] = screened_decls.len() as u32;
            screened_decls.push((decl, is_decl_constant(ast, decl)));
        }
    }
    // A constants-only pass refuses every non-constant immediately. Keep
    // the flag checks, but skip gathering references when no local is constant.
    if kind == LeafScreen::InlineVariablesConstantsOnly
        && !screened_decls.iter().any(|&(_, is_const)| is_const)
    {
        LEAF_SCRATCH.set(Some(scratch));
        return Some((bindings, screened_decls.into_boxed_slice(), false));
    }
    if scratch.refs.len() < declared_count {
        scratch.refs.resize_with(declared_count, Vec::new);
    }
    for v in &mut scratch.refs[..declared_count] {
        v.clear();
    }
    scratch.blocks.clear();
    scratch.blocks.push(0);

    // The references of each declared variable with their basic blocks (by entry into a block,
    // the body's being 0).
    let mut entered_blocks = 0u32;
    let mut ok = true;
    for site in &sites.sites {
        match site.decode() {
            SiteKind::Reference(name, slot) => {
                let local_idx = scratch.slot_to_local[slot as usize];
                if local_idx != u32::MAX {
                    scratch.refs[local_idx as usize]
                        .push((name, *scratch.blocks.last().expect("the body's block")));
                }
            }
            SiteKind::EnterBlock(_) => {
                entered_blocks += 1;
                scratch.blocks.push(entered_blocks);
            }
            SiteKind::ExitBlock(_) => {
                scratch.blocks.pop();
            }
            SiteKind::EnterEmptyScope(_, _)
            | SiteKind::ExitEmptyScope
            | SiteKind::EnterScope(_)
            | SiteKind::ExitScope => {}
            SiteKind::Delegate(_) => {
                ok = false;
                break;
            }
        }
    }

    let mut flag_sensitive = false;
    if ok {
        ok = screened_decls
            .iter()
            .zip(&scratch.refs)
            .all(|(&(_, is_const), refs)| {
                is_refused_in(ast, env, is_const, refs, &mut flag_sensitive)
            });
    }

    if scratch.refs.len() > 64 {
        scratch.refs.truncate(64);
    }
    LEAF_SCRATCH.set(Some(scratch));

    if !ok {
        return None;
    }
    if flag_sensitive {
        screened_decls = Vec::new();
    }
    Some((bindings, screened_decls.into_boxed_slice(), flag_sensitive))
}

/// The free references the frame of the screened leaf function `fn_node` notes (`clean_subtree`):
/// the references of the free spellings that resolve around the function (`resolves`, by
/// spelling, or all free spellings when `resolves` is absent), in the order of the sites,
/// each with its block in the kept block structure (the
/// function's, the body's, then the blocks the sites enter), and the first NAME of each free
/// spelling that resolves to nothing.
fn free_sites(
    ast: &Ast,
    fn_node: NodeId,
    sites: &FunctionBodySites,
    bindings: &[Binding],
    resolves: Option<&[bool]>,
) -> Option<FreeSites> {
    let body = fn_node.get_last_child(ast)?;
    // Rust-only (performance divergence): reuse thread-local scratch buffers so 50K+ leaf
    // functions do not heap-allocate intermediate Vecs before boxing exact slices.
    let mut scratch = LEAF_SCRATCH.take().unwrap_or_default();
    scratch.names.clear();
    scratch.absent.clear();
    // u32::MAX marks a slot without a resolved free name. Small bodies need
    // no temporary heap allocation for this table.
    let mut local = [u32::MAX; 16];
    let mut spill;
    let remap = if bindings.len() <= local.len() {
        &mut local[..bindings.len()]
    } else {
        spill = vec![u32::MAX; bindings.len()];
        &mut spill[..]
    };
    let mut failed = false;
    for (slot, (&name, &binding)) in sites.first_names.iter().zip(bindings).enumerate() {
        if binding != Binding::Free {
            continue;
        }
        if resolves.is_some_and(|resolved| !resolved[slot]) {
            scratch.absent.push(name);
            continue;
        }
        let Ok(index) = u32::try_from(scratch.names.len()) else {
            failed = true;
            break;
        };
        if index & FREE_SITE_LVALUE_BIT != 0 {
            failed = true;
            break;
        }
        remap[slot] = index;
        scratch.names.push(name);
    }
    if failed {
        LEAF_SCRATCH.set(Some(scratch));
        return None;
    }
    if scratch.names.is_empty() {
        let out = FreeSites {
            absent_names: scratch.absent.as_slice().into(),
            ..Default::default()
        };
        LEAF_SCRATCH.set(Some(scratch));
        return Some(out);
    }
    // The function and body now have at least one free reference. Add each
    // nested block at its first retained reference. The pending stack holds
    // only the innermost blocks that do not yet have one.
    scratch.pending.clear();
    scratch.free_blocks.clear();
    scratch.free_blocks.push((fn_node, BASE));
    scratch.free_blocks.push((body, 0));
    scratch.free.clear();
    let mut parent = 1u32;
    let mut lvalue_slot_mask = 0u64;
    for site in &sites.sites {
        match site.decode() {
            SiteKind::Reference(name, slot) => {
                let index = remap[slot as usize];
                if index == u32::MAX {
                    continue;
                }
                if !scratch.pending.is_empty() {
                    for &root in &scratch.pending {
                        let Ok(i) = u32::try_from(scratch.free_blocks.len()) else {
                            failed = true;
                            break;
                        };
                        scratch.free_blocks.push((root, parent));
                        parent = i;
                    }
                    if failed {
                        break;
                    }
                    scratch.pending.clear();
                }
                let packed_index = if Reference::is_lvalue_node(ast, name) {
                    lvalue_slot_mask |= 1u64 << (index as usize).min(63);
                    index | FREE_SITE_LVALUE_BIT
                } else {
                    index
                };
                scratch.free.push((name, packed_index, parent));
            }
            SiteKind::EnterBlock(n) => scratch.pending.push(n),
            SiteKind::ExitBlock(_) => {
                if scratch.pending.pop().is_none() {
                    parent = scratch.free_blocks[parent as usize].1;
                }
            }
            SiteKind::EnterEmptyScope(_, _)
            | SiteKind::ExitEmptyScope
            | SiteKind::EnterScope(_)
            | SiteKind::ExitScope => {}
            SiteKind::Delegate(_) => {
                failed = true;
                break;
            }
        }
    }
    let out = (!failed).then(|| FreeSites {
        first_names: scratch.names.as_slice().into(),
        blocks: scratch.free_blocks.as_slice().into(),
        sites: scratch.free.as_slice().into(),
        absent_names: scratch.absent.as_slice().into(),
        lvalue_slot_mask,
    });
    LEAF_SCRATCH.set(Some(scratch));
    out
}

/// Rust-only (performance divergence): whether `StandardVarExpert#analyze` in
/// `Mode::CONSTANTS_ONLY` refuses `declaration` without inlining or alias lookup.
fn is_refused_constants_only(ast: &Ast, is_constant: bool, refs: &[(NodeId, u32)]) -> Option<bool> {
    if !is_constant {
        return Some(true);
    }
    let node = |i: usize| refs[i].0;
    let initialization = (0..refs.len()).find(|&i| {
        Reference::is_initializing_declaration_node(ast, node(i))
            || is_initializing_assignment_at(ast, refs, i)
    });
    let init_value = initialization.and_then(|i| NodeUtil::get_r_value_of_l_value(ast, node(i)));
    Some(!init_value.is_some_and(|v| NodeUtil::is_immutable_value(ast, v)))
}

/// Whether `StandardVarExpert#analyze` refuses the variable declared at `declaration` whose
/// references, in the order the collector adds them and each with its basic block, are `refs`,
/// whatever becomes of the variable it is an alias of (`None` for a shape the analysis would reject
/// with an exception, left to the traversal). `is_local`: whether a name in the function is a
/// variable of its body's scope or a parameter, so visible from every scope in the function (the
/// analysis looks an alias up in the scope of the variable, not where the value is); `flag_sensitive` is set when the side effects of what lies between the value
/// and its read decide.
fn is_refused(
    ast: &Ast,
    ast_analyzer: Option<&AstAnalyzer>,
    is_constant: bool,
    refs: &[(NodeId, u32)],
    flag_sensitive: &mut bool,
) -> Option<bool> {
    let node = |i: usize| refs[i].0;
    let initialization = if is_constant {
        (0..refs.len()).find(|&i| {
            Reference::is_initializing_declaration_node(ast, node(i))
                || is_initializing_assignment_at(ast, refs, i)
        })
    } else if Reference::is_initializing_declaration_node(ast, node(0)) {
        Some(0)
    } else if is_initializing_assignment_at(ast, refs, 1) {
        // The references of a function body share its input.
        Some(1)
    } else {
        None
    };
    let init_value = initialization.and_then(|i| NodeUtil::get_r_value_of_l_value(ast, node(i)));
    if let Some(value) = init_value {
        if is_constant && NodeUtil::is_immutable_value(ast, value) {
            return Some(false);
        }
        // An alias that is assigned twice can never be inlined and is never safe to inline
        // aliases of, so `StandardVarExpert::analyze` returns `NoInlineSelfOrAliases` immediately
        // without looking up `value` (even when `value` is declared outside the function).
        if value.is_name(ast) && !is_assigned_twice(ast, refs) {
            return Some(false);
        }
    }
    // `analyzeWithInitialValue`.
    if refs.len() > 1
        && let Some(never_assigned) = all_references_are_valid(ast, refs, initialization)?
    {
        let (Some(initialization), Some(value)) = (initialization, init_value) else {
            return Some(false);
        };
        if never_assigned || NodeUtil::is_immutable_value(ast, value) {
            return Some(false);
        }
        // A reference in a nested function has another hoist scope than the declaration
        // (`ReferenceCollection#isThisRebound`).
        if value.is_this(ast) && !refs.iter().any(|&(_, block)| block & NESTED != 0) {
            return Some(false);
        }
        let first_read = if initialization == 0 { 1 } else { 2 };
        match refs.len() - first_read {
            0 => return Some(false),
            // `canInline` refuses before it asks for scopes or side effects: the value is read
            // more than once, the references are in other basic blocks, or a property read
            // would become the target of a call.
            1 => {
                let (init, init_block) = refs[initialization];
                let (read, read_block) = refs[first_read];
                let refused = (initialization != 0
                    && !init
                        .get_grandparent(ast)
                        .is_some_and(|g| g.is_expr_result(ast)))
                    || refs[0].1 != init_block
                    || refs[0].1 != read_block
                    || (value.is_get_prop(ast)
                        && read.get_parent(ast).is_some_and(|p| {
                            p.is_call(ast) && p.get_first_child(ast) == Some(read)
                        }));
                if !refused {
                    if value.is_function(ast) {
                        return Some(false);
                    }
                    let ast_analyzer = ast_analyzer?;
                    *flag_sensitive = true;
                    if InliningBehavior::may_move_to_read(ast, ast_analyzer, value, init, read) {
                        return Some(false);
                    }
                }
            }
            _ => {}
        }
    }
    Some(true)
}

/// Whether `ReferenceCollection#getOneAndOnlyAssignment` finds more than one assignment.
fn is_assigned_twice(ast: &Ast, refs: &[(NodeId, u32)]) -> bool {
    refs.iter()
        .filter(|&&(r, _)| {
            Reference::is_lvalue_node(ast, r) || Reference::is_initializing_declaration_node(ast, r)
        })
        .nth(1)
        .is_some()
}

/// `ReferenceCollection#isInitializingAssignmentAt` over the NAMEs of the references.
fn is_initializing_assignment_at(ast: &Ast, refs: &[(NodeId, u32)], index: usize) -> bool {
    if index < refs.len() && index > 0 {
        let maybe_decl = refs[index - 1].0.get_parent(ast);
        if maybe_decl.is_some_and(|p| p.is_var(ast) || p.is_let(ast)) {
            let maybe_init = refs[index].0;
            return maybe_init
                .get_parent(ast)
                .is_some_and(|p| p.is_assign(ast) && p.get_first_child(ast) == Some(maybe_init));
        }
    }
    false
}

/// `StandardVarExpert#allReferencesAreValid` over the NAMEs of the references.
/// Returns `None` for a shape Java rejects with an exception, `Some(None)` if references are
/// invalid, or `Some(Some(never_assigned))` if valid.
fn all_references_are_valid(
    ast: &Ast,
    refs: &[(NodeId, u32)],
    initialization: Option<usize>,
) -> Option<Option<bool>> {
    let node = |i: usize| refs[i].0;
    let declaration = node(0);
    let parent = declaration.get_parent(ast)?;
    let has_valid_declaration = (NodeUtil::is_name_declaration(ast, Some(parent))
        && !NodeUtil::is_loop_structure(ast, parent.get_parent(ast)?))
        || NodeUtil::is_function_declaration(ast, parent);
    if !has_valid_declaration {
        // Still validate Java's check_state on a non-declaration initialization.
        if let Some(i) = initialization
            && !Reference::is_declaration_node(ast, node(i))
        {
            let p = node(i).get_parent(ast)?;
            if !p.is_assign(ast) || p.get_first_child(ast) != Some(node(i)) {
                return None;
            }
        }
        return Some(None);
    }
    let has_valid_initialization = match initialization {
        None => false,
        Some(i) if Reference::is_declaration_node(ast, node(i)) => {
            NodeUtil::is_function_declaration(ast, node(i).get_parent(ast)?)
                || node(i).has_children(ast)
        }
        Some(i) => {
            let parent = node(i).get_parent(ast)?;
            // Java checks this state.
            if !parent.is_assign(ast) || parent.get_first_child(ast) != Some(node(i)) {
                return None;
            }
            true
        }
    };
    let never_assigned = if has_valid_initialization {
        false
    } else {
        refs.iter().all(|&(r, _)| {
            !Reference::is_lvalue_node(ast, r)
                && !Reference::is_initializing_declaration_node(ast, r)
        })
    };
    if has_valid_initialization || never_assigned {
        let valid = refs.iter().enumerate().all(|(i, &(r, _))| {
            i == 0
                || Some(i) == initialization
                || (!Reference::is_declaration_node(ast, r) && !Reference::is_lvalue_node(ast, r))
        });
        return Some(valid.then_some(never_assigned));
    }
    Some(None)
}

/// `CLOSURE_RS_CLEAN_SEEDS=off`: no leaf function is screened (`screen_and_keep`); the kept clean
/// functions then come from traversals alone.
static SEEDS: std::sync::LazyLock<bool> =
    std::sync::LazyLock::new(|| std::env::var("CLOSURE_RS_CLEAN_SEEDS").as_deref() != Ok("off"));

/// `screen` for a leaf function: its free references, with every free spelling taken to resolve,
/// and its declared variables with their constant-var flags.
pub(super) fn screen_leaf(
    ast: &Ast,
    fn_node: NodeId,
    sites: &FunctionBodySites,
    env: ScreenEnv<'_>,
) -> Option<(FreeSites, ScreenedDecls, bool)> {
    let (bindings, screened_decls, flag_sensitive) = screen(ast, fn_node, sites, env)?;
    Some((
        free_sites(ast, fn_node, sites, &bindings, None)?,
        screened_decls,
        flag_sensitive,
    ))
}

/// Whether a scope exit of the pass `kind` stands for refuses a variable with these references
/// (see `is_refused`).
pub(super) fn is_refused_in(
    ast: &Ast,
    env: ScreenEnv<'_>,
    is_constant: bool,
    refs: &[(NodeId, u32)],
    flag_sensitive: &mut bool,
) -> bool {
    let refused = match env.kind {
        LeafScreen::InlineVariables => {
            is_refused(ast, env.ast_analyzer, is_constant, refs, flag_sensitive)
        }
        LeafScreen::InlineVariablesConstantsOnly => {
            is_refused_constants_only(ast, is_constant, refs)
        }
        LeafScreen::FreeReferencesOnly | LeafScreen::None => Some(true),
    };
    refused == Some(true)
}

/// Rust-only (performance divergence): keeps the function `fn_node`, which was screened before the
/// traversal, once the traversal reaches it with `enclosing` the scope around it, if it is
/// unchanged. Returns the stored `Arc<FreeSites>` and fills `resolved_vars` with the resolved
/// `VarId` of each entry in `FreeSites::first_names`, so that the caller need not look them up.
pub(super) fn keep_prescreened(
    compiler: &mut AbstractCompiler,
    cache: CacheOf,
    fn_node: NodeId,
    enclosing: ScopeId,
    screened: Screened,
    skip_stamp_check: bool,
    resolved_vars: &mut Vec<VarId>,
) -> Option<(Arc<FreeSites>, u8)> {
    if !skip_stamp_check
        && SyntacticScopeCache::deep_function_stamp(compiler, fn_node) != screened.stamp
    {
        return None;
    }
    debug_assert_eq!(
        SyntacticScopeCache::deep_function_stamp(compiler, fn_node),
        screened.stamp
    );
    resolved_vars.clear();
    let free = if screened.free.first_names.is_empty() && screened.free.absent_names.is_empty() {
        screened.free
    } else {
        let mut absent: Vec<bool> = Vec::new();
        for (slot, &name) in screened.free.first_names.iter().enumerate() {
            match enclosing.get_var_of_node(compiler, name) {
                Some(var) => {
                    resolved_vars.push(var);
                    if !absent.is_empty() {
                        absent.push(false);
                    }
                }
                None => {
                    absent.resize(slot, false);
                    absent.push(true);
                }
            }
        }
        for &name in &screened.free.absent_names {
            if enclosing.get_var_of_node(compiler, name).is_some() {
                return None;
            }
        }
        if absent.is_empty() {
            screened.free
        } else {
            screened.free.without(&absent)
        }
    };
    debug_assert_eq!(resolved_vars.len(), free.first_names.len());
    let screened_kind = CleanSubtreeCache::screened_kind(screened.flag_sensitive, &screened.decls);
    Some((
        CleanSubtreeCache::keep_screened_with_stamp(
            compiler,
            cache,
            fn_node,
            screened.stamp,
            free,
            screened.decls,
            screened_kind,
            screened.jump_free,
        ),
        screened_kind,
    ))
}

/// Screens `fn_node`, which the traversal is about to enter with `enclosing` the scope around it
/// and does not keep as clean and unchanged in `cache`, and keeps it as clean when the screen finds
/// it so (see the module comment). Returns the stored `Arc<FreeSites>` and fills `resolved_vars`
/// with the resolved `VarId`s of `FreeSites::first_names`.
pub(super) fn screen_and_keep(
    compiler: &mut AbstractCompiler,
    cache: CacheOf,
    fn_node: NodeId,
    enclosing: ScopeId,
    kind: LeafScreen,
    resolved_vars: &mut Vec<VarId>,
) -> Option<(Arc<FreeSites>, u8)> {
    if !*SEEDS {
        return None;
    }
    if !may_screen(compiler, fn_node) {
        CleanSubtreeCache::keep_screened_negative_non_leaf(compiler, cache, fn_node);
        return None;
    }
    resolved_vars.clear();
    let body = fn_node.get_last_child(compiler).expect("function body");
    let (free, screened_decls) = if body.has_children(compiler) {
        // The traversal of the body asks for the same sites.
        let Some(sites) = FunctionReferenceCache::sites(compiler, body) else {
            CleanSubtreeCache::keep_screened_negative_non_leaf(compiler, cache, fn_node);
            return None;
        };
        let env = ScreenEnv {
            kind,
            normalized: compiler.get_life_cycle_stage().is_normalized(),
            ast_analyzer: None,
        };
        // Without an analyzer no answer depends on the flags it reads.
        let Some((bindings, screened_decls, false)) = screen(compiler, fn_node, &sites, env) else {
            CleanSubtreeCache::keep_screened_negative(compiler, cache, fn_node);
            return None;
        };
        let mut resolves = Vec::with_capacity(bindings.len());
        for (&binding, &name) in bindings.iter().zip(&sites.first_names) {
            if binding == Binding::Free {
                if let Some(var) = enclosing.get_var_of_node(compiler, name) {
                    resolved_vars.push(var);
                    resolves.push(true);
                } else {
                    resolves.push(false);
                }
            } else {
                resolves.push(false);
            }
        }
        let free = free_sites(compiler, fn_node, &sites, &bindings, Some(&resolves))?;
        debug_assert_eq!(resolved_vars.len(), free.first_names.len());
        (free, screened_decls)
    } else {
        (FreeSites::default(), Vec::new().into_boxed_slice())
    };
    let screened_kind = if screened_decls.is_empty() { 1 } else { 2 };
    Some((
        CleanSubtreeCache::keep_screened(compiler, cache, fn_node, free, screened_decls),
        screened_kind,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{compiler_options::CompilerOptions, source_file::SourceFile};

    const FREE_REFERENCES: ScreenEnv<'_> = ScreenEnv {
        kind: LeafScreen::FreeReferencesOnly,
        normalized: true,
        ast_analyzer: None,
    };

    fn parse_function(source: &str) -> (AbstractCompiler, NodeId, Arc<FunctionBodySites>) {
        let mut compiler = AbstractCompiler::new();
        let file = SourceFile::from_code("input.js", source);
        compiler.init(&[], &[Arc::new(file)], CompilerOptions::new());
        compiler.parse_inputs();
        let script = compiler.get_script_node("input.js").unwrap();
        let function = script.get_first_child(&compiler).unwrap();
        let body = function.get_last_child(&compiler).unwrap();
        let sites = FunctionReferenceCache::sites(&mut compiler, body).unwrap();
        (compiler, function, sites)
    }

    #[test]
    fn retain_free_names_in_reference_order_and_drop_empty_branches() {
        let (compiler, function, sites) = parse_function(
            "function f(p) {
                var local = known;
                if (p) {
                    ghost();
                    outer++;
                    if (cond) { outer += known; }
                } else { missing(); }
                outer();
                known();
            }",
        );
        let (bindings, ..) = screen(&compiler, function, &sites, FREE_REFERENCES).unwrap();
        let spellings = |nodes: &[NodeId]| {
            nodes
                .iter()
                .map(|n| n.get_string_ref(&compiler).to_string_lossy())
                .collect::<Vec<_>>()
        };
        let all = free_sites(&compiler, function, &sites, &bindings, None).unwrap();
        assert_eq!(
            spellings(&all.first_names),
            ["known", "ghost", "outer", "cond", "missing"]
        );
        assert!(all.absent_names.is_empty());
        assert_eq!(all.blocks.len(), 5);
        let resolves: Vec<_> = sites
            .first_names
            .iter()
            .map(|n| {
                let name = n.get_string_ref(&compiler);
                name == "known" || name == "outer"
            })
            .collect();
        let partial = free_sites(&compiler, function, &sites, &bindings, Some(&resolves)).unwrap();
        assert_eq!(spellings(&partial.first_names), ["known", "outer"]);
        assert_eq!(
            spellings(&partial.absent_names),
            ["ghost", "cond", "missing"]
        );
        assert_eq!(partial.blocks.len(), 4);
        assert_eq!(partial.lvalue_slot_mask, 2);
        // Taking the names that resolve to nothing out of all is the same.
        let absent: Vec<_> = all
            .first_names
            .iter()
            .map(|n| !partial.first_names.contains(n))
            .collect();
        assert_eq!(all.without(&absent), partial);
        let references = partial
            .sites
            .iter()
            .map(|&(_, slot, block)| (slot, block))
            .collect::<Vec<_>>();
        let write = 1 | FREE_SITE_LVALUE_BIT;
        assert_eq!(
            references,
            [(0, 1), (write, 2), (write, 3), (0, 3), (1, 1), (0, 1)]
        );

        let none = vec![false; bindings.len()];
        let empty = free_sites(&compiler, function, &sites, &bindings, Some(&none)).unwrap();
        assert_eq!(empty.absent_names, all.first_names);
        assert!(empty.blocks.is_empty());
        assert_eq!(all.without(&vec![true; all.first_names.len()]), empty);
        assert!(empty.sites.is_empty());
    }

    #[test]
    fn remap_many_names_before_packing_lvalues() {
        let names = (0..70)
            .map(|i| format!("v{i}"))
            .collect::<Vec<_>>()
            .join(",");
        let (compiler, function, sites) =
            parse_function(&format!("function f() {{ use({names}); v62++; v69++; }}"));
        let (bindings, ..) = screen(&compiler, function, &sites, FREE_REFERENCES).unwrap();
        let mut resolves = vec![true; bindings.len()];
        resolves[0] = false;
        let free = free_sites(&compiler, function, &sites, &bindings, Some(&resolves)).unwrap();
        assert_eq!(*free.absent_names, sites.first_names[..1]);
        assert_eq!(*free.first_names, sites.first_names[1..]);
        assert_eq!(free.lvalue_slot_mask, (1 << 62) | (1 << 63));
        assert_eq!(free.sites[70].1, FREE_SITE_LVALUE_BIT | 62);
        assert_eq!(free.sites[71].1, FREE_SITE_LVALUE_BIT | 69);
        let all = free_sites(&compiler, function, &sites, &bindings, None).unwrap();
        let mut absent = vec![false; bindings.len()];
        absent[0] = true;
        assert_eq!(all.without(&absent), free);
    }
}
