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
//   src/com/google/javascript/jscomp/FunctionArgumentInjector.java.

//! Port of `com.google.javascript.jscomp.FunctionArgumentInjector`.
//!
//! A nifty set of functions to deal with the issues of replacing function parameters with a set
//! of call argument expressions.
use crate::{
    abstract_compiler::AbstractCompiler, ast_analyzer::AstAnalyzer,
    coding_convention::CodingConvention, node_util::NodeUtil,
};
use closure_rhino::fast_hash::{IndexMap, IndexSet, LookupMap, LookupSet};
use closure_rhino::{
    check_argument, check_not_null, check_state,
    ir::IR,
    js_string::JsString,
    node::{Ast, NodeId, TokenSet},
    token::Token,
};
use std::sync::LazyLock;

// A string to use to represent "this".  Anything that is not a valid
// identifier can be used, so we use "this".
pub const THIS_MARKER: &str = "this";

pub const REST_MARKER: &str = "rest param";

/// Rust-only (performance divergence): cached `JsString` for `THIS_MARKER` to avoid repeated
/// conversions during argument injection and temp analysis.
static THIS_MARKER_JS: LazyLock<JsString> = LazyLock::new(|| JsString::from(THIS_MARKER));

/// Local syntax facts used to decide how a candidate function can be inlined.
#[derive(Default)]
pub(crate) struct FunctionBodyFacts {
    pub(crate) modified_parameters: IndexSet<JsString>,
    pub(crate) references_receiver: bool,
    pub(crate) has_inner_closures: bool,
}

pub struct FunctionArgumentInjector {
    ast_analyzer: AstAnalyzer,
}

/// Java: `static final Node THIS_MARKER_NODE = IR.name(THIS_MARKER);`
///
/// Java shares one detached NAME node across compilations; nodes live in a compilation's arena
/// here, so each use creates the same detached `NAME this` node in the arena it is paired with.
/// The node is only ever used as the (never attached, never cloned) paramNode of the
/// THIS_MARKER entry.
pub fn this_marker_node(ast: &mut Ast) -> NodeId {
    IR::name(ast, THIS_MARKER)
}

impl FunctionArgumentInjector {
    // port: FunctionArgumentInjector#FunctionArgumentInjector
    pub fn new(ast_analyzer: AstAnalyzer) -> Self {
        Self { ast_analyzer }
    }

    /// With the map provided, replace the names with expression trees.
    ///
    /// Returns the root node or its replacement.
    // port: FunctionArgumentInjector#inject(AbstractCompiler,Node,Node,Map)
    pub fn inject(
        &self,
        compiler: &mut AbstractCompiler,
        node: NodeId,
        parent: Option<NodeId>,
        replacements: &mut IndexMap<JsString, NodeId>,
    ) -> NodeId {
        if replacements.is_empty() {
            return node;
        }
        // Rust-only (performance divergence): precompute a 64-bit Bloom mask over non-`this`
        // replacement names so `NAME` lookups skip hashing and `JsString` cloning, and skip the
        // walk entirely when the only replacement is `this -> this`.
        let this_key = &*THIS_MARKER_JS;
        let mut name_mask = 0u64;
        let mut has_name_repls = false;
        for key in replacements.keys() {
            if key != this_key {
                has_name_repls = true;
                name_mask |= 1u64 << (key.hash_bits_u32() & 63);
            }
        }
        if !has_name_repls
            && replacements
                .get(this_key)
                .is_some_and(|tpl| tpl.is_this(compiler))
        {
            return node;
        }
        self.inject_with_replace_this(
            compiler,
            node,
            parent,
            replacements,
            name_mask,
            has_name_repls,
            true,
        )
    }

