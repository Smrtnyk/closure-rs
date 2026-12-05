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
// Ported from Closure Compiler (https://github.com/google/closure-compiler), commit 89e9466:
//   src/com/google/javascript/jscomp/SourceInformationAnnotator.java.

use crate::{
    node_traversal::{Callback, NodeTraversal},
    node_util::NodeUtil,
};
use closure_rhino::{
    check_state,
    js_string::JsString,
    node::{Ast, NodeId},
    token::Token,
};

pub struct SourceInformationAnnotator {
    source_file_to_check: Option<String>,
}
impl SourceInformationAnnotator {
    // port: SourceInformationAnnotator#SourceInformationAnnotator
    fn new(source_file_to_check: Option<String>) -> Self {
        Self {
            source_file_to_check,
        }
    }
    // port: SourceInformationAnnotator#create
    pub fn create() -> Self {
        Self::new(None)
    }
    // port: SourceInformationAnnotator#createWithAnnotationChecks
    pub fn create_with_annotation_checks(source_file: &str) -> Self {
        Self::new(Some(source_file.into()))
    }
}

impl Callback for SourceInformationAnnotator {
    fn should_traverse(
        &mut self,
        _t: &mut NodeTraversal<'_>,
        _node: NodeId,
        _parent: Option<NodeId>,
    ) -> bool {
        true
    }
    // port: SourceInformationAnnotator#visit
    #[allow(clippy::collapsible_if)] // Java tests the node kind before looking up its name.
    fn visit(&mut self, t: &mut NodeTraversal<'_>, n: NodeId, _parent: Option<NodeId>) {
        if let Some(source_file_to_check) = &self.source_file_to_check {
            check_state!(n.get_source_file_name(t).as_ref() == Some(source_file_to_check));
        }
        if Self::is_string_node_requiring_original_name(t, n) {
            Self::set_original_name_from_node(t, n, n);
            return;
        }
        if n.is_function(t) {
            if let Some(function_name) = NodeUtil::get_nearest_function_name(t, n) {
                Self::set_original_name(t, n, function_name);
            }
        }
    }
}

impl SourceInformationAnnotator {
    // port: SourceInformationAnnotator#isStringNodeRequiringOriginalName
    pub fn is_string_node_requiring_original_name(ast: &Ast, node: NodeId) -> bool {
        match node.get_token(ast) {
            Token::GETPROP | Token::OPTCHAIN_GETPROP | Token::NAME => true,
            Token::MEMBER_FUNCTION_DEF
            | Token::GETTER_DEF
            | Token::SETTER_DEF
            | Token::STRING_KEY => {
                node.get_parent(ast).unwrap().is_object_lit(ast) && !node.is_quoted_string_key(ast)
            }
            _ => false,
        }
    }
    // port: SourceInformationAnnotator#setOriginalName(Node,String)
    fn set_original_name(ast: &mut Ast, n: NodeId, name: JsString) {
        if !name.is_empty() && n.get_original_name(ast).is_none() {
            n.set_original_name(ast, Some(name));
        }
    }
    // port: SourceInformationAnnotator#setOriginalName(Node,Node)
    fn set_original_name_from_node(ast: &mut Ast, n: NodeId, name: NodeId) {
        if !name.get_string_ref(ast).is_empty() && n.get_original_name(ast).is_none() {
            n.set_original_name_from_name(ast, name);
        }
    }
    /// Rust-only (performance divergence): direct iterative AST walk equivalent to running
    /// `NodeTraversal::traverse` with `SourceInformationAnnotator::create()` (`DevMode::OFF`),
    /// avoiding `NodeTraversal` scope/callback overhead and allowing preparse workers to annotate
    /// script-local arenas in parallel.
    pub fn annotate_ast(ast: &mut Ast, root: NodeId) {
        let root_parent_is_object_lit = root.get_parent(ast).is_some_and(|p| p.is_object_lit(ast));
        let mut stack = Vec::with_capacity(64);
        stack.push((root, root_parent_is_object_lit));
        while let Some((n, parent_is_object_lit)) = stack.pop() {
            let token = n.get_token(ast);
            let is_object_lit = token == Token::OBJECTLIT;
            match token {
                Token::GETPROP | Token::OPTCHAIN_GETPROP | Token::NAME => {
                    Self::set_original_name_from_node(ast, n, n);
                }
                Token::MEMBER_FUNCTION_DEF
                | Token::GETTER_DEF
                | Token::SETTER_DEF
                | Token::STRING_KEY => {
                    if parent_is_object_lit && !n.is_quoted_string_key(ast) {
                        Self::set_original_name_from_node(ast, n, n);
                    }
                }
                Token::FUNCTION => {
                    if let Some(function_name) = NodeUtil::get_nearest_function_name(ast, n) {
                        Self::set_original_name(ast, n, function_name);
                    }
                }
                _ => {}
            }
            let mut child = n.get_first_child(ast);
            while let Some(c) = child {
                stack.push((c, is_object_lit));
                child = c.get_next(ast);
            }
        }
    }
    /// Rust-only (performance divergence): verifies that `original_name` values produced by
    /// `annotate_ast` (in a preparse worker or directly) match a fresh serial
    /// `NodeTraversal::traverse` with `SourceInformationAnnotator::create()`.
    pub(crate) fn verify_against_traversal(
        compiler: &mut crate::abstract_compiler::AbstractCompiler,
        root: NodeId,
    ) {
        let mut recorded = Vec::new();
        let mut stack = vec![root];
        while let Some(n) = stack.pop() {
            recorded.push((n, n.get_original_name(&compiler.ast)));
            let mut child = n.get_first_child(&compiler.ast);
            while let Some(c) = child {
                stack.push(c);
                child = c.get_next(&compiler.ast);
            }
        }
        for &(n, _) in &recorded {
            n.set_original_name(&mut compiler.ast, None);
        }
        let mut annotator = Self::create();
        NodeTraversal::traverse(compiler, root, &mut annotator);
        for (n, expected) in recorded {
            let actual = n.get_original_name(&compiler.ast);
            assert_eq!(
                expected, actual,
                "CLOSURE_RS_PARALLEL_SRCINFO=verify: original_name mismatch on {n:?}"
            );
        }
    }
}

/// Rust-only (performance divergence): controls worker/direct `SourceInformationAnnotator`
/// (`CLOSURE_RS_PARALLEL_SRCINFO=off|verify`, default on).
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ParallelSrcInfoMode {
    Off,
    On,
    Verify,
}

pub(crate) fn parallel_srcinfo_mode() -> ParallelSrcInfoMode {
    static MODE: std::sync::LazyLock<ParallelSrcInfoMode> = std::sync::LazyLock::new(|| {
        match std::env::var("CLOSURE_RS_PARALLEL_SRCINFO").as_deref() {
            Ok("off") => ParallelSrcInfoMode::Off,
            Ok("verify") => ParallelSrcInfoMode::Verify,
            _ => ParallelSrcInfoMode::On,
        }
    });
    *MODE
}
