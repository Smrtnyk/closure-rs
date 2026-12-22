/*
 * Copyright 2004 The Closure Compiler Authors.
 * Copyright 2007 The Closure Compiler Authors.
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
//   src/com/google/javascript/jscomp/CombinedCompilerPass.java,
//   src/com/google/javascript/jscomp/NodeTraversal.java,
//   src/com/google/javascript/jscomp/StrictModeCheck.java.

//! Port of `StrictModeCheck.java`.

use crate::abstract_compiler::AbstractCompiler;
use crate::abstract_scope::{ImplicitVar, view_is_made_by_scope};
use crate::ast_analyzer::{AstAnalyzer, TypedAstAnalyzerContext};
use crate::check_jsdoc::CheckJSDoc;
use crate::check_level::CheckLevel;
use crate::check_reg_exp::{
    CheckRegExp, MALFORMED_REGEXP, REGEXP_PROPERTY_SKIPLIST, REGEXP_REFERENCE,
};
use crate::check_side_effects::{CheckSideEffects, SideEffectEvent, USELESS_CODE_ERROR};
use crate::check_super::{
    CheckSuper, INVALID_SUPER_ACCESS, INVALID_SUPER_CALL, INVALID_SUPER_CALL_WITH_SUGGESTION,
    INVALID_SUPER_USAGE, MISSING_CALL_TO_SUPER, MISSING_ROOT_LEVEL_CALL_TO_SUPER,
    RETURN_WITHOUT_CALL_TO_SUPER, SUPER_ACCESS_BEFORE_SUPER_CONSTRUCTOR, SUPER_CALL_IN_ARROW,
    THIS_BEFORE_SUPER,
};
use crate::coding_convention::CodingConvention;
use crate::compiler_pass::CompilerPass;
use crate::diagnostic_type::DiagnosticType;
use crate::es6_check_module::{ES6_MODULE_REFERENCES_THIS, IMPORT_CANNOT_BE_REASSIGNED};
use crate::js_error::JSError;
use crate::node_traversal::{Callback, NodeTraversal};
use crate::node_util::NodeUtil;
use crate::syntactic_scope_cache::{ChangeMark, SyntacticScopeCache};
use crate::syntactic_scope_creator::SyntacticScopeCreator;
use closure_jstype::prelude::*;
use closure_regex::reg_exp_tree::RegExpTree;
use closure_rhino::fast_hash::LookupSet;
use closure_rhino::js_string::JsString;
use closure_rhino::node::{Ast, NodeId, Prop, TokenSet};
use closure_rhino::token::Token;
use closure_rhino::{check_argument, check_not_null, check_state};
use std::sync::{Arc, LazyLock};

// port: StrictModeCheck#USE_OF_WITH
pub static USE_OF_WITH: DiagnosticType = DiagnosticType::error(
    "JSC_USE_OF_WITH",
    "The 'with' statement cannot be used in strict mode.",
);

// port: StrictModeCheck#EVAL_DECLARATION
pub static EVAL_DECLARATION: DiagnosticType = DiagnosticType::error(
    "JSC_EVAL_DECLARATION",
    "\"eval\" cannot be redeclared in strict mode",
);

// port: StrictModeCheck#EVAL_ASSIGNMENT
pub static EVAL_ASSIGNMENT: DiagnosticType = DiagnosticType::error(
    "JSC_EVAL_ASSIGNMENT",
    "the \"eval\" object cannot be reassigned in strict mode",
);

// port: StrictModeCheck#ARGUMENTS_DECLARATION
pub static ARGUMENTS_DECLARATION: DiagnosticType = DiagnosticType::error(
    "JSC_ARGUMENTS_DECLARATION",
    "\"arguments\" cannot be redeclared in strict mode",
);

// port: StrictModeCheck#ARGUMENTS_ASSIGNMENT
pub static ARGUMENTS_ASSIGNMENT: DiagnosticType = DiagnosticType::error(
    "JSC_ARGUMENTS_ASSIGNMENT",
    "the \"arguments\" object cannot be reassigned in strict mode",
);

// port: StrictModeCheck#ARGUMENTS_CALLEE_FORBIDDEN
pub static ARGUMENTS_CALLEE_FORBIDDEN: DiagnosticType = DiagnosticType::error(
    "JSC_ARGUMENTS_CALLEE_FORBIDDEN",
    "\"arguments.callee\" cannot be used in strict mode",
);

// port: StrictModeCheck#ARGUMENTS_CALLER_FORBIDDEN
pub static ARGUMENTS_CALLER_FORBIDDEN: DiagnosticType = DiagnosticType::error(
    "JSC_ARGUMENTS_CALLER_FORBIDDEN",
    "\"arguments.caller\" cannot be used in strict mode",
);

// port: StrictModeCheck#FUNCTION_CALLER_FORBIDDEN
pub static FUNCTION_CALLER_FORBIDDEN: DiagnosticType = DiagnosticType::error(
    "JSC_FUNCTION_CALLER_FORBIDDEN",
    "A function''s \"caller\" property cannot be used in strict mode",
);

// port: StrictModeCheck#FUNCTION_ARGUMENTS_PROP_FORBIDDEN
pub static FUNCTION_ARGUMENTS_PROP_FORBIDDEN: DiagnosticType = DiagnosticType::error(
    "JSC_FUNCTION_ARGUMENTS_PROP_FORBIDDEN",
    "A function''s \"arguments\" property cannot be used in strict mode",
);

// port: StrictModeCheck#DELETE_VARIABLE
pub static DELETE_VARIABLE: DiagnosticType = DiagnosticType::error(
    "JSC_DELETE_VARIABLE",
    "variables, functions, and arguments cannot be deleted in strict mode",
);

// port: StrictModeCheck#DUPLICATE_MEMBER
pub static DUPLICATE_MEMBER: DiagnosticType = DiagnosticType::warning(
    "JSC_DUPLICATE_MEMBER",
    "Class or object literal contains duplicate member \"{0}\". In non-strict code, the last duplicate will overwrite the others.",
);

/// Checks that the code obeys the static restrictions of strict mode:
///
/// 1. No use of "with".
/// 2. No deleting variables, functions, or arguments.
/// 3. No re-declarations or assignments of "eval" or arguments.
/// 4. No use of arguments.callee
/// 5. No use of arguments.caller
/// 6. Class: Always under strict mode
/// 7. In addition, no duplicate class method names
pub struct StrictModeCheck {
    default_level: CheckLevel,
    /// Rust-only (performance divergence): see `CheckSuper::capture`.
    capture: Option<Vec<JSError>>,
}

impl StrictModeCheck {
    // port: StrictModeCheck#StrictModeCheck
    pub fn new(_compiler: &AbstractCompiler, default_level: CheckLevel) -> Self {
        Self {
            default_level,
            capture: None,
        }
    }

    /// Reports a warning for with statements.
    // port: StrictModeCheck#checkWith
    fn check_with(&mut self, compiler: &mut AbstractCompiler, n: NodeId) {
        let info = n.get_jsdoc_info(compiler);
        let allow_with = info
            .as_ref()
            .is_some_and(|info| info.has_suppression("with"));
        if !allow_with {
            self.report(compiler, n, &USE_OF_WITH, &[]);
        }
    }

    /// Determines if the given name is a declaration, which can be a declaration of a variable,
    /// function, or argument.
    // port: StrictModeCheck#isDeclaration
    fn is_declaration(ast: &Ast, n: NodeId) -> bool {
        let parent = n.get_parent(ast).unwrap();
        match parent.get_token(ast) {
            Token::LET | Token::CONST | Token::VAR | Token::CATCH => true,
            Token::FUNCTION => Some(n) == parent.get_first_child(ast),
            Token::PARAM_LIST => n.get_grandparent(ast).unwrap().is_function(ast),
            _ => false,
        }
    }

    /// Checks that an assignment is not to the "arguments" object.
    // port: StrictModeCheck#checkAssignment
    fn check_assignment(&mut self, compiler: &mut AbstractCompiler, n: NodeId) {
        let first = n.get_first_child(compiler).unwrap();
        if first.is_name(compiler) {
            if first.get_string_ref(compiler) == "arguments" {
                self.report(compiler, n, &ARGUMENTS_ASSIGNMENT, &[]);
            } else if first.get_string_ref(compiler) == "eval" {
                // Note that assignment to eval is already illegal because any use of
                // that name is illegal.
                self.report(compiler, n, &EVAL_ASSIGNMENT, &[]);
            }
        }
    }

    /// Checks that variables, functions, and arguments are not deleted.
    // port: StrictModeCheck#checkDelete
    fn check_delete(&mut self, t: &mut NodeTraversal<'_>, n: NodeId) {
        let first = n.get_first_child(t).unwrap();
        if first.is_name(t) {
            let name = first.get_string(t);
            let scope = t.get_scope();
            let v = scope.get_var(t.get_compiler(), name);
            if v.is_some() {
                self.report(t.get_compiler(), n, &DELETE_VARIABLE, &[]);
            }
        }
    }

    /// Checks that object literal keys or class method names are valid.
    // port: StrictModeCheck#checkObjectLiteralOrClass
    fn check_object_literal_or_class(&mut self, compiler: &mut AbstractCompiler, n: NodeId) {
        // Rust-only (performance divergence): 0 or 1 children cannot have duplicates; avoid
        // allocating 4 sets.
        if n.get_first_child(compiler) == n.get_last_child(compiler) {
            return;
        }
        let mut getters: LookupSet<JsString> = LookupSet::default();
        let mut setters: LookupSet<JsString> = LookupSet::default();
        let mut static_getters: LookupSet<JsString> = LookupSet::default();
        let mut static_setters: LookupSet<JsString> = LookupSet::default();

        /*
         * Iterate backwards because the last duplicate is the one that will be used in sloppy or
         * ES6 code. The earlier duplicates are the ones that should be removed.
         */
        let mut key = n.get_last_child(compiler);
        while let Some(k) = key {
            if k.is_empty(compiler)
                || k.is_computed_prop(compiler)
                || k.is_spread(compiler)
                || k.is_computed_field_def(compiler)
                // Computed properties cannot be computed at compile time
                || NodeUtil::is_class_static_block(compiler, k)
            // Will not check since whether duplicates are declared/assigned cannot be determined
            // at compile time since we do not know which code will be run
            {
                key = k.get_previous(compiler);
                continue;
            }

            let key_name = k.get_string(compiler);
            if !k.is_setter_def(compiler) {
                // normal property and getter cases
                let set = if k.is_static_member(compiler) {
                    &mut static_getters
                } else {
                    &mut getters
                };
                if !set.insert(key_name.clone()) {
                    self.report(compiler, k, &DUPLICATE_MEMBER, &[&key_name.to_string()]);
                }
            }
            if !k.is_getter_def(compiler) {
                // normal property and setter cases
                let set = if k.is_static_member(compiler) {
                    &mut static_setters
                } else {
                    &mut setters
                };
                if !set.insert(key_name.clone()) {
                    self.report(compiler, k, &DUPLICATE_MEMBER, &[&key_name.to_string()]);
                }
            }
            key = k.get_previous(compiler);
        }
    }

    // port: StrictModeCheck#isFunctionType
    fn is_function_type(compiler: &mut AbstractCompiler, n: NodeId) -> bool {
        let type_ = n.get_jstype(compiler);
        match type_ {
            Some(type_) => {
                let (reg, _) = compiler.get_type_registry_field_and_ast();
                type_.is_function_type(reg.expect(
                    "StrictModeCheck: a node has a JSType but the compiler has no JSTypeRegistry",
                ))
            }
            None => false,
        }
    }

    // port: StrictModeCheck#report
    fn report(
        &mut self,
        compiler: &mut AbstractCompiler,
        n: NodeId,
        diagnostic: &'static DiagnosticType,
        args: &[&str],
    ) {
        report_at_level(
            self.default_level,
            &mut self.capture,
            compiler,
            n,
            diagnostic,
            args,
        );
    }
}

// port: StrictModeCheck#report
fn report_at_level(
    default_level: CheckLevel,
    capture: &mut Option<Vec<JSError>>,
    compiler: &mut AbstractCompiler,
    n: NodeId,
    diagnostic: &'static DiagnosticType,
    args: &[&str],
) {
    let error = JSError::builder(diagnostic, args)
        .set_level(default_level)
        .set_node(compiler, n)
        .build();
    match capture {
        Some(errors) => errors.push(error),
        None => compiler.report(error),
    }
}

impl CompilerPass for StrictModeCheck {
    // port: StrictModeCheck#process
    fn process(&mut self, compiler: &mut AbstractCompiler, externs: NodeId, root: NodeId) {
        // Rust-only (performance divergence): see `CheckLookahead`.
        if let Some(kept) =
            CheckLookahead::take(compiler, root, LookaheadReads::Code, |lookahead| {
                lookahead.strict_mode.take()
            })
            && kept.default_level == self.default_level
        {
            self.capture = Some(Vec::new());
            NodeTraversal::traverse_roots(
                compiler,
                &mut ExternsOnly {
                    strict: self,
                    code_root: root,
                },
                externs,
                root,
            );
            let mut errors = self.capture.take().expect("captured");
            errors.extend(kept.code_errors);
            errors.extend(kept.non_extern_errors);
            if *LOOKAHEAD_MODE == LookaheadMode::Verify {
                self.capture = Some(Vec::new());
                self.process_as_java(compiler, externs, root);
                verify_kept("StrictModeCheck", &errors, &self.capture.take().unwrap());
            }
            report_all(compiler, errors);
            return;
        }
        self.process_as_java(compiler, externs, root);
    }
}

