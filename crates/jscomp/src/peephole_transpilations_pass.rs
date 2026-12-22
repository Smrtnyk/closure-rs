/*
 * Copyright 2010 The Closure Compiler Authors.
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
//   src/com/google/javascript/jscomp/PeepholeTranspilationsPass.java.

//! Port of `PeepholeTranspilationsPass.java`.
use crate::{
    AbstractCompiler,
    abstract_peephole_transpilation::AbstractPeepholeTranspilation,
    compiler_pass::CompilerPass,
    node_traversal::{Callback, NodeTraversal},
    node_util::NodeUtil,
    parallel_parse,
    transpilation_passes::TranspilationPasses,
};
use closure_parsing::parser::feature_set::{Feature, FeatureSet};
use closure_rhino::{
    check_state,
    node::{Ast, NodeId, TokenSet},
    token::Token,
};
use std::sync::LazyLock;

/// Rust-only (performance divergence): controls the token/feature-filtered parallel `&Ast` scan
/// in `PeepholeTranspilationsPass` (`CLOSURE_RS_PEEPHOLE_TRANSPILATIONS_FAST=off|verify`).
#[derive(Clone, Copy, PartialEq, Eq)]
enum FastMode {
    On,
    Off,
    Verify,
}

static FAST_MODE: LazyLock<FastMode> =
    LazyLock::new(
        || match std::env::var("CLOSURE_RS_PEEPHOLE_TRANSPILATIONS_FAST").as_deref() {
            Ok("off") => FastMode::Off,
            Ok("verify") => FastMode::Verify,
            _ => FastMode::On,
        },
    );

/// Bitmask of the AST tokens that the four built-in `AbstractPeepholeTranspilation`s can act on.
#[derive(Clone, Copy, Default)]
struct TokenMask(u16);

impl TokenMask {
    const REGEXP: u16 = 1 << 0;
    const BIGINT: u16 = 1 << 1;
    const GETTER_DEF: u16 = 1 << 2;
    const SETTER_DEF: u16 = 1 << 3;
    const AWAIT: u16 = 1 << 4;
    const FOR_AWAIT_OF: u16 = 1 << 5;
    const CATCH: u16 = 1 << 6;
    const STRING_KEY: u16 = 1 << 7;
    const NEW_TARGET: u16 = 1 << 8;

    /// The tokens that `matches` knows.
    const TOKENS: &[Token] = &[
        Token::REGEXP,
        Token::BIGINT,
        Token::GETTER_DEF,
        Token::SETTER_DEF,
        Token::AWAIT,
        Token::FOR_AWAIT_OF,
        Token::CATCH,
        Token::STRING_KEY,
        Token::NEW_TARGET,
    ];

    #[inline]
    fn is_empty(self) -> bool {
        self.0 == 0
    }

    #[inline]
    fn matches(self, tok: Token) -> bool {
        let bit = match tok {
            Token::REGEXP => Self::REGEXP,
            Token::BIGINT => Self::BIGINT,
            Token::GETTER_DEF => Self::GETTER_DEF,
            Token::SETTER_DEF => Self::SETTER_DEF,
            Token::AWAIT => Self::AWAIT,
            Token::FOR_AWAIT_OF => Self::FOR_AWAIT_OF,
            Token::CATCH => Self::CATCH,
            Token::STRING_KEY => Self::STRING_KEY,
            Token::NEW_TARGET => Self::NEW_TARGET,
            _ => return false,
        };
        (self.0 & bit) != 0
    }
}

/// A compiler pass to run various peephole transpilations (e.g. rewriteCatchBindings,
/// rewriteNewDotTarget, reportUntranspilableFeatures, es6NormalizeShorthandProperties, etc).
pub struct PeepholeTranspilationsPass {
    // NOTE: Use a native array rather than a List to avoid creating iterators for every node in
    // the AST.
    peephole_transpilations: Vec<Box<dyn AbstractPeepholeTranspilation>>,

    // The feature set to mark as transpiled away after all peephole transpilations are done.
    feature_set_to_mark_as_transpiled_away: FeatureSet,

    // The feature set that triggers this pass. That is, this pass will only run on scripts that
    // contain at least one of these features.
    feature_set_to_run_on: FeatureSet,
}

impl PeepholeTranspilationsPass {
    // port: PeepholeTranspilationsPass#PeepholeTranspilationsPass
    fn new(
        transpilations: Vec<Box<dyn AbstractPeepholeTranspilation>>,
        feature_set_to_run_on: FeatureSet,
        feature_set_to_mark_as_transpiled_away: FeatureSet,
    ) -> Self {
        Self {
            peephole_transpilations: transpilations,
            feature_set_to_run_on,
            feature_set_to_mark_as_transpiled_away,
        }
    }

    /// Creates a peephole optimization pass that runs the given optimizations.
    // port: PeepholeTranspilationsPass#create
    pub fn create(
        _compiler: &AbstractCompiler,
        transpilations: Vec<Box<dyn AbstractPeepholeTranspilation>>,
    ) -> PeepholeTranspilationsPass {
        let mut feature_set_to_run_on = FeatureSet::BARE_MINIMUM;
        let mut feature_set_to_mark_as_transpiled_away = FeatureSet::BARE_MINIMUM;
        // initialize the feature sets to the union of all the features that the peephole
        // transpilations need to run on and the features that they transpile away.
        for transpilation in &transpilations {
            check_state!(
                !transpilation
                    .get_additional_features_to_run_on()
                    .contains_at_least_one_of(transpilation.get_transpiled_away_features()),
                "Transpilation pass %s has getAdditionalFeaturesToRunOn() that contains features that it transpiles away.",
                transpilation.get_simple_name()
            );
            feature_set_to_run_on = feature_set_to_run_on
                .with_feature_set(transpilation.get_transpiled_away_features());
            // some passes need to run on additional features beyond those they transpile away.
            feature_set_to_run_on = feature_set_to_run_on
                .with_feature_set(transpilation.get_additional_features_to_run_on());
            feature_set_to_mark_as_transpiled_away = feature_set_to_mark_as_transpiled_away
                .with_feature_set(transpilation.get_transpiled_away_features());
        }
        PeepholeTranspilationsPass::new(
            transpilations,
            feature_set_to_run_on,
            feature_set_to_mark_as_transpiled_away,
        )
    }
}

impl PeepholeTranspilationsPass {
    /// Rust-only: computes the bitmask of AST tokens that any active built-in peephole
    /// transpilation can touch for a script with `script_features`, or `None` if a custom
    /// `AbstractPeepholeTranspilation` is present.
    fn active_token_mask(
        &self,
        compiler: &AbstractCompiler,
        script_features: FeatureSet,
    ) -> Option<TokenMask> {
        let mut mask = 0u16;
        for t in &self.peephole_transpilations {
            match t.get_simple_name() {
                "ReportUntranspilableFeatures" => {
                    let removed = t.get_transpiled_away_features();
                    if script_features.contains(Feature::REGEXP_SYNTAX)
                        && compiler.has_seen_token(Token::REGEXP)
                    {
                        mask |= TokenMask::REGEXP;
                    }
                    if removed.contains(Feature::BIGINT) && compiler.has_seen_token(Token::BIGINT) {
                        mask |= TokenMask::BIGINT;
                    }
                    if removed.contains(Feature::GETTER)
                        && compiler.has_seen_token(Token::GETTER_DEF)
                    {
                        mask |= TokenMask::GETTER_DEF;
                    }
                    if removed.contains(Feature::SETTER)
                        && compiler.has_seen_token(Token::SETTER_DEF)
                    {
                        mask |= TokenMask::SETTER_DEF;
                    }
                    if removed.contains(Feature::TOP_LEVEL_AWAIT) {
                        if compiler.has_seen_token(Token::AWAIT) {
                            mask |= TokenMask::AWAIT;
                        }
                        if compiler.has_seen_token(Token::FOR_AWAIT_OF) {
                            mask |= TokenMask::FOR_AWAIT_OF;
                        }
                    }
                }
                "RewriteCatchWithNoBinding" => {
                    if script_features.contains(Feature::OPTIONAL_CATCH_BINDING)
                        && compiler.has_seen_token(Token::CATCH)
                    {
                        mask |= TokenMask::CATCH;
                    }
                }
                "Es6NormalizeShorthandProperties" => {
                    // The feature stands for object literals only, but the keys of patterns are
                    // marked as shorthand as well (seen in a tree that --print_tree prints after
                    // an error of this pass).
                    if (script_features.contains(Feature::SHORTHAND_OBJECT_PROPERTIES)
                        || script_features.contains(Feature::OBJECT_DESTRUCTURING))
                        && compiler.has_seen_token(Token::STRING_KEY)
                    {
                        mask |= TokenMask::STRING_KEY;
                    }
                }
                "RewriteNewDotTarget" => {
                    if script_features.contains(Feature::NEW_TARGET)
                        && compiler.has_seen_token(Token::NEW_TARGET)
                    {
                        mask |= TokenMask::NEW_TARGET;
                    }
                }
                _ => return None,
            }
        }
        Some(TokenMask(mask))
    }

    fn run_on_node(&mut self, compiler: &mut AbstractCompiler, n: NodeId) {
        let mut current_node = n;
        for transpilation in self.peephole_transpilations.iter_mut() {
            match transpilation.transpile_subtree(compiler, current_node) {
                Some(next) => current_node = next,
                None => return,
            }
        }
    }
}

fn collect_matching_tokens(ast: &Ast, root: NodeId, mask: TokenMask, out: &mut Vec<NodeId>) {
    let tokens = TokenSet::new(|token| mask.matches(token), TokenMask::TOKENS);
    root.skim_visits(ast, &tokens, &mut |n, _| out.push(n));
}

impl CompilerPass for PeepholeTranspilationsPass {
    // port: PeepholeTranspilationsPass#process
    fn process(&mut self, compiler: &mut AbstractCompiler, _externs: NodeId, root: NodeId) {
        check_state!(compiler.get_life_cycle_stage().is_normalized());
        let mode = *FAST_MODE;
        if mode != FastMode::Off && root.is_root(compiler) {
            // Rust-only (performance divergence): collect per-script active token masks for the
            // known built-in transpilations (all four act on disjoint fixed tokens without
            // producing each other's tokens), scan matching scripts in parallel on `&Ast`, and
            // run `transpile_subtree` serially only on matching nodes in exact post-order.
            let mut scripts: Vec<(NodeId, TokenMask)> = Vec::new();
            let mut all_known = true;
            let mut child = root.get_first_child(compiler);
            while let Some(c) = child {
                if !c.is_script(compiler) {
                    all_known = false;
                    break;
                }
                let script_features = NodeUtil::get_feature_set_of_script(compiler, c)
                    .expect("java.lang.NullPointerException");
                if script_features.contains_at_least_one_of(self.feature_set_to_run_on) {
                    match self.active_token_mask(compiler, script_features) {
                        Some(mask) if !mask.is_empty() => scripts.push((c, mask)),
                        Some(_) => {}
                        None => {
                            all_known = false;
                            break;
                        }
                    }
                }
                child = c.get_next(compiler);
            }
            if all_known {
                if !scripts.is_empty() {
                    let ast: &Ast = &compiler.ast;
                    let script_chars: usize = scripts
                        .iter()
                        .map(|&(s, _)| s.get_length(ast).max(0) as usize)
                        .sum();
                    let threads = parallel_parse::parallel_thread_count_for_chars(
                        scripts.len(),
                        2,
                        script_chars,
                        750_000,
                        8,
                    );
                    let buckets = parallel_parse::run_scoped_indexed(
                        "peephole-transpile",
                        threads,
                        &scripts,
                        |_idx, &(script, mask)| {
                            let mut local = Vec::new();
                            collect_matching_tokens(ast, script, mask, &mut local);
                            if local.is_empty() { None } else { Some(local) }
                        },
                    );
                    let mut indexed = Vec::new();
                    for bucket in buckets {
                        indexed.extend(bucket);
                    }
                    indexed.sort_unstable_by_key(|(idx, _)| *idx);
                    for (_, nodes) in indexed {
                        for n in nodes {
                            self.run_on_node(compiler, n);
                        }
                    }
                }
                if mode == FastMode::Verify {
                    // Verify no remaining node in any script triggers a change or diagnostic when
                    // the full traversal runs afterwards.
                    let before_stamp = compiler.get_change_tracker_ref().get_change_stamp();
                    let before_errs = compiler.get_error_count();
                    let before_warns = compiler.get_warning_count();
                    NodeTraversal::traverse(
                        compiler,
                        root,
                        &mut PeepCallback {
                            peephole_transpilations: &mut self.peephole_transpilations,
                            feature_set_to_run_on: self.feature_set_to_run_on,
                        },
                    );
                    assert_eq!(
                        compiler.get_change_tracker_ref().get_change_stamp(),
                        before_stamp,
                        "CLOSURE_RS_PEEPHOLE_TRANSPILATIONS_FAST=verify: missed AST mutation"
                    );
                    // Note: ReportUntranspilableFeatures is read-only and would re-report the same
                    // errors if any existed; only assert when no errors existed before.
                    if before_errs == 0 && before_warns == 0 {
                        assert_eq!(
                            (compiler.get_error_count(), compiler.get_warning_count()),
                            (0, 0),
                            "CLOSURE_RS_PEEPHOLE_TRANSPILATIONS_FAST=verify: missed diagnostic"
                        );
                    }
                }
                // Update the featureSets with all features that got transpiled.
                TranspilationPasses::maybe_mark_features_as_transpiled_away(
                    compiler,
                    root,
                    self.feature_set_to_mark_as_transpiled_away,
                );
                return;
            }
        }
        NodeTraversal::traverse(
            compiler,
            root,
            &mut PeepCallback {
                peephole_transpilations: &mut self.peephole_transpilations,
                feature_set_to_run_on: self.feature_set_to_run_on,
            },
        );
        // Update the featureSets with all features that got transpiled.
        TranspilationPasses::maybe_mark_features_as_transpiled_away(
            compiler,
            root,
            self.feature_set_to_mark_as_transpiled_away,
        );
    }
}

// The Java inner class reads the enclosing pass's fields; here it borrows them.
struct PeepCallback<'a> {
    peephole_transpilations: &'a mut Vec<Box<dyn AbstractPeepholeTranspilation>>,
    feature_set_to_run_on: FeatureSet,
}

impl Callback for PeepCallback<'_> {
    // port: PeepholeTranspilationsPass.PeepCallback#visit
    fn visit(&mut self, t: &mut NodeTraversal<'_>, n: NodeId, _parent: Option<NodeId>) {
        let mut current_node = n;
        for transpilation in self.peephole_transpilations.iter_mut() {
            match transpilation.transpile_subtree(t.get_compiler(), current_node) {
                Some(next) => current_node = next,
                None => {
                    // this subtree was removed by the current transpilation, so we don't need to
                    // run the rest of the peephole transpilations.
                    return;
                }
            }
        }
    }

    // port: PeepholeTranspilationsPass.PeepCallback#shouldTraverse
    fn should_traverse(
        &mut self,
        t: &mut NodeTraversal<'_>,
        n: NodeId,
        _parent: Option<NodeId>,
    ) -> bool {
        match n.get_token(t) {
            Token::SCRIPT => {
                // check if the script contains any of the features that we are transpiling.
                let script_features = NodeUtil::get_feature_set_of_script(t, n)
                    .expect("java.lang.NullPointerException");
                script_features.contains_at_least_one_of(self.feature_set_to_run_on)
            }
            _ => true,
        }
    }
}