    // port: FunctionArgumentInjector#inject(AbstractCompiler,Node,Node,Map,boolean)
    #[allow(clippy::too_many_arguments)]
    fn inject_with_replace_this(
        &self,
        compiler: &mut AbstractCompiler,
        node: NodeId,
        parent: Option<NodeId>,
        replacements: &mut IndexMap<JsString, NodeId>,
        name_mask: u64,
        has_name_repls: bool,
        mut replace_this: bool,
    ) -> NodeId {
        let token = node.get_token(compiler);
        if token == Token::NAME {
            if has_name_repls {
                let s = node.get_string_ref(compiler);
                let replacement_template = if (name_mask & (1u64 << (s.hash_bits_u32() & 63))) != 0
                {
                    replacements.get(s).copied()
                } else {
                    None
                };
                if let Some(replacement_template) = replacement_template {
                    // This should not be replacing declared names.
                    let parent = parent.unwrap();
                    check_state!(
                        !(parent.is_function(compiler)
                            || parent.is_var(compiler)
                            || parent.is_catch(compiler)),
                        "%s",
                        parent.to_string(compiler)
                    );
                    // The name may need to be replaced more than once,
                    // so we need to clone the node.
                    let replacement = replacement_template.clone_tree(compiler);
                    node.replace_with(compiler, replacement);
                    return replacement;
                }
            }
        } else if replace_this && token == Token::THIS {
            let this_key = &*THIS_MARKER_JS;
            let replacement_template = replacements.get(this_key).copied();
            let replacement_template = check_not_null!(replacement_template);
            if !replacement_template.is_this(compiler) {
                // The name may need to be replaced more than once,
                // so we need to clone the node.
                let replacement = replacement_template.clone_tree(compiler);
                node.replace_with(compiler, replacement);

                // Remove the value.  This isn't required but it ensures that we won't
                // inject side-effects multiple times as it will trigger the null
                // check above if we do.
                if compiler
                    .get_ast_analyzer()
                    .may_have_side_effects(compiler, replacement_template)
                {
                    replacements.shift_remove(this_key);
                }

                return replacement;
            }
        } else if (token == Token::FUNCTION && !node.is_arrow_function(compiler))
            || token == Token::MEMBER_FIELD_DEF
            || NodeUtil::is_class_static_block(compiler, node)
        {
            // Once we enter another non-arrow function, class field initializer, or static block,
            // the "this" value changes. Don't try to replace it within an inner scope.
            replace_this = false;
        }

        if token == Token::COMPUTED_FIELD_DEF {
            let key = node.get_first_child(compiler);
            if let Some(key) = key {
                let key = self.inject_with_replace_this(
                    compiler,
                    key,
                    Some(node),
                    replacements,
                    name_mask,
                    has_name_repls,
                    replace_this,
                );
                let value = key.get_next(compiler);
                if let Some(value) = value {
                    self.inject_with_replace_this(
                        compiler,
                        value,
                        Some(node),
                        replacements,
                        name_mask,
                        has_name_repls,
                        /* replaceThis= */ false,
                    );
                }
            }
            return node;
        }

        let mut c = node.get_first_child(compiler);
        while let Some(current) = c {
            // We have to reassign c in case it was replaced, because the removed c's
            // getNext() would no longer be correct.
            let current = self.inject_with_replace_this(
                compiler,
                current,
                Some(node),
                replacements,
                name_mask,
                has_name_repls,
                replace_this,
            );
            c = current.get_next(compiler);
        }

        node
    }

    /// Rust-only: inserts into the parameter map while preserving Guava's `ImmutableMap.Builder`
    /// duplicate-key panic text without an intermediate `Vec`.
    #[inline]
    fn put_param_arg(
        ast: &Ast,
        map: &mut IndexMap<JsString, ParamArgPair>,
        key: JsString,
        value: ParamArgPair,
    ) {
        if let Some(existing) = map.get(&key) {
            panic!(
                "Multiple entries with same key: {}={} and {}={}",
                key,
                value.to_string(ast),
                key,
                existing.to_string(ast)
            );
        }
        map.insert(key, value);
    }

