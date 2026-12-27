/*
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
// Ported from Closure Compiler (https://github.com/google/closure-compiler), commit 9e36fe5:
//   src/com/google/javascript/jscomp/InlineSimpleMethods.java.

use crate::{
    abstract_compiler::AbstractCompiler,
    ast_analyzer::AstAnalyzer,
    coding_convention::CodingConvention,
    compiler_pass::CompilerPass,
    function_vars::{callee_iife_function, lpt_char_runs, splittable_iife_body, unwrap_iife_call},
    node_traversal::NodeTraversal,
    node_util::NodeUtil,
    parallel_parse::{ParallelAnalysisMode, parallel_thread_count_for_chars, root_source_chars},
    source_file::bundled_script::BundledScript,
    syntactic_scope_cache::{DeepFunctionStamp, SyntacticScopeCache},
};
use closure_rhino::fast_hash::{IndexMap, IndexSet, LookupMap, LookupSet};
use closure_rhino::{
    check_not_null, check_state,
    ir::IR,
    js_string::JsString,
    node::{Ast, NodeId, SnapshotUse, TokenSet},
    token::Token,
};
use std::any::Any;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, LazyLock};

#[derive(Clone, Copy, PartialEq, Eq)]
enum UnitCacheMode {
    Off,
    On,
    Verify,
}

/// `CLOSURE_RS_INLINE_SIMPLE_METHODS_CACHE=off` (alias `CLOSURE_RS_ISM_CACHE=off`) walks the whole
/// program twice in every run (`UnitSignatures`); `=verify` walks every unit, compares with the
/// kept record, and cross-checks merged signatures and candidate calls against an unsplit walk.
static UNIT_CACHE_MODE: LazyLock<UnitCacheMode> = LazyLock::new(|| {
    let val = std::env::var("CLOSURE_RS_INLINE_SIMPLE_METHODS_CACHE")
        .or_else(|_| std::env::var("CLOSURE_RS_ISM_CACHE"));
    match val.as_deref() {
        Ok("off") => UnitCacheMode::Off,
        Ok("verify") => UnitCacheMode::Verify,
        _ => UnitCacheMode::On,
    }
});

const DYNAMIC_CALLEE_BIT: u16 = u16::MAX;
const IIFE_SPLIT_MIN_CHARS: usize = 16_000;
const IIFE_SPLIT_TOTAL_MIN_CHARS: usize = 200_000;
const IIFE_SPLIT_MAX_DEPTH: u8 = 4;
const ISM_CHUNK_STMTS: usize = 48;
const ISM_CHUNK_CHARS: usize = 24_000;

/// Rust-only (performance divergence): 32K-bit (4 KB, L1-resident) 2-hash Bloom filter over
/// `extern_properties` (~10K browser extern properties), rejecting >93% of user properties in 2
/// cycles without probing the large `IndexSet<JsString>`.
/// Rust-only (performance divergence): exact `interned_pool_id` bitset plus L1 Bloom fallback
/// over `extern_properties` (~10K browser extern properties), resolving both extern hits and
/// non-extern misses in a single bit test without probing the large `IndexSet<JsString>`.
struct ExternPropFilter {
    bloom: [u64; 512],
    pool_bits: Vec<u64>,
    has_non_interned: bool,
}

impl ExternPropFilter {
    fn build(extern_properties: &IndexSet<JsString>) -> Self {
        let mut bloom = [0u64; 512];
        let mut pool_bits: Vec<u64> = Vec::new();
        let mut has_non_interned = false;
        for name in extern_properties {
            let (i1, m1, i2, m2) = extern_bloom_bits(name);
            bloom[i1] |= m1;
            bloom[i2] |= m2;
            if let Some(pid) = name.interned_pool_id() {
                let word = (pid >> 6) as usize;
                if word >= pool_bits.len() {
                    pool_bits.resize(word + 1, 0);
                }
                pool_bits[word] |= 1u64 << (pid & 63);
            } else {
                has_non_interned = true;
            }
        }
        Self {
            bloom,
            pool_bits,
            has_non_interned,
        }
    }

    #[inline]
    fn contains(&self, extern_properties: &IndexSet<JsString>, name: &JsString) -> bool {
        if let Some(pid) = name.interned_pool_id() {
            let word = (pid >> 6) as usize;
            if let Some(&w) = self.pool_bits.get(word)
                && (w & (1u64 << (pid & 63))) != 0
            {
                return true;
            }
            if !self.has_non_interned {
                return false;
            }
        }
        extern_bloom_may_contain(&self.bloom, name) && extern_properties.contains(name)
    }
}

#[inline]
fn prototype_js() -> &'static JsString {
    static PROTO: std::sync::OnceLock<JsString> = std::sync::OnceLock::new();
    PROTO.get_or_init(|| closure_rhino::rhino_string_pool::RhinoStringPool::add_or_get("prototype"))
}

#[inline]
fn extern_bloom_bits(name: &JsString) -> (usize, u64, usize, u64) {
    let h1 = name.hash_code() as u32;
    let h2 = h1.wrapping_mul(0x9E37_79B1) ^ (h1 >> 16);
    let idx1 = ((h1 >> 6) & 511) as usize;
    let mask1 = 1u64 << (h1 & 63);
    let idx2 = ((h2 >> 6) & 511) as usize;
    let mask2 = 1u64 << (h2 & 63);
    (idx1, mask1, idx2, mask2)
}

#[inline]
fn extern_bloom_may_contain(bloom: &[u64; 512], name: &JsString) -> bool {
    let (i1, m1, i2, m2) = extern_bloom_bits(name);
    (bloom[i1] & m1) != 0 && (bloom[i2] & m2) != 0
}

#[inline]
fn name_bloom_bit(name: &JsString) -> u16 {
    (name.hash_code() as usize & 4095) as u16
}

/// Rust-only (performance divergence): exact dense bitset indexed by `JsString::interned_pool_id`
/// for O(1) candidate-method filtering in `InlineTrivialAccessors::visit_call`.
#[derive(Default)]
struct IsmPoolBitSet {
    bits: Vec<u64>,
    has_non_interned: bool,
}

impl IsmPoolBitSet {
    #[inline]
    fn insert(&mut self, s: &JsString) {
        if let Some(pid) = s.interned_pool_id() {
            let word = (pid >> 6) as usize;
            if word >= self.bits.len() {
                self.bits.resize(word + 1, 0);
            }
            self.bits[word] |= 1u64 << (pid & 63);
        } else {
            self.has_non_interned = true;
        }
    }

    #[inline]
    fn may_contain(&self, s: &JsString) -> bool {
        if let Some(pid) = s.interned_pool_id() {
            let word = (pid >> 6) as usize;
            if let Some(&w) = self.bits.get(word)
                && (w & (1u64 << (pid & 63))) != 0
            {
                return true;
            }
            return self.has_non_interned;
        }
        true
    }
}

/// Rust-only (performance divergence): checks whether `fn_node` (params or body) contains any
/// `CALL` whose callee is a nested `CALL` or a `GETPROP` matching an entry in `method_definitions`.
/// Any method failing this check cannot be altered by `InlineTrivialAccessors` during the current
/// pass run.
fn fn_contains_candidate_call(
    ast: &Ast,
    fn_node: NodeId,
    method_definitions: &LookupMap<JsString, (Vec<NodeId>, u32)>,
) -> bool {
    static CALLS: TokenSet = TokenSet::of(&[Token::CALL]);
    let mut found = false;
    fn_node.skim_subtree(ast, &CALLS, |n, _| {
        if let Some(callee) = n.get_first_child(ast)
            && (callee.is_call(ast)
                || (callee.is_get_prop(ast)
                    && method_definitions.contains_key(callee.get_string_ref(ast))))
        {
            found = true;
            return false;
        }
        true
    });
    found
}

/// Rust-only (performance divergence): compact 4096-bit Bloom summary of `GETPROP` callee names
/// inside one `UnitSignatures` record, aligned with `InlineTrivialAccessors::name_bloom`.
#[derive(Default, PartialEq, Debug)]
enum CalleeBloom {
    #[default]
    Empty,
    Small(Vec<u16>),
    Full(Box<[u64; 64]>),
}

impl CalleeBloom {
    #[inline]
    fn insert(&mut self, bit: u16) {
        match self {
            Self::Empty => *self = Self::Small(vec![bit]),
            Self::Small(v) => {
                if v.contains(&bit) {
                    return;
                }
                if v.len() < 16 {
                    v.push(bit);
                } else {
                    let mut arr = Box::new([0u64; 64]);
                    for &b in v.iter() {
                        arr[(b >> 6) as usize] |= 1u64 << (b & 63);
                    }
                    arr[(bit >> 6) as usize] |= 1u64 << (bit & 63);
                    *self = Self::Full(arr);
                }
            }
            Self::Full(arr) => {
                arr[(bit >> 6) as usize] |= 1u64 << (bit & 63);
            }
        }
    }

    #[inline]
    fn intersects(&self, name_bloom: &[u64; 64]) -> bool {
        match self {
            Self::Empty => false,
            Self::Small(v) => v
                .iter()
                .any(|&b| (name_bloom[(b >> 6) as usize] & (1u64 << (b & 63))) != 0),
            Self::Full(arr) => (0..64).any(|i| (arr[i] & name_bloom[i]) != 0),
        }
    }
}

/// Rust-only (performance divergence): conservative structural check of whether `n` can ever
/// satisfy `NodeUtil::is_immutable_value` (treating `CALL` as potentially replaced by an immutable
/// literal or `void 0`).
fn may_become_immutable_value(ast: &Ast, n: NodeId) -> bool {
    match n.get_token(ast) {
        Token::CALL
        | Token::STRINGLIT
        | Token::NUMBER
        | Token::BIGINT
        | Token::NULL
        | Token::TRUE
        | Token::FALSE => true,
        Token::CAST | Token::NOT | Token::VOID | Token::NEG => {
            may_become_immutable_value(ast, n.get_first_child(ast).unwrap())
        }
        Token::NAME => {
            let s = n.get_string_ref(ast);
            s == "undefined" || s == "Infinity" || s == "NaN"
        }
        Token::TEMPLATELIT => {
            for child in n.children(ast) {
                if child.is_template_lit_sub(ast)
                    && !may_become_immutable_value(ast, child.get_first_child(ast).unwrap())
                {
                    return false;
                }
            }
            true
        }
        _ => false,
    }
}

/// Rust-only (performance divergence): conservative structural check of whether `n` can ever
/// satisfy `NodeUtil::is_literal_value(ast, n, false)` (treating `CALL` as potentially replaced
/// by a literal or `void 0`).
fn may_become_literal_value(ast: &Ast, n: NodeId) -> bool {
    match n.get_token(ast) {
        Token::CALL => true,
        Token::CAST => may_become_literal_value(ast, n.get_first_child(ast).unwrap()),
        Token::ARRAYLIT => {
            for child in n.children(ast) {
                if !child.is_empty(ast) && !may_become_literal_value(ast, child) {
                    return false;
                }
            }
            true
        }
        Token::REGEXP => {
            for child in n.children(ast) {
                if !may_become_literal_value(ast, child) {
                    return false;
                }
            }
            true
        }
        Token::OBJECTLIT => {
            for child in n.children(ast) {
                match child.get_token(ast) {
                    Token::MEMBER_FUNCTION_DEF | Token::GETTER_DEF | Token::SETTER_DEF => {
                        return false;
                    }
                    Token::COMPUTED_PROP => {
                        if !may_become_literal_value(ast, child.get_first_child(ast).unwrap())
                            || !may_become_literal_value(ast, child.get_last_child(ast).unwrap())
                        {
                            return false;
                        }
                    }
                    Token::OBJECT_SPREAD | Token::STRING_KEY => {
                        if !may_become_literal_value(ast, child.get_only_child(ast)) {
                            return false;
                        }
                    }
                    _ => return false,
                }
            }
            true
        }
        Token::TEMPLATELIT => {
            for child in n.children(ast) {
                if child.is_template_lit_sub(ast)
                    && !may_become_literal_value(ast, child.get_first_child(ast).unwrap())
                {
                    return false;
                }
            }
            true
        }
        _ => may_become_immutable_value(ast, n),
    }
}

/// Rust-only (performance divergence): conservative structural check of whether `fn_node` can
/// EVER become an inlineable trivial accessor (`is_property_tree`, `is_literal_value(false)`, or
/// `is_empty_block`) either immediately or after any number of `InlineSimpleMethods` inlinings
/// inside its body. Because `InlineSimpleMethods` only replaces `CALL` with `GETPROP`/literal/
/// `void 0` and `EXPR_RESULT(CALL)` with `EMPTY` (never changing a block's statement count), any
/// method failing this check can never be inlined and immediately disqualifies its property name.
fn may_ever_be_inlineable_fn(ast: &Ast, fn_node: NodeId) -> bool {
    if fn_node.is_async_function(ast) || fn_node.is_generator_function(ast) {
        return false;
    }
    let body = NodeUtil::get_function_body(ast, fn_node);
    if !body.is_block(ast) {
        return false;
    }
    let Some(first) = body.get_first_child(ast) else {
        return true;
    };
    if first.get_next(ast).is_none() {
        if first.is_return(ast) {
            let Some(val) = first.get_first_child(ast) else {
                return false;
            };
            if val.get_next(ast).is_some() {
                return false;
            }
            if val.is_get_prop(ast) {
                if fn_node.is_arrow_function(ast) {
                    return false;
                }
                let mut cur = val;
                while cur.is_get_prop(ast) {
                    if cur.is_private_identifier(ast) {
                        return false;
                    }
                    cur = cur.get_first_child(ast).unwrap();
                }
                return cur.is_this(ast) || cur.is_call(ast);
            }
            return may_become_literal_value(ast, val);
        }
        return first.is_empty(ast) || NodeUtil::is_expr_call(ast, first);
    }
    let mut cur = Some(first);
    while let Some(st) = cur {
        if !st.is_empty(ast) && !NodeUtil::is_expr_call(ast, st) {
            return false;
        }
        cur = st.get_next(ast);
    }
    true
}

/// Rust-only (performance divergence): pre-reduced summary of what `InlineSimpleMethods` finds in
/// one top-level (or split-IIFE) unit: deduplicated non-inlineable names (excluding
/// `extern_properties`), surviving inlineable definitions in walk order, and candidate
/// `GETPROP`/`CALL` calls in post-order with per-unit Bloom masks.
#[derive(Default, PartialEq, Debug)]
struct UnitSignatures {
    /// The unit's parent when it was walked.
    parent: Option<NodeId>,
    /// Extra statement nodes in a chunked unit beyond `nodes[0]`, verified on cache hit.
    extra_nodes: Option<Box<[NodeId]>>,
    /// Deep change stamps (`SyntacticScopeCache::recorded_deep_stamp`) of every root node in the
    /// unit plus optional enclosing `ASSIGN` for a split LHS.
    stamps: Box<[(NodeId, crate::syntactic_scope_cache::DeepFunctionStamp)]>,
    /// Deduplicated non-inlineable property names (excluding `extern_properties`) with their
    /// 12-bit Bloom index, including property rename function arguments and non-trivial methods.
    not_inlineable: Vec<(JsString, u16)>,
    /// Bloom mask over `not_inlineable`, allowing Pass 2 to skip entire units whose invalidated
    /// names do not intersect the small set of surviving candidate method definitions.
    not_inlineable_bloom: CalleeBloom,
    /// Surviving trivial-shape method definitions in walk order for property names neither in
    /// `extern_properties` nor in this unit's `not_inlineable`, with deduplicated `NodeId`s per
    /// property in walk order.
    definitions: Vec<(JsString, Vec<NodeId>)>,
    /// Candidate `CALL` sites in exact post-order: only `GETPROP` calls (excluding
    /// `extern_properties` and this unit's `not_inlineable`) and chained `CALL(CALL)` calls.
    /// Each entry stores its 12-bit Bloom index (or `DYNAMIC_CALLEE_BIT` for `CALL(CALL)`).
    calls: Vec<(NodeId, u16)>,
    /// Bloom mask over all `GETPROP` callee names present in `calls`.
    callee_bloom: CalleeBloom,
}

impl UnitSignatures {
    /// Whether nothing the walk of the unit read has changed since.
    fn is_current(
        &self,
        ast: &Ast,
        scope_cache: &crate::syntactic_scope_cache::SyntacticScopeCache,
        nodes: &[NodeId],
        parent: Option<NodeId>,
    ) -> bool {
        self.parent == parent
            && self.extra_nodes.as_deref().unwrap_or(&[]) == &nodes[1..]
            && self.parent == nodes[0].get_parent(ast)
            && self
                .stamps
                .iter()
                .all(|&(n, stamp)| scope_cache.recorded_deep_stamp(n) == stamp)
    }
}

/// Rust-only (performance divergence): the `UnitSignatures` of the units of the last run, by unit
/// node, plus a persistent L1 Bloom filter for `extern_properties`, verified bundled-extern script
/// stamps, and per-script cached `SignatureUnit` lists.
#[derive(Default)]
pub(crate) struct InlineSimpleMethodsCache {
    /// The extern property set the units were walked with.
    extern_properties: Option<Arc<IndexSet<JsString>>>,
    extern_filter: Option<Arc<ExternPropFilter>>,
    units: LookupMap<NodeId, Arc<UnitSignatures>>,
    /// Bundled extern scripts already verified to have `!may_have_calls` and all properties in
    /// `extern_properties`, keyed by `(script, DeepFunctionStamp)` so Runs 2+ skip re-probing
    /// ~15K extern property names.
    verified_extern_scripts: LookupMap<NodeId, (DeepFunctionStamp, Option<NodeId>)>,
    /// Per-script cached chunked/split `SignatureUnit` lists keyed by structural
    /// `DeepFunctionStamp` so unchanged scripts skip re-chunking and IIFE analysis.
    cached_script_units: LookupMap<NodeId, (DeepFunctionStamp, Arc<[SignatureUnit]>)>,
}

/// Rust-only: one unit emitted by `signature_units` in exact AST post-order.
#[derive(Clone)]
enum SignatureUnit {
    Subtree {
        nodes: Arc<[NodeId]>,
        parent: Option<NodeId>,
        extra_stamp: Option<NodeId>,
        script: Option<NodeId>,
        is_extern: bool,
    },
    /// The outer `CALL` node of a split giant IIFE statement: only visits `call` itself without
    /// descending into its children (which were emitted as preceding units).
    ShallowCall {
        call: NodeId,
        script: Option<NodeId>,
    },
}

/// Inlines methods that take no arguments and have only a return statement returning a property.
/// Because it works on method names rather than type inference, a method with multiple
/// definitions will be inlined if each definition is identical.
///
/// ```text
/// A.prototype.foo = function() { return this.b; }
/// B.prototype.foo = function() { return this.b; }
/// ```
///
/// will inline foo, but
///
/// ```text
/// A.prototype.foo = function() { return this.b; }
/// B.prototype.foo = function() { return this.c; }
/// ```
///
/// will not.
///
/// Declarations are not removed because we do not find all possible call sites. For examples,
/// calls of the form foo["bar"] are not detected.
///
/// This pass is not on by default because it is not safe in simple mode. If the prototype method
/// is mutated and we don't detect that, inlining it is unsafe. We enable it whenever function
/// inlining is enabled.
pub struct InlineSimpleMethods {
    /// Rust-only (performance divergence): shared interned extern property set instead of
    /// copying all extern properties into `non_inlineable_properties` on every pass run.
    extern_properties: Arc<IndexSet<JsString>>,

    // List of property names that we know are not safe to inline
    // This includes:
    //   - extern properties (we can't see the actual method definition for externs)
    //   - non-method properties
    //   - methods with @noinline
    //   - methods with multiple, non-equivalent definitions
    non_inlineable_properties: LookupSet<JsString>,

    // Use insertion-ordered definition lists per property to keep the choice of first method body
    // deterministic for source maps (Java: LinkedHashMultimap<String, Node>).
    // Rust-only (performance divergence): keyed by `LookupMap` (only looked up by call name) and
    // pairs each definition list with the `mutation_epoch` at which it last passed equivalence and
    // inlineability checks.
    method_definitions: LookupMap<JsString, (Vec<NodeId>, u32)>,
    mutation_epoch: u32,

    ast_analyzer: AstAnalyzer,
}

impl InlineSimpleMethods {
    // port: InlineSimpleMethods#InlineSimpleMethods
    pub fn new(compiler: &AbstractCompiler) -> Self {
        let ast_analyzer = compiler.get_ast_analyzer();
        let extern_properties = check_not_null!(compiler.get_extern_property_set_js()).clone();
        Self {
            extern_properties,
            non_inlineable_properties: LookupSet::default(),
            method_definitions: LookupMap::default(),
            mutation_epoch: 1,
            ast_analyzer,
        }
    }

    #[inline]
    fn is_non_inlineable(&self, name: &JsString) -> bool {
        self.extern_properties.contains(name) || self.non_inlineable_properties.contains(name)
    }

    /// Returns true if the provided node is a getprop for which the left child is this or a valid
    /// property tree and for which the right side is a string.
    // port: InlineSimpleMethods#isPropertyTree
    fn is_property_tree(ast: &closure_rhino::node::Ast, expected_getprop: NodeId) -> bool {
        // A private read (`this.#a`) is valid only inside its class, but call sites may be anywhere.
        if !expected_getprop.is_get_prop(ast) || expected_getprop.is_private_identifier(ast) {
            return false;
        }

        let getprop_lhs = expected_getprop.get_first_child(ast).unwrap();
        getprop_lhs.is_this(ast) || Self::is_property_tree(ast, getprop_lhs)
    }

    /// Finds the occurrence of "this" in the provided property tree and replaces it with
    /// replacement
    // port: InlineSimpleMethods#replaceThis
    fn replace_this(
        ast: &mut closure_rhino::node::Ast,
        expected_getprop: NodeId,
        replacement: NodeId,
    ) {
        let left_child = expected_getprop.get_first_child(ast).unwrap();
        if left_child.is_this(ast) {
            left_child.replace_with(ast, replacement);
        } else {
            Self::replace_this(ast, left_child, replacement);
        }
    }

    /// Return the node that represents the expression returned by the method, given a FUNCTION
    /// node.
    // port: InlineSimpleMethods#returnedExpression
    fn returned_expression(ast: &closure_rhino::node::Ast, r#fn: NodeId) -> Option<NodeId> {
        let expected_block = NodeUtil::get_function_body(ast, r#fn);
        if !expected_block.has_one_child(ast) {
            return None;
        }

        let expected_return = expected_block.get_first_child(ast).unwrap();
        if !expected_return.is_return(ast) {
            return None;
        }

        if !expected_return.has_one_child(ast) {
            return None;
        }

        Some(expected_return.get_only_child(ast))
    }

    /// Return whether the given FUNCTION node is an empty method definition.
    ///
    /// Must be private, or moved to NodeUtil.
    // port: InlineSimpleMethods#isEmptyMethod
    fn is_empty_method(ast: &closure_rhino::node::Ast, r#fn: NodeId) -> bool {
        NodeUtil::is_empty_block(ast, NodeUtil::get_function_body(ast, r#fn))
    }

    /// Given a set of method definitions, verify they are the same.
    // port: InlineSimpleMethods#allDefinitionsEquivalent
    fn all_definitions_equivalent(
        &self,
        compiler: &AbstractCompiler,
        definitions: &[NodeId],
    ) -> bool {
        let Some((&first, rest)) = definitions.split_first() else {
            return true;
        };
        for &n in rest {
            if !compiler.are_nodes_equal_for_inlining(first, n) {
                return false;
            }
        }
        true
    }

    // port: InlineSimpleMethods#anyDefinitionsNotInlineable
    fn any_definitions_not_inlineable(
        &self,
        compiler: &mut AbstractCompiler,
        definitions: &[NodeId],
    ) -> bool {
        for &n in definitions {
            if n.is_async_function(compiler) || n.is_generator_function(compiler) {
                // async and generator functions cannot be trivially inlined because they return a
                // Promise or generator object, not the return value directly. For now just don't
                // inline them - it's unclear it's worth the complexity.
                return true;
            }
            if NodeUtil::function_parameters_may_have_side_effects(compiler, n, &self.ast_analyzer)
            {
                // Methods with parameters that may have side effects or throw on destructuring are
                // not inlined to prevent altering runtime behavior.
                return true;
            }
            let js_doc_info =
                NodeUtil::get_best_jsdoc_info(compiler, n.get_parent(compiler).unwrap());
            if js_doc_info.is_some_and(|info| info.is_no_inline()) {
                return true;
            }
        }
        false
    }

    /// Replace the provided method call with the tree specified in returnedValue
    ///
    /// Parse tree of a call is name call getprop obj string
    // port: InlineSimpleMethods#inlinePropertyReturn
    fn inline_property_return(
        &mut self,
        compiler: &mut AbstractCompiler,
        call: NodeId,
        returned_value: NodeId,
    ) {
        let get_prop = returned_value.clone_tree(compiler);
        let replacement = call
            .get_first_child(compiler)
            .unwrap()
            .remove_first_child(compiler)
            .unwrap();
        Self::replace_this(compiler, get_prop, replacement);
        call.replace_with(compiler, get_prop);
        compiler.report_change_to_enclosing_scope(get_prop);
        self.mutation_epoch = self.mutation_epoch.wrapping_add(1);
    }

    /// Replace the provided object and its method call with the tree specified in returnedValue.
    /// Should be called only if the object reference has no side effects.
    // port: InlineSimpleMethods#inlineConstReturn
    fn inline_const_return(
        &mut self,
        compiler: &mut AbstractCompiler,
        call: NodeId,
        returned_value: NodeId,
    ) {
        let ret_value = returned_value.clone_tree(compiler);
        call.replace_with(compiler, ret_value);
        compiler.report_change_to_enclosing_scope(ret_value);
        self.mutation_epoch = self.mutation_epoch.wrapping_add(1);
    }

    /// Remove the provided object and its method call.
    // port: InlineSimpleMethods#inlineEmptyMethod
    fn inline_empty_method(
        &mut self,
        compiler: &mut AbstractCompiler,
        parent: NodeId,
        call: NodeId,
    ) {
        // If the return value of the method call is read,
        // replace it with "void 0". Otherwise, remove the call entirely.

        let replacement = if NodeUtil::is_expr_call(compiler, parent) {
            let empty = IR::empty(compiler);
            parent.replace_with(compiler, empty);
            NodeUtil::mark_functions_deleted(compiler, parent);
            empty
        } else {
            let src_location = call;
            let undefined = NodeUtil::new_undefined_node(compiler, Some(src_location));
            call.replace_with(compiler, undefined);
            NodeUtil::mark_functions_deleted(compiler, call);
            undefined
        };
        compiler.report_change_to_enclosing_scope(replacement);
        self.mutation_epoch = self.mutation_epoch.wrapping_add(1);
    }

    /// Check whether the given method call's arguments have side effects. `call` is the call node
    /// of a method invocation.
    // port: InlineSimpleMethods#argsMayHaveSideEffects
    fn args_may_have_side_effects(&self, compiler: &mut AbstractCompiler, call: NodeId) -> bool {
        let mut current_child = call.get_second_child(compiler);
        while let Some(child) = current_child {
            if self.ast_analyzer.may_have_side_effects(compiler, child) {
                return true;
            }
            current_child = child.get_next(compiler);
        }

        false
    }

    // port: InlineSimpleMethods#getPropName
    fn get_prop_name_ref(
        ast: &closure_rhino::node::Ast,
        get_prop_elem: NodeId,
    ) -> Option<&JsString> {
        if get_prop_elem.is_get_prop(ast) {
            Some(get_prop_elem.get_string_ref(ast))
        } else if get_prop_elem
            .get_second_child(ast)
            .unwrap()
            .is_string_lit(ast)
        {
            Some(
                get_prop_elem
                    .get_second_child(ast)
                    .unwrap()
                    .get_string_ref(ast),
            )
        } else {
            None
        }
    }
}

impl CompilerPass for InlineSimpleMethods {
    // port: InlineSimpleMethods#process
    fn process(&mut self, compiler: &mut AbstractCompiler, externs: NodeId, root: NodeId) {
        let stage = compiler.get_life_cycle_stage();
        check_state!(stage.is_normalized(), "%s", format!("{stage:?}"));
        check_state!(self.method_definitions.is_empty());
        // checkState(externs != null): a NodeId is never null.

        let scope_root = check_not_null!(externs.get_parent(compiler));
        check_state!(root.get_parent(compiler) == Some(scope_root));
        if *UNIT_CACHE_MODE != UnitCacheMode::Off {
            self.process_with_unit_cache(compiler, externs, root);
            return;
        }
        let bloom = self.gather_signatures_direct(compiler, externs, root);
        if !self.method_definitions.is_empty() {
            let mut inliner = InlineTrivialAccessors {
                outer: self,
                name_bloom: bloom,
                cand_pool: None,
                current_script: None,
                current_node: None,
            };
            let result = catch_unwind(AssertUnwindSafe(|| {
                inliner.walk_node(compiler, root, None);
            }));
            if let Err(payload) = result {
                NodeTraversal::throw_unexpected_exception_at(
                    compiler,
                    inliner.current_script,
                    inliner.current_node,
                    payload,
                );
            }
        }
    }
}

struct WalkFailure {
    script: Option<NodeId>,
    node: Option<NodeId>,
    payload: Box<dyn Any + Send>,
}

/// Rust-only (performance divergence): per-bucket signature collector for parallel
/// `GatherSignatures` (`CLOSURE_RS_INLINE_SIMPLE_METHODS_CACHE=off` and `=verify` oracle).
struct BucketGatherer<'a> {
    ast: &'a Ast,
    coding_convention: &'a dyn CodingConvention,
    extern_properties: &'a IndexSet<JsString>,
    non_inlineable_properties: IndexSet<JsString>,
    method_definitions: IndexMap<JsString, IndexSet<NodeId>>,
    current_script: Option<NodeId>,
    current_node: Option<NodeId>,
}

impl<'a> BucketGatherer<'a> {
    fn new(
        ast: &'a Ast,
        coding_convention: &'a dyn CodingConvention,
        extern_properties: &'a IndexSet<JsString>,
    ) -> Self {
        Self {
            ast,
            coding_convention,
            extern_properties,
            non_inlineable_properties: IndexSet::default(),
            method_definitions: IndexMap::default(),
            current_script: None,
            current_node: None,
        }
    }

    #[inline]
    fn is_non_inlineable(&self, name: &JsString) -> bool {
        self.extern_properties.contains(name) || self.non_inlineable_properties.contains(name)
    }

    // port: InlineSimpleMethods#addPossibleSignature
    // port: InlineSimpleMethods#addSignature
    fn add_possible_signature(&mut self, name: &JsString, node: Option<NodeId>) {
        if let Some(node) = node.filter(|node| node.is_function(self.ast)) {
            if !self.is_non_inlineable(name) {
                if let Some(set) = self.method_definitions.get_mut(name) {
                    set.insert(node);
                } else {
                    let mut set = IndexSet::default();
                    set.insert(node);
                    self.method_definitions.insert(name.clone(), set);
                }
            }
        } else if !self.is_non_inlineable(name) {
            self.non_inlineable_properties.insert(name.clone());
        }
    }

    // port: InlineSimpleMethods.GatherSignatures#processPrototypeParent
    fn process_prototype_parent(&mut self, n: NodeId) {
        let ast = self.ast;
        match n.get_token(ast) {
            Token::GETPROP | Token::GETELEM => {
                let grandparent = n.get_grandparent(ast).unwrap();
                let name = InlineSimpleMethods::get_prop_name_ref(ast, n);
                if let Some(name) = name
                    && grandparent.is_assign(ast)
                {
                    let assignee = grandparent.get_second_child(ast);
                    self.add_possible_signature(name, assignee);
                }
            }
            _ => {}
        }
    }

    fn walk_node(&mut self, n: NodeId, parent: Option<NodeId>) {
        let ast = self.ast;
        let token = n.get_token(ast);
        match token {
            Token::SCRIPT => {
                let prev = self.current_script;
                self.current_script = Some(n);
                let mut child = n.get_first_child(ast);
                while let Some(c) = child {
                    self.walk_node(c, Some(n));
                    child = c.get_next(ast);
                }
                self.current_script = prev;
                return;
            }
            Token::CLASS => {
                let class_name = n.get_first_child(ast).unwrap();
                let extends_clause = class_name.get_next(ast).unwrap();
                let body = extends_clause.get_next(ast).unwrap();
                self.walk_node(extends_clause, Some(n));
                self.walk_node(class_name, Some(n));
                self.walk_node(body, Some(n));
                return;
            }
            Token::CLASS_MEMBERS => {
                let mut child = n.get_first_child(ast);
                while let Some(c) = child {
                    if c.is_computed_prop(ast) || c.is_computed_field_def(ast) {
                        self.walk_node(c.get_first_child(ast).unwrap(), Some(c));
                    }
                    child = c.get_next(ast);
                }
                let mut child = n.get_first_child(ast);
                while let Some(c) = child {
                    match c.get_token(ast) {
                        Token::COMPUTED_PROP => {
                            self.walk_node(c.get_last_child(ast).unwrap(), Some(c));
                        }
                        Token::COMPUTED_FIELD_DEF => {
                            if c.has_two_children(ast) {
                                self.walk_node(c.get_last_child(ast).unwrap(), Some(c));
                            }
                        }
                        _ => self.walk_node(c, Some(n)),
                    }
                    child = c.get_next(ast);
                }
            }
            _ => {
                let mut child = n.get_first_child(ast);
                while let Some(c) = child {
                    self.walk_node(c, Some(n));
                    child = c.get_next(ast);
                }
            }
        }
        self.visit(n, parent, token);
    }

    // port: InlineSimpleMethods.GatherSignatures#visit
    #[inline]
    fn visit(&mut self, n: NodeId, parent: Option<NodeId>, token: Token) {
        let ast = self.ast;
        match token {
            Token::GETPROP | Token::GETELEM => {
                let Some(name) = InlineSimpleMethods::get_prop_name_ref(ast, n) else {
                    return;
                };
                let parent = parent.unwrap();

                if *name == "prototype" {
                    self.process_prototype_parent(parent);
                } else if parent.is_assign(ast) && n.is_first_child_of(ast, Some(parent)) {
                    let next = n.get_next(ast);
                    self.add_possible_signature(name, next);
                }
            }
            Token::OBJECTLIT | Token::CLASS_MEMBERS => {
                self.current_node = Some(n);
                let mut key = n.get_first_child(ast);
                while let Some(k) = key {
                    match k.get_token(ast) {
                        Token::MEMBER_FUNCTION_DEF
                        | Token::MEMBER_FIELD_DEF
                        | Token::STRING_KEY => {
                            let name = k.get_string_ref(ast);
                            let first = k.get_first_child(ast);
                            self.add_possible_signature(name, first);
                        }
                        Token::SETTER_DEF | Token::GETTER_DEF => {
                            let name = k.get_string_ref(ast);
                            if !self.is_non_inlineable(name) {
                                self.non_inlineable_properties.insert(name.clone());
                            }
                        }
                        Token::COMPUTED_PROP
                        | Token::OBJECT_SPREAD
                        | Token::COMPUTED_FIELD_DEF
                        | Token::BLOCK => {}
                        _ => panic!("Unexpected {} key: {}", token, k.to_string(ast)),
                    }
                    key = k.get_next(ast);
                }
            }
            Token::CALL
                if self
                    .coding_convention
                    .is_property_rename_function(ast, n.get_first_child(ast).unwrap()) =>
            {
                let name = n.get_second_child(ast).unwrap().get_string(ast);
                self.non_inlineable_properties.insert(name);
            }
            _ => {}
        }
    }
}

impl InlineSimpleMethods {
    /// Rust-only (performance divergence): direct `&Ast` walk for `GatherSignatures`, fanning out
    /// script chunks across worker threads on large inputs while merging in exact AST order.
    fn gather_signatures_direct(
        &mut self,
        compiler: &mut AbstractCompiler,
        externs: NodeId,
        root: NodeId,
    ) -> [u64; 64] {
        let mut units: Vec<(NodeId, Option<NodeId>)> = Vec::new();
        for (is_externs, tree) in [(true, externs), (false, root)] {
            if tree.is_root(compiler) {
                let mut child = tree.get_first_child(compiler);
                while let Some(c) = child {
                    // Rust-only (performance divergence): unchanged bundled extern scripts whose
                    // properties are already in `self.extern_properties` and contain no calls
                    // cannot add any method definitions or new non-inlineable properties.
                    if is_externs
                        && c.is_script(compiler)
                        && let Some((facts, suffix)) = compiler
                            .parsed_script_record::<BundledScript>(
                                c,
                                SnapshotUse::SyntaxAndNonParamNames,
                            )
                        && !facts.may_have_calls
                        && facts
                            .property_names()
                            .all(|p| self.extern_properties.contains(&p))
                    {
                        let mut st = suffix;
                        while let Some(s) = st {
                            units.push((s, Some(c)));
                            st = s.get_next(compiler);
                        }
                        child = c.get_next(compiler);
                        continue;
                    }
                    // Split non-module code scripts by top-level statement so single-bundle
                    // and chunked inputs also parallelize across worker threads.
                    if !is_externs
                        && c.is_script(compiler)
                        && let Some(first) = c.get_first_child(compiler)
                        && !first.is_module_body(compiler)
                    {
                        let mut st = Some(first);
                        while let Some(s) = st {
                            units.push((s, Some(c)));
                            st = s.get_next(compiler);
                        }
                    } else {
                        units.push((c, Some(tree)));
                    }
                    child = c.get_next(compiler);
                }
            } else {
                units.push((tree, tree.get_parent(compiler)));
            }
        }

        let user_chars = root_source_chars(&compiler.ast, root);
        let threads = if *crate::parallel_parse::PARALLEL_ANALYSIS != ParallelAnalysisMode::Off {
            parallel_thread_count_for_chars(units.len(), 2, user_chars, 500_000, 8)
        } else {
            1
        };

        let mut merged_defs: IndexMap<JsString, IndexSet<NodeId>> = IndexMap::default();
        if threads <= 1 {
            let outcome = {
                let ast: &Ast = &compiler.ast;
                let coding_convention = compiler.get_coding_convention();
                let mut gatherer =
                    BucketGatherer::new(ast, coding_convention, &self.extern_properties);
                let result = catch_unwind(AssertUnwindSafe(|| {
                    for &(unit, parent) in &units {
                        if let Some(p) = parent
                            && p.is_script(ast)
                        {
                            gatherer.current_script = Some(p);
                        }
                        gatherer.walk_node(unit, parent);
                    }
                }));
                match result {
                    Ok(()) => Ok((
                        gatherer.non_inlineable_properties,
                        gatherer.method_definitions,
                    )),
                    Err(payload) => Err(WalkFailure {
                        script: gatherer.current_script,
                        node: gatherer.current_node,
                        payload,
                    }),
                }
            };
            match outcome {
                Ok((non_inlineable, method_defs)) => {
                    for name in non_inlineable {
                        self.non_inlineable_properties.insert(name);
                    }
                    merged_defs = method_defs;
                }
                Err(fail) => {
                    NodeTraversal::throw_unexpected_exception_at(
                        compiler,
                        fail.script,
                        fail.node,
                        fail.payload,
                    );
                }
            }
        } else {
            let num_buckets = (threads * 2).min(units.len());
            let bucket_size = units.len().div_ceil(num_buckets);
            let slices: Vec<&[(NodeId, Option<NodeId>)]> = units.chunks(bucket_size).collect();
            type BucketSignatures = (IndexSet<JsString>, IndexMap<JsString, IndexSet<NodeId>>);
            let mut results: Vec<Option<Result<BucketSignatures, WalkFailure>>> =
                (0..slices.len()).map(|_| None).collect();

            {
                let ast: &Ast = &compiler.ast;
                let coding_convention = compiler.get_coding_convention();
                let extern_properties_ref = &*self.extern_properties;
                let worker_batches = crate::parallel_parse::run_scoped_indexed(
                    "closure-ism",
                    threads,
                    &slices,
                    |_idx, slice| {
                        let mut gatherer =
                            BucketGatherer::new(ast, coding_convention, extern_properties_ref);
                        let res = catch_unwind(AssertUnwindSafe(|| {
                            for &(unit, parent) in *slice {
                                if let Some(p) = parent
                                    && p.is_script(ast)
                                {
                                    gatherer.current_script = Some(p);
                                }
                                gatherer.walk_node(unit, parent);
                            }
                        }));
                        let out = match res {
                            Ok(()) => Ok((
                                gatherer.non_inlineable_properties,
                                gatherer.method_definitions,
                            )),
                            Err(payload) => Err(WalkFailure {
                                script: gatherer.current_script,
                                node: gatherer.current_node,
                                payload,
                            }),
                        };
                        Some(out)
                    },
                );
                for batch in worker_batches {
                    for (idx, out) in batch {
                        results[idx] = Some(out);
                    }
                }
            }

            let mut bucket_defs = Vec::with_capacity(results.len());
            for slot in results {
                match slot.expect("every bucket processed") {
                    Ok((non_inlineable, method_defs)) => {
                        for name in non_inlineable {
                            self.non_inlineable_properties.insert(name);
                        }
                        bucket_defs.push(method_defs);
                    }
                    Err(fail) => {
                        NodeTraversal::throw_unexpected_exception_at(
                            compiler,
                            fail.script,
                            fail.node,
                            fail.payload,
                        );
                    }
                }
            }
            for method_defs in bucket_defs {
                for (name, defs) in method_defs {
                    if !self.is_non_inlineable(&name) {
                        match merged_defs.entry(name) {
                            indexmap::map::Entry::Vacant(e) => {
                                e.insert(defs);
                            }
                            indexmap::map::Entry::Occupied(mut e) => {
                                e.get_mut().extend(defs);
                            }
                        }
                    }
                }
            }
        }

        let mut bloom = [0u64; 64];
        for (name, defs) in merged_defs {
            if !defs.is_empty() && !self.is_non_inlineable(&name) {
                let bit = name_bloom_bit(&name);
                bloom[(bit >> 6) as usize] |= 1u64 << (bit & 63);
                let vec: Vec<NodeId> = defs.into_iter().collect();
                self.method_definitions.insert(name, (vec, 0));
            }
        }
        bloom
    }
}

/// Rust-only (performance divergence): walks one unit for `UnitSignatures`, pre-reducing
/// `not_inlineable`, `definitions`, and candidate `GETPROP`/`CALL` calls on the worker thread.
struct UnitWalker<'a> {
    ast: &'a Ast,
    coding_convention: &'a dyn CodingConvention,
    extern_properties: &'a IndexSet<JsString>,
    extern_filter: &'a ExternPropFilter,
    proto_js: &'static JsString,
    collect_calls: bool,
    record: UnitSignatures,
    not_inlineable_set: LookupSet<JsString>,
    def_indices: LookupMap<JsString, usize>,
    raw_calls: Vec<NodeId>,
    current_node: Option<NodeId>,
}

impl<'a> UnitWalker<'a> {
    fn new(
        ast: &'a Ast,
        coding_convention: &'a dyn CodingConvention,
        extern_properties: &'a IndexSet<JsString>,
        extern_filter: &'a ExternPropFilter,
        nodes: &[NodeId],
        parent: Option<NodeId>,
        collect_calls: bool,
    ) -> Self {
        let extra_nodes = (nodes.len() > 1).then(|| nodes[1..].to_vec().into_boxed_slice());
        Self {
            ast,
            coding_convention,
            extern_properties,
            extern_filter,
            proto_js: prototype_js(),
            collect_calls,
            record: UnitSignatures {
                parent,
                extra_nodes,
                ..UnitSignatures::default()
            },
            not_inlineable_set: LookupSet::default(),
            def_indices: LookupMap::default(),
            raw_calls: Vec::new(),
            current_node: None,
        }
    }

    #[inline]
    fn is_extern_prop(&self, name: &JsString) -> bool {
        self.extern_filter.contains(self.extern_properties, name)
    }

    #[inline]
    fn is_not_inlineable(&self, name: &JsString) -> bool {
        !self.not_inlineable_set.is_empty() && self.not_inlineable_set.contains(name)
    }

    fn finish(mut self) -> UnitSignatures {
        let ast = self.ast;
        if !self.record.definitions.is_empty() && !self.not_inlineable_set.is_empty() {
            let not_inlineable = &self.not_inlineable_set;
            self.record
                .definitions
                .retain(|(name, _)| !not_inlineable.contains(name));
        }
        if self.collect_calls && !self.raw_calls.is_empty() {
            self.record.calls.reserve(self.raw_calls.len());
            let has_not_inlineable = !self.not_inlineable_set.is_empty();
            for call in self.raw_calls {
                let callee = call.get_first_child(ast).unwrap();
                if callee.is_get_prop(ast) {
                    let name = callee.get_string_ref(ast);
                    // `extern_properties` was already filtered out in `visit` before pushing.
                    if !has_not_inlineable || !self.not_inlineable_set.contains(name) {
                        let bit = name_bloom_bit(name);
                        self.record.calls.push((call, bit));
                        self.record.callee_bloom.insert(bit);
                    }
                } else {
                    self.record.calls.push((call, DYNAMIC_CALLEE_BIT));
                }
            }
        }
        self.record
    }

    #[inline]
    fn mark_not_inlineable(&mut self, name: &JsString) {
        if !self.is_extern_prop(name) && !self.is_not_inlineable(name) {
            let owned = name.clone();
            let bit = name_bloom_bit(&owned);
            self.not_inlineable_set.insert(owned.clone());
            self.record.not_inlineable.push((owned, bit));
            self.record.not_inlineable_bloom.insert(bit);
        }
    }

    #[inline]
    fn is_prototype_name(&self, name: &JsString) -> bool {
        name.ptr_eq(self.proto_js) || (name.as_units().len() == 9 && *name == "prototype")
    }

    /// Rust-only (performance divergence): Java traverses every node; `visit` acts only on these,
    /// so the walk reads nothing but the tree links of the others. The order is the traversal's.
    fn walk_unit(&mut self, unit: NodeId) {
        static VISITED: TokenSet = TokenSet::of(&[
            Token::GETPROP,
            Token::GETELEM,
            Token::OBJECTLIT,
            Token::CLASS_MEMBERS,
            Token::CALL,
        ]);
        unit.skim_visits(self.ast, &VISITED, &mut |n, token| self.visit(n, token));
    }

    // port: InlineSimpleMethods#addPossibleSignature
    fn add_possible_signature(&mut self, name: &JsString, node: Option<NodeId>) {
        if let Some(fn_node) = node.filter(|node| node.is_function(self.ast)) {
            if !may_ever_be_inlineable_fn(self.ast, fn_node) {
                self.mark_not_inlineable(name);
                return;
            }
            if !self.is_extern_prop(name) && !self.not_inlineable_set.contains(name) {
                if let Some(&idx) = self.def_indices.get(name) {
                    let defs = &mut self.record.definitions[idx].1;
                    if defs.last() != Some(&fn_node) && !defs.contains(&fn_node) {
                        defs.push(fn_node);
                    }
                } else {
                    let idx = self.record.definitions.len();
                    let owned = name.clone();
                    self.def_indices.insert(owned.clone(), idx);
                    self.record.definitions.push((owned, vec![fn_node]));
                }
            }
        } else {
            self.mark_not_inlineable(name);
        }
    }

    // port: InlineSimpleMethods.GatherSignatures#processPrototypeParent
    fn process_prototype_parent(&mut self, n: NodeId) {
        let ast = self.ast;
        match n.get_token(ast) {
            Token::GETPROP | Token::GETELEM => {
                let grandparent = n.get_grandparent(ast).unwrap();
                let name = InlineSimpleMethods::get_prop_name_ref(ast, n);
                if let Some(name) = name
                    && grandparent.is_assign(ast)
                {
                    let assignee = grandparent.get_second_child(ast);
                    self.add_possible_signature(name, assignee);
                }
            }
            _ => {}
        }
    }

    // port: InlineSimpleMethods.GatherSignatures#visit
    // port: InlineSimpleMethods.InlineTrivialAccessors#visit (the calls it looks at)
    fn visit(&mut self, n: NodeId, token: Token) {
        let ast = self.ast;
        match token {
            Token::GETPROP | Token::GETELEM => {
                let Some(name) = InlineSimpleMethods::get_prop_name_ref(ast, n) else {
                    return;
                };
                let parent = n.get_parent(ast).unwrap();

                if self.is_prototype_name(name) {
                    self.process_prototype_parent(parent);
                } else if parent.is_assign(ast) && n.is_first_child_of(ast, Some(parent)) {
                    let next = n.get_next(ast);
                    self.add_possible_signature(name, next);
                }
            }
            Token::OBJECTLIT | Token::CLASS_MEMBERS => {
                self.current_node = Some(n);
                let mut key = n.get_first_child(ast);
                while let Some(k) = key {
                    match k.get_token(ast) {
                        Token::MEMBER_FUNCTION_DEF
                        | Token::MEMBER_FIELD_DEF
                        | Token::STRING_KEY => {
                            let name = k.get_string_ref(ast);
                            let first = k.get_first_child(ast);
                            self.add_possible_signature(name, first);
                        }
                        Token::SETTER_DEF | Token::GETTER_DEF => {
                            let name = k.get_string_ref(ast);
                            self.mark_not_inlineable(name);
                        }
                        Token::COMPUTED_PROP
                        | Token::OBJECT_SPREAD
                        | Token::COMPUTED_FIELD_DEF
                        | Token::BLOCK => {}
                        _ => panic!("Unexpected {} key: {}", token, k.to_string(ast)),
                    }
                    key = k.get_next(ast);
                }
            }
            Token::CALL => {
                let callee = n.get_first_child(ast).unwrap();
                if self
                    .coding_convention
                    .is_property_rename_function(ast, callee)
                {
                    let name = n.get_second_child(ast).unwrap().get_string_ref(ast);
                    self.mark_not_inlineable(name);
                }
                if self.collect_calls {
                    // Only `GETPROP` calls (directly inlineable) and `CALL(CALL)` calls (whose
                    // inner call could be replaced with a `GETPROP` property tree during this
                    // pass) can ever match `callee.is_get_prop` in `InlineTrivialAccessors`.
                    if callee.is_get_prop(ast) {
                        let name = callee.get_string_ref(ast);
                        if !self.is_extern_prop(name) && !self.not_inlineable_set.contains(name) {
                            self.raw_calls.push(n);
                        }
                    } else if callee.is_call(ast) {
                        self.raw_calls.push(n);
                    }
                }
            }
            _ => {}
        }
    }
}

impl InlineSimpleMethods {
    /// Rust-only (performance divergence): emits a sequence of sibling statements (from a script
    /// or a split giant IIFE body), batching consecutive non-split small statements into chunks
    /// (`ISM_CHUNK_STMTS` / `ISM_CHUNK_CHARS`) so unit-cache maps stay compact (~500 units instead
    /// of ~20,000 single-statement units) while keeping giant IIFE edits localized.
    fn push_chunked_split_siblings(
        ast: &Ast,
        first_stmt: Option<NodeId>,
        parent: Option<NodeId>,
        script: Option<NodeId>,
        allow_split: bool,
        depth: u8,
        out: &mut Vec<SignatureUnit>,
    ) {
        let mut chunk: Vec<NodeId> = Vec::new();
        let mut chunk_chars = 0usize;
        let flush_chunk =
            |out: &mut Vec<SignatureUnit>, chunk: &mut Vec<NodeId>, chunk_chars: &mut usize| {
                if !chunk.is_empty() {
                    out.push(SignatureUnit::Subtree {
                        nodes: Arc::from(std::mem::take(chunk)),
                        parent,
                        extra_stamp: None,
                        script,
                        is_extern: false,
                    });
                    *chunk_chars = 0;
                }
            };
        let mut st = first_stmt;
        while let Some(stmt) = st {
            let len = stmt.get_length(ast).max(0) as usize;
            if allow_split
                && depth < IIFE_SPLIT_MAX_DEPTH
                && len >= IIFE_SPLIT_MIN_CHARS
                && let Some((call, assign_lhs)) = unwrap_iife_call(ast, stmt)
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
                    flush_chunk(out, &mut chunk, &mut chunk_chars);
                    if let Some(lhs) = assign_lhs
                        && !(lhs.is_name(ast) && !lhs.has_children(ast))
                    {
                        let assign = lhs.get_parent(ast);
                        out.push(SignatureUnit::Subtree {
                            nodes: Arc::from([lhs]),
                            parent: assign,
                            extra_stamp: assign,
                            script,
                            is_extern: false,
                        });
                    }
                    if let Some((f, body)) = callee_fn {
                        if let Some(params) = f.get_second_child(ast)
                            && params.has_children(ast)
                        {
                            out.push(SignatureUnit::Subtree {
                                nodes: Arc::from([params]),
                                parent: Some(f),
                                extra_stamp: None,
                                script,
                                is_extern: false,
                            });
                        }
                        Self::push_chunked_split_siblings(
                            ast,
                            body.get_first_child(ast),
                            Some(body),
                            script,
                            allow_split,
                            depth + 1,
                            out,
                        );
                    } else {
                        out.push(SignatureUnit::Subtree {
                            nodes: Arc::from([callee]),
                            parent: Some(call),
                            extra_stamp: None,
                            script,
                            is_extern: false,
                        });
                    }
                    let mut arg = callee.get_next(ast);
                    while let Some(a) = arg {
                        if a.is_function(ast)
                            && let Some(body) = splittable_iife_body(ast, a)
                        {
                            if let Some(params) = a.get_second_child(ast)
                                && params.has_children(ast)
                            {
                                out.push(SignatureUnit::Subtree {
                                    nodes: Arc::from([params]),
                                    parent: Some(a),
                                    extra_stamp: None,
                                    script,
                                    is_extern: false,
                                });
                            }
                            Self::push_chunked_split_siblings(
                                ast,
                                body.get_first_child(ast),
                                Some(body),
                                script,
                                allow_split,
                                depth + 1,
                                out,
                            );
                        } else {
                            out.push(SignatureUnit::Subtree {
                                nodes: Arc::from([a]),
                                parent: Some(call),
                                extra_stamp: None,
                                script,
                                is_extern: false,
                            });
                        }
                        arg = a.get_next(ast);
                    }
                    out.push(SignatureUnit::ShallowCall { call, script });
                    st = stmt.get_next(ast);
                    continue;
                }
            }
            if !chunk.is_empty()
                && (chunk.len() >= ISM_CHUNK_STMTS || chunk_chars + len >= ISM_CHUNK_CHARS)
            {
                flush_chunk(out, &mut chunk, &mut chunk_chars);
            }
            chunk.push(stmt);
            chunk_chars += len;
            if chunk_chars >= ISM_CHUNK_CHARS {
                flush_chunk(out, &mut chunk, &mut chunk_chars);
            }
            st = stmt.get_next(ast);
        }
        flush_chunk(out, &mut chunk, &mut chunk_chars);
    }

    /// Rust-only (performance divergence): the top-level (and split-IIFE) units of `externs` and
    /// `root` in walk order, with each unit's enclosing script for error reporting. Reuses
    /// per-script verified bundled-extern skips and cached split unit lists across runs.
    fn signature_units(
        &self,
        compiler: &AbstractCompiler,
        externs: NodeId,
        root: NodeId,
        extern_filter: &ExternPropFilter,
        cache: &mut InlineSimpleMethodsCache,
    ) -> (Vec<SignatureUnit>, usize) {
        let ast = &compiler.ast;
        let scope_cache = &compiler.syntactic_scope_cache;
        let user_chars = root_source_chars(ast, root);
        let allow_split = user_chars >= IIFE_SPLIT_TOTAL_MIN_CHARS;
        let mut units: Vec<SignatureUnit> = Vec::new();
        let mut extern_units = 0;
        let mut last_script = None;
        for (is_externs, tree) in [(true, externs), (false, root)] {
            if tree.is_root(ast) {
                let mut child = tree.get_first_child(ast);
                while let Some(c) = child {
                    // As in `gather_signatures_direct`: the statements of an unchanged bundled
                    // extern script past its record's prefix. Memoize verified scripts by
                    // `DeepFunctionStamp` so Runs 2+ skip re-checking ~15K property names.
                    if is_externs && c.is_script(ast) {
                        let script_stamp = scope_cache.recorded_deep_stamp(c);
                        let verified_suffix = if let Some(&(saved_stamp, saved_suffix)) =
                            cache.verified_extern_scripts.get(&c)
                            && saved_stamp.structural_eq(script_stamp)
                        {
                            Some(saved_suffix)
                        } else if let Some((facts, suffix)) = ast
                            .parsed_script_record::<BundledScript>(
                                c,
                                SnapshotUse::SyntaxAndNonParamNames,
                            )
                            && !facts.may_have_calls
                            && facts
                                .property_names()
                                .all(|p| extern_filter.contains(&self.extern_properties, &p))
                        {
                            cache
                                .verified_extern_scripts
                                .insert(c, (script_stamp, suffix));
                            Some(suffix)
                        } else {
                            None
                        };
                        if let Some(suffix) = verified_suffix {
                            last_script = Some(c);
                            let mut suffix_nodes = Vec::new();
                            let mut st = suffix;
                            while let Some(s) = st {
                                suffix_nodes.push(s);
                                st = s.get_next(ast);
                            }
                            if !suffix_nodes.is_empty() {
                                units.push(SignatureUnit::Subtree {
                                    nodes: Arc::from(suffix_nodes),
                                    parent: Some(c),
                                    extra_stamp: None,
                                    script: Some(c),
                                    is_extern: true,
                                });
                            }
                            child = c.get_next(ast);
                            continue;
                        }
                    }
                    if !is_externs
                        && c.is_script(ast)
                        && let Some(first) = c.get_first_child(ast)
                        && !first.is_module_body(ast)
                    {
                        last_script = Some(c);
                        let script_stamp = scope_cache.recorded_deep_stamp(c);
                        if let Some((saved_stamp, cached)) = cache.cached_script_units.get(&c)
                            && saved_stamp.structural_eq(script_stamp)
                        {
                            units.extend(cached.iter().cloned());
                        } else {
                            let start = units.len();
                            Self::push_chunked_split_siblings(
                                ast,
                                Some(first),
                                Some(c),
                                Some(c),
                                allow_split,
                                0,
                                &mut units,
                            );
                            cache
                                .cached_script_units
                                .insert(c, (script_stamp, Arc::from(&units[start..])));
                        }
                    } else {
                        let script = if c.is_script(ast) {
                            last_script = Some(c);
                            Some(c)
                        } else {
                            last_script
                        };
                        units.push(SignatureUnit::Subtree {
                            nodes: Arc::from([c]),
                            parent: Some(tree),
                            extra_stamp: None,
                            script,
                            is_extern: is_externs,
                        });
                    }
                    child = c.get_next(ast);
                }
            } else {
                let script = if tree.is_script(ast) {
                    Some(tree)
                } else {
                    None
                };
                units.push(SignatureUnit::Subtree {
                    nodes: Arc::from([tree]),
                    parent: tree.get_parent(ast),
                    extra_stamp: None,
                    script,
                    is_extern: is_externs,
                });
            }
            if is_externs {
                extern_units = units.len();
            }
        }
        (units, extern_units)
    }

    /// Rust-only (performance divergence): `GatherSignatures` and `InlineTrivialAccessors` with
    /// the units unchanged since the last run taken from `InlineSimpleMethodsCache`
    /// (`UnitSignatures`). Each unit is pre-reduced on worker threads (deduplicated
    /// `not_inlineable`, surviving `definitions`, and `GETPROP`/`CALL` call list with Bloom mask).
    fn process_with_unit_cache(
        &mut self,
        compiler: &mut AbstractCompiler,
        externs: NodeId,
        root: NodeId,
    ) {
        // Brings the change stamps (including `nested_stamps`) up to date.
        SyntacticScopeCache::drain_changes(compiler);
        let mut cache = std::mem::take(&mut compiler.inline_simple_methods_cache);
        let same_externs = cache
            .extern_properties
            .as_ref()
            .is_some_and(|e| Arc::ptr_eq(e, &self.extern_properties));
        if !same_externs {
            cache.units.clear();
            cache.verified_extern_scripts.clear();
            cache.extern_filter = None;
        }
        let extern_filter: Arc<ExternPropFilter> = cache
            .extern_filter
            .take()
            .unwrap_or_else(|| Arc::new(ExternPropFilter::build(&self.extern_properties)));
        let (units, extern_units) =
            self.signature_units(compiler, externs, root, &extern_filter, &mut cache);
        let verify = *UNIT_CACHE_MODE == UnitCacheMode::Verify;
        let mut entries: Vec<Option<Arc<UnitSignatures>>> = Vec::with_capacity(units.len());
        let mut stale: Vec<usize> = Vec::new();
        {
            let ast = &compiler.ast;
            let scope_cache = &compiler.syntactic_scope_cache;
            for (i, unit) in units.iter().enumerate() {
                match unit {
                    SignatureUnit::Subtree { nodes, parent, .. } => {
                        let kept = cache
                            .units
                            .get(&nodes[0])
                            .filter(|entry| entry.is_current(ast, scope_cache, nodes, *parent))
                            .cloned();
                        if verify || kept.is_none() {
                            stale.push(i);
                        }
                        entries.push(kept);
                    }
                    SignatureUnit::ShallowCall { .. } => {
                        entries.push(None);
                    }
                }
            }
        }

        let walk_unit = |ast: &Ast,
                         coding_convention: &dyn CodingConvention,
                         extern_properties: &IndexSet<JsString>,
                         extern_filter: &ExternPropFilter,
                         i: usize|
         -> Result<UnitSignatures, WalkFailure> {
            let SignatureUnit::Subtree {
                nodes,
                parent,
                script,
                is_extern,
                ..
            } = &units[i]
            else {
                unreachable!("only Subtree units are scheduled in stale");
            };
            let mut walker = UnitWalker::new(
                ast,
                coding_convention,
                extern_properties,
                extern_filter,
                nodes,
                *parent,
                !*is_extern,
            );
            match catch_unwind(AssertUnwindSafe(|| {
                for &node in nodes.iter() {
                    debug_assert_eq!(node.get_parent(ast), *parent);
                    walker.walk_unit(node);
                }
            })) {
                Ok(()) => Ok(walker.finish()),
                Err(payload) => Err(WalkFailure {
                    script: *script,
                    node: walker.current_node,
                    payload,
                }),
            }
        };

        let stale_chars: usize = stale
            .iter()
            .map(|&i| match &units[i] {
                SignatureUnit::Subtree { nodes, .. } => nodes
                    .iter()
                    .map(|&n| n.get_length(&compiler.ast).max(0) as usize)
                    .sum(),
                SignatureUnit::ShallowCall { .. } => 0,
            })
            .sum();
        let threads = if *crate::parallel_parse::PARALLEL_ANALYSIS != ParallelAnalysisMode::Off {
            parallel_thread_count_for_chars(stale.len(), 2, stale_chars, 500_000, 8)
        } else {
            1
        };
        let mut fresh: Vec<Option<Result<UnitSignatures, WalkFailure>>> =
            (0..stale.len()).map(|_| None).collect();
        {
            let ast: &Ast = &compiler.ast;
            let coding_convention = compiler.get_coding_convention();
            let extern_properties = &*self.extern_properties;
            let extern_filter_ref: &ExternPropFilter = &extern_filter;
            if threads <= 1 {
                for (slot, &i) in fresh.iter_mut().zip(&stale) {
                    let result = walk_unit(
                        ast,
                        coding_convention,
                        extern_properties,
                        extern_filter_ref,
                        i,
                    );
                    let failed = result.is_err();
                    *slot = Some(result);
                    if failed {
                        break;
                    }
                }
            } else {
                let max_items = stale.len().div_ceil((threads * 8).max(1)).clamp(1, 64);
                let max_chars = (stale_chars / (threads * 8).max(1)).clamp(64_000, 250_000);
                let runs = lpt_char_runs(stale.len(), max_items, max_chars, |k| {
                    match &units[stale[k]] {
                        SignatureUnit::Subtree { nodes, .. } => nodes
                            .iter()
                            .map(|&n| n.get_length(ast).max(0) as usize)
                            .sum(),
                        SignatureUnit::ShallowCall { .. } => 0,
                    }
                });
                let batches = crate::parallel_parse::run_scoped_indexed(
                    "closure-ism",
                    threads,
                    &runs,
                    |_idx, &(_run_idx, start, end)| {
                        let mut out = Vec::with_capacity(end - start);
                        for &i in &stale[start..end] {
                            let result = walk_unit(
                                ast,
                                coding_convention,
                                extern_properties,
                                extern_filter_ref,
                                i,
                            );
                            let failed = result.is_err();
                            out.push(result);
                            if failed {
                                break;
                            }
                        }
                        Some((start, out))
                    },
                );
                for batch in batches {
                    for (_, (start, out)) in batch {
                        for (k, result) in out.into_iter().enumerate() {
                            fresh[start + k] = Some(result);
                        }
                    }
                }
            }
        }
        // A failure is reported at the first failing unit in order, which is where one walk in
        // order would fail (an unchanged unit did not fail before).
        for (k, &i) in stale.iter().enumerate() {
            match fresh[k].take() {
                Some(Ok(mut walked)) => {
                    if let SignatureUnit::Subtree {
                        nodes, extra_stamp, ..
                    } = &units[i]
                    {
                        let scope_cache = &compiler.syntactic_scope_cache;
                        let mut stamps =
                            Vec::with_capacity(nodes.len() + usize::from(extra_stamp.is_some()));
                        for &n in nodes.iter() {
                            stamps.push((n, scope_cache.recorded_deep_stamp(n)));
                        }
                        if let Some(extra) = *extra_stamp {
                            stamps.push((extra, scope_cache.recorded_deep_stamp(extra)));
                        }
                        walked.stamps = stamps.into_boxed_slice();
                    }
                    if let Some(kept) = &entries[i] {
                        assert!(
                            kept.not_inlineable == walked.not_inlineable
                                && kept.definitions == walked.definitions
                                && kept.calls == walked.calls
                                && kept.callee_bloom == walked.callee_bloom,
                            "CLOSURE_RS_INLINE_SIMPLE_METHODS_CACHE=verify: the kept walk of {} \
                             differs from a new walk",
                            match &units[i] {
                                SignatureUnit::Subtree { nodes, .. } =>
                                    nodes[0].to_string(compiler),
                                SignatureUnit::ShallowCall { call, .. } => call.to_string(compiler),
                            }
                        );
                    }
                    entries[i] = Some(Arc::new(walked));
                }
                Some(Err(fail)) => {
                    NodeTraversal::throw_unexpected_exception_at(
                        compiler,
                        fail.script,
                        fail.node,
                        fail.payload,
                    );
                }
                // Not reached: an earlier unit of the bucket failed.
                None => {}
            }
        }

        // Pass 1: merge the small set of surviving trivial-shape `definitions` across all units
        // in exact walk order, collecting their keys and a Bloom mask (`cand_bloom`).
        let mut cand_keys: Vec<(JsString, u16)> = Vec::new();
        let mut cand_bloom = [0u64; 64];
        for entry in entries.iter().flatten() {
            for (name, defs) in &entry.definitions {
                if let Some((existing, _)) = self.method_definitions.get_mut(name) {
                    existing.extend_from_slice(defs);
                } else {
                    let bit = name_bloom_bit(name);
                    cand_bloom[(bit >> 6) as usize] |= 1u64 << (bit & 63);
                    let owned = name.clone();
                    cand_keys.push((owned.clone(), bit));
                    self.method_definitions.insert(owned, (defs.clone(), 0));
                }
            }
        }

        // Pass 2: evict any candidate property invalidated in any other unit, skipping entire
        // units whose `not_inlineable_bloom` does not intersect `cand_bloom`.
        if !self.method_definitions.is_empty() {
            let ast = &compiler.ast;
            let coding_convention = compiler.get_coding_convention();
            for (unit, entry) in units.iter().zip(&entries) {
                match unit {
                    SignatureUnit::Subtree { .. } => {
                        let entry = entry.as_ref().unwrap();
                        if !entry.not_inlineable_bloom.intersects(&cand_bloom) {
                            continue;
                        }
                        for (name, bit) in &entry.not_inlineable {
                            let bit = *bit;
                            if (cand_bloom[(bit >> 6) as usize] & (1u64 << (bit & 63))) != 0
                                && self.method_definitions.remove(name).is_some()
                            {
                                self.non_inlineable_properties.insert(name.clone());
                            }
                        }
                    }
                    SignatureUnit::ShallowCall { call, .. } => {
                        let callee = call.get_first_child(ast).unwrap();
                        if coding_convention.is_property_rename_function(ast, callee) {
                            let name = call.get_second_child(ast).unwrap().get_string_ref(ast);
                            if self.method_definitions.remove(name).is_some() {
                                self.non_inlineable_properties.insert(name.clone());
                            }
                        }
                    }
                }
            }
        }

        // Build final sparse Bloom mask over surviving inlineable method candidates only.
        let mut bloom = [0u64; 64];
        for (name, bit) in &cand_keys {
            if self.method_definitions.contains_key(name) {
                bloom[(*bit >> 6) as usize] |= 1u64 << (*bit & 63);
            }
        }

        // Keep `cache.units` in place on full-hit runs; otherwise rebuild compact map.
        let subtree_count = entries.iter().filter(|e| e.is_some()).count();
        let next_units = if stale.is_empty() && cache.units.len() == subtree_count {
            cache.units
        } else {
            let mut m = LookupMap::with_capacity(subtree_count);
            for (unit, entry) in units.iter().zip(&entries) {
                if let (SignatureUnit::Subtree { nodes, .. }, Some(entry)) = (unit, entry) {
                    m.insert(nodes[0], Arc::clone(entry));
                }
            }
            m
        };
        compiler.inline_simple_methods_cache = InlineSimpleMethodsCache {
            extern_properties: Some(Arc::clone(&self.extern_properties)),
            extern_filter: Some(extern_filter),
            units: next_units,
            verified_extern_scripts: cache.verified_extern_scripts,
            cached_script_units: cache.cached_script_units,
        };

        if verify {
            self.verify_against_unsplit(
                compiler,
                externs,
                root,
                &units,
                &entries,
                extern_units,
                &bloom,
            );
        }

        if self.method_definitions.is_empty() {
            return;
        }

        // Rust-only (performance divergence): pre-filter `method_definitions` before scanning
        // calls in `InlineTrivialAccessors`. Any method whose definitions contain no nested
        // candidate `CALL` (params or body) cannot change during this pass; evict it immediately
        // if it fails equivalence, `any_definitions_not_inlineable`, or trivial-body shape. If
        // zero methods are currently inlineable, no call anywhere can be rewritten, so return
        // early (huge win on no-change runs).
        let mut currently_inlineable_count = 0usize;
        let mut evict: Vec<(JsString, bool)> = Vec::new();
        let mut verified_names: Vec<JsString> = Vec::new();
        for (name, _) in &cand_keys {
            let Some((defs, _)) = self.method_definitions.get(name) else {
                continue;
            };
            if defs.is_empty() {
                continue;
            }
            let has_cand_call = defs
                .iter()
                .any(|&f| fn_contains_candidate_call(&compiler.ast, f, &self.method_definitions));
            let not_equiv = defs.len() > 1 && !self.all_definitions_equivalent(compiler, defs);
            let not_inl = not_equiv || self.any_definitions_not_inlineable(compiler, defs);
            let first = defs[0];
            let is_trivial = if not_inl {
                false
            } else {
                let returned = Self::returned_expression(&compiler.ast, first);
                returned.is_some_and(|r| {
                    (Self::is_property_tree(&compiler.ast, r)
                        && !first.is_arrow_function(&compiler.ast))
                        || NodeUtil::is_literal_value(&compiler.ast, r, false)
                }) || (returned.is_none() && Self::is_empty_method(&compiler.ast, first))
            };
            if !not_inl && is_trivial {
                currently_inlineable_count += 1;
                verified_names.push(name.clone());
            } else if !has_cand_call {
                evict.push((name.clone(), not_inl));
            }
        }
        if currently_inlineable_count == 0 {
            return;
        }
        for name in verified_names {
            if let Some(entry) = self.method_definitions.get_mut(&name) {
                entry.1 = self.mutation_epoch;
            }
        }
        for (name, mark_non_inlineable) in evict {
            self.method_definitions.remove(&name);
            if mark_non_inlineable {
                self.non_inlineable_properties.insert(name);
            }
        }
        if self.method_definitions.is_empty() {
            return;
        }
        let mut bloom = [0u64; 64];
        let mut cand_pool = IsmPoolBitSet::default();
        for (name, bit) in &cand_keys {
            if self.method_definitions.contains_key(name) {
                bloom[(*bit >> 6) as usize] |= 1u64 << (*bit & 63);
                cand_pool.insert(name);
            }
        }

        let mut inliner = InlineTrivialAccessors {
            outer: self,
            name_bloom: bloom,
            cand_pool: Some(cand_pool),
            current_script: None,
            current_node: None,
        };
        let result = catch_unwind(AssertUnwindSafe(|| {
            for i in extern_units..units.len() {
                match units[i] {
                    SignatureUnit::Subtree { script, .. } => {
                        let entry = entries[i].as_ref().unwrap();
                        if !entry.callee_bloom.intersects(&inliner.name_bloom) {
                            continue;
                        }
                        inliner.current_script = script;
                        for &(call, bit) in &entry.calls {
                            if bit != DYNAMIC_CALLEE_BIT
                                && (inliner.name_bloom[(bit >> 6) as usize] & (1u64 << (bit & 63)))
                                    == 0
                            {
                                continue;
                            }
                            let parent = call.get_parent(compiler);
                            inliner.visit_call(compiler, call, parent);
                        }
                    }
                    SignatureUnit::ShallowCall { call, script, .. } => {
                        inliner.current_script = script;
                        let parent = call.get_parent(compiler);
                        inliner.visit_call(compiler, call, parent);
                    }
                }
            }
        }));
        if let Err(payload) = result {
            NodeTraversal::throw_unexpected_exception_at(
                compiler,
                inliner.current_script,
                inliner.current_node,
                payload,
            );
        }
    }

    /// Rust-only (`CLOSURE_RS_INLINE_SIMPLE_METHODS_CACHE=verify`): cross-checks the pre-reduced,
    /// split-IIFE cached signatures and candidate call list against a fresh unsplit AST walk.
    #[allow(clippy::too_many_arguments)]
    fn verify_against_unsplit(
        &self,
        compiler: &AbstractCompiler,
        externs: NodeId,
        root: NodeId,
        units: &[SignatureUnit],
        entries: &[Option<Arc<UnitSignatures>>],
        extern_units: usize,
        bloom: &[u64; 64],
    ) {
        let ast = &compiler.ast;
        let mut gatherer = BucketGatherer::new(
            ast,
            compiler.get_coding_convention(),
            &self.extern_properties,
        );
        gatherer.walk_node(externs, externs.get_parent(ast));
        gatherer.walk_node(root, root.get_parent(ast));

        let mut expected_count = 0usize;
        for (name, defs) in &gatherer.method_definitions {
            if defs.is_empty()
                || gatherer.is_non_inlineable(name)
                || !defs.iter().all(|&f| may_ever_be_inlineable_fn(ast, f))
            {
                continue;
            }
            expected_count += 1;
            let got = self
                .method_definitions
                .get(name)
                .unwrap_or_else(|| {
                    panic!(
                        "CLOSURE_RS_INLINE_SIMPLE_METHODS_CACHE=verify: missing method_definitions entry for {}",
                        name.to_string_lossy()
                    )
                });
            let expected_vec: Vec<NodeId> = defs.iter().copied().collect();
            assert_eq!(
                got.0,
                expected_vec,
                "CLOSURE_RS_INLINE_SIMPLE_METHODS_CACHE=verify: definition order mismatch for {}",
                name.to_string_lossy()
            );
        }
        assert_eq!(
            self.method_definitions.len(),
            expected_count,
            "CLOSURE_RS_INLINE_SIMPLE_METHODS_CACHE=verify: extra entries in method_definitions"
        );

        // Verify that every CALL in `root` whose callee is a matching GETPROP or a CALL(CALL)
        // whose unit has a matching GETPROP is reached in exact post-order.
        fn collect_unsplit_matching_calls(
            ast: &Ast,
            n: NodeId,
            method_defs: &LookupMap<JsString, (Vec<NodeId>, u32)>,
            out: &mut Vec<NodeId>,
        ) {
            match n.get_token(ast) {
                Token::CLASS => {
                    let class_name = n.get_first_child(ast).unwrap();
                    let extends_clause = class_name.get_next(ast).unwrap();
                    let body = extends_clause.get_next(ast).unwrap();
                    collect_unsplit_matching_calls(ast, extends_clause, method_defs, out);
                    collect_unsplit_matching_calls(ast, class_name, method_defs, out);
                    collect_unsplit_matching_calls(ast, body, method_defs, out);
                    return;
                }
                Token::CLASS_MEMBERS => {
                    let mut child = n.get_first_child(ast);
                    while let Some(c) = child {
                        if c.is_computed_prop(ast) || c.is_computed_field_def(ast) {
                            collect_unsplit_matching_calls(
                                ast,
                                c.get_first_child(ast).unwrap(),
                                method_defs,
                                out,
                            );
                        }
                        child = c.get_next(ast);
                    }
                    let mut child = n.get_first_child(ast);
                    while let Some(c) = child {
                        match c.get_token(ast) {
                            Token::COMPUTED_PROP => {
                                collect_unsplit_matching_calls(
                                    ast,
                                    c.get_last_child(ast).unwrap(),
                                    method_defs,
                                    out,
                                );
                            }
                            Token::COMPUTED_FIELD_DEF => {
                                if c.has_two_children(ast) {
                                    collect_unsplit_matching_calls(
                                        ast,
                                        c.get_last_child(ast).unwrap(),
                                        method_defs,
                                        out,
                                    );
                                }
                            }
                            _ => collect_unsplit_matching_calls(ast, c, method_defs, out),
                        }
                        child = c.get_next(ast);
                    }
                    return;
                }
                _ => {
                    let mut child = n.get_first_child(ast);
                    while let Some(c) = child {
                        collect_unsplit_matching_calls(ast, c, method_defs, out);
                        child = c.get_next(ast);
                    }
                }
            }
            if n.is_call(ast) {
                let callee = n.get_first_child(ast).unwrap();
                if callee.is_get_prop(ast) && method_defs.contains_key(callee.get_string_ref(ast)) {
                    out.push(n);
                }
            }
        }
        let mut expected_calls = Vec::new();
        collect_unsplit_matching_calls(ast, root, &self.method_definitions, &mut expected_calls);

        let mut got_calls = Vec::new();
        for i in extern_units..units.len() {
            match units[i] {
                SignatureUnit::Subtree { .. } => {
                    let entry = entries[i].as_ref().unwrap();
                    if !entry.callee_bloom.intersects(bloom) {
                        continue;
                    }
                    for &(call, bit) in &entry.calls {
                        if bit != DYNAMIC_CALLEE_BIT
                            && (bloom[(bit >> 6) as usize] & (1u64 << (bit & 63))) == 0
                        {
                            continue;
                        }
                        let callee = call.get_first_child(ast).unwrap();
                        if callee.is_get_prop(ast)
                            && self
                                .method_definitions
                                .contains_key(callee.get_string_ref(ast))
                        {
                            got_calls.push(call);
                        }
                    }
                }
                SignatureUnit::ShallowCall { call, .. } => {
                    let callee = call.get_first_child(ast).unwrap();
                    if callee.is_get_prop(ast)
                        && self
                            .method_definitions
                            .contains_key(callee.get_string_ref(ast))
                    {
                        got_calls.push(call);
                    }
                }
            }
        }
        assert_eq!(
            got_calls, expected_calls,
            "CLOSURE_RS_INLINE_SIMPLE_METHODS_CACHE=verify: candidate GETPROP calls differ from unsplit walk"
        );
    }
}

/// For each method call, see if it is a candidate for inlining, and do the inlining if so.
struct InlineTrivialAccessors<'a> {
    outer: &'a mut InlineSimpleMethods,
    name_bloom: [u64; 64],
    cand_pool: Option<IsmPoolBitSet>,
    current_script: Option<NodeId>,
    current_node: Option<NodeId>,
}

impl InlineTrivialAccessors<'_> {
    fn walk_node(&mut self, compiler: &mut AbstractCompiler, n: NodeId, parent: Option<NodeId>) {
        let token = n.get_token(compiler);
        match token {
            Token::SCRIPT => {
                let prev = self.current_script;
                self.current_script = Some(n);
                let mut child = n.get_first_child(compiler);
                while let Some(c) = child {
                    let next = c.get_next(compiler);
                    self.walk_node(compiler, c, Some(n));
                    child = next;
                }
                self.current_script = prev;
                return;
            }
            Token::CLASS => {
                let class_name = n.get_first_child(compiler).unwrap();
                let extends_clause = class_name.get_next(compiler).unwrap();
                let body = extends_clause.get_next(compiler).unwrap();
                self.walk_node(compiler, extends_clause, Some(n));
                self.walk_node(compiler, class_name, Some(n));
                self.walk_node(compiler, body, Some(n));
                return;
            }
            Token::CLASS_MEMBERS => {
                let mut child = n.get_first_child(compiler);
                while let Some(c) = child {
                    let next = c.get_next(compiler);
                    if c.is_computed_prop(compiler) || c.is_computed_field_def(compiler) {
                        self.walk_node(compiler, c.get_first_child(compiler).unwrap(), Some(c));
                    }
                    child = next;
                }
                let mut child = n.get_first_child(compiler);
                while let Some(c) = child {
                    let next = c.get_next(compiler);
                    match c.get_token(compiler) {
                        Token::COMPUTED_PROP => {
                            self.walk_node(compiler, c.get_last_child(compiler).unwrap(), Some(c));
                        }
                        Token::COMPUTED_FIELD_DEF => {
                            if c.has_two_children(compiler) {
                                self.walk_node(
                                    compiler,
                                    c.get_last_child(compiler).unwrap(),
                                    Some(c),
                                );
                            }
                        }
                        _ => self.walk_node(compiler, c, Some(n)),
                    }
                    child = next;
                }
                return;
            }
            _ => {
                let mut child = n.get_first_child(compiler);
                while let Some(c) = child {
                    let next = c.get_next(compiler);
                    self.walk_node(compiler, c, Some(n));
                    child = next;
                }
            }
        }
        if token == Token::CALL {
            self.visit_call(compiler, n, parent);
        }
    }

    // port: InlineSimpleMethods.InlineTrivialAccessors#visit
    #[inline]
    fn visit_call(
        &mut self,
        compiler: &mut AbstractCompiler,
        call_node: NodeId,
        parent: Option<NodeId>,
    ) {
        let callee = call_node.get_first_child(compiler).unwrap();
        if !callee.is_get_prop(compiler) {
            return;
        }
        let call_name_ref = callee.get_string_ref(compiler);
        if let Some(pool) = &self.cand_pool
            && !pool.may_contain(call_name_ref)
        {
            return;
        }
        let bit = name_bloom_bit(call_name_ref);
        if (self.name_bloom[(bit >> 6) as usize] & (1u64 << (bit & 63))) == 0 {
            return;
        }
        let Some((definitions, verified_epoch)) = self.outer.method_definitions.get(call_name_ref)
        else {
            return;
        };
        if definitions.is_empty() {
            return;
        }
        self.current_node = Some(call_node);
        let first_definition = definitions[0];
        let epoch_match = *verified_epoch == self.outer.mutation_epoch;
        let outer = &mut *self.outer;
        if !epoch_match {
            let call_name = call_name_ref.clone();
            let definitions = &outer.method_definitions.get(&call_name).unwrap().0;
            // Exit early if all method definitions are not equivalent, and mark this method as not
            // inlineable.
            let not_equiv =
                definitions.len() > 1 && !outer.all_definitions_equivalent(compiler, definitions);
            let not_inlineable =
                not_equiv || outer.any_definitions_not_inlineable(compiler, definitions);
            if not_inlineable {
                outer.method_definitions.remove(&call_name);
                outer.non_inlineable_properties.insert(call_name);
                return;
            }
            outer.method_definitions.get_mut(&call_name).unwrap().1 = outer.mutation_epoch;
        }

        // Fast check of the definition's body shape before checking call arguments.
        let returned = InlineSimpleMethods::returned_expression(compiler, first_definition);
        let is_prop_return = returned.is_some_and(|r| {
            InlineSimpleMethods::is_property_tree(compiler, r)
                && !first_definition.is_arrow_function(compiler)
        });
        let is_const_return = !is_prop_return
            && returned.is_some_and(|r| NodeUtil::is_literal_value(compiler, r, false));
        let is_empty_return =
            returned.is_none() && InlineSimpleMethods::is_empty_method(compiler, first_definition);
        if !is_prop_return && !is_const_return && !is_empty_return {
            return;
        }

        // Do not inline if the callsite is a derived class calling a base method using `super.`
        let receiver = check_not_null!(
            check_not_null!(call_node.get_first_child(compiler)).get_first_child(compiler)
        );
        if !outer.args_may_have_side_effects(compiler, call_node) && !receiver.is_super(compiler) {
            if is_prop_return {
                outer.inline_property_return(compiler, call_node, returned.unwrap());
            } else if is_const_return {
                let callee = call_node.get_first_child(compiler).unwrap();
                if !outer.ast_analyzer.may_have_side_effects(compiler, callee) {
                    outer.inline_const_return(compiler, call_node, returned.unwrap());
                }
            } else if is_empty_return {
                let callee = call_node.get_first_child(compiler).unwrap();
                if !outer.ast_analyzer.may_have_side_effects(compiler, callee) {
                    outer.inline_empty_method(compiler, parent.unwrap(), call_node);
                }
            }
        }
    }
}
