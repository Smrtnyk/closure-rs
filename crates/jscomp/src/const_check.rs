/*
 * Copyright 2004 The Closure Compiler Authors.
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
//   src/com/google/javascript/jscomp/ConstCheck.java,
//   src/com/google/javascript/jscomp/NodeTraversal.java.

//! Port of `ConstCheck.java`.

use crate::abstract_compiler::AbstractCompiler;
use crate::compiler_pass::CompilerPass;
use crate::diagnostic_type::DiagnosticType;
use crate::js_error::JSError;
use crate::node_traversal::{Callback, NodeTraversal};
use crate::node_util::NodeUtil;
use crate::parallel_parse;
use crate::source_file::bundled_script::BundledScript;
use crate::syntactic_scope_creator::SyntacticScopeCreator;
use crate::var::VarId;
use closure_rhino::check_not_null;
use closure_rhino::fast_hash::{LookupMap, LookupSet};
use closure_rhino::js_string::JsString;
use closure_rhino::node::{Ast, NodeId, SnapshotUse};
use closure_rhino::token::Token;
use std::sync::LazyLock;

/// Rust-only (performance divergence): controls bundled-extern skipping and parallel `&Ast`
/// checking in `ConstCheck` (`CLOSURE_RS_CONST_CHECK_FAST=off|verify`).
#[derive(Clone, Copy, PartialEq, Eq)]
enum FastMode {
    On,
    Off,
    Verify,
}

static FAST_MODE: LazyLock<FastMode> =
    LazyLock::new(
        || match std::env::var("CLOSURE_RS_CONST_CHECK_FAST").as_deref() {
            Ok("off") => FastMode::Off,
            Ok("verify") => FastMode::Verify,
            _ => FastMode::On,
        },
    );

// port: ConstCheck#CONST_REASSIGNED_VALUE_ERROR
pub static CONST_REASSIGNED_VALUE_ERROR: DiagnosticType = DiagnosticType::warning(
    "JSC_CONSTANT_REASSIGNED_VALUE_ERROR",
    "constant {0} assigned a value more than once.\nOriginal definition at {1}",
);

/// Verifies that constants are only assigned a value once.
///
/// e.g.
///
/// ```text
/// XX = 3;    // error!
/// XX++;      // error!
/// ```
// TODO(tbreisacher): Consider merging this with CheckAccessControls so that all
// const-related checks are in the same place.
type ConstVerifyCapture = (bool, Vec<(NodeId, Option<NodeId>, String)>);

pub struct ConstCheck {
    initialized_constants: LookupSet<VarId>,
    /// Rust-only (performance divergence): used by `CLOSURE_RS_CONST_CHECK_FAST=verify` to record
    /// exact diagnostics without emitting duplicates during the serial cross-check.
    verify_capture: Option<ConstVerifyCapture>,
}

impl ConstCheck {
    /// Creates an instance.
    // port: ConstCheck#ConstCheck
    pub fn new(_compiler: &AbstractCompiler) -> Self {
        Self {
            initialized_constants: LookupSet::default(),
            verify_capture: None,
        }
    }

    /// Gets whether a variable is a constant initialized to a literal value at the point where it
    /// is declared.
    // port: ConstCheck#isConstant
    fn is_constant(compiler: &AbstractCompiler, var: Option<VarId>, name_node: NodeId) -> bool {
        let var = check_not_null!(
            var,
            "Found unexpected undeclared name %s",
            name_node.to_string(compiler)
        );
        var.is_const(compiler) || var.is_declared_or_inferred_const(compiler)
    }

    /// Reports a reassigned constant error.
    // port: ConstCheck#reportError
    fn report_error(&mut self, compiler: &mut AbstractCompiler, n: NodeId, var: VarId, name: &str) {
        let decl_node = var.get_node(compiler).unwrap();
        self.report_error_with_decl(compiler, n, decl_node, name);
    }

    fn report_error_with_decl(
        &mut self,
        compiler: &mut AbstractCompiler,
        n: NodeId,
        decl_node: NodeId,
        name: &str,
    ) {
        let info = NodeUtil::get_best_jsdoc_info(compiler, n);
        if info.is_none_or(|info| !info.has_suppression("const")) {
            if let Some((emit, log)) = &mut self.verify_capture {
                log.push((n, Some(decl_node), name.to_string()));
                if !*emit {
                    return;
                }
            }
            let declared_position = format!(
                "{}:{}",
                java_string(decl_node.get_source_file_name(compiler)),
                decl_node.get_lineno(compiler)
            );
            let error = JSError::make(
                compiler,
                n,
                &CONST_REASSIGNED_VALUE_ERROR,
                &[name, &declared_position],
            );
            compiler.report(error);
        }
    }

    fn process_parallel(
        &mut self,
        compiler: &mut AbstractCompiler,
        externs: NodeId,
        root: NodeId,
    ) -> bool {
        let Some(scope_root) = externs.get_parent(compiler) else {
            return false;
        };
        if root.get_parent(compiler) != Some(scope_root)
            || !externs.is_root(compiler)
            || !root.is_root(compiler)
        {
            return false;
        }
        let Some(extern_scripts) = collect_script_children(compiler, externs) else {
            return false;
        };
        let Some(root_scripts) = collect_script_children(compiler, root) else {
            return false;
        };

        let global_scope = SyntacticScopeCreator::new().create_scope(compiler, scope_root, None);
        let global_symbols = global_scope.get_all_symbols(compiler);
        let mut global_vars: LookupMap<JsString, (VarId, bool)> =
            LookupMap::with_capacity(global_symbols.len());
        for var in global_symbols {
            let is_const = var.is_const(compiler) || var.is_declared_or_inferred_const(compiler);
            global_vars.insert(var.get_name(compiler), (var, is_const));
        }

        // Handle extern scripts: skip unchanged bundled extern prefixes via `BundledScript`,
        // recording their initialized extern constants from `global_vars` directly, and scan any
        // non-bundled externs or appended suffix statements.
        let skip_bundled = *crate::variable_reference_check::SKIP_BUNDLED_EXTERNS;
        let mut extern_units_to_scan: Vec<(usize, NodeId)> = Vec::new();
        for (idx, &script) in extern_scripts.iter().enumerate() {
            if skip_bundled
                && let Some(record) = compiler.parsed_script_record_with_generated::<BundledScript>(
                    script,
                    SnapshotUse::SyntaxAndNames,
                )
                && record.data.has_plain_statements()
                && let Some(declared) = record.data.declared_var_names
            {
                for &name in declared {
                    if let Some(&(var, true)) = global_vars.get(&JsString::from(name))
                        && var.get_node(compiler).is_some_and(|decl| {
                            decl.is_from_externs(compiler)
                                && NodeUtil::is_name_declaration(
                                    compiler,
                                    decl.get_parent(compiler),
                                )
                        })
                    {
                        self.initialized_constants.insert(var);
                    }
                }
                // The generated statements declare nothing and assign to properties.
                let mut cur = record.rest;
                while let Some(stmt) = cur {
                    extern_units_to_scan.push((idx, stmt));
                    cur = stmt.get_next(compiler);
                }
            } else {
                extern_units_to_scan.push((idx, script));
            }
        }

        let ast: &Ast = &compiler.ast;
        if !extern_units_to_scan.is_empty() {
            let ext_chars: usize = extern_units_to_scan
                .iter()
                .map(|&(_, u)| u.get_length(ast).max(0) as usize)
                .sum();
            let ext_threads = parallel_parse::parallel_thread_count_for_chars(
                extern_units_to_scan.len(),
                2,
                ext_chars,
                750_000,
                8,
            );
            let ext_buckets = parallel_parse::run_scoped_indexed(
                "const-check-ext",
                ext_threads,
                &extern_units_to_scan,
                |_pos, &(_, unit)| {
                    let mut worker = ScriptConstWorker::new(&global_vars);
                    worker.scan_unit(ast, unit);
                    Some(worker.into_result())
                },
            );
            let mut ext_results: Vec<Option<ScriptConstResult>> =
                (0..extern_units_to_scan.len()).map(|_| None).collect();
            for bucket in ext_buckets {
                for (pos, res) in bucket {
                    ext_results[pos] = Some(res);
                }
            }
            for (pos, &(_, unit)) in extern_units_to_scan.iter().enumerate() {
                let res = ext_results[pos].take().unwrap();
                if res.needs_serial_fallback {
                    NodeTraversal::builder()
                        .set_compiler(compiler)
                        .set_callback(self)
                        .traverse_with_scope(unit, global_scope);
                } else {
                    self.replay_events(compiler, res.events);
                }
            }
        }

        if !root_scripts.is_empty() {
            let ast: &Ast = &compiler.ast;
            let root_chars: usize = root_scripts
                .iter()
                .map(|&s| s.get_length(ast).max(0) as usize)
                .sum();
            let threads = parallel_parse::parallel_thread_count_for_chars(
                root_scripts.len(),
                2,
                root_chars,
                750_000,
                8,
            );
            let buckets = parallel_parse::run_scoped_indexed(
                "const-check",
                threads,
                &root_scripts,
                |_idx, &script| {
                    let mut worker = ScriptConstWorker::new(&global_vars);
                    worker.scan_unit(ast, script);
                    Some(worker.into_result())
                },
            );
            let mut per_script: Vec<Option<ScriptConstResult>> =
                (0..root_scripts.len()).map(|_| None).collect();
            for bucket in buckets {
                for (idx, res) in bucket {
                    per_script[idx] = Some(res);
                }
            }
            for (idx, &script) in root_scripts.iter().enumerate() {
                let res = per_script[idx].take().unwrap();
                if res.needs_serial_fallback {
                    NodeTraversal::builder()
                        .set_compiler(compiler)
                        .set_callback(self)
                        .traverse_with_scope(script, global_scope);
                } else {
                    self.replay_events(compiler, res.events);
                }
            }
        }
        true
    }

    fn replay_events(&mut self, compiler: &mut AbstractCompiler, events: Vec<ScriptConstEvent>) {
        for event in events {
            match event {
                ScriptConstEvent::GlobalNameDecl {
                    var,
                    node,
                    is_extern,
                    has_init,
                } => {
                    if is_extern {
                        self.initialized_constants.insert(var);
                    } else if has_init && !self.initialized_constants.insert(var) {
                        let name = node.get_string_ref(compiler).to_string();
                        self.report_error(compiler, node, var, &name);
                    }
                }
                ScriptConstEvent::GlobalAssign { var, node } => {
                    if !self.initialized_constants.insert(var) {
                        let lhs = node.get_first_child(compiler).unwrap();
                        let name = lhs.get_string_ref(compiler).to_string();
                        self.report_error(compiler, node, var, &name);
                    }
                }
                ScriptConstEvent::GlobalIncDec { var, node } => {
                    let lhs = node.get_first_child(compiler).unwrap();
                    let name = lhs.get_string_ref(compiler).to_string();
                    self.report_error(compiler, node, var, &name);
                }
                ScriptConstEvent::LocalError {
                    node,
                    decl_node,
                    name,
                } => {
                    self.report_error_with_decl(compiler, node, decl_node, &name.to_string());
                }
            }
        }
    }
}

fn collect_script_children(ast: &Ast, root: NodeId) -> Option<Vec<NodeId>> {
    let mut scripts = Vec::new();
    let mut child = root.get_first_child(ast);
    while let Some(c) = child {
        if !c.is_script(ast) {
            return None;
        }
        scripts.push(c);
        child = c.get_next(ast);
    }
    Some(scripts)
}

enum ScriptConstEvent {
    GlobalNameDecl {
        var: VarId,
        node: NodeId,
        is_extern: bool,
        has_init: bool,
    },
    GlobalAssign {
        var: VarId,
        node: NodeId,
    },
    GlobalIncDec {
        var: VarId,
        node: NodeId,
    },
    LocalError {
        node: NodeId,
        decl_node: NodeId,
        name: JsString,
    },
}

struct ScriptConstResult {
    events: Vec<ScriptConstEvent>,
    needs_serial_fallback: bool,
}

#[derive(Clone, Copy)]
struct LocalVar {
    id: u32,
    decl_node: NodeId,
    is_const: bool,
}

struct LocalScope {
    vars: Vec<(JsString, LocalVar)>,
    index: Option<LookupMap<JsString, usize>>,
    is_function_scope: bool,
}

impl LocalScope {
    fn new(is_function_scope: bool) -> Self {
        Self {
            vars: Vec::new(),
            index: None,
            is_function_scope,
        }
    }

    #[inline]
    fn get(&self, name: &JsString) -> Option<LocalVar> {
        if let Some(index) = &self.index {
            return index.get(name).map(|&i| self.vars[i].1);
        }
        for (k, v) in &self.vars {
            if k == name {
                return Some(*v);
            }
        }
        None
    }

    fn declare(&mut self, name: JsString, var: LocalVar) {
        if self.get(&name).is_some() {
            return;
        }
        let pos = self.vars.len();
        self.vars.push((name.clone(), var));
        if let Some(index) = &mut self.index {
            index.insert(name, pos);
        } else if self.vars.len() > 12 {
            let mut map = LookupMap::with_capacity(self.vars.len() * 2);
            for (i, (k, _)) in self.vars.iter().enumerate() {
                map.insert(k.clone(), i);
            }
            self.index = Some(map);
        }
    }
}

#[inline]
fn is_decl_node_const(ast: &Ast, decl_name_node: NodeId, decl_kind: Token) -> bool {
    decl_kind == Token::CONST
        || decl_name_node.is_declared_constant_var(ast)
        || decl_name_node.is_inferred_constant_var(ast)
        || decl_name_node.get_boolean_prop(ast, NodeId::IS_CONSTANT_NAME)
}

/// Rust-only (performance divergence): lightweight per-script `&Ast` walker mirroring
/// `SyntacticScopeCreator` + `ConstCheck::visit` without allocating arena `SyntacticScope`s.
struct ScriptConstWorker<'a> {
    global_vars: &'a LookupMap<JsString, (VarId, bool)>,
    scopes: Vec<LocalScope>,
    next_local_id: u32,
    local_initialized: LookupSet<u32>,
    events: Vec<ScriptConstEvent>,
    needs_serial_fallback: bool,
}

impl<'a> ScriptConstWorker<'a> {
    fn new(global_vars: &'a LookupMap<JsString, (VarId, bool)>) -> Self {
        Self {
            global_vars,
            scopes: Vec::with_capacity(16),
            next_local_id: 0,
            local_initialized: LookupSet::default(),
            events: Vec::new(),
            needs_serial_fallback: false,
        }
    }

    fn into_result(self) -> ScriptConstResult {
        ScriptConstResult {
            events: self.events,
            needs_serial_fallback: self.needs_serial_fallback,
        }
    }

    fn alloc_local_var(&mut self, ast: &Ast, decl_node: NodeId, decl_kind: Token) -> LocalVar {
        let id = self.next_local_id;
        self.next_local_id += 1;
        LocalVar {
            id,
            decl_node,
            is_const: is_decl_node_const(ast, decl_node, decl_kind),
        }
    }

    fn scan_unit(&mut self, ast: &Ast, unit: NodeId) {
        let parent = unit.get_parent(ast);
        self.walk(ast, unit, parent);
    }

    fn declare_lhs(&mut self, ast: &Ast, scope: &mut LocalScope, decl_node: NodeId, kind: Token) {
        NodeUtil::visit_lhs_nodes_in_node_readonly(ast, decl_node, &mut |lhs| {
            if lhs.is_name(ast) {
                let name = lhs.get_string_ref(ast);
                if !name.is_empty() && scope.get(name).is_none() {
                    let var = self.alloc_local_var(ast, lhs, kind);
                    scope.declare(name.clone(), var);
                }
            }
        });
    }

    fn scan_local_vars(
        &mut self,
        ast: &Ast,
        scope: &mut LocalScope,
        scope_root: NodeId,
        n: NodeId,
        collect_hoist: bool,
        collect_block: bool,
    ) {
        match n.get_token(ast) {
            Token::VAR => {
                if collect_hoist {
                    self.declare_lhs(ast, scope, n, Token::VAR);
                }
                return;
            }
            Token::LET | Token::CONST => {
                if collect_block {
                    self.declare_lhs(ast, scope, n, n.get_token(ast));
                }
                return;
            }
            Token::IMPORT => {
                if collect_hoist {
                    self.declare_lhs(ast, scope, n, Token::IMPORT);
                }
                return;
            }
            Token::EXPORT => {
                if let Some(decl) = n.get_first_child(ast) {
                    self.scan_local_vars(
                        ast,
                        scope,
                        scope_root,
                        decl,
                        collect_hoist,
                        collect_block,
                    );
                }
                return;
            }
            Token::FUNCTION => {
                if !collect_block || NodeUtil::is_function_expression(ast, n) {
                    return;
                }
                let fn_name = n.get_first_child(ast).unwrap();
                let name = fn_name.get_string_ref(ast);
                if !name.is_empty() && scope.get(name).is_none() {
                    let var = self.alloc_local_var(ast, fn_name, Token::FUNCTION);
                    scope.declare(name.clone(), var);
                }
                return;
            }
            Token::CLASS => {
                if !collect_block || NodeUtil::is_class_expression(ast, n) {
                    return;
                }
                let class_name = n.get_first_child(ast).unwrap();
                let name = class_name.get_string_ref(ast);
                if !name.is_empty() && scope.get(name).is_none() {
                    let var = self.alloc_local_var(ast, class_name, Token::CLASS);
                    scope.declare(name.clone(), var);
                }
                return;
            }
            Token::CATCH => {
                if collect_block {
                    self.declare_lhs(ast, scope, n, Token::CATCH);
                }
                if let Some(block) = n.get_second_child(ast) {
                    self.scan_local_vars(
                        ast,
                        scope,
                        scope_root,
                        block,
                        collect_hoist,
                        collect_block,
                    );
                }
                return;
            }
            Token::MODULE_BODY => return,
            _ => {}
        }
        let is_block_start = n == scope_root;
        let entering_new_block = !is_block_start && NodeUtil::creates_block_scope(ast, n);
        if entering_new_block && !collect_hoist {
            return;
        }
        if NodeUtil::is_shallow_statement_tree(ast, Some(n)) {
            let child_block = if entering_new_block {
                false
            } else {
                collect_block
            };
            let mut child = n.get_first_child(ast);
            while let Some(c) = child {
                self.scan_local_vars(ast, scope, scope_root, c, collect_hoist, child_block);
                child = c.get_next(ast);
            }
        }
    }

    fn resolve(&self, name: &JsString) -> Option<ResolvedVar> {
        for scope in self.scopes.iter().rev() {
            if let Some(local) = scope.get(name) {
                return Some(ResolvedVar::Local(local));
            }
            if scope.is_function_scope && (name == "arguments" || name == "this") {
                return Some(ResolvedVar::ImplicitNonConst);
            }
        }
        self.global_vars
            .get(name)
            .map(|&(var, is_const)| ResolvedVar::Global(var, is_const))
    }

    fn walk(&mut self, ast: &Ast, n: NodeId, parent: Option<NodeId>) {
        if self.needs_serial_fallback {
            return;
        }
        let tok = n.get_token(ast);
        let pushed_scope = match tok {
            Token::MODULE_BODY => {
                self.needs_serial_fallback = true;
                return;
            }
            Token::FUNCTION => {
                let mut scope = LocalScope::new(true);
                let fn_name = n.get_first_child(ast).unwrap();
                let params = fn_name.get_next(ast).unwrap();
                self.declare_lhs(ast, &mut scope, params, Token::PARAM_LIST);
                let name = fn_name.get_string_ref(ast);
                if !name.is_empty() && NodeUtil::is_function_expression(ast, n) {
                    let var = self.alloc_local_var(ast, fn_name, Token::FUNCTION);
                    scope.declare(name.clone(), var);
                }
                self.scopes.push(scope);
                true
            }
            Token::CLASS => {
                // Mirror `NodeTraversal::handle_class`: `extends_clause` (and declaration
                // `class_name`) are visited before pushing the class expression scope.
                let class_name = n.get_first_child(ast).unwrap();
                let extends_clause = class_name.get_next(ast).unwrap();
                let body = extends_clause.get_next(ast).unwrap();
                let is_class_expr = NodeUtil::is_class_expression(ast, n);
                self.walk(ast, extends_clause, Some(n));
                if self.needs_serial_fallback {
                    return;
                }
                if !is_class_expr {
                    self.walk(ast, class_name, Some(n));
                    if self.needs_serial_fallback {
                        return;
                    }
                }
                let mut pushed_class = false;
                if is_class_expr && !class_name.is_empty(ast) {
                    let name = class_name.get_string_ref(ast);
                    if !name.is_empty() {
                        let mut scope = LocalScope::new(false);
                        let var = self.alloc_local_var(ast, class_name, Token::CLASS);
                        scope.declare(name.clone(), var);
                        self.scopes.push(scope);
                        pushed_class = true;
                    }
                }
                if is_class_expr {
                    self.walk(ast, class_name, Some(n));
                    if self.needs_serial_fallback {
                        if pushed_class {
                            self.scopes.pop();
                        }
                        return;
                    }
                }
                self.walk(ast, body, Some(n));
                if pushed_class {
                    self.scopes.pop();
                }
                return;
            }
            Token::CLASS_MEMBERS => {
                // Mirror `NodeTraversal::handle_class_members`: visit computed keys before
                // member bodies.
                let mut child = n.get_first_child(ast);
                while let Some(c) = child {
                    let c_tok = c.get_token(ast);
                    if matches!(c_tok, Token::COMPUTED_PROP | Token::COMPUTED_FIELD_DEF) {
                        let key = c.get_first_child(ast).unwrap();
                        self.walk(ast, key, Some(c));
                        if self.needs_serial_fallback {
                            return;
                        }
                    }
                    child = c.get_next(ast);
                }
                let mut child = n.get_first_child(ast);
                while let Some(c) = child {
                    let c_tok = c.get_token(ast);
                    if matches!(c_tok, Token::COMPUTED_PROP | Token::COMPUTED_FIELD_DEF) {
                        if c_tok == Token::COMPUTED_PROP || c.has_two_children(ast) {
                            let val = c.get_last_child(ast).unwrap();
                            self.walk(ast, val, Some(c));
                            if self.needs_serial_fallback {
                                return;
                            }
                        }
                    } else {
                        self.walk(ast, c, Some(n));
                        if self.needs_serial_fallback {
                            return;
                        }
                    }
                    child = c.get_next(ast);
                }
                return;
            }
            Token::BLOCK => {
                let mut scope = LocalScope::new(false);
                let is_hoist =
                    NodeUtil::is_function_block(ast, n) || NodeUtil::is_class_static_block(ast, n);
                self.scan_local_vars(ast, &mut scope, n, n, is_hoist, true);
                if !scope.vars.is_empty() {
                    self.scopes.push(scope);
                    true
                } else {
                    false
                }
            }
            Token::FOR
            | Token::FOR_OF
            | Token::FOR_AWAIT_OF
            | Token::FOR_IN
            | Token::SWITCH_BODY => {
                let mut scope = LocalScope::new(false);
                self.scan_local_vars(ast, &mut scope, n, n, false, true);
                if !scope.vars.is_empty() {
                    self.scopes.push(scope);
                    true
                } else {
                    false
                }
            }
            _ => false,
        };

        let mut child = n.get_first_child(ast);
        while let Some(c) = child {
            self.walk(ast, c, Some(n));
            if self.needs_serial_fallback {
                if pushed_scope {
                    self.scopes.pop();
                }
                return;
            }
            child = c.get_next(ast);
        }

        // Post-order visit (mirrors `ConstCheck::visit`).
        match tok {
            Token::NAME if NodeUtil::is_name_declaration(ast, parent) => {
                let name = n.get_string_ref(ast);
                match self.resolve(name) {
                    None => self.needs_serial_fallback = true,
                    Some(ResolvedVar::ImplicitNonConst) => {}
                    Some(ResolvedVar::Local(local)) => {
                        if local.is_const {
                            if n.is_from_externs(ast) {
                                self.local_initialized.insert(local.id);
                            } else if n.has_children(ast)
                                && !self.local_initialized.insert(local.id)
                            {
                                self.events.push(ScriptConstEvent::LocalError {
                                    node: n,
                                    decl_node: local.decl_node,
                                    name: name.clone(),
                                });
                            }
                        }
                    }
                    Some(ResolvedVar::Global(var, true)) => {
                        self.events.push(ScriptConstEvent::GlobalNameDecl {
                            var,
                            node: n,
                            is_extern: n.is_from_externs(ast),
                            has_init: n.has_children(ast),
                        });
                    }
                    Some(ResolvedVar::Global(_, false)) => {}
                }
            }
            Token::ASSIGN
            | Token::ASSIGN_BITOR
            | Token::ASSIGN_BITXOR
            | Token::ASSIGN_BITAND
            | Token::ASSIGN_LSH
            | Token::ASSIGN_RSH
            | Token::ASSIGN_URSH
            | Token::ASSIGN_ADD
            | Token::ASSIGN_SUB
            | Token::ASSIGN_MUL
            | Token::ASSIGN_DIV
            | Token::ASSIGN_MOD
            | Token::ASSIGN_EXPONENT => {
                let lhs = n.get_first_child(ast).unwrap();
                if lhs.is_name(ast) {
                    let name = lhs.get_string_ref(ast);
                    match self.resolve(name) {
                        None => self.needs_serial_fallback = true,
                        Some(ResolvedVar::ImplicitNonConst) => {}
                        Some(ResolvedVar::Local(local)) => {
                            if local.is_const && !self.local_initialized.insert(local.id) {
                                self.events.push(ScriptConstEvent::LocalError {
                                    node: n,
                                    decl_node: local.decl_node,
                                    name: name.clone(),
                                });
                            }
                        }
                        Some(ResolvedVar::Global(var, true)) => {
                            self.events
                                .push(ScriptConstEvent::GlobalAssign { var, node: n });
                        }
                        Some(ResolvedVar::Global(_, false)) => {}
                    }
                }
            }
            Token::INC | Token::DEC => {
                let lhs = n.get_first_child(ast).unwrap();
                if lhs.is_name(ast) {
                    let name = lhs.get_string_ref(ast);
                    match self.resolve(name) {
                        None => self.needs_serial_fallback = true,
                        Some(ResolvedVar::ImplicitNonConst) => {}
                        Some(ResolvedVar::Local(local)) => {
                            if local.is_const {
                                self.events.push(ScriptConstEvent::LocalError {
                                    node: n,
                                    decl_node: local.decl_node,
                                    name: name.clone(),
                                });
                            }
                        }
                        Some(ResolvedVar::Global(var, true)) => {
                            self.events
                                .push(ScriptConstEvent::GlobalIncDec { var, node: n });
                        }
                        Some(ResolvedVar::Global(_, false)) => {}
                    }
                }
            }
            _ => {}
        }

        if pushed_scope {
            self.scopes.pop();
        }
    }
}

enum ResolvedVar {
    Local(LocalVar),
    Global(VarId, bool),
    ImplicitNonConst,
}

/// Java's string conversion of a nullable String (`"" + s`).
fn java_string(s: Option<String>) -> String {
    s.unwrap_or_else(|| "null".to_string())
}

impl CompilerPass for ConstCheck {
    // port: ConstCheck#process
    fn process(&mut self, compiler: &mut AbstractCompiler, externs: NodeId, root: NodeId) {
        let mode = *FAST_MODE;
        if mode == FastMode::Verify {
            self.verify_capture = Some((true, Vec::new()));
            let used_fast = self.process_parallel(compiler, externs, root);
            let (_, fast_reports) = self.verify_capture.take().unwrap();
            if used_fast {
                let mut serial = ConstCheck::new(compiler);
                serial.verify_capture = Some((false, Vec::new()));
                NodeTraversal::traverse_roots(compiler, &mut serial, externs, root);
                let (_, serial_reports) = serial.verify_capture.take().unwrap();
                assert_eq!(
                    fast_reports, serial_reports,
                    "CLOSURE_RS_CONST_CHECK_FAST=verify: diagnostic mismatch"
                );
                return;
            }
        }
        if mode != FastMode::Off && self.process_parallel(compiler, externs, root) {
            return;
        }
        NodeTraversal::traverse_roots(compiler, self, externs, root);
    }
}

impl Callback for ConstCheck {
    // port: NodeTraversal.AbstractPostOrderCallback#shouldTraverse
    fn should_traverse(
        &mut self,
        _t: &mut NodeTraversal<'_>,
        _n: NodeId,
        _parent: Option<NodeId>,
    ) -> bool {
        true
    }

    // port: ConstCheck#visit
    #[allow(clippy::collapsible_match)] // Retain Java control flow.
    fn visit(&mut self, t: &mut NodeTraversal<'_>, n: NodeId, parent: Option<NodeId>) {
        match n.get_token(t) {
            Token::NAME => {
                if NodeUtil::is_name_declaration(t, parent) {
                    let scope = t.get_scope();
                    let var = scope.get_var_of_node(t.get_compiler(), n);
                    if Self::is_constant(t.get_compiler(), var, n) {
                        let var = var.unwrap();
                        // If a constant is declared in externs, add it to initializedConstants to
                        // indicate that it is initialized externally.
                        if n.is_from_externs(t) {
                            self.initialized_constants.insert(var);
                        } else if n.has_children(t) && !self.initialized_constants.insert(var) {
                            let name = n.get_string_ref(t).to_string();
                            self.report_error(t.get_compiler(), n, var, &name);
                        }
                    }
                }
            }
            Token::ASSIGN
            | Token::ASSIGN_BITOR
            | Token::ASSIGN_BITXOR
            | Token::ASSIGN_BITAND
            | Token::ASSIGN_LSH
            | Token::ASSIGN_RSH
            | Token::ASSIGN_URSH
            | Token::ASSIGN_ADD
            | Token::ASSIGN_SUB
            | Token::ASSIGN_MUL
            | Token::ASSIGN_DIV
            | Token::ASSIGN_MOD
            | Token::ASSIGN_EXPONENT => {
                let lhs = n.get_first_child(t).unwrap();
                if lhs.is_name(t) {
                    let scope = t.get_scope();
                    let var = scope.get_var_of_node(t.get_compiler(), lhs);
                    if Self::is_constant(t.get_compiler(), var, lhs)
                        && !self.initialized_constants.insert(var.unwrap())
                    {
                        let name = lhs.get_string_ref(t).to_string();
                        self.report_error(t.get_compiler(), n, var.unwrap(), &name);
                    } else if var.is_some_and(|var| var.is_goog_module_exports(t.get_compiler()))
                        && !self.initialized_constants.insert(var.unwrap())
                    {
                        if let Some((emit, log)) = &mut self.verify_capture {
                            log.push((n, None, "exports".to_string()));
                            if !*emit {
                                return;
                            }
                        }
                        let source_file_name = java_string(n.get_source_file_name(t));
                        let compiler = t.get_compiler();
                        let error = JSError::make(
                            compiler,
                            n,
                            &CONST_REASSIGNED_VALUE_ERROR,
                            &["exports", &source_file_name],
                        );
                        compiler.report(error);
                    }
                }
            }
            Token::INC | Token::DEC => {
                let lhs = n.get_first_child(t).unwrap();
                if lhs.is_name(t) {
                    let scope = t.get_scope();
                    let var = scope.get_var_of_node(t.get_compiler(), lhs);
                    if Self::is_constant(t.get_compiler(), var, lhs) {
                        let name = lhs.get_string_ref(t).to_string();
                        self.report_error(t.get_compiler(), n, var.unwrap(), &name);
                    }
                }
            }
            _ => {}
        }
    }
}
