/*
 * Copyright 2004 The Closure Compiler Authors.
 * Copyright 2015 The Closure Compiler Authors.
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
//   src/com/google/javascript/jscomp/CheckJSDoc.java,
//   src/com/google/javascript/jscomp/NodeTraversal.java.

#![allow(
    clippy::collapsible_match,
    clippy::if_same_then_else,
    clippy::nonminimal_bool
)] // Retain Java control flow.
use crate::{
    abstract_compiler::AbstractCompiler,
    closure_rewrite_module::ClosureRewriteModule,
    coding_convention::CodingConvention,
    compiler_pass::CompilerPass,
    diagnostic_type::DiagnosticType,
    js_error::JSError,
    node_traversal::{Callback, NodeTraversal},
    node_util::NodeUtil,
    type_check::ILLEGAL_IMPLICIT_CAST,
};
use closure_parsing::parser::trees::comment;
use closure_rhino::{
    check_state,
    java_lang::pattern::Pattern,
    js_string::JsString,
    js_type_expression::JSTypeExpression,
    jsdoc_info::JSDocInfo,
    node::{Ast, NodeId},
    token::Token,
};
use std::sync::{Arc, LazyLock};

// port: CheckJSDoc#MISPLACED_MSG_ANNOTATION
pub static MISPLACED_MSG_ANNOTATION: DiagnosticType = DiagnosticType::disabled(
    "JSC_MISPLACED_MSG_ANNOTATION",
    "Misplaced message annotation. @desc, @meaning, and @alternateMessageId annotations should be only on message nodes.\nMessage constants must be prefixed with 'MSG_'.",
);

// port: CheckJSDoc#MISPLACED_ANNOTATION
pub static MISPLACED_ANNOTATION: DiagnosticType =
    DiagnosticType::warning("JSC_MISPLACED_ANNOTATION", "Misplaced {0} annotation. {1}");

// port: CheckJSDoc#MISPLACED_TS_TYPE_ANNOTATION
pub static MISPLACED_TS_TYPE_ANNOTATION: DiagnosticType = DiagnosticType::warning(
    "JSC_MISPLACED_TS_TYPE_ANNOTATION",
    "Misplaced @tsType annotation. {0}",
);

// port: CheckJSDoc#ANNOTATION_DEPRECATED
pub static ANNOTATION_DEPRECATED: DiagnosticType = DiagnosticType::warning(
    "JSC_ANNOTATION_DEPRECATED",
    "The {0} annotation is deprecated. {1}",
);

// port: CheckJSDoc#DISALLOWED_MEMBER_JSDOC
pub static DISALLOWED_MEMBER_JSDOC: DiagnosticType = DiagnosticType::warning(
    "JSC_DISALLOWED_MEMBER_JSDOC",
    "Class level JSDocs (@interface, @extends, etc.) are not allowed on class members",
);

// port: CheckJSDoc#ARROW_FUNCTION_AS_CONSTRUCTOR
pub static ARROW_FUNCTION_AS_CONSTRUCTOR: DiagnosticType = DiagnosticType::error(
    "JSC_ARROW_FUNCTION_AS_CONSTRUCTOR",
    "Arrow functions cannot be used as constructors",
);

// port: CheckJSDoc#BAD_REST_PARAMETER_ANNOTATION
pub static BAD_REST_PARAMETER_ANNOTATION: DiagnosticType = DiagnosticType::warning(
    "JSC_BAD_REST_PARAMETER_ANNOTATION",
    "Missing \"...\" in type annotation for rest parameter.",
);

// port: CheckJSDoc#DEFAULT_PARAM_MUST_BE_MARKED_OPTIONAL
pub static DEFAULT_PARAM_MUST_BE_MARKED_OPTIONAL: DiagnosticType = DiagnosticType::error(
    "JSC_DEFAULT_PARAM_MUST_BE_MARKED_OPTIONAL",
    "Inline JSDoc on default parameters must be marked as optional",
);

// port: CheckJSDoc#INVALID_NO_SIDE_EFFECT_ANNOTATION
pub static INVALID_NO_SIDE_EFFECT_ANNOTATION: DiagnosticType = DiagnosticType::error(
    "JSC_INVALID_NO_SIDE_EFFECT_ANNOTATION",
    "@nosideeffects may only appear in externs files.",
);

// port: CheckJSDoc#INVALID_MODIFIES_ANNOTATION
pub static INVALID_MODIFIES_ANNOTATION: DiagnosticType = DiagnosticType::error(
    "JSC_INVALID_MODIFIES_ANNOTATION",
    "@modifies may only appear in externs files.",
);

// port: CheckJSDoc#INVALID_DEFINE_ON_LET
pub static INVALID_DEFINE_ON_LET: DiagnosticType = DiagnosticType::error(
    "JSC_INVALID_DEFINE_ON_LET",
    "variables annotated with @define may only be declared with VARs, ASSIGNs, or CONSTs",
);

// port: CheckJSDoc#MISPLACED_SUPPRESS
pub static MISPLACED_SUPPRESS: DiagnosticType = DiagnosticType::warning(
    "JSC_MISPLACED_SUPPRESS",
    "@suppress annotation not allowed here. See https://github.com/google/closure-compiler/wiki/@suppress-annotations",
);

// port: CheckJSDoc#JSDOC_IN_BLOCK_COMMENT
pub static JSDOC_IN_BLOCK_COMMENT: DiagnosticType = DiagnosticType::warning(
    "JSC_JSDOC_IN_BLOCK_COMMENT",
    "Non-JSDoc comment has annotations. Did you mean to start it with '/**'?",
);

// port: CheckJSDoc#JSDOC_ON_RETURN
pub static JSDOC_ON_RETURN: DiagnosticType = DiagnosticType::warning(
    "JSC_JSDOC_ON_RETURN",
    "JSDoc annotations are not supported on return.",
);

// port: CheckJSDoc#COMMENT_PATTERN
static COMMENT_PATTERN: LazyLock<Pattern> =
    LazyLock::new(|| Pattern::compile("(/|(\n[ \t]*))\\*[ \t]*@[a-zA-Z]+[ \t\n{]"));

/// Checks for misplaced, misused or deprecated JSDoc annotations.
pub struct CheckJSDoc {
    in_externs: bool,
    /// Rust-only (performance divergence): reused buffers so `visit_node_readonly` borrows
    /// `&Ast` and `&JSDocInfo` without `Arc::clone`.
    pending_errors: Vec<JSError>,
    pending_rewrites: Vec<(NodeId, JsString)>,
}

impl CheckJSDoc {
    // port: CheckJSDoc#CheckJSDoc
    pub fn new() -> Self {
        Self {
            in_externs: false,
            pending_errors: Vec::new(),
            pending_rewrites: Vec::new(),
        }
    }

    // port: CheckJSDoc#checkJsDocInBlockComments
    /// Checks for block comments (e.g. starting with /*) that look like they are JsDoc, and thus
    /// should start with /**.
    fn check_js_doc_in_block_comments(compiler: &mut AbstractCompiler, file_name: &str) {
        if !compiler.get_options().preserves_detailed_source_info() {
            // Comments only available if preservesDetailedSourceInfo is true.
            return;
        }

        let mut errors = Vec::new();
        for comment in compiler.get_comments(file_name).unwrap() {
            if comment.type_ == comment::Type::BLOCK
                && COMMENT_PATTERN.matcher(&comment.value.to_string()).find()
            {
                errors.push(JSError::make_with_source_location(
                    file_name,
                    comment.location.start.line + 1,
                    comment.location.start.column,
                    &JSDOC_IN_BLOCK_COMMENT,
                    &[],
                ));
            }
        }
        for error in errors {
            compiler.report(error);
        }
    }

    // port: CheckJSDoc#validateSuppress
    fn validate_suppress(ast: &Ast, n: NodeId, info: &JSDocInfo, errors: &mut Vec<JSError>) {
        if info.get_suppressions().is_empty() {
            return;
        }
        match n.get_token(ast) {
            Token::FUNCTION
            | Token::CLASS
            | Token::VAR
            | Token::LET
            | Token::CONST
            | Token::SCRIPT
            | Token::MEMBER_FUNCTION_DEF
            | Token::GETTER_DEF
            | Token::SETTER_DEF
            | Token::MEMBER_FIELD_DEF
            | Token::COMPUTED_FIELD_DEF => {
                // Suppressions are always valid here.
                return;
            }
            Token::COMPUTED_PROP => {
                if n.get_last_child(ast).unwrap().is_function(ast) {
                    return; // Suppressions are valid on computed properties that declare functions.
                }
            }
            Token::STRING_KEY => {
                if n.get_parent(ast).unwrap().is_object_lit(ast) {
                    return;
                }
            }
            Token::WITH => {
                if Self::contains_only_suppression_for(info, "with") {
                    return;
                }
            }
            _ => {}
        }
        if Self::contains_only_suppression_for(info, "missingRequire") {
            return;
        }
        if n.get_parent(ast).unwrap().is_expr_result(ast) {
            return;
        }
        errors.push(JSError::make(ast, n, &MISPLACED_SUPPRESS, &[]));
    }

    // port: CheckJSDoc#containsOnlySuppressionFor
    fn contains_only_suppression_for(jsdoc: &JSDocInfo, allowed_suppression: &str) -> bool {
        let suppressions = jsdoc.get_suppressions();
        suppressions.len() == 1 && *suppressions.iter().next().unwrap() == allowed_suppression
    }

    // port: CheckJSDoc#validateTypedefs
    fn validate_typedefs(
        ast: &Ast,
        coding_convention: &dyn CodingConvention,
        n: NodeId,
        info: &JSDocInfo,
        errors: &mut Vec<JSError>,
    ) {
        if !info.has_typedef_type() {
            return;
        }
        if Self::is_class_decl(ast, coding_convention, n) {
            Self::report_misplaced(
                ast,
                n,
                "typedef",
                "@typedef is not allowed on a class declaration.",
                errors,
            );
            return;
        }
        let lvalue = if NodeUtil::is_name_declaration(ast, Some(n)) || n.is_assign(ast) {
            n.get_first_child(ast).unwrap()
        } else {
            n
        };
        if !lvalue.is_qualified_name(ast) {
            Self::report_misplaced(
                ast,
                n,
                "typedef",
                "@typedef is only allowed on qualified name declarations. Did you mean @type?",
                errors,
            );
        } else if Self::is_prototype_or_instance_decl(ast, lvalue) {
            Self::report_misplaced(
                ast,
                n,
                "typedef",
                "@typedef is not allowed on instance or prototype properties. Did you mean @type?",
                errors,
            );
        }
    }

    // port: CheckJSDoc#validateTemplates
    fn validate_templates(
        ast: &Ast,
        coding_convention: &dyn CodingConvention,
        n: NodeId,
        info: &JSDocInfo,
        errors: &mut Vec<JSError>,
    ) {
        if !info.get_template_type_names().is_empty()
            && !info.is_constructor_or_interface()
            && !Self::is_class_decl(ast, coding_convention, n)
            && !info.contains_function_declaration(ast)
            && Self::get_function_decl(ast, n).is_none()
        {
            Self::report_misplaced(
                ast,
                n,
                "template",
                "@template is only allowed in class, constructor, interface, function or method declarations",
                errors,
            );
        }
    }

    // port: CheckJSDoc#getFunctionDecl
    /// Returns the function node associated with the function declaration associated with the
    /// specified node, no null if no such function exists.
    fn get_function_decl(ast: &Ast, n: NodeId) -> Option<NodeId> {
        if n.is_function(ast) {
            return Some(n);
        }
        if n.is_member_function_def(ast) {
            return n.get_first_child(ast);
        }
        if NodeUtil::is_name_declaration(ast, Some(n))
            && n.get_first_first_child(ast).is_some()
            && n.get_first_first_child(ast).unwrap().is_function(ast)
        {
            return n.get_first_first_child(ast);
        }

        if n.is_assign(ast)
            && n.get_first_child(ast).unwrap().is_qualified_name(ast)
            && n.get_last_child(ast).unwrap().is_function(ast)
        {
            return n.get_last_child(ast);
        }

        if n.is_getter_def(ast) || n.is_setter_def(ast) {
            return n.get_first_child(ast);
        }

        if n.is_computed_prop(ast) && n.get_last_child(ast).unwrap().is_function(ast) {
            return n.get_last_child(ast);
        }

        None
    }

    // port: CheckJSDoc#isClassDecl
    fn is_class_decl(ast: &Ast, coding_convention: &dyn CodingConvention, n: NodeId) -> bool {
        Self::is_class(ast, coding_convention, n)
            || (n.is_assign(ast)
                && Self::is_class(ast, coding_convention, n.get_last_child(ast).unwrap()))
            || (NodeUtil::is_name_declaration(ast, Some(n))
                && Self::is_name_initialize_with_class(
                    ast,
                    coding_convention,
                    n.get_first_child(ast),
                ))
            || Self::is_name_initialize_with_class(ast, coding_convention, Some(n))
    }

    // port: CheckJSDoc#isNameInitializeWithClass
    fn is_name_initialize_with_class(
        ast: &Ast,
        coding_convention: &dyn CodingConvention,
        n: Option<NodeId>,
    ) -> bool {
        n.is_some_and(|n| {
            n.is_name(ast)
                && n.has_children(ast)
                && Self::is_class_decl(ast, coding_convention, n.get_first_child(ast).unwrap())
        })
    }

    // port: CheckJSDoc#isClass
    fn is_class(ast: &Ast, coding_convention: &dyn CodingConvention, n: NodeId) -> bool {
        n.is_class(ast) || (n.is_call(ast) && coding_convention.is_class_factory_call(ast, n))
    }

    // port: CheckJSDoc#isPrototypeOrInstanceDecl
    fn is_prototype_or_instance_decl(ast: &Ast, n: NodeId) -> bool {
        if n.is_string_key(ast) {
            return false;
        }
        if NodeUtil::is_prototype_property(ast, n) {
            return true;
        }
        let receiver = NodeUtil::get_root_of_qualified_name(ast, n);
        receiver.is_this(ast) || receiver.is_super(ast)
    }

    // port: CheckJSDoc#validateClassLevelJsDoc
    /// Checks that class-level annotations like @interface/@extends are not used on member
    /// functions.
    fn validate_class_level_js_doc(
        ast: &Ast,
        n: NodeId,
        info: &JSDocInfo,
        errors: &mut Vec<JSError>,
    ) {
        if n.is_member_function_def(ast) && Self::has_class_level_js_doc(info) {
            Self::report(ast, n, &DISALLOWED_MEMBER_JSDOC, &[], errors);
        }
    }

    // port: CheckJSDoc#validateAbstractJsDoc
    fn validate_abstract_js_doc(
        ast: &Ast,
        coding_convention: &dyn CodingConvention,
        n: NodeId,
        info: &JSDocInfo,
        errors: &mut Vec<JSError>,
    ) {
        if !info.is_abstract() {
            return;
        }
        if Self::is_class_decl(ast, coding_convention, n) {
            return;
        }

        // @abstract annotation on a function written as a class field.
        if n.is_get_prop(ast) {
            if !(n.get_first_child(ast).unwrap().is_this(ast) && info.get_return_type().is_some()) {
                Self::report(
                    ast,
                    n,
                    &MISPLACED_ANNOTATION,
                    &[
                        "@abstract",
                        "abstract undeclared methods can only be written as class fields",
                    ],
                    errors,
                );
            } else if !(n.get_parent(ast).unwrap().is_expr_result(ast)
                && n.get_grandparent(ast).unwrap().is_block(ast)
                && n.get_parent(ast)
                    .unwrap()
                    .get_grandparent(ast)
                    .unwrap()
                    .is_function(ast))
            {
                Self::report(
                    ast,
                    n,
                    &MISPLACED_ANNOTATION,
                    &[
                        "@abstract",
                        "abstract methods without an initializer must be declared in a constructor function.",
                    ],
                    errors,
                );
                return;
            }
            return;
        }

        // @abstract annotation on a non-function
        let function_node = Self::get_function_decl(ast, n);
        let Some(function_node) = function_node else {
            Self::report(
                ast,
                n,
                &MISPLACED_ANNOTATION,
                &[
                    "@abstract",
                    "only functions or non-static methods can be abstract",
                ],
                errors,
            );
            return;
        };

        if !info.is_constructor()
            && NodeUtil::get_function_body(ast, function_node).has_children(ast)
        {
            // @abstract annotation on a function with a non-empty body
            Self::report(
                ast,
                n,
                &MISPLACED_ANNOTATION,
                &[
                    "@abstract",
                    "function with a non-empty body cannot be abstract",
                ],
                errors,
            );
            return;
        }

        if NodeUtil::is_es6_constructor_member_function_def(ast, n) {
            // @abstract annotation on an ES6 constructor
            Self::report(
                ast,
                n,
                &MISPLACED_ANNOTATION,
                &["@abstract", "constructors cannot be abstract"],
                errors,
            );
            return;
        }

        if !info.is_constructor()
            && !n.is_member_function_def(ast)
            && !n.is_string_key(ast)
            && !n.is_computed_prop(ast)
            && !n.is_getter_def(ast)
            && !n.is_setter_def(ast)
            && !NodeUtil::is_prototype_method(ast, function_node)
        {
            // @abstract annotation on a non-method (or static method) in ES5
            Self::report(
                ast,
                n,
                &MISPLACED_ANNOTATION,
                &[
                    "@abstract",
                    "only functions or non-static methods can be abstract",
                ],
                errors,
            );
            return;
        }

        if n.is_static_member(ast) {
            // @abstract annotation on a static method in ES6
            Self::report(
                ast,
                n,
                &MISPLACED_ANNOTATION,
                &["@abstract", "static methods cannot be abstract"],
                errors,
            );
        }
    }

    // port: CheckJSDoc#hasClassLevelJsDoc
    fn has_class_level_js_doc(info: &JSDocInfo) -> bool {
        info.is_constructor_or_interface()
            || info.has_base_type()
            || info.get_implemented_interface_count() != 0
            || info.get_extended_interfaces_count() != 0
    }

    // port: CheckJSDoc#validateNoCollapse
    /// Warns when nocollapse annotations are present on nodes which are not eligible for property
    /// collapsing.
    fn validate_no_collapse(ast: &Ast, n: NodeId, info: &JSDocInfo, errors: &mut Vec<JSError>) {
        if !info.is_no_collapse() {
            return;
        }
        if n.is_from_externs(ast) {
            // @nocollapse has no effect in externs
            Self::report_misplaced(
                ast,
                n,
                "nocollapse",
                "This JSDoc has no effect in externs.",
                errors,
            );
            return;
        }
        if NodeUtil::is_prototype_property_declaration(ast, n.get_parent(ast).unwrap())
            || (n.get_parent(ast).unwrap().is_class_members(ast) && !n.is_static_member(ast))
        {
            Self::report_misplaced(
                ast,
                n,
                "nocollapse",
                "This JSDoc has no effect on prototype properties and non-static fields.",
                errors,
            );
        }
        if n.is_assign(ast) {
            let assignee = n.get_first_child(ast).unwrap();
            if assignee.is_qualified_name(ast) {
                let root_of_qname = NodeUtil::get_root_of_qualified_name(ast, assignee);
                if !root_of_qname.is_name(ast) {
                    Self::report_misplaced(
                        ast,
                        n,
                        "nocollapse",
                        "This JSDoc has no effect.",
                        errors,
                    );
                }
            }
        }
    }

    // port: CheckJSDoc#validateFunctionJsDoc
    /// Checks that JSDoc intended for a function is actually attached to a function.
    fn validate_function_js_doc(
        ast: &Ast,
        coding_convention: &dyn CodingConvention,
        n: NodeId,
        info: &JSDocInfo,
        errors: &mut Vec<JSError>,
    ) {
        if info.contains_function_declaration(ast)
            && !info.has_type()
            && !Self::is_js_doc_on_function_node(ast, coding_convention, n, info)
        {
            // This JSDoc should be attached to a FUNCTION node, or an assignment
            // with a function as the RHS, etc.

            Self::report_misplaced(
                ast,
                n,
                "function",
                "This JSDoc is not attached to a function node. Are you missing parentheses?",
                errors,
            );
        }
    }

    // port: CheckJSDoc#isJSDocOnFunctionNode
    /// Whether this node's JSDoc may apply to a function
    ///
    /// This has some false positive cases, to allow for patterns like goog.abstractMethod.
    fn is_js_doc_on_function_node(
        ast: &Ast,
        coding_convention: &dyn CodingConvention,
        n: NodeId,
        info: &JSDocInfo,
    ) -> bool {
        match n.get_token(ast) {
            Token::FUNCTION
            | Token::GETTER_DEF
            | Token::SETTER_DEF
            | Token::MEMBER_FUNCTION_DEF
            | Token::STRING_KEY
            | Token::COMPUTED_PROP
            | Token::EXPORT
            | Token::MEMBER_FIELD_DEF
            | Token::COMPUTED_FIELD_DEF => true,
            Token::GETELEM | Token::GETPROP => {
                if n.get_first_child(ast).unwrap().is_qualified_name(ast) {
                    // assume qualified names may be function declarations
                    return true;
                }
                false
            }
            Token::VAR | Token::LET | Token::CONST | Token::ASSIGN => {
                let lhs = n.get_first_child(ast).unwrap();
                let rhs = NodeUtil::get_r_value_of_l_value(ast, lhs);
                if let Some(rhs) = rhs
                    && Self::is_class(ast, coding_convention, rhs)
                    && !info.is_constructor()
                {
                    return false;
                }

                // TODO(b/124081098): Check that the RHS of the assignment is a
                // function. Note that it can be a FUNCTION node, but it can also be
                // a call to goog.abstractMethod, goog.functions.constant, etc.
                true
            }
            _ => false,
        }
    }

    // port: CheckJSDoc#validateMsgJsDoc
    /// Checks that annotations for messages (`@desc`, `@meaning` and `@alternateMessageId`) are
    /// in the proper place, namely on names starting with MSG_ which indicates they should be
    /// extracted for translation. A later pass checks that the right side is a call to
    /// goog.getMsg.
    fn validate_msg_js_doc(ast: &Ast, n: NodeId, info: &JSDocInfo, errors: &mut Vec<JSError>) {
        let has_non_desc_msg_tag =
            info.get_meaning().is_some() || info.get_alternate_message_id().is_some();

        if has_non_desc_msg_tag
            // Don't error on TS gencode using @desc on a non-message. There's a lot of code that
            // uses @desc as a general purpose "@desc" tag
            || (info.get_description().is_some() && !Self::is_from_ts(ast, n))
        {
            let mut desc_okay = false;
            match n.get_token(ast) {
                Token::ASSIGN | Token::VAR | Token::LET | Token::CONST => {
                    desc_okay = Self::is_valid_msg_name(ast, n.get_first_child(ast).unwrap());
                }
                Token::STRING_KEY => desc_okay = Self::is_valid_msg_name(ast, n),
                Token::GETPROP => {
                    if n.is_from_externs(ast) && n.is_qualified_name(ast) {
                        desc_okay = Self::is_valid_msg_name(ast, n);
                    }
                }
                _ => {}
            }
            if !desc_okay {
                Self::report(ast, n, &MISPLACED_MSG_ANNOTATION, &[], errors);
            }
        }
    }

    // port: CheckJSDoc#isValidMsgName
    /// Returns whether of not the given name is valid target for the result of goog.getMsg
    fn is_valid_msg_name(ast: &Ast, name_node: NodeId) -> bool {
        if name_node.is_name(ast) || name_node.is_string_key(ast) {
            name_node.get_string(ast).starts_with("MSG_")
        } else if name_node.is_qualified_name(ast) {
            name_node.get_string(ast).starts_with("MSG_")
        } else {
            false
        }
    }

    // port: CheckJSDoc#validateTypeAnnotations
    /// Check that JSDoc with a `@type` annotation is in a valid place.
    fn validate_type_annotations(
        ast: &Ast,
        n: NodeId,
        info: &JSDocInfo,
        errors: &mut Vec<JSError>,
    ) {
        if info.has_type() {
            let mut valid = false;
            match n.get_token(ast) {
                // Function declarations are valid
                Token::FUNCTION => valid = NodeUtil::is_function_declaration(ast, n),
                // Object literal properties, catch declarations and variable
                // initializers are valid.
                Token::NAME => valid = Self::is_type_annotation_allowed_for_name(ast, n),
                // allow JSDoc like
                //   function f(/** !Object */ {x}) {}
                //   function f(/** !Array */ [x]) {}
                Token::ARRAY_PATTERN | Token::OBJECT_PATTERN => {
                    valid = n.get_parent(ast).unwrap().is_param_list(ast)
                }
                // Casts, exports, and Object literal properties are valid.
                Token::CAST
                | Token::EXPORT
                | Token::STRING_KEY
                | Token::GETTER_DEF
                | Token::SETTER_DEF
                | Token::MEMBER_FIELD_DEF
                | Token::COMPUTED_FIELD_DEF => valid = true,
                // Declarations are valid iff they only contain simple names
                //   /** @type {number} */ var x = 3; // ok
                //   /** @type {number} */ var {x} = obj; // forbidden
                Token::VAR | Token::LET | Token::CONST => {
                    valid = !NodeUtil::is_destructuring_declaration(ast, n)
                }
                // Property assignments are valid, if at the root of an expression.
                Token::ASSIGN => {
                    let lvalue = n.get_first_child(ast).unwrap();
                    valid = n.get_parent(ast).unwrap().is_expr_result(ast)
                        && (lvalue.is_get_prop(ast)
                            || lvalue.is_get_elem(ast)
                            || lvalue.matches_name(ast, "exports"));
                }
                Token::GETPROP => {
                    valid =
                        n.get_parent(ast).unwrap().is_expr_result(ast) && n.is_qualified_name(ast)
                }
                Token::CALL => valid = info.is_define(),
                _ => {}
            }

            if !valid {
                Self::report_misplaced(
                    ast,
                    n,
                    "type",
                    "Type annotations are not allowed here. Are you missing parentheses?",
                    errors,
                );
            }
        }
    }

    // port: CheckJSDoc#isTypeAnnotationAllowedForName
    /// Is it valid to have a type annotation on the given NAME node?
    fn is_type_annotation_allowed_for_name(ast: &Ast, n: NodeId) -> bool {
        check_state!(n.is_name(ast), "%s", n.to_string(ast));
        // Only allow type annotations on nodes used as an lvalue.
        if !NodeUtil::is_l_value(ast, n) {
            return false;
        }
        // Don't allow JSDoc on a name in an assignment. Simple names should only have JSDoc on them
        // when originally declared.
        let root_target = NodeUtil::get_root_target(ast, n);
        !NodeUtil::is_lhs_of_assign(ast, root_target)
    }

    // port: CheckJSDoc#reportMisplaced
    fn report_misplaced(
        ast: &Ast,
        n: NodeId,
        annotation_name: &str,
        note: &str,
        errors: &mut Vec<JSError>,
    ) {
        errors.push(JSError::make(
            ast,
            n,
            &MISPLACED_ANNOTATION,
            &[annotation_name, note],
        ));
    }

    // port: CheckJSDoc#report
    fn report(
        ast: &Ast,
        n: NodeId,
        type_: &'static DiagnosticType,
        arguments: &[&str],
        errors: &mut Vec<JSError>,
    ) {
        errors.push(JSError::make(ast, n, type_, arguments));
    }

    // port: CheckJSDoc#validateArrowFunction
    /// Check that an arrow function is not annotated with {@constructor}.
    fn validate_arrow_function(ast: &Ast, n: NodeId, errors: &mut Vec<JSError>) {
        if n.is_arrow_function(ast) {
            let info = NodeUtil::get_best_jsdoc_info(ast, n);
            if let Some(info) = info
                && info.is_constructor_or_interface()
            {
                Self::report(ast, n, &ARROW_FUNCTION_AS_CONSTRUCTOR, &[], errors);
            }
        }
    }

    // port: CheckJSDoc#validateRestParameter
    /// Check that a rest parameter has JSDoc marked as variadic.
    fn validate_rest_parameter(ast: &Ast, rest_param: NodeId, errors: &mut Vec<JSError>) {
        if !rest_param.is_rest(ast) || !rest_param.get_parent(ast).unwrap().is_param_list(ast) {
            return;
        }
        let param_list = rest_param.get_parent(ast).unwrap();
        let inline_info = rest_param
            .get_first_child(ast)
            .unwrap()
            .get_jsdoc_info_ref(ast);
        let function_info = NodeUtil::get_best_jsdoc_info(ast, param_list.get_parent(ast).unwrap());
        let param_type_annotation: Option<Arc<JSTypeExpression>> =
            if let Some(inline_info) = inline_info {
                inline_info.get_type()
            } else if let Some(function_info) = &function_info {
                if rest_param.get_first_child(ast).unwrap().is_name(ast) {
                    let param_name = rest_param.get_first_child(ast).unwrap().get_string(ast);
                    function_info.get_parameter_type(param_name)
                } else {
                    // destructuring rest param. use the nth JSDoc parameter if present. the name
                    // will not match
                    let index_of_rest = param_list.get_index_of_child(ast, rest_param);
                    if function_info.get_parameter_count() >= index_of_rest {
                        // JSDocInfo#getParameterType(null) finds no parameter.
                        function_info
                            .get_parameter_name_at(index_of_rest)
                            .and_then(|name| function_info.get_parameter_type(name))
                    } else {
                        None
                    }
                }
            } else {
                None
            };

        if let Some(param_type_annotation) = param_type_annotation
            && param_type_annotation.get_root().get_token(ast) != Token::ITER_REST
        {
            errors.push(JSError::make(
                ast,
                rest_param,
                &BAD_REST_PARAMETER_ANNOTATION,
                &[],
            ));
        }
    }

    // port: CheckJSDoc#validateDefaultValue
    /// Check that a parameter with a default value is marked as optional. TODO(bradfordcsmith):
    /// This is redundant. We shouldn't require it.
    fn validate_default_value(ast: &Ast, n: NodeId, errors: &mut Vec<JSError>) {
        if n.is_default_value(ast) && n.get_parent(ast).unwrap().is_param_list(ast) {
            let target_node = n.get_first_child(ast).unwrap();
            let Some(info) = target_node.get_jsdoc_info_ref(ast) else {
                return;
            };

            let type_expr = info.get_type();
            let Some(type_expr) = type_expr else {
                return;
            };

            let type_node = type_expr.get_root();
            if type_node.get_token(ast) != Token::EQUALS {
                Self::report(
                    ast,
                    type_node,
                    &DEFAULT_PARAM_MUST_BE_MARKED_OPTIONAL,
                    &[],
                    errors,
                );
            }
        }
    }

    // port: CheckJSDoc#validateNoSideEffects
    /// Check that @modifies annotations are only present in externs.
    fn validate_no_side_effects(ast: &Ast, n: NodeId, info: &JSDocInfo, errors: &mut Vec<JSError>) {
        // Cannot have @modifies in regular (non externs) js. Report errors.
        if n.is_from_externs(ast) {
            return;
        }

        if info.has_side_effects_arguments_annotation() || info.modifies_this() {
            Self::report(ast, n, &INVALID_MODIFIES_ANNOTATION, &[], errors);
        }
    }

    // port: CheckJSDoc#validateDefinesDeclaration
    /// Check that a let declaration is not used with {@defines}
    fn validate_defines_declaration(
        ast: &Ast,
        n: NodeId,
        info: &JSDocInfo,
        errors: &mut Vec<JSError>,
    ) {
        if info.is_define() && n.is_let(ast) {
            Self::report(ast, n, &INVALID_DEFINE_ON_LET, &[], errors);
        }
    }

    // port: CheckJSDoc#validateImplicitCast
    /// Checks that an @implicitCast annotation is in the externs
    fn validate_implicit_cast(
        in_externs: bool,
        ast: &Ast,
        n: NodeId,
        info: &JSDocInfo,
        errors: &mut Vec<JSError>,
    ) {
        if !in_externs && info.is_implicit_cast() {
            Self::report(ast, n, &ILLEGAL_IMPLICIT_CAST, &[], errors);
        }
    }

    // port: CheckJSDoc#validateClosurePrimitive
    /// Checks that a @closurePrimitive {id} is on a function
    fn validate_closure_primitive(
        ast: &Ast,
        coding_convention: &dyn CodingConvention,
        n: NodeId,
        info: &JSDocInfo,
        errors: &mut Vec<JSError>,
    ) {
        if !info.has_closure_primitive_id() {
            return;
        }

        if !Self::is_js_doc_on_function_node(ast, coding_convention, n, info) {
            Self::report(
                ast,
                n,
                &MISPLACED_ANNOTATION,
                &["closurePrimitive", "must be on a function node"],
                errors,
            );
        }
    }

    // port: CheckJSDoc#validateReturnJsDoc
    /// Checks that there are no annotations on return.
    fn validate_return_js_doc(ast: &Ast, n: NodeId, info: &JSDocInfo, errors: &mut Vec<JSError>) {
        if !n.is_return(ast) {
            return;
        }
        // @type and @typedef are handled separately
        if info.contains_declaration() && !info.has_type() && !info.has_typedef_type() {
            Self::report(ast, n, &JSDOC_ON_RETURN, &[], errors);
        }
    }

    // port: CheckJSDoc#validateTsType
    /// Checks that a @tsType is on a function in a supported file
    fn validate_ts_type(
        ast: &Ast,
        coding_convention: &dyn CodingConvention,
        n: NodeId,
        info: &JSDocInfo,
        errors: &mut Vec<JSError>,
    ) {
        if info.get_ts_types().is_empty() {
            return;
        }

        if !Self::is_js_doc_on_function_node(ast, coding_convention, n, info) {
            Self::report(
                ast,
                n,
                &MISPLACED_TS_TYPE_ANNOTATION,
                &["must be on a function node"],
                errors,
            );
        }
    }

    // port: CheckJSDoc#isFromTs
    fn is_from_ts(ast: &Ast, n: NodeId) -> bool {
        n.get_static_source_file(ast)
            .unwrap()
            .is_type_script_source()
    }

    // port: CheckJSDoc#validateJsDocTypeNames
    fn validate_js_doc_type_names(
        ast: &Ast,
        info: &JSDocInfo,
        rewrites: &mut Vec<(NodeId, JsString)>,
    ) {
        for type_node in info.get_type_nodes() {
            Self::visit_js_doc_types_pre_order(ast, type_node, rewrites);
        }
    }

    // port: CheckJSDoc.CheckJsdocTypes#visit
    fn visit_js_doc_types_pre_order(
        ast: &Ast,
        type_ref_node: NodeId,
        rewrites: &mut Vec<(NodeId, JsString)>,
    ) {
        if type_ref_node.is_string_lit(ast) {
            // A type name that might be simple like "Foo" or qualified like "foo.Bar".
            let type_name = type_ref_node.get_string_ref(ast);
            let dot = type_name.index_of_char(b'.' as u16);
            let root_of_type = if dot == -1 {
                type_name.clone()
            } else {
                type_name.substring(0, dot as usize)
            };

            // Prevent handwritten JS from referencing a module export or module content name that's
            // synthesized by ClosureRewriteModule. Prefix the JSDoc references with
            // "UnrecognizedType_" and leave it to the typechecker to report a
            // JSC_UNRECOGNIZED_TYPE_ERROR
            if ClosureRewriteModule::is_module_export(&root_of_type)
                || ClosureRewriteModule::is_module_content(&root_of_type)
            {
                rewrites.push((
                    type_ref_node,
                    JsString::from("UnrecognizedType_").concat(type_name),
                ));
            }
        }
        let mut child = type_ref_node.get_first_child(ast);
        while let Some(c) = child {
            Self::visit_js_doc_types_pre_order(ast, c, rewrites);
            child = c.get_next(ast);
        }
    }

    // port: CheckJSDoc#validateIsUsedViaDotConstructor
    /// Checks that @usedViaDotConstructor is only used on constructors.
    fn validate_is_used_via_dot_constructor(
        ast: &Ast,
        n: NodeId,
        info: &JSDocInfo,
        errors: &mut Vec<JSError>,
    ) {
        if !info.is_used_via_dot_constructor() {
            return;
        }
        if !(n.is_function(ast) && info.is_constructor())
            && !NodeUtil::is_es6_constructor_member_function_def(ast, n)
        {
            Self::report(
                ast,
                n,
                &MISPLACED_ANNOTATION,
                &["usedViaDotConstructor", "must be on a constructor"],
                errors,
            );
        }
    }

    // port: CheckJSDoc#validateLegacyNamedTsExport
    /// Checks that @legacyNamedTsExport is only used on a goog.module or goog.provide call.
    fn validate_legacy_named_ts_export(
        ast: &Ast,
        n: NodeId,
        info: &JSDocInfo,
        errors: &mut Vec<JSError>,
    ) {
        if !info.is_legacy_named_ts_export() {
            return;
        }
        let parent = n.get_parent(ast);
        if !n.is_call(ast)
            || !(NodeUtil::is_goog_module_call(ast, parent.unwrap())
                || NodeUtil::is_goog_provide_call(ast, parent.unwrap()))
        {
            Self::report(
                ast,
                n,
                &MISPLACED_ANNOTATION,
                &[
                    "@legacyNamedTsExport",
                    "must be on a goog.module or goog.provide call",
                ],
                errors,
            );
        }
    }

    /// Rust-only (performance divergence): read-only single-node validation shared between
    /// `CheckJSDoc::visit` and parallel `strict_mode_check::traverse_leading` workers.
    /// Guards the 18 JSDoc-dependent validators behind `get_jsdoc_info_ref` (skipping `Arc::clone`
    /// and 18 checks on 98%+ of nodes) while running the 3 non-JSDoc validators only on their
    /// matching tokens, in exact Java diagnostic order.
    pub(crate) fn visit_node_readonly(
        ast: &Ast,
        coding_convention: &dyn CodingConvention,
        in_externs: bool,
        n: NodeId,
        errors: &mut Vec<JSError>,
        rewrites: &mut Vec<(NodeId, JsString)>,
    ) {
        let Some(info) = n.get_jsdoc_info_ref(ast) else {
            match n.get_token(ast) {
                Token::FUNCTION => Self::validate_arrow_function(ast, n, errors),
                Token::ITER_REST | Token::OBJECT_REST => {
                    Self::validate_rest_parameter(ast, n, errors);
                }
                Token::DEFAULT_VALUE => Self::validate_default_value(ast, n, errors),
                _ => {}
            }
            return;
        };
        Self::validate_type_annotations(ast, n, info, errors);
        Self::validate_function_js_doc(ast, coding_convention, n, info, errors);
        Self::validate_msg_js_doc(ast, n, info, errors);
        Self::validate_no_collapse(ast, n, info, errors);
        Self::validate_class_level_js_doc(ast, n, info, errors);
        Self::validate_arrow_function(ast, n, errors);
        Self::validate_rest_parameter(ast, n, errors);
        Self::validate_default_value(ast, n, errors);
        Self::validate_templates(ast, coding_convention, n, info, errors);
        Self::validate_typedefs(ast, coding_convention, n, info, errors);
        Self::validate_no_side_effects(ast, n, info, errors);
        Self::validate_abstract_js_doc(ast, coding_convention, n, info, errors);
        Self::validate_defines_declaration(ast, n, info, errors);
        Self::validate_suppress(ast, n, info, errors);
        Self::validate_implicit_cast(in_externs, ast, n, info, errors);
        Self::validate_closure_primitive(ast, coding_convention, n, info, errors);
        Self::validate_return_js_doc(ast, n, info, errors);
        Self::validate_ts_type(ast, coding_convention, n, info, errors);
        Self::validate_js_doc_type_names(ast, info, rewrites);
        Self::validate_is_used_via_dot_constructor(ast, n, info, errors);
        Self::validate_legacy_named_ts_export(ast, n, info, errors);
    }
}