    /// Get a mapping for function parameter names to call arguments.
    // port: FunctionArgumentInjector#getFunctionCallParameterMap
    pub fn get_function_call_parameter_map(
        &self,
        ast: &mut Ast,
        fn_node: NodeId,
        call_node: NodeId,
        safe_name_id_supplier: &(dyn Fn() -> String + Send + Sync),
    ) -> IndexMap<JsString, ParamArgPair> {
        // Create an parameterName -> expression map
        let mut arg_map: IndexMap<JsString, ParamArgPair> =
            IndexMap::with_capacity_and_hasher(4, Default::default());
        let this_key = THIS_MARKER_JS.clone();

        // CALL NODE: [ NAME, ARG1, ARG2, ... ]
        let mut c_arg = call_node.get_second_child(ast);
        if c_arg.is_some() && NodeUtil::is_function_object_call(ast, call_node) {
            if !fn_node.is_arrow_function(ast) {
                let marker = this_marker_node(ast);
                Self::put_param_arg(
                    ast,
                    &mut arg_map,
                    this_key,
                    ParamArgPair::new(marker, c_arg.unwrap()),
                );
            } else {
                let marker = this_marker_node(ast);
                let this_node = IR::this_node(ast);
                Self::put_param_arg(
                    ast,
                    &mut arg_map,
                    this_key,
                    ParamArgPair::new(marker, this_node),
                );
            }
            c_arg = c_arg.unwrap().get_next(ast);
        } else {
            // 'apply' isn't supported yet.
            check_state!(
                !NodeUtil::is_function_object_apply(ast, call_node),
                "%s",
                call_node.to_string(ast)
            );
            let marker = this_marker_node(ast);
            let undefined = NodeUtil::new_undefined_node(ast, Some(call_node));
            Self::put_param_arg(
                ast,
                &mut arg_map,
                this_key,
                ParamArgPair::new(marker, undefined),
            );
        }

        let mut fn_param = NodeUtil::get_function_parameters(ast, fn_node).get_first_child(ast);
        while let Some(param) = fn_param {
            if let Some(arg) = c_arg {
                if param.is_rest(ast) {
                    check_state!(
                        param.get_only_child(ast).is_name(ast),
                        "%s",
                        param.get_only_child(ast).to_string(ast)
                    );
                    let array = IR::arraylit(ast, &[]);
                    array.srcref_tree_if_missing(ast, arg);
                    let mut rest_arg = Some(arg);
                    while let Some(current) = rest_arg {
                        let clone = current.clone_tree(ast);
                        array.add_child_to_back(ast, clone);
                        rest_arg = current.get_next(ast);
                    }
                    let rest_name = param.get_only_child(ast);
                    let rest_key = rest_name.get_string(ast);
                    Self::put_param_arg(
                        ast,
                        &mut arg_map,
                        rest_key,
                        ParamArgPair::new(rest_name, array),
                    );
                    return arg_map;
                } else {
                    check_state!(param.is_name(ast), "%s", param.to_string(ast));
                    let param_key = param.get_string(ast);
                    Self::put_param_arg(
                        ast,
                        &mut arg_map,
                        param_key,
                        ParamArgPair::new(param, arg),
                    );
                }
                c_arg = arg.get_next(ast);
            } else {
                // cArg == null
                if param.is_rest(ast) {
                    check_state!(
                        param.get_only_child(ast).is_name(ast),
                        "%s",
                        param.to_string(ast)
                    );
                    // No arguments for REST parameters
                    let array = IR::arraylit(ast, &[]).srcref(ast, param);
                    let rest_name = param.get_only_child(ast);
                    let rest_key = rest_name.get_string(ast);
                    Self::put_param_arg(
                        ast,
                        &mut arg_map,
                        rest_key,
                        ParamArgPair::new(rest_name, array),
                    );
                } else {
                    check_state!(param.is_name(ast), "%s", param.to_string(ast));
                    let src_location = call_node;
                    let undefined = NodeUtil::new_undefined_node(ast, Some(src_location));
                    let param_key = param.get_string(ast);
                    Self::put_param_arg(
                        ast,
                        &mut arg_map,
                        param_key,
                        ParamArgPair::new(param, undefined),
                    );
                }
            }
            fn_param = param.get_next(ast);
        }

        // Add temp names for arguments that don't have named parameters in the
        // called function.
        while let Some(arg) = c_arg {
            let unique_placeholder =
                Self::get_unique_anonymous_parameter_name(safe_name_id_supplier);
            let name = IR::name(ast, unique_placeholder.as_str());
            Self::put_param_arg(
                ast,
                &mut arg_map,
                JsString::from(unique_placeholder.as_str()),
                ParamArgPair::new(name, arg),
            );
            c_arg = arg.get_next(ast);
        }

        arg_map
    }

    /// Parameter names will be name unique when at a later time.
    // port: FunctionArgumentInjector#getUniqueAnonymousParameterName
    fn get_unique_anonymous_parameter_name(
        safe_name_id_supplier: &(dyn Fn() -> String + Send + Sync),
    ) -> String {
        format!("JSCompiler_inline_anon_param_{}", safe_name_id_supplier())
    }

    /// Retrieve a set of names that can not be safely substituted in place.
    ///
    /// Example: `function(a) { a = 0; }`. Inlining this without taking precautions would cause
    /// the call site value to be modified (bad).
    // port: FunctionArgumentInjector#findModifiedParameters(Node)
    pub fn find_modified_parameters(&self, ast: &Ast, fn_node: NodeId) -> IndexSet<JsString> {
        self.inspect_function::<false>(ast, fn_node)
            .modified_parameters
    }

    pub(crate) fn inspect_function<const FOR_INLINING: bool>(
        &self,
        ast: &Ast,
        fn_node: NodeId,
    ) -> FunctionBodyFacts {
        Self::inspect_function_body::<FOR_INLINING>(ast, fn_node)
    }

    /// `inspect_function`, which reads no injector state (Rust-only: callable from worker
    /// threads, see `InlineFunctions::prefill_function_facts`).
    pub(crate) fn inspect_function_body<const FOR_INLINING: bool>(
        ast: &Ast,
        fn_node: NodeId,
    ) -> FunctionBodyFacts {
        let names = Self::get_function_parameter_set(ast, fn_node);
        let mut facts = FunctionBodyFacts::default();
        if !FOR_INLINING && names.is_empty() {
            return facts;
        }
        Self::inspect_body::<FOR_INLINING>(
            ast,
            fn_node.get_last_child(ast).unwrap(),
            &names,
            false,
            true,
            &mut facts,
        );
        facts
    }

