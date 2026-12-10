/*
 * Copyright 2008 The Closure Compiler Authors.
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
//   src/com/google/javascript/jscomp/CrossChunkMethodMotion.java.

//! Port of CrossChunkMethodMotion.java: move prototype methods into later chunks.

use crate::abstract_compiler::AbstractCompiler;
use crate::analyze_prototype_properties::{AnalyzePrototypeProperties, NameInfoId, Symbol};
use crate::ast_factory::AstFactory;
use crate::compiler_input::CompilerInput;
use crate::compiler_pass::CompilerPass;
use crate::diagnostic_type::DiagnosticType;
use crate::id_generator::IdGenerator;
use crate::js_chunk::JSChunk;
use crate::js_error::JSError;
use crate::node_util::NodeUtil;
use crate::parallel_parse;
use crate::syntactic_scope_creator::SyntacticScopeCreator;
use closure_rhino::fast_hash::LookupSet;
use closure_rhino::js_string::JsString;
use closure_rhino::node::{Ast, NodeId};
use closure_rhino::token::Token;
use closure_rhino::{check_argument, check_not_null, check_state};
use std::sync::{
    LazyLock,
    atomic::{AtomicBool, Ordering},
};

/// Rust-only (performance divergence): controls fast read-only `&Ast` pre-scan in
/// `CrossChunkMethodMotion` (`CLOSURE_RS_CCMM_PRESCAN=off|verify`).
#[derive(Clone, Copy, PartialEq, Eq)]
enum CcmmPrescanMode {
    On,
    Off,
    Verify,
}

static CCMM_PRESCAN_MODE: LazyLock<CcmmPrescanMode> =
    LazyLock::new(
        || match std::env::var("CLOSURE_RS_CCMM_PRESCAN").as_deref() {
            Ok("off") => CcmmPrescanMode::Off,
            Ok("verify") => CcmmPrescanMode::Verify,
            _ => CcmmPrescanMode::On,
        },
    );

#[derive(Clone, Copy)]
struct PrescanUnit {
    first: NodeId,
    count: u32,
}

const CCMM_SPLIT_CHARS: usize = 128_000;
const CCMM_CHUNK_CHARS: usize = 64_000;
const CCMM_PARALLEL_MIN_CHARS: usize = 750_000;

#[inline]
fn prescan_should_split(ast: &Ast, n: NodeId) -> bool {
    if n.get_length(ast).max(0) as usize >= CCMM_SPLIT_CHARS {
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
            if ch.get_length(ast).max(0) as usize >= CCMM_SPLIT_CHARS {
                return true;
            }
            c = ch.get_next(ast);
        }
    }
    false
}

fn push_prescan_siblings(
    ast: &Ast,
    first_child: Option<NodeId>,
    depth: u8,
    units: &mut Vec<PrescanUnit>,
    node_is_candidate: &impl Fn(&Ast, NodeId) -> bool,
) -> bool {
    let mut chunk_first: Option<NodeId> = None;
    let mut chunk_count: u32 = 0;
    let mut chunk_chars: usize = 0;
    let flush = |first: &mut Option<NodeId>,
                 count: &mut u32,
                 chars: &mut usize,
                 units: &mut Vec<PrescanUnit>| {
        if let Some(f) = first.take() {
            units.push(PrescanUnit {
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
        if depth < 8 && n.has_children(ast) && prescan_should_split(ast, n) {
            flush(&mut chunk_first, &mut chunk_count, &mut chunk_chars, units);
            if node_is_candidate(ast, n) {
                return true;
            }
            if push_prescan_siblings(
                ast,
                n.get_first_child(ast),
                depth + 1,
                units,
                node_is_candidate,
            ) {
                return true;
            }
            cur = n.get_next(ast);
            continue;
        }
        if len >= CCMM_CHUNK_CHARS {
            flush(&mut chunk_first, &mut chunk_count, &mut chunk_chars, units);
            units.push(PrescanUnit { first: n, count: 1 });
            cur = n.get_next(ast);
            continue;
        }
        if chunk_first.is_some() && chunk_chars + len > CCMM_CHUNK_CHARS {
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
    false
}

fn subtree_has_movable_method_candidate(
    ast: &Ast,
    start: NodeId,
    node_is_candidate: &impl Fn(&Ast, NodeId) -> bool,
) -> bool {
    let mut stack = vec![start];
    while let Some(n) = stack.pop() {
        if node_is_candidate(ast, n) {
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

// Internal errors
// port: CrossChunkMethodMotion#NULL_COMMON_CHUNK_ERROR
pub static NULL_COMMON_CHUNK_ERROR: DiagnosticType = DiagnosticType::error(
    "JSC_INTERNAL_ERROR_CHUNK_DEPEND",
    "null deepest common chunk",
);

/// The `IdGenerator` Java passes to the constructor. DefaultPassConfig passes the compiler-owned
/// `compiler.getCrossChunkIdGenerator()`, which a pass cannot hold while it mutates the compiler,
/// so it is named here and fetched at each use; tests pass `new IdGenerator()`.
pub enum CrossChunkIdGenerator {
    /// `compiler.getCrossChunkIdGenerator()`
    Compiler,
    /// An id generator owned by this pass.
    Owned(IdGenerator),
}

/// Move prototype methods into later chunks.
pub struct CrossChunkMethodMotion {
    id_generator: CrossChunkIdGenerator,
    analyzer: AnalyzePrototypeProperties,
    no_stub_functions: bool,
    ast_factory: AstFactory,
    /// Rust-only (`CLOSURE_RS_CCMM_PRESCAN=verify`): tracks whether any method moved.
    mutated: bool,
}

impl CrossChunkMethodMotion {
    // port: CrossChunkMethodMotion#STUB_METHOD_NAME
    pub const STUB_METHOD_NAME: &'static str = "JSCompiler_stubMethod";
    // port: CrossChunkMethodMotion#UNSTUB_METHOD_NAME
    pub const UNSTUB_METHOD_NAME: &'static str = "JSCompiler_unstubMethod";

    // port: CrossChunkMethodMotion#STUB_DECLARATIONS
    pub const STUB_DECLARATIONS: &'static str = concat!(
        "var JSCompiler_stubMap = [];",
        "function JSCompiler_stubMethod(JSCompiler_stubMethod_id) {",
        "  return function() {",
        "    return JSCompiler_stubMap[JSCompiler_stubMethod_id].apply(",
        "        this, arguments);",
        "  };",
        "}",
        "function JSCompiler_unstubMethod(",
        "    JSCompiler_unstubMethod_id, JSCompiler_unstubMethod_body) {",
        "  return JSCompiler_stubMap[JSCompiler_unstubMethod_id] = ",
        "      JSCompiler_unstubMethod_body;",
        "}"
    );

    /// Creates a new pass for moving prototype properties.
    ///
    /// @param id_generator An id generator for method stubs.
    /// @param can_modify_externs If true, then we can move prototype properties that are declared
    ///     in the externs file.
    /// @param no_stub_functions if true, we can move methods without stub functions in the parent
    ///     chunk.
    // port: CrossChunkMethodMotion#CrossChunkMethodMotion
    pub fn new(
        compiler: &mut AbstractCompiler,
        id_generator: CrossChunkIdGenerator,
        can_modify_externs: bool,
        no_stub_functions: bool,
    ) -> Self {
        let analyzer = AnalyzePrototypeProperties::new(
            compiler.get_chunk_graph(),
            can_modify_externs,
            /* anchor_unused_vars= */ false,
            no_stub_functions,
        );
        Self {
            id_generator,
            analyzer,
            no_stub_functions,
            ast_factory: compiler.create_ast_factory(),
            mutated: false,
        }
    }

    fn id_generator<'s>(&'s mut self, compiler: &'s mut AbstractCompiler) -> &'s mut IdGenerator {
        match &mut self.id_generator {
            CrossChunkIdGenerator::Compiler => compiler.get_cross_chunk_id_generator(),
            CrossChunkIdGenerator::Owned(id_generator) => id_generator,
        }
    }

    /// Move methods deeper in the chunk graph when possible.
    // port: CrossChunkMethodMotion#moveMethods
    fn move_methods(&mut self, compiler: &mut AbstractCompiler, all_name_info: Vec<NameInfoId>) {
        let has_stub_declaration = self.id_generator(compiler).has_generated_any_ids();
        for name_info in all_name_info {
            let info = self.analyzer.get_name_info(name_info);
            if !info.is_referenced() {
                // The code below can't do anything with unreferenced name
                // infos.  They should be skipped to avoid NPE since their
                // deepestCommonChunkRef is null.
                continue;
            }

            if info.reads_closure_variables() {
                continue;
            }

            let Some(deepest_common_chunk_ref) = info
                .get_deepest_common_chunk_ref(compiler.get_chunk_graph().unwrap())
                .cloned()
            else {
                compiler.report(JSError::make_without_location(
                    &NULL_COMMON_CHUNK_ERROR,
                    &[],
                ));
                continue;
            };

            let declaration_count = info.get_declarations().len();
            for i in (0..declaration_count).rev() {
                let symbol = &self.analyzer.get_name_info(name_info).get_declarations()[i];
                if symbol.is_prototype_property() {
                    self.try_to_move_prototype_method(
                        compiler,
                        name_info,
                        &deepest_common_chunk_ref,
                        i,
                    );
                } else if matches!(symbol, Symbol::ClassMemberFunction(_)) {
                    self.try_to_move_member_function(
                        compiler,
                        name_info,
                        &deepest_common_chunk_ref,
                        i,
                    );
                } // else it's a variable definition, and we don't move those.
            }
        }

        if !self.no_stub_functions
            && !has_stub_declaration
            && self.id_generator(compiler).has_generated_any_ids()
        {
            // Declare stub functions in the top-most chunk.
            let declarations =
                compiler.parse_synthetic_code("chunk_method_stubbing", Self::STUB_DECLARATIONS);
            NodeUtil::mark_new_scopes_changed(compiler, declarations);
            let first_script = compiler.get_node_for_code_insertion(None);
            let children = declarations.remove_children(compiler);
            first_script.add_children_to_front(compiler, children);
            compiler.report_change_to_enclosing_scope(first_script);
        }
    }

    // port: CrossChunkMethodMotion#tryToMovePrototypeMethod
    fn try_to_move_prototype_method(
        &mut self,
        compiler: &mut AbstractCompiler,
        name_info: NameInfoId,
        deepest_common_chunk_ref: &JSChunk,
        prop: usize,
    ) {
        // We should only move a property across chunks if:
        // 1) We can move it deeper in the chunk graph, and
        // 2) it's a function, and
        // 3) it is not a GETTER_DEF or a SETTER_DEF, and
        // 4) it does not refer to `super`
        // 5) the class is available in the global scope.
        //
        // #1 should be obvious. #2 is more subtle. It's possible
        // to copy off of a prototype, as in the code:
        // for (var k in Foo.prototype) {
        //   doSomethingWith(Foo.prototype[k]);
        // }
        // This is a common way to implement pseudo-multiple inheritance in JS.
        //
        // So if we move a prototype method into a deeper chunk, we must
        // replace it with a stub function so that it preserves its original
        // behavior.
        let info = self.analyzer.get_name_info(name_info);
        let symbol = &info.get_declarations()[prop];
        if symbol
            .get_root_var()
            .is_none_or(|root_var| !root_var.is_global())
        {
            return;
        }

        if info.references_super() {
            // It is illegal to move `super` outside of a member function def.
            return;
        }

        let value = symbol.get_value(compiler);
        let value_parent = value.get_parent(compiler).unwrap();
        // Only attempt to move normal functions.
        if !value.is_function(compiler)
            // A GET or SET can't be deferred like a normal
            // FUNCTION property definition as a mix-in would get the result
            // of a GET instead of the function itself.
            || value_parent.is_getter_def(compiler)
            || value_parent.is_setter_def(compiler)
            // A function or assignment referencing `#private` must stay inside the declaring class
            // body. For `Foo.#x.prototype = {m() {}}`, the private name is only in the prototype.
            || NodeUtil::references_private_name(compiler, value_parent)
            || NodeUtil::references_private_name(compiler, symbol.get_prototype(compiler))
        {
            return;
        }

        let prop_chunk = symbol.get_chunk().unwrap();
        if compiler
            .get_chunk_graph()
            .unwrap()
            .depends_on(deepest_common_chunk_ref, prop_chunk)
        {
            if Self::has_unmovable_redeclaration(&self.analyzer, name_info, prop) {
                // If it has been redeclared on the same object, skip it.
                return;
            }
            let name = info.name.clone();
            let dest_parent = compiler.get_node_for_code_insertion(Some(deepest_common_chunk_ref));
            self.mutated = true;
            if value_parent.is_member_function_def(compiler) {
                self.move_prototype_object_literal_method_shorthand(
                    compiler,
                    &name,
                    dest_parent,
                    value,
                );
            } else if value_parent.is_string_key(compiler) {
                self.move_prototype_object_literal_property(compiler, &name, dest_parent, value);
            } else {
                // Note that computed properties should have been filtered out by
                // AnalyzePrototypeProperties, because they don't have a recognizable property
                // name. Getters and setters are filtered out by the code above
                check_state!(
                    value_parent.is_assign(compiler),
                    "%s",
                    value_parent.to_string(compiler)
                );
                self.move_prototype_dot_method_assignment(compiler, dest_parent, value);
            }
        }
    }

    /// Move a property defined by object literal assigned to `.prototype`.
    ///
    /// ```text
    ///     Foo.prototype = { propName: function() {}};
    /// ```
    // port: CrossChunkMethodMotion#movePrototypeObjectLiteralProperty
    fn move_prototype_object_literal_property(
        &mut self,
        compiler: &mut AbstractCompiler,
        prop_name: &JsString,
        dest_parent: NodeId,
        function_node: NodeId,
    ) {
        check_state!(
            function_node.is_function(compiler),
            "%s",
            function_node.to_string(compiler)
        );
        let string_key = function_node.get_parent(compiler).unwrap();
        check_state!(
            string_key.is_string_key(compiler),
            "%s",
            string_key.to_string(compiler)
        );
        let prototype_object_literal = string_key.get_parent(compiler).unwrap();
        check_state!(
            prototype_object_literal.is_object_lit(compiler),
            "%s",
            prototype_object_literal.to_string(compiler)
        );
        let assign_node = prototype_object_literal.get_parent(compiler).unwrap();
        check_state!(
            assign_node.is_assign(compiler)
                && prototype_object_literal.is_second_child_of(compiler, Some(assign_node)),
            "%s",
            assign_node.to_string(compiler)
        );
        let owner_dot_prototype_node = assign_node.get_first_child(compiler).unwrap();
        check_state!(
            owner_dot_prototype_node.is_qualified_name(compiler)
                && owner_dot_prototype_node.get_string_ref(compiler) == "prototype",
            "%s",
            owner_dot_prototype_node.to_string(compiler)
        );

        if self.no_stub_functions {
            // Remove the definition from the object literal
            string_key.detach(compiler);
            compiler.report_change_to_enclosing_scope(prototype_object_literal);

            // Prepend definition to new chunk
            // Foo.prototype.propName = function() {};
            let receiver = owner_dot_prototype_node.clone_tree(compiler);
            let type_ = AstFactory::type_node(function_node);
            let owner_dot_prototype_dot_prop_name = self
                .ast_factory
                .create_get_prop(compiler, receiver, prop_name, type_);
            function_node.detach(compiler);
            let definition_statement = self
                .ast_factory
                .create_assign_statement(compiler, owner_dot_prototype_dot_prop_name, function_node)
                .srcref_tree_if_missing(compiler, string_key);
            dest_parent.add_child_to_front(compiler, definition_statement);
            compiler.report_change_to_enclosing_scope(dest_parent);
        } else {
            let stub_id = self.id_generator(compiler).new_id();
            // { propName: function() {} } => { propName: JSCompiler_stubMethod(0) }
            let stub_call = self.create_stub_call(compiler, function_node, stub_id);
            function_node.replace_with(compiler, stub_call);
            compiler.report_change_to_enclosing_scope(prototype_object_literal);

            // Prepend definition to new chunk
            // Foo.prototype.propName = function() {};
            let receiver = owner_dot_prototype_node.clone_tree(compiler);
            let type_ = AstFactory::type_node(function_node);
            let owner_dot_prototype_dot_prop_name = self
                .ast_factory
                .create_get_prop(compiler, receiver, prop_name, type_);
            let unstub_call = self.create_unstub_call(compiler, function_node, stub_id);
            let definition_statement = self
                .ast_factory
                .create_assign_statement(compiler, owner_dot_prototype_dot_prop_name, unstub_call)
                .srcref_tree_if_missing(compiler, string_key);
            dest_parent.add_child_to_front(compiler, definition_statement);
            compiler.report_change_to_enclosing_scope(dest_parent);
        }
    }

    /// Move a property defined by assignment to `.prototype` or `.prototype.propName`.
    ///
    /// ```text
    ///     Foo.prototype.propName = function() {};
    /// ```
    // port: CrossChunkMethodMotion#movePrototypeDotMethodAssignment
    fn move_prototype_dot_method_assignment(
        &mut self,
        compiler: &mut AbstractCompiler,
        dest_parent: NodeId,
        function_node: NodeId,
    ) {
        check_state!(
            function_node.is_function(compiler),
            "%s",
            function_node.to_string(compiler)
        );
        let assign_node = function_node.get_parent(compiler).unwrap();
        check_state!(
            assign_node.is_assign(compiler)
                && function_node.is_second_child_of(compiler, Some(assign_node)),
            "%s",
            assign_node.to_string(compiler)
        );
        let definition_statement = assign_node.get_parent(compiler).unwrap();
        check_state!(
            definition_statement.is_expr_result(compiler),
            "%s",
            assign_node.to_string(compiler)
        );

        if self.no_stub_functions {
            // Remove the definition statement from its current location
            let assign_statement_parent = definition_statement.get_parent(compiler).unwrap();
            definition_statement.detach(compiler);
            compiler.report_change_to_enclosing_scope(assign_statement_parent);

            // Prepend definition to new chunk
            // Foo.prototype.propName = function() {};
            dest_parent.add_child_to_front(compiler, definition_statement);
            compiler.report_change_to_enclosing_scope(dest_parent);
        } else {
            let stub_id = self.id_generator(compiler).new_id();

            // replace function definition with temporary placeholder so we can clone the whole
            // assignment statement without cloning the function definition itself.
            let original_definition_placeholder = self.ast_factory.create_empty(compiler);
            function_node.replace_with(compiler, original_definition_placeholder);
            let new_definition_statement = definition_statement.clone_tree(compiler);
            let new_definition_placeholder = new_definition_statement // EXPR_RESULT
                .get_only_child(compiler) // ASSIGN
                .get_last_child(compiler) // EMPTY RHS node
                .unwrap();

            // convert original assignment statement to
            // owner.prototype.propName = JSCompiler_stubMethod(0);
            let stub_call = self.create_stub_call(compiler, function_node, stub_id);
            original_definition_placeholder.replace_with(compiler, stub_call);
            compiler.report_change_to_enclosing_scope(definition_statement);

            // Prepend new definition to new chunk
            // Foo.prototype.propName = JSCompiler_unstubMethod(0, function() {});
            let unstub_call = self.create_unstub_call(compiler, function_node, stub_id);
            new_definition_placeholder.replace_with(compiler, unstub_call);
            dest_parent.add_child_to_front(compiler, new_definition_statement);
            compiler.report_change_to_enclosing_scope(dest_parent);
        }
    }

    /// Move a property defined by assignment to `.prototype` or `.prototype.propName`.
    ///
    /// ```text
    ///     Foo.prototype = { propName() {}};
    /// ```
    // port: CrossChunkMethodMotion#movePrototypeObjectLiteralMethodShorthand
    fn move_prototype_object_literal_method_shorthand(
        &mut self,
        compiler: &mut AbstractCompiler,
        prop_name: &JsString,
        dest_parent: NodeId,
        function_node: NodeId,
    ) {
        check_state!(
            function_node.is_function(compiler),
            "%s",
            function_node.to_string(compiler)
        );
        let member_function_def = function_node.get_parent(compiler).unwrap();
        check_state!(
            member_function_def.is_member_function_def(compiler),
            "%s",
            member_function_def.to_string(compiler)
        );
        let prototype_object_literal = member_function_def.get_parent(compiler).unwrap();
        check_state!(
            prototype_object_literal.is_object_lit(compiler),
            "%s",
            prototype_object_literal.to_string(compiler)
        );
        let assign_node = prototype_object_literal.get_parent(compiler).unwrap();
        check_state!(
            assign_node.is_assign(compiler)
                && prototype_object_literal.is_second_child_of(compiler, Some(assign_node)),
            "%s",
            assign_node.to_string(compiler)
        );
        let owner_dot_prototype_node = assign_node.get_first_child(compiler).unwrap();
        check_state!(
            owner_dot_prototype_node.is_qualified_name(compiler)
                && owner_dot_prototype_node.get_string_ref(compiler) == "prototype",
            "%s",
            owner_dot_prototype_node.to_string(compiler)
        );
        let original_script =
            NodeUtil::get_enclosing_script(compiler, member_function_def).unwrap();

        if self.no_stub_functions {
            // Remove the definition from the object literal
            member_function_def.detach(compiler);
            compiler.report_change_to_enclosing_scope(prototype_object_literal);

            // Prepend definition to new chunk
            // Foo.prototype.propName = function() {};
            let receiver = owner_dot_prototype_node.clone_tree(compiler);
            let type_ = AstFactory::type_node(function_node);
            let owner_dot_prototype_dot_prop_name = self
                .ast_factory
                .create_get_prop(compiler, receiver, prop_name, type_);
            let function_node = function_node.detach(compiler);
            let definition_statement = self
                .ast_factory
                .create_assign_statement(compiler, owner_dot_prototype_dot_prop_name, function_node)
                .srcref_tree_if_missing(compiler, member_function_def);
            dest_parent.add_child_to_front(compiler, definition_statement);
            let features = NodeUtil::get_feature_set_of_script(compiler, original_script).unwrap();
            NodeUtil::add_features_to_script(compiler, dest_parent, features);
            compiler.report_change_to_enclosing_scope(dest_parent);
        } else {
            let stub_id = self.id_generator(compiler).new_id();
            // { propName() {} } => { propName: JSCompiler_stubMethod(0) }
            let stub_call = self.create_stub_call(compiler, function_node, stub_id);
            let string_key = self
                .ast_factory
                .create_string_key(compiler, prop_name, stub_call);
            member_function_def.replace_with(compiler, string_key);
            compiler.report_change_to_enclosing_scope(prototype_object_literal);

            // Prepend definition to new chunk
            // Foo.prototype.propName = function() {};
            let receiver = owner_dot_prototype_node.clone_tree(compiler);
            let type_ = AstFactory::type_node(function_node);
            let owner_dot_prototype_dot_prop_name = self
                .ast_factory
                .create_get_prop(compiler, receiver, prop_name, type_);
            let detached = function_node.detach(compiler);
            let unstub_call = self.create_unstub_call(compiler, detached, stub_id);
            let definition_statement = self
                .ast_factory
                .create_assign_statement(compiler, owner_dot_prototype_dot_prop_name, unstub_call)
                .srcref_tree_if_missing(compiler, member_function_def);
            dest_parent.add_child_to_front(compiler, definition_statement);
            let features = NodeUtil::get_feature_set_of_script(compiler, original_script).unwrap();
            NodeUtil::add_features_to_script(compiler, dest_parent, features);

            compiler.report_change_to_enclosing_scope(dest_parent);
        }
    }

    /// Returns a new Node to be used as the stub definition for a method.
    ///
    /// @param original_definition function Node whose definition is being stubbed
    /// @param stub_id ID to use for stubbing and unstubbing
    /// @return a Node that looks like `JSCompiler_stubMethod(0)`
    // port: CrossChunkMethodMotion#createStubCall
    fn create_stub_call(
        &self,
        compiler: &mut AbstractCompiler,
        original_definition: NodeId,
        stub_id: i32,
    ) -> NodeId {
        // We can't look up the type of the stub creating method, because we add its
        // definition after type checking.
        let callee = self
            .ast_factory
            .create_name_with_unknown_type(compiler, Self::STUB_METHOD_NAME);
        let type_ = AstFactory::type_node(original_definition);
        let id = self.ast_factory.create_number(compiler, f64::from(stub_id));
        self.ast_factory
            .create_call(compiler, callee, type_, &[id])
            .srcref_tree_if_missing(compiler, original_definition)
    }

    /// Returns a new Node to be used as the stub definition for a method.
    ///
    /// @param function_node actual function definition to be attached. Must be detached now.
    /// @param stub_id ID to use for stubbing and unstubbing
    /// @return a Node that looks like `JSCompiler_unstubMethod(0, function() {})`
    // port: CrossChunkMethodMotion#createUnstubCall
    fn create_unstub_call(
        &self,
        compiler: &mut AbstractCompiler,
        function_node: NodeId,
        stub_id: i32,
    ) -> NodeId {
        // We can't look up the type of the stub creating method, because we add its
        // definition after type checking.
        let callee = self
            .ast_factory
            .create_name_with_unknown_type(compiler, Self::UNSTUB_METHOD_NAME);
        let type_ = AstFactory::type_node(function_node);
        let id = self.ast_factory.create_number(compiler, f64::from(stub_id));
        self.ast_factory
            .create_call(compiler, callee, type_, &[id, function_node])
            .srcref_tree_if_missing(compiler, function_node)
    }

    /// If possible, move a class instance member function definition to the deepest chunk common
    /// to all uses of the method.
    ///
    /// @param name_info information about all definitions of the given property name
    /// @param deepest_common_chunk_ref all uses of the method are either in this chunk or in
    ///     chunks that depend on it
    /// @param class_member_function definition of the method within its class body
    // port: CrossChunkMethodMotion#tryToMoveMemberFunction
    fn try_to_move_member_function(
        &mut self,
        compiler: &mut AbstractCompiler,
        name_info: NameInfoId,
        deepest_common_chunk_ref: &JSChunk,
        class_member_function: usize,
    ) {
        // We should only move a property across chunks if:
        // 1) We can move it deeper in the chunk graph,
        // 2) and it's a normal member function, and not a GETTER_DEF or a SETTER_DEF, or
        //    or the class constructor.
        // 3) and it does not refer to `super`, which would be invalid outside of the class.
        // 4) and the class is available in the global scope.
        // 5) and it is not private and does not refer to a private name, which would also be
        //    invalid outside of the class.
        let info = self.analyzer.get_name_info(name_info);
        let Symbol::ClassMemberFunction(member) = &info.get_declarations()[class_member_function]
        else {
            unreachable!()
        };
        let root_var = member.get_root_var();
        let Some(root_var) = root_var.and_then(|root_var| root_var.global_var()) else {
            return;
        };

        let definition_node = member.get_definition_node();

        // Only attempt to move normal member functions.
        // A getter or setter cannot be as easily defined outside of the class to which it
        // belongs.
        if !definition_node.is_member_function_def(compiler) {
            return;
        }

        if NodeUtil::is_es6_constructor_member_function_def(compiler, definition_node) {
            // Constructor functions cannot be moved.
            return;
        }

        if info.references_super() || NodeUtil::references_private_name(compiler, definition_node) {
            // Do not move methods containing `super`, because it doesn't work outside of a
            // class method or object literal method. Private methods and methods containing a
            // private name are valid only inside the class body.
            return;
        }

        if compiler
            .get_chunk_graph()
            .unwrap()
            .depends_on(deepest_common_chunk_ref, member.get_chunk().unwrap())
        {
            if Self::has_unmovable_redeclaration(&self.analyzer, name_info, class_member_function) {
                // If it has been redeclared on the same object, skip it.
                return;
            }

            let destination_parent =
                compiler.get_node_for_code_insertion(Some(deepest_common_chunk_ref));
            self.mutated = true;
            let class_name_node = root_var.get_name_node(compiler).unwrap();
            if self.no_stub_functions {
                self.move_class_instance_method_without_stub(
                    compiler,
                    class_name_node,
                    definition_node,
                    destination_parent,
                );
            } else {
                self.move_class_instance_method_with_stub(
                    compiler,
                    class_name_node,
                    definition_node,
                    destination_parent,
                );
            }
        }
    }

    // port: CrossChunkMethodMotion#moveClassInstanceMethodWithoutStub
    fn move_class_instance_method_without_stub(
        &mut self,
        compiler: &mut AbstractCompiler,
        class_name_node: NodeId,
        method_definition: NodeId,
        destination_parent: NodeId,
    ) {
        check_argument!(
            method_definition.is_member_function_def(compiler),
            "%s",
            method_definition.to_string(compiler)
        );
        let class_members = check_not_null!(method_definition.get_parent(compiler));
        check_state!(
            class_members.is_class_members(compiler),
            "%s",
            class_members.to_string(compiler)
        );
        let class_node = class_members.get_parent(compiler).unwrap();
        check_state!(
            class_node.is_class(compiler),
            "%s",
            class_node.to_string(compiler)
        );
        let original_script = NodeUtil::get_enclosing_script(compiler, method_definition).unwrap();

        method_definition.detach(compiler);
        compiler.report_change_to_enclosing_scope(class_members);

        // ClassName.prototype.propertyName = function() {};
        let function_node = method_definition.get_only_child(compiler);
        let cloned_name_node = class_name_node
            .clone_node(compiler)
            .copy_type_from(compiler, class_node);
        let prototype_access = self
            .ast_factory
            .create_prototype_access(compiler, cloned_name_node);
        let property_name = method_definition.get_string(compiler);
        let type_ = AstFactory::type_node(function_node);
        let class_name_dot_prototype_dot_prop_name =
            self.ast_factory
                .create_get_prop(compiler, prototype_access, &property_name, type_);
        function_node.detach(compiler);
        let definition_statement_node = self
            .ast_factory
            .create_assign_statement(
                compiler,
                class_name_dot_prototype_dot_prop_name,
                function_node,
            )
            .srcref_tree_if_missing(compiler, method_definition);
        destination_parent.add_child_to_front(compiler, definition_statement_node);
        let features = NodeUtil::get_feature_set_of_script(compiler, original_script).unwrap();
        NodeUtil::add_features_to_script(compiler, destination_parent, features);
        compiler.report_change_to_enclosing_scope(destination_parent);
    }

    // port: CrossChunkMethodMotion#moveClassInstanceMethodWithStub
    fn move_class_instance_method_with_stub(
        &mut self,
        compiler: &mut AbstractCompiler,
        class_name_node: NodeId,
        method_definition: NodeId,
        destination_parent: NodeId,
    ) {
        check_argument!(
            method_definition.is_member_function_def(compiler),
            "%s",
            method_definition.to_string(compiler)
        );
        let class_members = check_not_null!(method_definition.get_parent(compiler));
        check_state!(
            class_members.is_class_members(compiler),
            "%s",
            class_members.to_string(compiler)
        );
        let class_node = class_members.get_parent(compiler).unwrap();
        check_state!(
            class_node.is_class(compiler),
            "%s",
            class_node.to_string(compiler)
        );

        let stub_id = self.id_generator(compiler).new_id();

        // Put a stub definition after the class
        // ClassName.prototype.propertyName = JSCompiler_stubMethod(id);
        let cloned_name_node = class_name_node
            .clone_node(compiler)
            .copy_type_from(compiler, class_node);
        let prototype_access = self
            .ast_factory
            .create_prototype_access(compiler, cloned_name_node);
        let property_name = method_definition.get_string(compiler);
        let type_ = AstFactory::type_node(method_definition);
        let class_name_dot_prototype_dot_prop_name =
            self.ast_factory
                .create_get_prop(compiler, prototype_access, &property_name, type_);
        let stub_call = self.create_stub_call(compiler, method_definition, stub_id);
        let stub_definition_statement = self
            .ast_factory
            .create_assign_statement(compiler, class_name_dot_prototype_dot_prop_name, stub_call)
            .srcref_tree_if_missing(compiler, method_definition);
        let class_defining_statement =
            NodeUtil::get_enclosing_statement(compiler, class_members).unwrap();
        stub_definition_statement.insert_after(compiler, class_defining_statement);

        let original_script = NodeUtil::get_enclosing_script(compiler, method_definition).unwrap();

        // remove the definition from the class
        method_definition.detach(compiler);

        compiler.report_change_to_enclosing_scope(class_members);

        // Prepend unstub definition to the new location.
        // ClassName.prototype.propertyName = JSCompiler_unstubMethod(id, function(...) {...});
        let class_name_dot_prototype_dot_prop_name2 =
            class_name_dot_prototype_dot_prop_name.clone_tree(compiler);
        let function_node = method_definition.get_only_child(compiler);
        function_node.detach(compiler);
        let unstub_call = self.create_unstub_call(compiler, function_node, stub_id);
        let statement_node = self
            .ast_factory
            .create_assign_statement(
                compiler,
                class_name_dot_prototype_dot_prop_name2,
                unstub_call,
            )
            .srcref_tree_if_missing(compiler, method_definition);
        destination_parent.add_child_to_front(compiler, statement_node);
        let features = NodeUtil::get_feature_set_of_script(compiler, original_script).unwrap();
        NodeUtil::add_features_to_script(compiler, destination_parent, features);
        compiler.report_change_to_enclosing_scope(destination_parent);
    }

    /// Java's `prop` is a declaration of `nameInfo` (identity compare = index compare).
    // port: CrossChunkMethodMotion#hasUnmovableRedeclaration
    pub fn has_unmovable_redeclaration(
        analyzer: &AnalyzePrototypeProperties,
        name_info: NameInfoId,
        prop: usize,
    ) -> bool {
        let declarations = analyzer.get_name_info(name_info).get_declarations();
        let prop_symbol = &declarations[prop];
        for (other_index, symbol) in declarations.iter().enumerate() {
            if symbol.is_property() {
                let other_prop = symbol;
                // It is possible to do better here if the dependencies are well defined
                // but redefinitions are usually in optional chunks so it isn't likely
                // worth the effort to check.
                if prop != other_index
                    && prop_symbol.get_root_var() == other_prop.get_root_var()
                    && prop_symbol.get_chunk() != other_prop.get_chunk()
                {
                    return true;
                }
            }
        }
        false
    }
    /// Rust-only (performance divergence): fast read-only `&Ast` pre-scan verifying whether any
    /// non-leaf chunk defines a global prototype method or global class instance method AND
    /// verifying that `NULL_COMMON_CHUNK_ERROR` cannot fire (unique depth-0 root chunk and every
    /// script belongs to a chunk). Returns `true` only when the pass is guaranteed to be a no-op.
    fn can_skip_prescan(compiler: &mut AbstractCompiler, root: NodeId) -> bool {
        if !root.is_root(compiler) {
            return false;
        }
        let graph = compiler.get_chunk_graph().unwrap();
        // Verify unique depth-0 root chunk so every pair of chunks has a non-null deepest common
        // dependency (`NULL_COMMON_CHUNK_ERROR` can never fire).
        if !graph
            .replay_fields()
            .chunks_by_depth
            .first()
            .is_some_and(|depth0| depth0.len() == 1)
        {
            return false;
        }

        let chunks = graph.get_all_chunks();
        let populated: Vec<bool> = chunks.iter().map(|c| !c.get_inputs().is_empty()).collect();
        let mut has_populated_dependent = vec![false; chunks.len()];
        for (ci, c) in chunks.iter().enumerate() {
            for (di, d) in chunks.iter().enumerate() {
                if populated[di] && ci != di && graph.depends_on(d, c) {
                    has_populated_dependent[ci] = true;
                    break;
                }
            }
        }

        // Verify every script under `root` has a chunk (so no `None` chunk edge enters the symbol
        // graph) and collect scripts in non-leaf chunks.
        let mut non_leaf_scripts: Vec<NodeId> = Vec::new();
        let mut non_leaf_chars = 0usize;
        let mut script = root.get_first_child(compiler);
        while let Some(s) = script {
            if !s.is_script(compiler) {
                return false;
            }
            let Some(input_id) = NodeUtil::get_input_id(compiler, s) else {
                return false;
            };
            let Some(chunk) = compiler
                .get_input(&input_id)
                .and_then(CompilerInput::get_chunk)
            else {
                return false;
            };
            if has_populated_dependent[chunk.get_index() as usize] {
                non_leaf_chars =
                    non_leaf_chars.saturating_add(s.get_length(compiler).max(0) as usize);
                non_leaf_scripts.push(s);
            }
            script = s.get_next(compiler);
        }
        if non_leaf_scripts.is_empty() {
            return true;
        }

        // `AnalyzePrototypeProperties` traverses `root` only (not `externs`), so `root_var` can
        // only be global if its spelling is declared in `root`'s global syntactic scope.
        let mut scope_creator = SyntacticScopeCreator::new();
        let global_scope = scope_creator.create_scope(compiler, root, None);
        let symbols = global_scope.get_all_symbols(compiler);
        if symbols.is_empty() {
            return true;
        }
        let mut global_var_names: LookupSet<JsString> = LookupSet::with_capacity(symbols.len());
        for var in symbols {
            global_var_names.insert(var.get_name(compiler));
        }

        let ast: &Ast = compiler;
        let node_is_candidate = |ast: &Ast, n: NodeId| -> bool {
            match n.get_token(ast) {
                Token::GETPROP => {
                    if n.get_string_ref(ast) != "prototype" || !n.is_qualified_name(ast) {
                        return false;
                    }
                    let root_name = NodeUtil::get_root_of_qualified_name(ast, n);
                    if !root_name.is_name(ast)
                        || !global_var_names.contains(root_name.get_string_ref(ast))
                    {
                        return false;
                    }
                    let Some(parent) = n.get_parent(ast) else {
                        return false;
                    };
                    match parent.get_token(ast) {
                        Token::GETPROP => {
                            let Some(gp) = parent.get_parent(ast) else {
                                return false;
                            };
                            let Some(ggp) = gp.get_parent(ast) else {
                                return false;
                            };
                            NodeUtil::is_expr_assign(ast, ggp)
                                && NodeUtil::is_name_decl_or_simple_assign_lhs(ast, parent, gp)
                                && gp.get_second_child(ast).is_some_and(|v| v.is_function(ast))
                        }
                        Token::ASSIGN => {
                            if parent.get_first_child(ast) != Some(n) {
                                return false;
                            }
                            let Some(obj) = parent
                                .get_second_child(ast)
                                .filter(|o| o.is_object_lit(ast))
                            else {
                                return false;
                            };
                            let mut key = obj.get_first_child(ast);
                            while let Some(k) = key {
                                if !k.is_quoted_string_key(ast)
                                    && !k.is_computed_prop(ast)
                                    && !k.is_getter_def(ast)
                                    && !k.is_setter_def(ast)
                                    && k.get_first_child(ast).is_some_and(|v| v.is_function(ast))
                                {
                                    return true;
                                }
                                key = k.get_next(ast);
                            }
                            false
                        }
                        _ => false,
                    }
                }
                Token::CLASS => {
                    let Some(class_name) = NodeUtil::get_name_node(ast, n) else {
                        return false;
                    };
                    if !class_name.is_name(ast)
                        || !global_var_names.contains(class_name.get_string_ref(ast))
                    {
                        return false;
                    }
                    let Some(class_members) = n.get_last_child(ast) else {
                        return false;
                    };
                    let mut member = class_members.get_first_child(ast);
                    while let Some(m) = member {
                        if m.is_member_function_def(ast)
                            && !m.is_static_member(ast)
                            && !NodeUtil::is_es6_constructor_member_function_def(ast, m)
                        {
                            return true;
                        }
                        member = m.get_next(ast);
                    }
                    false
                }
                _ => false,
            }
        };

        if non_leaf_chars >= CCMM_PARALLEL_MIN_CHARS {
            let mut work_units: Vec<PrescanUnit> = Vec::new();
            for &s in &non_leaf_scripts {
                let container = s
                    .get_first_child(ast)
                    .filter(|c| c.is_module_body(ast))
                    .unwrap_or(s);
                if push_prescan_siblings(
                    ast,
                    container.get_first_child(ast),
                    0,
                    &mut work_units,
                    &node_is_candidate,
                ) {
                    return false;
                }
            }
            let threads = parallel_parse::parallel_thread_count_for_chars(
                work_units.len(),
                4,
                non_leaf_chars,
                500_000,
                8,
            );
            if threads >= 2 {
                let found = AtomicBool::new(false);
                let found_ref = &found;
                parallel_parse::run_scoped_for_each(
                    "ccmm-prescan",
                    threads,
                    &work_units,
                    |_idx, &unit| {
                        if found_ref.load(Ordering::Relaxed) {
                            return;
                        }
                        let mut cur = Some(unit.first);
                        for _ in 0..unit.count {
                            let Some(start) = cur else {
                                break;
                            };
                            if subtree_has_movable_method_candidate(ast, start, &node_is_candidate)
                            {
                                found_ref.store(true, Ordering::Relaxed);
                                return;
                            }
                            if found_ref.load(Ordering::Relaxed) {
                                return;
                            }
                            cur = start.get_next(ast);
                        }
                    },
                );
                return !found.load(Ordering::Relaxed);
            }
        }

        for &s in &non_leaf_scripts {
            if subtree_has_movable_method_candidate(ast, s, &node_is_candidate) {
                return false;
            }
        }
        true
    }
}