impl Default for CheckJSDoc {
    fn default() -> Self {
        Self::new()
    }
}

impl CompilerPass for CheckJSDoc {
    // port: CheckJSDoc#process
    fn process(&mut self, compiler: &mut AbstractCompiler, externs: NodeId, root: NodeId) {
        self.in_externs = true;
        NodeTraversal::traverse(compiler, externs, self);
        self.in_externs = false;
        NodeTraversal::traverse(compiler, root, self);
    }
}

impl Callback for CheckJSDoc {
    // port: NodeTraversal.AbstractPostOrderCallback#shouldTraverse
    fn should_traverse(
        &mut self,
        _t: &mut NodeTraversal<'_>,
        _n: NodeId,
        _parent: Option<NodeId>,
    ) -> bool {
        true
    }

    // port: CheckJSDoc#visit
    fn visit(&mut self, t: &mut NodeTraversal<'_>, n: NodeId, _parent: Option<NodeId>) {
        let compiler = t.get_compiler();
        if n.is_script(compiler) {
            let file_name = n.get_source_file_name(compiler).unwrap();
            Self::check_js_doc_in_block_comments(compiler, &file_name);
        }
        Self::visit_node_readonly(
            &compiler.ast,
            compiler.get_coding_convention(),
            self.in_externs,
            n,
            &mut self.pending_errors,
            &mut self.pending_rewrites,
        );
        if !self.pending_errors.is_empty() {
            for error in self.pending_errors.drain(..) {
                compiler.report(error);
            }
        }
        if !self.pending_rewrites.is_empty() {
            for (type_ref_node, new_name) in self.pending_rewrites.drain(..) {
                type_ref_node.set_string(compiler, new_name);
            }
        }
    }
}