impl Callback for StrictModeCheck {
    // port: NodeTraversal.AbstractPostOrderCallback#shouldTraverse
    fn should_traverse(
        &mut self,
        _t: &mut NodeTraversal<'_>,
        _n: NodeId,
        _parent: Option<NodeId>,
    ) -> bool {
        true
    }

    /// Rust-only (performance divergence): Java visits every node of the bundled externs. An
    /// unchanged bundled prefix with plain statements holds no DELPROP, WITH or class, its object
    /// literals have no duplicate keys and no assignment in it targets the name `arguments` or
    /// `eval` (a test checks this), so `visit` reports nothing there, nor in the assignments to
    /// `window.X` that DeclaredGlobalExternsOnWindow appended. Other statements appended to the
    /// script are visited.
    fn should_traverse_script(
        &mut self,
        t: &mut NodeTraversal<'_>,
        script: NodeId,
        parent: Option<NodeId>,
    ) -> bool {
        if *crate::variable_reference_check::SKIP_BUNDLED_EXTERNS
            && let Some(record) =
                t.bundled_script(script, closure_rhino::node::SnapshotUse::SyntaxAndNames)
            && record.data.has_plain_statements()
        {
            t.traverse_script_suffix(script, parent, record.rest, self);
            return false;
        }
        true
    }

    // port: StrictModeCheck#visit
    fn visit(&mut self, t: &mut NodeTraversal<'_>, n: NodeId, _parent: Option<NodeId>) {
        if n.is_assign(t) {
            self.check_assignment(t.get_compiler(), n);
        } else if n.is_del_prop(t) {
            self.check_delete(t, n);
        } else if n.is_object_lit(t) {
            self.check_object_literal_or_class(t.get_compiler(), n);
        } else if n.is_class(t) {
            let last = n.get_last_child(t).unwrap();
            self.check_object_literal_or_class(t.get_compiler(), last);
        } else if n.is_with(t) {
            self.check_with(t.get_compiler(), n);
        }
    }
}

/// Checks that are performed on non-extern code only.
struct NonExternChecks {
    default_level: CheckLevel,
    /// Rust-only (performance divergence): see `CheckSuper::capture`.
    capture: Option<Vec<JSError>>,
}

impl NonExternChecks {
    // port: StrictModeCheck#report
    fn report(
        &mut self,
        compiler: &mut AbstractCompiler,
        n: NodeId,
        diagnostic: &'static DiagnosticType,
        args: &[&str],
    ) {
        report_at_level(
            self.default_level,
            &mut self.capture,
            compiler,
            n,
            diagnostic,
            args,
        );
    }

    /// Checks for illegal declarations.
    // port: StrictModeCheck.NonExternChecks#checkDeclaration
    fn check_declaration(&mut self, compiler: &mut AbstractCompiler, n: NodeId) {
        if n.get_string_ref(compiler) == "eval" {
            self.report(compiler, n, &EVAL_DECLARATION, &[]);
        } else if n.get_string_ref(compiler) == "arguments" {
            self.report(compiler, n, &ARGUMENTS_DECLARATION, &[]);
        }
    }

    /// Checks that the arguments.callee is not used.
    // port: StrictModeCheck.NonExternChecks#checkGetProp
    fn check_get_prop(&mut self, compiler: &mut AbstractCompiler, n: NodeId) {
        let target = n.get_first_child(compiler).unwrap();
        // Rust-only (performance divergence): inspect `&JsString` without cloning on every GETPROP.
        let prop_kind = {
            let name = n.get_string_ref(compiler);
            if name == "callee" {
                1u8
            } else if name == "caller" {
                2u8
            } else if name == "arguments" {
                3u8
            } else {
                0u8
            }
        };
        if prop_kind == 1 {
            if target.is_name(compiler) && target.get_string_ref(compiler) == "arguments" {
                self.report(compiler, n, &ARGUMENTS_CALLEE_FORBIDDEN, &[]);
            }
        } else if prop_kind == 2 {
            if target.is_name(compiler) && target.get_string_ref(compiler) == "arguments" {
                self.report(compiler, n, &ARGUMENTS_CALLER_FORBIDDEN, &[]);
            } else if StrictModeCheck::is_function_type(compiler, target) {
                self.report(compiler, n, &FUNCTION_CALLER_FORBIDDEN, &[]);
            }
        } else if prop_kind == 3 && StrictModeCheck::is_function_type(compiler, target) {
            self.report(compiler, n, &FUNCTION_ARGUMENTS_PROP_FORBIDDEN, &[]);
        }
    }
}

impl Callback for NonExternChecks {
    // port: NodeTraversal.AbstractPostOrderCallback#shouldTraverse
    fn should_traverse(
        &mut self,
        _t: &mut NodeTraversal<'_>,
        _n: NodeId,
        _parent: Option<NodeId>,
    ) -> bool {
        true
    }

    // port: StrictModeCheck.NonExternChecks#visit
    fn visit(&mut self, t: &mut NodeTraversal<'_>, n: NodeId, _parent: Option<NodeId>) {
        if n.is_name(t) && StrictModeCheck::is_declaration(t, n) {
            self.check_declaration(t.get_compiler(), n);
        } else if n.is_get_prop(t) {
            self.check_get_prop(t.get_compiler(), n);
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum LookaheadMode {
    Off,
    On,
    Verify,
}

/// `CLOSURE_RS_CHECK_LOOKAHEAD=off` traverses the code once per pass as Java does; `=verify` also
/// makes every traversal of the passes and compares their diagnostics and results (see
/// `CheckLookahead`).
pub(crate) static LOOKAHEAD_MODE: LazyLock<LookaheadMode> =
    LazyLock::new(
        || match std::env::var("CLOSURE_RS_CHECK_LOOKAHEAD").as_deref() {
            Ok("off") => LookaheadMode::Off,
            Ok("verify") => LookaheadMode::Verify,
            _ => LookaheadMode::On,
        },
    );

/// Rust-only (performance divergence, crates/DESIGN.md): checkJsDocAndEs6Modules shares its
/// traversal of the code with StrictModeCheck, CheckSuper, CheckSideEffects and CheckRegExp, which
/// run later in the checks. Java traverses the code once for checkJsDocAndEs6Modules (a
/// CombinedCompilerPass), twice for StrictModeCheck (its own callback over the externs and the
/// code, then `NonExternChecks` over the code), and once each for the other three, each callback
/// only reading the code and reporting diagnostics (checkJsDocAndEs6Modules may rename type names
/// in JSDoc, CheckSideEffects changes the tree after its traversal, CheckRegExp sets a compiler
/// flag). Here the traversal of checkJsDocAndEs6Modules also runs the callbacks of the later
/// passes, each in the state its own traversal would give it, keeping what they would report
/// instead of reporting it; its own callbacks run as in the CombinedCompilerPass, reporting and
/// stopping at halting errors. Each later pass, when it runs, reports what was kept for it at that
/// time and takes over the result of its traversal, if nothing it reads has changed since (the
/// structure of the code for CheckSuper and CheckRegExp, also the JSDoc and flags of the code for
/// StrictModeCheck and CheckSideEffects; `nodes_changed_since`) and its configuration is the same.
/// What reads the externs, which change in between (declaredGlobalExternsOnWindow, VarCheck), is
/// done when the pass runs: StrictModeCheck's traversal of the externs, and CheckSideEffects'
/// collection of the externs, against which it then decides the calls it kept
/// (`SideEffectEvent::ExternCall`). A pass that does not run (after halting errors) drops what
/// was kept for it, and nothing is kept if the traversal halted or changed the tree. The callbacks
/// see the code as in their own traversals of the root of the code: the same nodes in the same
/// order, scopes made from the root of the code (StrictModeCheck's own callback has scopes made
/// from the root of both, which it reads only for `delete name`: after such a DELPROP nothing is
/// kept for StrictModeCheck, which then traverses as Java does).
pub(crate) struct CheckLookahead {
    js_root: NodeId,
    /// The point up to which `code_structure_changed` is known.
    structure_watched: ChangeMark,
    /// The point up to which `code_flags_changed` is known.
    flags_watched: ChangeMark,
    /// Whether the structure of the code changed since the traversal.
    code_structure_changed: bool,
    /// Whether the JSDoc or flags of the code changed since the traversal.
    code_flags_changed: bool,
    pub(crate) strict_mode: Option<StrictModeKept>,
    pub(crate) check_super: Option<CheckSuper>,
    pub(crate) check_side_effects: Option<CheckSideEffects>,
    pub(crate) check_reg_exp: Option<CheckRegExp>,
}

/// What the shared traversal keeps for StrictModeCheck: the diagnostics of its own callback in the
/// code and those of `NonExternChecks`.
pub(crate) struct StrictModeKept {
    default_level: CheckLevel,
    code_errors: Vec<JSError>,
    non_extern_errors: Vec<JSError>,
}

/// What a kept traversal may have seen change.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum LookaheadReads {
    /// The structure of the code.
    CodeStructure,
    /// The structure, the JSDoc and the flags of the code.
    Code,
}

impl CheckLookahead {
    /// Takes what was kept for the pass `take` selects, while it is still valid for a pass on
    /// `root` that reads `reads`.
    pub(crate) fn take<T>(
        compiler: &mut AbstractCompiler,
        root: NodeId,
        reads: LookaheadReads,
        take: impl FnOnce(&mut CheckLookahead) -> Option<T>,
    ) -> Option<T> {
        let mut lookahead = compiler.check_lookahead.take()?;
        let kept = take(&mut lookahead);
        let valid = kept.is_some()
            && lookahead.js_root == root
            && !lookahead.changed(compiler, false)
            && (reads == LookaheadReads::CodeStructure || !lookahead.changed(compiler, true));
        compiler.check_lookahead = Some(lookahead);
        kept.filter(|_| valid)
    }

    /// Rust-only (performance divergence): whether `check_reg_exp` was kept for `root` and no
    /// structural changes have occurred below `root` since the shared traversal.
    pub(crate) fn can_advance_regexp_past_protection(
        compiler: &mut AbstractCompiler,
        root: NodeId,
    ) -> bool {
        let Some(mut lookahead) = compiler.check_lookahead.take() else {
            return false;
        };
        let can_advance = lookahead.js_root == root
            && lookahead.check_reg_exp.is_some()
            && !lookahead.changed(compiler, false);
        compiler.check_lookahead = Some(lookahead);
        can_advance
    }

    /// Rust-only (performance divergence): advances watched marks past `CheckSideEffects`
    /// `JSCOMPILER_PRESERVE` wrapping, retaining only `check_reg_exp`.
    pub(crate) fn advance_regexp_past_protection(
        compiler: &mut AbstractCompiler,
        mark: ChangeMark,
    ) {
        if let Some(lookahead) = &mut compiler.check_lookahead {
            lookahead.structure_watched = mark;
            lookahead.flags_watched = mark;
            lookahead.code_structure_changed = false;
            lookahead.code_flags_changed = false;
            lookahead.strict_mode = None;
            lookahead.check_super = None;
            lookahead.check_side_effects = None;
        }
    }

    /// Whether the structure (or with `flags`, the JSDoc or flags) of the code changed since the
    /// traversal.
    fn changed(&mut self, compiler: &mut AbstractCompiler, flags: bool) -> bool {
        let (watched, changed) = if flags {
            (&mut self.flags_watched, &mut self.code_flags_changed)
        } else {
            (
                &mut self.structure_watched,
                &mut self.code_structure_changed,
            )
        };
        if !*changed {
            let now = SyntacticScopeCache::change_mark(compiler);
            let round = |rounds: (u32, u32, u32)| if flags { rounds.1 } else { rounds.0 };
            if round(now.rounds) != round(watched.rounds) || now.rounds.2 != watched.rounds.2 {
                *changed = match SyntacticScopeCache::nodes_changed_since(compiler, watched, flags)
                {
                    Some(nodes) => any_below(compiler, &nodes, self.js_root),
                    None => true,
                };
                *watched = now;
            }
        }
        *changed
    }
}

/// Whether any of `nodes` (from `SyntacticScopeCache::nodes_changed_since`) is `root` or below it.
pub(crate) fn any_below(ast: &Ast, nodes: &[NodeId], root: NodeId) -> bool {
    nodes.iter().any(|&n| {
        let mut node = Some(n);
        while let Some(current) = node {
            if current == root {
                return true;
            }
            node = current.get_parent(ast);
        }
        false
    })
}

/// Reports `errors` in order.
pub(crate) fn report_all(compiler: &mut AbstractCompiler, errors: Vec<JSError>) {
    for error in errors {
        compiler.report(error);
    }
}

/// With `CLOSURE_RS_CHECK_LOOKAHEAD=verify`: panics unless the diagnostics `kept` from the shared
/// traversal are those of the pass's own traversal, `own`.
pub(crate) fn verify_kept(pass: &str, kept: &[JSError], own: &[JSError]) {
    if kept != own {
        panic!(
            "CLOSURE_RS_CHECK_LOOKAHEAD=verify: {pass} reports differ\nshared traversal:\n{kept:#?}\nown traversal:\n{own:#?}"
        );
    }
}

/// StrictModeCheck's own callback over the externs only.
struct ExternsOnly<'a> {
    strict: &'a mut StrictModeCheck,
    code_root: NodeId,
}

impl Callback for ExternsOnly<'_> {
    fn should_traverse(
        &mut self,
        t: &mut NodeTraversal<'_>,
        n: NodeId,
        parent: Option<NodeId>,
    ) -> bool {
        n != self.code_root && self.strict.should_traverse(t, n, parent)
    }