impl CompilerPass for CrossChunkMethodMotion {
    // port: CrossChunkMethodMotion#process
    fn process(&mut self, compiler: &mut AbstractCompiler, extern_root: NodeId, root: NodeId) {
        check_state!(compiler.get_life_cycle_stage().is_normalized());
        self.mutated = false;
        // If there are < 2 chunks, then we will never move anything,
        // so we're done.
        // Rust-only (performance divergence): ignore empty chunks (such as the empty `$weak$`
        // chunk) — with at most one populated chunk, every declaration and reference shares that
        // chunk so no method can move deeper.
        let graph = compiler.get_chunk_graph().unwrap();
        let populated_chunks = graph
            .get_all_chunks()
            .iter()
            .filter(|chunk| !chunk.get_inputs().is_empty())
            .count();
        if graph.get_chunk_count() > 1 && populated_chunks > 1 {
            let mode = *CCMM_PRESCAN_MODE;
            let would_skip = mode != CcmmPrescanMode::Off && Self::can_skip_prescan(compiler, root);
            if would_skip && mode != CcmmPrescanMode::Verify {
                return;
            }
            let errors_before = compiler.get_errors().len();
            let ids_before = self.id_generator(compiler).has_generated_any_ids();
            self.analyzer.process(compiler, extern_root, root);
            let all_name_info = self.analyzer.get_all_name_info();
            self.move_methods(compiler, all_name_info);
            if mode == CcmmPrescanMode::Verify && would_skip {
                assert!(
                    !self.mutated
                        && compiler.get_errors().len() == errors_before
                        && self.id_generator(compiler).has_generated_any_ids() == ids_before,
                    "CLOSURE_RS_CCMM_PRESCAN=verify: prescan skipped CCMM but pass had observable effects"
                );
            }
        }
    }
}