    /// Check for uses of the named value that imply a pass-by-value parameter is expected. This
    /// is used to prevent cases like: `function (x) { x=2; return x; }`
    ///
    /// We don't want "undefined" to be substituted for "x", and get undefined=2
    // port: FunctionArgumentInjector#findModifiedParameters(Node,ImmutableSet,boolean)
    fn inspect_body<const FOR_INLINING: bool>(
        ast: &Ast,
        n: NodeId,
        names: &IndexSet<JsString>,
        in_inner_closure: bool,
        enclosing_receiver: bool,
        facts: &mut FunctionBodyFacts,
    ) {
        // Rust-only (performance divergence): of the nodes with other tokens the walk reads only
        // the tree links. It is in the order of Java's recursion; this function calls itself only
        // where `in_inner_closure` or `enclosing_receiver` changes.
        static INSPECTED: TokenSet = TokenSet::of(&[
            Token::NAME,
            Token::THIS,
            Token::SUPER,
            Token::FUNCTION,
            Token::MEMBER_FIELD_DEF,
            Token::COMPUTED_FIELD_DEF,
        ]);
        n.skim_subtree(ast, &INSPECTED, |n, token| {
            let (key, closure_part, closure_receiver) = match token {
                Token::NAME => {
                    if names.contains(n.get_string_ref(ast))
                        && (in_inner_closure || Self::can_name_value_change(ast, n))
                    {
                        facts.modified_parameters.insert(n.get_string(ast));
                    }
                    return true;
                }
                Token::THIS | Token::SUPER => {
                    facts.references_receiver |= FOR_INLINING && enclosing_receiver;
                    return true;
                }
                // A nested arrow still uses the enclosing receiver. An ordinary function owns its
                // own.
                Token::FUNCTION => (
                    None,
                    n.get_first_child(ast),
                    enclosing_receiver && n.is_arrow_function(ast),
                ),
                _ => {
                    let Some(value) = NodeUtil::non_static_class_field_initializer(ast, n) else {
                        return true;
                    };
                    let key = n.get_first_child(ast).filter(|&key| key != value);
                    (key, Some(value), enclosing_receiver)
                }
            };
            facts.has_inner_closures |= FOR_INLINING;
            if in_inner_closure && closure_receiver == enclosing_receiver {
                return true;
            }
            if let Some(key) = key {
                Self::inspect_body::<FOR_INLINING>(
                    ast,
                    key,
                    names,
                    in_inner_closure,
                    enclosing_receiver,
                    facts,
                );
            }
            let mut child = closure_part;
            while let Some(c) = child {
                Self::inspect_body::<FOR_INLINING>(ast, c, names, true, closure_receiver, facts);
                child = c.get_next(ast);
            }
            false
        });
    }

    /// This is similar to NodeUtil.isLValue except that object properties and array member
    /// modification aren't important ("o" in "o.a = 2" is still "o" after assignment, where in
    /// as "o = x", "o" is now "x").
    ///
    /// This also looks for the redefinition of a name. function (x) {var x;}
    // port: FunctionArgumentInjector#canNameValueChange
    fn can_name_value_change(ast: &Ast, n: NodeId) -> bool {
        if !NodeUtil::is_l_value(ast, n) {
            return false;
        }
        if NodeUtil::is_declaration_l_value(ast, n) {
            let declaring = NodeUtil::get_declaring_parent(ast, n);
            return !declaring.is_const(ast) && !declaring.is_let(ast);
        }
        true
    }

    /// Rust-only (performance divergence): counts references to every parameter name in `arg_map`
    /// in a single `skim_subtree` pass over `block` instead of walking `block` once per parameter.
    fn count_param_references(
        ast: &Ast,
        block: NodeId,
        arg_map: &IndexMap<JsString, ParamArgPair>,
    ) -> Vec<i32> {
        let len = arg_map.len();
        let mut counts = vec![0i32; len];
        if !block.has_children(ast) || len == 0 {
            return counts;
        }
        static NAMES: TokenSet = TokenSet::of(&[Token::NAME]);
        let mut mask = 0u64;
        for key in arg_map.keys() {
            mask |= 1u64 << (key.hash_bits_u32() & 63);
        }
        if len <= 16 {
            let keys: Vec<&JsString> = arg_map.keys().collect();
            block.skim_subtree(ast, &NAMES, |n, _| {
                let s = n.get_string_ref(ast);
                if (mask & (1u64 << (s.hash_bits_u32() & 63))) != 0 {
                    for (idx, &k) in keys.iter().enumerate() {
                        if k == s {
                            counts[idx] += 1;
                            break;
                        }
                    }
                }
                true
            });
        } else {
            let mut idx_map: LookupMap<&JsString, usize> = LookupMap::with_capacity(len);
            for (idx, key) in arg_map.keys().enumerate() {
                idx_map.insert(key, idx);
            }
            block.skim_subtree(ast, &NAMES, |n, _| {
                let s = n.get_string_ref(ast);
                if (mask & (1u64 << (s.hash_bits_u32() & 63))) != 0
                    && let Some(&idx) = idx_map.get(s)
                {
                    counts[idx] += 1;
                }
                true
            });
        }
        counts
    }