    fn should_traverse_script(
        &mut self,
        t: &mut NodeTraversal<'_>,
        script: NodeId,
        parent: Option<NodeId>,
    ) -> bool {
        self.strict.should_traverse_script(t, script, parent)
    }

    fn visit(&mut self, t: &mut NodeTraversal<'_>, n: NodeId, parent: Option<NodeId>) {
        self.strict.visit(t, n, parent);
    }
}

/// A callback of the leading CombinedCompilerPass, as its `CallbackWrapper` runs it.
// port: CombinedCompilerPass.CallbackWrapper
struct LeaderCallback<'a> {
    callback: &'a mut dyn Callback,
    waiting: Option<NodeId>,
}

/// The callbacks of the shared traversal of the code (`CheckLookahead`).
struct Shared<'a> {
    leader: Vec<LeaderCallback<'a>>,
    strict: StrictModeCheck,
    non_extern: NonExternChecks,
    check_super: CheckSuper,
    check_side_effects: CheckSideEffects,
    check_reg_exp: Option<CheckRegExp>,
    /// A `delete name` was seen.
    strict_gave_up: bool,
    /// The compiler had halting errors.
    halted: bool,
}

impl Callback for Shared<'_> {
    // port: CombinedCompilerPass#shouldTraverse (for the leader's callbacks)
    fn should_traverse(
        &mut self,
        t: &mut NodeTraversal<'_>,
        n: NodeId,
        parent: Option<NodeId>,
    ) -> bool {
        if t.get_compiler().has_halting_errors() {
            self.halted = true;
            return false;
        }
        for wrapper in &mut self.leader {
            if wrapper.waiting.is_none() && !wrapper.callback.should_traverse(t, n, parent) {
                wrapper.waiting = Some(n);
            }
        }
        // StrictModeCheck's, CheckSideEffects' and CheckRegExp's callbacks traverse every node;
        // CheckSuper's does too, after noting contexts.
        let traverse = self.check_super.should_traverse(t, n, parent);
        debug_assert!(traverse);
        true
    }

    // port: CombinedCompilerPass#visit (for the leader's callbacks)
    fn visit(&mut self, t: &mut NodeTraversal<'_>, n: NodeId, parent: Option<NodeId>) {
        if t.get_compiler().has_halting_errors() {
            self.halted = true;
            return;
        }
        for wrapper in &mut self.leader {
            if wrapper.waiting.is_none() {
                wrapper.callback.visit(t, n, parent);
            } else if wrapper.waiting == Some(n) {
                wrapper.waiting = None;
            }
        }
        if n.is_del_prop(t) && n.get_first_child(t).is_some_and(|c| c.is_name(t)) {
            self.strict_gave_up = true;
        }
        self.strict.visit(t, n, parent);
        self.non_extern.visit(t, n, parent);
        self.check_super.visit(t, n, parent);
        self.check_side_effects.visit(t, n, parent);
        if let Some(check_reg_exp) = &mut self.check_reg_exp {
            check_reg_exp.visit(t, n, parent);
        }
    }
}

/// Rust-only (performance divergence): `traverse_leading` checks the scripts with workers that read
/// the tree directly, on several threads if there is much code and else on the compiler thread.
/// `CLOSURE_RS_CHECKS_PARALLEL=off` makes the serial `Shared` traversal; `=verify` runs both and
/// compares every leader diagnostic and `CheckLookahead` capture.
static CHECKS_PARALLEL_MODE: LazyLock<crate::parallel_parse::ParallelAnalysisMode> = LazyLock::new(
    || match std::env::var("CLOSURE_RS_CHECKS_PARALLEL").as_deref() {
        Ok("off") => crate::parallel_parse::ParallelAnalysisMode::Off,
        Ok("verify") => crate::parallel_parse::ParallelAnalysisMode::Verify,
        _ => crate::parallel_parse::ParallelAnalysisMode::On,
    },
);

#[inline]
fn name_bloom_bit(s: &JsString) -> u64 {
    let u = s.as_units();
    let len = u.len() as u64;
    let first = u.first().copied().unwrap_or(0) as u64;
    let last = u.last().copied().unwrap_or(0) as u64;
    let h = len.wrapping_mul(0x9e37_79b9_7f4a_7c15)
        ^ first.wrapping_mul(0x517c_c1b7_2722_0a95)
        ^ last.wrapping_mul(0x94d0_49bb_1331_11eb);
    1u64 << ((h ^ (h >> 32)) & 63)
}

#[derive(Clone)]
struct WorkerScopeFrame {
    root: NodeId,
    populated: bool,
    start: usize,
    len: usize,
    bloom: u64,
    /// The declared names once there are more than `FEW_NAMES`.
    names: Option<LookupSet<JsString>>,
}

impl WorkerScopeFrame {
    const FEW_NAMES: usize = 32;

    /// Whether `name`, whose bit is `bit`, is declared in this scope. `entries` are those of the
    /// stack.
    #[inline]
    fn declares(&self, entries: &[(JsString, NodeId)], name: &JsString, bit: u64) -> bool {
        self.bloom & bit != 0
            && match &self.names {
                Some(names) => names.contains(name),
                None => entries[self.start..self.start + self.len]
                    .iter()
                    .any(|(existing, _)| existing == name),
            }
    }
}

/// Rust-only (performance divergence): lazy read-only lexical/hoist scope tracker over `&Ast` for
/// parallel `traverse_leading` workers (mirrors `SyntacticScopeCreator` + `AbstractScope::get_var`
/// without allocating arena scopes unless queried).
struct WorkerScopeStack {
    frames: Vec<WorkerScopeFrame>,
    entries: Vec<(JsString, NodeId)>,
    may_contain_synthetic_blocks: bool,
    /// The scopes around deferred statements, all populated: `frames` are inside them.
    outer: Option<Arc<WorkerScopeStack>>,
}

impl WorkerScopeStack {
    fn new(may_contain_synthetic_blocks: bool) -> Self {
        Self {
            frames: Vec::with_capacity(16),
            entries: Vec::with_capacity(64),
            may_contain_synthetic_blocks,
            outer: None,
        }
    }

    /// The scopes as they are, populated, for the workers of statements in them.
    fn share(&mut self, ast: &Ast) -> Option<Arc<Self>> {
        debug_assert!(self.outer.is_none(), "deferred statements defer none");
        let last = self.frames.len().checked_sub(1)?;
        self.ensure_populated_through(ast, last);
        Some(Arc::new(Self {
            frames: self.frames.clone(),
            entries: self.entries.clone(),
            may_contain_synthetic_blocks: self.may_contain_synthetic_blocks,
            outer: None,
        }))
    }

    /// The frames from the innermost, each with the entries it points into.
    fn frames_inside_out(
        &self,
    ) -> impl Iterator<Item = (&WorkerScopeFrame, &[(JsString, NodeId)])> {
        let outer = self.outer.as_deref();
        [Some(self), outer].into_iter().flatten().flat_map(|stack| {
            stack
                .frames
                .iter()
                .rev()
                .map(|frame| (frame, stack.entries.as_slice()))
        })
    }

    #[inline]
    fn push(&mut self, root: NodeId) {
        self.frames.push(WorkerScopeFrame {
            root,
            populated: false,
            start: 0,
            len: 0,
            bloom: 0,
            names: None,
        });
    }

    #[inline]
    fn pop(&mut self) {
        if let Some(frame) = self.frames.pop()
            && frame.populated
        {
            self.entries.truncate(frame.start);
        }
    }

    fn ensure_populated_through(&mut self, ast: &Ast, target_idx: usize) {
        for idx in 0..=target_idx {
            if !self.frames[idx].populated {
                self.populate_frame(ast, idx);
            }
        }
    }

    fn declare_in_frame(&mut self, ast: &Ast, frame_idx: usize, name_node: NodeId) {
        let name = name_node.get_string_ref(ast);
        let bit = name_bloom_bit(name);
        let frame = &mut self.frames[frame_idx];
        if frame.declares(&self.entries, name, bit) {
            return;
        }
        frame.bloom |= bit;
        frame.len += 1;
        self.entries.push((name.clone(), name_node));
        if let Some(names) = &mut frame.names {
            names.insert(name.clone());
        } else if frame.len > WorkerScopeFrame::FEW_NAMES {
            let names = &self.entries[frame.start..frame.start + frame.len];
            frame.names = Some(names.iter().map(|(name, _)| name.clone()).collect());
        }
    }

    fn declare_lhs_in_frame(&mut self, ast: &Ast, frame_idx: usize, n: NodeId) {
        if n.has_one_child(ast)
            && let Some(first) = n.get_first_child(ast)
            && first.is_name(ast)
        {
            self.declare_in_frame(ast, frame_idx, first);
        } else {
            NodeUtil::visit_lhs_nodes_in_node_readonly(ast, n, &mut |lhs| {
                self.declare_in_frame(ast, frame_idx, lhs);
            });
        }
    }

    fn scan_vars_in_frame(
        &mut self,
        ast: &Ast,
        frame_idx: usize,
        scope_root: NodeId,
        n: NodeId,
        hoist: bool,
        block: bool,
    ) {
        match n.get_token(ast) {
            Token::VAR => {
                if hoist {
                    self.declare_lhs_in_frame(ast, frame_idx, n);
                }
                return;
            }
            Token::LET | Token::CONST => {
                if block {
                    self.declare_lhs_in_frame(ast, frame_idx, n);
                }
                return;
            }
            Token::IMPORT => {
                if hoist {
                    self.declare_lhs_in_frame(ast, frame_idx, n);
                }
                return;
            }
            Token::EXPORT => {
                let decl = check_not_null!(n.get_first_child(ast));
                self.scan_vars_in_frame(ast, frame_idx, scope_root, decl, hoist, block);
                return;
            }
            Token::FUNCTION => {
                if NodeUtil::is_function_expression(ast, n) || !block {
                    return;
                }
                let fn_name_node = check_not_null!(n.get_first_child(ast));
                if !fn_name_node.get_string_ref(ast).is_empty() {
                    self.declare_in_frame(ast, frame_idx, fn_name_node);
                }
                return;
            }
            Token::CLASS => {
                if NodeUtil::is_class_expression(ast, n) || !block {
                    return;
                }
                let class_name_node = check_not_null!(n.get_first_child(ast));
                if !class_name_node.get_string_ref(ast).is_empty() {
                    self.declare_in_frame(ast, frame_idx, class_name_node);
                }
                return;
            }
            Token::CATCH => {
                if block {
                    self.declare_lhs_in_frame(ast, frame_idx, n);
                }
                let body = check_not_null!(n.get_second_child(ast));
                self.scan_vars_in_frame(ast, frame_idx, scope_root, body, hoist, block);
                return;
            }
            Token::MODULE_BODY if n != scope_root => {
                return;
            }
            _ => {}
        }

        let is_block_start = block && n == scope_root;
        let entering_new_block = !is_block_start && NodeUtil::creates_block_scope(ast, n);
        if entering_new_block && !hoist {
            return;
        }
        if NodeUtil::is_shallow_statement_tree(ast, Some(n)) {
            let child_block = if entering_new_block { false } else { block };
            let mut child = n.get_first_child(ast);
            while let Some(c) = child {
                self.scan_vars_in_frame(ast, frame_idx, scope_root, c, hoist, child_block);
                child = c.get_next(ast);
            }
        }
    }

    fn populate_frame(&mut self, ast: &Ast, frame_idx: usize) {
        let root = self.frames[frame_idx].root;
        let start = self.entries.len();
        self.frames[frame_idx].start = start;
        self.frames[frame_idx].len = 0;
        self.frames[frame_idx].bloom = 0;
        self.frames[frame_idx].populated = true;
        match root.get_token(ast) {
            Token::FUNCTION => {
                let fn_name_node = check_not_null!(root.get_first_child(ast));
                let args = check_not_null!(fn_name_node.get_next(ast));
                self.declare_lhs_in_frame(ast, frame_idx, args);
                if !fn_name_node.get_string_ref(ast).is_empty()
                    && NodeUtil::is_function_expression(ast, root)
                {
                    self.declare_in_frame(ast, frame_idx, fn_name_node);
                }
            }
            Token::CLASS => {
                let class_name_node = check_not_null!(root.get_first_child(ast));
                if !class_name_node.is_empty(ast) && NodeUtil::is_class_expression(ast, root) {
                    self.declare_in_frame(ast, frame_idx, class_name_node);
                }
            }
            Token::MODULE_BODY => {
                self.scan_vars_in_frame(ast, frame_idx, root, root, true, true);
            }
            Token::FOR
            | Token::FOR_OF
            | Token::FOR_AWAIT_OF
            | Token::FOR_IN
            | Token::SWITCH_BODY => {
                self.scan_vars_in_frame(ast, frame_idx, root, root, false, true);
            }
            Token::BLOCK => {
                let hoist = NodeUtil::is_function_block(ast, root)
                    || NodeUtil::is_class_static_block(ast, root);
                self.scan_vars_in_frame(ast, frame_idx, root, root, hoist, true);
            }
            Token::COMPUTED_FIELD_DEF | Token::MEMBER_FIELD_DEF => {}
            _ => {}
        }
    }

    fn is_declared(
        &mut self,
        ast: &Ast,
        global_var_names: &LookupSet<JsString>,
        name: &JsString,
    ) -> bool {
        if global_var_names.contains(name) {
            return true;
        }
        if let Some(imp) = ImplicitVar::of(name)
            && self
                .frames_inside_out()
                .any(|(f, _)| view_is_made_by_scope(ast, f.root, imp))
        {
            return true;
        }
        // Any scope will do, so the declarations of an inner one are collected only if none around
        // it has the name.
        let bit = name_bloom_bit(name);
        if let Some(outer) = &self.outer {
            let declares = |frame: &WorkerScopeFrame| frame.declares(&outer.entries, name, bit);
            if outer.frames.iter().any(declares) {
                return true;
            }
        }
        for idx in 0..self.frames.len() {
            if !self.frames[idx].populated {
                self.populate_frame(ast, idx);
            }
            if self.frames[idx].declares(&self.entries, name, bit) {
                return true;
            }
        }
        false
    }

    fn resolve_local_decl(&mut self, ast: &Ast, name: &JsString) -> Option<NodeId> {
        if let Some(last) = self.frames.len().checked_sub(1) {
            self.ensure_populated_through(ast, last);
        }
        let imp = ImplicitVar::of(name);
        let bit = name_bloom_bit(name);
        for (frame, entries) in self.frames_inside_out() {
            if frame.declares(entries, name, bit) {
                return entries[frame.start..frame.start + frame.len]
                    .iter()
                    .find(|(existing, _)| existing == name)
                    .map(|&(_, node)| node);
            }
            if let Some(imp) = imp
                && view_is_made_by_scope(ast, frame.root, imp)
            {
                return None;
            }
        }
        None
    }

    #[inline]
    fn creates_block_scope(&self, ast: &Ast, n: NodeId) -> bool {
        match n.get_token(ast) {
            Token::BLOCK => {
                if self.may_contain_synthetic_blocks && n.is_synthetic_block(ast) {
                    return false;
                }
                n.get_parent(ast)
                    .is_some_and(|p| !NodeUtil::is_switch_case(ast, p) && !p.is_catch(ast))
            }
            Token::FOR
            | Token::FOR_IN
            | Token::FOR_OF
            | Token::FOR_AWAIT_OF
            | Token::SWITCH_BODY
            | Token::CLASS => true,
            _ => false,
        }
    }
}

struct WorkerSuperContext {
    context_node: NodeId,
    kind: WorkerSuperContextKind,
}

enum WorkerSuperContextKind {
    SuperPropertyAccessAllowed,
    SuperNotAllowed,
    Method { is_class_method: bool },
    Constructor(WorkerSuperConstructor),
    ConstructorArrow { constructor_context: usize },
}

struct WorkerSuperConstructor {
    has_parent_class: bool,
    has_instance_elements: bool,
    first_super_call: Option<NodeId>,
    root_level_super_call: Option<NodeId>,
    has_multiple_super_calls: bool,
    returns_a_value: bool,
    returns_before_root_level_super_call: bool,
    this_accessed_before_super: Option<NodeId>,
    super_property_accessed_before_super_call: Option<NodeId>,
}

/// Rust-only (performance divergence): `&Ast`-only `CheckSuper` mirror for parallel
/// `traverse_leading` workers. Reuses the enclosing `SuperNotAllowed` context on plain non-method
/// functions to avoid allocating a context for every ES5 function.
struct WorkerCheckSuper {
    contexts: Vec<WorkerSuperContext>,
    context_stack: Vec<usize>,
    errors: Vec<JSError>,
}

impl WorkerCheckSuper {
    fn new(root: NodeId) -> Self {
        let mut contexts = Vec::with_capacity(8);
        contexts.push(WorkerSuperContext {
            context_node: root,
            kind: WorkerSuperContextKind::SuperNotAllowed,
        });
        Self {
            contexts,
            context_stack: vec![0],
            errors: Vec::new(),
        }
    }

    fn new_context(&mut self, context: WorkerSuperContext) -> usize {
        self.contexts.push(context);
        self.contexts.len() - 1
    }

    fn should_traverse(&mut self, ast: &Ast, n: NodeId) {
        match n.get_token(ast) {
            Token::FUNCTION => {
                let current_context = *self.context_stack.last().unwrap();
                let new_context = if NodeUtil::is_method_declaration(ast, n) {
                    if NodeUtil::is_es6_constructor(ast, n) {
                        check_argument!(
                            NodeUtil::is_es6_constructor(ast, n),
                            "%s",
                            n.to_string(ast)
                        );
                        let class_node = NodeUtil::get_enclosing_class(ast, n).unwrap();
                        let has_parent_class =
                            !class_node.get_second_child(ast).unwrap().is_empty(ast);
                        let has_instance_elements =
                            NodeUtil::has_instance_elements(ast, class_node);
                        self.new_context(WorkerSuperContext {
                            context_node: n,
                            kind: WorkerSuperContextKind::Constructor(WorkerSuperConstructor {
                                has_parent_class,
                                has_instance_elements,
                                first_super_call: None,
                                root_level_super_call: None,
                                has_multiple_super_calls: false,
                                returns_a_value: false,
                                returns_before_root_level_super_call: false,
                                this_accessed_before_super: None,
                                super_property_accessed_before_super_call: None,
                            }),
                        })
                    } else {
                        let obj_lit_or_class_members = check_not_null!(n.get_grandparent(ast));
                        let is_class_method = if obj_lit_or_class_members.is_object_lit(ast) {
                            false
                        } else {
                            check_state!(
                                obj_lit_or_class_members.is_class_members(ast),
                                "%s",
                                obj_lit_or_class_members.to_string(ast)
                            );
                            true
                        };
                        self.new_context(WorkerSuperContext {
                            context_node: n,
                            kind: WorkerSuperContextKind::Method { is_class_method },
                        })
                    }
                } else if n.is_arrow_function(ast) {
                    match self.contexts[current_context].kind {
                        WorkerSuperContextKind::Constructor(_) => {
                            self.new_context(WorkerSuperContext {
                                context_node: n,
                                kind: WorkerSuperContextKind::ConstructorArrow {
                                    constructor_context: current_context,
                                },
                            })
                        }
                        _ => current_context,
                    }
                } else if matches!(
                    self.contexts[current_context].kind,
                    WorkerSuperContextKind::SuperNotAllowed
                ) {
                    current_context
                } else {
                    self.new_context(WorkerSuperContext {
                        context_node: n,
                        kind: WorkerSuperContextKind::SuperNotAllowed,
                    })
                };
                if new_context != current_context {
                    self.context_stack.push(new_context);
                }
            }
            Token::MEMBER_FIELD_DEF => {
                let ctx = self.new_context(WorkerSuperContext {
                    context_node: n,
                    kind: WorkerSuperContextKind::SuperPropertyAccessAllowed,
                });
                self.context_stack.push(ctx);
            }
            Token::BLOCK if NodeUtil::is_class_static_block(ast, n) => {
                let ctx = self.new_context(WorkerSuperContext {
                    context_node: n,
                    kind: WorkerSuperContextKind::SuperPropertyAccessAllowed,
                });
                self.context_stack.push(ctx);
            }
            _ => {}
        }
    }

    fn visit_super_constructor_call(&mut self, ast: &Ast, context: usize, super_node: NodeId) {
        let context_node = self.contexts[context].context_node;
        match &mut self.contexts[context].kind {
            WorkerSuperContextKind::SuperPropertyAccessAllowed
            | WorkerSuperContextKind::SuperNotAllowed => {
                self.errors
                    .push(JSError::make(ast, super_node, &INVALID_SUPER_CALL, &[]));
            }
            WorkerSuperContextKind::Method { is_class_method } => {
                if *is_class_method {
                    let parent = check_not_null!(context_node.get_parent(ast));
                    let prop_name = if parent.is_member_function_def(ast)
                        || parent.is_getter_def(ast)
                        || parent.is_setter_def(ast)
                    {
                        Some(parent.get_string(ast).to_string())
                    } else {
                        None
                    };
                    if let Some(prop_name) = prop_name {
                        self.errors.push(JSError::make(
                            ast,
                            super_node,
                            &INVALID_SUPER_CALL_WITH_SUGGESTION,
                            &[prop_name.as_str()],
                        ));
                    } else {
                        self.errors
                            .push(JSError::make(ast, super_node, &INVALID_SUPER_CALL, &[]));
                    }
                } else {
                    self.errors
                        .push(JSError::make(ast, super_node, &INVALID_SUPER_CALL, &[]));
                }
            }
            WorkerSuperContextKind::Constructor(constructor) => {
                if constructor.first_super_call.is_none() {
                    constructor.first_super_call = Some(super_node);
                } else {
                    constructor.has_multiple_super_calls = true;
                }
                let call = super_node.get_parent(ast).unwrap();
                if constructor.root_level_super_call.is_none()
                    && NodeUtil::get_enclosing_statement(ast, call)
                        .unwrap()
                        .get_parent(ast)
                        == Some(NodeUtil::get_function_body(ast, context_node))
                    && NodeUtil::is_executed_exactly_once(ast, call)
                {
                    constructor.root_level_super_call = Some(super_node);
                }
            }
            WorkerSuperContextKind::ConstructorArrow {
                constructor_context,
            } => {
                let constructor_context = *constructor_context;
                self.errors
                    .push(JSError::make(ast, super_node, &SUPER_CALL_IN_ARROW, &[]));
                let WorkerSuperContextKind::Constructor(constructor) =
                    &mut self.contexts[constructor_context].kind
                else {
                    unreachable!("ConstructorArrow refers to Constructor")
                };
                if constructor.first_super_call.is_none() {
                    constructor.first_super_call = Some(super_node);
                }
                if constructor.root_level_super_call.is_none() {
                    constructor.root_level_super_call = Some(super_node);
                }
            }
        }
    }

    fn visit_super_property_access(&mut self, ast: &Ast, context: usize, super_node: NodeId) {
        match &mut self.contexts[context].kind {
            WorkerSuperContextKind::SuperPropertyAccessAllowed
            | WorkerSuperContextKind::Method { .. } => {}
            WorkerSuperContextKind::SuperNotAllowed => {
                self.errors
                    .push(JSError::make(ast, super_node, &INVALID_SUPER_ACCESS, &[]));
            }
            WorkerSuperContextKind::Constructor(constructor) => {
                if constructor.first_super_call.is_none() {
                    constructor.super_property_accessed_before_super_call = Some(super_node);
                }
            }
            WorkerSuperContextKind::ConstructorArrow {
                constructor_context,
            } => {
                let constructor_context = *constructor_context;
                self.visit_super_property_access(ast, constructor_context, super_node);
            }
        }
    }

    fn visit(&mut self, ast: &Ast, n: NodeId, token: Token) {
        let current_context = *self.context_stack.last().unwrap();
        match token {
            Token::SUPER => {
                let parent = n.get_parent(ast).unwrap();
                if parent.is_call(ast) && n.is_first_child_of(ast, Some(parent)) {
                    // Deferred to parent CALL node.
                } else if NodeUtil::is_normal_get(ast, parent)
                    && n.is_first_child_of(ast, Some(parent))
                {
                    self.visit_super_property_access(ast, current_context, n);
                } else {
                    self.errors
                        .push(JSError::make(ast, n, &INVALID_SUPER_USAGE, &[]));
                }
            }
            Token::CALL => {
                let callee = n.get_first_child(ast).unwrap();
                if callee.is_super(ast) {
                    self.visit_super_constructor_call(ast, current_context, callee);
                }
            }
            Token::THIS => {
                if let WorkerSuperContextKind::Constructor(constructor) =
                    &mut self.contexts[current_context].kind
                    && constructor.first_super_call.is_none()
                {
                    constructor.this_accessed_before_super = Some(n);
                }
            }
            Token::RETURN => {
                if let WorkerSuperContextKind::Constructor(constructor) =
                    &mut self.contexts[current_context].kind
                {
                    if n.has_children(ast) {
                        constructor.returns_a_value = true;
                    }
                    if constructor.root_level_super_call.is_none() {
                        constructor.returns_before_root_level_super_call = true;
                    }
                }
            }
            _ => {}
        }
        if n == self.contexts[current_context].context_node {
            if let WorkerSuperContextKind::Constructor(constructor) =
                &self.contexts[current_context].kind
            {
                let context_node = self.contexts[current_context].context_node;
                if !constructor.has_parent_class {
                    if let Some(first_super_call) = constructor.first_super_call {
                        self.errors.push(JSError::make(
                            ast,
                            first_super_call,
                            &INVALID_SUPER_CALL,
                            &[],
                        ));
                    }
                } else {
                    if constructor.first_super_call.is_none() {
                        self.errors.push(JSError::make(
                            ast,
                            context_node.get_parent(ast).unwrap(),
                            if constructor.returns_a_value {
                                &RETURN_WITHOUT_CALL_TO_SUPER
                            } else {
                                &MISSING_CALL_TO_SUPER
                            },
                            &[],
                        ));
                    } else if constructor.has_instance_elements
                        && (constructor.root_level_super_call.is_none()
                            || constructor.returns_before_root_level_super_call
                            || constructor.has_multiple_super_calls)
                    {
                        self.errors.push(JSError::make(
                            ast,
                            context_node.get_parent(ast).unwrap(),
                            &MISSING_ROOT_LEVEL_CALL_TO_SUPER,
                            &[],
                        ));
                    }
                    if let Some(this_node) = constructor.this_accessed_before_super {
                        self.errors
                            .push(JSError::make(ast, this_node, &THIS_BEFORE_SUPER, &[]));
                    }
                    if let Some(super_prop) = constructor.super_property_accessed_before_super_call
                    {
                        self.errors.push(JSError::make(
                            ast,
                            super_prop,
                            &SUPER_ACCESS_BEFORE_SUPER_CONSTRUCTOR,
                            &[],
                        ));
                    }
                }
            }
            self.context_stack.pop();
        }
    }
}