    /// Updates the set of parameter names that correspond to arguments from the call site that
    /// require aliases.
    ///
    /// If an argument requires a temp (e.g. it is side-effectful, affects mutable state or due
    /// to other reasons), we need to evaluate it into a temporary at the callsite before
    /// inlining the function block into that callsite. However, that argument's early evaluation
    /// could also change the values of previous arguments. Hence, in this function we decide to
    /// hoist all those previous args and evaluate them before this side-effectful argument, even
    /// if they are not actually affected by that side-effectful argument. This simplifies the
    /// implementation and doesn't hurt performance.
    // port: FunctionArgumentInjector#gatherCallArgumentsNeedingTemps
    ///
    /// `convention` is `None` where Java passes `compiler.getCodingConvention()` (every pass
    /// does): the analyzer needs the compiler mutably while the convention is in use.
    pub fn gather_call_arguments_needing_temps(
        &self,
        compiler: &mut AbstractCompiler,
        fn_node: NodeId,
        arg_map: &IndexMap<JsString, ParamArgPair>,
        modified_parameters: &IndexSet<JsString>,
        convention: Option<&dyn CodingConvention>,
    ) -> IndexSet<JsString> {
        check_argument!(
            fn_node.is_function(compiler),
            "%s",
            fn_node.to_string(compiler)
        );
        if arg_map.is_empty() {
            // No arguments to check, we are done.
            return modified_parameters.clone();
        }
        let mut names_needing_temps: IndexSet<JsString> = modified_parameters.clone();
        let block = fn_node.get_last_child(compiler).unwrap();
        let this_key = &*THIS_MARKER_JS;

        // Index in `arg_map` of the last side-effectful argument requiring temps.
        let mut requires_temps_up_to_idx: Option<usize> = None;

        let arg_count = arg_map.len() as i32;
        let this_arg = arg_map[this_key].arg();
        let this_is_implicit = NodeUtil::is_undefined(compiler, this_arg)
            || (fn_node.is_arrow_function(compiler) && this_arg.is_this(compiler));
        let has_minimal_parameters = this_is_implicit && arg_count <= 2; // this + one parameter
        // We limit the "trivial" bodies to those where there is a single expression or
        // return without conditional code; only computed when `has_minimal_parameters` holds.
        let is_trivial_body = has_minimal_parameters
            && (!block.has_children(compiler)
                || (block.has_one_child(compiler)
                    && !self.body_may_have_conditional_code(
                        compiler,
                        block.get_last_child(compiler).unwrap(),
                    )));

        // Rust-only (performance divergence): count all parameter references in one pass and
        // compute `find_parameters_referenced_after_side_effect` lazily only when an argument
        // actually consults it (identical semantics, pure read-only analysis).
        let ref_counts = Self::count_param_references(compiler, block, arg_map);
        let mut side_effect_sets: Option<SetContainer> = None;
        let ensure_side_effect_sets =
            |compiler: &mut AbstractCompiler, slot: &mut Option<SetContainer>| {
                if slot.is_none() {
                    *slot = Some(self.find_parameters_referenced_after_side_effect_for_map(
                        compiler, arg_map, block,
                    ));
                }
            };

        // Check for arguments that are evaluated more than once.
        for (idx, (parameter_name, pair)) in arg_map.iter().enumerate() {
            let c_arg = pair.arg();
            if names_needing_temps.contains(parameter_name) {
                requires_temps_up_to_idx = Some(idx);
                continue;
            }
            // Stores whether this arg need to get hoisted using a temporary
            let mut requires_temporary = false;
            let references = ref_counts[idx];

            let arg_side_effects = compiler
                .get_ast_analyzer()
                .may_have_side_effects(compiler, c_arg);
            if !arg_side_effects && references == 0 {
                requires_temporary = false;
            } else {
                let mut trivial_ok = false;
                if is_trivial_body && has_minimal_parameters && references == 1 {
                    let c_arg_side_effected = NodeUtil::can_be_side_effected(compiler, c_arg);
                    if !c_arg_side_effected && !arg_side_effects {
                        trivial_ok = true;
                    } else {
                        ensure_side_effect_sets(compiler, &mut side_effect_sets);
                        let sets = side_effect_sets.as_ref().unwrap();
                        let blocked_by_se = c_arg_side_effected
                            && sets
                                .parameters_referenced_after_side_effect
                                .contains(parameter_name);
                        let blocked_by_before = arg_side_effects
                            && sets
                                .parameters_with_names_referenced_before_parameter
                                .contains(parameter_name);
                        trivial_ok = !blocked_by_se && !blocked_by_before;
                    }
                }
                if trivial_ok {
                    // For functions with a trivial body, and where the parameter evaluation order
                    // can't change, and there aren't any side-effect before the parameter, we can
                    // avoid creating a temporary.
                    requires_temporary = false;
                } else if compiler
                    .get_ast_analyzer()
                    .may_effect_mutable_state(compiler, c_arg)
                    && references > 0
                {
                    requires_temporary = true;
                } else if arg_side_effects {
                    // even if there are no references, we still need to evaluate the
                    // expression if it has side-effects.
                    requires_temporary = true;
                } else {
                    let side_effected_after = if NodeUtil::can_be_side_effected(compiler, c_arg) {
                        ensure_side_effect_sets(compiler, &mut side_effect_sets);
                        side_effect_sets
                            .as_ref()
                            .unwrap()
                            .parameters_referenced_after_side_effect
                            .contains(parameter_name)
                    } else {
                        false
                    };
                    if side_effected_after {
                        requires_temporary = true;
                    } else if references > 1 {
                        // Safe is a misnomer, this is a check for "large".
                        match c_arg.get_token(compiler) {
                            Token::NAME => {
                                let name = c_arg.get_string(compiler);
                                // Don't worry about whether this is global or local, just check if
                                // it is "exported" in either case.
                                let convention =
                                    convention.unwrap_or_else(|| compiler.get_coding_convention());
                                requires_temporary = convention.is_exported(&name, true)
                                    || convention.is_exported(&name, false);
                            }
                            Token::THIS => requires_temporary = false,
                            Token::STRINGLIT => {
                                requires_temporary = c_arg.get_string_ref(compiler).length() >= 2
                            }
                            _ => {
                                requires_temporary = !NodeUtil::is_immutable_value(compiler, c_arg)
                            }
                        }
                    }
                }
            }

            if requires_temporary {
                requires_temps_up_to_idx = Some(idx);
            }
        }

        if let Some(up_to_idx) = requires_temps_up_to_idx {
            // mark all names upto requiresTempsUptoParameterName as namesNeedingTemps
            for (idx, parameter_name) in arg_map.keys().enumerate() {
                if idx > up_to_idx {
                    break;
                }
                if parameter_name == this_key && this_is_implicit {
                    // When there is no explicit this arg passed into the call, the argMap
                    // contains an entry <"this", undefined Node>.
                    // We do not want to add an unnecessary temp for "this", when there wasn't an
                    // explicit "this" passed in at the callsite.
                    continue;
                }
                names_needing_temps.insert(parameter_name.clone());
            }
        }
        names_needing_temps
    }