enum LeaderEventKind {
    Error(JSError),
    JsDocTypeRewrite(NodeId, JsString),
}

struct LeaderEvent {
    node: NodeId,
    kind: LeaderEventKind,
}

#[derive(Default)]
struct ScriptCheckResult {
    leader_events: Vec<LeaderEvent>,
    strict_errors: Vec<JSError>,
    non_extern_errors: Vec<JSError>,
    strict_gave_up: bool,
    super_errors: Vec<JSError>,
    side_effect_events: Vec<SideEffectEvent>,
    saw_protector_name: bool,
    saw_j2cl_protector_name: bool,
    regexp_errors: Vec<JSError>,
    global_reg_exp_properties_used: bool,
}

impl ScriptCheckResult {
    /// How much was noted so far.
    fn counts(&self) -> [usize; 10] {
        [
            self.leader_events.len(),
            self.strict_errors.len(),
            self.non_extern_errors.len(),
            self.strict_gave_up.into(),
            self.super_errors.len(),
            self.side_effect_events.len(),
            self.saw_protector_name.into(),
            self.saw_j2cl_protector_name.into(),
            self.regexp_errors.len(),
            self.global_reg_exp_properties_used.into(),
        ]
    }
}

/// Rust-only (performance divergence): sibling statements of a large script that the walk of the
/// script leaves to another worker, with the state of the walk where it stands.
struct DeferredStatements {
    parent: NodeId,
    first: NodeId,
    count: usize,
    chars: usize,
    scopes: Option<Arc<WorkerScopeStack>>,
    current_hoist_scope_root: Option<NodeId>,
    super_context_node: NodeId,
    module_imports: Arc<LookupSet<JsString>>,
    module_imports_bloom: u64,
}

/// Rust-only (performance divergence): what the walk of one script found, in traversal order.
enum CheckSegment {
    Found(ScriptCheckResult),
    /// What the worker of these statements finds belongs here.
    Deferred(DeferredStatements),
}

struct ParallelChecksCtx<'a> {
    ast: &'a Ast,
    coding_convention: &'a dyn CodingConvention,
    ast_analyzer: AstAnalyzer,
    global_var_names: LookupSet<JsString>,
    default_level: CheckLevel,
    check_side_effects_report: bool,
    check_reg_exp: bool,
    may_contain_synthetic_blocks: bool,
}

struct ScriptWorker<'a> {
    ctx: &'a ParallelChecksCtx<'a>,
    scopes: WorkerScopeStack,
    current_hoist_scope_root: Option<NodeId>,
    module_imports: Arc<LookupSet<JsString>>,
    module_imports_bloom: u64,
    check_super: WorkerCheckSuper,
    jsdoc_errors_scratch: Vec<JSError>,
    jsdoc_rewrites_scratch: Vec<(NodeId, JsString)>,
    result: ScriptCheckResult,
    /// The source length of the statement runs left to other workers (`usize::MAX`: none are).
    deferred_run_chars: usize,
    segments: Vec<CheckSegment>,
}

impl<'a> ScriptWorker<'a> {
    /// Checks one script. With `deferred_run_chars`, runs of statements of that source length are
    /// left as `CheckSegment::Deferred` for `run_statements`.
    fn run_script(
        ctx: &'a ParallelChecksCtx<'a>,
        root: NodeId,
        script: NodeId,
        deferred_run_chars: usize,
    ) -> Vec<CheckSegment> {
        let mut module_imports = LookupSet::default();
        let mut module_imports_bloom = 0u64;
        if let Some(first) = script.get_first_child(ctx.ast)
            && first.is_module_body(ctx.ast)
        {
            let mut stmt = first.get_first_child(ctx.ast);
            while let Some(s) = stmt {
                if s.is_import(ctx.ast) {
                    NodeUtil::visit_lhs_nodes_in_node_readonly(ctx.ast, s, &mut |lhs| {
                        let name = lhs.get_string_ref(ctx.ast);
                        module_imports_bloom |= name_bloom_bit(name);
                        module_imports.insert(name.clone());
                    });
                }
                stmt = s.get_next(ctx.ast);
            }
        }
        let mut worker = Self {
            ctx,
            scopes: WorkerScopeStack::new(ctx.may_contain_synthetic_blocks),
            current_hoist_scope_root: None,
            module_imports: Arc::new(module_imports),
            module_imports_bloom,
            check_super: WorkerCheckSuper::new(root),
            jsdoc_errors_scratch: Vec::new(),
            jsdoc_rewrites_scratch: Vec::new(),
            result: ScriptCheckResult::default(),
            deferred_run_chars,
            segments: Vec::new(),
        };
        worker.walk_branch(script, Some(root));
        check_state!(worker.check_super.context_stack.len() == 1);
        worker.finish_segment();
        worker.segments
    }

    /// Checks statements that `run_script` deferred, in the state its walk had there.
    fn run_statements(
        ctx: &'a ParallelChecksCtx<'a>,
        statements: &DeferredStatements,
    ) -> ScriptCheckResult {
        let mut scopes = WorkerScopeStack::new(ctx.may_contain_synthetic_blocks);
        scopes.outer.clone_from(&statements.scopes);
        let mut worker = Self {
            ctx,
            scopes,
            current_hoist_scope_root: statements.current_hoist_scope_root,
            module_imports: Arc::clone(&statements.module_imports),
            module_imports_bloom: statements.module_imports_bloom,
            check_super: WorkerCheckSuper::new(statements.super_context_node),
            jsdoc_errors_scratch: Vec::new(),
            jsdoc_rewrites_scratch: Vec::new(),
            result: ScriptCheckResult::default(),
            deferred_run_chars: usize::MAX,
            segments: Vec::new(),
        };
        let mut next = Some(statements.first);
        for _ in 0..statements.count {
            let statement = next.expect("deferred statements are siblings");
            worker.walk_branch(statement, Some(statements.parent));
            next = statement.get_next(ctx.ast);
        }
        check_state!(worker.check_super.context_stack.len() == 1);
        worker.result.super_errors = worker.check_super.errors;
        worker.result
    }

    /// Ends the segment of what the walk found since the last deferred statements.
    fn finish_segment(&mut self) {
        let mut found = std::mem::take(&mut self.result);
        found.super_errors = std::mem::take(&mut self.check_super.errors);
        self.segments.push(CheckSegment::Found(found));
    }

    /// Walks the children of `n`, or defers them: all of the walk's state is then the scopes, the
    /// hoist scope and the `super` context, and a `SuperNotAllowed` one records nothing.
    fn walk_children(&mut self, n: NodeId) {
        let ast = self.ctx.ast;
        let mut child = n.get_first_child(ast);
        let run_chars = self.deferred_run_chars;
        if run_chars == usize::MAX
            || !matches!(
                n.get_token(ast),
                Token::SCRIPT | Token::MODULE_BODY | Token::BLOCK
            )
            || (n.get_length(ast).max(0) as usize) < run_chars
        {
            while let Some(c) = child {
                self.walk_branch(c, Some(n));
                child = c.get_next(ast);
            }
            return;
        }
        let super_context =
            &self.check_super.contexts[*self.check_super.context_stack.last().unwrap()];
        let super_context_node = super_context.context_node;
        let can_defer = matches!(super_context.kind, WorkerSuperContextKind::SuperNotAllowed);
        let scopes = if can_defer {
            self.scopes.share(ast)
        } else {
            None
        };
        let mut run: Option<DeferredStatements> = None;
        while let Some(c) = child {
            let chars = c.get_length(ast).max(0) as usize;
            // A statement much longer than a run is walked here: it may hold blocks to defer.
            if !can_defer || chars >= run_chars.saturating_mul(3) {
                self.defer_statements(run.take());
                self.walk_branch(c, Some(n));
            } else {
                let current = run.get_or_insert_with(|| DeferredStatements {
                    parent: n,
                    first: c,
                    count: 0,
                    chars: 0,
                    scopes: scopes.clone(),
                    current_hoist_scope_root: self.current_hoist_scope_root,
                    super_context_node,
                    module_imports: Arc::clone(&self.module_imports),
                    module_imports_bloom: self.module_imports_bloom,
                });
                current.count += 1;
                current.chars += chars;
                if current.chars >= run_chars {
                    self.defer_statements(run.take());
                }
            }
            child = c.get_next(ast);
        }
        self.defer_statements(run);
    }

    fn defer_statements(&mut self, run: Option<DeferredStatements>) {
        if let Some(run) = run {
            self.finish_segment();
            self.segments.push(CheckSegment::Deferred(run));
        }
    }

    fn walk_branch(&mut self, n: NodeId, parent: Option<NodeId>) {
        let ast = self.ctx.ast;
        let token = n.get_token(ast);
        match token {
            Token::FUNCTION => {
                self.check_super.should_traverse(ast, n);
                let fn_name = n.get_first_child(ast).unwrap();
                let is_function_declaration =
                    parent.is_some() && NodeUtil::is_function_declaration(ast, n);
                if is_function_declaration {
                    self.walk_branch(fn_name, Some(n));
                }
                let prev_hoist = self.current_hoist_scope_root;
                self.current_hoist_scope_root = Some(n);
                self.scopes.push(n);
                if !is_function_declaration {
                    self.walk_branch(fn_name, Some(n));
                }
                let args = fn_name.get_next(ast).unwrap();
                let body = args.get_next(ast).unwrap();
                self.walk_branch(args, Some(n));
                self.walk_branch(body, Some(n));
                self.scopes.pop();
                self.current_hoist_scope_root = prev_hoist;
                self.visit_node(n, parent, token);
                return;
            }
            Token::MODULE_BODY => {
                self.current_hoist_scope_root = Some(n);
                self.scopes.push(n);
                self.walk_children(n);
                self.visit_node(n, parent, token);
                self.scopes.pop();
                self.current_hoist_scope_root = None;
                return;
            }
            Token::CLASS => {
                let class_name = n.get_first_child(ast).unwrap();
                let extends_clause = class_name.get_next(ast).unwrap();
                let body = extends_clause.get_next(ast).unwrap();
                let is_class_expression = NodeUtil::is_class_expression(ast, n);
                self.walk_branch(extends_clause, Some(n));
                if !is_class_expression {
                    self.walk_branch(class_name, Some(n));
                }
                self.scopes.push(n);
                if is_class_expression {
                    self.walk_branch(class_name, Some(n));
                }
                self.walk_branch(body, Some(n));
                self.scopes.pop();
                self.visit_node(n, parent, token);
                return;
            }
            Token::CLASS_MEMBERS => {
                let mut child = n.get_first_child(ast);
                while let Some(c) = child {
                    if c.is_computed_prop(ast) || c.is_computed_field_def(ast) {
                        self.walk_branch(c.get_first_child(ast).unwrap(), Some(c));
                    }
                    child = c.get_next(ast);
                }
                let mut child = n.get_first_child(ast);
                while let Some(c) = child {
                    match c.get_token(ast) {
                        Token::COMPUTED_PROP => {
                            self.walk_branch(c.get_last_child(ast).unwrap(), Some(c));
                            self.visit_node(c, Some(n), Token::COMPUTED_PROP);
                        }
                        Token::COMPUTED_FIELD_DEF => {
                            let prev_hoist = self.current_hoist_scope_root;
                            self.current_hoist_scope_root = Some(n);
                            self.scopes.push(c);
                            if c.has_two_children(ast) {
                                self.walk_branch(c.get_last_child(ast).unwrap(), Some(c));
                            }
                            self.visit_node(c, Some(n), Token::COMPUTED_FIELD_DEF);
                            self.scopes.pop();
                            self.current_hoist_scope_root = prev_hoist;
                        }
                        Token::MEMBER_FIELD_DEF => {
                            let prev_hoist = self.current_hoist_scope_root;
                            self.current_hoist_scope_root = Some(n);
                            self.scopes.push(c);
                            self.walk_branch(c, Some(n));
                            self.scopes.pop();
                            self.current_hoist_scope_root = prev_hoist;
                        }
                        _ => self.walk_branch(c, Some(n)),
                    }
                    child = c.get_next(ast);
                }
                self.visit_node(n, parent, token);
                return;
            }
            Token::MEMBER_FIELD_DEF | Token::BLOCK => {
                self.check_super.should_traverse(ast, n);
            }
            _ => {}
        }

        let creates_block_scope = matches!(
            token,
            Token::BLOCK
                | Token::FOR
                | Token::FOR_IN
                | Token::FOR_OF
                | Token::FOR_AWAIT_OF
                | Token::SWITCH_BODY
        ) && self.scopes.creates_block_scope(ast, n);
        let prev_hoist = self.current_hoist_scope_root;
        if creates_block_scope {
            self.scopes.push(n);
            if NodeUtil::is_class_static_block(ast, n) {
                self.current_hoist_scope_root = Some(n);
            }
        }
        self.walk_children(n);
        if creates_block_scope {
            self.scopes.pop();
            self.current_hoist_scope_root = prev_hoist;
        }
        self.visit_node(n, parent, token);
    }

    #[inline]
    fn in_module_hoist_scope(&self, ast: &Ast) -> bool {
        let Some(mut module_root) = self.current_hoist_scope_root else {
            return false;
        };
        if module_root.is_function(ast) {
            module_root = module_root.get_last_child(ast).unwrap();
        }
        NodeUtil::is_module_scope_root(ast, module_root)
    }

    fn report_strict(&mut self, n: NodeId, diagnostic: &'static DiagnosticType, args: &[&str]) {
        self.result.strict_errors.push(
            JSError::builder(diagnostic, args)
                .set_level(self.ctx.default_level)
                .set_node(self.ctx.ast, n)
                .build(),
        );
    }

    fn report_non_extern(&mut self, n: NodeId, diagnostic: &'static DiagnosticType, args: &[&str]) {
        self.result.non_extern_errors.push(
            JSError::builder(diagnostic, args)
                .set_level(self.ctx.default_level)
                .set_node(self.ctx.ast, n)
                .build(),
        );
    }

    fn check_object_literal_or_class(&mut self, n: NodeId) {
        let ast = self.ctx.ast;
        if n.get_first_child(ast) == n.get_last_child(ast) {
            return;
        }
        let mut getters: LookupSet<JsString> = LookupSet::default();
        let mut setters: LookupSet<JsString> = LookupSet::default();
        let mut static_getters: LookupSet<JsString> = LookupSet::default();
        let mut static_setters: LookupSet<JsString> = LookupSet::default();
        let mut key = n.get_last_child(ast);
        while let Some(k) = key {
            if k.is_empty(ast)
                || k.is_computed_prop(ast)
                || k.is_spread(ast)
                || k.is_computed_field_def(ast)
                || NodeUtil::is_class_static_block(ast, k)
            {
                key = k.get_previous(ast);
                continue;
            }
            let key_name = k.get_string(ast);
            if !k.is_setter_def(ast) {
                let set = if k.is_static_member(ast) {
                    &mut static_getters
                } else {
                    &mut getters
                };
                if !set.insert(key_name.clone()) {
                    self.report_strict(k, &DUPLICATE_MEMBER, &[&key_name.to_string()]);
                }
            }
            if !k.is_getter_def(ast) {
                let set = if k.is_static_member(ast) {
                    &mut static_setters
                } else {
                    &mut setters
                };
                if !set.insert(key_name.clone()) {
                    self.report_strict(k, &DUPLICATE_MEMBER, &[&key_name.to_string()]);
                }
            }
            key = k.get_previous(ast);
        }
    }

    /// Rust-only (performance divergence): whether no check has anything to do or to note at `n`,
    /// which goes for most nodes: one without JSDoc, whose token or name none of the checks looks
    /// for, and whose value its parent uses. Java calls every check at every node. A build with
    /// debug assertions still does, and compares.
    #[inline]
    fn is_quiet(&self, n: NodeId, parent: Option<NodeId>, token: Token) -> bool {
        /// The tokens that `check_node` and what it calls look for, whatever the parent is, but for
        /// those told apart below.
        static LOOKED_FOR: TokenSet = TokenSet::of(&[
            Token::ROOT,
            Token::SCRIPT,
            Token::MODULE_BODY,
            // CheckJSDoc
            Token::FUNCTION,
            Token::ITER_REST,
            Token::OBJECT_REST,
            Token::DEFAULT_VALUE,
            // Es6CheckModule, StrictModeCheck
            Token::THIS,
            Token::GETELEM,
            Token::ASSIGN,
            Token::DELPROP,
            Token::OBJECTLIT,
            Token::CLASS,
            Token::WITH,
            // CheckSuper
            Token::SUPER,
            Token::RETURN,
            Token::MEMBER_FIELD_DEF,
            Token::BLOCK,
            // CheckRegExp
            Token::REGEXP,
        ]);
        /// The parents that `NodeUtil::is_expression_result_used` tells apart.
        static MAY_IGNORE_CHILD: TokenSet = TokenSet::of(&[
            Token::BLOCK,
            Token::EXPR_RESULT,
            Token::CAST,
            Token::HOOK,
            Token::AND,
            Token::OR,
            Token::COALESCE,
            Token::COMMA,
            Token::FOR,
        ]);
        let ast = self.ctx.ast;
        if LOOKED_FOR.contains(token)
            || ast.node_has_any_prop(n, 1 << Prop::JSDOC_INFO as u8)
            || parent.is_none_or(|parent| MAY_IGNORE_CHILD.contains(parent.get_token(ast)))
        {
            return false;
        }
        match token {
            Token::NAME => {
                let name = n.get_string_ref(ast);
                // As long as "eval", "RegExp", "arguments" or a name of a protector function.
                !matches!(name.length(), 4 | 6 | 9 | 15 | 19)
                    && (self.module_imports_bloom == 0
                        || self.module_imports_bloom & name_bloom_bit(name) == 0)
            }
            Token::GETPROP => {
                // As long as "callee" and "caller"; the other property may be one of an import.
                n.get_string_ref(ast).length() != 6
                    && (self.module_imports_bloom == 0
                        || !n.get_first_child(ast).unwrap().is_name(ast))
            }
            Token::CALL => !n.get_first_child(ast).unwrap().is_super(ast),
            _ => true,
        }
    }

    #[inline]
    fn visit_node(&mut self, n: NodeId, parent: Option<NodeId>, token: Token) {
        if !self.is_quiet(n, parent, token) {
            self.check_node(n, parent, token);
        } else if cfg!(debug_assertions) {
            let before = self.result.counts();
            self.check_node(n, parent, token);
            assert_eq!(self.result.counts(), before, "{token} is not quiet");
        }
    }

    fn check_node(&mut self, n: NodeId, parent: Option<NodeId>, token: Token) {
        let ast = self.ctx.ast;

        // 1. CheckJSDoc (leader callback #1)
        CheckJSDoc::visit_node_readonly(
            ast,
            self.ctx.coding_convention,
            /* in_externs= */ false,
            n,
            &mut self.jsdoc_errors_scratch,
            &mut self.jsdoc_rewrites_scratch,
        );
        if !self.jsdoc_errors_scratch.is_empty() {
            for error in self.jsdoc_errors_scratch.drain(..) {
                self.result.leader_events.push(LeaderEvent {
                    node: n,
                    kind: LeaderEventKind::Error(error),
                });
            }
        }
        if !self.jsdoc_rewrites_scratch.is_empty() {
            for (type_ref_node, new_name) in self.jsdoc_rewrites_scratch.drain(..) {
                self.result.leader_events.push(LeaderEvent {
                    node: n,
                    kind: LeaderEventKind::JsDocTypeRewrite(type_ref_node, new_name),
                });
            }
        }

        // 2. Es6CheckModule (leader callback #2)
        match token {
            Token::THIS if self.in_module_hoist_scope(ast) => {
                self.result.leader_events.push(LeaderEvent {
                    node: n,
                    kind: LeaderEventKind::Error(JSError::make(
                        ast,
                        n,
                        &ES6_MODULE_REFERENCES_THIS,
                        &[],
                    )),
                });
            }
            Token::GETPROP | Token::GETELEM => {
                if self.module_imports_bloom != 0
                    && let Some(first) = n.get_first_child(ast)
                    && first.is_name(ast)
                {
                    let name = first.get_string_ref(ast);
                    if self.module_imports_bloom & name_bloom_bit(name) != 0
                        && self.module_imports.contains(name)
                        && NodeUtil::is_l_value(ast, n)
                        && !NodeUtil::is_declaration_l_value(ast, n)
                        && let Some(decl_node) = self.scopes.resolve_local_decl(ast, name)
                        && decl_node.is_import_star(ast)
                    {
                        let decl_name = decl_node.get_string_ref(ast).to_string();
                        self.result.leader_events.push(LeaderEvent {
                            node: n,
                            kind: LeaderEventKind::Error(JSError::make(
                                ast,
                                n,
                                &IMPORT_CANNOT_BE_REASSIGNED,
                                &[decl_name.as_str()],
                            )),
                        });
                    }
                }
            }
            Token::NAME if self.module_imports_bloom != 0 => {
                let name = n.get_string_ref(ast);
                if self.module_imports_bloom & name_bloom_bit(name) != 0
                    && self.module_imports.contains(name)
                    && NodeUtil::is_l_value(ast, n)
                    && !NodeUtil::is_declaration_l_value(ast, n)
                    && let Some(decl_node) = self.scopes.resolve_local_decl(ast, name)
                    && decl_node != n
                    && NodeUtil::is_imported_name(ast, decl_node)
                {
                    let decl_name = decl_node.get_string_ref(ast).to_string();
                    self.result.leader_events.push(LeaderEvent {
                        node: n,
                        kind: LeaderEventKind::Error(JSError::make(
                            ast,
                            n,
                            &IMPORT_CANNOT_BE_REASSIGNED,
                            &[decl_name.as_str()],
                        )),
                    });
                }
            }
            _ => {}
        }

        // 3. StrictModeCheck & 4. NonExternChecks
        match token {
            Token::ASSIGN => {
                let first = n.get_first_child(ast).unwrap();
                if first.is_name(ast) {
                    let name = first.get_string_ref(ast);
                    if name == "arguments" {
                        self.report_strict(n, &ARGUMENTS_ASSIGNMENT, &[]);
                    } else if name == "eval" {
                        self.report_strict(n, &EVAL_ASSIGNMENT, &[]);
                    }
                }
            }
            Token::DELPROP if n.get_first_child(ast).is_some_and(|c| c.is_name(ast)) => {
                self.result.strict_gave_up = true;
            }
            Token::OBJECTLIT => self.check_object_literal_or_class(n),
            Token::CLASS => {
                let last = n.get_last_child(ast).unwrap();
                self.check_object_literal_or_class(last);
            }
            Token::WITH => {
                let allow_with = n
                    .get_jsdoc_info_ref(ast)
                    .is_some_and(|info| info.has_suppression("with"));
                if !allow_with {
                    self.report_strict(n, &USE_OF_WITH, &[]);
                }
            }
            Token::NAME if StrictModeCheck::is_declaration(ast, n) => {
                let name = n.get_string_ref(ast);
                if name == "eval" {
                    self.report_non_extern(n, &EVAL_DECLARATION, &[]);
                } else if name == "arguments" {
                    self.report_non_extern(n, &ARGUMENTS_DECLARATION, &[]);
                }
            }
            Token::GETPROP => {
                let name = n.get_string_ref(ast);
                if name == "callee" {
                    let target = n.get_first_child(ast).unwrap();
                    if target.is_name(ast) && target.get_string_ref(ast) == "arguments" {
                        self.report_non_extern(n, &ARGUMENTS_CALLEE_FORBIDDEN, &[]);
                    }
                } else if name == "caller" {
                    let target = n.get_first_child(ast).unwrap();
                    if target.is_name(ast) && target.get_string_ref(ast) == "arguments" {
                        self.report_non_extern(n, &ARGUMENTS_CALLER_FORBIDDEN, &[]);
                    }
                }
            }
            _ => {}
        }

        // 5. CheckSuper
        self.check_super.visit(ast, n, token);

        // 6. CheckSideEffects
        self.visit_side_effects(n, parent, token);

        // 7. CheckRegExp
        if self.ctx.check_reg_exp {
            self.visit_reg_exp(n, parent, token);
        }
    }