    /// We consider a return or expression trivial if it doesn't contain a conditional expression,
    /// a function, or a non-static class field initializer.
    // port: FunctionArgumentInjector#bodyMayHaveConditionalCode
    pub fn body_may_have_conditional_code(&self, ast: &Ast, n: NodeId) -> bool {
        if !n.is_return(ast) && !n.is_expr_result(ast) {
            return true;
        }
        self.may_have_conditional_code(ast, n)
    }

    /// We consider an expression trivial if it doesn't contain a conditional expression, a
    /// function, or a non-static class field initializer.
    // port: FunctionArgumentInjector#mayHaveConditionalCode
    pub fn may_have_conditional_code(&self, ast: &Ast, n: NodeId) -> bool {
        for c in n.children(ast) {
            match c.get_token(ast) {
                Token::FUNCTION
                | Token::AND
                | Token::OR
                | Token::HOOK
                | Token::COALESCE
                | Token::OPTCHAIN_CALL
                | Token::OPTCHAIN_GETELEM
                | Token::OPTCHAIN_GETPROP => {
                    return true;
                }
                _ => {
                    if NodeUtil::is_non_static_class_field_initializer(ast, c) {
                        return true;
                    }
                }
            }
            if self.may_have_conditional_code(ast, c) {
                return true;
            }
        }
        false
    }

    /// Bootstrap a traversal to look for parameters referenced after a non-local side-effect,
    /// and parameters with names referenced before the parameter is referenced.
    ///
    /// NOTE: This assumes no-inner functions.
    // port: FunctionArgumentInjector#findParametersReferencedAfterSideEffect
    fn find_parameters_referenced_after_side_effect_for_map(
        &self,
        compiler: &mut AbstractCompiler,
        parameters: &IndexMap<JsString, ParamArgPair>,
        root: NodeId,
    ) -> SetContainer {
        // TODO(johnlenz): Consider using scope for this.
        let mut locals: LookupSet<JsString> = LookupSet::with_capacity(parameters.len() + 4);
        for key in parameters.keys() {
            locals.insert(key.clone());
        }
        Self::gather_local_names(compiler, root, &mut locals);

        let mut collector = ReferencedAfterSideEffect::new(&self.ast_analyzer, parameters, locals);
        visit_post_order(compiler, root, &mut collector);
        // port: FunctionArgumentInjector.SetContainer#SetContainer
        SetContainer {
            parameters_referenced_after_side_effect: collector.parameters_referenced,
            parameters_with_names_referenced_before_parameter: collector
                .parameters_with_names_referenced_before_parameter,
        }
    }

    /// Gather any names declared in the local scope.
    // port: FunctionArgumentInjector#gatherLocalNames
    fn gather_local_names(ast: &Ast, n: NodeId, names: &mut LookupSet<JsString>) {
        if n.is_function(ast) {
            if NodeUtil::is_function_declaration(ast, n) {
                names.insert(n.get_first_child(ast).unwrap().get_string(ast));
            }
            // Don't traverse into inner function scopes;
            return;
        } else if n.is_name(ast) {
            match n.get_parent(ast).unwrap().get_token(ast) {
                Token::VAR | Token::LET | Token::CONST | Token::CATCH => {
                    names.insert(n.get_string(ast));
                }
                _ => {}
            }
        }

        let mut c = n.get_first_child(ast);
        while let Some(child) = c {
            Self::gather_local_names(ast, child, names);
            c = child.get_next(ast);
        }
    }