    fn visit_side_effects(&mut self, n: NodeId, parent: Option<NodeId>, token: Token) {
        let ast = self.ctx.ast;
        if matches!(
            token,
            Token::EMPTY | Token::COMMA | Token::EXPR_RESULT | Token::BLOCK
        ) {
            return;
        }
        if token == Token::NAME {
            let name = n.get_string_ref(ast);
            let len = name.length();
            if len == CheckSideEffects::PROTECTOR_FN.len() && name == CheckSideEffects::PROTECTOR_FN
            {
                self.result.saw_protector_name = true;
            } else if len == CheckSideEffects::J2CL_PROTECTOR_FN.len()
                && name == CheckSideEffects::J2CL_PROTECTOR_FN
            {
                self.result.saw_j2cl_protector_name = true;
            }
        }
        if parent.is_none() {
            return;
        }
        if n.get_jsdoc_info_ref(ast).is_some() && n.is_qualified_name(ast) {
            return;
        }
        if token == Token::STRINGLIT
            && n.get_parent(ast).unwrap().is_expr_result(ast)
            && n.get_grandparent(ast).unwrap().is_script(ast)
            && n.get_source_file_name(ast)
                .unwrap()
                .starts_with(AbstractCompiler::RUNTIME_LIB_DIR)
            && n.get_string_ref(ast).starts_with("require ")
        {
            return;
        }
        if token == Token::VOID || NodeUtil::is_expression_result_used(ast, n) {
            return;
        }
        let is_simple_op = NodeUtil::is_simple_operator(ast, n)
            || token == Token::GETPROP
            || token == Token::GETELEM;
        let lacks_side_effects = is_simple_op || {
            let mut cx = TypedAstAnalyzerContext {
                ast,
                type_registry: None,
            };
            !self.ctx.ast_analyzer.may_have_side_effects(&mut cx, n)
        };
        if lacks_side_effects {
            if self.ctx.check_side_effects_report {
                let mut msg = String::from("This code lacks side-effects. Is there a bug?");
                if token == Token::STRINGLIT || token == Token::TEMPLATELIT {
                    msg = String::from("Is there a missing '+' on the previous line?");
                } else if is_simple_op {
                    msg = format!(
                        "The result of the '{}' operator is not being used.",
                        token.to_string().to_ascii_lowercase()
                    );
                }
                self.result
                    .side_effect_events
                    .push(SideEffectEvent::Report(JSError::make(
                        ast,
                        n,
                        &USELESS_CODE_ERROR,
                        &[&msg],
                    )));
            }
            if !NodeUtil::is_statement(ast, n) {
                self.result
                    .side_effect_events
                    .push(SideEffectEvent::Problem(n));
            }
        } else if token == Token::CALL {
            let first = n.get_first_child(ast).unwrap();
            if first.is_get_prop(ast) || first.is_name(ast) || first.is_string_lit(ast) {
                let qname = first.get_qualified_name(ast);
                if let Some(qname) = qname {
                    let is_defined_in_src = if first.is_get_prop(ast) {
                        let root_name_node = NodeUtil::get_root_of_qualified_name(ast, first);
                        root_name_node.is_name(ast)
                            && self.scopes.is_declared(
                                ast,
                                &self.ctx.global_var_names,
                                root_name_node.get_string_ref(ast),
                            )
                    } else {
                        self.scopes
                            .is_declared(ast, &self.ctx.global_var_names, &qname)
                    };
                    self.result
                        .side_effect_events
                        .push(SideEffectEvent::ExternCall {
                            n,
                            qname,
                            defined_in_src: is_defined_in_src,
                        });
                }
            }
        }
    }

    #[allow(clippy::nonminimal_bool)] // Retain Java's condition.
    fn visit_reg_exp(&mut self, n: NodeId, parent: Option<NodeId>, token: Token) {
        let ast = self.ctx.ast;
        if token == Token::NAME {
            let name = n.get_string_ref(ast);
            if name.length() == 6
                && name == "RegExp"
                && NodeUtil::is_reference_name(ast, n)
                && !self
                    .scopes
                    .is_declared(ast, &self.ctx.global_var_names, name)
            {
                let parent = parent.unwrap();
                let parent_type = parent.get_token(ast);
                let first = Some(n) == parent.get_first_child(ast);
                if !((parent_type == Token::NEW && first)
                    || (parent_type == Token::CALL && first)
                    || (parent_type == Token::INSTANCEOF && !first)
                    || parent_type == Token::EQ
                    || parent_type == Token::NE
                    || parent_type == Token::SHEQ
                    || parent_type == Token::SHNE
                    || parent_type == Token::CASE
                    || (parent_type == Token::GETPROP && first && {
                        let parent_string = parent.get_string_ref(ast);
                        !REGEXP_PROPERTY_SKIPLIST
                            .iter()
                            .any(|skipped| parent_string == *skipped)
                    }))
                {
                    self.result
                        .regexp_errors
                        .push(JSError::make(ast, n, &REGEXP_REFERENCE, &[]));
                    self.result.global_reg_exp_properties_used = true;
                }
            }
        } else if token == Token::REGEXP {
            let pattern = n.get_first_child(ast).unwrap().get_string_ref(ast);
            let flags = if n.has_two_children(ast) {
                n.get_last_child(ast).unwrap().get_string(ast)
            } else {
                JsString::from("")
            };
            if let Err(ex) = RegExpTree::parse_reg_exp(pattern, &flags) {
                let message = ex
                    .get_message()
                    .map_or_else(|| "null".to_owned(), ToString::to_string);
                self.result.regexp_errors.push(JSError::make(
                    ast,
                    n,
                    &MALFORMED_REGEXP,
                    &[message.as_str()],
                ));
            }
        }
    }
}

struct MergedParallelChecks {
    leader_events: Vec<LeaderEvent>,
    strict_gave_up: bool,
    strict_errors: Vec<JSError>,
    non_extern_errors: Vec<JSError>,
    super_errors: Vec<JSError>,
    side_effect_events: Vec<SideEffectEvent>,
    saw_protector_name: bool,
    saw_j2cl_protector_name: bool,
    regexp_errors: Vec<JSError>,
    global_reg_exp_properties_used: bool,
}

fn run_parallel_leading(
    compiler: &mut AbstractCompiler,
    root: NodeId,
    scripts: &[NodeId],
    threads: usize,
    default_level: CheckLevel,
) -> MergedParallelChecks {
    let global_scope = SyntacticScopeCreator::new().create_scope(compiler, root, None);
    let mut global_var_names = LookupSet::default();
    for v in global_scope.get_var_iterable(compiler) {
        global_var_names.insert(v.get_name(compiler));
    }
    let options = compiler.get_options();
    let check_side_effects_report = options.get_check_suspicious_code();
    let check_reg_exp = options.should_compute_function_side_effects();
    let may_contain_synthetic_blocks = options.get_synthetic_block_start_marker().is_some();
    let ast_analyzer = compiler.get_ast_analyzer();
    let ctx = ParallelChecksCtx {
        ast: &compiler.ast,
        coding_convention: compiler.get_coding_convention(),
        ast_analyzer,
        global_var_names,
        default_level,
        check_side_effects_report,
        check_reg_exp,
        may_contain_synthetic_blocks,
    };

    // Rust-only (performance divergence): a script much longer than a worker's share is walked
    // here first, which leaves its statements as `CheckSegment::Deferred` to the workers.
    enum CheckUnit {
        Script(NodeId),
        Statements(DeferredStatements),
    }
    let chars = |n: NodeId| n.get_length(ctx.ast).max(0) as usize;
    let total_chars: usize = scripts.iter().map(|&s| chars(s)).sum();
    let run_chars = match *CHECKS_PARALLEL_MODE {
        crate::parallel_parse::ParallelAnalysisMode::Verify => 200,
        _ if threads < 2 => usize::MAX,
        _ => (total_chars / (threads * 5)).max(20_000),
    };
    // The units in script order: the ones found already hold their result.
    let mut units: Vec<(usize, CheckUnit)> = Vec::new();
    let mut found: Vec<Option<ScriptCheckResult>> = Vec::new();
    for &script in scripts {
        if chars(script) < run_chars.saturating_mul(2) {
            units.push((found.len(), CheckUnit::Script(script)));
            found.push(None);
            continue;
        }
        for segment in ScriptWorker::run_script(&ctx, root, script, run_chars) {
            match segment {
                CheckSegment::Found(result) => found.push(Some(result)),
                CheckSegment::Deferred(statements) => {
                    units.push((found.len(), CheckUnit::Statements(statements)));
                    found.push(None);
                }
            }
        }
    }
    // Long units start first, while merging stays in script order.
    units.sort_by_key(|(_, unit)| {
        std::cmp::Reverse(match unit {
            CheckUnit::Script(script) => chars(*script),
            CheckUnit::Statements(statements) => statements.chars,
        })
    });

    let batches = crate::parallel_parse::run_scoped_indexed(
        "closure-checks",
        threads,
        &units,
        |_, (position, unit)| {
            let result = match unit {
                CheckUnit::Script(script) => {
                    match ScriptWorker::run_script(&ctx, root, *script, usize::MAX).pop() {
                        Some(CheckSegment::Found(result)) => result,
                        _ => unreachable!("an undeferred script is one segment"),
                    }
                }
                CheckUnit::Statements(statements) => ScriptWorker::run_statements(&ctx, statements),
            };
            Some((*position, result))
        },
    );
    for (_, (position, result)) in batches.into_iter().flatten() {
        found[position] = Some(result);
    }

    let mut merged = MergedParallelChecks {
        leader_events: Vec::new(),
        strict_gave_up: false,
        strict_errors: Vec::new(),
        non_extern_errors: Vec::new(),
        super_errors: Vec::new(),
        side_effect_events: Vec::new(),
        saw_protector_name: false,
        saw_j2cl_protector_name: false,
        regexp_errors: Vec::new(),
        global_reg_exp_properties_used: false,
    };
    for res in found.into_iter().flatten() {
        merged.leader_events.extend(res.leader_events);
        merged.strict_gave_up |= res.strict_gave_up;
        merged.strict_errors.extend(res.strict_errors);
        merged.non_extern_errors.extend(res.non_extern_errors);
        merged.super_errors.extend(res.super_errors);
        merged.side_effect_events.extend(res.side_effect_events);
        merged.saw_protector_name |= res.saw_protector_name;
        merged.saw_j2cl_protector_name |= res.saw_j2cl_protector_name;
        merged.regexp_errors.extend(res.regexp_errors);
        merged.global_reg_exp_properties_used |= res.global_reg_exp_properties_used;
    }
    merged
}

fn try_traverse_leading_parallel(
    compiler: &mut AbstractCompiler,
    root: NodeId,
    default_level: CheckLevel,
) -> Option<MergedParallelChecks> {
    let mode = *CHECKS_PARALLEL_MODE;
    if mode == crate::parallel_parse::ParallelAnalysisMode::Off
        || compiler.has_halting_errors()
        || compiler.get_options().preserves_detailed_source_info()
        || compiler.type_registry_if_present().is_some()
        || !root.is_root(compiler)
        || root.get_jsdoc_info_ref(compiler).is_some()
    {
        return None;
    }
    let mut scripts = Vec::new();
    let mut child = root.get_first_child(compiler);
    while let Some(c) = child {
        if !c.is_script(compiler) {
            return None;
        }
        scripts.push(c);
        child = c.get_next(compiler);
    }
    if scripts.is_empty() {
        return None;
    }
    let threads = if mode == crate::parallel_parse::ParallelAnalysisMode::Verify {
        crate::parallel_parse::parallel_thread_count(scripts.len(), 1, 8)
    } else {
        let script_chars: usize = scripts
            .iter()
            .map(|&s| s.get_length(&compiler.ast).max(0) as usize)
            .sum();
        // The workers read the tree alone, so that one of them on this thread also costs about half
        // of the `Shared` traversal: they check every input that they can check. One script is work
        // for several threads too: `run_parallel_leading` splits it.
        crate::parallel_parse::parallel_thread_count_for_long_pass(usize::MAX, 2, script_chars)
    };
    // A check that panics does so again in the `Shared` traversal, which reports the node and what
    // the checks found before it. The workers change nothing.
    crate::parallel_parse::catch_unwind_quietly(|| {
        run_parallel_leading(compiler, root, &scripts, threads, default_level)
    })
}

/// Rust-only (performance divergence): the traversal of checkJsDocAndEs6Modules, a
/// CombinedCompilerPass of `callbacks`, shared with the passes that `CheckLookahead` names.
/// Returns false when it cannot lead (a scoped callback), before anything happened.
pub(crate) fn traverse_leading(
    compiler: &mut AbstractCompiler,
    callbacks: &mut [Box<dyn Callback>],
    root: NodeId,
) -> bool {
    compiler.check_lookahead = None;
    if *LOOKAHEAD_MODE == LookaheadMode::Off
        || callbacks
            .iter_mut()
            .any(|callback| callback.as_scoped_callback().is_some())
    {
        return false;
    }
    // The later passes as their factories make them.
    let options = compiler.get_options();
    let default_level = if options.expect_strict_mode_input() {
        CheckLevel::ERROR
    } else {
        CheckLevel::OFF
    };
    let check_side_effects_report = options.get_check_suspicious_code();
    let protect_side_effect_free_code = options.should_protect_hidden_side_effects();
    let compute_fn_side_effects = options.should_compute_function_side_effects();
    let assume_static_props = options.get_assume_properties_are_statically_analyzable();

    let parallel_mode = *CHECKS_PARALLEL_MODE;
    if parallel_mode == crate::parallel_parse::ParallelAnalysisMode::On
        && let Some(merged) = try_traverse_leading_parallel(compiler, root, default_level)
    {
        let mark = SyntacticScopeCache::change_mark(compiler);
        let mut halted_at_node: Option<NodeId> = None;
        let mut ast_mutated = false;
        for event in merged.leader_events {
            if let Some(halted_node) = halted_at_node
                && event.node != halted_node
            {
                break;
            }
            match event.kind {
                LeaderEventKind::Error(error) => {
                    compiler.report(error);
                    if halted_at_node.is_none() && compiler.has_halting_errors() {
                        halted_at_node = Some(event.node);
                    }
                }
                LeaderEventKind::JsDocTypeRewrite(type_ref_node, new_name) => {
                    type_ref_node.set_string(compiler, new_name);
                    ast_mutated = true;
                }
            }
        }
        if halted_at_node.is_some()
            || compiler.has_halting_errors()
            || ast_mutated
            || SyntacticScopeCache::change_rounds(compiler) != mark.rounds
        {
            return true;
        }
        let mut check_super = CheckSuper::new();
        check_super.capture = Some(merged.super_errors);
        let check_side_effects = CheckSideEffects::from_lookahead(
            check_side_effects_report,
            protect_side_effect_free_code,
            merged.side_effect_events,
            merged.saw_protector_name,
            merged.saw_j2cl_protector_name,
        );
        let check_reg_exp = compute_fn_side_effects.then(|| {
            CheckRegExp::from_lookahead(
                assume_static_props,
                /* report_errors= */ true,
                merged.global_reg_exp_properties_used,
                merged.regexp_errors,
            )
        });
        compiler.check_lookahead = Some(CheckLookahead {
            js_root: root,
            structure_watched: mark,
            flags_watched: mark,
            code_structure_changed: false,
            code_flags_changed: false,
            strict_mode: (!merged.strict_gave_up).then_some(StrictModeKept {
                default_level,
                code_errors: merged.strict_errors,
                non_extern_errors: merged.non_extern_errors,
            }),
            check_super: Some(check_super),
            check_side_effects: Some(check_side_effects),
            check_reg_exp,
        });
        return true;
    }

    let parallel_for_verify =
        if parallel_mode == crate::parallel_parse::ParallelAnalysisMode::Verify {
            try_traverse_leading_parallel(compiler, root, default_level)
        } else {
            None
        };
    let (errs_before, warns_before) = if parallel_for_verify.is_some() {
        (compiler.get_errors(), compiler.get_warnings())
    } else {
        (Vec::new(), Vec::new())
    };

    let mut check_side_effects =
        CheckSideEffects::new(check_side_effects_report, protect_side_effect_free_code);
    let mut check_reg_exp = compute_fn_side_effects.then(|| {
        CheckRegExp::new(assume_static_props, /* report_errors= */ true)
    });
    let mut strict = StrictModeCheck::new(compiler, default_level);
    strict.capture = Some(Vec::new());
    let mut check_super = CheckSuper::new();
    check_super.capture = Some(Vec::new());
    check_side_effects.defer_externs();
    if let Some(check_reg_exp) = &mut check_reg_exp {
        check_reg_exp.capture = Some(Vec::new());
    }
    let mark = SyntacticScopeCache::change_mark(compiler);
    let mut shared = Shared {
        leader: callbacks
            .iter_mut()
            .map(|callback| LeaderCallback {
                callback: callback.as_mut(),
                waiting: None,
            })
            .collect(),
        strict,
        non_extern: NonExternChecks {
            default_level,
            capture: Some(Vec::new()),
        },
        check_super,
        check_side_effects,
        check_reg_exp,
        strict_gave_up: false,
        halted: false,
    };
    NodeTraversal::traverse(compiler, root, &mut shared);
    let Shared {
        mut strict,
        non_extern,
        check_super,
        check_side_effects,
        check_reg_exp,
        strict_gave_up,
        halted,
        ..
    } = shared;
    let ast_unchanged = SyntacticScopeCache::change_rounds(compiler) == mark.rounds;

    if let Some(merged) = parallel_for_verify {
        let mut expected_errors = Vec::new();
        let mut expected_warnings = Vec::new();
        let mut halted_at: Option<NodeId> = None;
        for event in &merged.leader_events {
            if let Some(h) = halted_at
                && event.node != h
            {
                break;
            }
            if let LeaderEventKind::Error(error) = &event.kind {
                match compiler.get_error_level(error) {
                    CheckLevel::ERROR => {
                        expected_errors.push(error.clone());
                        if halted_at.is_none() {
                            halted_at = Some(event.node);
                        }
                    }
                    CheckLevel::WARNING => expected_warnings.push(error.clone()),
                    CheckLevel::OFF => {}
                }
            }
        }
        let compare_added = |before: &[JSError], after: &[JSError], expected: &[JSError], msg| {
            let mut actual_added: Vec<&JSError> =
                after.iter().filter(|e| !before.contains(e)).collect();
            let mut expected_added: Vec<&JSError> = Vec::new();
            for e in expected {
                if !before.contains(e) && !expected_added.contains(&e) {
                    expected_added.push(e);
                }
            }
            let cmp = |a: &&JSError, b: &&JSError| {
                (
                    a.source_name.as_deref().unwrap_or(""),
                    a.lineno,
                    a.charno,
                    a.description.as_str(),
                    a.type_.key,
                )
                    .cmp(&(
                        b.source_name.as_deref().unwrap_or(""),
                        b.lineno,
                        b.charno,
                        b.description.as_str(),
                        b.type_.key,
                    ))
            };
            actual_added.sort_by(cmp);
            expected_added.sort_by(cmp);
            assert_eq!(expected_added, actual_added, "{msg}");
        };
        compare_added(
            &errs_before,
            &compiler.get_errors(),
            &expected_errors,
            "CLOSURE_RS_CHECKS_PARALLEL=verify: leader errors differ",
        );
        compare_added(
            &warns_before,
            &compiler.get_warnings(),
            &expected_warnings,
            "CLOSURE_RS_CHECKS_PARALLEL=verify: leader warnings differ",
        );
        if !halted && ast_unchanged {
            assert_eq!(
                merged.strict_gave_up, strict_gave_up,
                "CLOSURE_RS_CHECKS_PARALLEL=verify: strict_gave_up differs"
            );
            if !strict_gave_up {
                assert_eq!(
                    merged.strict_errors,
                    strict.capture.as_deref().unwrap(),
                    "CLOSURE_RS_CHECKS_PARALLEL=verify: StrictModeCheck errors differ"
                );
                assert_eq!(
                    merged.non_extern_errors,
                    non_extern.capture.as_deref().unwrap(),
                    "CLOSURE_RS_CHECKS_PARALLEL=verify: NonExternChecks errors differ"
                );
            }
            assert_eq!(
                merged.super_errors,
                check_super.capture.as_deref().unwrap(),
                "CLOSURE_RS_CHECKS_PARALLEL=verify: CheckSuper errors differ"
            );
            assert_eq!(
                merged.side_effect_events,
                check_side_effects.deferred_events().unwrap(),
                "CLOSURE_RS_CHECKS_PARALLEL=verify: CheckSideEffects events differ"
            );
            assert_eq!(
                (merged.saw_protector_name, merged.saw_j2cl_protector_name),
                (
                    check_side_effects.saw_protector_name,
                    check_side_effects.saw_j2cl_protector_name
                ),
                "CLOSURE_RS_CHECKS_PARALLEL=verify: CheckSideEffects protector flags differ"
            );
            if let Some(serial_regexp) = &check_reg_exp {
                assert_eq!(
                    merged.regexp_errors,
                    serial_regexp.capture.as_deref().unwrap(),
                    "CLOSURE_RS_CHECKS_PARALLEL=verify: CheckRegExp errors differ"
                );
                assert_eq!(
                    merged.global_reg_exp_properties_used,
                    *serial_regexp.replay_fields().global_reg_exp_properties_used,
                    "CLOSURE_RS_CHECKS_PARALLEL=verify: CheckRegExp global flag differs"
                );
            }
        }
    }

    if halted || !ast_unchanged {
        return true;
    }
    check_super.check_context_stack_empty();
    compiler.check_lookahead = Some(CheckLookahead {
        js_root: root,
        structure_watched: mark,
        flags_watched: mark,
        code_structure_changed: false,
        code_flags_changed: false,
        strict_mode: (!strict_gave_up).then(|| StrictModeKept {
            default_level,
            code_errors: strict.capture.take().expect("captured"),
            non_extern_errors: non_extern.capture.expect("captured"),
        }),
        check_super: Some(check_super),
        check_side_effects: Some(check_side_effects),
        check_reg_exp,
    });
    true
}

impl StrictModeCheck {
    // port: StrictModeCheck#process
    fn process_as_java(&mut self, compiler: &mut AbstractCompiler, externs: NodeId, root: NodeId) {
        NodeTraversal::traverse_roots(compiler, self, externs, root);
        let mut non_extern = NonExternChecks {
            default_level: self.default_level,
            capture: self.capture.as_ref().map(|_| Vec::new()),
        };
        NodeTraversal::traverse(compiler, root, &mut non_extern);
        if let (Some(errors), Some(more)) = (&mut self.capture, non_extern.capture) {
            errors.extend(more);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compiler::Compiler;
    use closure_rhino::ir::IR;

    // Rust-only: with few names in a scope and with more than `FEW_NAMES`.
    #[test]
    fn worker_scopes_of_any_size_find_their_names() {
        for count in [0, 1, 31, 32, 33, 34, 100] {
            let vars: String = (0..count)
                .map(|i| format!("var v{i}; var v{i}; "))
                .collect();
            let mut compiler = Compiler::new();
            let script = compiler.parse_test_code(format!(
                "function f(p) {{ {vars} {{ let inner; let v0; }} var last; }}"
            ));
            let ast = &compiler.ast;
            let function = script.get_first_child(ast).unwrap();
            let body = function.get_last_child(ast).unwrap();
            let last = body.get_last_child(ast).unwrap();
            let block = last.get_previous(ast).unwrap();
            let globals = LookupSet::from_iter([JsString::from("global")]);

            let mut scopes = WorkerScopeStack::new(false);
            for root in [function, body, block] {
                scopes.push(root);
            }
            let is_declared = |scopes: &mut WorkerScopeStack, name: &str| {
                scopes.is_declared(ast, &globals, &JsString::from(name))
            };
            // Found in the outermost scope, so that the inner ones are not looked at.
            assert!(is_declared(&mut scopes, "p"));
            assert_eq!(
                scopes
                    .frames
                    .iter()
                    .map(|f| f.populated)
                    .collect::<Vec<_>>(),
                [true, false, false]
            );
            for name in ["global", "last", "inner", "v0", "arguments"] {
                assert!(is_declared(&mut scopes, name), "{name}");
            }
            for i in 0..count {
                assert!(is_declared(&mut scopes, &format!("v{i}")));
            }
            for name in ["f", "w", "v", "v100"] {
                assert!(!is_declared(&mut scopes, name), "{name}");
            }
            assert_eq!(scopes.frames[1].len, count + 1);
            assert_eq!(
                scopes.frames[1].names.is_some(),
                count + 1 > WorkerScopeFrame::FEW_NAMES
            );

            // The innermost declaration, and of several in a scope the first.
            let inner = scopes
                .resolve_local_decl(ast, &JsString::from("v0"))
                .unwrap();
            assert_eq!(inner.get_grandparent(ast), Some(block));
            scopes.pop();
            assert!(!is_declared(&mut scopes, "inner"));
            let mut var = body.get_first_child(ast);
            for i in 0..count {
                let decl = scopes.resolve_local_decl(ast, &JsString::from(format!("v{i}")));
                assert_eq!(decl, var.unwrap().get_first_child(ast));
                var = var.and_then(|var| var.get_next(ast)?.get_next(ast));
            }
            scopes.pop();
            assert!(!is_declared(&mut scopes, "last"));
            assert!(is_declared(&mut scopes, "p"));
        }
    }

    // Rust-only: `visit_node` asserts that no check notes anything at a node called quiet.
    #[test]
    fn the_checks_note_what_they_look_for() {
        let mut compiler = Compiler::new();
        let script = compiler.parse_test_code(
            "function f(a) {
               a, 1; a.b; arguments.callee; arguments.caller; x.callee; `t`; -a; a[0];
               arguments = 1; eval = 2; delete a; with (a) {} var eval;
               for (a.b; a.c; a.d) {} a && a.b; a ? a.b : a.c; f(a.b, a = a.c);
               /** @const */ var c = JSCOMPILER_PRESERVE; $J2CL_PRESERVE$; return a;
             }
             var o = {x: 1, x: 2, get y() { return super.z; }, ...p, [q]: r};
             class A { constructor() { super(); } }
             class B extends A { constructor(...[r = 1]) { this.a; super(); } z = super.w; }
             class C extends A { constructor() {} static { super.x; this.y; } }
             super.x; super();",
        );
        let root = IR::root(&mut compiler, &[script]);
        let noted = run_parallel_leading(&mut compiler, root, &[script], 1, CheckLevel::ERROR);
        assert!(noted.strict_gave_up);
        assert!(noted.strict_errors.len() > 3);
        assert!(noted.non_extern_errors.len() > 2);
        assert!(noted.super_errors.len() > 3);
        assert!(noted.side_effect_events.len() > 5);
        assert!(noted.saw_protector_name && noted.saw_j2cl_protector_name);
    }
}