    /// Get a set of function parameter names.
    // port: FunctionArgumentInjector#getFunctionParameterSet
    fn get_function_parameter_set(ast: &Ast, fn_node: NodeId) -> IndexSet<JsString> {
        let mut builder = IndexSet::<_>::default();
        for n in NodeUtil::get_function_parameters(ast, fn_node).children(ast) {
            if n.is_rest(ast) {
                builder.insert(JsString::from(REST_MARKER));
            } else if n.is_default_value(ast) || n.is_object_pattern(ast) || n.is_array_pattern(ast)
            {
                panic!("Not supported: {}", n.to_string(ast));
            } else {
                builder.insert(n.get_string(ast));
            }
        }
        builder
    }
}

/// Java: `static record SetContainer(ImmutableSet<String>, ImmutableSet<String>)`.
pub struct SetContainer {
    pub parameters_referenced_after_side_effect: IndexSet<JsString>,
    pub parameters_with_names_referenced_before_parameter: IndexSet<JsString>,
}

/// Collect parameter names referenced after a non-local side-effect.
///
/// Assumptions:
/// - We assume parameters are not modified in the function body (that is checked separately).
/// - There are no inner functions (also checked separately).
///
/// As we are trying to replace parameters with there passed in values we are interested in
/// anything that may affect those value. So, ignoring changes to local variables, we look for
/// things that may affect anything outside the local-state. Once such a side-effect is seen any
/// following reference to the function parameters are collected. These will need to be assigned
/// to temporaries to prevent changes to their value as would have happened during the function
/// call.
///
/// To properly handle loop structures all references to the function parameters are recorded
/// and the decision to keep or throw away those references is deferred until exiting the loop
/// structure.
struct ReferencedAfterSideEffect<'a> {
    ast_analyzer: &'a AstAnalyzer,
    parameters: &'a IndexMap<JsString, ParamArgPair>,
    locals: LookupSet<JsString>,
    side_effect_seen: bool,
    parameters_referenced: IndexSet<JsString>,

    name_node_has_been_seen: bool,
    parameters_with_names_referenced_before_parameter: IndexSet<JsString>,

    loops_entered: i32,
}

impl<'a> ReferencedAfterSideEffect<'a> {
    // port: FunctionArgumentInjector.ReferencedAfterSideEffect#ReferencedAfterSideEffect
    fn new(
        ast_analyzer: &'a AstAnalyzer,
        parameters: &'a IndexMap<JsString, ParamArgPair>,
        locals: LookupSet<JsString>,
    ) -> Self {
        Self {
            ast_analyzer,
            parameters,
            locals,
            side_effect_seen: false,
            parameters_referenced: IndexSet::<_>::default(),
            name_node_has_been_seen: false,
            parameters_with_names_referenced_before_parameter: IndexSet::<_>::default(),
            loops_entered: 0,
        }
    }

    // port: FunctionArgumentInjector.ReferencedAfterSideEffect#apply
    fn apply(&mut self, ast: &Ast, node: NodeId) -> bool {
        // Keep track of any loop structures entered.
        if NodeUtil::is_loop_structure(ast, node) {
            self.loops_entered += 1;
        }

        // If we have found all the parameters, don't bother looking
        // at the children.
        !(self.side_effect_seen && self.parameters.len() == self.parameters_referenced.len())
    }

    // port: FunctionArgumentInjector.ReferencedAfterSideEffect#inLoop
    fn in_loop(&self) -> bool {
        self.loops_entered != 0
    }

    // port: FunctionArgumentInjector.ReferencedAfterSideEffect#visit
    fn visit(&mut self, compiler: &mut AbstractCompiler, n: NodeId) {
        let token = n.get_token(compiler);
        if token == Token::NAME {
            if self.name_node_has_been_seen {
                let name = n.get_string_ref(compiler);
                if self.parameters.contains_key(name) {
                    // We have seen a name node before this parameter. If this parameter has side
                    // effects, it is not safe to inline.
                    self.parameters_with_names_referenced_before_parameter
                        .insert(name.clone());
                }
            }
            self.name_node_has_been_seen = true;
        }

        // If we are exiting a loop.
        if NodeUtil::is_loop_structure(compiler, n) {
            self.loops_entered -= 1;
            if !self.in_loop() && !self.side_effect_seen {
                // Now that the loops has been fully traversed and
                // no side-effects have been seen, throw away
                // the references seen in them.
                self.parameters_referenced.clear();
            }
        }

        if !self.side_effect_seen {
            // Look for side-effects.
            if self.has_non_local_side_effect(compiler, n) {
                self.side_effect_seen = true;
            }
        }

        // If traversing the nodes of a loop save any references
        // that are seen.
        if self.in_loop() || self.side_effect_seen {
            // Record references to parameters.
            if token == Token::NAME {
                let name = n.get_string_ref(compiler);
                if self.parameters.contains_key(name) {
                    self.parameters_referenced.insert(name.clone());
                }
            } else if token == Token::THIS {
                self.parameters_referenced.insert(THIS_MARKER_JS.clone());
            }
        }
    }

    /// Returns whether the node may have non-local side-effects.
    // port: FunctionArgumentInjector.ReferencedAfterSideEffect#hasNonLocalSideEffect
    fn has_non_local_side_effect(&self, compiler: &mut AbstractCompiler, n: NodeId) -> bool {
        let mut side_effect = false;
        let type_ = n.get_token(compiler);
        // Note: Only care about changes to non-local names, specifically
        // ignore VAR declaration assignments.
        if NodeUtil::is_assignment_op(compiler, n) || type_ == Token::INC || type_ == Token::DEC {
            let lhs = n.get_first_child(compiler).unwrap();
            // Ignore changes to local names.
            if !self.is_local_name(compiler, lhs) {
                side_effect = true;
            }
        } else if type_ == Token::CALL {
            side_effect = self
                .ast_analyzer
                .function_call_has_side_effects(compiler, n);
        } else if type_ == Token::NEW {
            side_effect = self
                .ast_analyzer
                .constructor_call_has_side_effects(compiler, n);
        } else if type_ == Token::DELPROP {
            side_effect = true;
        }

        side_effect
    }

    /// Returns whether node is a reference to locally declared name.
    // port: FunctionArgumentInjector.ReferencedAfterSideEffect#isLocalName
    fn is_local_name(&self, ast: &Ast, node: NodeId) -> bool {
        if node.is_name(ast) {
            return self.locals.contains(node.get_string_ref(ast));
        }
        false
    }
}

/// `NodeUtil.visitPostOrder(root, collector, collector)`: Java's post-order walk (the
/// traverse-children predicate before the children, `next` fetched before each child is visited,
/// the visitor after the children) with the ReferencedAfterSideEffect collector as both the
/// Visitor and the Predicate. The collector's side-effect checks need the compiler mutably.
fn visit_post_order(
    compiler: &mut AbstractCompiler,
    node: NodeId,
    collector: &mut ReferencedAfterSideEffect<'_>,
) {
    if collector.apply(compiler, node) {
        let mut c = node.get_first_child(compiler);
        while let Some(current) = c {
            let next = current.get_next(compiler);
            visit_post_order(compiler, current, collector);
            c = next;
        }
    }
    collector.visit(compiler, node);
}

/// Stores a pair of function formal parameter + argument value at a specific call site.
///
/// `param_node` is the original formal parameter name, such as `x` in `function foo(x) { ... }`
/// or, when injecting a value for `this`, THIS_MARKER_NODE. `arg` is the argument passed as
/// `param_node` at some call site, such as `500` in `f(500);`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ParamArgPair {
    param_node: NodeId,
    arg: NodeId,
}

impl ParamArgPair {
    // port: FunctionArgumentInjector.ParamArgPair#ParamArgPair
    pub fn new(param_node: NodeId, arg: NodeId) -> Self {
        Self { param_node, arg }
    }
    // port: FunctionArgumentInjector.ParamArgPair#paramNode
    pub fn param_node(&self) -> NodeId {
        self.param_node
    }
    // port: FunctionArgumentInjector.ParamArgPair#arg
    pub fn arg(&self) -> NodeId {
        self.arg
    }
    // port: FunctionArgumentInjector.ParamArgPair#toString
    fn to_string(self, ast: &Ast) -> String {
        format!(
            "ParamArgPair[paramNode={}, arg={}]",
            self.param_node.to_string(ast),
            self.arg.to_string(ast)
        )
    }
}

#[cfg(test)]
mod body_facts_tests {
    use super::*;
    use crate::{Compiler, compiler_options::CompilerOptions};

    #[test]
    fn inner_functions_capture_parameters_but_only_arrows_share_the_receiver() {
        let mut compiler = Compiler::new();
        compiler.init_options(CompilerOptions::new());
        let injector = FunctionArgumentInjector::new(compiler.get_ast_analyzer());
        for (source, receiver, parameters) in [
            (
                "function outer(x, y) { function inner() { this.a; return y; } x++; }",
                false,
                vec!["y", "x"],
            ),
            (
                "function outer(x) { return () => this.a + x; }",
                true,
                vec!["x"],
            ),
            (
                "function outer(x) { class C { field = x; } }",
                false,
                vec!["x"],
            ),
            // The computed name of a field is evaluated once, with the class; its value is not.
            (
                "function outer(x, y, z) { class C { [z ? y = 1 : 0] = this.a + x; } }",
                true,
                vec!["y", "x"],
            ),
            (
                "function outer(x) { class C { static a = x; [x]; b; } return () => 1; }",
                false,
                vec![],
            ),
            (
                "function outer(x, y) { return function(a = x) { return () => this.b(y); }; }",
                false,
                vec!["x", "y"],
            ),
        ] {
            let script = compiler.parse_test_code(source);
            let function = script.get_first_child(&compiler).unwrap();
            let facts = injector.inspect_function::<true>(&compiler, function);
            assert!(facts.has_inner_closures);
            assert_eq!(facts.references_receiver, receiver);
            let names: Vec<_> = facts
                .modified_parameters
                .iter()
                .map(JsString::to_string_lossy)
                .collect();
            assert_eq!(names, parameters);
        }
    }
}
