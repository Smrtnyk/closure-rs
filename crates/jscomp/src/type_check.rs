/*
 * Copyright 2004 The Closure Compiler Authors.
 * Copyright 2006 The Closure Compiler Authors.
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
//   src/com/google/javascript/jscomp/TypeCheck.java,
//   src/com/google/javascript/jscomp/TypedScopeCreator.java.

use crate::diagnostic_group::DiagnosticGroup;
use crate::diagnostic_type::DiagnosticType;
use crate::{
    abstract_compiler::AbstractCompiler,
    abstract_scope::AbstractScopeHandle,
    black_hole_error_manager::BlackHoleErrorManager,
    check_level::CheckLevel,
    coding_convention::SubclassType,
    compiler_pass::CompilerPass,
    destructured_target::DestructuredTarget,
    diagnostic::log_file::LogFile,
    diagnostic_group_path_suppressing_warnings_guard::DiagnosticGroupPathSuppressingWarningsGuard,
    diagnostic_group_warnings_guard::DiagnosticGroupWarningsGuard,
    error_handler::ErrorHandler,
    error_manager::ErrorManager,
    infer_js_doc_info::{InferJSDocInfo, SkipExternTypeCheckMode, skip_extern_typecheck_mode},
    j2cl_source_utils::J2clSourceUtils,
    j2cl_suppress_warnings_guard::J2clSuppressWarningsGuard,
    js_error::JSError,
    js_iterables::JsIterables,
    module_import_resolver::ModuleImportResolver,
    node_traversal::{Callback, NodeTraversal, is_plain_token},
    node_util::NodeUtil,
    promises::Promises,
    reverse_abstract_interpreter::ReverseAbstractInterpreter,
    scope::ScopeId,
    scope_creator::ScopeCreator,
    source_file::{bundled_script::BundledScript, declarations},
    strict_warnings_guard::StrictWarningsGuard,
    thread_safe_delegating_error_manager::ThreadSafeDelegatingErrorManager,
    type_inference_pass::TypeInferencePass,
    type_validator::{self, TypeValidator},
    typed_scope::TypedScope,
    typed_scope_creator::{TypedScopeCreator, extern_checks},
    warnings_guard::WarningsGuard,
};
use closure_jstype::{
    JSTypeNative::{
        self, ARRAY_TYPE, BIGINT_OBJECT_FUNCTION_TYPE, BIGINT_TYPE, BOOLEAN_TYPE, NULL_TYPE,
        NULL_VOID, NUMBER_TYPE, OBJECT_FUNCTION_TYPE, OBJECT_TYPE, PROMISE_TYPE,
        READONLY_ARRAY_TYPE, REGEXP_TYPE, STRING_TYPE, SYMBOL_OBJECT_FUNCTION_TYPE, UNKNOWN_TYPE,
        VOID_TYPE,
    },
    JSTypeRegistry, TypeId,
    function_type::Parameter,
    js_type::SubtypingMode,
    js_type_class::JSTypeClass,
    js_type_registry::{PropDefinitionKind, extern_changes::ExternTypes},
    prelude::{
        EnumElementType, EnumType, FunctionType, JSType, NamedType, ObjectType, TemplatizedType,
    },
    property::{Property, PropertyKey, StringKey, SymbolKey},
    rhino::js_type_expression::JSTypeExpressionExt,
};
use closure_rhino::{
    check_argument, check_not_null, check_state,
    js_string::JsString,
    js_type_expression::JSTypeExpression,
    jscomp_base::tri::Tri,
    jsdoc_info::JSDocInfo,
    node::{Ast, NodeId, SnapshotUse, TokenSet},
    qualified_name::QualifiedName,
    token::Token,
};
use std::sync::{Arc, LazyLock, Mutex};

//
// Internal errors
//
// port: TypeCheck#UNEXPECTED_TOKEN
pub static UNEXPECTED_TOKEN: DiagnosticType = DiagnosticType::error(
    "JSC_INTERNAL_ERROR_UNEXPECTED_TOKEN",
    "Internal Error: TypeCheck doesn''t know how to handle {0}",
);

//
// User warnings
//
// port: TypeCheck#DETERMINISTIC_TEST
pub static DETERMINISTIC_TEST: DiagnosticType = DiagnosticType::warning(
    "JSC_DETERMINISTIC_TEST",
    "condition always evaluates to {2}\nleft : {0}\nright: {1}",
);

// port: TypeCheck#INEXISTENT_ENUM_ELEMENT
pub static INEXISTENT_ENUM_ELEMENT: DiagnosticType = DiagnosticType::warning(
    "JSC_INEXISTENT_ENUM_ELEMENT",
    "element {0} does not exist on this enum",
);

// port: TypeCheck#INEXISTENT_PROPERTY
pub static INEXISTENT_PROPERTY: DiagnosticType = DiagnosticType::warning(
    "JSC_INEXISTENT_PROPERTY",
    "Property {0} never defined on {1}",
);

// port: TypeCheck#POSSIBLE_INEXISTENT_PROPERTY_EXPLANATION
pub const POSSIBLE_INEXISTENT_PROPERTY_EXPLANATION: &str = "\n\nThis property is accessed on a \"loose\" type, but is not defined anywhere in the program, so it must not exist.";

// port: TypeCheck#POSSIBLE_INEXISTENT_PROPERTY
pub static POSSIBLE_INEXISTENT_PROPERTY: DiagnosticType = DiagnosticType::disabled(
    "JSC_POSSIBLE_INEXISTENT_PROPERTY",
    "Property {0} never defined on {1}\n\nThis property is accessed on a \"loose\" type, but is not defined anywhere in the program, so it must not exist.",
);

// port: TypeCheck#INEXISTENT_PROPERTY_WITH_SUGGESTION
pub static INEXISTENT_PROPERTY_WITH_SUGGESTION: DiagnosticType = DiagnosticType::warning(
    "JSC_INEXISTENT_PROPERTY_WITH_SUGGESTION",
    "Property {0} never defined on {1}. Did you mean {2}?",
);

// port: TypeCheck#STRICT_INEXISTENT_PROPERTY
pub static STRICT_INEXISTENT_PROPERTY: DiagnosticType = DiagnosticType::disabled(
    "JSC_STRICT_INEXISTENT_PROPERTY",
    "Property {0} never defined on {1}",
);

// port: TypeCheck#STRICT_INEXISTENT_UNION_PROPERTY
pub static STRICT_INEXISTENT_UNION_PROPERTY: DiagnosticType = DiagnosticType::disabled(
    "JSC_STRICT_INEXISTENT_UNION_PROPERTY",
    "Property {0} not defined on all member types of {1}",
);

// port: TypeCheck#STRICT_INEXISTENT_PROPERTY_WITH_SUGGESTION
pub static STRICT_INEXISTENT_PROPERTY_WITH_SUGGESTION: DiagnosticType = DiagnosticType::disabled(
    "JSC_STRICT_INEXISTENT_PROPERTY_WITH_SUGGESTION",
    "Property {0} never defined on {1}. Did you mean {2}?",
);

// port: TypeCheck#NOT_A_CONSTRUCTOR
pub static NOT_A_CONSTRUCTOR: DiagnosticType = DiagnosticType::warning(
    "JSC_NOT_A_CONSTRUCTOR",
    "cannot instantiate non-constructor, found type: {0}",
);

// port: TypeCheck#INSTANTIATE_ABSTRACT_CLASS
pub static INSTANTIATE_ABSTRACT_CLASS: DiagnosticType = DiagnosticType::warning(
    "JSC_INSTANTIATE_ABSTRACT_CLASS",
    "cannot instantiate abstract class",
);

// port: TypeCheck#BIT_OPERATION
pub static BIT_OPERATION: DiagnosticType = DiagnosticType::warning(
    "JSC_BAD_TYPE_FOR_BIT_OPERATION",
    "operator {0} cannot be applied to {1}",
);

// port: TypeCheck#UNARY_OPERATION
pub static UNARY_OPERATION: DiagnosticType = DiagnosticType::warning(
    "JSC_BAD_TYPE_FOR_UNARY_OPERATION",
    "unary operator {0} cannot be applied to {1}",
);

// port: TypeCheck#BINARY_OPERATION
pub static BINARY_OPERATION: DiagnosticType = DiagnosticType::warning(
    "JSC_BAD_TYPES_FOR_BINARY_OPERATION",
    "operator {0} cannot be applied to {1} and {2}",
);

// port: TypeCheck#NOT_CALLABLE
pub static NOT_CALLABLE: DiagnosticType =
    DiagnosticType::warning("JSC_NOT_FUNCTION_TYPE", "{0} expressions are not callable");

// port: TypeCheck#CONSTRUCTOR_NOT_CALLABLE
pub static CONSTRUCTOR_NOT_CALLABLE: DiagnosticType = DiagnosticType::warning(
    "JSC_CONSTRUCTOR_NOT_CALLABLE",
    "Constructor {0} should be called with the \"new\" keyword",
);

// port: TypeCheck#ABSTRACT_SUPER_METHOD_NOT_USABLE
pub static ABSTRACT_SUPER_METHOD_NOT_USABLE: DiagnosticType = DiagnosticType::warning(
    "JSC_ABSTRACT_SUPER_METHOD_NOT_USABLE",
    "Abstract super method {0} cannot be dereferenced",
);

// port: TypeCheck#FUNCTION_MASKS_VARIABLE
pub static FUNCTION_MASKS_VARIABLE: DiagnosticType = DiagnosticType::warning(
    "JSC_FUNCTION_MASKS_VARIABLE",
    "function {0} masks variable (IE bug)",
);

// port: TypeCheck#MULTIPLE_VAR_DEF
pub static MULTIPLE_VAR_DEF: DiagnosticType = DiagnosticType::warning(
    "JSC_MULTIPLE_VAR_DEF",
    "declaration of multiple variables with shared type information",
);

// port: TypeCheck#INVALID_INTERFACE_MEMBER_DECLARATION
pub static INVALID_INTERFACE_MEMBER_DECLARATION: DiagnosticType = DiagnosticType::warning(
    "JSC_INVALID_INTERFACE_MEMBER_DECLARATION",
    "interface members can only be empty property declarations, empty functions{0}",
);

// port: TypeCheck#INTERFACE_METHOD_NOT_EMPTY
pub static INTERFACE_METHOD_NOT_EMPTY: DiagnosticType = DiagnosticType::warning(
    "JSC_INTERFACE_METHOD_NOT_EMPTY",
    "interface member functions must have an empty body",
);

// port: TypeCheck#CONFLICTING_EXTENDED_TYPE
pub static CONFLICTING_EXTENDED_TYPE: DiagnosticType = DiagnosticType::warning(
    "JSC_CONFLICTING_EXTENDED_TYPE",
    "{1} cannot extend this type; {0}s can only extend {0}s",
);

// port: TypeCheck#ES5_CLASS_EXTENDING_ES6_CLASS
pub static ES5_CLASS_EXTENDING_ES6_CLASS: DiagnosticType = DiagnosticType::warning(
    "JSC_ES5_CLASS_EXTENDING_ES6_CLASS",
    "ES5 class {0} cannot extend ES6 class {1}",
);

// port: TypeCheck#DICT_EXTEND_STRUCT_TYPE
pub static DICT_EXTEND_STRUCT_TYPE: DiagnosticType = DiagnosticType::warning(
    "JSC_DICT_EXTEND_STRUCT_TYPE",
    "@dict class {0} cannot extend @struct class {1}",
);

// port: TypeCheck#STRUCT_EXTEND_DICT_TYPE
pub static STRUCT_EXTEND_DICT_TYPE: DiagnosticType = DiagnosticType::warning(
    "JSC_DICT_EXTEND_STRUCT_TYPE",
    "@struct class {0} cannot extend @dict class {1}",
);

// port: TypeCheck#ES6_CLASS_EXTENDING_CLASS_WITH_GOOG_INHERITS
pub static ES6_CLASS_EXTENDING_CLASS_WITH_GOOG_INHERITS: DiagnosticType = DiagnosticType::warning(
    "JSC_ES6_CLASS_EXTENDING_CLASS_WITH_GOOG_INHERITS",
    "Do not use goog.inherits with ES6 classes. Use the ES6 `extends` keyword to inherit instead.",
);

// port: TypeCheck#INTERFACE_EXTENDS_LOOP
pub static INTERFACE_EXTENDS_LOOP: DiagnosticType = DiagnosticType::warning(
    "JSC_INTERFACE_EXTENDS_LOOP",
    "extends loop involving {0}, loop: {1}",
);

// port: TypeCheck#CONFLICTING_IMPLEMENTED_TYPE
pub static CONFLICTING_IMPLEMENTED_TYPE: DiagnosticType = DiagnosticType::warning(
    "JSC_CONFLICTING_IMPLEMENTED_TYPE",
    "{0} cannot implement this type; an interface can only extend, but not implement interfaces",
);

// port: TypeCheck#BAD_IMPLEMENTED_TYPE
pub static BAD_IMPLEMENTED_TYPE: DiagnosticType = DiagnosticType::warning(
    "JSC_IMPLEMENTS_NON_INTERFACE",
    "can only implement interfaces",
);

// port: TypeCheck#HIDDEN_SUPERCLASS_PROPERTY
pub static HIDDEN_SUPERCLASS_PROPERTY: DiagnosticType = DiagnosticType::disabled(
    "JSC_HIDDEN_SUPERCLASS_PROPERTY",
    "property {0} already defined on superclass {1}; use @override to override it",
);

// port: TypeCheck#HIDDEN_PROTOTYPAL_SUPERTYPE_PROPERTY
pub static HIDDEN_PROTOTYPAL_SUPERTYPE_PROPERTY: DiagnosticType = DiagnosticType::disabled(
    "JSC_PROTOTYPAL_HIDDEN_SUPERCLASS_PROPERTY",
    "property {0} already defined on supertype {1}; use @override to override it",
);

// port: TypeCheck#HIDDEN_INTERFACE_PROPERTY
pub static HIDDEN_INTERFACE_PROPERTY: DiagnosticType = DiagnosticType::disabled(
    "JSC_HIDDEN_INTERFACE_PROPERTY",
    "property {0} already defined on interface {1}; use @override to override it",
);

// port: TypeCheck#HIDDEN_PROTOTYPAL_SUPERTYPE_PROPERTY_MISMATCH
pub static HIDDEN_PROTOTYPAL_SUPERTYPE_PROPERTY_MISMATCH: DiagnosticType = DiagnosticType::warning(
    "JSC_HIDDEN_PROTOTYPAL_SUPERTYPE_PROPERTY_MISMATCH",
    "mismatch of the {0} property type and the type of the property it overrides from supertype {1}\noriginal: {2}\noverride: {3}",
);

// port: TypeCheck#UNKNOWN_OVERRIDE
pub static UNKNOWN_OVERRIDE: DiagnosticType = DiagnosticType::warning(
    "JSC_UNKNOWN_OVERRIDE",
    "property {0} not defined on any superclass of {1}",
);

// port: TypeCheck#UNKNOWN_PROTOTYPAL_OVERRIDE
pub static UNKNOWN_PROTOTYPAL_OVERRIDE: DiagnosticType = DiagnosticType::warning(
    "JSC_UNKNOWN_PROTOTYPAL_OVERRIDE",
    "property {0} not defined on any supertype of {1}",
);

// port: TypeCheck#UNKNOWN_EXPR_TYPE
pub static UNKNOWN_EXPR_TYPE: DiagnosticType = DiagnosticType::warning(
    "JSC_UNKNOWN_EXPR_TYPE",
    "could not determine the type of this expression",
);

// port: TypeCheck#WRONG_ARGUMENT_COUNT
pub static WRONG_ARGUMENT_COUNT: DiagnosticType = DiagnosticType::warning(
    "JSC_WRONG_ARGUMENT_COUNT",
    "Function {0}: called with {1} argument(s). Function requires at least {2} argument(s){3}.",
);

// port: TypeCheck#ILLEGAL_IMPLICIT_CAST
pub static ILLEGAL_IMPLICIT_CAST: DiagnosticType = DiagnosticType::warning(
    "JSC_ILLEGAL_IMPLICIT_CAST",
    "Illegal annotation on {0}. @implicitCast may only be used in externs.",
);

// port: TypeCheck#INCOMPATIBLE_EXTENDED_PROPERTY_TYPE
pub static INCOMPATIBLE_EXTENDED_PROPERTY_TYPE: DiagnosticType = DiagnosticType::warning(
    "JSC_INCOMPATIBLE_EXTENDED_PROPERTY_TYPE",
    "Interface {0} has a property {1} with incompatible types in its super interfaces {2} and {3}",
);

// port: TypeCheck#EXPECTED_THIS_TYPE
pub static EXPECTED_THIS_TYPE: DiagnosticType = DiagnosticType::warning(
    "JSC_EXPECTED_THIS_TYPE",
    "\"{0}\" must be called with a \"this\" type",
);

// port: TypeCheck#IN_USED_WITH_STRUCT
pub static IN_USED_WITH_STRUCT: DiagnosticType = DiagnosticType::warning(
    "JSC_IN_USED_WITH_STRUCT",
    "Cannot use the IN operator with structs",
);

// port: TypeCheck#ILLEGAL_PROPERTY_CREATION
pub static ILLEGAL_PROPERTY_CREATION: DiagnosticType = DiagnosticType::warning(
    "JSC_ILLEGAL_PROPERTY_CREATION",
    "Cannot add a property to a struct instance after it is constructed. (If you already declared the property, make sure to give it a type.)",
);

// port: TypeCheck#ILLEGAL_PROPERTY_CREATION_ON_UNION_TYPE
pub static ILLEGAL_PROPERTY_CREATION_ON_UNION_TYPE: DiagnosticType = DiagnosticType::disabled(
    "JSC_ILLEGAL_PROPERTY_CREATION_ON_UNION_TYPE",
    "Cannot add a property to an instance of union type.",
);

// port: TypeCheck#ILLEGAL_OBJLIT_KEY
pub static ILLEGAL_OBJLIT_KEY: DiagnosticType = DiagnosticType::warning(
    "JSC_ILLEGAL_OBJLIT_KEY",
    "Illegal key, the object literal is a {0}",
);

// port: TypeCheck#ILLEGAL_CLASS_KEY
pub static ILLEGAL_CLASS_KEY: DiagnosticType =
    DiagnosticType::warning("JSC_ILLEGAL_CLASS_KEY", "Illegal key, the class is a {0}");

// port: TypeCheck#NON_STRINGIFIABLE_OBJECT_KEY
pub static NON_STRINGIFIABLE_OBJECT_KEY: DiagnosticType = DiagnosticType::warning(
    "JSC_NON_STRINGIFIABLE_OBJECT_KEY",
    "Object type \"{0}\" contains non-stringifiable key and it may lead to an error. Please use ES6 Map instead or implement your own Map structure.",
);

// port: TypeCheck#ABSTRACT_METHOD_IN_CONCRETE_CLASS
pub static ABSTRACT_METHOD_IN_CONCRETE_CLASS: DiagnosticType = DiagnosticType::warning(
    "JSC_ABSTRACT_METHOD_IN_CONCRETE_CLASS",
    "Abstract methods can only appear in abstract classes. Please declare the class as @abstract",
);

// port: TypeCheck#CONFLICTING_GETTER_SETTER_TYPE
pub static CONFLICTING_GETTER_SETTER_TYPE: DiagnosticType = DiagnosticType::warning(
    "JSC_CONFLICTING_GETTER_SETTER_TYPE",
    "The types of the getter and setter for property ''{0}'' do not match.\ngetter type is: {1}\nsetter type is: {2}",
);

// port: TypeCheck#SAME_INTERFACE_MULTIPLE_IMPLEMENTS
pub static SAME_INTERFACE_MULTIPLE_IMPLEMENTS: DiagnosticType = DiagnosticType::warning(
    "JSC_SAME_INTERFACE_MULTIPLE_IMPLEMENTS",
    "Cannot @implement the same interface more than once\nRepeated interface: {0}",
);

// port: TypeCheck#PROPERTY_ASSIGNMENT_TO_READONLY_VALUE
pub static PROPERTY_ASSIGNMENT_TO_READONLY_VALUE: DiagnosticType = DiagnosticType::error(
    "JSC_PROPERTY_ASSIGNMENT_TO_READONLY_VALUE",
    "Should not assign to a property of readonly type ''{0}''",
);

// port: TypeCheck#ALL_DIAGNOSTICS
pub static ALL_DIAGNOSTICS: LazyLock<Arc<DiagnosticGroup>> = LazyLock::new(|| {
    Arc::new(DiagnosticGroup::new(&[
        &ABSTRACT_METHOD_IN_CONCRETE_CLASS,
        &ABSTRACT_SUPER_METHOD_NOT_USABLE,
        &BAD_IMPLEMENTED_TYPE,
        &BINARY_OPERATION,
        &BIT_OPERATION,
        &CONFLICTING_EXTENDED_TYPE,
        &CONFLICTING_GETTER_SETTER_TYPE,
        &CONFLICTING_IMPLEMENTED_TYPE,
        &CONSTRUCTOR_NOT_CALLABLE,
        &DETERMINISTIC_TEST,
        &ES5_CLASS_EXTENDING_ES6_CLASS,
        &EXPECTED_THIS_TYPE,
        &FUNCTION_MASKS_VARIABLE,
        &HIDDEN_PROTOTYPAL_SUPERTYPE_PROPERTY_MISMATCH,
        &ILLEGAL_CLASS_KEY,
        &ILLEGAL_IMPLICIT_CAST,
        &ILLEGAL_OBJLIT_KEY,
        &ILLEGAL_PROPERTY_CREATION,
        &ILLEGAL_PROPERTY_CREATION_ON_UNION_TYPE,
        &INCOMPATIBLE_EXTENDED_PROPERTY_TYPE,
        &INEXISTENT_ENUM_ELEMENT,
        &INEXISTENT_PROPERTY,
        &INEXISTENT_PROPERTY_WITH_SUGGESTION,
        &INSTANTIATE_ABSTRACT_CLASS,
        &INTERFACE_METHOD_NOT_EMPTY,
        &INVALID_INTERFACE_MEMBER_DECLARATION,
        &IN_USED_WITH_STRUCT,
        &MULTIPLE_VAR_DEF,
        &NON_STRINGIFIABLE_OBJECT_KEY,
        &NOT_A_CONSTRUCTOR,
        &NOT_CALLABLE,
        &STRUCT_EXTEND_DICT_TYPE,
        &DICT_EXTEND_STRUCT_TYPE,
        &POSSIBLE_INEXISTENT_PROPERTY,
        &PROPERTY_ASSIGNMENT_TO_READONLY_VALUE,
        &crate::rhino_error_reporter::CYCLIC_INHERITANCE_ERROR,
        &crate::rhino_error_reporter::TOO_MANY_TEMPLATE_PARAMS,
        &crate::rhino_error_reporter::TYPE_PARSE_ERROR,
        &crate::rhino_error_reporter::UNRECOGNIZED_TYPE_ERROR,
        &SAME_INTERFACE_MULTIPLE_IMPLEMENTS,
        &crate::type_validator::HIDDEN_SUPERCLASS_PROPERTY_MISMATCH,
        &crate::typed_scope_creator::CTOR_INITIALIZER,
        &crate::typed_scope_creator::IFACE_INITIALIZER,
        &crate::typed_scope_creator::LENDS_ON_NON_OBJECT,
        &crate::typed_scope_creator::UNKNOWN_LENDS,
        &UNARY_OPERATION,
        &UNKNOWN_OVERRIDE,
        &UNKNOWN_PROTOTYPAL_OVERRIDE,
        &WRONG_ARGUMENT_COUNT,
    ]))
});

// port: TypeCheck#ES5_INHERITANCE_DIAGNOSTIC_GROUP
pub static ES5_INHERITANCE_DIAGNOSTIC_GROUP: LazyLock<Arc<DiagnosticGroup>> =
    LazyLock::new(|| Arc::new(DiagnosticGroup::new(&[&ES5_CLASS_EXTENDING_ES6_CLASS])));

// port: TypeCheck#GOOG_INHERITS
static GOOG_INHERITS: LazyLock<QualifiedName> =
    LazyLock::new(|| QualifiedName::of("goog.inherits"));

/// Rust-only: Java's `LinkedHashMap<Property.Key, ObjectType>` in checkInterface (PropertyKey has
/// no Hash; insertion order is kept, `put` on an existing key replaces the value in place).
#[derive(Default)]
struct PropertyKeyMap(Vec<(PropertyKey, TypeId)>);

impl PropertyKeyMap {
    fn get(&self, key: &PropertyKey) -> Option<TypeId> {
        self.0.iter().find(|(k, _)| k == key).map(|(_, v)| *v)
    }

    fn put(&mut self, key: PropertyKey, value: TypeId) {
        match self.0.iter_mut().find(|(k, _)| *k == key) {
            Some(entry) => entry.1 = value,
            None => self.0.push((key, value)),
        }
    }

    fn put_all(&mut self, other: &PropertyKeyMap) {
        for (k, v) in &other.0 {
            self.put(k.clone(), *v);
        }
    }

    fn clear(&mut self) {
        self.0.clear();
    }
}

/// Rust-only: Java's `SuggestionPair`.
// port: TypeCheck.SuggestionPair
struct SuggestionPair {
    suggestion: String,
    // Java never reads it either (getClosestPropertySuggestion always returns null).
    #[allow(dead_code)]
    distance: i32,
}

/// Rust-only (performance divergence): bitflags memoized per `TypeId` in `TypeCheck`.
const TC_FLAG_POPULATED: u16 = 1 << 0;
const TC_FLAG_IS_DICT: u16 = 1 << 1;
const TC_FLAG_IS_STRUCT: u16 = 1 << 2;
const TC_FLAG_NOT_NULL_OR_UNDEF_OK: u16 = 1 << 3;
const TC_FLAG_IS_UNION: u16 = 1 << 4;
const TC_FLAG_MAY_BE_READONLY_ARRAY: u16 = 1 << 5;
const TC_FLAG_IS_UNKNOWN: u16 = 1 << 6;
const TC_FLAG_IS_EMPTY: u16 = 1 << 7;
const TC_FLAG_IS_ABSTRACT_NON_CTOR: u16 = 1 << 8;
const TC_FLAG_IS_LOW_CONFIDENCE: u16 = 1 << 9;

/// Rust-only (performance divergence): per-`check(externs_root, true)` state used to skip
/// unchanged bundled browser extern declarations when no user extern or JS mutated/redeclared
/// their owning types or global bindings.
struct BundledExternCheckState {
    fast_extern_active: bool,
    /// The externs' types when they were restored (`typed_externs`), and what changed since.
    extern_types: Option<ExternTypes>,
    /// Sorted coalesced `[start, end)` arena-index ranges of verified `BundledScript` prefixes, and
    /// that of the statements appended to them when `typed_externs_restored`.
    bundled_ranges: Vec<(u32, u32)>,
    /// Memoized per-`TypeId`: 0 = unknown, 1 = clean bundled type, 2 = dirty, 3 = visiting.
    clean_bundled_types: Vec<u8>,
    /// The last name `has_bundled_types` found to have them: the root, its type and that of its
    /// `prototype`. Most declarations are about the same class as the one before.
    last_bundled_name: Option<(JsString, TypeId, Option<TypeId>)>,
}

impl BundledExternCheckState {
    /// An error when every statement must be checked: the program changed a type of the externs in
    /// another way than by adding properties.
    fn for_externs(compiler: &mut AbstractCompiler, externs_root: NodeId) -> Result<Self, String> {
        let typed_externs_restored = matches!(
            compiler.typed_externs.outcome.as_deref(),
            Some("restored" | "captured")
        );
        let mut ranges: Vec<(u32, u32)> = Vec::new();
        if externs_root.is_root(compiler) {
            let mut child = externs_root.get_first_child(compiler);
            while let Some(script) = child {
                if script.is_script(compiler)
                    && compiler
                        .ast
                        .parsed_script_record::<BundledScript>(
                            script,
                            SnapshotUse::SyntaxNamesAndJsDoc,
                        )
                        .is_some()
                    && let Some((start, end)) = compiler.ast.parsed_script_range(script)
                {
                    ranges.push((start, end));
                }
                child = script.get_next(compiler);
            }
        }
        if typed_externs_restored {
            // The restore has compared the statements appended to these scripts, too.
            ranges.push(compiler.typed_externs.appended);
        }
        ranges.sort_unstable();
        let mut bundled_ranges: Vec<(u32, u32)> = Vec::with_capacity(ranges.len());
        for (start, end) in ranges {
            if let Some(last) = bundled_ranges.last_mut()
                && start <= last.1
            {
                last.1 = last.1.max(end);
                continue;
            }
            bundled_ranges.push((start, end));
        }
        let mut state = Self {
            fast_extern_active: !bundled_ranges.is_empty(),
            extern_types: None,
            bundled_ranges,
            clean_bundled_types: Vec::new(),
            last_bundled_name: None,
        };
        let extern_types = compiler
            .get_type_registry()
            .extern_changes_take(&|node| state.in_bundled_ranges(node));
        if typed_externs_restored {
            state.extern_types = Some(extern_types?);
        }
        Ok(state)
    }

    #[inline]
    fn in_bundled_ranges(&self, node: NodeId) -> bool {
        let idx = node.arena_index() as u32;
        for &(start, end) in &self.bundled_ranges {
            if idx < start {
                return false;
            }
            if idx < end {
                return true;
            }
        }
        false
    }
}

/// Rust-only (verification): forwards every diagnostic to the real `ErrorManager` while also
/// recording into a `BlackHoleErrorManager` so `CLOSURE_RS_SKIP_EXTERN_TYPECHECK=verify` can
/// compare fast vs full diagnostics without polluting the real manager during the fast run.
struct TeeErrorManager {
    real: Arc<Mutex<ThreadSafeDelegatingErrorManager>>,
    captured: Arc<Mutex<BlackHoleErrorManager>>,
}

impl ErrorHandler for TeeErrorManager {
    fn report(&mut self, level: CheckLevel, error: JSError) {
        self.captured.lock().unwrap().report(level, error.clone());
        self.real.lock().unwrap().report(level, error);
    }
}

impl ErrorManager for TeeErrorManager {
    fn generate_report(&mut self, ast: &Ast) {
        self.real.lock().unwrap().generate_report(ast);
    }
    fn get_error_count(&self) -> i32 {
        self.real.lock().unwrap().get_error_count()
    }
    fn get_warning_count(&self) -> i32 {
        self.real.lock().unwrap().get_warning_count()
    }
    fn get_errors(&self) -> Vec<JSError> {
        self.real.lock().unwrap().get_errors()
    }
    fn get_warnings(&self) -> Vec<JSError> {
        self.real.lock().unwrap().get_warnings()
    }
    fn set_typed_percent(&mut self, value: f64) {
        self.real.lock().unwrap().set_typed_percent(value);
    }
    fn get_typed_percent(&self) -> f64 {
        self.real.lock().unwrap().get_typed_percent()
    }
    fn has_halting_errors(&self) -> bool {
        self.real.lock().unwrap().has_halting_errors()
    }
}

/// Rust-only (performance divergence): cached constructor nominal inheritance summary.
type CtorNominalInfo = (bool, Option<TypeId>, Arc<[TypeId]>);

/// Checks the types of JS expressions against any declared type information.
///
/// The Java fields `compiler` and `typeRegistry` are not stored (DESIGN §6): every method takes
/// the compiler, which owns the registry. Java shares the `TypedScopeCreator` with the compiler;
/// here TypeCheck owns it while it runs (the checkTypes factory takes it from the compiler and
/// restores it afterwards, see `into_scope_creator`).
pub struct TypeCheck {
    validator: Arc<TypeValidator>,

    reverse_interpreter: Arc<dyn ReverseAbstractInterpreter>,

    top_scope: Option<TypedScope>,

    scope_creator: Option<TypedScopeCreator>,

    report_unknown_types: bool,
    subtyping_mode: SubtypingMode,

    // This may be expensive, so don't emit these warnings if they're
    // explicitly turned off.
    report_missing_properties: bool,

    infer_js_doc_info: Option<InferJSDocInfo>,

    // These fields are used to calculate the percentage of expressions typed.
    typed_count: i32,
    null_count: i32,
    unknown_count: i32,
    in_externs: bool,

    /// Logs types for @logTypeInCompiler.
    debug_type_logger: Option<DebugTypeLogger>,

    /// Rust-only (performance divergence): cached `compiler.is_debug_logging_enabled()` for the
    /// current `check()` pass to skip per-node logger checks when disabled.
    debug_logging_enabled: bool,

    /// Rust-only (performance divergence): dense memo table indexed by `TypeId.0` of types already
    /// verified well-formed by `WellFormedTemplatizedTypeVerifier`.
    well_formed_templatized_types: Vec<bool>,

    /// Rust-only (performance divergence): dense memo table indexed by `TypeId.0` of JSDoc types
    /// already verified free of non-stringifiable object keys.
    clean_object_key_types: Vec<bool>,

    /// Rust-only (performance divergence): cached native types for the current `check()` pass.
    cached_unknown_type: Option<TypeId>,
    cached_checked_unknown_type: Option<TypeId>,
    cached_all_type: Option<TypeId>,
    cached_number_type: Option<TypeId>,
    cached_string_type: Option<TypeId>,
    cached_boolean_type: Option<TypeId>,
    cached_object_type: Option<TypeId>,
    cached_readonly_array_type: Option<TypeId>,

    /// Rust-only (performance divergence): sound upper bounds on whether the missing-property
    /// diagnostic families can be reported under the current `WarningsGuard` stack, allowing
    /// `visit_get_prop` / `check_property_access*` to skip `can_property_be_defined` and
    /// `report_missing_property` when the only possible diagnostic is guaranteed `CheckLevel::OFF`.
    strict_missing_props_enabled: bool,
    possible_missing_props_enabled: bool,
    inexistent_props_enabled: bool,

    /// Rust-only (performance divergence): dense per-`TypeId` memo table of immutable type
    /// predicates queried on `GETPROP`, `ASSIGN`, and node-accounting checks.
    type_check_flags: Vec<u16>,

    /// Rust-only (performance divergence): memoizes `JSTypeRegistry::can_property_be_defined`
    /// for `UNKNOWN_TYPE`, invalidated if `property_registration_epoch()` advances.
    unknown_prop_defined_cache: closure_rhino::fast_hash::LookupMap<JsString, PropDefinitionKind>,
    unknown_prop_cache_epoch: u64,

    /// Rust-only (performance divergence): dense per-`TypeId` cache of
    /// `(has_unknown_or_empty_supertype, super_class_constructor, all_implemented_interfaces)`
    /// for constructors.
    ctor_nominal_info: Vec<Option<Box<CtorNominalInfo>>>,

    /// Rust-only (performance divergence): state for the unchanged bundled browser externs
    /// fast path during `check(externs_root, true)`.
    bundled_extern_state: Option<BundledExternCheckState>,

    /// Rust-only (performance divergence): the bundled scripts whose recorded types were taken
    /// (`extern_checks`) and that the traversal of the externs has not passed yet, the next one
    /// last.
    recorded_externs: Vec<NodeId>,
}

impl TypeCheck {
    // port: TypeCheck#TypeCheck(AbstractCompiler,ReverseAbstractInterpreter,JSTypeRegistry,TypedScope,TypedScopeCreator)
    pub fn new_with_scope(
        compiler: &mut AbstractCompiler,
        reverse_interpreter: Arc<dyn ReverseAbstractInterpreter>,
        top_scope: Option<TypedScope>,
        scope_creator: Option<TypedScopeCreator>,
    ) -> Self {
        let validator = compiler.get_type_validator();
        let infer_js_doc_info = Some(InferJSDocInfo::new(compiler));
        Self {
            validator,
            reverse_interpreter,
            top_scope,
            scope_creator,
            report_unknown_types: false,
            subtyping_mode: SubtypingMode::NORMAL,
            report_missing_properties: true,
            infer_js_doc_info,
            typed_count: 0,
            null_count: 0,
            unknown_count: 0,
            in_externs: false,
            debug_type_logger: None,
            debug_logging_enabled: false,
            well_formed_templatized_types: Vec::new(),
            clean_object_key_types: Vec::new(),
            cached_unknown_type: None,
            cached_checked_unknown_type: None,
            cached_all_type: None,
            cached_number_type: None,
            cached_string_type: None,
            cached_boolean_type: None,
            cached_object_type: None,
            cached_readonly_array_type: None,
            strict_missing_props_enabled: true,
            possible_missing_props_enabled: true,
            inexistent_props_enabled: true,
            type_check_flags: Vec::new(),
            unknown_prop_defined_cache: closure_rhino::fast_hash::LookupMap::default(),
            unknown_prop_cache_epoch: 0,
            ctor_nominal_info: Vec::new(),
            bundled_extern_state: None,
            recorded_externs: Vec::new(),
        }
    }

    // port: TypeCheck#TypeCheck(AbstractCompiler,ReverseAbstractInterpreter,JSTypeRegistry)
    pub fn new(
        compiler: &mut AbstractCompiler,
        reverse_interpreter: Arc<dyn ReverseAbstractInterpreter>,
    ) -> Self {
        Self::new_with_scope(compiler, reverse_interpreter, None, None)
    }

    /// Turn on the missing property check. Returns this for easy chaining.
    // port: TypeCheck#reportMissingProperties
    pub fn report_missing_properties(mut self, report: bool) -> Self {
        self.report_missing_properties = report;
        self
    }

    /// Turn on the unknown types check. Returns this for easy chaining.
    // port: TypeCheck#reportUnknownTypes
    pub fn report_unknown_types(mut self, report: bool) -> Self {
        self.report_unknown_types = report;
        self
    }

    /// Rust-only: hands back the scope creator Java shares with the compiler.
    pub fn into_scope_creator(self) -> Option<TypedScopeCreator> {
        self.scope_creator
    }

    /// Main entry point of this phase of processing (`externsRoot` may be null).
    // port: TypeCheck#process
    pub fn process_nullable(
        &mut self,
        compiler: &mut AbstractCompiler,
        externs_root: Option<NodeId>,
        js_root: NodeId,
    ) {
        check_not_null!(self.scope_creator.as_ref());
        check_not_null!(self.top_scope);

        let externs_and_js = js_root.get_parent(compiler);
        check_state!(externs_and_js.is_some());
        check_state!(
            externs_root.is_none()
                || externs_and_js
                    .unwrap()
                    .has_child(compiler, externs_root.unwrap())
        );

        // try-with-resources: the logger closes when the block ends.
        self.debug_type_logger = Some(DebugTypeLogger::new(compiler));
        if let Some(externs_root) = externs_root {
            self.check(compiler, externs_root, true);
        }
        self.check(compiler, js_root, false);
        if let Some(logger) = self.debug_type_logger.as_mut() {
            logger.close();
        }
    }

    /// Main entry point of this phase for testing code.
    ///
    /// `externs_root` may be null or a ROOT node. If null the externs are not typechecked. Note:
    /// the externs node must always exist in the AST, even if not typechecked. `js_root` must be
    /// a ROOT node and the second child of the global ROOT.
    // port: TypeCheck#processForTesting
    pub fn process_for_testing(
        &mut self,
        compiler: &mut AbstractCompiler,
        externs_root: Option<NodeId>,
        js_root: NodeId,
    ) -> TypedScope {
        check_state!(self.scope_creator.is_none());
        check_state!(self.top_scope.is_none());

        check_argument!(
            externs_root.is_none() || externs_root.unwrap().is_root(compiler),
            "%s",
            externs_root.map_or_else(|| "null".to_owned(), |r| r.to_string(compiler))
        );
        check_argument!(js_root.is_root(compiler), "%s", js_root.to_string(compiler));

        check_state!(
            js_root.has_parent(compiler) && js_root.get_parent(compiler).unwrap().is_root(compiler),
            "%s",
            js_root
                .get_parent(compiler)
                .map_or_else(|| "null".to_owned(), |p| p.to_string(compiler))
        );
        check_state!(
            externs_root.is_none() || externs_root.unwrap().get_next(compiler) == Some(js_root),
            "externs root must be the preceding sibling of the js root"
        );

        let scope_creator = TypedScopeCreator::new(compiler);

        let mut inference_pass = TypeInferencePass::new(
            compiler,
            Arc::clone(&self.reverse_interpreter),
            scope_creator,
        );
        let global_root = js_root.get_parent(compiler).unwrap();
        self.top_scope = Some(inference_pass.infer_all_scopes(compiler, global_root));
        self.scope_creator = Some(inference_pass.into_scope_creator());

        self.process_nullable(compiler, externs_root, js_root);

        compiler.set_type_checking_has_run(true);
        compiler.set_top_scope(self.top_scope);

        self.top_scope.unwrap()
    }

    // port: TypeCheck#check
    pub fn check(&mut self, compiler: &mut AbstractCompiler, node: NodeId, externs: bool) {
        self.in_externs = externs;
        self.debug_logging_enabled = compiler.is_debug_logging_enabled();
        self.cached_unknown_type = Some(self.get_native_type(compiler, UNKNOWN_TYPE));
        self.cached_checked_unknown_type =
            Some(self.get_native_type(compiler, JSTypeNative::CHECKED_UNKNOWN_TYPE));
        self.cached_all_type = Some(self.get_native_type(compiler, JSTypeNative::ALL_TYPE));
        self.cached_number_type = Some(self.get_native_type(compiler, NUMBER_TYPE));
        self.cached_string_type = Some(self.get_native_type(compiler, STRING_TYPE));
        self.cached_boolean_type = Some(self.get_native_type(compiler, BOOLEAN_TYPE));
        self.cached_object_type = Some(self.get_native_type(compiler, OBJECT_TYPE));
        self.cached_readonly_array_type = Some(self.get_native_type(compiler, READONLY_ARRAY_TYPE));
        let (strict_on, possible_on, inexistent_on) =
            Self::compute_missing_prop_warning_flags(compiler);
        self.strict_missing_props_enabled = strict_on;
        self.possible_missing_props_enabled = possible_on;
        self.inexistent_props_enabled = inexistent_on;
        let epoch = compiler.get_type_registry().property_registration_epoch();
        if epoch != self.unknown_prop_cache_epoch {
            self.unknown_prop_defined_cache.clear();
            self.unknown_prop_cache_epoch = epoch;
        }
        let top_scope = self.top_scope.unwrap();
        if externs && !self.debug_logging_enabled {
            match skip_extern_typecheck_mode() {
                SkipExternTypeCheckMode::Off => {
                    self.bundled_extern_state = None;
                    self.run_traversal(compiler, node, top_scope);
                }
                SkipExternTypeCheckMode::On => {
                    let state = BundledExternCheckState::for_externs(compiler, node);
                    let extern_types = match &state {
                        Ok(state) => state.extern_types.as_ref().ok_or("no recorded types"),
                        Err(reason) => Err(reason.as_str()),
                    };
                    // The only thing to report in the bundled externs is a strict missing property.
                    let applies = !self.strict_missing_props_enabled;
                    let plan = extern_checks::begin_type_check(compiler, extern_types, applies);
                    self.bundled_extern_state = state.ok();
                    match plan {
                        extern_checks::Plan::Ordinary => {
                            self.run_traversal(compiler, node, top_scope);
                        }
                        extern_checks::Plan::Recorded(scripts) => {
                            self.recorded_externs = scripts.iter().rev().copied().collect();
                            self.run_traversal(compiler, node, top_scope);
                            assert!(self.recorded_externs.is_empty());
                            self.bundled_extern_state = None;
                            extern_checks::infer_jsdoc(compiler);
                            self.infer_js_doc_info
                                .as_mut()
                                .unwrap()
                                .process_other_externs(compiler, node, &scripts);
                            return;
                        }
                        extern_checks::Plan::Watched(watched) => {
                            self.bundled_extern_state = None;
                            self.check_externs_watched(compiler, node, top_scope, watched);
                            return;
                        }
                    }
                    self.bundled_extern_state = None;
                }
                SkipExternTypeCheckMode::Verify => {
                    self.check_externs_verified(compiler, node, top_scope);
                }
            }
        } else {
            self.bundled_extern_state = None;
            let may_contain_synthetic_blocks = compiler
                .get_options_opt()
                .is_none_or(|o| o.get_synthetic_block_start_marker().is_some());
            if !externs && !self.debug_logging_enabled && !may_contain_synthetic_blocks {
                match parallel_typecheck_mode() {
                    ParallelTypeCheckMode::Off => {
                        self.run_traversal(compiler, node, top_scope);
                    }
                    ParallelTypeCheckMode::On => {
                        self.check_js_direct_or_parallel(compiler, node, top_scope, false);
                    }
                    ParallelTypeCheckMode::Verify => {
                        self.check_js_verified(compiler, node, top_scope);
                    }
                }
            } else {
                self.run_traversal(compiler, node, top_scope);
            }
        }
        let infer_js_doc_info = self.infer_js_doc_info.as_mut().unwrap();
        if externs {
            infer_js_doc_info.process_nullable(compiler, Some(node), None);
        } else {
            infer_js_doc_info.process_nullable(compiler, None, Some(node));
        }
    }

    /// Rust-only (performance divergence): returns `(strict, possible, inexistent)` upper bounds
    /// indicating whether each missing-property diagnostic family can ever be `CheckLevel::is_on()`
    /// under the active options warnings guard. Conservatively returns `(true, true, true)` if any
    /// path-enabling or unknown guard is installed or `CLOSURE_RS_SKIP_EXTERN_TYPECHECK=off`.
    fn compute_missing_prop_warning_flags(compiler: &AbstractCompiler) -> (bool, bool, bool) {
        if skip_extern_typecheck_mode() == SkipExternTypeCheckMode::Off {
            return (true, true, true);
        }
        let guard = compiler.get_options().get_warnings_guard();
        let all_safe = guard.get_guards().iter().all(|g| {
            let a = g.as_any();
            a.is::<DiagnosticGroupWarningsGuard>()
                || a.is::<StrictWarningsGuard>()
                || a.is::<J2clSuppressWarningsGuard>()
                || a.is::<DiagnosticGroupPathSuppressingWarningsGuard>()
        });
        if !all_safe {
            return (true, true, true);
        }
        let can_report = |dt: &'static DiagnosticType| -> bool {
            let dummy = JSError::make_without_location(dt, &[]);
            guard.level(&dummy).unwrap_or(dt.level).is_on()
        };
        let strict = can_report(&STRICT_INEXISTENT_PROPERTY)
            || can_report(&STRICT_INEXISTENT_PROPERTY_WITH_SUGGESTION)
            || can_report(&STRICT_INEXISTENT_UNION_PROPERTY);
        let possible = can_report(&POSSIBLE_INEXISTENT_PROPERTY);
        let inexistent =
            can_report(&INEXISTENT_PROPERTY) || can_report(&INEXISTENT_PROPERTY_WITH_SUGGESTION);
        (strict, possible, inexistent)
    }

    fn run_traversal(
        &mut self,
        compiler: &mut AbstractCompiler,
        node: NodeId,
        top_scope: TypedScope,
    ) {
        let mut scope_creator = self.scope_creator.take();
        {
            let mut adapter = scope_creator.as_mut().map(TypedScopeCreatorAdapter);
            let mut builder = NodeTraversal::builder();
            builder.set_compiler(compiler).set_callback(self);
            if let Some(adapter) = adapter.as_mut() {
                builder.set_scope_creator(adapter);
            }
            builder.traverse_with_scope(node, top_scope);
        }
        self.scope_creator = scope_creator;
    }

    /// Rust-only: checks all externs as Java does while `extern_checks` watches the effects.
    fn check_externs_watched(
        &mut self,
        compiler: &mut AbstractCompiler,
        externs_root: NodeId,
        top_scope: TypedScope,
        watched: Box<extern_checks::Watched>,
    ) {
        if watched.is_capture() {
            // The data holds for all options that do not enable this one.
            self.strict_missing_props_enabled = false;
            self.possible_missing_props_enabled = true;
            self.inexistent_props_enabled = true;
            self.report_missing_properties = true;
            self.report_unknown_types = true;
        }
        let mismatches = self.validator.get_mismatches().len();
        self.run_traversal(compiler, externs_root, top_scope);
        for mismatch in self.validator.get_mismatches().iter().skip(mismatches) {
            // Those of the externs of the user are not in the data.
            assert!(!watched.is_bundled(mismatch.location()));
        }
        let docs = watched.typed(compiler);
        let last = watched.last_script();
        let mut watched = Some(watched);
        let mut script = externs_root.get_first_child(compiler);
        while let Some(s) = script {
            script = s.get_next(compiler);
            let infer_js_doc_info = self.infer_js_doc_info.as_mut().unwrap();
            infer_js_doc_info.process_as_java(compiler, s);
            if s == last
                && let Some(watched) = watched.take()
            {
                watched.documented(compiler, &docs);
            }
        }
    }

    /// Rust-only (`CLOSURE_RS_SKIP_EXTERN_TYPECHECK=verify`): runs both the fast bundled-extern
    /// path and the full reference traversal, asserting identical diagnostics, type mismatches,
    /// and per-node `JSType`s across `externs_root`.
    fn check_externs_verified(
        &mut self,
        compiler: &mut AbstractCompiler,
        externs_root: NodeId,
        top_scope: TypedScope,
    ) {
        fn snapshot_types(ast: &Ast, n: NodeId, out: &mut Vec<(NodeId, Option<TypeId>)>) {
            out.push((n, n.get_jstype(ast)));
            let mut child = n.get_first_child(ast);
            while let Some(c) = child {
                snapshot_types(ast, c, out);
                child = c.get_next(ast);
            }
        }

        let mut orig_node_types = Vec::new();
        snapshot_types(&compiler.ast, externs_root, &mut orig_node_types);

        let orig_error_manager = compiler.get_error_manager_handle();
        let orig_validator = Arc::clone(&self.validator);

        // 1. Run fast path into an isolated error manager & validator.
        compiler.set_error_manager(Box::new(BlackHoleErrorManager::new()));
        let fast_validator = Arc::new(TypeValidator::new(compiler));
        self.validator = Arc::clone(&fast_validator);
        self.bundled_extern_state =
            BundledExternCheckState::for_externs(compiler, externs_root).ok();
        self.run_traversal(compiler, externs_root, top_scope);
        self.bundled_extern_state = None;

        let fast_errors = compiler.get_errors();
        let fast_warnings = compiler.get_warnings();
        let fast_mismatches = fast_validator.get_mismatches();
        let fast_node_types: Vec<Option<TypeId>> = orig_node_types
            .iter()
            .map(|&(n, _)| n.get_jstype(&compiler.ast))
            .collect();

        // 2. Restore original node JSTypes, validator, and install a TeeErrorManager for the full run.
        for &(n, orig_ty) in &orig_node_types {
            if n.get_jstype(&compiler.ast) != orig_ty {
                n.set_jstype(&mut compiler.ast, orig_ty);
            }
        }
        self.validator = orig_validator;
        let full_captured = Arc::new(Mutex::new(BlackHoleErrorManager::new()));
        compiler.set_error_manager(Box::new(TeeErrorManager {
            real: Arc::clone(&orig_error_manager),
            captured: Arc::clone(&full_captured),
        }));
        let before_mismatches_len = self.validator.get_mismatches().len();
        self.run_traversal(compiler, externs_root, top_scope);
        compiler.set_error_manager_handle(orig_error_manager);

        let full_errors = full_captured.lock().unwrap().get_errors();
        let full_warnings = full_captured.lock().unwrap().get_warnings();
        let full_mismatches = self.validator.get_mismatches()[before_mismatches_len..].to_vec();
        let full_node_types: Vec<Option<TypeId>> = orig_node_types
            .iter()
            .map(|&(n, _)| n.get_jstype(&compiler.ast))
            .collect();

        assert_eq!(
            fast_errors, full_errors,
            "CLOSURE_RS_SKIP_EXTERN_TYPECHECK=verify: extern error diagnostics differ"
        );
        assert_eq!(
            fast_warnings, full_warnings,
            "CLOSURE_RS_SKIP_EXTERN_TYPECHECK=verify: extern warning diagnostics differ"
        );
        assert_eq!(
            fast_mismatches, full_mismatches,
            "CLOSURE_RS_SKIP_EXTERN_TYPECHECK=verify: extern type mismatches differ"
        );
        if fast_node_types != full_node_types {
            for (idx, (&(n, _), (&ft, &rt))) in orig_node_types
                .iter()
                .zip(fast_node_types.iter().zip(full_node_types.iter()))
                .enumerate()
            {
                if ft != rt {
                    panic!(
                        "CLOSURE_RS_SKIP_EXTERN_TYPECHECK=verify: node JSType mismatch at idx={idx} node={} ({}): fast={ft:?}, full={rt:?}",
                        n.to_string(&compiler.ast),
                        n.get_location(&compiler.ast)
                    );
                }
            }
        }
    }

    // port: TypeCheck#report
    fn report(
        compiler: &mut AbstractCompiler,
        n: NodeId,
        diagnostic_type: &'static DiagnosticType,
        arguments: &[&str],
    ) {
        let error = JSError::make(compiler, n, diagnostic_type, arguments);
        compiler.report(error);
    }

    // port: TypeCheck#shouldTraverse
    fn should_traverse_impl(
        &mut self,
        t: &mut NodeTraversal<'_>,
        n: NodeId,
        parent: Option<NodeId>,
    ) -> bool {
        let token = n.get_token(t);
        if !self.debug_logging_enabled && token != Token::SCRIPT && token != Token::FUNCTION {
            return true;
        }
        // Start logging types if we're in debug mode and this node was annotated.
        if self.debug_logging_enabled {
            self.debug_type_logger
                .as_mut()
                .unwrap()
                .maybe_start_logging_at(t.get_compiler(), n);
        }

        if token == Token::SCRIPT {
            if self.recorded_externs.last() == Some(&n) {
                self.recorded_externs.pop();
                return false;
            }
            if NodeUtil::is_from_type_summary(t, n) {
                // Errors in type summary files are suppressed, so no use traversing them.
                return false;
            }
            if J2clSourceUtils::is_j2cl_source_node(t, n) {
                self.subtyping_mode = SubtypingMode::IGNORE_NULL_UNDEFINED;
            } else {
                self.subtyping_mode = SubtypingMode::NORMAL;
            }
            self.validator.set_subtyping_mode(self.subtyping_mode);
            if self.in_externs
                && !self.debug_logging_enabled
                && self.subtyping_mode == SubtypingMode::NORMAL
                && self
                    .bundled_extern_state
                    .as_ref()
                    .is_some_and(|s| s.fast_extern_active)
                && let Some((bundled, suffix)) =
                    t.bundled_script_prefix(n, SnapshotUse::SyntaxNamesAndJsDoc)
            {
                let mut stmt = n.get_first_child(t);
                for &record in bundled.declarations {
                    let Some(s) = stmt else {
                        break;
                    };
                    let next = s.get_next(t);
                    if !self.try_check_bundled_extern_stmt(t, s, record) {
                        t.traverse_replayed_child(s, n, self);
                    }
                    stmt = next;
                }
                let mut appended = suffix;
                while let Some(s) = appended {
                    appended = s.get_next(t);
                    if !self.try_check_appended_extern_stmt(t, s) {
                        t.traverse_replayed_child(s, n, self);
                    }
                }
                t.traverse_script_suffix(n, parent, None, self);
                return false;
            }
        } else if n.is_function(t) {
            // normal type checking
            let fn_name_node = n.get_first_child(t).unwrap();
            let fn_name_empty = fn_name_node.get_string_ref(t).is_empty();
            let mut outer_var_type: Option<TypeId> = None;
            if !fn_name_empty {
                let outer_scope = t.get_typed_scope();
                // Check for a bug in IE9 (quirks mode) and earlier where bleeding function names
                // would refer to the wrong variable (i.e.
                // "var x; var y = function x() { use(x); }" would pass the 'x' from the outer
                // scope, rather than the local alias bled into the function).
                let name = fn_name_node.get_string(t);
                let compiler = t.get_compiler();
                let var = outer_scope.get_var(compiler, name);
                if let Some(var) = var {
                    outer_var_type = var.get_type(compiler);
                    if var
                        .get_scope(compiler)
                        .has_same_container_scope(compiler, outer_scope)
                        // Ideally, we would want to check whether the type in the scope
                        // differs from the type being defined, but then the extern
                        // redeclarations of built-in types generates spurious warnings.
                        && !outer_var_type
                            .is_some_and(|ty| Self::is_function_type_instance(compiler, ty))
                        && !TypeValidator::has_duplicate_declaration_suppression(
                            compiler,
                            var.get_name_node(compiler).expect("NullPointerException"),
                        )
                    {
                        let var_name = var.get_name(compiler).to_string();
                        Self::report(compiler, n, &FUNCTION_MASKS_VARIABLE, &[&var_name]);
                    }
                }
            }

            // Rust-only (performance divergence): browser externs contain thousands of empty
            // function stubs (`function(a, b) {}` / `function Foo(a) {}`). Handle their bare-name
            // children and empty body inline here and return `false` so `NodeTraversal` skips
            // pushing and popping two `TypedScope`s (function + empty block) per stub.
            if self.in_externs
                && !self.debug_logging_enabled
                && !parent.is_some_and(|p| {
                    matches!(
                        p.get_token(t),
                        Token::FUNCTION | Token::FOR_OF | Token::FOR_AWAIT_OF
                    )
                })
                && declarations::is_plain_function_stub(t, n)
            {
                let param_list = fn_name_node.get_next(t).unwrap();
                let body = param_list.get_next(t).unwrap();
                let params_ready = param_list.children(t).all(|p| p.get_jstype(t).is_some());
                let can_resolve_fn_name = fn_name_empty
                    || fn_name_node.get_jstype(t).is_some()
                    || (NodeUtil::is_function_declaration(t, n) && {
                        let fn_name_str = fn_name_node.get_string_ref(t);
                        fn_name_str != "arguments"
                            && param_list
                                .children(t)
                                .all(|p| p.get_string_ref(t) != fn_name_str)
                    });
                if params_ready && can_resolve_fn_name {
                    let compiler = t.get_compiler();
                    // Post-order child 1: function name
                    self.validator.expect_well_formed_templatized_type_cached(
                        compiler,
                        fn_name_node,
                        &mut self.well_formed_templatized_types,
                    );
                    if !fn_name_empty && fn_name_node.get_jstype(compiler).is_none() {
                        let ty = outer_var_type
                            .unwrap_or_else(|| self.get_native_type(compiler, UNKNOWN_TYPE));
                        fn_name_node.set_jstype(compiler, Some(ty));
                    }
                    self.check_jsdoc_info_contains_object_with_bad_key(compiler, fn_name_node);
                    // Post-order child 2: param list + params
                    let mut param = param_list.get_first_child(compiler);
                    while let Some(p) = param {
                        self.validator.expect_well_formed_templatized_type_cached(
                            compiler,
                            p,
                            &mut self.well_formed_templatized_types,
                        );
                        self.check_jsdoc_info_contains_object_with_bad_key(compiler, p);
                        param = p.get_next(compiler);
                    }
                    self.validator.expect_well_formed_templatized_type_cached(
                        compiler,
                        param_list,
                        &mut self.well_formed_templatized_types,
                    );
                    self.check_jsdoc_info_contains_object_with_bad_key(compiler, param_list);
                    // Post-order child 3: empty body block
                    self.validator.expect_well_formed_templatized_type_cached(
                        compiler,
                        body,
                        &mut self.well_formed_templatized_types,
                    );
                    self.check_jsdoc_info_contains_object_with_bad_key(compiler, body);
                    // Post-order self: FUNCTION node
                    self.validator.expect_well_formed_templatized_type_cached(
                        compiler,
                        n,
                        &mut self.well_formed_templatized_types,
                    );
                    self.visit_function(compiler, n);
                    self.check_jsdoc_info_contains_object_with_bad_key(compiler, n);
                    return false;
                }
            }

            // TODO(user): Only traverse the function's body. The function's
            // name and arguments are traversed by the scope creator, and ideally
            // should not be traversed by the type checker.
        }
        true
    }

    /// Rust-only (performance divergence): fast per-statement check for unchanged bundled browser
    /// extern declarations (`BundledScript::declarations`), skipping `NodeTraversal` and
    /// redundant checks on pristine bundled extern types while falling back to full traversal on
    /// any collision, mutation, or non-trivial statement.
    fn try_check_bundled_extern_stmt(
        &mut self,
        t: &mut NodeTraversal<'_>,
        stmt: NodeId,
        record: u8,
    ) -> bool {
        let typed_externs_restored = self
            .bundled_extern_state
            .as_ref()
            .is_some_and(|s| s.extern_types.is_some());

        match declarations::kind(record) {
            declarations::PROPERTY => {
                // The record of an unchanged script, or the caller, vouches for this.
                debug_assert!(declarations::bare_property(t, stmt).is_some());
                let leaf_gp = stmt.get_first_child(t).unwrap();
                if stmt.get_jstype(t).is_some() || stmt.get_jsdoc_info_ref(t).is_some() {
                    return false;
                }
                let mut spine = [leaf_gp; 8];
                let mut len = 0usize;
                let mut cur = leaf_gp;
                while cur.is_get_prop(t) {
                    if len >= spine.len() {
                        return false;
                    }
                    spine[len] = cur;
                    len += 1;
                    cur = cur.get_first_child(t).unwrap();
                }
                if !cur.is_name(t) || cur.has_children(t) {
                    return false;
                }
                let root_name = cur;
                let Some(root_ty) = root_name.get_jstype(t) else {
                    return false;
                };
                if root_name.get_jsdoc_info_ref(t).is_some() {
                    return false;
                }
                // Fast path when `typed_externs` restored cleanly and the root type was not
                // mutated by any user extern or JS. A property that the externs give no type may
                // have a type of the program: one declared for its qualified name, which
                // `TypeInference#getPropertyType` looks up.
                if typed_externs_restored
                    && self.is_bundled_type_clean(t.get_compiler(), root_ty)
                    && self.has_bundled_types(t, root_name, &spine[1..len])
                    && leaf_gp
                        .get_jstype(t)
                        .is_some_and(|ty| self.is_bundled_type(ty))
                    && spine[1..len]
                        .iter()
                        .all(|&gp| gp.get_jsdoc_info_ref(t).is_none())
                {
                    return true;
                }
                // Always-sound inline spine check even without `typed_externs` restore or when
                // user code added properties to the root type.
                let compiler = t.get_compiler();
                let mut cur_ty = root_ty;
                if !self
                    .well_formed_templatized_types
                    .get(cur_ty.0 as usize)
                    .copied()
                    .unwrap_or(false)
                {
                    self.validator.expect_well_formed_templatized_type_cached(
                        compiler,
                        root_name,
                        &mut self.well_formed_templatized_types,
                    );
                }
                for i in (0..len).rev() {
                    let gp = spine[i];
                    let recv_flags = self.get_type_check_flags(compiler, cur_ty);
                    if (recv_flags & (TC_FLAG_IS_DICT | TC_FLAG_IS_UNION)) != 0
                        || (recv_flags & TC_FLAG_NOT_NULL_OR_UNDEF_OK) == 0
                    {
                        return false;
                    }
                    let Some(prop_ty) = gp.get_jstype(compiler) else {
                        return false;
                    };
                    let prop_flags = self.get_type_check_flags(compiler, prop_ty);
                    if (prop_flags & (TC_FLAG_IS_UNKNOWN | TC_FLAG_IS_ABSTRACT_NON_CTOR)) != 0 {
                        return false;
                    }
                    if !self
                        .well_formed_templatized_types
                        .get(prop_ty.0 as usize)
                        .copied()
                        .unwrap_or(false)
                    {
                        self.validator.expect_well_formed_templatized_type_cached(
                            compiler,
                            gp,
                            &mut self.well_formed_templatized_types,
                        );
                    }
                    if gp.get_jsdoc_info_ref(compiler).is_some() {
                        self.check_jsdoc_info_contains_object_with_bad_key(compiler, gp);
                    }
                    cur_ty = prop_ty;
                }
                true
            }
            declarations::ASSIGNMENT if (record & declarations::HAS_FUNCTION) != 0 => {
                if !typed_externs_restored
                    || !stmt.is_expr_result(t)
                    || !stmt.has_one_child(t)
                    || stmt.get_jstype(t).is_some()
                    || stmt.get_jsdoc_info_ref(t).is_some()
                {
                    return false;
                }
                let assign = stmt.get_first_child(t).unwrap();
                if !assign.is_assign(t) || !assign.has_two_children(t) {
                    return false;
                }
                let lhs = assign.get_first_child(t).unwrap();
                let rhs = assign.get_second_child(t).unwrap();
                if !lhs.is_get_prop(t)
                    || !declarations::is_plain_function_stub(t, rhs)
                    || rhs.is_async_function(t)
                    || rhs.is_generator_function(t)
                {
                    return false;
                }
                let fn_name = rhs.get_first_child(t).unwrap();
                if !fn_name.get_string_ref(t).is_empty() {
                    return false;
                }
                let param_list = fn_name.get_next(t).unwrap();
                if !param_list.children(t).all(|p| p.get_jstype(t).is_some()) {
                    return false;
                }
                let Some(fn_ty) = rhs.get_jstype(t) else {
                    return false;
                };
                {
                    let reg = t.get_compiler().get_type_registry();
                    if fn_ty.is_constructor(reg) || fn_ty.is_interface(reg) {
                        return false;
                    }
                }
                // Walk lhs GETPROP spine to root NAME; require all nodes already typed.
                let Some(lhs_obj_ty) = lhs.get_first_child(t).and_then(|o| o.get_jstype(t)) else {
                    return false;
                };
                let mut inner = Vec::new();
                let mut cur = lhs;
                while cur.is_get_prop(t) {
                    if cur.get_jstype(t).is_none() {
                        return false;
                    }
                    if cur != lhs {
                        inner.push(cur);
                    }
                    cur = cur.get_first_child(t).unwrap();
                }
                if !cur.is_name(t) || cur.has_children(t) {
                    return false;
                }
                let Some(root_ty) = cur.get_jstype(t) else {
                    return false;
                };
                let compiler = t.get_compiler();
                if !self.is_bundled_type_clean(compiler, root_ty)
                    || !self.is_bundled_type_clean(compiler, lhs_obj_ty)
                    || !self.has_bundled_types(t, cur, &inner)
                {
                    return false;
                }
                let compiler = t.get_compiler();
                if assign.get_jstype(compiler).is_none() {
                    assign.set_jstype(compiler, Some(fn_ty));
                }
                true
            }
            declarations::FUNCTION => {
                debug_assert!(declarations::is_plain_function_stub(t, stmt));
                if !typed_externs_restored
                    || stmt.is_async_function(t)
                    || stmt.is_generator_function(t)
                {
                    return false;
                }
                let fn_name = stmt.get_first_child(t).unwrap();
                if fn_name.get_string_ref(t).is_empty() {
                    return false;
                }
                let param_list = fn_name.get_next(t).unwrap();
                if !param_list.children(t).all(|p| p.get_jstype(t).is_some()) {
                    return false;
                }
                let Some(fn_ty) = stmt.get_jstype(t) else {
                    return false;
                };
                let can_resolve_fn_name = fn_name.get_jstype(t).is_some()
                    || declarations::is_plain_stub_no_scope(record)
                    || (NodeUtil::is_function_declaration(t, stmt) && {
                        let fn_name_str = fn_name.get_string_ref(t);
                        fn_name_str != "arguments"
                            && param_list
                                .children(t)
                                .all(|p| p.get_string_ref(t) != fn_name_str)
                    });
                if !can_resolve_fn_name {
                    return false;
                }
                let outer_scope = t.get_typed_scope();
                let name = fn_name.get_string(t);
                let compiler = t.get_compiler();
                let Some(var) = outer_scope.get_var(compiler, name) else {
                    return false;
                };
                let var_in_bundled = var.get_name_node(compiler).is_some_and(|nn| {
                    self.bundled_extern_state
                        .as_ref()
                        .unwrap()
                        .in_bundled_ranges(nn)
                });
                if !var_in_bundled || var.get_type(compiler) != Some(fn_ty) {
                    return false;
                }
                if !self.is_bundled_type_clean(compiler, fn_ty) {
                    return false;
                }
                if fn_name.get_jstype(compiler).is_none() {
                    fn_name.set_jstype(compiler, Some(fn_ty));
                }
                true
            }
            declarations::VARIABLE => {
                if !typed_externs_restored
                    || !matches!(stmt.get_token(t), Token::VAR | Token::LET | Token::CONST)
                    || !stmt.has_one_child(t)
                    || stmt.get_jstype(t).is_some()
                {
                    return false;
                }
                let name_node = stmt.get_first_child(t).unwrap();
                if !name_node.is_name(t) || name_node.has_children(t) {
                    return false;
                }
                let outer_scope = t.get_typed_scope();
                let name = name_node.get_string(t);
                let compiler = t.get_compiler();
                let Some(var) = outer_scope.get_var(compiler, name) else {
                    return false;
                };
                let var_in_bundled = var.get_name_node(compiler).is_some_and(|nn| {
                    self.bundled_extern_state
                        .as_ref()
                        .unwrap()
                        .in_bundled_ranges(nn)
                });
                let Some(var_ty) = var.get_type(compiler) else {
                    return false;
                };
                if !var_in_bundled {
                    return false;
                }
                if let Some(existing) = name_node.get_jstype(compiler) {
                    if existing != var_ty {
                        return false;
                    }
                } else {
                    name_node.set_jstype(compiler, Some(var_ty));
                }
                true
            }
            _ => false,
        }
    }

    /// Rust-only (performance divergence): `try_check_bundled_extern_stmt` for a statement that
    /// `DeclaredGlobalExternsOnWindow` appended to a bundled extern: `window.x;`, or `window.X = X;`
    /// for a class, an enum or a namespace.
    fn try_check_appended_extern_stmt(&mut self, t: &mut NodeTraversal<'_>, stmt: NodeId) -> bool {
        if !stmt.is_expr_result(t) || !stmt.has_one_child(t) {
            return false;
        }
        let expr = stmt.get_first_child(t).unwrap();
        if expr.is_get_prop(t) {
            return declarations::bare_property(t, stmt).is_some()
                && self.try_check_bundled_extern_stmt(t, stmt, declarations::PROPERTY);
        }
        if !expr.is_assign(t)
            || !expr.has_two_children(t)
            || stmt.get_jstype(t).is_some()
            || stmt.get_jsdoc_info_ref(t).is_some()
            || !self
                .bundled_extern_state
                .as_ref()
                .is_some_and(|state| state.extern_types.is_some() && state.in_bundled_ranges(stmt))
        {
            return false;
        }
        let target = expr.get_first_child(t).unwrap();
        let value = expr.get_second_child(t).unwrap();
        if !target.is_get_prop(t) || !value.is_name(t) || value.has_children(t) {
            return false;
        }
        let receiver = target.get_first_child(t).unwrap();
        if !receiver.is_name(t) || receiver.has_children(t) {
            return false;
        }
        let (Some(receiver_type), Some(target_type), Some(value_type)) = (
            receiver.get_jstype(t),
            target.get_jstype(t),
            value.get_jstype(t),
        ) else {
            return false;
        };
        let compiler = t.get_compiler();
        if target_type != value_type
            || !self.is_bundled_type_clean(compiler, receiver_type)
            || !self.is_bundled_type_clean(compiler, value_type)
            || !self.has_bundled_types(t, value, &[])
            || !self.has_bundled_types(t, receiver, &[])
        {
            return false;
        }
        let compiler = t.get_compiler();
        if expr.get_jstype(compiler).is_none() {
            expr.set_jstype(compiler, Some(value_type));
        }
        true
    }

    /// Rust-only (performance divergence): whether the nodes of a qualified name in the bundled
    /// externs have the types that the externs alone give them: the global name `root` that of its
    /// class or of its declaration there, and each of `inner`, the property accesses on it from the
    /// last to the first, that of the property. A program may give a name another type without a
    /// change of any type of the externs (`Blob.prototype = null`, or
    /// `/** @suppress {duplicate} */ var PointerEvent = MouseEvent`).
    fn has_bundled_types(
        &mut self,
        t: &mut NodeTraversal<'_>,
        root: NodeId,
        inner: &[NodeId],
    ) -> bool {
        use closure_jstype::js_type_class::JSTypeClass;
        let Some(root_type) = root.get_jstype(t) else {
            return false;
        };
        let state = self.bundled_extern_state.as_ref().unwrap();
        // The type of `prototype` when it is all of `inner`.
        let prototype = match *inner {
            [] => Some(None),
            [n] if n.get_string_ref(t) == "prototype" => n.get_jstype(t).map(Some),
            _ => None,
        };
        let mut known_root = false;
        if let Some((name, known_type, known_prototype)) = &state.last_bundled_name
            && *known_type == root_type
            && name == root.get_string_ref(t)
        {
            if prototype.is_some_and(|p| p.is_none() || p == *known_prototype) {
                return true;
            }
            known_root = true;
        }
        if !known_root {
            let (reg, _) = t.get_compiler().get_type_registry_and_ast();
            let is_class = root_type.get_type_class(reg) == JSTypeClass::FUNCTION
                && root_type
                    .get_reference_name(reg)
                    .is_some_and(|name| name == *root.get_string_ref(t));
            if !is_class {
                let scope = t.get_typed_scope();
                let name = root.get_string(t);
                let compiler = t.get_compiler();
                let Some(var) = scope.get_var(compiler, name) else {
                    return false;
                };
                if var.is_type_inferred(compiler)
                    || var.get_type(compiler) != Some(root_type)
                    || !var
                        .get_name_node(compiler)
                        .is_some_and(|name| state.in_bundled_ranges(name))
                {
                    return false;
                }
            }
        }
        let mut receiver = root_type;
        for &n in inner.iter().rev() {
            let Some(n_type) = n.get_jstype(t) else {
                return false;
            };
            let name = n.get_string_ref(t).clone();
            let (reg, ast) = t.get_compiler().get_type_registry_and_ast();
            let property_type = match receiver.get_type_class(reg) {
                JSTypeClass::FUNCTION if name == "prototype" => receiver
                    .has_instance_type(reg)
                    .then(|| receiver.get_prototype(reg, ast)),
                JSTypeClass::FUNCTION
                | JSTypeClass::INSTANCE_OBJECT
                | JSTypeClass::PROTOTYPE_OBJECT => {
                    Some(receiver.get_property_type(reg, ast, PropertyKey::String(name)))
                }
                _ => None,
            };
            if property_type != Some(n_type) {
                return false;
            }
            receiver = n_type;
        }
        if let Some(prototype) = prototype {
            let name = root.get_string_ref(t).clone();
            self.bundled_extern_state
                .as_mut()
                .unwrap()
                .last_bundled_name = Some((name, root_type, prototype));
        }
        true
    }

    /// Rust-only (performance divergence): whether `ty` is a type of the bundled externs.
    fn is_bundled_type(&self, ty: TypeId) -> bool {
        self.bundled_extern_state
            .as_ref()
            .and_then(|state| state.extern_types.as_ref())
            .is_some_and(|types| types.contains(ty))
    }

    /// Rust-only (performance divergence): whether `ty` is a type of the bundled externs and
    /// neither it, its prototype and instances nor its supertypes got properties from the program
    /// (`BundledExternCheckState::extern_types`: nothing else changed).
    fn is_bundled_type_clean(&mut self, compiler: &mut AbstractCompiler, ty: TypeId) -> bool {
        let Some(state) = self.bundled_extern_state.as_mut() else {
            return false;
        };
        if state.extern_types.is_none() {
            return false;
        }
        let idx = ty.0 as usize;
        if let Some(&cached) = state.clean_bundled_types.get(idx)
            && cached != 0
        {
            // 1 = clean, 2 = dirty, 3 = in-progress cycle (treat conservatively as dirty so
            // cycle checks always run).
            return cached == 1;
        }
        if idx >= state.clean_bundled_types.len() {
            state.clean_bundled_types.resize(idx + 1, 0);
        }
        state.clean_bundled_types[idx] = 3;

        let clean = self.compute_bundled_type_clean(compiler, ty);
        let state = self.bundled_extern_state.as_mut().unwrap();
        if idx >= state.clean_bundled_types.len() {
            state.clean_bundled_types.resize(idx + 1, 0);
        }
        state.clean_bundled_types[idx] = if clean { 1 } else { 2 };
        clean
    }

    /// Rust-only (performance divergence): whether `function_type` is the constructor or interface
    /// of a function of an unchanged bundled extern and as clean as the types of the function
    /// statements that `try_check_bundled_extern_stmt` skips. Java checks its supertypes and all
    /// interface properties again, which never finds anything in the types of the bundle.
    fn is_known_good_nominal_type(
        &mut self,
        compiler: &mut AbstractCompiler,
        n: NodeId,
        function_type: TypeId,
    ) -> bool {
        self.bundled_extern_state
            .as_ref()
            .is_some_and(|state| state.in_bundled_ranges(n))
            && {
                let reg = compiler.get_type_registry();
                function_type.is_constructor(reg) || function_type.is_interface(reg)
            }
            && self.is_bundled_type_clean(compiler, function_type)
    }

    fn compute_bundled_type_clean(&mut self, compiler: &mut AbstractCompiler, ty: TypeId) -> bool {
        use closure_jstype::js_type_class::JSTypeClass;
        let state = self.bundled_extern_state.as_ref().unwrap();
        let extern_types = state.extern_types.as_ref().unwrap();
        let (reg, ast) = compiler.get_type_registry_and_ast();
        if !extern_types.unchanged(ty) {
            return false;
        }
        let mut related = Vec::new();
        match ty.get_type_class(reg) {
            JSTypeClass::FUNCTION => {
                if ty.has_instance_type(reg) {
                    let prototype = ty.get_prototype(reg, ast);
                    if !extern_types.unchanged(prototype)
                        || !ty
                            .get_instance_type(reg)
                            .is_none_or(|instance| extern_types.unchanged(instance))
                    {
                        return false;
                    }
                }
                let interfaces = if ty.is_constructor(reg) {
                    if let Some(sup) = ty.get_super_class_constructor(reg, ast)
                        && sup != ty
                    {
                        related.push(sup);
                    }
                    ty.get_own_implemented_interfaces(reg)
                } else if ty.is_interface(reg) {
                    ty.get_extended_interfaces(reg)
                } else {
                    Vec::new()
                };
                for interface in interfaces {
                    match interface.get_raw_type(reg).get_constructor(reg) {
                        Some(ctor) if ctor.is_interface(reg) => related.push(ctor),
                        _ => return false,
                    }
                }
            }
            JSTypeClass::INSTANCE_OBJECT | JSTypeClass::PROTOTYPE_OBJECT => {
                let owner = if ty.is_function_prototype_type(reg) {
                    ty.get_owner_function(reg)
                } else {
                    ty.get_constructor(reg)
                };
                if owner.is_some() {
                    related.extend(owner);
                } else {
                    let prototype = ty.get_implicit_prototype(reg, ast);
                    related.extend(prototype.filter(|&prototype| prototype != ty));
                }
            }
            JSTypeClass::ENUM => {}
            _ => return false,
        }
        related
            .into_iter()
            .all(|related| self.is_bundled_type_clean(compiler, related))
    }

    /// Rust-only: Java's `type instanceof FunctionType` (FunctionType and its subclasses
    /// NoObjectType, NoType and NoResolvedType; a @typedef'd name's var has the NoType).
    fn is_function_type_instance(compiler: &mut AbstractCompiler, type_: TypeId) -> bool {
        let reg = compiler.get_type_registry();
        matches!(
            type_.get_type_class(reg),
            closure_jstype::js_type_class::JSTypeClass::FUNCTION
                | closure_jstype::js_type_class::JSTypeClass::NO_OBJECT
                | closure_jstype::js_type_class::JSTypeClass::NO
                | closure_jstype::js_type_class::JSTypeClass::NO_RESOLVED
        )
    }

    /// This is the meat of the type checking. It is basically one big switch, with each case
    /// representing one type of parse tree node. The individual cases are usually pretty
    /// straightforward.
    // port: TypeCheck#visit
    fn visit_impl(&mut self, t: &mut NodeTraversal<'_>, n: NodeId, parent: Option<NodeId>) {
        let ctx = TypeCheckCtx {
            scope: t.get_typed_scope(),
            enclosing_function: t.get_enclosing_function(),
            in_global_scope: t.in_global_scope(),
        };
        self.visit_with_ctx(t.get_compiler(), ctx, n, parent);
    }

    fn visit_with_ctx(
        &mut self,
        compiler: &mut AbstractCompiler,
        ctx: TypeCheckCtx,
        n: NodeId,
        parent: Option<NodeId>,
    ) {
        let token = n.get_token(compiler);
        let existing_ty = n.get_jstype(compiler);

        let child_type: TypeId;
        let left_type: TypeId;
        let right_type: TypeId;
        let left: NodeId;
        let right: NodeId;
        // To be explicitly set to false if the node is not typeable.
        let mut typeable = true;

        // Rust-only (performance divergence): inline the dense `well_formed_templatized_types`
        // hit check and retain `existing_ty` so already-typed leaf tokens skip redundant
        // `ensure_typed*` / `get_typed_scope` / `get_jstype` lookups.
        if let Some(ty) = existing_ty
            && !self
                .well_formed_templatized_types
                .get(ty.0 as usize)
                .copied()
                .unwrap_or(false)
        {
            self.validator.expect_well_formed_templatized_type_cached(
                compiler,
                n,
                &mut self.well_formed_templatized_types,
            );
        }

        match token {
            Token::CAST => {
                let expr = n.get_first_child(compiler).unwrap();
                let expr_type = self.get_js_type(compiler, expr);
                let cast_type = self.get_js_type(compiler, n);

                // TODO(johnlenz): determine if we can limit object literals in some
                // way.
                if !expr.is_object_lit(compiler) {
                    self.validator
                        .expect_can_cast(compiler, n, cast_type, expr_type);
                }
                self.ensure_typed_with_type(compiler, n, Some(cast_type));

                expr.set_jstype_before_cast(compiler, Some(expr_type));
                let restricted = {
                    let (reg, ast) = compiler.get_type_registry_and_ast();
                    let restricted = cast_type.restrict_by_not_null_or_undefined(reg, ast);
                    restricted.is_subtype_of(reg, ast, expr_type)
                };
                if restricted || expr.is_object_lit(compiler) {
                    expr.set_jstype(compiler, Some(cast_type));
                }
            }
            Token::NAME => typeable = self.visit_name(compiler, ctx, n, parent, existing_ty),
            Token::COMMA => {
                if existing_ty.is_none() {
                    let last = n.get_last_child(compiler).unwrap();
                    let ty = self.get_js_type(compiler, last);
                    self.ensure_typed_with_type(compiler, n, Some(ty));
                }
            }
            Token::THIS => {
                if existing_ty.is_none() {
                    let ty = ctx.scope.get_type_of_this(compiler);
                    self.ensure_typed_with_type(compiler, n, ty);
                }
            }
            Token::NULL => {
                if existing_ty.is_none() {
                    self.ensure_typed_native(compiler, n, NULL_TYPE);
                }
            }
            Token::NUMBER => {
                if existing_ty.is_none() {
                    self.ensure_typed_native(compiler, n, NUMBER_TYPE);
                }
            }
            Token::BIGINT => {
                if existing_ty.is_none() {
                    self.ensure_typed_native(compiler, n, BIGINT_TYPE);
                }
            }
            Token::GETTER_DEF | Token::SETTER_DEF => {
                // Object literal keys are handled with OBJECTLIT
            }
            Token::ARRAYLIT => {
                if existing_ty.is_none() {
                    self.ensure_typed_native(compiler, n, ARRAY_TYPE);
                }
            }
            Token::REGEXP => {
                if existing_ty.is_none() {
                    self.ensure_typed_native(compiler, n, REGEXP_TYPE);
                }
            }
            Token::GETPROP => {
                self.visit_get_prop(compiler, ctx, n, existing_ty);
                let parent = parent.unwrap();
                typeable =
                    !(parent.is_assign(compiler) && parent.get_first_child(compiler) == Some(n));
            }
            Token::OPTCHAIN_GETPROP => self.visit_opt_chain_get_prop(compiler, n),
            Token::OPTCHAIN_GETELEM => self.visit_opt_chain_get_elem(compiler, n),
            Token::GETELEM => {
                self.visit_get_elem(compiler, n);
                // The type of GETELEM is always unknown, so no point counting that.
                // If that unknown leaks elsewhere (say by an assignment to another
                // variable), then it will be counted.
                typeable = false;
            }
            Token::VAR | Token::LET | Token::CONST => {
                self.visit_var(compiler, ctx, n);
                typeable = false;
            }
            Token::NEW => self.visit_new(compiler, n),
            Token::OPTCHAIN_CALL => {
                // We reuse the `visitCall` functionality for OptChain call nodes because we don't
                // report an error for regular calls when the callee is null or undefined. However,
                // we make sure `typeable` isn't explicitly unset as OptChain nodes are always typed
                // during inference.
                self.visit_call(compiler, ctx, n)
            }
            Token::CALL => {
                self.visit_call(compiler, ctx, n);
                typeable = !parent.unwrap().is_expr_result(compiler);
            }
            Token::RETURN => {
                self.visit_return(compiler, ctx, n);
                typeable = false;
            }
            Token::YIELD => self.visit_yield(compiler, ctx, n),
            Token::DEC | Token::INC => {
                left = n.get_first_child(compiler).unwrap();
                self.check_prop_creation(compiler, left);
                let n_type = self.get_js_type(compiler, n);
                let is_number = self.cached_number_type == Some(n_type) || {
                    let (reg, ast) = compiler.get_type_registry_and_ast();
                    n_type.is_number(reg, ast)
                };
                let left_js_type = self.get_js_type(compiler, left);
                if is_number {
                    if self.cached_number_type != Some(left_js_type)
                        && !self.is_cached_unknown(left_js_type)
                    {
                        self.validator.expect_number(
                            compiler,
                            left,
                            left_js_type,
                            "increment/decrement",
                        );
                    }
                    self.ensure_typed_native(compiler, n, NUMBER_TYPE);
                } else {
                    self.validator.expect_big_int_or_number(
                        compiler,
                        left,
                        left_js_type,
                        "increment/decrement",
                    );
                }
            }
            Token::VOID => {
                if existing_ty.is_none() {
                    self.ensure_typed_native(compiler, n, VOID_TYPE);
                }
            }
            Token::STRINGLIT | Token::TYPEOF | Token::TEMPLATELIT | Token::TEMPLATELIT_STRING => {
                if existing_ty.is_none() {
                    self.ensure_typed_native(compiler, n, STRING_TYPE);
                }
            }
            Token::TAGGED_TEMPLATELIT => {
                self.visit_tagged_template_lit(compiler, n);
                self.ensure_typed(compiler, n);
            }
            Token::BITNOT => self.visit_bitwise_not(compiler, n),
            Token::POS => self.visit_unary_plus(compiler, n),
            Token::NEG => self.visit_unary_minus(compiler, n),
            Token::EQ | Token::NE | Token::SHEQ | Token::SHNE => {
                left = n.get_first_child(compiler).unwrap();
                right = n.get_last_child(compiler).unwrap();

                if left.is_type_of(compiler) {
                    if right.is_string_lit(compiler) {
                        // Display: Java's UTF-8 error stream text (an unpaired surrogate is '?').
                        let s = right.get_string(compiler).to_string();
                        self.check_typeof_string(compiler, right, &s);
                    }
                } else if right.is_type_of(compiler) && left.is_string_lit(compiler) {
                    // Display: Java's UTF-8 error stream text (an unpaired surrogate is '?').
                    let s = left.get_string(compiler).to_string();
                    self.check_typeof_string(compiler, left, &s);
                }

                left_type = self.get_js_type(compiler, left);
                right_type = self.get_js_type(compiler, right);

                // We do not want to warn about explicit comparisons to VOID. People
                // often do this if they think their type annotations screwed up.
                //
                // We do want to warn about cases where people compare things like
                // (Array|null) == (Function|null)
                // because it probably means they screwed up.
                //
                // This heuristic here is not perfect, but should catch cases we
                // care about without too many false negatives.
                // Rust-only (performance divergence): comparing two identical non-unit primitive
                // types (`number`, `string`, `boolean`) or comparing with an unknown type always
                // yields `Tri::UNKNOWN` for both `==`/`!=` and `===`/`!==`.
                let eq_indeterminate = self.is_cached_unknown(left_type)
                    || self.is_cached_unknown(right_type)
                    || (left_type == right_type
                        && (self.cached_number_type == Some(left_type)
                            || self.cached_string_type == Some(left_type)
                            || self.cached_boolean_type == Some(left_type)));
                if !eq_indeterminate {
                    let (reg, ast) = compiler.get_type_registry_and_ast();
                    // Do not warn if either operand is already an empty type (e.g., None in
                    // unreachable code); restricting null/undefined below also produces NO_TYPE,
                    // which would otherwise be indistinguishable from null == null.
                    if !left_type.is_empty_type(reg) && !right_type.is_empty_type(reg) {
                        let left_type_restricted =
                            left_type.restrict_by_not_null_or_undefined(reg, ast);
                        let right_type_restricted =
                            right_type.restrict_by_not_null_or_undefined(reg, ast);

                        let mut result = Tri::UNKNOWN;
                        if n.is_eq(ast) || n.is_ne(ast) {
                            result = left_type_restricted
                                .test_for_equality(reg, ast, right_type_restricted)
                                .expect("NullPointerException");
                            if n.is_ne(ast) {
                                result = result.not();
                            }
                        } else {
                            // SHEQ or SHNE
                            if !left_type_restricted.can_test_for_shallow_equality_with(
                                reg,
                                ast,
                                right_type_restricted,
                            ) {
                                result = if n.is_sheq(ast) {
                                    Tri::FALSE
                                } else {
                                    Tri::TRUE
                                };
                            }
                        }

                        if result != Tri::UNKNOWN {
                            let left_string = Self::type_to_string(compiler, left_type);
                            let right_string = Self::type_to_string(compiler, right_type);
                            let result_string = result.to_string();
                            Self::report(
                                compiler,
                                n,
                                &DETERMINISTIC_TEST,
                                &[&left_string, &right_string, &result_string],
                            );
                        }
                    }
                }
                if existing_ty.is_none() {
                    self.ensure_typed_native(compiler, n, BOOLEAN_TYPE);
                }
            }
            Token::LT | Token::LE | Token::GT | Token::GE => {
                let left_side = n.get_first_child(compiler).unwrap();
                let right_side = n.get_last_child(compiler).unwrap();
                left_type = self.get_js_type(compiler, left_side);
                right_type = self.get_js_type(compiler, right_side);
                // Rust-only (performance divergence): `number` and `unknown` are always valid
                // operands for relational comparisons with no diagnostics.
                let left_num_or_unk =
                    self.cached_number_type == Some(left_type) || self.is_cached_unknown(left_type);
                let right_num_or_unk = self.cached_number_type == Some(right_type)
                    || self.is_cached_unknown(right_type);
                if !(left_num_or_unk && right_num_or_unk) {
                    let (right_unknown, left_unknown, right_numeric, left_numeric) = {
                        let (reg, ast) = compiler.get_type_registry_and_ast();
                        (
                            right_type.is_unknown_type(reg, ast),
                            left_type.is_unknown_type(reg, ast),
                            right_type.is_big_int_or_number(reg, ast),
                            left_type.is_big_int_or_number(reg, ast),
                        )
                    };
                    if right_unknown {
                        // validate comparable left
                        self.validator.expect_unknown_or_comparable(
                            compiler,
                            left_side,
                            left_type,
                            "left side of comparison",
                        );
                    } else if left_unknown {
                        // validate comparable right
                        self.validator.expect_unknown_or_comparable(
                            compiler,
                            right_side,
                            right_type,
                            "right side of comparison",
                        );
                    } else if right_numeric {
                        // validate left operand for numeric comparison
                        self.validator.expect_big_int_or_number(
                            compiler,
                            left_side,
                            left_type,
                            "left side of numeric comparison",
                        );
                    } else if left_numeric {
                        // validate right operand for numeric comparison
                        self.validator.expect_big_int_or_number(
                            compiler,
                            right_side,
                            right_type,
                            "right side of numeric comparison",
                        );
                    } else {
                        let error_msg = "expected matching types in comparison";
                        self.validator.expect_matching_types_strict(
                            compiler, n, left_type, right_type, error_msg,
                        );
                        let both_number_context = {
                            let (reg, ast) = compiler.get_type_registry_and_ast();
                            left_type.matches_number_context(reg, ast)
                                && right_type.matches_number_context(reg, ast)
                        };
                        if !both_number_context {
                            // Whether the comparison is numeric will be determined at runtime
                            // each time the expression is evaluated. Regardless, both operands
                            // should match a string context.
                            let mut message = "left side of comparison";
                            self.validator
                                .expect_string(compiler, left_side, left_type, message);
                            let string_type = self.get_native_type(compiler, STRING_TYPE);
                            self.validator.expect_not_null_or_undefined_in_scope(
                                compiler,
                                ctx.in_global_scope,
                                left_side,
                                left_type,
                                message,
                                string_type,
                            );
                            message = "right side of comparison";
                            self.validator
                                .expect_string(compiler, right_side, right_type, message);
                            let string_type = self.get_native_type(compiler, STRING_TYPE);
                            self.validator.expect_not_null_or_undefined_in_scope(
                                compiler,
                                ctx.in_global_scope,
                                right_side,
                                right_type,
                                message,
                                string_type,
                            );
                        }
                    }
                }
                self.ensure_typed_native(compiler, n, BOOLEAN_TYPE);
            }
            Token::IN => {
                left = n.get_first_child(compiler).unwrap();
                right = n.get_last_child(compiler).unwrap();
                right_type = self.get_js_type(compiler, right);
                // In a private brand check (`#x in obj`), the LHS is a private identifier rather
                // than a string/symbol expression, and checking it on a `@struct` class is safe
                // because `RenameProperties` renames `#x` together with the class's `#x`
                // declaration.
                let is_private_brand_check = left.is_private_identifier(compiler);
                if !is_private_brand_check {
                    let left_js_type = self.get_js_type(compiler, left);
                    self.validator.expect_string_or_symbol(
                        compiler,
                        left,
                        left_js_type,
                        "left side of 'in'",
                    );
                }
                self.validator
                    .expect_object(compiler, n, right_type, "'in' requires an object");
                if !is_private_brand_check && {
                    let (reg, ast) = compiler.get_type_registry_and_ast();
                    right_type.is_struct(reg, ast)
                } {
                    Self::report(compiler, right, &IN_USED_WITH_STRUCT, &[]);
                }
                self.ensure_typed_native(compiler, n, BOOLEAN_TYPE);
            }
            Token::INSTANCEOF => {
                left = n.get_first_child(compiler).unwrap();
                right = n.get_last_child(compiler).unwrap();
                let right_js_type = self.get_js_type(compiler, right);
                right_type = {
                    let (reg, ast) = compiler.get_type_registry_and_ast();
                    right_js_type.restrict_by_not_null_or_undefined(reg, ast)
                };
                let left_js_type = self.get_js_type(compiler, left);
                self.validator.expect_any_object(
                    compiler,
                    left,
                    left_js_type,
                    "deterministic instanceof yields false",
                );
                self.validator.expect_actual_object(
                    compiler,
                    right,
                    right_type,
                    "instanceof requires an object",
                );
                self.ensure_typed_native(compiler, n, BOOLEAN_TYPE);
            }
            Token::ASSIGN | Token::ASSIGN_OR | Token::ASSIGN_AND | Token::ASSIGN_COALESCE => {
                self.visit_assign(compiler, ctx, n);
                typeable = false;
            }
            Token::ASSIGN_LSH
            | Token::ASSIGN_RSH
            | Token::ASSIGN_URSH
            | Token::ASSIGN_DIV
            | Token::ASSIGN_MOD
            | Token::ASSIGN_BITOR
            | Token::ASSIGN_BITXOR
            | Token::ASSIGN_BITAND
            | Token::ASSIGN_SUB
            | Token::ASSIGN_ADD
            | Token::ASSIGN_MUL
            | Token::ASSIGN_EXPONENT => {
                let first = n.get_first_child(compiler).unwrap();
                self.check_prop_creation(compiler, first);
                let op = n.get_token(compiler);
                self.visit_binary_operator(compiler, op, n);
            }
            Token::LSH
            | Token::RSH
            | Token::URSH
            | Token::DIV
            | Token::MOD
            | Token::BITOR
            | Token::BITXOR
            | Token::BITAND
            | Token::SUB
            | Token::ADD
            | Token::MUL
            | Token::EXPONENT => {
                let op = n.get_token(compiler);
                self.visit_binary_operator(compiler, op, n);
            }
            Token::TRUE | Token::FALSE | Token::NOT | Token::DELPROP => {
                if existing_ty.is_none() {
                    self.ensure_typed_native(compiler, n, BOOLEAN_TYPE);
                }
            }
            Token::CASE => {
                let switch_condition = parent.unwrap().get_previous(compiler).unwrap();
                let switch_condition_type = self.get_js_type(compiler, switch_condition);
                let first = n.get_first_child(compiler).unwrap();
                let case_type = self.get_js_type(compiler, first);
                self.validator.expect_switch_matches_case(
                    compiler,
                    n,
                    switch_condition_type,
                    case_type,
                );
                typeable = false;
            }
            Token::WITH => {
                let child = n.get_first_child(compiler).unwrap();
                child_type = self.get_js_type(compiler, child);
                self.validator.expect_object(
                    compiler,
                    child,
                    child_type,
                    "with requires an object",
                );
                typeable = false;
            }
            Token::FUNCTION => self.visit_function(compiler, n),
            Token::CLASS => self.visit_class(compiler, n),
            Token::MODULE_BODY => self.visit_module_body(compiler, n),
            // These nodes have no interesting type behavior.
            // These nodes require data flow analysis.
            Token::PARAM_LIST
            | Token::STRING_KEY
            | Token::MEMBER_FUNCTION_DEF
            | Token::COMPUTED_PROP
            | Token::MEMBER_FIELD_DEF
            | Token::COMPUTED_FIELD_DEF
            | Token::LABEL
            | Token::LABEL_NAME
            | Token::SWITCH
            | Token::SWITCH_BODY
            | Token::BREAK
            | Token::CATCH
            | Token::TRY
            | Token::SCRIPT
            | Token::EXPORT
            | Token::EXPORT_SPEC
            | Token::EXPORT_SPECS
            | Token::IMPORT
            | Token::IMPORT_SPEC
            | Token::IMPORT_SPECS
            | Token::IMPORT_STAR
            | Token::EXPR_RESULT
            | Token::BLOCK
            | Token::ROOT
            | Token::EMPTY
            | Token::DEFAULT_CASE
            | Token::CONTINUE
            | Token::DEBUGGER
            | Token::THROW
            | Token::DO
            | Token::IF
            | Token::WHILE
            | Token::FOR
            | Token::TEMPLATELIT_SUB
            | Token::ITER_REST
            | Token::OBJECT_REST
            | Token::DESTRUCTURING_LHS => typeable = false,
            Token::DYNAMIC_IMPORT => self.visit_dynamic_import(compiler, ctx, n),
            Token::ARRAY_PATTERN => {
                self.ensure_typed(compiler, n);
                let ty = self.get_js_type(compiler, n);
                self.validator.expect_autoboxes_to_iterable(
                    compiler,
                    n,
                    ty,
                    "array pattern destructuring requires an Iterable",
                );
            }
            Token::OBJECT_PATTERN => self.visit_object_pattern(compiler, n),
            Token::DEFAULT_VALUE => {
                let first = n.get_first_child(compiler).unwrap();
                let second = n.get_second_child(compiler).unwrap();
                let second_type = self.get_js_type(compiler, second);
                self.check_can_assign_to_with_scope(
                    compiler,
                    ctx,
                    n,
                    first,
                    second_type,
                    /* info= */ None,
                    "default value has wrong type",
                );

                // Every other usage of a destructuring pattern is checked while visiting the
                // pattern, but default values are different because they are a conditional
                // assignment and the pattern is not given the default value's type
                let lhs = n.get_first_child(compiler).unwrap();
                let rhs = n.get_second_child(compiler).unwrap();
                if lhs.is_array_pattern(compiler) {
                    let rhs_type = self.get_js_type(compiler, rhs);
                    self.validator.expect_autoboxes_to_iterable(
                        compiler,
                        rhs,
                        rhs_type,
                        "array pattern destructuring requires an Iterable",
                    );
                } else if lhs.is_object_pattern(compiler) {
                    // Verify that the value is not null/undefined, since those can't be
                    // destructured.
                    let rhs_type = self.get_js_type(compiler, rhs);
                    self.validator.expect_object(
                        compiler,
                        rhs,
                        rhs_type,
                        "cannot destructure a 'null' or 'undefined' default value",
                    );
                }

                typeable = false;
            }
            Token::CLASS_MEMBERS => {
                let parent = parent.unwrap();
                let parent_fn_type = {
                    let parent_type = parent.get_jstype(compiler).expect("NullPointerException");
                    parent_type
                        .to_maybe_function_type(compiler.get_type_registry())
                        .expect("NullPointerException")
                };
                let typ =
                    FunctionType::get_instance_type(parent_fn_type, compiler.get_type_registry())
                        .expect("NullPointerException");
                let mut child = n.get_first_child(compiler);
                while let Some(c) = child {
                    let owner = n.get_parent(compiler).unwrap();
                    self.visit_object_or_class_literal_key(compiler, c, owner, typ);
                    if c.is_setter_def(compiler) || c.is_getter_def(compiler) {
                        self.check_getter_or_setter_type(compiler, c, parent_fn_type);
                    }
                    child = c.get_next(compiler);
                }
                typeable = false;
            }
            Token::FOR_IN => {
                let obj = n.get_second_child(compiler).unwrap();
                let obj_type = self.get_js_type(compiler, obj);
                let is_struct = {
                    let (reg, ast) = compiler.get_type_registry_and_ast();
                    obj_type.is_struct(reg, ast)
                };
                if is_struct {
                    Self::report(compiler, obj, &IN_USED_WITH_STRUCT, &[]);
                }
                typeable = false;
            }
            Token::FOR_OF | Token::FOR_AWAIT_OF => {
                let second = n.get_second_child(compiler).unwrap();
                self.ensure_typed(compiler, second);
                typeable = false;
                // These nodes are typed during the type inference.
            }
            Token::SUPER
            | Token::NEW_TARGET
            | Token::IMPORT_META
            | Token::AWAIT
            | Token::AND
            | Token::HOOK
            | Token::OR
            | Token::COALESCE => self.ensure_typed(compiler, n),
            Token::OBJECTLIT => {
                // If this is an enum, then give that type to the objectlit as well.
                let parent_type = parent.unwrap().get_jstype(compiler);
                // Rust-only: Java's `instanceof EnumType` (the exact class, not a proxy to one).
                if parent_type.is_some_and(|pt| {
                    pt.to_maybe_enum_type(compiler.get_type_registry()) == Some(pt)
                }) {
                    self.ensure_typed_with_type(compiler, n, parent_type);
                } else {
                    self.ensure_typed(compiler, n);
                }
                let typ = self.get_js_type(compiler, n);
                let mut key = n.get_first_child(compiler);
                while let Some(k) = key {
                    self.visit_object_or_class_literal_key(compiler, k, n, typ);
                    key = k.get_next(compiler);
                }
            }
            Token::ITER_SPREAD | Token::OBJECT_SPREAD => {
                self.check_spread(compiler, n);
                typeable = false;
            }
            _ => {
                let token = n.get_token(compiler).to_string();
                Self::report(compiler, n, &UNEXPECTED_TOKEN, &[&token]);
                self.ensure_typed(compiler, n);
            }
        }

        // Visit the body of blockless arrow functions and loop initializers of for-of loops.
        // We do the for-of check here, instead of when visiting FOR_OF, in order to get the
        // correct TypedScope.
        let n_parent = parent.unwrap_or_else(|| n.get_parent(compiler).unwrap());
        match n_parent.get_token(compiler) {
            Token::FUNCTION
                if n_parent.is_arrow_function(compiler)
                    && !n.is_block(compiler)
                    && n_parent.get_last_child(compiler) == Some(n) =>
            {
                self.visit_implicit_return_expression(compiler, ctx, n);
            }
            Token::FOR_OF | Token::FOR_AWAIT_OF
                if n_parent.get_first_child(compiler) == Some(n) =>
            {
                self.check_for_of_types(compiler, ctx, n_parent);
            }
            _ => {}
        }

        // Don't count externs since the user's code may not even use that part.
        typeable = typeable && !self.in_externs;

        // Record typing logs and metrics.
        if typeable {
            if self.debug_logging_enabled {
                self.debug_type_logger
                    .as_mut()
                    .unwrap()
                    .maybe_log_type_of_node(compiler, n);
            }
            let ty = existing_ty.or_else(|| n.get_jstype(compiler));
            self.do_percent_typed_accounting_with_type(compiler, n, ty);
        }

        if compiler
            .ast
            .node_has_any_prop(n, 1 << closure_rhino::node::Prop::JSDOC_INFO as u8)
        {
            self.check_jsdoc_info_contains_object_with_bad_key(compiler, n);
        }

        // If this is the node which started logging types, stop logging.
        if self.debug_logging_enabled {
            self.debug_type_logger
                .as_mut()
                .unwrap()
                .stop_logging_if_this_is_where_we_started(n);
        }
    }

    // port: TypeCheck#visitUnaryPlus
    fn visit_unary_plus(&mut self, compiler: &mut AbstractCompiler, n: NodeId) {
        let n_type = self.get_js_type(compiler, n);
        if n_type.is_no_type(compiler.get_type_registry()) {
            let op = NodeUtil::op_to_str(n.get_token(compiler)).unwrap_or("null");
            let first = n.get_first_child(compiler).unwrap();
            let child_type = self.get_js_type(compiler, first);
            let child_string = Self::type_to_string(compiler, child_type);
            Self::report(compiler, n, &UNARY_OPERATION, &[op, &child_string]);
        } else {
            self.ensure_typed_native(compiler, n, NUMBER_TYPE);
        }
    }

    // port: TypeCheck#visitUnaryMinus
    fn visit_unary_minus(&mut self, compiler: &mut AbstractCompiler, n: NodeId) {
        let operator_type = self.get_js_type(compiler, n);
        let first = n.get_first_child(compiler).unwrap();
        let child_type = self.get_js_type(compiler, first);
        let is_number = self.cached_number_type == Some(operator_type) || {
            let (reg, ast) = compiler.get_type_registry_and_ast();
            operator_type.is_number(reg, ast)
        };
        if is_number {
            // This condition is meant to catch any old cases (where bigint isn't involved)
            if self.cached_number_type != Some(child_type) && !self.is_cached_unknown(child_type) {
                self.validator
                    .expect_number(compiler, n, child_type, "sign operator");
            }
            self.ensure_typed_native(compiler, n, NUMBER_TYPE);
        } else {
            self.validator.expect_big_int_or_number(
                compiler,
                n,
                child_type,
                "unary minus operator",
            );
        }
    }

    // port: TypeCheck#visitBitwiseNOT
    fn visit_bitwise_not(&mut self, compiler: &mut AbstractCompiler, n: NodeId) {
        let operator_type = self.get_js_type(compiler, n);
        let first = n.get_first_child(compiler).unwrap();
        let child_type = self.get_js_type(compiler, first);
        let is_number = {
            let (reg, ast) = compiler.get_type_registry_and_ast();
            operator_type.is_number(reg, ast)
        };
        if is_number {
            // This condition is meant to catch any old cases (where bigint isn't involved)
            let matches_number_context = {
                let (reg, ast) = compiler.get_type_registry_and_ast();
                child_type.matches_number_context(reg, ast)
            };
            if !matches_number_context {
                let op = NodeUtil::op_to_str(n.get_token(compiler)).unwrap_or("null");
                let child_string = Self::type_to_string(compiler, child_type);
                Self::report(compiler, n, &BIT_OPERATION, &[op, &child_string]);
            } else {
                self.validator
                    .expect_number_strict(compiler, n, child_type, "bitwise NOT");
            }
            self.ensure_typed_native(compiler, n, NUMBER_TYPE);
        } else {
            self.validator
                .expect_big_int_or_number(compiler, n, child_type, "bitwise NOT");
        }
    }

    // port: TypeCheck#checkSpread
    fn check_spread(&mut self, compiler: &mut AbstractCompiler, spread_node: NodeId) {
        let target = spread_node.get_only_child(compiler);
        self.ensure_typed(compiler, target);
        let target_type = self.get_js_type(compiler, target);

        let spread_parent = spread_node.get_parent(compiler).unwrap();
        match spread_parent.get_token(compiler) {
            Token::OBJECTLIT => {
                // Case: `var x = {A: a, B: b, ...obj}`.
                // Nothing to check about object spread.
            }
            Token::ARRAYLIT | Token::CALL | Token::OPTCHAIN_CALL | Token::NEW => {
                // Case: `var x = [a, b, ...itr]`
                // Case: `var x = fn(a, b, ...itr)`
                // Case: `var x = fn?.(a, b, ...itr)`
                self.validator.expect_autoboxes_to_iterable(
                    compiler,
                    target,
                    target_type,
                    "Spread operator only applies to Iterable types",
                );
            }
            _ => panic!(
                "Unexpected parent of SPREAD: {}",
                spread_parent.to_string_tree(compiler)
            ),
        }
    }

    // port: TypeCheck#checkTypeofString
    fn check_typeof_string(&mut self, compiler: &mut AbstractCompiler, n: NodeId, s: &str) {
        if !(s == "number"
            || s == "string"
            || s == "boolean"
            || s == "undefined"
            || s == "function"
            || s == "object"
            || s == "symbol"
            || s == "unknown"
            || s == "bigint")
        {
            self.validator.expect_valid_typeof_name(compiler, n, s);
        }
    }

    /// Counts the given node in the typed statistics.
    // port: TypeCheck#doPercentTypedAccounting
    #[inline]
    fn do_percent_typed_accounting_with_type(
        &mut self,
        compiler: &mut AbstractCompiler,
        n: NodeId,
        type_: Option<TypeId>,
    ) {
        match type_ {
            None => self.null_count += 1,
            Some(type_) => {
                let is_unknown = self.is_cached_unknown(type_)
                    || (self.cached_number_type != Some(type_)
                        && self.cached_string_type != Some(type_)
                        && self.cached_boolean_type != Some(type_)
                        && {
                            let (reg, ast) = compiler.get_type_registry_and_ast();
                            type_.is_unknown_type(reg, ast)
                        });
                if is_unknown {
                    if self.report_unknown_types
                        && !n.get_parent(compiler).unwrap().is_expr_result(compiler)
                    {
                        let error = JSError::make(compiler, n, &UNKNOWN_EXPR_TYPE, &[]);
                        compiler.report(error);
                    }
                    self.unknown_count += 1;
                } else {
                    self.typed_count += 1;
                }
            }
        }
    }

    /// Verifies that a user did not give a getter and setter different types, as the type system
    /// will arbitrarily take the first of the types if different.
    // port: TypeCheck#checkGetterOrSetterType
    fn check_getter_or_setter_type(
        &mut self,
        compiler: &mut AbstractCompiler,
        child: NodeId,
        class_type: TypeId,
    ) {
        let property_name = child.get_string(compiler);

        let method_type = child
            .get_last_child(compiler)
            .unwrap()
            .get_jstype(compiler)
            .expect("NullPointerException")
            .to_maybe_function_type(compiler.get_type_registry())
            .expect("NullPointerException");
        let property_type = if child.is_getter_def(compiler) {
            self.determine_getter_type(compiler, method_type)
        } else {
            let parameters = method_type.get_parameters(compiler.get_type_registry());
            check_argument!(parameters.len() == 1, "expected one element");
            parameters[0].get_jstype()
        };
        let is_static = child.is_static_member(compiler);
        let official_property_type = {
            let (reg, ast) = compiler.get_type_registry_and_ast();
            if is_static {
                class_type.get_property_type(reg, ast, property_name.clone())
            } else {
                let prototype = class_type.get_prototype(reg, ast);
                prototype.get_property_type(reg, ast, property_name.clone())
            }
        };
        let equal = {
            let (reg, ast) = compiler.get_type_registry_and_ast();
            property_type.equals(reg, ast, official_property_type)
        };
        if !equal {
            // TODO(b/116797078): make this not an error - instead, store the getter and setter
            // types separately
            let is_getter = child.is_getter_def(compiler);
            let property_string = Self::type_to_string(compiler, property_type);
            let official_string = Self::type_to_string(compiler, official_property_type);
            let property_name = property_name.to_string();
            Self::report(
                compiler,
                child,
                &CONFLICTING_GETTER_SETTER_TYPE,
                &[
                    &property_name,
                    if is_getter {
                        &property_string
                    } else {
                        &official_string
                    },
                    if is_getter {
                        &official_string
                    } else {
                        &property_string
                    },
                ],
            );
        }
    }

    // port: TypeCheck#determineGetterType
    fn determine_getter_type(
        &self,
        compiler: &mut AbstractCompiler,
        method_type: TypeId,
    ) -> TypeId {
        // TODO(sdh): consider only falling back on unknown if the function body is empty?  But
        // we need to not report a conflicting type error if there's different unknowns.
        let reg = compiler.get_type_registry();
        if !method_type.is_return_type_inferred(reg) {
            method_type.get_return_type(reg)
        } else {
            reg.get_native_type(JSTypeNative::UNKNOWN_TYPE)
        }
    }
    /// Visits an assignment `lvalue = rvalue`. If the `lvalue` is a prototype modification, we
    /// change the schema of the object type it is referring to.
    ///
    /// `assign`: the assign node (`assign.isAssign()` is an implicit invariant)
    // port: TypeCheck#visitAssign
    fn visit_assign(&mut self, compiler: &mut AbstractCompiler, ctx: TypeCheckCtx, assign: NodeId) {
        let info = assign.get_jsdoc_info(compiler);
        let lvalue = assign.get_first_child(compiler).unwrap();
        let rvalue = assign.get_last_child(compiler).unwrap();

        let right_type = self.get_js_type(compiler, rvalue);
        self.check_can_assign_to_with_scope(
            compiler,
            ctx,
            assign,
            lvalue,
            right_type,
            info.as_deref(),
            "assignment",
        );
        self.ensure_typed_with_type(compiler, assign, Some(right_type));
    }

    /// Checks that we can assign the given right type to the given lvalue or destructuring
    /// pattern.
    ///
    /// See `check_can_assign_to_name_getprop_or_getelem` for more details.
    ///
    /// `node_to_warn`: A node to report type mismatch warnings on. `lvalue`: The lvalue to which
    /// we're assigning or a destructuring pattern. `right_type`: The type we're assigning to the
    /// lvalue. `msg`: A message to report along with any type mismatch warnings.
    // port: TypeCheck#checkCanAssignToWithScope
    #[allow(clippy::too_many_arguments)]
    fn check_can_assign_to_with_scope(
        &mut self,
        compiler: &mut AbstractCompiler,
        ctx: TypeCheckCtx,
        node_to_warn: NodeId,
        lvalue: NodeId,
        right_type: TypeId,
        info: Option<&JSDocInfo>,
        msg: &str,
    ) {
        if lvalue.is_destructuring_pattern(compiler) {
            self.check_destructuring_assignment(
                compiler,
                ctx,
                node_to_warn,
                lvalue,
                right_type,
                msg,
            );
        } else {
            self.check_can_assign_to_name_getprop_or_getelem(
                compiler,
                ctx,
                node_to_warn,
                lvalue,
                right_type,
                info,
                msg,
            );
        }
    }

    /// Recursively checks that an assignment to a destructuring pattern is valid for all the
    /// lvalues contained in the pattern (including in nested patterns).
    // port: TypeCheck#checkDestructuringAssignment
    fn check_destructuring_assignment(
        &mut self,
        compiler: &mut AbstractCompiler,
        ctx: TypeCheckCtx,
        node_to_warn: NodeId,
        pattern: NodeId,
        right_type: TypeId,
        msg: &str,
    ) {
        let targets = DestructuredTarget::create_all_non_empty_targets_in_pattern(
            compiler,
            Some(right_type),
            pattern,
        );
        for target in targets {
            // TODO(b/77597706): this is not very efficient because it re-infers the types below,
            // which we already did once in TypeInference. don't repeat the work.
            let inferred = {
                let (reg, ast) = compiler.get_type_registry_and_ast();
                target.infer_type(reg, ast)
            };
            self.check_can_assign_to_with_scope(
                compiler,
                ctx,
                node_to_warn,
                target.get_node(),
                inferred,
                /* info= */ None,
                msg,
            );
        }
    }

    /// Checks that we can assign the given right type to the given lvalue.
    ///
    /// If the lvalue is a qualified name, and has a declared type in the given scope, uses the
    /// declared type of the qualified name instead of the type on the node.
    ///
    /// `node_to_warn`: A node to report type mismatch warnings on. `lvalue`: The lvalue to which
    /// we're assigning - a NAME, GETELEM, or GETPROP. `right_type`: The type we're assigning to
    /// the lvalue. `msg`: A message to report along with any type mismatch warnings.
    // port: TypeCheck#checkCanAssignToNameGetpropOrGetelem
    #[allow(clippy::too_many_arguments)]
    fn check_can_assign_to_name_getprop_or_getelem(
        &mut self,
        compiler: &mut AbstractCompiler,
        ctx: TypeCheckCtx,
        node_to_warn: NodeId,
        lvalue: NodeId,
        right_type: TypeId,
        info: Option<&JSDocInfo>,
        msg: &str,
    ) {
        check_argument!(
            lvalue.is_name(compiler)
                || lvalue.is_get_prop(compiler)
                || lvalue.is_get_elem(compiler)
                || lvalue.is_cast(compiler),
            "%s",
            lvalue.to_string(compiler)
        );

        // Ensure our LHS is not readonly.
        self.check_not_readonly_property_assignment(compiler, lvalue);

        if lvalue.is_get_prop(compiler) {
            let object = lvalue.get_first_child(compiler).unwrap();
            let object_js_type = self.get_js_type(compiler, object);
            let object_is_proto_getprop =
                object.is_get_prop(compiler) && object.get_string_ref(compiler) == "prototype";

            // the first name in this getprop refers to an interface
            // we perform checks in addition to the ones below
            if object_is_proto_getprop {
                let object_first = object.get_first_child(compiler).unwrap();
                let js_type = self.get_js_type(compiler, object_first);
                if js_type.is_interface(compiler.get_type_registry()) {
                    self.visit_interface_property_assignment(compiler, object, lvalue);
                }
            }

            self.check_enum_alias(compiler, ctx, info, right_type, node_to_warn);

            let is_proto_prop = lvalue.get_string_ref(compiler) == "prototype";
            if !self.is_cached_unknown(object_js_type) || object_is_proto_getprop || is_proto_prop {
                self.check_prop_creation(compiler, lvalue);

                // Prototype assignments are special, because they actually affect
                // the definition of a class. These are mostly validated
                // during TypedScopeCreator, and we only look for the "dumb" cases here.
                // object.prototype = ...;
                if is_proto_prop {
                    self.validator.expect_can_assign_to_prototype(
                        compiler,
                        object_js_type,
                        node_to_warn,
                        right_type,
                    );
                    return;
                }

                // The generic checks for 'object.property' when 'object' is known,
                // and 'property' is declared on it.
                // object.property = ...;
                let pname = lvalue.get_string(compiler);
                let object_cast_type = {
                    let (reg, ast) = compiler.get_type_registry_and_ast();
                    object_js_type
                        .restrict_by_not_null_or_undefined(reg, ast)
                        .to_maybe_object_type(reg)
                };
                let expected_property_type = self.get_property_type_if_declared(
                    compiler,
                    object_cast_type,
                    StringKey::new(pname.clone()).into(),
                );

                if object_is_proto_getprop
                    || object_js_type
                        .to_maybe_function_type(compiler.get_type_registry())
                        .is_some()
                {
                    self.check_property_inheritance_on_assignment(
                        compiler,
                        node_to_warn,
                        object,
                        StringKey::new(pname.clone()).into(),
                        info,
                        expected_property_type,
                    );
                }

                // If we successfully found a non-unknown declared type, validate the assignment and
                // don't do any further checks.
                let is_unknown = self.is_cached_unknown(expected_property_type) || {
                    let (reg, ast) = compiler.get_type_registry_and_ast();
                    expected_property_type.is_unknown_type(reg, ast)
                };
                if !is_unknown {
                    // Rust-only (performance divergence): if the assignment is already valid on the
                    // fast path (no diagnostics or side effects), skip walking the prototype chain for
                    // `@implicitCast`.
                    let fast_ok = {
                        let (reg, ast) = compiler.get_type_registry_and_ast();
                        TypeValidator::can_assign_to_property_fast(
                            reg,
                            ast,
                            right_type,
                            expected_property_type,
                        )
                    };
                    if !fast_ok
                        && !Self::property_is_implicit_cast(compiler, object_cast_type, &pname)
                    {
                        self.validator.expect_can_assign_to_property_of_js(
                            compiler,
                            node_to_warn,
                            right_type,
                            expected_property_type,
                            object,
                            &pname,
                        );
                    }
                    return;
                }
            }
        } else if lvalue.is_get_elem(compiler)
            && lvalue
                .get_second_child(compiler)
                .unwrap()
                .get_jstype(compiler)
                .expect("NullPointerException")
                .is_known_symbol_value_type(compiler.get_type_registry())
        {
            let object = lvalue.get_first_child(compiler).unwrap();
            let object_js_type = self.get_js_type(compiler, object);
            let object_cast_type = {
                let (reg, ast) = compiler.get_type_registry_and_ast();
                object_js_type
                    .restrict_by_not_null_or_undefined(reg, ast)
                    .to_maybe_object_type(reg)
            };
            let property = lvalue
                .get_last_child(compiler)
                .unwrap()
                .get_jstype(compiler)
                .expect("NullPointerException")
                .to_maybe_known_symbol_type(compiler.get_type_registry())
                .expect("NullPointerException");
            let expected_property_type = self.get_property_type_if_declared(
                compiler,
                object_cast_type,
                SymbolKey::new(property).into(),
            );
            self.check_property_inheritance_on_assignment(
                compiler,
                node_to_warn,
                object,
                SymbolKey::new(property).into(),
                info,
                expected_property_type,
            );
        }

        // Check qualified name sets to 'object' and 'object.property'.
        // This can sometimes handle cases when the type of 'object' is not known.
        // e.g.,
        // var obj = createUnknownType();
        // /** @type {number} */ obj.foo = true;
        let mut left_type = self.get_js_type(compiler, lvalue);
        if lvalue.is_qualified_name(compiler) {
            // variable with inferred type case
            let scope = ctx.scope;
            // Rust-only (performance divergence): for `NAME` lvalues, probe `scope.get_var` by
            // reference without allocating; for `GETPROP` lvalues, consult `qualified_roots` +
            // property-suffix Bloom masks before allocating `get_qualified_name` and probing scope.
            let var = if lvalue.is_name(compiler) {
                match scope.get_simple_var_in_arena(
                    compiler.typed_scope_arena(),
                    lvalue.get_string_ref(compiler),
                ) {
                    Ok(v) => v,
                    Err(()) => {
                        let name = lvalue.get_string(compiler);
                        scope.get_var(compiler, name)
                    }
                }
            } else if lvalue.is_get_prop(compiler) {
                let mut root = lvalue.get_first_child(compiler).unwrap();
                while root.is_get_prop(compiler) {
                    root = root.get_first_child(compiler).unwrap();
                }
                let prop_bit = crate::typed_scope::prop_name_bit(lvalue.get_string_ref(compiler));
                let may_have = match root.get_token(compiler) {
                    Token::NAME => {
                        let root_str = root.get_string_ref(compiler);
                        crate::abstract_scope::ImplicitVar::of(root_str).is_some()
                            || scope
                                .may_have_qualified_name_with_prop_bit(compiler, root_str, prop_bit)
                                .0
                    }
                    Token::THIS => {
                        scope.may_have_this_qualified_name_with_prop_bit(compiler, prop_bit)
                    }
                    _ => true,
                };
                if may_have {
                    let q_name = lvalue.get_qualified_name(compiler).unwrap();
                    scope.get_var(compiler, q_name)
                } else {
                    None
                }
            } else {
                let q_name = lvalue.get_qualified_name(compiler).unwrap();
                scope.get_var(compiler, q_name)
            };
            if let Some(var) = var {
                if var.is_type_inferred(compiler) {
                    return;
                }

                if NodeUtil::get_root_of_qualified_name(compiler, lvalue).is_this(compiler)
                    && scope != var.get_scope(compiler)
                {
                    // Don't look at "this.foo" variables from other scopes.
                    return;
                }

                if let Some(var_type) = var.get_type(compiler) {
                    left_type = var_type;
                }
            }
        } // Fall through case for arbitrary LHS and arbitrary RHS.

        // Rust-only (performance divergence): skip `expect_can_assign_to` for trivially valid
        // assignments (unknown RHS/LHS, `*` LHS, or identical non-arrow/template types).
        if self.is_cached_unknown(right_type)
            || self.is_cached_unknown(left_type)
            || self.cached_all_type == Some(left_type)
            || (right_type == left_type
                && !matches!(
                    left_type.get_type_class(compiler.get_type_registry()),
                    closure_jstype::js_type_class::JSTypeClass::ARROW
                        | closure_jstype::js_type_class::JSTypeClass::TEMPLATE
                ))
        {
            return;
        }
        self.validator
            .expect_can_assign_to(compiler, node_to_warn, right_type, left_type, msg);
    }

    // port: TypeCheck#checkPropCreation
    fn check_prop_creation(&mut self, compiler: &mut AbstractCompiler, lvalue: NodeId) {
        if lvalue.is_get_prop(compiler) {
            let first = lvalue.get_first_child(compiler).unwrap();
            let obj_type = self.get_js_type(compiler, first);
            let obj_flags = self.get_type_check_flags(compiler, obj_type);
            if (obj_flags & (TC_FLAG_IS_EMPTY | TC_FLAG_IS_UNKNOWN)) == 0 {
                let (reg, ast) = compiler.get_type_registry_and_ast();
                let prop_name = lvalue.get_string(ast);
                let kind = reg.can_property_be_defined(ast, obj_type, prop_name);
                if kind != PropDefinitionKind::KNOWN {
                    if (obj_flags & TC_FLAG_IS_STRUCT) != 0 {
                        if obj_type
                            .restrict_by_not_null_or_undefined(reg, ast)
                            .is_union_type(reg)
                        {
                            Self::report(
                                compiler,
                                lvalue,
                                &ILLEGAL_PROPERTY_CREATION_ON_UNION_TYPE,
                                &[],
                            );
                        } else {
                            Self::report(compiler, lvalue, &ILLEGAL_PROPERTY_CREATION, &[]);
                        }
                    } else {
                        // null checks are reported elsewhere
                        let null_void = reg.get_native_type(NULL_VOID);
                        if !obj_type.is_no_type(reg)
                            && !obj_type.is_unknown_type(reg, ast)
                            && obj_type.is_subtype_of(reg, ast, null_void)
                        {
                            return;
                        }

                        self.report_missing_property(
                            compiler,
                            Some(first),
                            obj_type,
                            lvalue,
                            kind,
                            true,
                        );
                    }
                }
            }
        }
    }

    // port: TypeCheck#checkPropertyInheritanceOnAssignment
    fn check_property_inheritance_on_assignment(
        &mut self,
        compiler: &mut AbstractCompiler,
        assign: NodeId,
        object: NodeId,
        property: PropertyKey,
        info: Option<&JSDocInfo>,
        property_type: TypeId,
    ) {
        // Inheritance checks for prototype properties.
        //
        // TODO(nicksantos): This isn't the right place to do this check. We
        // really want to do this when we're looking at the constructor.
        // We'd find all its properties and make sure they followed inheritance
        // rules, like we currently do for @implements to make sure
        // all the methods are implemented.
        //
        // As-is, this misses many other ways to override a property.

        if object.is_get_prop(compiler) && object.get_string_ref(compiler) == "prototype" {
            // ASSIGN = assign
            //   GETPROP
            //     GETPROP = object
            //       ? = preObject
            //       STRING = "prototype"
            //     STRING = property

            let pre_object = object.get_first_child(compiler).unwrap();
            let ctor_type = self
                .get_js_type(compiler, pre_object)
                .to_maybe_function_type(compiler.get_type_registry());
            let Some(ctor_type) = ctor_type else {
                return;
            };
            if !ctor_type.has_instance_type(compiler.get_type_registry()) {
                return;
            }

            self.check_declared_property_against_nominal_inheritance(
                compiler,
                assign,
                ctor_type,
                &property,
                info,
                property_type,
            );
            self.check_abstract_method_in_concrete_class(compiler, assign, ctor_type, info);
        } else {
            // ASSIGN = assign
            //   GETPROP
            //     ? = object
            //     STRING = property
            // or
            //  ASSIGN = assign
            //    GETELEM
            //      ? = object
            //      ? = property

            // We only care about checking a static property assignment.
            let ctor_type = self
                .get_js_type(compiler, object)
                .to_maybe_function_type(compiler.get_type_registry());
            let Some(ctor_type) = ctor_type else {
                return;
            };
            if !ctor_type.has_instance_type(compiler.get_type_registry()) {
                return;
            }

            self.check_declared_property_against_prototypal_inheritance(
                compiler,
                assign,
                ctor_type,
                &property,
                info,
                property_type,
            );
        }
    }

    // port: TypeCheck#checkPropertyInheritanceOnPrototypeLitKey
    fn check_property_inheritance_on_prototype_lit_key(
        &mut self,
        compiler: &mut AbstractCompiler,
        key: NodeId,
        property_name: &PropertyKey,
        type_: TypeId,
    ) {
        // Inheritance checks for prototype objlit properties.
        //
        // TODO(nicksantos): This isn't the right place to do this check. We
        // really want to do this when we're looking at the constructor.
        // We'd find all its properties and make sure they followed inheritance
        // rules, like we currently do for @implements to make sure
        // all the methods are implemented.
        //
        // As-is, this misses many other ways to override a property.
        //
        // object.prototype = { key: function() {} };
        let owner_function = type_.get_owner_function(compiler.get_type_registry());
        self.check_property_inheritance(compiler, key, property_name, owner_function, type_);
    }

    // port: TypeCheck#checkPropertyInheritanceOnClassMember
    fn check_property_inheritance_on_class_member(
        &mut self,
        compiler: &mut AbstractCompiler,
        key: NodeId,
        property_name: &PropertyKey,
        ctor_type: TypeId,
    ) {
        if key.is_static_member(compiler) {
            let info = key.get_jsdoc_info(compiler);
            let property_type = {
                let (reg, ast) = compiler.get_type_registry_and_ast();
                ctor_type.get_property_type(reg, ast, property_name.clone())
            };
            self.check_declared_property_against_prototypal_inheritance(
                compiler,
                key,
                ctor_type,
                property_name,
                info.as_deref(),
                property_type,
            );
        } else {
            let instance_type = ctor_type
                .get_instance_type(compiler.get_type_registry())
                .expect("NullPointerException");
            self.check_property_inheritance(
                compiler,
                key,
                property_name,
                Some(ctor_type),
                instance_type,
            );
        }
    }

    // port: TypeCheck#checkPropertyInheritance
    fn check_property_inheritance(
        &mut self,
        compiler: &mut AbstractCompiler,
        key: NodeId,
        property_name: &PropertyKey,
        ctor_type: Option<TypeId>,
        type_: TypeId,
    ) {
        let Some(ctor_type) = ctor_type else {
            return;
        };
        if !ctor_type.has_instance_type(compiler.get_type_registry()) {
            return;
        }

        let first = key.get_first_child(compiler).expect("NullPointerException");
        let info = key.get_jsdoc_info(compiler);
        let property_type = {
            let (reg, ast) = compiler.get_type_registry_and_ast();
            type_.get_property_type(reg, ast, property_name.clone())
        };
        self.check_declared_property_against_nominal_inheritance(
            compiler,
            first,
            ctor_type,
            property_name,
            info.as_deref(),
            property_type,
        );
        self.check_abstract_method_in_concrete_class(compiler, key, ctor_type, info.as_deref());
    }

    /// Validates all keys in an object pattern
    ///
    /// Validating the types assigned to any lhs nodes in the pattern is done at the
    /// ASSIGN/VAR/PARAM_LIST/etc. node
    // port: TypeCheck#visitObjectPattern
    fn visit_object_pattern(&mut self, compiler: &mut AbstractCompiler, pattern: NodeId) {
        let pattern_type = self.get_js_type(compiler, pattern);
        self.validator.expect_object(
            compiler,
            pattern,
            pattern_type,
            "cannot destructure 'null' or 'undefined'",
        );
        let mut child = pattern.get_first_child(compiler);
        while let Some(c) = child {
            let target = DestructuredTarget::create_target(compiler, Some(pattern_type), c);

            if target.has_computed_property(compiler) {
                let computed_property = target.get_computed_property(compiler).unwrap();
                let computed_first = computed_property.get_first_child(compiler).unwrap();
                let index_type = self.get_js_type(compiler, computed_first);
                self.validator.expect_index_match(
                    compiler,
                    computed_property,
                    pattern_type,
                    index_type,
                );
            } else if target.has_string_key(compiler) {
                let string_key = target.get_string_key(compiler).unwrap();
                if !string_key.is_quoted_string_key(compiler) {
                    let is_dict = {
                        let (reg, ast) = compiler.get_type_registry_and_ast();
                        pattern_type.is_dict(reg, ast)
                    };
                    if is_dict {
                        Self::report(
                            compiler,
                            string_key,
                            &type_validator::ILLEGAL_PROPERTY_ACCESS,
                            &["unquoted", "dict"],
                        );
                    }
                    // check for missing properties given `const {a} = obj;` but not
                    // `const {'a': a} = obj;`
                    let target_type = self.get_js_type(compiler, target.get_node());
                    self.check_property_access_for_destructuring(
                        compiler,
                        pattern,
                        pattern_type,
                        string_key,
                        target_type,
                    );
                } else {
                    let is_struct = {
                        let (reg, ast) = compiler.get_type_registry_and_ast();
                        pattern_type.is_struct(reg, ast)
                    };
                    if is_struct {
                        // check that we are not accessing a struct with a quoted string
                        Self::report(
                            compiler,
                            string_key,
                            &type_validator::ILLEGAL_PROPERTY_ACCESS,
                            &["quoted", "struct"],
                        );
                    }
                }
            }
            child = c.get_next(compiler);
        }
        self.ensure_typed(compiler, pattern);
    }

    /// Visits an object literal field definition `key : value`, or a class member definition
    /// `key() { ... }` If the `lvalue` is a prototype modification, we change the schema of the
    /// object type it is referring to.
    ///
    /// `key`: the ASSIGN, STRING_KEY, MEMBER_FUNCTION_DEF, SPREAD, COMPUTED_PROPERTY,
    /// MEMBER_FIELD_DEF, or COMPUTED_FIELD_DEF node. `owner`: the parent node, either OBJECTLIT
    /// or CLASS_MEMBERS. `owner_type`: the instance type of the enclosing object/class.
    // port: TypeCheck#visitObjectOrClassLiteralKey
    fn visit_object_or_class_literal_key(
        &mut self,
        compiler: &mut AbstractCompiler,
        key: NodeId,
        owner: NodeId,
        owner_type: TypeId,
    ) {
        // Do not validate object lit value types in externs. We don't really care,
        // and it makes it easier to generate externs.
        if owner.is_from_externs(compiler) {
            self.ensure_typed(compiler, key);
            return;
        }

        // Validate computed properties similarly to how we validate GETELEMs.
        if key.is_computed_prop(compiler) || key.is_computed_field_def(compiler) {
            let key_first = key.get_first_child(compiler).unwrap();
            let key_type = self.get_js_type(compiler, key_first);
            self.validator
                .expect_index_match(compiler, key, owner_type, key_type);
            if key_type.is_known_symbol_value_type(compiler.get_type_registry()) {
                let known_symbol = key_type
                    .to_maybe_known_symbol_type(compiler.get_type_registry())
                    .unwrap();
                if owner.is_class(compiler) {
                    let class_constructor_type = {
                        let owner_js_type =
                            owner.get_jstype(compiler).expect("NullPointerException");
                        let (reg, ast) = compiler.get_type_registry_and_ast();
                        owner_js_type.assert_function_type(reg, ast)
                    };
                    self.check_property_inheritance_on_class_member(
                        compiler,
                        key,
                        &SymbolKey::new(known_symbol).into(),
                        class_constructor_type,
                    );
                } else {
                    check_state!(
                        owner.is_object_lit(compiler),
                        "Unexpected owner %s",
                        owner.to_string(compiler)
                    );
                    // Check if this property has an expected declared type on the owner.
                    let object_cast_type = {
                        let (reg, ast) = compiler.get_type_registry_and_ast();
                        owner_type
                            .restrict_by_not_null_or_undefined(reg, ast)
                            .to_maybe_object_type(reg)
                    };
                    let expected_property_type = self.get_property_type_if_declared(
                        compiler,
                        object_cast_type,
                        SymbolKey::new(known_symbol).into(),
                    );
                    let key_second = key.get_second_child(compiler).unwrap();
                    let value_type = self.get_js_type(compiler, key_second);
                    let display_name = known_symbol
                        .get_display_name(compiler.get_type_registry())
                        .unwrap_or_else(|| "null".to_owned());
                    self.validator.expect_can_assign_to_property_of(
                        compiler,
                        key,
                        expected_property_type,
                        value_type,
                        owner,
                        &display_name,
                    );
                }
            }
            return;
        }

        if key.is_block(compiler) {
            return;
        }

        if key.is_quoted_string_key(compiler) {
            // NB: this case will never be triggered for member functions, since we store quoted
            // member functions as computed properties. This case does apply to regular string key
            // properties, getters, and setters.
            // See also https://github.com/google/closure-compiler/issues/3071
            let is_struct = {
                let (reg, ast) = compiler.get_type_registry_and_ast();
                owner_type.is_struct(reg, ast)
            };
            if is_struct {
                let diagnostic = if owner.is_class(compiler) {
                    &ILLEGAL_CLASS_KEY
                } else {
                    &ILLEGAL_OBJLIT_KEY
                };
                Self::report(compiler, key, diagnostic, &["struct"]);
            }
        } else {
            // we have either a non-quoted string or a member function def
            // Neither is allowed for an @dict type except for "constructor" as a special case.
            let is_dict = {
                let (reg, ast) = compiler.get_type_registry_and_ast();
                owner_type.is_dict(reg, ast)
            };
            if is_dict && !NodeUtil::is_es6_constructor_member_function_def(compiler, key) {
                // Object literals annotated as @dict may only have
                // If you annotate a class with @dict, only the constructor can be a non-computed
                // property.
                let diagnostic = if owner.is_class(compiler) {
                    &ILLEGAL_CLASS_KEY
                } else {
                    &ILLEGAL_OBJLIT_KEY
                };
                Self::report(compiler, key, diagnostic, &["dict"]);
            }
        }

        if key.is_spread(compiler) {
            // Rely on type inference to figure out what the key/types this adds to this object.
            return;
        }

        // TODO(johnlenz): Validate get and set function declarations are valid
        // as is the functions can have "extraneous" bits.

        // For getter and setter property definitions the
        // r-value type != the property type.
        let Some(rvalue) = key.get_first_child(compiler) else {
            self.ensure_typed(compiler, key);
            return;
        };
        let rvalue_type = self.get_js_type(compiler, rvalue);
        let mut right_type = {
            let (reg, ast) = compiler.get_type_registry_and_ast();
            Self::get_object_lit_key_type_from_value_type(reg, ast, key, Some(rvalue_type))
        };
        if right_type.is_none() {
            right_type = Some(self.get_native_type(compiler, UNKNOWN_TYPE));
        }
        let right_type = right_type.unwrap();

        // Validate value is assignable to the key type.
        let key_type = self.get_js_type(compiler, key);
        let property_name = NodeUtil::get_object_or_class_lit_key_name(compiler, key);
        let mut allowed_value_type = key_type;
        let reg = compiler.get_type_registry();
        if allowed_value_type.is_enum_element_type(reg) {
            allowed_value_type = allowed_value_type
                .to_maybe_enum_element_type(reg)
                .unwrap()
                .get_primitive_type(reg);
        }

        let valid = self.validator.expect_can_assign_to_property_of_js(
            compiler,
            key,
            right_type,
            allowed_value_type,
            owner,
            &property_name,
        );
        if valid {
            self.ensure_typed_with_type(compiler, key, Some(right_type));
        } else {
            self.ensure_typed(compiler, key);
        }

        if key.is_private_identifier(compiler) {
            // Each class has its own private names, so a private member never overrides another
            // member.
            return;
        }

        // Validate inheritance for classes and object literals used as prototypes
        let property_key: PropertyKey = StringKey::new(property_name).into();
        if owner.is_class(compiler) {
            let class_constructor_type = {
                let owner_js_type = owner.get_jstype(compiler).expect("NullPointerException");
                let (reg, ast) = compiler.get_type_registry_and_ast();
                owner_js_type.assert_function_type(reg, ast)
            };
            self.check_property_inheritance_on_class_member(
                compiler,
                key,
                &property_key,
                class_constructor_type,
            );
        } else if let Some(owner_object_type) =
            owner_type.to_maybe_object_type(compiler.get_type_registry())
        {
            self.check_property_inheritance_on_prototype_lit_key(
                compiler,
                key,
                &property_key,
                owner_object_type,
            );
        }
    }

    /// Returns true if any type in the chain has an implicitCast annotation for the given
    /// property.
    // port: TypeCheck#propertyIsImplicitCast
    fn property_is_implicit_cast(
        compiler: &mut AbstractCompiler,
        type_: Option<TypeId>,
        prop: &JsString,
    ) -> bool {
        let (reg, ast) = compiler.get_type_registry_and_ast();
        let mut type_ = type_;
        while let Some(ty) = type_ {
            let doc_info = ty.get_own_property_jsdoc_info(reg, ast, prop.clone());
            if doc_info.is_some_and(|info| info.is_implicit_cast()) {
                return true;
            }
            type_ = ty.get_implicit_prototype(reg, ast);
        }
        false
    }

    /// Given a `ctor_type`, check that the property (`property_name`), on the corresponding
    /// instance type (`receiverType`), conforms to inheritance rules.
    ///
    /// This method only checks nominal inheritance (via extends and implements declarations).
    /// Compare to `check_declared_property_against_prototypal_inheritance`.
    ///
    /// To be conformant, the `property_name` must
    ///
    /// - Carry the `@override` annotation iff it is an override.
    /// - Be typed as a subtype of the type of `property_name` on all supertypes of
    ///   `receiverType`.
    // port: TypeCheck#checkDeclaredPropertyAgainstNominalInheritance
    fn check_declared_property_against_nominal_inheritance(
        &mut self,
        compiler: &mut AbstractCompiler,
        n: NodeId,
        ctor_type: TypeId,
        property_name: &PropertyKey,
        info: Option<&JSDocInfo>,
        property_type: TypeId,
    ) {
        // No need to check special properties; @override is not required for them, nor they are
        // manually typed by the developers.
        if property_name.matches("__proto__") || property_name.matches("constructor") {
            return;
        }

        // Interfaces are checked elsewhere.
        if ctor_type.is_interface(compiler.get_type_registry()) {
            return;
        }

        // Rust-only (performance divergence): memoize superclass/interface hierarchy info per
        // constructor so classes with hundreds of prototype methods don't re-walk superchains.
        let ctor_idx = ctor_type.0 as usize;
        let (has_unknown_super, super_ctor, implemented_interfaces) =
            if let Some(Some(info)) = self.ctor_nominal_info.get(ctor_idx) {
                let (has_unk, super_c, ifaces) = info.as_ref();
                (*has_unk, *super_c, Arc::clone(ifaces))
            } else {
                let has_unk = Self::has_unknown_or_empty_supertype(compiler, ctor_type);
                let (super_c, ifaces): (Option<TypeId>, Arc<[TypeId]>) = if has_unk {
                    (None, Arc::from([]))
                } else {
                    let (reg, ast) = compiler.get_type_registry_and_ast();
                    let super_c = ctor_type.get_super_class_constructor(reg, ast);
                    let ifaces = ctor_type.get_all_implemented_interfaces(reg, ast).into();
                    (super_c, ifaces)
                };
                if ctor_idx >= self.ctor_nominal_info.len() {
                    self.ctor_nominal_info.resize(ctor_idx + 1, None);
                }
                self.ctor_nominal_info[ctor_idx] =
                    Some(Box::new((has_unk, super_c, Arc::clone(&ifaces))));
                (has_unk, super_c, ifaces)
            };

        // If the supertype doesn't resolve correctly, we've warned about this already.
        if has_unknown_super {
            return;
        }

        let mut found_property = false;

        if let Some(super_ctor) = super_ctor {
            let prop_slot = {
                let (reg, ast) = compiler.get_type_registry_and_ast();
                let super_instance = super_ctor
                    .get_instance_type(reg)
                    .expect("NullPointerException");
                super_instance.find_closest_definition(reg, ast, property_name.clone())
            };
            let super_class_has_property = prop_slot
                .is_some_and(|slot| !slot.is_owned_by_interface(compiler.get_type_registry()));
            found_property |= super_class_has_property;

            if super_class_has_property {
                let prop_slot = prop_slot.unwrap();
                let reg = compiler.get_type_registry();
                let super_class = prop_slot.get_owner_instance_type(reg);
                let super_class_has_declared_property =
                    !prop_slot.get_value().is_type_inferred(reg);
                if super_class_has_declared_property {
                    if Self::is_declared_locally(compiler, ctor_type, property_name)
                        && !Self::declares_override(info)
                    {
                        let reg = compiler.get_type_registry();
                        let human = property_name.human_readable_name(reg).to_string();
                        let reference_name = super_class
                            .get_reference_name(reg)
                            .map_or_else(|| "null".to_owned(), |name| name.to_string());
                        Self::report(
                            compiler,
                            n,
                            &HIDDEN_SUPERCLASS_PROPERTY,
                            &[&human, &reference_name],
                        );
                    }
                    let type_of_this = closure_jstype::function_type::get_type_of_this(
                        ctor_type,
                        compiler.get_type_registry(),
                    );
                    self.validator.check_property_type(
                        compiler,
                        n,
                        type_of_this,
                        super_class,
                        property_name.clone(),
                        property_type,
                    );
                }
            }
        }

        for &implemented_interface in implemented_interfaces.iter() {
            let (reg, ast) = compiler.get_type_registry_and_ast();
            if implemented_interface.is_unknown_type(reg, ast)
                || implemented_interface.is_empty_type(reg)
            {
                continue;
            }
            check_state!(
                implemented_interface.is_instance_type(reg),
                "%s",
                JSType::to_string(implemented_interface, reg, ast)
            );
            let prop_slot =
                implemented_interface.find_closest_definition(reg, ast, property_name.clone());
            let interface_has_property = prop_slot.is_some();
            found_property |= interface_has_property;

            if interface_has_property && !Self::declares_override(info) {
                let human = property_name.human_readable_name(reg).to_string();
                let reference_name = prop_slot
                    .unwrap()
                    .get_owner_instance_type(reg)
                    .get_reference_name(reg)
                    .map_or_else(|| "null".to_owned(), |name| name.to_string());
                Self::report(
                    compiler,
                    n,
                    &HIDDEN_INTERFACE_PROPERTY,
                    &[&human, &reference_name],
                );
            }
        }

        if !found_property && Self::declares_override(info) {
            let reg = compiler.get_type_registry();
            let human = property_name.human_readable_name(reg).to_string();
            let reference_name = ctor_type
                .get_instance_type(reg)
                .expect("NullPointerException")
                .get_reference_name(reg)
                .map_or_else(|| "null".to_owned(), |name| name.to_string());
            Self::report(compiler, n, &UNKNOWN_OVERRIDE, &[&human, &reference_name]);
        }
    }

    // port: TypeCheck#isDeclaredLocally
    fn is_declared_locally(
        compiler: &mut AbstractCompiler,
        ctor_type: TypeId,
        property_name: &PropertyKey,
    ) -> bool {
        let (reg, ast) = compiler.get_type_registry_and_ast();
        check_state!(ctor_type.is_constructor(reg));
        let prototype = ctor_type.get_prototype(reg, ast);
        prototype.has_own_property(reg, ast, property_name.clone())
            || ctor_type
                .get_instance_type(reg)
                .expect("NullPointerException")
                .has_own_property(reg, ast, property_name.clone())
    }

    /// Given a `receiver_type`, check that the property (`property_name`) conforms to
    /// inheritance rules.
    ///
    /// This method only checks prototypal inheritance (via the prototype chain). Compare to
    /// `check_declared_property_against_nominal_inheritance`.
    ///
    /// To be conformant, the `property_name` must
    ///
    /// - Carry the `@override` annotation iff it is an override.
    /// - Be typed as a subtype of the type of `property_name` on all supertypes of
    ///   `receiver_type`.
    // port: TypeCheck#checkDeclaredPropertyAgainstPrototypalInheritance
    fn check_declared_property_against_prototypal_inheritance(
        &mut self,
        compiler: &mut AbstractCompiler,
        n: NodeId,
        receiver_type: TypeId,
        property_name: &PropertyKey,
        info: Option<&JSDocInfo>,
        property_type: TypeId,
    ) {
        // TODO(nickreid): Right now this is only expected to run on ctors. However, it wouldn't be
        // bad if it ran on more things. Consider a precondition on the arguments.

        let declared_override = Self::declares_override(info);
        let (reg, ast) = compiler.get_type_registry_and_ast();
        let mut supertype_with_property = None;
        let mut chain = receiver_type.get_implicit_prototype_chain();
        while let Some(type_) = chain.next(reg, ast) {
            // We want to report the supertype that actually had the overridden declaration.
            if type_.has_own_property(reg, ast, property_name.clone()) {
                // We only care about the lowest match in the chain because it must be the most
                // specific.
                supertype_with_property = Some(type_);
                break;
            }
        }

        match supertype_with_property {
            None => {
                // TODO(b/144327372): stop loosening typechecking for forward supertype references
                // once the type system correctly models this case.
                if declared_override
                    && !receiver_type.loosen_typechecking_due_to_forward_referenced_supertype(reg)
                {
                    let human = property_name.human_readable_name(reg).to_string();
                    let receiver_string = JSType::to_string(receiver_type, reg, ast);
                    Self::report(
                        compiler,
                        n, //
                        &UNKNOWN_PROTOTYPAL_OVERRIDE,
                        &[&human, &receiver_string],
                    );
                }
            }
            Some(supertype_with_property) => {
                if !declared_override {
                    let human = property_name.human_readable_name(reg).to_string();
                    let supertype_string = JSType::to_string(supertype_with_property, reg, ast);
                    Self::report(
                        compiler,
                        n, //
                        &HIDDEN_PROTOTYPAL_SUPERTYPE_PROPERTY,
                        &[&human, &supertype_string],
                    );
                }

                let (reg, ast) = compiler.get_type_registry_and_ast();
                let overridden_property_type =
                    supertype_with_property.get_property_type(reg, ast, property_name.clone());
                if !property_type.is_subtype_of(reg, ast, overridden_property_type) {
                    let human = property_name.human_readable_name(reg).to_string();
                    let supertype_string = JSType::to_string(supertype_with_property, reg, ast);
                    let overridden_string = JSType::to_string(overridden_property_type, reg, ast);
                    let property_string = JSType::to_string(property_type, reg, ast);
                    Self::report(
                        compiler,
                        n,
                        &HIDDEN_PROTOTYPAL_SUPERTYPE_PROPERTY_MISMATCH,
                        &[
                            &human,
                            &supertype_string,
                            &overridden_string,
                            &property_string,
                        ],
                    );
                }
            }
        }
    }

    // port: TypeCheck#checkAbstractMethodInConcreteClass
    fn check_abstract_method_in_concrete_class(
        &mut self,
        compiler: &mut AbstractCompiler,
        n: NodeId,
        ctor_type: TypeId,
        info: Option<&JSDocInfo>,
    ) {
        let Some(info) = info else {
            return;
        };
        if !info.is_abstract() {
            return;
        }

        let reg = compiler.get_type_registry();
        if ctor_type.is_constructor(reg) && !FunctionType::is_abstract(ctor_type, reg) {
            Self::report(compiler, n, &ABSTRACT_METHOD_IN_CONCRETE_CLASS, &[]);
        }
    }

    /// Given a constructor or an interface type, find out whether the unknown type is a
    /// supertype of the current type.
    // port: TypeCheck#hasUnknownOrEmptySupertype
    fn has_unknown_or_empty_supertype(compiler: &mut AbstractCompiler, ctor: TypeId) -> bool {
        let (reg, ast) = compiler.get_type_registry_and_ast();
        check_argument!(ctor.is_constructor(reg) || ctor.is_interface(reg));
        check_argument!(!ctor.is_unknown_type(reg, ast));

        // The type system should notice inheritance cycles on its own
        // and break the cycle.
        let mut ctor = ctor;
        loop {
            let maybe_super_instance_type = ctor
                .get_prototype(reg, ast)
                .get_implicit_prototype(reg, ast);
            let Some(maybe_super_instance_type) = maybe_super_instance_type else {
                return false;
            };
            if maybe_super_instance_type.is_unknown_type(reg, ast)
                || maybe_super_instance_type.is_empty_type(reg)
            {
                return true;
            }
            let Some(next) = ObjectType::get_constructor(maybe_super_instance_type, reg) else {
                return false;
            };
            ctor = next;
            check_state!(ctor.is_constructor(reg) || ctor.is_interface(reg));
        }
    }

    /// Returns the type expected when using the key.
    ///
    /// @param key A OBJECTLIT key node.
    // port: TypeCheck#getObjectLitKeyTypeFromValueType
    pub fn get_object_lit_key_type_from_value_type(
        reg: &closure_jstype::JSTypeRegistry,
        ast: &closure_rhino::node::Ast,
        key: closure_rhino::node::NodeId,
        value_type: Option<closure_jstype::TypeId>,
    ) -> Option<closure_jstype::TypeId> {
        use closure_jstype::prelude::{FunctionType, JSType};
        use closure_rhino::token::Token;
        let mut value_type = value_type;
        if let Some(vt) = value_type {
            match key.get_token(ast) {
                Token::GETTER_DEF => {
                    // GET must always return a function type.
                    if vt.is_function_type(reg) {
                        let fntype = vt.to_maybe_function_type(reg).unwrap();
                        value_type = Some(fntype.get_return_type(reg));
                    } else {
                        return None;
                    }
                }
                Token::SETTER_DEF => {
                    if vt.is_function_type(reg) {
                        // SET must always return a function type.
                        let fntype = vt.to_maybe_function_type(reg).unwrap();
                        let param = fntype.get_parameters(reg)[0];
                        // SET function must always have one parameter.
                        value_type = Some(param.get_jstype());
                    } else {
                        return None;
                    }
                }
                _ => {}
            }
        }
        value_type
    }

    /// Visits an lvalue node for cases such as
    ///
    /// ```text
    /// interface.prototype.property = ...;
    /// ```
    // port: TypeCheck#visitInterfacePropertyAssignment
    fn visit_interface_property_assignment(
        &mut self,
        compiler: &mut AbstractCompiler,
        object: NodeId,
        lvalue: NodeId,
    ) {
        if !lvalue.get_parent(compiler).unwrap().is_assign(compiler) {
            // assignments to interface properties cannot be in destructuring patterns or for-of
            // loops
            Self::report_invalid_interface_member_declaration(compiler, object);
            return;
        }
        let assign = lvalue.get_parent(compiler).unwrap();
        let rvalue = assign.get_second_child(compiler).unwrap();
        let rvalue_type = self.get_js_type(compiler, rvalue);

        // Only 2 values are allowed for interface methods:
        //    goog.abstractMethod
        //    function () {};
        // Other (non-method) interface properties must be stub declarations without assignments,
        // e.g.
        //     someinterface.prototype.nonMethodProperty;
        // which is why we enforce that `rvalueType.isFunctionType()`.
        if !rvalue_type.is_function_type(compiler.get_type_registry()) {
            Self::report_invalid_interface_member_declaration(compiler, object);
        }

        if rvalue.is_function(compiler)
            && !NodeUtil::is_empty_block(compiler, NodeUtil::get_function_body(compiler, rvalue))
        {
            let abstract_method_name = compiler.get_coding_convention().get_abstract_method_name();
            let abstract_method_name =
                abstract_method_name.map_or_else(|| "null".to_owned(), |n| n.to_string());
            Self::report(
                compiler,
                object,
                &INTERFACE_METHOD_NOT_EMPTY,
                &[&abstract_method_name],
            );
        }
    }

    // port: TypeCheck#reportInvalidInterfaceMemberDeclaration
    fn report_invalid_interface_member_declaration(
        compiler: &mut AbstractCompiler,
        interface_node: NodeId,
    ) {
        let abstract_method_name = compiler.get_coding_convention().get_abstract_method_name();
        // This is bad i18n style but we don't localize our compiler errors.
        let abstract_method_message = match abstract_method_name {
            Some(name) => format!(", or {name}"),
            None => String::new(),
        };
        Self::report(
            compiler,
            interface_node,
            &INVALID_INTERFACE_MEMBER_DECLARATION,
            &[&abstract_method_message],
        );
    }

    /// Visits a NAME node.
    ///
    /// `t`: The node traversal object that supplies context, such as the scope chain to use in
    /// name lookups as well as error reporting. `n`: The node being visited. Returns whether the
    /// node is typeable or not.
    // port: TypeCheck#visitName
    fn visit_name(
        &mut self,
        compiler: &mut AbstractCompiler,
        ctx: TypeCheckCtx,
        n: NodeId,
        parent: Option<NodeId>,
        existing_ty: Option<TypeId>,
    ) -> bool {
        let parent = parent.expect("NullPointerException");
        let parent_node_type = parent.get_token(compiler);
        // Skip empty function expression names. They don't need a type.
        let is_function_name =
            parent_node_type == Token::FUNCTION && parent.get_first_child(compiler) == Some(n);
        if is_function_name && n.get_string_ref(compiler).is_empty() {
            return false;
        }

        // the compiler's unknown type reporting allows certain names to be untyped if declared
        // but never used in an expression. The associated AST nodes still need to be typed to
        // prevent future passes from crashing, though.
        let mut report_if_missing_type = true;

        // At this stage, we need to determine whether this is a leaf
        // node in an expression (which therefore needs to have a type
        // assigned for it) versus some other decorative node that we
        // can safely ignore.
        if is_function_name
            || matches!(
                parent_node_type,
                Token::CATCH | Token::PARAM_LIST | Token::VAR | Token::LET | Token::CONST
            )
        {
            report_if_missing_type = false;
        } else if matches!(
            parent_node_type,
            Token::FOR_IN | Token::FOR_OF | Token::FOR_AWAIT_OF
        ) && parent.get_first_child(compiler) == Some(n)
        {
            // Not need to type first key in for-in or for-of.
            report_if_missing_type = false;
        }

        if existing_ty.is_none() {
            let mut type_ = Some(self.get_native_type(compiler, UNKNOWN_TYPE));
            // TODO(b/149843534): crash instead of defaulting to '?' when the var is null.
            let name = n.get_string(compiler);
            let var = ctx.scope.get_var(compiler, name);
            if let Some(var) = var {
                type_ = Some(check_not_null!(var.get_type(compiler)));
            }
            self.ensure_typed_with_type(compiler, n, type_);
        }
        report_if_missing_type
    }

    /// Visits the loop variable of a FOR_OF and FOR_AWAIT_OF and verifies the type being
    /// assigned to it.
    // port: TypeCheck#checkForOfTypes
    fn check_for_of_types(
        &mut self,
        compiler: &mut AbstractCompiler,
        ctx: TypeCheckCtx,
        for_of: NodeId,
    ) {
        let mut lhs = for_of.get_first_child(compiler).unwrap();
        let iterable = for_of.get_second_child(compiler).unwrap();
        let iterable_type = self.get_js_type(compiler, iterable);

        let actual_type: TypeId = if for_of.is_for_await_of(compiler) {
            let maybe_type = self
                .validator
                .expect_autoboxes_to_iterable_or_async_iterable(
                    compiler,
                    iterable,
                    iterable_type,
                    "Can only async iterate over a (non-null) Iterable or AsyncIterable type",
                );

            let Some(maybe_type) = maybe_type else {
                // Not iterable or async iterable, error reported by
                // expectAutoboxesToIterableOrAsyncIterable.
                return;
            };

            maybe_type
        } else {
            self.validator.expect_autoboxes_to_iterable(
                compiler,
                iterable,
                iterable_type,
                "Can only iterate over a (non-null) Iterable type",
            );

            {
                // Convert primitives to their wrapper type and remove null/undefined
                // If iterable is a union type, autoboxes each member of the union.
                let (reg, ast) = compiler.get_type_registry_and_ast();
                let iterable_value_template = reg.get_iterable_value_template();
                iterable_type
                    .autobox(reg, ast)
                    .get_template_type_map(reg)
                    .get_resolved_template_type(reg, ast, iterable_value_template)
            }
        };

        if NodeUtil::is_name_declaration(compiler, Some(lhs)) {
            // e.g. get "x" given the VAR in "for (var x of arr) {"
            lhs = lhs.get_first_child(compiler).unwrap();
        }
        if lhs.is_destructuring_lhs(compiler) {
            // e.g. get `[x, y]` given the VAR in `for (var [x, y] of arr) {`
            lhs = lhs.get_first_child(compiler).unwrap();
        }

        let info = lhs.get_jsdoc_info(compiler);
        self.check_can_assign_to_with_scope(
            compiler,
            ctx,
            for_of,
            lhs,
            actual_type,
            info.as_deref(),
            "declared type of for-of loop variable does not match inferred type",
        );
    }

    /// Visits a GETPROP node.
    ///
    /// `t`: The node traversal object that supplies context, such as the scope chain to use in
    /// name lookups as well as error reporting. `n`: The node being visited.
    // port: TypeCheck#visitGetProp
    fn visit_get_prop(
        &mut self,
        compiler: &mut AbstractCompiler,
        ctx: TypeCheckCtx,
        n: NodeId,
        existing_ty: Option<TypeId>,
    ) {
        // obj.prop or obj.method()
        // Lots of types can appear on the left, a call to a void function can
        // never be on the left. getPropertyType will decide what is acceptable
        // and what isn't.
        let obj_node = n.get_first_child(compiler).unwrap();
        let child_type = self.get_js_type(compiler, obj_node);
        let child_flags = self.get_type_check_flags(compiler, child_type);

        if (child_flags & TC_FLAG_IS_DICT) != 0 {
            Self::report(
                compiler,
                n,
                &type_validator::ILLEGAL_PROPERTY_ACCESS,
                &["'.'", "dict"],
            );
        } else {
            let ok = if (child_flags & TC_FLAG_NOT_NULL_OR_UNDEF_OK) != 0 {
                true
            } else {
                let object_type = self.get_native_type(compiler, OBJECT_TYPE);
                self.validator.expect_not_null_or_undefined_in_scope(
                    compiler,
                    ctx.in_global_scope,
                    n,
                    child_type,
                    "No properties on this expression",
                    object_type,
                )
            };
            if ok {
                let prop_type = existing_ty.unwrap_or_else(|| self.get_js_type(compiler, n));
                let (is_abstract_non_ctor, prop_equals_unknown) =
                    if self.cached_unknown_type == Some(prop_type) {
                        (false, true)
                    } else if self.cached_number_type == Some(prop_type)
                        || self.cached_string_type == Some(prop_type)
                        || self.cached_boolean_type == Some(prop_type)
                    {
                        (false, false)
                    } else {
                        let prop_flags = self.get_type_check_flags(compiler, prop_type);
                        let is_abs = (prop_flags & TC_FLAG_IS_ABSTRACT_NON_CTOR) != 0;
                        let eq_unk = (prop_flags & TC_FLAG_IS_UNKNOWN) != 0 && {
                            let unknown = self
                                .cached_unknown_type
                                .unwrap_or_else(|| self.get_native_type(compiler, UNKNOWN_TYPE));
                            let (reg, ast) = compiler.get_type_registry_and_ast();
                            prop_type.equals(reg, ast, unknown)
                        };
                        (is_abs, eq_unk)
                    };
                if is_abstract_non_ctor {
                    self.check_abstract_property_access(compiler, n);
                }
                if prop_equals_unknown {
                    if self.cached_unknown_type == Some(child_type) {
                        if self.strict_missing_props_enabled || self.possible_missing_props_enabled
                        {
                            self.check_property_access_on_unknown(
                                compiler,
                                child_type,
                                n,
                                Some(obj_node),
                            );
                        }
                    } else {
                        self.check_property_access(
                            compiler,
                            child_type,
                            n,
                            prop_type,
                            Some(obj_node),
                        );
                    }
                } else if self.strict_missing_props_enabled
                    && (child_flags & TC_FLAG_IS_UNION) != 0
                    && !Self::is_l_value_get_prop(compiler, n)
                {
                    self.check_property_access_helper(
                        compiler,
                        child_type,
                        n,
                        Some(obj_node),
                        true,
                    );
                }
            }
        }
        if existing_ty.is_none() {
            self.ensure_typed(compiler, n);
        }
    }

    /// Visits a OPTCHAIN_GETPROP node.
    ///
    /// `opt_chain_get_prop`: The node being visited.
    // port: TypeCheck#visitOptChainGetProp
    fn visit_opt_chain_get_prop(
        &mut self,
        compiler: &mut AbstractCompiler,
        opt_chain_get_prop: NodeId,
    ) {
        // obj?.prop
        // Unlike GETPROP, a call to a void function can also be on the lhs for an OPTCHAIN_GETPROP.
        let property = opt_chain_get_prop.get_last_child(compiler).unwrap();
        let obj_node = opt_chain_get_prop.get_first_child(compiler).unwrap();
        let child_type = self.get_js_type(compiler, obj_node);

        let (is_dict, is_unknown) = {
            let (reg, ast) = compiler.get_type_registry_and_ast();
            let is_dict = child_type.is_dict(reg, ast);
            (is_dict, !is_dict && child_type.is_unknown_type(reg, ast))
        };
        if is_dict {
            Self::report(
                compiler,
                property,
                &type_validator::ILLEGAL_PROPERTY_ACCESS,
                &["'?.'", "dict"],
            );
        } else if !is_unknown {
            self.check_property_access_for_get_prop(compiler, opt_chain_get_prop);
        }
        self.ensure_typed(compiler, opt_chain_get_prop);
    }

    // port: TypeCheck#checkPropertyAccessForGetProp
    fn check_property_access_for_get_prop(
        &mut self,
        compiler: &mut AbstractCompiler,
        get_prop: NodeId,
    ) {
        check_argument!(
            get_prop.is_get_prop(compiler) || get_prop.is_opt_chain_get_prop(compiler),
            "%s",
            get_prop.to_string(compiler)
        );
        let obj_node = get_prop.get_first_child(compiler).unwrap();
        let obj_type = self.get_js_type(compiler, obj_node);
        let prop_type = self.get_js_type(compiler, get_prop);

        self.check_abstract_property_access(compiler, get_prop);
        self.check_property_access(compiler, obj_type, get_prop, prop_type, Some(obj_node));
    }

    // port: TypeCheck#checkPropertyAccessForDestructuring
    fn check_property_access_for_destructuring(
        &mut self,
        compiler: &mut AbstractCompiler,
        pattern: NodeId,
        object_type: TypeId,
        string_key: NodeId,
        inferred_prop_type: TypeId,
    ) {
        check_argument!(
            pattern.is_destructuring_pattern(compiler),
            "%s",
            pattern.to_string(compiler)
        );
        check_argument!(
            string_key.is_string_key(compiler),
            "%s",
            string_key.to_string(compiler)
        );

        // Get the object node being destructured when it exists. These cases have an actual node
        // `obj`:
        //   const {a} = obj;
        //   ({a} = obj);
        // while these do not:
        //    for (const {a} of arrayOfObjects) {
        //    const {{a}} = obj;
        let mut obj_node = None;
        let pattern_parent = pattern.get_parent(compiler).unwrap();
        if (pattern_parent.is_assign(compiler) || pattern_parent.is_destructuring_lhs(compiler))
            && pattern.get_next(compiler).is_some()
        {
            obj_node = pattern.get_next(compiler);
        }
        self.check_property_access(
            compiler,
            object_type,
            string_key,
            inferred_prop_type,
            obj_node,
        );
    }

    /// Warns if @abstract methods are dereferenced, with some false negatives
    ///
    /// This method only handles some cases that we are certain are incorrect. e.g. we are lenient
    /// about union types, and we don't track an abstract methods once they are reassigned to new
    /// variables.
    ///
    /// This method's logic is complicated to avoid spurious warnings. Sometimes a reference to
    /// something typed @abstract is okay. For example, don't warn on `this.foo();` in
    /// `/** @abstract * / class Base { /** @abstract * / foo() {} bar() { this.foo(); } }`
    ///
    /// The `this` object with which `Base.prototype.bar` is called must be a concrete subclass of
    /// Base. To avoid false positives, we warn only in the following cases:
    ///
    /// - (a) the function is accessed off `super`
    /// - (b) the function is accessed off a .prototype
    /// - (c) the function is transpiled from a goog.base superclass reference
    // port: TypeCheck#checkAbstractPropertyAccess
    fn check_abstract_property_access(&mut self, compiler: &mut AbstractCompiler, method: NodeId) {
        if NodeUtil::is_lhs_of_assign(compiler, method) {
            // Allow declaring abstract methods. (This assumes they are never re-assigned)
            //   /** @abstract */ Foo.prototype.bar = function() {}
            return;
        }

        let method_js_type = self.get_js_type(compiler, method);
        let reg = compiler.get_type_registry();
        let method_type = method_js_type.to_maybe_function_type(reg);
        let Some(method_type) = method_type else {
            return;
        };
        if !method_type.is_abstract(reg) || method_type.is_constructor(reg) {
            // Ignore non-abstract methods and @abstract constructors. An @abstract constructor is
            // still callable.
            return;
        }
        let display_name = method_type
            .get_display_name(reg)
            .unwrap_or_else(|| "null".to_string());

        let object_node = method.get_first_child(compiler).unwrap();
        if object_node.is_super(compiler) {
            // case (a)
            // `super.foo()` definitely refers to `Superclass.prototype.foo`, not an override.
            // At parse time, `Subclass.prototype` becomes a lower bound for what `super`
            // evaluates to, even if the `this` object changes. So `super` will never resolve to a
            // concrete subclass.
            Self::report(
                compiler,
                method,
                &ABSTRACT_SUPER_METHOD_NOT_USABLE,
                &[&display_name],
            );
        } else if object_node.is_get_prop(compiler) {
            let object_prop = object_node.get_string(compiler);
            if object_prop == "prototype" // case (b), e.g. `Foo.prototype.bar`
                || compiler
                    .get_coding_convention()
                    .is_super_class_reference(&object_prop)
            {
                // case (c)
                Self::report(
                    compiler,
                    method,
                    &ABSTRACT_SUPER_METHOD_NOT_USABLE,
                    &[&display_name],
                );
            }
        }
    }

    /// Emits a warning if we can prove that a property cannot possibly be defined on an object.
    /// Note the difference between JS and a strictly statically typed language: we're checking if
    /// the property *cannot be defined*, whereas a java compiler would check if the property *can
    /// be undefined.
    ///
    /// This method handles property access in both GETPROPs and object destructuring.
    /// Consequentially some of its arguments are optional - the actual object node and the getprop
    /// - while others are required.
    ///
    /// `obj_node`: the actual node representing the object we're accessing. optional because
    /// destructuring accesses MAY not have an actual object node
    // port: TypeCheck#checkPropertyAccess
    fn check_property_access(
        &mut self,
        compiler: &mut AbstractCompiler,
        mut child_type: TypeId,
        prop_node: NodeId,
        prop_type: TypeId,
        obj_node: Option<NodeId>,
    ) {
        let prop_type_is_unknown = self.cached_unknown_type == Some(prop_type) || {
            let unknown = self
                .cached_unknown_type
                .unwrap_or_else(|| self.get_native_type(compiler, UNKNOWN_TYPE));
            let (reg, ast) = compiler.get_type_registry_and_ast();
            prop_type.is_unknown_type(reg, ast) && prop_type.equals(reg, ast, unknown)
        };
        if prop_type_is_unknown {
            let missing_props_any = self.report_missing_properties
                && (self.inexistent_props_enabled
                    || self.strict_missing_props_enabled
                    || self.possible_missing_props_enabled);
            let object_type = {
                let (reg, ast) = compiler.get_type_registry_and_ast();
                child_type = child_type.autobox(reg, ast);
                closure_jstype::object_type::cast(reg, Some(child_type))
            };
            if let Some(object_type) = object_type {
                let is_enum_type = {
                    let reg = compiler.get_type_registry();
                    object_type.to_maybe_enum_type(reg) == Some(object_type)
                };
                // Rust-only (performance divergence): when all missing-property diagnostics are
                // disabled and the receiver is not an enum (which reports INEXISTENT_ENUM_ELEMENT),
                // `check_property_access_helper` returns immediately without side effects, so skip
                // cloning `prop_name` and walking the prototype chain in `has_property`.
                if !missing_props_any && !is_enum_type {
                    return;
                }
                let prop_name = prop_node.get_string(compiler);
                // We special-case object types so that checks on enums can be
                // much stricter, and so that we can use hasProperty (which is much
                // faster in most cases).
                let missing = self.cached_unknown_type == Some(object_type) || {
                    let unknown = self
                        .cached_unknown_type
                        .unwrap_or_else(|| self.get_native_type(compiler, UNKNOWN_TYPE));
                    let (reg, ast) = compiler.get_type_registry_and_ast();
                    !object_type.has_property(reg, ast, StringKey::new(prop_name.clone()))
                        || (object_type.is_unknown_type(reg, ast)
                            && object_type.equals(reg, ast, unknown))
                };
                if missing {
                    if is_enum_type {
                        Self::report(
                            compiler,
                            prop_node,
                            &INEXISTENT_ENUM_ELEMENT,
                            &[&prop_name.to_string()],
                        );
                    } else {
                        self.check_property_access_helper(
                            compiler,
                            object_type,
                            prop_node,
                            obj_node,
                            false,
                        );
                    }
                }
            } else if missing_props_any {
                self.check_property_access_helper(compiler, child_type, prop_node, obj_node, false);
            }
        } else if self.strict_missing_props_enabled
            && child_type.is_union_type(compiler.get_type_registry())
            && NodeUtil::is_normal_or_opt_chain_get_prop(compiler, prop_node)
            && !Self::is_l_value_get_prop(compiler, prop_node)
        {
            // NOTE: strict property assignment checks are done on assignment.
            self.check_property_access_helper(compiler, child_type, prop_node, obj_node, true);
        }
    }

    // port: TypeCheck#isLValueGetProp
    fn is_l_value_get_prop(compiler: &AbstractCompiler, n: NodeId) -> bool {
        let parent = n.get_parent(compiler).unwrap();
        // TODO(b/77597706): this won't work for destructured lvalues
        (NodeUtil::is_update_operator(compiler, parent)
            || NodeUtil::is_assignment_op(compiler, parent))
            && parent.get_first_child(compiler) == Some(n)
    }

    /// Rust-only (performance divergence): fast path for `GETPROP` when both receiver and property
    /// types are exact `UNKNOWN_TYPE`, memoizing `can_property_be_defined(UNKNOWN_TYPE, name)`
    /// without cloning `JsString` on cache hits.
    fn check_property_access_on_unknown(
        &mut self,
        compiler: &mut AbstractCompiler,
        unknown_type: TypeId,
        prop_node: NodeId,
        obj_node: Option<NodeId>,
    ) {
        if !self.report_missing_properties
            || (!self.strict_missing_props_enabled && !self.possible_missing_props_enabled)
            || Self::allow_strict_property_access_on_node(compiler, prop_node)
        {
            return;
        }
        let kind = self.lookup_unknown_prop_defined(compiler, unknown_type, prop_node);
        if kind != PropDefinitionKind::UNKNOWN {
            return;
        }
        let strict_report = Self::is_q_name_assignment_target(compiler, prop_node)
            || Self::allow_loose_property_access_on_node(compiler, prop_node);
        self.report_missing_property(
            compiler,
            obj_node,
            unknown_type,
            prop_node,
            kind,
            strict_report,
        );
    }

    /// Rust-only (performance divergence): cached `can_property_be_defined(UNKNOWN_TYPE, name)`
    /// invalidated whenever `JSTypeRegistry::property_registration_epoch()` advances.
    fn lookup_unknown_prop_defined(
        &mut self,
        compiler: &mut AbstractCompiler,
        unknown_type: TypeId,
        prop_node: NodeId,
    ) -> PropDefinitionKind {
        let epoch = compiler.get_type_registry().property_registration_epoch();
        if epoch != self.unknown_prop_cache_epoch {
            self.unknown_prop_defined_cache.clear();
            self.unknown_prop_cache_epoch = epoch;
        }
        if let Some(&kind) = self
            .unknown_prop_defined_cache
            .get(prop_node.get_string_ref(compiler))
        {
            return kind;
        }
        let prop_name = prop_node.get_string(compiler);
        let kind = {
            let (reg, ast) = compiler.get_type_registry_and_ast();
            reg.can_property_be_defined(ast, unknown_type, prop_name.clone())
        };
        self.unknown_prop_defined_cache.insert(prop_name, kind);
        kind
    }

    /// `strict_check`: Whether this is a check that is only performed when "strict missing
    /// properties" checks are enabled.
    // port: TypeCheck#checkPropertyAccessHelper
    fn check_property_access_helper(
        &mut self,
        compiler: &mut AbstractCompiler,
        object_type: TypeId,
        prop_node: NodeId,
        obj_node: Option<NodeId>,
        strict_check: bool,
    ) {
        let is_getprop = NodeUtil::is_normal_or_opt_chain_get_prop(compiler, prop_node);
        let obj_flags = self.get_type_check_flags(compiler, object_type);

        if !self.report_missing_properties
            || (strict_check && !self.strict_missing_props_enabled)
            || (!self.inexistent_props_enabled
                && !self.strict_missing_props_enabled
                && !self.possible_missing_props_enabled)
            || (obj_flags & TC_FLAG_IS_EMPTY) != 0
            || ((obj_flags & TC_FLAG_IS_LOW_CONFIDENCE) != 0
                && !self.strict_missing_props_enabled
                && !self.possible_missing_props_enabled)
            || (is_getprop && Self::allow_strict_property_access_on_node(compiler, prop_node))
        {
            return;
        }

        let is_struct = (obj_flags & TC_FLAG_IS_STRUCT) != 0;
        let loose_property_declaration =
            !is_struct && is_getprop && Self::is_q_name_assignment_target(compiler, prop_node);
        // always false for destructuring
        let maybe_prop_existence_check = !is_struct
            && is_getprop
            && Self::allow_loose_property_access_on_node(compiler, prop_node);
        // Rust-only (performance divergence): if `strict_report` is already unconditionally true
        // and all `STRICT_INEXISTENT_*` diagnostics are guaranteed `OFF`, skip `can_property_be_defined`
        // and `report_missing_property` completely.
        if !self.strict_missing_props_enabled
            && (loose_property_declaration || maybe_prop_existence_check)
        {
            return;
        }

        let is_unknown_type = (obj_flags & TC_FLAG_IS_UNKNOWN) != 0;
        let kind = if self.is_cached_unknown(object_type) {
            self.lookup_unknown_prop_defined(compiler, object_type, prop_node)
        } else {
            let prop_name = prop_node.get_string(compiler);
            let (reg, ast) = compiler.get_type_registry_and_ast();
            reg.can_property_be_defined(ast, object_type, prop_name)
        };
        if kind == PropDefinitionKind::KNOWN {
            return;
        }
        // If the property definition is known, but only loosely associated,
        // only report a "strict error" which can be optional as code is migrated.
        let is_loosely_associated =
            kind == PropDefinitionKind::LOOSE || kind == PropDefinitionKind::LOOSE_UNION;
        if is_loosely_associated && (is_unknown_type || !self.strict_missing_props_enabled) {
            // We still don't want to report this.
            return;
        }

        // Traditionally, we would not report a warning for "loose" properties, but we want to be
        // able to be more strict, so introduce an optional warning.
        let strict_report = strict_check
            || is_loosely_associated
            || loose_property_declaration
            || maybe_prop_existence_check;
        if strict_report && !self.strict_missing_props_enabled {
            return;
        }

        self.report_missing_property(
            compiler,
            obj_node,
            object_type,
            prop_node,
            kind,
            strict_report,
        );
    }

    // port: TypeCheck#reportMissingProperty
    fn report_missing_property(
        &mut self,
        compiler: &mut AbstractCompiler,
        obj_node: Option<NodeId>,
        object_type: TypeId,
        prop_node: NodeId,
        kind: PropDefinitionKind,
        strict_report: bool,
    ) {
        let prop_name = prop_node.get_string(compiler);

        let object_native = self.get_native_type(compiler, OBJECT_TYPE);
        let low_confidence = {
            let (reg, ast) = compiler.get_type_registry_and_ast();
            let is_object_type = object_type.equals(reg, ast, object_native);
            object_type.is_unknown_type(reg, ast) || object_type.is_all_type(reg) || is_object_type
        };

        let is_known_to_union_member = kind == PropDefinitionKind::LOOSE_UNION;

        let mut pair = None;
        if !low_confidence && !is_known_to_union_member {
            pair = Self::get_closest_property_suggestion(
                object_type,
                &prop_name,
                (prop_name.length() as i32 - 1) / 4,
            );
        }
        let object_name = {
            let (reg, ast) = compiler.get_type_registry_and_ast();
            match obj_node {
                Some(obj_node) => reg.get_readable_type_name(ast, obj_node),
                None => object_type.to_string(reg, ast),
            }
        };
        if let Some(pair) = pair {
            let report_type = if strict_report {
                &STRICT_INEXISTENT_PROPERTY_WITH_SUGGESTION
            } else {
                &INEXISTENT_PROPERTY_WITH_SUGGESTION
            };
            Self::report(
                compiler,
                prop_node,
                report_type,
                &[&prop_name.to_string(), &object_name, &pair.suggestion],
            );
        } else {
            let report_type = if strict_report {
                if is_known_to_union_member {
                    &STRICT_INEXISTENT_UNION_PROPERTY
                } else {
                    &STRICT_INEXISTENT_PROPERTY
                }
            } else if low_confidence {
                &POSSIBLE_INEXISTENT_PROPERTY
            } else {
                &INEXISTENT_PROPERTY
            };
            Self::report(
                compiler,
                prop_node,
                report_type,
                &[&prop_name.to_string(), &object_name],
            );
        }
    }

    // port: TypeCheck#allowStrictPropertyAccessOnNode
    fn allow_strict_property_access_on_node(compiler: &AbstractCompiler, n: NodeId) -> bool {
        n.get_parent(compiler).unwrap().is_type_of(compiler)
    }

    /// Checks whether a property access is either (1) a stub declaration, or (2) a property
    /// presence or absence test.
    ///
    /// Presence and absence are both allowed here because both are valid for conditional use of a
    /// property (e.g. `if (x.y != null) use(x.y);` but also the opposite, `if (x.y == null)
    /// return; use(x.y);`).
    // port: TypeCheck#allowLoosePropertyAccessOnNode
    fn allow_loose_property_access_on_node(compiler: &AbstractCompiler, n: NodeId) -> bool {
        let parent = n.get_parent(compiler).unwrap();
        NodeUtil::is_property_test(compiler, n)
            || NodeUtil::is_property_absence_test(compiler, n)
            // Stub property declaration
            || (n.is_qualified_name(compiler) && parent.is_expr_result(compiler))
    }

    // port: TypeCheck#isQNameAssignmentTarget
    fn is_q_name_assignment_target(compiler: &AbstractCompiler, n: NodeId) -> bool {
        let parent = n.get_parent(compiler).unwrap();
        n.is_qualified_name(compiler)
            && parent.is_assign(compiler)
            && parent.get_first_child(compiler) == Some(n)
    }

    // port: TypeCheck#getClosestPropertySuggestion
    fn get_closest_property_suggestion(
        object_type: TypeId,
        prop_name: &JsString,
        max_distance: i32,
    ) -> Option<SuggestionPair> {
        let _ = (object_type, prop_name, max_distance);
        None
    }

    /// Visits a GETELEM node.
    ///
    /// `n`: The node being visited.
    // port: TypeCheck#visitGetElem
    fn visit_get_elem(&mut self, compiler: &mut AbstractCompiler, n: NodeId) {
        let first = n.get_first_child(compiler).unwrap();
        let last = n.get_last_child(compiler).unwrap();
        let obj_type = self.get_js_type(compiler, first);
        let index_type = self.get_js_type(compiler, last);
        self.validator
            .expect_index_match(compiler, n, obj_type, index_type);
        self.ensure_typed(compiler, n);
    }

    /// Visits a OPTCHAIN_GETELEM node.
    ///
    /// `opt_chain_get_elem`: The node being visited.
    // port: TypeCheck#visitOptChainGetElem
    fn visit_opt_chain_get_elem(
        &mut self,
        compiler: &mut AbstractCompiler,
        opt_chain_get_elem: NodeId,
    ) {
        let obj = opt_chain_get_elem.get_first_child(compiler).unwrap();
        let obj_type = self.get_js_type(compiler, obj);
        let reg = compiler.get_type_registry();
        if obj_type.is_null_type(reg) || obj_type.is_void_type(reg) {
            // no error reported when conditionally checking a null or void lhs object.
            // e.g. `a?.[b]` should not report if `a` is null`
            self.ensure_typed_native(compiler, opt_chain_get_elem, VOID_TYPE);
        } else {
            self.visit_get_elem(compiler, opt_chain_get_elem);
        }
    }

    /// Visits a VAR node.
    ///
    /// `t`: The node traversal object that supplies context, such as the scope chain to use in
    /// name lookups as well as error reporting. `n`: The node being visited.
    // port: TypeCheck#visitVar
    fn visit_var(&mut self, compiler: &mut AbstractCompiler, ctx: TypeCheckCtx, n: NodeId) {
        // Handle var declarations in for-of loops separately from regular var declarations.
        let n_parent = n.get_parent(compiler).unwrap();
        if n_parent.is_for_of(compiler)
            || n_parent.is_for_in(compiler)
            || n_parent.is_for_await_of(compiler)
        {
            return;
        }

        // TODO(nicksantos): Fix this so that the doc info always shows up
        // on the NAME node. We probably want to wait for the parser
        // merge to fix this.
        let var_info = if n.has_one_child(compiler) {
            n.get_jsdoc_info(compiler)
        } else {
            None
        };
        let mut child = n.get_first_child(compiler);
        while let Some(c) = child {
            if c.is_name(compiler) {
                let value = c.get_first_child(compiler);

                if let Some(value) = value {
                    let value_type = self.get_js_type(compiler, value);
                    let mut info = c.get_jsdoc_info(compiler);
                    if info.is_none() {
                        info = var_info.clone();
                    }

                    self.check_enum_alias(compiler, ctx, info.as_deref(), value_type, value);
                    self.check_can_assign_to_with_scope(
                        compiler,
                        ctx,
                        value,
                        c,
                        value_type,
                        info.as_deref(),
                        "initializing variable",
                    );
                }
            } else {
                check_state!(
                    c.is_destructuring_lhs(compiler),
                    "%s",
                    c.to_string(compiler)
                );
                let name = c.get_first_child(compiler).unwrap();
                let value = c.get_second_child(compiler).unwrap();
                let value_type = self.get_js_type(compiler, value);
                self.check_can_assign_to_with_scope(
                    compiler,
                    ctx,
                    c,
                    name,
                    value_type,
                    /* info= */ None,
                    "initializing variable",
                );
            }
            child = c.get_next(compiler);
        }
    }

    /// Visits a NEW node.
    // port: TypeCheck#visitNew
    fn visit_new(&mut self, compiler: &mut AbstractCompiler, n: NodeId) {
        let constructor = n.get_first_child(compiler).unwrap();
        let constructor_type = self.get_js_type(compiler, constructor);
        let (type_, not_a_constructor) = {
            let (reg, ast) = compiler.get_type_registry_and_ast();
            let type_ = constructor_type.restrict_by_not_null_or_undefined(reg, ast);
            let symbol_ctor = reg.get_native_type(SYMBOL_OBJECT_FUNCTION_TYPE);
            let bigint_ctor = reg.get_native_type(BIGINT_OBJECT_FUNCTION_TYPE);
            let not_a_constructor = !Self::could_be_a_constructor(reg, ast, type_)
                || type_.equals(reg, ast, symbol_ctor)
                || type_.equals(reg, ast, bigint_ctor);
            (type_, not_a_constructor)
        };
        if not_a_constructor {
            let type_string = Self::type_to_string(compiler, type_);
            Self::report(compiler, n, &NOT_A_CONSTRUCTOR, &[&type_string]);
            self.ensure_typed(compiler, n);
            return;
        }

        let reg = compiler.get_type_registry();
        let fn_type = type_.to_maybe_function_type(reg);
        if let Some(fn_type) = fn_type.filter(|f| f.has_instance_type(reg)) {
            if fn_type.is_abstract(compiler.get_type_registry()) {
                Self::report(compiler, n, &INSTANTIATE_ABSTRACT_CLASS, &[]);
            }

            self.visit_argument_list(compiler, n, fn_type);

            let obj_type = FunctionType::get_instance_type(fn_type, compiler.get_type_registry());
            let instance = match obj_type {
                Some(obj_type) => obj_type,
                None => self.get_native_type(compiler, UNKNOWN_TYPE),
            };
            self.ensure_typed_with_type(compiler, n, Some(instance));
        } else {
            self.ensure_typed(compiler, n);
        }
    }

    // port: TypeCheck#couldBeAConstructor
    fn could_be_a_constructor(reg: &mut JSTypeRegistry, ast: &Ast, type_: TypeId) -> bool {
        type_.is_constructor(reg) || type_.is_empty_type(reg) || type_.is_unknown_type(reg, ast)
    }

    /// Check whether there's any property conflict for a particular super interface
    ///
    /// `n`: The node being visited. `function_name`: The function name being checked.
    /// `properties`: The property names in the super interfaces that have been visited.
    /// `current_properties`: The property names in the super interface that have been visited.
    /// `interface_type`: The super interface that is being visited.
    // port: TypeCheck#checkInterfaceConflictProperties
    fn check_interface_conflict_properties(
        &mut self,
        compiler: &mut AbstractCompiler,
        n: NodeId,
        function_name: &str,
        properties: &PropertyKeyMap,
        current_properties: &mut PropertyKeyMap,
        interface_type: TypeId,
    ) {
        let current_property_names: Vec<PropertyKey> = {
            let (reg, ast) = compiler.get_type_registry_and_ast();
            let implicit_proto = interface_type.get_implicit_prototype(reg, ast);
            match implicit_proto {
                // This can be the case if interfaceType is proxy to a non-existent
                // object (which is a bad type annotation, but shouldn't crash).
                None => Vec::new(),
                Some(implicit_proto) => implicit_proto.get_own_property_keys(reg),
            }
        };
        for name in current_property_names {
            let o_type = properties.get(&name);
            current_properties.put(name.clone(), interface_type);
            if let Some(o_type) = o_type {
                let compatible = {
                    let (reg, ast) = compiler.get_type_registry_and_ast();
                    let this_prop_type = interface_type.get_property_type(reg, ast, name.clone());
                    let o_prop_type = o_type.get_property_type(reg, ast, name.clone());
                    this_prop_type.is_subtype_of_with_mode(
                        reg,
                        ast,
                        o_prop_type,
                        self.subtyping_mode,
                    ) || o_prop_type.is_subtype_of_with_mode(
                        reg,
                        ast,
                        this_prop_type,
                        self.subtyping_mode,
                    ) || (this_prop_type.is_function_type(reg)
                        && o_prop_type.is_function_type(reg)
                        && {
                            let this_fn = this_prop_type.to_maybe_function_type(reg).unwrap();
                            let o_fn = o_prop_type.to_maybe_function_type(reg).unwrap();
                            this_fn.has_equal_call_type(reg, ast, o_fn)
                        })
                };
                if compatible {
                    continue;
                }
                let human_readable_name = name
                    .human_readable_name(compiler.get_type_registry())
                    .to_string();
                let o_type_string = Self::type_to_string(compiler, o_type);
                let interface_type_string = Self::type_to_string(compiler, interface_type);
                let error = JSError::make(
                    compiler,
                    n,
                    &INCOMPATIBLE_EXTENDED_PROPERTY_TYPE,
                    &[
                        function_name,
                        &human_readable_name,
                        &o_type_string,
                        &interface_type_string,
                    ],
                );
                compiler.report(error);
            }
        }
        let extended = {
            let (reg, ast) = compiler.get_type_registry_and_ast();
            interface_type.get_ctor_extended_interfaces(reg, ast)
        };
        for i_type in extended {
            self.check_interface_conflict_properties(
                compiler,
                n,
                function_name,
                properties,
                current_properties,
                i_type,
            );
        }
    }

    /// Rust-only: `JSType.toMaybeFunctionType(n.getJSType())` followed by a dereference (Java
    /// throws NullPointerException when it is null).
    fn to_maybe_function_type_of_node(compiler: &mut AbstractCompiler, n: NodeId) -> TypeId {
        let type_ = n.get_jstype(compiler);
        type_
            .and_then(|t| t.to_maybe_function_type(compiler.get_type_registry()))
            .expect("NullPointerException")
    }

    /// Visits a `Token::FUNCTION` node.
    ///
    /// `n`: The node being visited.
    // port: TypeCheck#visitFunction
    fn visit_function(&mut self, compiler: &mut AbstractCompiler, n: NodeId) {
        if NodeUtil::is_es6_constructor(compiler, n) {
            return; // These will be checked via the CLASS node.
        }

        let function_type = Self::to_maybe_function_type_of_node(compiler, n);
        if self.is_known_good_nominal_type(compiler, n, function_type) {
            return;
        }
        let reg = compiler.get_type_registry();
        if function_type.is_constructor(reg) {
            self.check_constructor(compiler, n, function_type);
        } else if function_type.is_interface(reg) {
            self.check_interface(compiler, n, function_type);
        } else if n.is_async_generator_function(compiler) {
            // An async generator function must return a AsyncGenerator or supertype of
            // AsyncGenerator
            let return_type = function_type.get_return_type(compiler.get_type_registry());
            self.validator.expect_async_generator_supertype(
                compiler,
                n,
                return_type,
                "An async generator function must return a (supertype of) AsyncGenerator",
            );
        } else if n.is_generator_function(compiler) {
            // A generator function must return a Generator or supertype of Generator
            let return_type = function_type.get_return_type(compiler.get_type_registry());
            self.validator.expect_generator_supertype(
                compiler,
                n,
                return_type,
                "A generator function must return a (supertype of) Generator",
            );
        } else if n.is_async_function(compiler) {
            // An async function must return a Promise or supertype of Promise
            let return_type = function_type.get_return_type(compiler.get_type_registry());
            self.validator
                .expect_valid_async_return_type(compiler, n, return_type);
        }
    }

    /// Visits a CLASS node.
    // port: TypeCheck#visitClass
    fn visit_class(&mut self, compiler: &mut AbstractCompiler, n: NodeId) {
        let function_type = Self::to_maybe_function_type_of_node(compiler, n);
        let extends_clause = n.get_second_child(compiler).unwrap();
        if !extends_clause.is_empty(compiler) {
            // Ensure that the `extends` clause is actually a constructor or interface.  If it is,
            // but it's the wrong one then checkConstructor or checkInterface will warn.
            let super_type = extends_clause
                .get_jstype(compiler)
                .expect("NullPointerException");
            let reg = compiler.get_type_registry();
            if super_type.is_constructor(reg) || super_type.is_interface(reg) {
                let super_ctor = super_type.to_maybe_function_type(reg);
                self.validator
                    .expect_extends(compiler, n, function_type, super_ctor);
            } else if !{
                let (reg, ast) = compiler.get_type_registry_and_ast();
                super_type.is_unknown_type(reg, ast)
            } {
                // Only give this error for supertypes *known* to be wrong - unresolved types are
                // OK here.
                let kind = if function_type.is_constructor(compiler.get_type_registry()) {
                    "constructor"
                } else {
                    "interface"
                };
                let best_name = Self::get_best_function_name(compiler, n);
                let error =
                    JSError::make(compiler, n, &CONFLICTING_EXTENDED_TYPE, &[kind, &best_name]);
                compiler.report(error);
            }
        }
        let reg = compiler.get_type_registry();
        if function_type.is_constructor(reg) {
            self.check_constructor(compiler, n, function_type);
        } else if function_type.is_interface(reg) {
            self.check_interface(compiler, n, function_type);
        } else {
            panic!(
                "IllegalStateException: CLASS node's type must be either constructor or interface: {}",
                Self::type_to_string(compiler, function_type)
            );
        }
    }

    /// Checks a constructor, which may be either an ES5-style FUNCTION node, or a CLASS node.
    // port: TypeCheck#checkConstructor
    fn check_constructor(
        &mut self,
        compiler: &mut AbstractCompiler,
        n: NodeId,
        function_type: TypeId,
    ) {
        let object_function_type = self.get_native_type(compiler, OBJECT_FUNCTION_TYPE);
        let (base_constructor, extends_interface) = {
            let (reg, ast) = compiler.get_type_registry_and_ast();
            let base_constructor = function_type.get_super_class_constructor(reg, ast);
            let equals_object_function =
                base_constructor.is_some_and(|b| b.equals(reg, ast, object_function_type));
            let extends_interface =
                !equals_object_function && base_constructor.is_some_and(|b| b.is_interface(reg));
            (base_constructor, extends_interface)
        };
        if extends_interface {
            // Warn if a class extends an interface.
            let best_name = Self::get_best_function_name(compiler, n);
            let error = JSError::make(
                compiler,
                n,
                &CONFLICTING_EXTENDED_TYPE,
                &["constructor", &best_name],
            );
            compiler.report(error);
        } else {
            let (reg, ast) = compiler.get_type_registry_and_ast();
            if n.is_function(ast)
                && base_constructor.is_some_and(|b| {
                    FunctionType::get_source(b, reg).is_some_and(|s| s.is_class(ast))
                })
                && !FunctionType::get_source(function_type, reg)
                    .expect("NullPointerException")
                    .is_class(ast)
            {
                let base_constructor = base_constructor.unwrap();
                // Warn if an ES5 class extends an ES6 class.
                let function_name = function_type
                    .get_display_name(reg)
                    .unwrap_or_else(|| "null".to_string());
                let base_name = base_constructor
                    .get_display_name(reg)
                    .unwrap_or_else(|| "null".to_string());
                let error = JSError::make(
                    compiler,
                    n,
                    &ES5_CLASS_EXTENDING_ES6_CLASS,
                    &[&function_name, &base_name],
                );
                compiler.report(error);
            }
            if let Some(base_constructor) = base_constructor {
                Self::check_struct_dict_subtyping(compiler, n, function_type, base_constructor);
            }

            // Warn if any @implemented types are not interfaces or if there are any duplicates
            let mut already_seen_interfaces: Vec<TypeId> = Vec::new();

            let own_implemented =
                function_type.get_own_implemented_interfaces(compiler.get_type_registry());
            for mut base_interface in own_implemented {
                let mut bad_implemented_type = false;
                let reg = compiler.get_type_registry();
                let base_interface_obj =
                    closure_jstype::object_type::cast(reg, Some(base_interface));
                if let Some(base_interface_obj) = base_interface_obj {
                    let interface_constructor = base_interface_obj.get_constructor(reg);
                    if interface_constructor.is_some_and(|c| !c.is_interface(reg)) {
                        bad_implemented_type = true;
                    }
                } else {
                    bad_implemented_type = true;
                }
                if bad_implemented_type {
                    let best_name = Self::get_best_function_name(compiler, n);
                    Self::report(compiler, n, &BAD_IMPLEMENTED_TYPE, &[&best_name]);
                }
                // Disallow implementing both `Foo<string>` and `Foo<number>`, for example.
                base_interface = Self::normalize_templatized_type(compiler, base_interface);
                let already_seen = {
                    let (reg, ast) = compiler.get_type_registry_and_ast();
                    already_seen_interfaces
                        .iter()
                        .any(|&seen| seen.equals(reg, ast, base_interface))
                };
                if already_seen {
                    let type_string = Self::type_to_string(compiler, base_interface);
                    Self::report(
                        compiler,
                        n,
                        &SAME_INTERFACE_MULTIPLE_IMPLEMENTS,
                        &[&type_string],
                    );
                } else {
                    already_seen_interfaces.push(base_interface);
                }
            }
            // check properties
            self.validator
                .expect_all_interface_properties(compiler, n, function_type);
            if !function_type.is_abstract(compiler.get_type_registry()) {
                self.validator
                    .expect_abstract_methods_implemented(compiler, n, function_type);
            }
        }
    }

    /// Normalizes `Foo<string>` to just `Foo` and is the identify function for other types
    // port: TypeCheck#normalizeTemplatizedType
    fn normalize_templatized_type(
        compiler: &mut AbstractCompiler,
        maybe_templatized_type: TypeId,
    ) -> TypeId {
        let reg = compiler.get_type_registry();
        if !maybe_templatized_type.is_templatized_type(reg) {
            return maybe_templatized_type;
        }
        maybe_templatized_type
            .to_maybe_templatized_type(reg)
            .unwrap()
            .get_raw_type(reg)
    }

    // port: TypeCheck#checkStructDictSubtyping
    fn check_struct_dict_subtyping(
        compiler: &mut AbstractCompiler,
        n: NodeId,
        subtype: TypeId,
        supertype: TypeId,
    ) {
        let (reg, ast) = compiler.get_type_registry_and_ast();
        let diagnostic = if subtype.makes_dicts(reg, ast) && supertype.makes_structs(reg, ast) {
            Some(&DICT_EXTEND_STRUCT_TYPE)
        } else if subtype.makes_structs(reg, ast) && supertype.makes_dicts(reg, ast) {
            Some(&STRUCT_EXTEND_DICT_TYPE)
        } else {
            None
        };
        if let Some(diagnostic) = diagnostic {
            let subtype_name = subtype
                .get_display_name(reg)
                .unwrap_or_else(|| "null".to_string());
            let supertype_name = supertype
                .get_display_name(reg)
                .unwrap_or_else(|| "null".to_string());
            let error = JSError::make(compiler, n, diagnostic, &[&subtype_name, &supertype_name]);
            compiler.report(error);
        }
    }

    /// Checks an interface, which may be either an ES5-style FUNCTION node, or a CLASS node.
    // port: TypeCheck#checkInterface
    fn check_interface(
        &mut self,
        compiler: &mut AbstractCompiler,
        n: NodeId,
        function_type: TypeId,
    ) {
        // Interface must extend only interfaces
        let extended = function_type.get_extended_interfaces(compiler.get_type_registry());
        for ext_interface in &extended {
            let reg = compiler.get_type_registry();
            let ctor = ext_interface.get_constructor(reg);
            if ctor.is_some_and(|c| !c.is_interface(reg)) {
                let best_name = Self::get_best_function_name(compiler, n);
                let error = JSError::make(
                    compiler,
                    n,
                    &CONFLICTING_EXTENDED_TYPE,
                    &["interface", &best_name],
                );
                compiler.report(error);
            }
        }

        // Check whether the extended interfaces have any conflicts
        if function_type.get_extended_interfaces_count(compiler.get_type_registry()) > 1 {
            // Only check when extending more than one interfaces
            let mut properties = PropertyKeyMap::default();
            let mut current_properties = PropertyKeyMap::default();
            for interface_type in
                function_type.get_extended_interfaces(compiler.get_type_registry())
            {
                current_properties.clear();
                let best_name = Self::get_best_function_name(compiler, n);
                self.check_interface_conflict_properties(
                    compiler,
                    n,
                    &best_name,
                    &properties,
                    &mut current_properties,
                    interface_type,
                );
                properties.put_all(&current_properties);
            }
        }

        let loop_path = {
            let (reg, ast) = compiler.get_type_registry_and_ast();
            function_type.check_extends_loop(reg, ast)
        };
        if let Some(loop_path) = loop_path {
            let reg = compiler.get_type_registry();
            let display_name = |t: TypeId| {
                t.get_display_name(reg)
                    .unwrap_or_else(|| "null".to_string())
            };
            let str_path = loop_path
                .iter()
                .map(|&t| display_name(t))
                .collect::<Vec<_>>()
                .join(" -> ");
            let first = display_name(loop_path[0]);
            let error = JSError::make(compiler, n, &INTERFACE_EXTENDS_LOOP, &[&first, &str_path]);
            compiler.report(error);
        }

        self.validator
            .expect_all_interface_properties(compiler, n, function_type);
    }

    // port: TypeCheck#getBestFunctionName
    fn get_best_function_name(compiler: &AbstractCompiler, n: NodeId) -> String {
        check_state!(n.is_class(compiler) || n.is_function(compiler));
        let name =
            NodeUtil::get_best_l_value_name(compiler, NodeUtil::get_best_l_value(compiler, n));
        match name {
            Some(name) => name.to_string(),
            None => format!(
                "<anonymous@{}:{}>",
                n.get_source_file_name(compiler)
                    .unwrap_or_else(|| "null".to_string()),
                n.get_lineno(compiler)
            ),
        }
    }

    /// Validate class-defining calls. Because JS has no 'native' syntax for defining classes, we
    /// need to do this manually.
    // port: TypeCheck#checkCallConventions
    fn check_call_conventions(
        &mut self,
        compiler: &mut AbstractCompiler,
        ctx: TypeCheckCtx,
        n: NodeId,
    ) {
        let relationship = compiler
            .get_coding_convention()
            .get_classes_defined_by_call(&compiler.ast, n);
        let Some(relationship) = relationship else {
            return;
        };
        let scope = ctx.scope;
        let super_class = Self::lookup_qualified_name(
            compiler,
            scope,
            &QualifiedName::of(relationship.superclass_name.clone()),
        );
        let super_class_instance_type = {
            let (reg, ast) = compiler.get_type_registry_and_ast();
            TypeValidator::get_instance_of_ctor(reg, ast, super_class)
        };
        let sub_class = Self::lookup_qualified_name(
            compiler,
            scope,
            &QualifiedName::of(relationship.subclass_name.clone()),
        );
        let sub_class_instance = {
            let (reg, ast) = compiler.get_type_registry_and_ast();
            TypeValidator::get_instance_of_ctor(reg, ast, sub_class)
        };
        let (reg, ast) = compiler.get_type_registry_and_ast();
        if relationship.r#type == SubclassType::INHERITS
            && super_class_instance_type.is_some_and(|s| !s.is_empty_type(reg))
            && sub_class_instance.is_some_and(|s| !s.is_empty_type(reg))
        {
            let first = n.get_first_child(ast).unwrap();
            if first.is_qualified_name(ast)
                && GOOG_INHERITS.matches(ast, first)
                && sub_class
                    .expect("NullPointerException")
                    .to_maybe_function_type(reg)
                    .and_then(|f| FunctionType::get_source(f, reg))
                    .is_some_and(|s| s.is_class(ast))
            {
                let error = JSError::make(
                    compiler,
                    n,
                    &ES6_CLASS_EXTENDING_CLASS_WITH_GOOG_INHERITS,
                    &[],
                );
                compiler.report(error);
            }
            self.validator.expect_super_type(
                compiler,
                n,
                super_class_instance_type.unwrap(),
                sub_class_instance.unwrap(),
            );
        }
    }

    /// Rust-only: `scope.lookupQualifiedName(qname)` on a TypedScope (StaticTypedScope default
    /// method), run on the scope's canonical registry view.
    fn lookup_qualified_name(
        compiler: &mut AbstractCompiler,
        scope: TypedScope,
        qname: &QualifiedName,
    ) -> Option<TypeId> {
        // Java's first `getSlot(qname.join())` creates the implicit `this`/`super`/`arguments` var
        // of the scope that makes it (AbstractScope#getOwnImplicitSlot, computeIfAbsent); the
        // read-only view only finds implicit vars that already exist, so make them here first.
        let joined = qname.join(compiler);
        let _ = scope.get_slot(compiler, joined);
        let view = scope.as_static_typed_scope(compiler);
        let (reg, ast) = compiler.get_type_registry_and_ast();
        view.lookup_qualified_name(reg, ast, qname)
    }

    /// Visits a CALL node.
    ///
    /// `t`: The node traversal object that supplies context, such as the scope chain to use in
    /// name lookups as well as error reporting. `n`: The node being visited.
    // port: TypeCheck#visitCall
    fn visit_call(&mut self, compiler: &mut AbstractCompiler, ctx: TypeCheckCtx, n: NodeId) {
        self.check_call_conventions(compiler, ctx, n);

        let child = n.get_first_child(compiler).unwrap();
        let child_js_type = self.get_js_type(compiler, child);
        if self.is_cached_unknown(child_js_type) {
            self.ensure_typed(compiler, n);
            return;
        }
        let (child_type, can_be_called, is_fn) = {
            let (reg, ast) = compiler.get_type_registry_and_ast();
            // Rust-only (performance divergence): concrete `FunctionType` is already non-null
            // and callable, avoiding `restrict_by_not_null_or_undefined` + `can_be_called`.
            if child_js_type.get_type_class(reg)
                == closure_jstype::js_type_class::JSTypeClass::FUNCTION
            {
                (child_js_type, true, true)
            } else {
                let child_type = child_js_type.restrict_by_not_null_or_undefined(reg, ast);
                let callable = child_type.can_be_called(reg, ast);
                let is_fn = callable && child_type.is_function_type(reg);
                (child_type, callable, is_fn)
            }
        };

        if !can_be_called {
            let type_string = Self::type_to_string(compiler, child_type);
            Self::report(compiler, n, &NOT_CALLABLE, &[&type_string]);
            self.ensure_typed(compiler, n);
            return;
        }

        // A couple of types can be called as if they were functions.
        // If it is a function type, then validate parameters.
        if is_fn {
            let function_type = child_type
                .to_maybe_function_type(compiler.get_type_registry())
                .unwrap();

            // Non-native constructors should not be called directly
            // unless they specify a return type
            let constructor_not_callable = {
                let (reg, ast) = compiler.get_type_registry_and_ast();
                function_type.is_constructor(reg)
                    && !function_type.is_native_object_type(reg)
                    && (function_type.get_return_type(reg).is_unknown_type(reg, ast)
                        || function_type.get_return_type(reg).is_void_type(reg))
                    && !n.get_first_child(ast).unwrap().is_super(ast)
            };
            if constructor_not_callable {
                let type_string = Self::type_to_string(compiler, child_type);
                Self::report(compiler, n, &CONSTRUCTOR_NOT_CALLABLE, &[&type_string]);
            }

            // Functions with explicit 'this' types must be called in a GETPROP or GETELEM.
            if function_type.is_ordinary_function(compiler.get_type_registry())
                && !NodeUtil::is_normal_or_opt_chain_get(compiler, child)
            {
                let allowed = {
                    let (reg, ast) = compiler.get_type_registry_and_ast();
                    let receiver_type = function_type
                        .get_type_of_this(reg)
                        .expect("NullPointerException");
                    receiver_type.is_unknown_type(reg, ast)
                        || receiver_type.is_all_type(reg)
                        || receiver_type.is_void_type(reg)
                        || (receiver_type.is_object_type(reg, ast)
                            && receiver_type
                                .to_object_type(reg)
                                .unwrap()
                                .is_native_object_type(reg))
                };
                if allowed {
                    // Allow these special cases.
                } else {
                    let type_string = Self::type_to_string(compiler, function_type);
                    Self::report(compiler, n, &EXPECTED_THIS_TYPE, &[&type_string]);
                }
            }

            self.visit_argument_list(compiler, n, function_type);
            let return_type = function_type.get_return_type(compiler.get_type_registry());
            self.ensure_typed_with_type(compiler, n, Some(return_type));
        } else {
            self.ensure_typed(compiler, n);
        }

        // TODO(nicksantos): Add something to check for calls of RegExp objects,
        // which is not supported by IE. Either say something about the return type
        // or warn about the non-portability of the call or both.
    }

    /// Visits the parameters of a CALL or a NEW node.
    // port: TypeCheck#visitArgumentList
    fn visit_argument_list(
        &mut self,
        compiler: &mut AbstractCompiler,
        call: NodeId,
        function_type: TypeId,
    ) {
        // Rust-only (performance divergence): walk `CALL`/`OPTCHAIN_CALL`/`NEW` argument siblings
        // directly without allocating `Vec<NodeId>`, and read `function_type.get_parameters_ref`
        // without cloning `Vec<Parameter>`.
        if call.is_tagged_template_lit(compiler) {
            let arguments = NodeUtil::get_invocation_args_as_iterable(compiler, call).into_iter();
            self.check_arguments_match_parameters_iter(compiler, call, function_type, arguments, 0);
            return;
        }
        check_state!(
            NodeUtil::is_call_or_new(compiler, call),
            "%s",
            call.to_string(compiler)
        );
        let mut spread_argument_count = 0;
        let mut normal_argument_count = 0i32;
        let mut check_argument_type_against_parameter = true;
        let mut parameter: Option<Parameter> = None;
        let mut param_idx = 0usize;
        let mut arg_cur = call.get_second_child(compiler);
        while let Some(argument) = arg_cur {
            if argument.is_spread(compiler) {
                spread_argument_count += 1;
                check_argument_type_against_parameter = false;
            } else {
                normal_argument_count += 1;
            }
            if check_argument_type_against_parameter {
                if let Some(next) = function_type
                    .get_parameters_ref(compiler.get_type_registry())
                    .get(param_idx)
                    .copied()
                {
                    parameter = Some(next);
                    param_idx += 1;
                } else if parameter.as_ref().is_some_and(Parameter::is_variadic) {
                    // use varargs for all remaining parameters
                } else {
                    parameter = None;
                    check_argument_type_against_parameter = false;
                }
            }
            if check_argument_type_against_parameter {
                let argument_type = self.get_js_type(compiler, argument);
                let parameter_type = parameter.expect("NullPointerException").get_jstype();
                let trivially_matches = self.is_cached_unknown(argument_type)
                    || self.is_cached_unknown(parameter_type)
                    || self.cached_all_type == Some(parameter_type)
                    || (argument_type == parameter_type
                        && !matches!(
                            parameter_type.get_type_class(compiler.get_type_registry()),
                            closure_jstype::js_type_class::JSTypeClass::ARROW
                                | closure_jstype::js_type_class::JSTypeClass::TEMPLATE
                        ));
                if !trivially_matches {
                    self.validator.expect_argument_matches_parameter(
                        compiler,
                        argument,
                        argument_type,
                        parameter_type,
                        call,
                        normal_argument_count,
                    );
                }
            }
            arg_cur = argument.get_next(compiler);
        }
        self.check_argument_arity(
            compiler,
            call,
            function_type,
            spread_argument_count,
            normal_argument_count,
        );
    }

    /// Checks that a list of arguments match a list of formal parameters
    ///
    /// If given a TAGGED_TEMPLATE_LIT, `first_parameter_index` is 1 to skip over the first
    /// parameter (the `ITemplateArray`).
    // port: TypeCheck#checkArgumentsMatchParameters
    fn check_arguments_match_parameters_iter(
        &mut self,
        compiler: &mut AbstractCompiler,
        call: NodeId,
        function_type: TypeId,
        arguments: impl Iterator<Item = NodeId>,
        first_parameter_index: i32,
    ) {
        let mut spread_argument_count = 0;
        let mut normal_argument_count = first_parameter_index;
        let mut check_argument_type_against_parameter = true;
        let mut parameter: Option<Parameter> = None;
        let mut param_idx = first_parameter_index as usize;
        for argument in arguments {
            if argument.is_spread(compiler) {
                spread_argument_count += 1;
                check_argument_type_against_parameter = false;
            } else {
                normal_argument_count += 1;
            }

            if check_argument_type_against_parameter {
                if let Some(next) = function_type
                    .get_parameters_ref(compiler.get_type_registry())
                    .get(param_idx)
                    .copied()
                {
                    parameter = Some(next);
                    param_idx += 1;
                } else if parameter.as_ref().is_some_and(Parameter::is_variadic) {
                    // use varargs for all remaining parameters
                } else {
                    parameter = None;
                    check_argument_type_against_parameter = false;
                }
            }

            if check_argument_type_against_parameter {
                let argument_type = self.get_js_type(compiler, argument);
                let parameter_type = parameter.expect("NullPointerException").get_jstype();
                self.validator.expect_argument_matches_parameter(
                    compiler,
                    argument,
                    argument_type,
                    parameter_type,
                    call,
                    normal_argument_count,
                );
            }
        }
        self.check_argument_arity(
            compiler,
            call,
            function_type,
            spread_argument_count,
            normal_argument_count,
        );
    }

    #[inline]
    fn check_argument_arity(
        &self,
        compiler: &mut AbstractCompiler,
        call: NodeId,
        function_type: TypeId,
        spread_argument_count: i32,
        normal_argument_count: i32,
    ) {
        let reg = compiler.get_type_registry();
        let min_arity = function_type.get_min_arity(reg) as i32;
        let max_arity = function_type.get_max_arity(reg) as i32;

        if spread_argument_count > 0 {
            if normal_argument_count > max_arity {
                let max_arity_text = if max_arity == i32::MAX {
                    String::new()
                } else {
                    format!(" and no more than {max_arity} argument(s)")
                };
                // We cannot reliably check whether the total argument count is wrong, but we can
                // at least tell if there are more arguments than the function can handle even
                // ignoring the spreads.
                let callee_name = {
                    let (reg, ast) = compiler.get_type_registry_and_ast();
                    reg.get_readable_type_name_no_deref(ast, call.get_first_child(ast).unwrap())
                };
                Self::report(
                    compiler,
                    call,
                    &WRONG_ARGUMENT_COUNT,
                    &[
                        &callee_name,
                        &format!("at least {normal_argument_count}"),
                        &min_arity.to_string(),
                        &max_arity_text,
                    ],
                );
            }
        } else if min_arity > normal_argument_count || max_arity < normal_argument_count {
            let max_arity_text = if max_arity == i32::MAX {
                String::new()
            } else {
                format!(" and no more than {max_arity} argument(s)")
            };
            let callee_name = {
                let (reg, ast) = compiler.get_type_registry_and_ast();
                reg.get_readable_type_name_no_deref(ast, call.get_first_child(ast).unwrap())
            };
            Self::report(
                compiler,
                call,
                &WRONG_ARGUMENT_COUNT,
                &[
                    &callee_name,
                    &normal_argument_count.to_string(),
                    &min_arity.to_string(),
                    &max_arity_text,
                ],
            );
        }
    }

    /// Visits an arrow function expression body.
    // port: TypeCheck#visitImplicitReturnExpression
    fn visit_implicit_return_expression(
        &mut self,
        compiler: &mut AbstractCompiler,
        ctx: TypeCheckCtx,
        expr_node: NodeId,
    ) {
        let enclosing_function = ctx.enclosing_function.unwrap();
        let js_type = self.get_js_type(compiler, enclosing_function);
        if js_type.is_function_type(compiler.get_type_registry()) {
            let function_type = js_type
                .to_maybe_function_type(compiler.get_type_registry())
                .unwrap();

            // Java: `if (expectedReturnType == null) expectedReturnType = VOID_TYPE` — the Rust
            // FunctionType#getReturnType is never null, so only the async branch remains.
            let mut expected_return_type =
                function_type.get_return_type(compiler.get_type_registry());
            // if no return type is specified, undefined must be returned
            // (it's a void function)
            if enclosing_function.is_async_function(compiler) {
                // Unwrap the async function's declared return type.
                let (reg, ast) = compiler.get_type_registry_and_ast();
                expected_return_type =
                    Promises::create_async_returnable_type(reg, ast, expected_return_type);
            }

            // Fetch the returned value's type
            let actual_return_type = self.get_js_type(compiler, expr_node);

            self.validator.expect_can_assign_to(
                compiler,
                expr_node,
                actual_return_type,
                expected_return_type,
                "inconsistent return type",
            );
        }
    }

    /// Visits a RETURN node.
    ///
    /// `t`: The node traversal object that supplies context, such as the scope chain to use in
    /// name lookups as well as error reporting. `n`: The node being visited.
    // port: TypeCheck#visitReturn
    fn visit_return(&mut self, compiler: &mut AbstractCompiler, ctx: TypeCheckCtx, n: NodeId) {
        let enclosing_function = ctx.enclosing_function.unwrap();

        let js_type = self.get_js_type(compiler, enclosing_function);

        if js_type.is_function_type(compiler.get_type_registry()) {
            let function_type = js_type
                .to_maybe_function_type(compiler.get_type_registry())
                .unwrap();

            // Java: `if (returnType == null) returnType = VOID_TYPE` — the Rust
            // FunctionType#getReturnType is never null, so that branch is dropped.
            let mut return_type = function_type.get_return_type(compiler.get_type_registry());
            // if no return type is specified, undefined must be returned
            // (it's a void function)
            if enclosing_function.is_generator_function(compiler) {
                let (reg, ast) = compiler.get_type_registry_and_ast();
                // Unwrap the template variable from a generator function's declared return type.
                // e.g. if returnType is "Generator<string, number, void>", the generator should
                // return "number".
                return_type = JsIterables::get_return_element_type(return_type, reg, ast);

                if enclosing_function.is_async_generator_function(ast) {
                    // Can return x|IThenable<x> in an AsyncGenerator<x>, no await needed. Note
                    // that we must first wrap the type in IThenable as createAsyncReturnableType
                    // will map a non-IThenable to `?`.
                    let wrapped = Promises::wrap_in_i_thenable(reg, ast, return_type);
                    return_type = Promises::create_async_returnable_type(reg, ast, wrapped);
                }
            } else if enclosing_function.is_async_function(compiler) {
                // e.g. `!Promise<string>` => `string|!IThenable<string>`
                // We transform the expected return type rather than the actual return type so
                // that the extual return type is always reported to the user. This was felt to be
                // clearer.
                let (reg, ast) = compiler.get_type_registry_and_ast();
                return_type = Promises::create_async_returnable_type(reg, ast, return_type);
            } else if return_type.is_void_type(compiler.get_type_registry())
                && function_type.is_constructor(compiler.get_type_registry())
            {
                // Allow constructors to use empty returns for flow control.
                if !n.has_children(compiler) {
                    return;
                }

                // Allow constructors to return its own instance type
                return_type =
                    FunctionType::get_instance_type(function_type, compiler.get_type_registry())
                        .expect("NullPointerException");
            }

            // fetching the returned value's type
            let mut value_node = n.get_first_child(compiler);
            let actual_return_type;
            match value_node {
                None => {
                    actual_return_type = self.get_native_type(compiler, VOID_TYPE);
                    value_node = Some(n);
                }
                Some(value) => {
                    actual_return_type = self.get_js_type(compiler, value);
                }
            }

            // verifying
            self.validator.expect_can_assign_to(
                compiler,
                value_node.unwrap(),
                actual_return_type,
                return_type,
                "inconsistent return type",
            );
        }
    }

    /// Visits a YIELD node.
    // port: TypeCheck#visitYield
    fn visit_yield(&mut self, compiler: &mut AbstractCompiler, ctx: TypeCheckCtx, n: NodeId) {
        let enclosing_function = ctx.enclosing_function.unwrap();
        let js_type = self.get_js_type(compiler, enclosing_function);

        let mut declared_yield_type = self.get_native_type(compiler, UNKNOWN_TYPE);
        if js_type.is_function_type(compiler.get_type_registry()) {
            let (reg, ast) = compiler.get_type_registry_and_ast();
            let function_type = js_type.to_maybe_function_type(reg).unwrap();
            let return_type = function_type.get_return_type(reg);
            declared_yield_type = JsIterables::get_element_type(return_type, reg, ast);

            if enclosing_function.is_async_generator_function(ast) {
                // Can yield x|IThenable<x> in an AsyncGenerator<x>, no await needed. Note that we
                // must first wrap the type in IThenable as createAsyncReturnableType will map a
                // non-IThenable to `?`.
                let wrapped = Promises::wrap_in_i_thenable(reg, ast, declared_yield_type);
                declared_yield_type = Promises::create_async_returnable_type(reg, ast, wrapped);
            }
        }

        // fetching the yielded value's type
        let mut value_node = n.get_first_child(compiler);
        let mut actual_yield_type;
        match value_node {
            None => {
                actual_yield_type = self.get_native_type(compiler, VOID_TYPE);
                value_node = Some(n);
            }
            Some(value) => {
                actual_yield_type = self.get_js_type(compiler, value);
            }
        }

        if n.is_yield_all(compiler) {
            if enclosing_function.is_async_generator_function(compiler) {
                let maybe_actual_yield_type = self
                    .validator
                    .expect_autoboxes_to_iterable_or_async_iterable(
                        compiler,
                        n,
                        actual_yield_type,
                        "Expression yield* expects an iterable or async iterable",
                    );
                let Some(maybe_actual_yield_type) = maybe_actual_yield_type else {
                    // don't do any further typechecking of the yield* type.
                    return;
                };
                actual_yield_type = maybe_actual_yield_type;
            } else {
                if !self.validator.expect_autoboxes_to_iterable(
                    compiler,
                    n,
                    actual_yield_type,
                    "Expression yield* expects an iterable",
                ) {
                    // don't do any further typechecking of the yield* type.
                    return;
                }
                let (reg, ast) = compiler.get_type_registry_and_ast();
                let template_type = reg.get_iterable_value_template();
                actual_yield_type = actual_yield_type
                    .autobox(reg, ast)
                    .get_template_type_map(reg)
                    .get_resolved_template_type(reg, ast, template_type);
            }
        }

        // verifying
        self.validator.expect_can_assign_to(
            compiler,
            value_node.unwrap(),
            actual_yield_type,
            declared_yield_type,
            "Yielded type does not match declared return type.",
        );
    }

    // port: TypeCheck#visitTaggedTemplateLit
    fn visit_tagged_template_lit(&mut self, compiler: &mut AbstractCompiler, n: NodeId) {
        let tag = n.get_first_child(compiler).unwrap();
        let (tag_type, can_be_called, is_function_type) = {
            let (reg, ast) = compiler.get_type_registry_and_ast();
            let tag_type = tag
                .get_jstype(ast)
                .expect("NullPointerException")
                .restrict_by_not_null_or_undefined(reg, ast);
            (
                tag_type,
                tag_type.can_be_called(reg, ast),
                tag_type.is_function_type(reg),
            )
        };

        if !can_be_called {
            let type_string = Self::type_to_string(compiler, tag_type);
            Self::report(compiler, n, &NOT_CALLABLE, &[&type_string]);
            return;
        } else if !is_function_type {
            // A few types, like the unknown, regexp, and bottom types, can be called as if they
            // are functions. Return if we have one of those types that is not actually a known
            // function.
            return;
        }

        let tag_fn_type = tag_type
            .to_maybe_function_type(compiler.get_type_registry())
            .unwrap();
        let first_parameter = tag_fn_type
            .get_parameters_ref(compiler.get_type_registry())
            .first()
            .copied();

        // The tag function gets an array of all the template lit substitutions as its first
        // argument, but there's no actual AST node representing that array so we typecheck it
        // separately from the other tag arguments.

        // Validate that the tag function takes at least one parameter
        let Some(first_parameter) = first_parameter else {
            let (reg, ast) = compiler.get_type_registry_and_ast();
            let tag_name = reg.get_readable_type_name_no_deref(ast, tag);
            let args_count = NodeUtil::get_invocation_args_count(ast, n).to_string();
            Self::report(
                compiler,
                n,
                &WRONG_ARGUMENT_COUNT,
                &[
                    &tag_name,
                    &args_count,
                    "0",
                    " and no more than 0 argument(s)",
                ],
            );
            return;
        };

        // Validate that the first parameter is a supertype of ITemplateArray
        let parameter_type = {
            let (reg, ast) = compiler.get_type_registry_and_ast();
            first_parameter
                .get_jstype()
                .restrict_by_not_null_or_undefined(reg, ast)
        };
        self.validator.expect_i_template_array_supertype(
            compiler,
            tag,
            parameter_type,
            "Invalid type for the first parameter of tag function",
        );

        // Validate the remaining parameters (the template literal substitutions)
        let arguments = NodeUtil::get_invocation_args_as_iterable(compiler, n).into_iter();
        self.check_arguments_match_parameters_iter(compiler, n, tag_fn_type, arguments, 1);
    }

    /// This function unifies the type checking involved in the core binary operators and the
    /// corresponding assignment operators. The representation used internally is such that
    /// common code can handle both kinds of operators easily.
    ///
    /// `op`: The operator. `n`: The node being checked.
    // port: TypeCheck#visitBinaryOperator
    fn visit_binary_operator(&mut self, compiler: &mut AbstractCompiler, op: Token, n: NodeId) {
        let operator_type = self.get_js_type(compiler, n);
        let left = n.get_first_child(compiler).unwrap();
        let left_type = self.get_js_type(compiler, left);
        let right = n.get_last_child(compiler).unwrap();
        let right_type = self.get_js_type(compiler, right);
        if operator_type.is_no_type(compiler.get_type_registry()) {
            // An attempt to mix bigint with other types
            let op_str = NodeUtil::op_to_str(n.get_token(compiler)).unwrap_or("null");
            let left_string = Self::type_to_string(compiler, left_type);
            let right_string = Self::type_to_string(compiler, right_type);
            Self::report(
                compiler,
                n,
                &BINARY_OPERATION,
                &[op_str, &left_string, &right_string],
            );
            return;
        }
        let operator_is_number = self.cached_number_type == Some(operator_type) || {
            let (reg, ast) = compiler.get_type_registry_and_ast();
            operator_type.is_number(reg, ast)
        };
        let left_num_or_unk =
            self.cached_number_type == Some(left_type) || self.is_cached_unknown(left_type);
        let right_num_or_unk =
            self.cached_number_type == Some(right_type) || self.is_cached_unknown(right_type);
        match op {
            Token::ASSIGN_LSH
            | Token::ASSIGN_RSH
            | Token::LSH
            | Token::RSH
            | Token::ASSIGN_URSH
            | Token::URSH => {
                if operator_is_number {
                    // TypeInference set the operator type to 'number', so we know bigint isn't
                    // involved.
                    // NOTE: >>> and >>>= aren't valid operations for bigint, so TypeInference
                    //     ignores the operand types for it and always sets the operator's type to
                    //     'number'. Thus, if one of the operands is a bigint, we'll end up
                    //     reporting that as an error here.
                    if !left_num_or_unk {
                        let op_str = NodeUtil::op_to_str(n.get_token(compiler)).unwrap_or("null");
                        let left_matches = {
                            let (reg, ast) = compiler.get_type_registry_and_ast();
                            left_type.matches_number_context(reg, ast)
                        };
                        if !left_matches {
                            let left_string = Self::type_to_string(compiler, left_type);
                            Self::report(compiler, left, &BIT_OPERATION, &[op_str, &left_string]);
                        } else {
                            self.validator.expect_number_strict(
                                compiler,
                                n,
                                left_type,
                                &format!("operator {op_str}"),
                            );
                        }
                    }
                    if !right_num_or_unk {
                        let op_str = NodeUtil::op_to_str(n.get_token(compiler)).unwrap_or("null");
                        let right_matches = {
                            let (reg, ast) = compiler.get_type_registry_and_ast();
                            right_type.matches_number_context(reg, ast)
                        };
                        if !right_matches {
                            let right_string = Self::type_to_string(compiler, right_type);
                            Self::report(compiler, right, &BIT_OPERATION, &[op_str, &right_string]);
                        } else {
                            self.validator.expect_number_strict(
                                compiler,
                                n,
                                right_type,
                                &format!("operator {op_str}"),
                            );
                        }
                    }
                } else {
                    if !left_num_or_unk {
                        self.validator.expect_big_int_or_number(
                            compiler,
                            left,
                            left_type,
                            "left operand",
                        );
                    }
                    if !right_num_or_unk {
                        self.validator.expect_big_int_or_number(
                            compiler,
                            right,
                            right_type,
                            "right operand",
                        );
                    }
                }
            }
            Token::ASSIGN_DIV
            | Token::ASSIGN_MOD
            | Token::ASSIGN_MUL
            | Token::ASSIGN_SUB
            | Token::ASSIGN_EXPONENT
            | Token::DIV
            | Token::MOD
            | Token::MUL
            | Token::SUB
            | Token::EXPONENT => {
                if operator_is_number {
                    // TypeInference set the operator type to 'number', so we know bigint isn't
                    // involved.
                    if !left_num_or_unk {
                        self.validator
                            .expect_number(compiler, left, left_type, "left operand");
                    }
                    if !right_num_or_unk {
                        self.validator
                            .expect_number(compiler, right, right_type, "right operand");
                    }
                } else {
                    if !left_num_or_unk {
                        self.validator.expect_big_int_or_number(
                            compiler,
                            left,
                            left_type,
                            "left operand",
                        );
                    }
                    if !right_num_or_unk {
                        self.validator.expect_big_int_or_number(
                            compiler,
                            right,
                            right_type,
                            "right operand",
                        );
                    }
                }
            }
            Token::ASSIGN_BITAND
            | Token::ASSIGN_BITXOR
            | Token::ASSIGN_BITOR
            | Token::BITAND
            | Token::BITXOR
            | Token::BITOR => {
                if operator_is_number {
                    // This condition is meant to catch any old cases (where bigint isn't involved)
                    if !left_num_or_unk {
                        self.validator.expect_bitwiseable(
                            compiler,
                            left,
                            left_type,
                            "bad left operand to bitwise operator",
                        );
                    }
                    if !right_num_or_unk {
                        self.validator.expect_bitwiseable(
                            compiler,
                            right,
                            right_type,
                            "bad right operand to bitwise operator",
                        );
                    }
                } else {
                    if !left_num_or_unk {
                        self.validator.expect_big_int_or_number(
                            compiler,
                            left,
                            left_type,
                            "bad left operand to bitwise operator",
                        );
                    }
                    if !right_num_or_unk {
                        self.validator.expect_big_int_or_number(
                            compiler,
                            right,
                            right_type,
                            "bad right operand to bitwise operator",
                        );
                    }
                }
            }
            Token::ASSIGN_ADD | Token::ADD => {}
            _ => Self::report(compiler, n, &UNEXPECTED_TOKEN, &[&op.to_string()]),
        }
        self.ensure_typed(compiler, n);
    }

    /// Validates the implicit assignment to the global for a legacy goog.module
    // port: TypeCheck#visitModuleBody
    fn visit_module_body(&mut self, compiler: &mut AbstractCompiler, module_body: NodeId) {
        let associated_module = {
            let module_map = compiler.get_module_map().cloned();
            ModuleImportResolver::get_module_from_scope_root(
                module_map.as_deref(),
                compiler,
                module_body,
            )
        }
        .expect("NullPointerException");
        if !associated_module.metadata().is_legacy_goog_module() {
            return;
        }
        let module_name = QualifiedName::of(
            associated_module
                .closure_namespace()
                .expect("NullPointerException")
                .clone(),
        );
        let goog_module_call = module_body.get_first_child(compiler).unwrap();
        let top_scope = self.top_scope.unwrap();
        let module_body_type = module_body
            .get_jstype(compiler)
            .expect("NullPointerException");
        if module_name.is_simple(compiler) {
            let joined = module_name.join(compiler);
            let global_var = top_scope
                .get_var(compiler, joined)
                .expect("NullPointerException");
            let global_type = global_var.get_type(compiler).expect("NullPointerException");
            self.validator.expect_can_assign_to(
                compiler,
                goog_module_call,
                module_body_type,
                global_type,
                "legacy goog.module export",
            );
        } else {
            let owner = module_name
                .get_owner(compiler)
                .expect("NullPointerException");
            let parent_type = Self::lookup_qualified_name(compiler, top_scope, &owner);
            let parent_object_type =
                parent_type.and_then(|p| p.to_maybe_object_type(compiler.get_type_registry()));
            let Some(parent_object_type) = parent_object_type else {
                return;
            };
            let component = module_name.get_component(compiler);
            let property_type = {
                let (reg, ast) = compiler.get_type_registry_and_ast();
                parent_object_type.get_property_type(reg, ast, component.clone())
            };
            let type_name_supplier = |c: &mut AbstractCompiler| owner.join(&c.ast).to_string();
            self.validator.expect_can_assign_to_property_of_type(
                compiler,
                goog_module_call,
                module_body_type,
                property_type,
                parent_object_type,
                &type_name_supplier,
                &component.to_string(),
            );
        }
    }

    /// Validates that a dynamic import statement has a single child of type string
    // port: TypeCheck#visitDynamicImport
    fn visit_dynamic_import(
        &mut self,
        compiler: &mut AbstractCompiler,
        ctx: TypeCheckCtx,
        dynamic_import: NodeId,
    ) {
        let promise_type = self.get_native_type(compiler, PROMISE_TYPE);
        self.ensure_typed_with_type(compiler, dynamic_import, Some(promise_type));

        let import_specifier = dynamic_import.get_first_child(compiler).unwrap();
        let import_specifier_type = import_specifier.get_jstype(compiler);
        match import_specifier_type {
            None => self.ensure_typed_native(compiler, import_specifier, STRING_TYPE),
            Some(import_specifier_type) => {
                let string_type = self.get_native_type(compiler, STRING_TYPE);
                self.validator.expect_not_null_or_undefined_in_scope(
                    compiler,
                    ctx.in_global_scope,
                    import_specifier,
                    import_specifier_type,
                    "dynamic import specifier",
                    string_type,
                );
            }
        }
    }

    /// Checks enum aliases.
    ///
    /// We verify that the enum element type of the enum used for initialization is a subtype of
    /// the enum element type of the enum the value is being copied in.
    ///
    /// Example:
    ///
    /// ```text
    /// var myEnum = myOtherEnum;
    /// ```
    ///
    /// Enum aliases are irregular, so we need special code for this :(
    ///
    /// `value_type`: the type of the value used for initialization of the enum.
    /// `node_to_warn`: the node on which to issue warnings on.
    // port: TypeCheck#checkEnumAlias
    fn check_enum_alias(
        &mut self,
        compiler: &mut AbstractCompiler,
        ctx: TypeCheckCtx,
        decl_info: Option<&JSDocInfo>,
        value_type: TypeId,
        node_to_warn: NodeId,
    ) {
        let Some(decl_info) = decl_info else {
            return;
        };
        if !decl_info.has_enum_parameter_type() {
            return;
        }

        if !value_type.is_enum_type(compiler.get_type_registry()) {
            return;
        }

        let scope = ctx.scope;
        let reg = compiler.get_type_registry();
        let value_enum_type = value_type.to_maybe_enum_type(reg).unwrap();
        let value_enum_primitive_type =
            EnumType::get_elements_type(value_enum_type, reg).get_primitive_type(reg);
        let scope_view = scope.as_static_typed_scope_arc(compiler);
        let declared = {
            let (reg, ast) = compiler.get_type_registry_and_ast();
            decl_info
                .get_enum_parameter_type()
                .expect("NullPointerException")
                .evaluate(reg, ast, Some(scope_view))
        };
        self.validator.expect_can_assign_to(
            compiler,
            node_to_warn,
            value_enum_primitive_type,
            declared,
            "incompatible enum element types",
        );
    }

    /// This method gets the JSType from the Node argument and verifies that it is present.
    // port: TypeCheck#getJSType
    fn get_js_type(&self, compiler: &mut AbstractCompiler, n: NodeId) -> TypeId {
        let js_type = n.get_jstype(compiler);
        match js_type {
            None => {
                // TODO(nicksantos): This branch indicates a compiler bug, not worthy of
                // halting the compilation but we should log this and analyze to track
                // down why it happens. This is not critical and will be resolved over
                // time as the type checker is extended.
                self.get_native_type(compiler, UNKNOWN_TYPE)
            }
            Some(js_type) => js_type,
        }
    }

    /// Returns the type of the property with the given name if declared. Otherwise returns
    /// unknown.
    // port: TypeCheck#getPropertyTypeIfDeclared
    fn get_property_type_if_declared(
        &self,
        compiler: &mut AbstractCompiler,
        object_type: Option<TypeId>,
        property_name: PropertyKey,
    ) -> TypeId {
        if let Some(object_type) = object_type {
            let (reg, ast) = compiler.get_type_registry_and_ast();
            // Rust-only (performance divergence): for non-templatized objects, resolve the
            // property slot once instead of walking the prototype chain three times.
            if !object_type.is_templatized_type(reg)
                && !object_type.is_function_type(reg)
                && !object_type.is_no_object_type(reg)
                && !object_type.is_no_type(reg)
            {
                if let Some(slot) = object_type.get_slot(reg, ast, property_name)
                    && !slot.is_type_inferred(reg)
                {
                    return slot.get_type(reg);
                }
            } else if JSType::has_property(object_type, reg, ast, property_name.clone())
                && !object_type.is_property_type_inferred(reg, ast, property_name.clone())
            {
                return object_type.get_property_type(reg, ast, property_name);
            }
        }
        self.get_native_type(compiler, UNKNOWN_TYPE)
    }

    // TODO(nicksantos): TypeCheck should never be attaching types to nodes.
    // All types should be attached by TypeInference. This is not true today
    // for legacy reasons. There are a number of places where TypeInference
    // doesn't attach a type, as a signal to TypeCheck that it needs to check
    // that node's type.

    /// Ensure that the given node has a type. If it does not have one, attach the UNKNOWN_TYPE.
    // port: TypeCheck#ensureTyped(Node)
    #[inline]
    fn ensure_typed(&self, compiler: &mut AbstractCompiler, n: NodeId) {
        if n.get_jstype(compiler).is_some() && !n.is_function(compiler) {
            return;
        }
        let unknown = self
            .cached_unknown_type
            .unwrap_or_else(|| self.get_native_type(compiler, UNKNOWN_TYPE));
        self.ensure_typed_with_type(compiler, n, Some(unknown));
    }

    // port: TypeCheck#ensureTyped(Node,JSTypeNative)
    #[inline]
    fn ensure_typed_native(&self, compiler: &mut AbstractCompiler, n: NodeId, type_: JSTypeNative) {
        if n.get_jstype(compiler).is_some() && !n.is_function(compiler) {
            return;
        }
        let native = self.get_native_type(compiler, type_);
        self.ensure_typed_with_type(compiler, n, Some(native));
    }

    /// Ensures the node is typed.
    // port: TypeCheck#ensureTyped(Node,JSType)
    #[inline]
    fn ensure_typed_with_type(
        &self,
        compiler: &mut AbstractCompiler,
        n: NodeId,
        type_: Option<TypeId>,
    ) {
        // Make sure FUNCTION nodes always get function type.
        if n.is_function(compiler) {
            let type_ = type_.expect("NullPointerException");
            let (reg, ast) = compiler.get_type_registry_and_ast();
            check_state!(type_.is_function_type(reg) || type_.is_unknown_type(reg, ast));
        }
        if n.get_jstype(compiler).is_none() {
            n.set_jstype(compiler, type_);
        }
    }

    /// Returns the percentage of nodes typed by the type checker: a number between 0.0 and 100.0.
    // port: TypeCheck#getTypedPercent
    pub fn get_typed_percent(&self) -> f64 {
        let total = self.null_count + self.unknown_count + self.typed_count;
        if total == 0 {
            0.0
        } else {
            (100.0 * f64::from(self.typed_count)) / f64::from(total)
        }
    }

    // port: TypeCheck#getNativeType
    fn get_native_type(&self, compiler: &mut AbstractCompiler, type_id: JSTypeNative) -> TypeId {
        compiler.get_type_registry().get_native_type(type_id)
    }

    /// Checks if current node contains js docs and checks all types specified in the js doc
    /// whether they have Objects with potentially invalid keys. For example: `Object<!Object,
    /// number>`. If such type is found, a warning is reported for the current node.
    // port: TypeCheck#checkJsdocInfoContainsObjectWithBadKey
    fn check_jsdoc_info_contains_object_with_bad_key(
        &mut self,
        compiler: &mut AbstractCompiler,
        n: NodeId,
    ) {
        let Some(info) = n.get_jsdoc_info_ref(&compiler.ast) else {
            return;
        };
        if !info.has_any_bad_key_checked_type() {
            return;
        }
        // Rust-only (performance divergence): collect only `TypeId`s not already known clean in
        // `self.clean_object_key_types`, borrowing `&JSDocInfo` and `&JSTypeExpression` without
        // cloning `Arc`s or allocating when all types hit the cache.
        let mut inline = [TypeId(0); 4];
        let mut inline_len = 0usize;
        let mut overflow: Option<Vec<TypeId>> = None;
        let mut push_expr = |expr: &JSTypeExpression| {
            if let Some(real_type) = expr.get_root().get_jstype(&compiler.ast)
                && !self
                    .clean_object_key_types
                    .get(real_type.0 as usize)
                    .copied()
                    .unwrap_or(false)
            {
                if inline_len < inline.len() {
                    inline[inline_len] = real_type;
                    inline_len += 1;
                } else {
                    overflow.get_or_insert_with(Vec::new).push(real_type);
                }
            }
        };
        if let Some(expr) = info.get_type_ref() {
            push_expr(expr);
        }
        if let Some(expr) = info.get_return_type_ref() {
            push_expr(expr);
        }
        if let Some(expr) = info.get_typedef_type_ref() {
            push_expr(expr);
        }
        if let Some(parameters) = info.parameter_types() {
            for expression in parameters.values().flatten() {
                push_expr(expression);
            }
        }
        for &real_type in &inline[..inline_len] {
            self.check_resolved_type_contains_object_with_bad_key(compiler, n, real_type);
        }
        if let Some(extra) = overflow {
            for real_type in extra {
                self.check_resolved_type_contains_object_with_bad_key(compiler, n, real_type);
            }
        }
    }

    // port: TypeCheck#checkTypeContainsObjectWithBadKey
    fn check_resolved_type_contains_object_with_bad_key(
        &mut self,
        compiler: &mut AbstractCompiler,
        n: NodeId,
        real_type: TypeId,
    ) {
        let idx = real_type.0 as usize;
        if self
            .clean_object_key_types
            .get(idx)
            .copied()
            .unwrap_or(false)
        {
            return;
        }
        let object_with_bad_key =
            self.find_object_with_non_stringifiable_key(compiler, real_type, &mut Vec::new());
        if let Some(object_with_bad_key) = object_with_bad_key {
            let s = Self::type_to_string(compiler, object_with_bad_key);
            Self::report(compiler, n, &NON_STRINGIFIABLE_OBJECT_KEY, &[&s]);
        } else {
            if idx >= self.clean_object_key_types.len() {
                self.clean_object_key_types.resize(idx + 1, false);
            }
            self.clean_object_key_types[idx] = true;
        }
    }

    /// Checks whether type is useful as the key of an object property access. This means it
    /// should be either stringifiable or a symbol. Stringifiable types are types that can be
    /// converted to string and give unique results for different objects. For example objects
    /// have native toString() method that on chrome returns "[object Object]" for all objects
    /// making it useless when used as keys. At the same time native types like numbers can be
    /// safely converted to strings and used as keys. Also user might have provided custom
    /// toString() methods for a class making it suitable for using as key.
    // port: TypeCheck#isReasonableObjectPropertyKey
    fn is_reasonable_object_property_key(
        &self,
        compiler: &mut AbstractCompiler,
        type_: TypeId,
    ) -> bool {
        let (reg, ast) = compiler.get_type_registry_and_ast();
        // Check built-in types
        if type_.is_unknown_type(reg, ast)
            || type_.is_number(reg, ast)
            || type_.is_string(reg, ast)
            || type_.is_symbol(reg, ast)
            || type_.is_boolean_object_type(reg)
            || type_.is_boolean_value_type(reg)
            || type_.is_date_type(reg)
            || type_.is_regexp_type(reg)
            || type_.is_interface(reg)
            || type_.is_record_type(reg)
            || type_.is_null_type(reg)
            || type_.is_void_type(reg)
        {
            return true;
        }

        // For enums check that underlying type is stringifiable.
        if let Some(enum_element) = type_.to_maybe_enum_element_type(reg) {
            let primitive = enum_element.get_primitive_type(reg);
            return self.is_reasonable_object_property_key(compiler, primitive);
        }

        // Array is stringifiable if it doesn't have template type or if it does have it, the
        // template type must be also stringifiable.
        // Good: Array, Array.<number>
        // Bad: Array.<!Object>
        if type_.is_array_type(reg) {
            return true;
        }
        if type_.is_templatized_type(reg) {
            let templatized_type = type_.to_maybe_templatized_type(reg).unwrap();
            if TemplatizedType::get_referenced_type(templatized_type, reg).is_array_type(reg) {
                let first = ObjectType::get_template_types(templatized_type, reg)
                    .expect("NullPointerException")[0];
                return self.is_reasonable_object_property_key(compiler, first);
            }
        }

        // Named types are usually @typedefs. For such types we need to check underlying type
        // specified in @typedef annotation.
        if let Some(named_type) = type_.to_maybe_named_type(reg)
            && named_type == type_
        {
            let referenced = NamedType::get_referenced_type(named_type, reg);
            return self.is_reasonable_object_property_key(compiler, referenced);
        }

        // For union type every alternate must be stringifiable.
        if type_.is_union_type(reg) {
            let alternates = closure_jstype::union_type::get_alternates_inline(
                type_.to_maybe_union_type(reg).unwrap(),
                reg,
                ast,
            );
            for &alternate_type in alternates.iter() {
                if !self.is_reasonable_object_property_key(compiler, alternate_type) {
                    return false;
                }
            }
            return true;
        }

        // Handle interfaces and classes.
        let (reg, ast) = compiler.get_type_registry_and_ast();
        if type_.is_object(reg, ast) {
            let object_type = type_.to_maybe_object_type(reg).unwrap();
            let constructor = object_type.get_constructor(reg);
            // Interfaces considered stringifiable as user might implement toString() method in
            // classes-implementations.
            if let Some(constructor) = constructor
                && constructor.is_interface(reg)
            {
                return true;
            }
            // This is user-defined class so check if it has custom toString() method.
            return self.class_has_to_string(compiler, object_type);
        }
        false
    }

    /// Checks whether current type is Object type with non-stringifable key.
    // port: TypeCheck#isObjectTypeWithNonStringifiableKey
    fn is_object_type_with_non_stringifiable_key(
        &self,
        compiler: &mut AbstractCompiler,
        type_: TypeId,
    ) -> bool {
        let (reg, ast) = compiler.get_type_registry_and_ast();
        if !type_.is_templatized_type(reg) {
            // TODO(nickreid): Why don't we care about types like `Foo extends Object<Bar, Qux>`?
            return false;
        }

        let template_type_map = type_.get_template_type_map(reg);
        let object_index_key = reg.get_object_index_key();
        if template_type_map.has_template_key(object_index_key) {
            let resolved = template_type_map.get_resolved_template_type(reg, ast, object_index_key);
            !self.is_reasonable_object_property_key(compiler, resolved)
        } else {
            false
        }
    }

    /// Checks whether type (or one of its component if is composed type like union or
    /// templatized type) has Object with non-stringifiable key. For example `Object.<!Object,
    /// number>`.
    ///
    /// Returns non-stringifiable type which is used as key or null if all there are no such
    /// types. Java's `alreadyCheckedTypes` is a `LinkedHashSet<JSType>`, whose membership test
    /// compares `JSType#hashCode` and then `JSType#equals`; Rust keeps the insertion ordered
    /// list of the types with their hash codes and tests membership the same way.
    ///
    /// Rust-only (performance divergence): the port used to call `equals` on every element; the
    /// hash code is now compared first, as the Java set does, which skips the structural
    /// comparisons of the types with other hash codes.
    // port: TypeCheck#findObjectWithNonStringifiableKey
    fn find_object_with_non_stringifiable_key(
        &self,
        compiler: &mut AbstractCompiler,
        type_: TypeId,
        already_checked_types: &mut Vec<(TypeId, i32)>,
    ) -> Option<TypeId> {
        let (already_checked, hash) = {
            let (reg, ast) = compiler.get_type_registry_and_ast();
            let hash = type_.hash_code(reg);
            let already_checked = already_checked_types
                .iter()
                .any(|&(checked, checked_hash)| {
                    checked_hash == hash && checked.equals(reg, ast, type_)
                });
            (already_checked, hash)
        };
        if already_checked {
            // This can happen in recursive types. Current type already being checked earlier in
            // stacktrace so now we just skip it.
            return None;
        } else {
            already_checked_types.push((type_, hash));
        }
        if self.is_object_type_with_non_stringifiable_key(compiler, type_) {
            return Some(type_);
        }
        let (reg, ast) = compiler.get_type_registry_and_ast();
        if type_.is_union_type(reg) {
            let alternates = closure_jstype::union_type::get_alternates_inline(
                type_.to_maybe_union_type(reg).unwrap(),
                reg,
                ast,
            );
            for &alternate_type in alternates.iter() {
                let result = self.find_object_with_non_stringifiable_key(
                    compiler,
                    alternate_type,
                    already_checked_types,
                );
                if result.is_some() {
                    return result;
                }
            }
        }
        let reg = compiler.get_type_registry();
        if type_.is_templatized_type(reg) {
            let templatized = type_.to_maybe_templatized_type(reg).unwrap();
            let template_types =
                ObjectType::get_template_types(templatized, reg).expect("NullPointerException");
            for template_type in template_types {
                let result = self.find_object_with_non_stringifiable_key(
                    compiler,
                    template_type,
                    already_checked_types,
                );
                if result.is_some() {
                    return result;
                }
            }
        }
        let reg = compiler.get_type_registry();
        if type_.is_ordinary_function(reg) {
            let function = type_.to_maybe_function_type(reg).unwrap();
            for parameter in function.get_parameters(reg) {
                let result = self.find_object_with_non_stringifiable_key(
                    compiler,
                    parameter.get_jstype(),
                    already_checked_types,
                );
                if result.is_some() {
                    return result;
                }
            }
            let return_type = function.get_return_type(compiler.get_type_registry());
            return self.find_object_with_non_stringifiable_key(
                compiler,
                return_type,
                already_checked_types,
            );
        }
        None
    }

    /// Checks whether class has overridden toString() method. All objects has native toString()
    /// method but we ignore it as it is not useful so we need user-provided toString() method.
    // port: TypeCheck#classHasToString
    fn class_has_to_string(&self, compiler: &mut AbstractCompiler, type_: TypeId) -> bool {
        let (reg, ast) = compiler.get_type_registry_and_ast();
        let to_string_property = type_.get_own_slot(reg, ast, "toString");
        if let Some(to_string_property) = to_string_property {
            return to_string_property.get_type(reg).is_function_type(reg);
        }
        let parent = type_.get_implicit_prototype(reg, ast);
        if let Some(parent) = parent
            && !parent.is_native_object_type(reg)
        {
            return self.class_has_to_string(compiler, parent);
        }
        false
    }

    /// Given the LHS of a property or element assignment, checks that the type that we're
    /// assigning into is not readonly (ReadonlyArray, in particular).
    ///
    /// This is basically unsound since it checks just "ReadonlyArray" so casting up to
    /// "Iterable" or down to "Array" will defeat it; but it should catch basic errors.
    #[inline]
    fn is_cached_unknown(&self, type_: TypeId) -> bool {
        self.cached_unknown_type == Some(type_) || self.cached_checked_unknown_type == Some(type_)
    }

    /// Rust-only (performance divergence): lazily computes and caches immutable per-`TypeId`
    /// predicates queried on every `GETPROP`, `ASSIGN`, and node-accounting step.
    fn get_type_check_flags(&mut self, compiler: &mut AbstractCompiler, type_: TypeId) -> u16 {
        let idx = type_.0 as usize;
        if idx < self.type_check_flags.len() {
            let flags = self.type_check_flags[idx];
            if flags != 0 {
                return flags;
            }
        }
        let ro_array = self
            .cached_readonly_array_type
            .unwrap_or_else(|| self.get_native_type(compiler, READONLY_ARRAY_TYPE));
        let object_native = self
            .cached_object_type
            .unwrap_or_else(|| self.get_native_type(compiler, OBJECT_TYPE));
        let is_cached_unk = self.is_cached_unknown(type_);
        let (reg, ast) = compiler.get_type_registry_and_ast();
        let mut flags: u16 = TC_FLAG_POPULATED;
        if type_.is_dict(reg, ast) {
            flags |= TC_FLAG_IS_DICT;
        }
        if type_.is_struct(reg, ast) {
            flags |= TC_FLAG_IS_STRUCT;
        }
        if self
            .validator
            .is_not_null_or_undefined_always_ok(reg, ast, type_)
        {
            flags |= TC_FLAG_NOT_NULL_OR_UNDEF_OK;
        }
        if type_.is_union_type(reg) {
            flags |= TC_FLAG_IS_UNION;
        }
        let may_be_ro = if let Some(union) = type_.to_maybe_union_type(reg) {
            let alternates = closure_jstype::union_type::get_alternates_inline(union, reg, ast);
            alternates.iter().any(|&alt| {
                if alt == ro_array {
                    return true;
                }
                let cls = alt.get_type_class(reg);
                if matches!(
                    cls,
                    closure_jstype::js_type_class::JSTypeClass::TEMPLATIZED
                        | closure_jstype::js_type_class::JSTypeClass::NAMED
                        | closure_jstype::js_type_class::JSTypeClass::PROXY_OBJECT
                        | closure_jstype::js_type_class::JSTypeClass::TEMPLATE
                ) {
                    let referenced = alt
                        .to_maybe_templatized_type(reg)
                        .map(|t| TemplatizedType::get_referenced_type(t, reg));
                    ro_array.equals(reg, ast, alt) || ro_array.equals(reg, ast, referenced)
                } else {
                    false
                }
            })
        } else {
            let cls = type_.get_type_class(reg);
            if type_ == ro_array
                || matches!(
                    cls,
                    closure_jstype::js_type_class::JSTypeClass::TEMPLATIZED
                        | closure_jstype::js_type_class::JSTypeClass::NAMED
                        | closure_jstype::js_type_class::JSTypeClass::PROXY_OBJECT
                        | closure_jstype::js_type_class::JSTypeClass::TEMPLATE
                )
            {
                let referenced = type_
                    .to_maybe_templatized_type(reg)
                    .map(|t| TemplatizedType::get_referenced_type(t, reg));
                ro_array.equals(reg, ast, type_) || ro_array.equals(reg, ast, referenced)
            } else {
                false
            }
        };
        if may_be_ro {
            flags |= TC_FLAG_MAY_BE_READONLY_ARRAY;
        }
        let is_unknown = is_cached_unk || type_.is_unknown_type(reg, ast);
        if is_unknown {
            flags |= TC_FLAG_IS_UNKNOWN | TC_FLAG_IS_LOW_CONFIDENCE;
        } else if type_.is_all_type(reg)
            || type_ == object_native
            || type_.equals(reg, ast, object_native)
        {
            flags |= TC_FLAG_IS_LOW_CONFIDENCE;
        }
        if type_.is_empty_type(reg) {
            flags |= TC_FLAG_IS_EMPTY;
        }
        if type_
            .to_maybe_function_type(reg)
            .is_some_and(|ft| ft.is_abstract(reg) && !ft.is_constructor(reg))
        {
            flags |= TC_FLAG_IS_ABSTRACT_NON_CTOR;
        }
        if idx >= self.type_check_flags.len() {
            self.type_check_flags.resize(idx + 1, 0);
        }
        self.type_check_flags[idx] = flags;
        flags
    }

    // port: TypeCheck#checkNotReadonlyPropertyAssignment
    fn check_not_readonly_property_assignment(
        &mut self,
        compiler: &mut AbstractCompiler,
        lhs: NodeId,
    ) {
        // We only care about element or property assignments.
        if !lhs.is_get_prop(compiler) && !lhs.is_get_elem(compiler) {
            return;
        }

        // If we do not have type information, drop out.
        let lhs_type = lhs.get_first_child(compiler).unwrap().get_jstype(compiler);
        let Some(lhs_type) = lhs_type else {
            return;
        };

        if (self.get_type_check_flags(compiler, lhs_type) & TC_FLAG_MAY_BE_READONLY_ARRAY) == 0 {
            return;
        }

        // We could be a reference to "ReadonlyArray" or a templatized wrapper.
        let ro_array = self
            .cached_readonly_array_type
            .unwrap_or_else(|| self.get_native_type(compiler, READONLY_ARRAY_TYPE));
        let union = lhs_type.to_maybe_union_type(compiler.get_type_registry());
        if let Some(union) = union {
            let alternates = {
                let (reg, ast) = compiler.get_type_registry_and_ast();
                closure_jstype::union_type::get_alternates_inline(union, reg, ast)
            };
            for &type_ in alternates.iter() {
                let matches = {
                    let referenced = Self::maybe_referenced_type(compiler, type_);
                    let (reg, ast) = compiler.get_type_registry_and_ast();
                    ro_array.equals(reg, ast, type_) || ro_array.equals(reg, ast, referenced)
                };
                if matches {
                    let s = Self::type_to_string(compiler, type_);
                    Self::report(compiler, lhs, &PROPERTY_ASSIGNMENT_TO_READONLY_VALUE, &[&s]);
                    break;
                }
            }
        } else {
            let matches = {
                let referenced = Self::maybe_referenced_type(compiler, lhs_type);
                let (reg, ast) = compiler.get_type_registry_and_ast();
                ro_array.equals(reg, ast, lhs_type) || ro_array.equals(reg, ast, referenced)
            };
            if matches {
                let s = Self::type_to_string(compiler, lhs_type);
                Self::report(compiler, lhs, &PROPERTY_ASSIGNMENT_TO_READONLY_VALUE, &[&s]);
            }
        }
    }

    // port: TypeCheck#maybeReferencedType
    fn maybe_referenced_type(compiler: &mut AbstractCompiler, type_: TypeId) -> Option<TypeId> {
        let reg = compiler.get_type_registry();
        let maybe_templatized = type_.to_maybe_templatized_type(reg);
        maybe_templatized.map(|t| TemplatizedType::get_referenced_type(t, reg))
    }

    // port: TypeCheck#declaresOverride
    fn declares_override(jsdoc: Option<&JSDocInfo>) -> bool {
        jsdoc.is_some_and(JSDocInfo::is_override)
    }

    /// Rust-only: Java's `type.toString()`.
    fn type_to_string(compiler: &mut AbstractCompiler, type_: TypeId) -> String {
        let (reg, ast) = compiler.get_type_registry_and_ast();
        JSType::to_string(type_, reg, ast)
    }
}

impl CompilerPass for TypeCheck {
    // port: TypeCheck#process
    fn process(&mut self, compiler: &mut AbstractCompiler, externs_root: NodeId, js_root: NodeId) {
        self.process_nullable(compiler, Some(externs_root), js_root);
    }
}

/// Rust-only (performance divergence): plain structural tokens that never hold a `JSType`,
/// never receive `@type`/`@return`/`@typedef`/`@param` JSDoc from `IRFactory`, and perform no
/// work in `TypeCheck::should_traverse` or `TypeCheck::visit`.
static TYPE_CHECK_PASS_OVER_TOKENS: TokenSet = TokenSet::of(&[
    Token::PARAM_LIST,
    Token::LABEL_NAME,
    Token::SWITCH_BODY,
    Token::DEFAULT_CASE,
    Token::BREAK,
    Token::CONTINUE,
    Token::DEBUGGER,
    Token::TEMPLATELIT_SUB,
    Token::ITER_REST,
    Token::OBJECT_REST,
    Token::DESTRUCTURING_LHS,
    Token::IMPORT_SPEC,
    Token::IMPORT_SPECS,
    Token::IMPORT_STAR,
    Token::EXPORT_SPEC,
    Token::EXPORT_SPECS,
]);

impl Callback for TypeCheck {
    #[inline(always)]
    fn passes_over(&self, token: Token, parent: Token) -> bool {
        TYPE_CHECK_PASS_OVER_TOKENS.contains(token)
            && !self.debug_logging_enabled
            && !matches!(
                parent,
                Token::FUNCTION | Token::FOR_OF | Token::FOR_AWAIT_OF
            )
            && is_plain_token(token)
    }

    // port: TypeCheck#shouldTraverse
    fn should_traverse(
        &mut self,
        t: &mut NodeTraversal<'_>,
        n: NodeId,
        parent: Option<NodeId>,
    ) -> bool {
        self.should_traverse_impl(t, n, parent)
    }

    // port: TypeCheck#visit
    fn visit(&mut self, t: &mut NodeTraversal<'_>, n: NodeId, parent: Option<NodeId>) {
        self.visit_impl(t, n, parent);
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ParallelTypeCheckMode {
    On,
    Off,
    Verify,
}

fn parallel_typecheck_mode() -> ParallelTypeCheckMode {
    static MODE: std::sync::OnceLock<ParallelTypeCheckMode> = std::sync::OnceLock::new();
    *MODE.get_or_init(
        || match std::env::var("CLOSURE_RS_PARALLEL_TYPECHECK").as_deref() {
            Ok("off") => ParallelTypeCheckMode::Off,
            Ok("verify") => ParallelTypeCheckMode::Verify,
            _ => ParallelTypeCheckMode::On,
        },
    )
}

/// Rust-only (performance divergence): minimal scope context threaded through direct and parallel
/// `TypeCheck::js` walkers without constructing a `NodeTraversal`.
#[derive(Clone, Copy)]
struct TypeCheckCtx {
    scope: TypedScope,
    enclosing_function: Option<NodeId>,
    in_global_scope: bool,
}

#[derive(Clone, Copy)]
enum SerialCheckAction {
    FunctionPreorder {
        n: NodeId,
        outer_scope: TypedScope,
    },
    Visit {
        n: NodeId,
        parent: Option<NodeId>,
        ctx: TypeCheckCtx,
    },
    SubtreeDirect {
        n: NodeId,
        parent: Option<NodeId>,
        ctx: TypeCheckCtx,
    },
}

struct ParallelCheckSlice {
    mode: SubtypingMode,
    nodes: Vec<(NodeId, Option<NodeId>, TypeCheckCtx)>,
}

struct ParallelCheckResult {
    typed_count: i32,
    unknown_count: i32,
    actions: Vec<SerialCheckAction>,
}

/// Immutable snapshot of read-only type-check state shared across parallel workers.
struct ParallelCheckEnv<'a> {
    ast: &'a Ast,
    reg: &'a JSTypeRegistry,
    arena: &'a crate::typed_scope::TypedScopeArena,
    memoized_scopes: &'a closure_rhino::fast_hash::IndexMap<NodeId, TypedScope>,
    coding_convention: &'a dyn crate::coding_convention::CodingConvention,
    fn_is_non_null_ok: bool,
    report_unknown_types: bool,
    report_missing_properties: bool,
    strict_missing_props_enabled: bool,
    possible_missing_props_enabled: bool,
    inexistent_props_enabled: bool,
    unknown_ty: TypeId,
    checked_unknown_ty: TypeId,
    all_ty: TypeId,
    number_ty: TypeId,
    string_ty: TypeId,
    boolean_ty: TypeId,
    void_ty: TypeId,
    array_ty: TypeId,
    readonly_array_ty: TypeId,
    symbol_ctor_ty: TypeId,
    bigint_ctor_ty: TypeId,
    object_index_key: TypeId,
}

impl ParallelCheckEnv<'_> {
    #[inline]
    fn is_unknown_exact(&self, ty: TypeId) -> bool {
        ty == self.unknown_ty || ty == self.checked_unknown_ty
    }

    #[inline]
    fn is_ro_not_null_or_undef(&self, ty: TypeId, allow_union: bool, depth: u8) -> bool {
        if depth > 6 {
            return false;
        }
        match ty.get_type_class(self.reg) {
            JSTypeClass::NUMBER
            | JSTypeClass::STRING
            | JSTypeClass::BOOLEAN
            | JSTypeClass::BIGINT
            | JSTypeClass::SYMBOL
            | JSTypeClass::WELL_KNOWN_SYMBOL
            | JSTypeClass::ENUM
            | JSTypeClass::ENUM_ELEMENT
            | JSTypeClass::INSTANCE_OBJECT
            | JSTypeClass::PROTOTYPE_OBJECT
            | JSTypeClass::RECORD
            | JSTypeClass::UNKNOWN
            | JSTypeClass::ALL
            | JSTypeClass::NO
            | JSTypeClass::NO_OBJECT
            | JSTypeClass::NO_RESOLVED => true,
            JSTypeClass::FUNCTION => self.fn_is_non_null_ok,
            JSTypeClass::TEMPLATIZED => {
                if let Some(ref_ty) = ty.to_maybe_templatized_type(self.reg) {
                    let inner =
                        closure_jstype::templatized_type::TemplatizedType::get_referenced_type(
                            ref_ty, self.reg,
                        );
                    self.is_ro_not_null_or_undef(inner, allow_union, depth + 1)
                } else {
                    false
                }
            }
            JSTypeClass::UNION if allow_union => {
                if !ty.is_resolved(self.reg) {
                    return false;
                }
                if let Some(alts) =
                    closure_jstype::union_type::get_alternates_if_resolved(ty, self.reg)
                {
                    alts.iter()
                        .all(|&alt| self.is_ro_not_null_or_undef(alt, true, depth + 1))
                } else {
                    false
                }
            }
            _ => false,
        }
    }

    #[inline]
    fn may_be_readonly_array_ro(&self, ty: TypeId) -> bool {
        if ty == self.readonly_array_ty {
            return true;
        }
        match ty.get_type_class(self.reg) {
            JSTypeClass::TEMPLATIZED => {
                closure_jstype::templatized_type::TemplatizedType::get_referenced_type(ty, self.reg)
                    == self.readonly_array_ty
            }
            JSTypeClass::UNION | JSTypeClass::PROXY_OBJECT | JSTypeClass::NAMED => true,
            _ => false,
        }
    }

    fn may_have_qualified_var_ro(&self, scope: TypedScope, lvalue: NodeId) -> Option<bool> {
        let ast = self.ast;
        if !lvalue.is_qualified_name(ast) {
            return Some(false);
        }
        let mut root = lvalue.get_first_child(ast).unwrap();
        while root.is_get_prop(ast) {
            root = root.get_first_child(ast).unwrap();
        }
        let prop_bit = crate::typed_scope::prop_name_bit(lvalue.get_string_ref(ast));
        let use_non_empty = self.arena.non_empty_parents_valid;
        match root.get_token(ast) {
            Token::NAME => {
                let root_str = root.get_string_ref(ast);
                if crate::abstract_scope::ImplicitVar::of(root_str).is_some() {
                    return None;
                }
                let mut cur = scope;
                loop {
                    let sd = &self.arena.scopes[cur.index()];
                    if !sd.qualified_roots.is_empty()
                        && (prop_bit == 0 || (sd.qualified_prop_mask & prop_bit) != 0)
                        && sd.qualified_roots.contains(root_str)
                    {
                        return None;
                    }
                    let next = if use_non_empty {
                        sd.non_empty_parent
                    } else {
                        sd.parent
                    };
                    match next {
                        Some(p) => cur = p,
                        None => return Some(false),
                    }
                }
            }
            Token::THIS => {
                let mut cur = scope;
                loop {
                    let sd = &self.arena.scopes[cur.index()];
                    if sd.has_this_qualified
                        && (prop_bit == 0 || (sd.qualified_prop_mask & prop_bit) != 0)
                    {
                        return None;
                    }
                    let next = if use_non_empty {
                        sd.non_empty_parent
                    } else {
                        sd.parent
                    };
                    match next {
                        Some(p) => cur = p,
                        None => return Some(false),
                    }
                }
            }
            _ => None,
        }
    }

    #[inline]
    fn check_args_ro(
        &self,
        first_arg: Option<NodeId>,
        callee_ty: TypeId,
        mode: SubtypingMode,
    ) -> bool {
        let ast = self.ast;
        let params = callee_ty.get_parameters_ref(self.reg);
        let min_arity = callee_ty.get_min_arity(self.reg) as i32;
        let max_arity = callee_ty.get_max_arity(self.reg) as i32;
        let mut arg_count = 0i32;
        let mut param_idx = 0usize;
        let mut cur_param: Option<Parameter> = None;
        let mut arg = first_arg;
        while let Some(a) = arg {
            if a.is_spread(ast) {
                return false;
            }
            arg_count += 1;
            if let Some(&p) = params.get(param_idx) {
                cur_param = Some(p);
                param_idx += 1;
            } else if !cur_param.as_ref().is_some_and(Parameter::is_variadic) {
                cur_param = None;
            }
            if let Some(p) = cur_param {
                let Some(arg_ty) = a.get_jstype(ast) else {
                    return false;
                };
                if self.reg.is_subtype_ro(arg_ty, p.get_jstype(), mode, 0) != Some(true) {
                    return false;
                }
            }
            arg = a.get_next(ast);
        }
        arg_count >= min_arity && arg_count <= max_arity
    }

    #[inline]
    fn account_typeable_ro(
        &self,
        ty: TypeId,
        typed_count: &mut i32,
        unknown_count: &mut i32,
    ) -> bool {
        match self.reg.is_unknown_type_ro(ty, 0) {
            Some(true) => {
                if self.report_unknown_types {
                    return false;
                }
                *unknown_count += 1;
                true
            }
            Some(false) => {
                *typed_count += 1;
                true
            }
            None => false,
        }
    }

    fn walk_node(
        &self,
        n: NodeId,
        parent: Option<NodeId>,
        ctx: TypeCheckCtx,
        mode: SubtypingMode,
        res: &mut ParallelCheckResult,
    ) {
        let ast = self.ast;
        match n.get_token(ast) {
            Token::FUNCTION => {
                // Check FUNCTION_MASKS_VARIABLE in preorder.
                let fn_name = n.get_first_child(ast).unwrap();
                let fn_name_empty = fn_name.get_string_ref(ast).is_empty();
                if !fn_name_empty {
                    let needs_serial = match ctx
                        .scope
                        .get_simple_var_in_arena(self.arena, fn_name.get_string_ref(ast))
                    {
                        Ok(None) => false,
                        Ok(Some(var)) => {
                            let var_ty = self.arena.vars[var.index()].type_;
                            let is_fn_ty = var_ty.is_some_and(|ty| {
                                matches!(
                                    ty.get_type_class(self.reg),
                                    JSTypeClass::FUNCTION
                                        | JSTypeClass::NO_OBJECT
                                        | JSTypeClass::NO
                                        | JSTypeClass::NO_RESOLVED
                                )
                            });
                            !is_fn_ty
                        }
                        Err(()) => true,
                    };
                    if needs_serial {
                        res.actions.push(SerialCheckAction::FunctionPreorder {
                            n,
                            outer_scope: ctx.scope,
                        });
                    }
                }
                let Some(fn_scope) = self.memoized_scopes.get(&n).copied() else {
                    res.actions
                        .push(SerialCheckAction::SubtreeDirect { n, parent, ctx });
                    return;
                };
                let is_fn_decl = parent.is_some() && NodeUtil::is_function_declaration(ast, n);
                if is_fn_decl {
                    self.walk_node(fn_name, Some(n), ctx, mode, res);
                }
                let inner_ctx = TypeCheckCtx {
                    scope: fn_scope,
                    enclosing_function: Some(n),
                    in_global_scope: false,
                };
                if !is_fn_decl {
                    self.walk_node(fn_name, Some(n), inner_ctx, mode, res);
                }
                let args = fn_name.get_next(ast).unwrap();
                let body = args.get_next(ast).unwrap();
                self.walk_node(args, Some(n), inner_ctx, mode, res);
                self.walk_node(body, Some(n), inner_ctx, mode, res);
                self.visit_ro(n, parent, ctx, mode, res);
            }
            Token::CLASS => {
                let class_name = n.get_first_child(ast).unwrap();
                let extends_clause = class_name.get_next(ast).unwrap();
                let body = extends_clause.get_next(ast).unwrap();
                let is_class_expr = NodeUtil::is_class_expression(ast, n);
                self.walk_node(extends_clause, Some(n), ctx, mode, res);
                if !is_class_expr {
                    self.walk_node(class_name, Some(n), ctx, mode, res);
                }
                let Some(class_scope) = self.memoized_scopes.get(&n).copied() else {
                    res.actions
                        .push(SerialCheckAction::SubtreeDirect { n, parent, ctx });
                    return;
                };
                let inner_ctx = TypeCheckCtx {
                    scope: class_scope,
                    enclosing_function: ctx.enclosing_function,
                    in_global_scope: false,
                };
                if is_class_expr {
                    self.walk_node(class_name, Some(n), inner_ctx, mode, res);
                }
                self.walk_node(body, Some(n), inner_ctx, mode, res);
                res.actions
                    .push(SerialCheckAction::Visit { n, parent, ctx });
            }
            Token::CLASS_MEMBERS => {
                let mut child = n.get_first_child(ast);
                while let Some(c) = child {
                    let next = c.get_next(ast);
                    if c.is_computed_prop(ast) || c.is_computed_field_def(ast) {
                        self.walk_node(c.get_first_child(ast).unwrap(), Some(c), ctx, mode, res);
                    }
                    child = next;
                }
                let mut child = n.get_first_child(ast);
                while let Some(c) = child {
                    let next = c.get_next(ast);
                    match c.get_token(ast) {
                        Token::COMPUTED_PROP => {
                            self.walk_node(c.get_last_child(ast).unwrap(), Some(c), ctx, mode, res);
                            self.visit_ro(c, Some(n), ctx, mode, res);
                        }
                        Token::COMPUTED_FIELD_DEF => {
                            let Some(field_scope) = self.memoized_scopes.get(&c).copied() else {
                                res.actions.push(SerialCheckAction::SubtreeDirect {
                                    n: c,
                                    parent: Some(n),
                                    ctx,
                                });
                                child = next;
                                continue;
                            };
                            let field_ctx = TypeCheckCtx {
                                scope: field_scope,
                                enclosing_function: ctx.enclosing_function,
                                in_global_scope: false,
                            };
                            if c.has_two_children(ast) {
                                self.walk_node(
                                    c.get_last_child(ast).unwrap(),
                                    Some(c),
                                    field_ctx,
                                    mode,
                                    res,
                                );
                            }
                            self.visit_ro(c, Some(n), field_ctx, mode, res);
                        }
                        Token::MEMBER_FIELD_DEF => {
                            let Some(field_scope) = self.memoized_scopes.get(&c).copied() else {
                                res.actions.push(SerialCheckAction::SubtreeDirect {
                                    n: c,
                                    parent: Some(n),
                                    ctx,
                                });
                                child = next;
                                continue;
                            };
                            let field_ctx = TypeCheckCtx {
                                scope: field_scope,
                                enclosing_function: ctx.enclosing_function,
                                in_global_scope: false,
                            };
                            let mut fc = c.get_first_child(ast);
                            while let Some(f) = fc {
                                let fnext = f.get_next(ast);
                                self.walk_node(f, Some(c), field_ctx, mode, res);
                                fc = fnext;
                            }
                            self.visit_ro(c, Some(n), field_ctx, mode, res);
                        }
                        Token::BLOCK
                        | Token::MEMBER_FUNCTION_DEF
                        | Token::MEMBER_VARIABLE_DEF
                        | Token::GETTER_DEF
                        | Token::SETTER_DEF => {
                            self.walk_node(c, Some(n), ctx, mode, res);
                        }
                        other => panic!("Invalid class member: {other}"),
                    }
                    child = next;
                }
                res.actions
                    .push(SerialCheckAction::Visit { n, parent, ctx });
            }
            Token::MODULE_BODY => {
                let Some(mod_scope) = self.memoized_scopes.get(&n).copied() else {
                    res.actions
                        .push(SerialCheckAction::SubtreeDirect { n, parent, ctx });
                    return;
                };
                let inner_ctx = TypeCheckCtx {
                    scope: mod_scope,
                    enclosing_function: ctx.enclosing_function,
                    in_global_scope: false,
                };
                let mut child = n.get_first_child(ast);
                while let Some(c) = child {
                    let next = c.get_next(ast);
                    self.walk_node(c, Some(n), inner_ctx, mode, res);
                    child = next;
                }
                res.actions.push(SerialCheckAction::Visit {
                    n,
                    parent,
                    ctx: inner_ctx,
                });
            }
            Token::BLOCK => {
                let creates = n
                    .get_parent(ast)
                    .is_some_and(|p| !NodeUtil::is_switch_case(ast, p) && !p.is_catch(ast));
                let child_ctx = if creates {
                    let Some(block_scope) = self.memoized_scopes.get(&n).copied() else {
                        res.actions
                            .push(SerialCheckAction::SubtreeDirect { n, parent, ctx });
                        return;
                    };
                    TypeCheckCtx {
                        scope: block_scope,
                        enclosing_function: ctx.enclosing_function,
                        in_global_scope: false,
                    }
                } else {
                    ctx
                };
                let mut child = n.get_first_child(ast);
                while let Some(c) = child {
                    let next = c.get_next(ast);
                    self.walk_node(c, Some(n), child_ctx, mode, res);
                    child = next;
                }
                self.visit_ro(n, parent, ctx, mode, res);
            }
            Token::FOR
            | Token::FOR_IN
            | Token::FOR_OF
            | Token::FOR_AWAIT_OF
            | Token::SWITCH_BODY => {
                let Some(block_scope) = self.memoized_scopes.get(&n).copied() else {
                    res.actions
                        .push(SerialCheckAction::SubtreeDirect { n, parent, ctx });
                    return;
                };
                let child_ctx = TypeCheckCtx {
                    scope: block_scope,
                    enclosing_function: ctx.enclosing_function,
                    in_global_scope: false,
                };
                let mut child = n.get_first_child(ast);
                while let Some(c) = child {
                    let next = c.get_next(ast);
                    self.walk_node(c, Some(n), child_ctx, mode, res);
                    child = next;
                }
                self.visit_ro(n, parent, ctx, mode, res);
            }
            _ => {
                let mut child = n.get_first_child(ast);
                while let Some(c) = child {
                    let next = c.get_next(ast);
                    self.walk_node(c, Some(n), ctx, mode, res);
                    child = next;
                }
                self.visit_ro(n, parent, ctx, mode, res);
            }
        }
    }

    fn visit_ro(
        &self,
        n: NodeId,
        parent: Option<NodeId>,
        ctx: TypeCheckCtx,
        mode: SubtypingMode,
        res: &mut ParallelCheckResult,
    ) {
        let ast = self.ast;
        let existing_ty = n.get_jstype(ast);
        if let Some(ty) = existing_ty
            && !self.reg.is_well_formed_templatized_ro(ty, 0)
        {
            res.actions
                .push(SerialCheckAction::Visit { n, parent, ctx });
            return;
        }
        if ast.node_has_any_prop(n, 1 << closure_rhino::node::Prop::JSDOC_INFO as u8) {
            res.actions
                .push(SerialCheckAction::Visit { n, parent, ctx });
            return;
        }
        let n_parent = parent.unwrap_or_else(|| n.get_parent(ast).unwrap());
        let parent_tok = n_parent.get_token(ast);
        match parent_tok {
            Token::FUNCTION
                if n_parent.is_arrow_function(ast)
                    && !n.is_block(ast)
                    && n_parent.get_last_child(ast) == Some(n) =>
            {
                res.actions
                    .push(SerialCheckAction::Visit { n, parent, ctx });
                return;
            }
            Token::FOR_OF | Token::FOR_AWAIT_OF if n_parent.get_first_child(ast) == Some(n) => {
                res.actions
                    .push(SerialCheckAction::Visit { n, parent, ctx });
                return;
            }
            _ => {}
        }

        let token = n.get_token(ast);
        match token {
            Token::PARAM_LIST
            | Token::STRING_KEY
            | Token::MEMBER_FUNCTION_DEF
            | Token::COMPUTED_PROP
            | Token::MEMBER_FIELD_DEF
            | Token::COMPUTED_FIELD_DEF
            | Token::LABEL
            | Token::LABEL_NAME
            | Token::SWITCH
            | Token::SWITCH_BODY
            | Token::BREAK
            | Token::CATCH
            | Token::TRY
            | Token::SCRIPT
            | Token::EXPORT
            | Token::EXPORT_SPEC
            | Token::EXPORT_SPECS
            | Token::IMPORT
            | Token::IMPORT_SPEC
            | Token::IMPORT_SPECS
            | Token::IMPORT_STAR
            | Token::EXPR_RESULT
            | Token::BLOCK
            | Token::ROOT
            | Token::EMPTY
            | Token::DEFAULT_CASE
            | Token::CONTINUE
            | Token::DEBUGGER
            | Token::THROW
            | Token::DO
            | Token::IF
            | Token::WHILE
            | Token::FOR
            | Token::TEMPLATELIT_SUB
            | Token::ITER_REST
            | Token::OBJECT_REST
            | Token::DESTRUCTURING_LHS => {}
            Token::NULL
            | Token::NUMBER
            | Token::BIGINT
            | Token::ARRAYLIT
            | Token::REGEXP
            | Token::VOID
            | Token::STRINGLIT
            | Token::TYPEOF
            | Token::TEMPLATELIT
            | Token::TEMPLATELIT_STRING
            | Token::TRUE
            | Token::FALSE
            | Token::NOT
            | Token::DELPROP
            | Token::COMMA
            | Token::THIS
            | Token::SUPER
            | Token::NEW_TARGET
            | Token::IMPORT_META
            | Token::AWAIT
            | Token::AND
            | Token::HOOK
            | Token::OR
            | Token::COALESCE => {
                let Some(ty) = existing_ty else {
                    res.actions
                        .push(SerialCheckAction::Visit { n, parent, ctx });
                    return;
                };
                if !self.account_typeable_ro(ty, &mut res.typed_count, &mut res.unknown_count) {
                    res.actions
                        .push(SerialCheckAction::Visit { n, parent, ctx });
                }
            }
            Token::FUNCTION => {
                let Some(fn_ty) = existing_ty else {
                    res.actions
                        .push(SerialCheckAction::Visit { n, parent, ctx });
                    return;
                };
                let ok = NodeUtil::is_es6_constructor(ast, n)
                    || (fn_ty.get_type_class(self.reg) == JSTypeClass::FUNCTION
                        && !fn_ty.is_constructor(self.reg)
                        && !fn_ty.is_interface(self.reg)
                        && !n.is_async_generator_function(ast)
                        && !n.is_generator_function(ast)
                        && !n.is_async_function(ast));
                if !ok
                    || !self.account_typeable_ro(
                        fn_ty,
                        &mut res.typed_count,
                        &mut res.unknown_count,
                    )
                {
                    res.actions
                        .push(SerialCheckAction::Visit { n, parent, ctx });
                }
            }
            Token::NAME => {
                let is_function_name =
                    parent_tok == Token::FUNCTION && n_parent.get_first_child(ast) == Some(n);
                if is_function_name && n.get_string_ref(ast).is_empty() {
                    return;
                }
                let Some(ty) = existing_ty else {
                    res.actions
                        .push(SerialCheckAction::Visit { n, parent, ctx });
                    return;
                };
                let typeable = !(is_function_name
                    || matches!(
                        parent_tok,
                        Token::CATCH | Token::PARAM_LIST | Token::VAR | Token::LET | Token::CONST
                    )
                    || (matches!(
                        parent_tok,
                        Token::FOR_IN | Token::FOR_OF | Token::FOR_AWAIT_OF
                    ) && n_parent.get_first_child(ast) == Some(n)));
                if typeable
                    && !self.account_typeable_ro(ty, &mut res.typed_count, &mut res.unknown_count)
                {
                    res.actions
                        .push(SerialCheckAction::Visit { n, parent, ctx });
                }
            }
            Token::GETPROP => {
                let Some(prop_ty) = existing_ty else {
                    res.actions
                        .push(SerialCheckAction::Visit { n, parent, ctx });
                    return;
                };
                let obj_node = n.get_first_child(ast).unwrap();
                let Some(obj_ty) = obj_node.get_jstype(ast) else {
                    res.actions
                        .push(SerialCheckAction::Visit { n, parent, ctx });
                    return;
                };
                if self.reg.is_dict_or_struct_ro(obj_ty, true, 0) != Some(false) {
                    res.actions
                        .push(SerialCheckAction::Visit { n, parent, ctx });
                    return;
                }
                let is_lvalue =
                    parent_tok == Token::ASSIGN && n_parent.get_first_child(ast) == Some(n);
                let allow_union = !self.strict_missing_props_enabled || is_lvalue;
                if !self.is_ro_not_null_or_undef(obj_ty, allow_union, 0) {
                    res.actions
                        .push(SerialCheckAction::Visit { n, parent, ctx });
                    return;
                }
                let prop_ok = match self.reg.is_unknown_type_ro(prop_ty, 0) {
                    Some(false) => !prop_ty
                        .to_maybe_function_type(self.reg)
                        .is_some_and(|ft| ft.is_abstract(self.reg) && !ft.is_constructor(self.reg)),
                    Some(true) if prop_ty == self.unknown_ty => {
                        let missing_props_any = self.report_missing_properties
                            && (self.inexistent_props_enabled
                                || self.strict_missing_props_enabled
                                || self.possible_missing_props_enabled);
                        if obj_ty == self.unknown_ty {
                            !self.strict_missing_props_enabled
                                && !self.possible_missing_props_enabled
                        } else if !missing_props_any
                            && obj_ty.get_type_class(self.reg) != JSTypeClass::ENUM
                        {
                            true
                        } else {
                            matches!(
                                self.reg
                                    .lookup_object_prop_ro(obj_ty, n.get_string_ref(ast)),
                                Some(Some(_))
                            )
                        }
                    }
                    _ => false,
                };
                if !prop_ok {
                    res.actions
                        .push(SerialCheckAction::Visit { n, parent, ctx });
                    return;
                }
                if !is_lvalue
                    && !self.account_typeable_ro(
                        prop_ty,
                        &mut res.typed_count,
                        &mut res.unknown_count,
                    )
                {
                    res.actions
                        .push(SerialCheckAction::Visit { n, parent, ctx });
                }
            }
            Token::GETELEM => {
                if existing_ty.is_none() {
                    res.actions
                        .push(SerialCheckAction::Visit { n, parent, ctx });
                    return;
                }
                let Some(obj_ty) = n.get_first_child(ast).unwrap().get_jstype(ast) else {
                    res.actions
                        .push(SerialCheckAction::Visit { n, parent, ctx });
                    return;
                };
                let Some(idx_ty) = n.get_last_child(ast).unwrap().get_jstype(ast) else {
                    res.actions
                        .push(SerialCheckAction::Visit { n, parent, ctx });
                    return;
                };
                let ok = if idx_ty.is_symbol_value_type(self.reg) {
                    true
                } else if self.reg.is_unknown_type_ro(obj_ty, 0) == Some(true) {
                    idx_ty == self.string_ty
                        || idx_ty == self.number_ty
                        || self.reg.is_unknown_type_ro(idx_ty, 0) == Some(true)
                } else if obj_ty
                    .get_template_type_map(self.reg)
                    .has_template_key(self.object_index_key)
                {
                    false
                } else {
                    let raw = match obj_ty.get_type_class(self.reg) {
                        JSTypeClass::TEMPLATIZED => {
                            closure_jstype::templatized_type::TemplatizedType::get_referenced_type(
                                obj_ty, self.reg,
                            )
                        }
                        _ => obj_ty,
                    };
                    if raw == self.array_ty {
                        idx_ty == self.number_ty
                            || self.reg.is_unknown_type_ro(idx_ty, 0) == Some(true)
                    } else if self.reg.is_dict_or_struct_ro(obj_ty, false, 0) == Some(false)
                        && matches!(
                            raw.get_type_class(self.reg),
                            JSTypeClass::INSTANCE_OBJECT
                                | JSTypeClass::PROTOTYPE_OBJECT
                                | JSTypeClass::RECORD
                                | JSTypeClass::FUNCTION
                                | JSTypeClass::ENUM
                                | JSTypeClass::STRING
                                | JSTypeClass::ALL
                        )
                    {
                        idx_ty == self.string_ty
                            || self.reg.is_unknown_type_ro(idx_ty, 0) == Some(true)
                    } else {
                        false
                    }
                };
                if !ok {
                    res.actions
                        .push(SerialCheckAction::Visit { n, parent, ctx });
                }
            }
            Token::ASSIGN | Token::ASSIGN_OR | Token::ASSIGN_AND | Token::ASSIGN_COALESCE => {
                if existing_ty.is_none() {
                    res.actions
                        .push(SerialCheckAction::Visit { n, parent, ctx });
                    return;
                }
                let lvalue = n.get_first_child(ast).unwrap();
                let rvalue = n.get_last_child(ast).unwrap();
                let Some(right_ty) = rvalue.get_jstype(ast) else {
                    res.actions
                        .push(SerialCheckAction::Visit { n, parent, ctx });
                    return;
                };
                if lvalue.is_name(ast) && !lvalue.is_destructuring_pattern(ast) {
                    if let Ok(maybe_var) = ctx
                        .scope
                        .get_simple_var_in_arena(self.arena, lvalue.get_string_ref(ast))
                    {
                        if let Some(var) = maybe_var {
                            let vd = &self.arena.vars[var.index()];
                            if vd.type_inferred {
                                return;
                            }
                            if let Some(var_ty) = vd.type_
                                && self.reg.is_subtype_ro(right_ty, var_ty, mode, 0) == Some(true)
                            {
                                return;
                            }
                        } else if let Some(left_ty) = lvalue.get_jstype(ast)
                            && self.reg.is_subtype_ro(right_ty, left_ty, mode, 0) == Some(true)
                        {
                            return;
                        }
                    }
                } else if lvalue.is_get_prop(ast) {
                    let object = lvalue.get_first_child(ast).unwrap();
                    let prop_name = lvalue.get_string_ref(ast);
                    if let Some(obj_ty) = object.get_jstype(ast)
                        && !self.may_be_readonly_array_ro(obj_ty)
                        && !(object.is_get_prop(ast) && object.get_string_ref(ast) == "prototype")
                        && prop_name != "prototype"
                        && !obj_ty.is_function_type(self.reg)
                    {
                        if self.is_unknown_exact(obj_ty) {
                            if self.may_have_qualified_var_ro(ctx.scope, lvalue) == Some(false)
                                && let Some(left_ty) = lvalue.get_jstype(ast)
                                && self.reg.is_subtype_ro(right_ty, left_ty, mode, 0) == Some(true)
                            {
                                return;
                            }
                        } else if self.reg.is_unknown_type_ro(obj_ty, 0) == Some(false)
                            && !obj_ty.is_empty_type(self.reg)
                            && let Some(Some((prop_ty, inferred))) =
                                self.reg.lookup_object_prop_ro(obj_ty, prop_name)
                        {
                            if !inferred && self.reg.is_unknown_type_ro(prop_ty, 0) == Some(false) {
                                if self.reg.is_subtype_ro(right_ty, prop_ty, mode, 0) == Some(true)
                                {
                                    return;
                                }
                            } else if self.may_have_qualified_var_ro(ctx.scope, lvalue)
                                == Some(false)
                                && let Some(left_ty) = lvalue.get_jstype(ast)
                                && self.reg.is_subtype_ro(right_ty, left_ty, mode, 0) == Some(true)
                            {
                                return;
                            }
                        }
                    }
                }
                res.actions
                    .push(SerialCheckAction::Visit { n, parent, ctx });
            }
            Token::VAR | Token::LET | Token::CONST => {
                if matches!(
                    parent_tok,
                    Token::FOR_OF | Token::FOR_IN | Token::FOR_AWAIT_OF
                ) {
                    return;
                }
                let mut child = n.get_first_child(ast);
                while let Some(c) = child {
                    if !c.is_name(ast)
                        || ast
                            .node_has_any_prop(c, 1 << closure_rhino::node::Prop::JSDOC_INFO as u8)
                    {
                        res.actions
                            .push(SerialCheckAction::Visit { n, parent, ctx });
                        return;
                    }
                    if let Some(value) = c.get_first_child(ast) {
                        let Some(val_ty) = value.get_jstype(ast) else {
                            res.actions
                                .push(SerialCheckAction::Visit { n, parent, ctx });
                            return;
                        };
                        let ok = match ctx
                            .scope
                            .get_simple_var_in_arena(self.arena, c.get_string_ref(ast))
                        {
                            Ok(Some(var)) => {
                                let vd = &self.arena.vars[var.index()];
                                vd.type_inferred
                                    || vd.type_.is_some_and(|lt| {
                                        self.reg.is_subtype_ro(val_ty, lt, mode, 0) == Some(true)
                                    })
                            }
                            Ok(None) => c.get_jstype(ast).is_some_and(|lt| {
                                self.reg.is_subtype_ro(val_ty, lt, mode, 0) == Some(true)
                            }),
                            Err(()) => false,
                        };
                        if !ok {
                            res.actions
                                .push(SerialCheckAction::Visit { n, parent, ctx });
                            return;
                        }
                    }
                    child = c.get_next(ast);
                }
            }
            Token::NEW => {
                let Some(new_ty) = existing_ty else {
                    res.actions
                        .push(SerialCheckAction::Visit { n, parent, ctx });
                    return;
                };
                let ctor = n.get_first_child(ast).unwrap();
                let Some(ctor_ty) = ctor.get_jstype(ast) else {
                    res.actions
                        .push(SerialCheckAction::Visit { n, parent, ctx });
                    return;
                };
                let ok = ctor_ty.get_type_class(self.reg) == JSTypeClass::FUNCTION
                    && ctor_ty.is_constructor(self.reg)
                    && ctor_ty.has_instance_type(self.reg)
                    && !ctor_ty.is_abstract(self.reg)
                    && ctor_ty != self.symbol_ctor_ty
                    && ctor_ty != self.bigint_ctor_ty
                    && self.check_args_ro(ctor.get_next(ast), ctor_ty, mode);
                if !ok
                    || !self.account_typeable_ro(
                        new_ty,
                        &mut res.typed_count,
                        &mut res.unknown_count,
                    )
                {
                    res.actions
                        .push(SerialCheckAction::Visit { n, parent, ctx });
                }
            }
            Token::CALL | Token::OPTCHAIN_CALL => {
                let Some(call_ty) = existing_ty else {
                    res.actions
                        .push(SerialCheckAction::Visit { n, parent, ctx });
                    return;
                };
                if self
                    .coding_convention
                    .get_classes_defined_by_call(ast, n)
                    .is_some()
                {
                    res.actions
                        .push(SerialCheckAction::Visit { n, parent, ctx });
                    return;
                }
                let child = n.get_first_child(ast).unwrap();
                let Some(callee_ty) = child.get_jstype(ast) else {
                    res.actions
                        .push(SerialCheckAction::Visit { n, parent, ctx });
                    return;
                };
                let ok = if self.reg.is_unknown_type_ro(callee_ty, 0) == Some(true) {
                    true
                } else if callee_ty.get_type_class(self.reg) == JSTypeClass::FUNCTION {
                    let is_ctor = callee_ty.is_constructor(self.reg);
                    let this_ok = !callee_ty.is_ordinary_function(self.reg)
                        || NodeUtil::is_normal_or_opt_chain_get(ast, child)
                        || callee_ty.get_type_of_this(self.reg).is_some_and(|rt| {
                            self.reg.is_unknown_type_ro(rt, 0) == Some(true)
                                || rt == self.all_ty
                                || rt == self.void_ty
                                || rt.is_native_object_type(self.reg)
                        });
                    !is_ctor && this_ok && self.check_args_ro(child.get_next(ast), callee_ty, mode)
                } else {
                    false
                };
                if !ok {
                    res.actions
                        .push(SerialCheckAction::Visit { n, parent, ctx });
                    return;
                }
                let typeable = token == Token::OPTCHAIN_CALL || parent_tok != Token::EXPR_RESULT;
                if typeable
                    && !self.account_typeable_ro(
                        call_ty,
                        &mut res.typed_count,
                        &mut res.unknown_count,
                    )
                {
                    res.actions
                        .push(SerialCheckAction::Visit { n, parent, ctx });
                }
            }
            Token::EQ | Token::NE | Token::SHEQ | Token::SHNE => {
                let Some(ty) = existing_ty else {
                    res.actions
                        .push(SerialCheckAction::Visit { n, parent, ctx });
                    return;
                };
                let left = n.get_first_child(ast).unwrap();
                let right = n.get_last_child(ast).unwrap();
                if left.is_type_of(ast) || right.is_type_of(ast) {
                    res.actions
                        .push(SerialCheckAction::Visit { n, parent, ctx });
                    return;
                }
                let (Some(lt), Some(rt)) = (left.get_jstype(ast), right.get_jstype(ast)) else {
                    res.actions
                        .push(SerialCheckAction::Visit { n, parent, ctx });
                    return;
                };
                let indet = self.is_unknown_exact(lt)
                    || self.is_unknown_exact(rt)
                    || (lt == rt
                        && (lt == self.number_ty || lt == self.string_ty || lt == self.boolean_ty));
                if !indet
                    || !self.account_typeable_ro(ty, &mut res.typed_count, &mut res.unknown_count)
                {
                    res.actions
                        .push(SerialCheckAction::Visit { n, parent, ctx });
                }
            }
            Token::LT | Token::LE | Token::GT | Token::GE => {
                let Some(ty) = existing_ty else {
                    res.actions
                        .push(SerialCheckAction::Visit { n, parent, ctx });
                    return;
                };
                let left = n.get_first_child(ast).unwrap();
                let right = n.get_last_child(ast).unwrap();
                let (Some(lt), Some(rt)) = (left.get_jstype(ast), right.get_jstype(ast)) else {
                    res.actions
                        .push(SerialCheckAction::Visit { n, parent, ctx });
                    return;
                };
                let ok = (lt == self.number_ty || self.is_unknown_exact(lt))
                    && (rt == self.number_ty || self.is_unknown_exact(rt));
                if !ok
                    || !self.account_typeable_ro(ty, &mut res.typed_count, &mut res.unknown_count)
                {
                    res.actions
                        .push(SerialCheckAction::Visit { n, parent, ctx });
                }
            }
            Token::ADD => {
                let Some(ty) = existing_ty else {
                    res.actions
                        .push(SerialCheckAction::Visit { n, parent, ctx });
                    return;
                };
                if ty.is_no_type(self.reg)
                    || !self.account_typeable_ro(ty, &mut res.typed_count, &mut res.unknown_count)
                {
                    res.actions
                        .push(SerialCheckAction::Visit { n, parent, ctx });
                }
            }
            Token::SUB
            | Token::MUL
            | Token::DIV
            | Token::MOD
            | Token::EXPONENT
            | Token::BITOR
            | Token::BITXOR
            | Token::BITAND
            | Token::LSH
            | Token::RSH
            | Token::URSH => {
                let Some(ty) = existing_ty else {
                    res.actions
                        .push(SerialCheckAction::Visit { n, parent, ctx });
                    return;
                };
                let left = n.get_first_child(ast).unwrap();
                let right = n.get_last_child(ast).unwrap();
                let (Some(lt), Some(rt)) = (left.get_jstype(ast), right.get_jstype(ast)) else {
                    res.actions
                        .push(SerialCheckAction::Visit { n, parent, ctx });
                    return;
                };
                let ok = ty == self.number_ty
                    && (lt == self.number_ty || self.is_unknown_exact(lt))
                    && (rt == self.number_ty || self.is_unknown_exact(rt));
                if !ok
                    || !self.account_typeable_ro(ty, &mut res.typed_count, &mut res.unknown_count)
                {
                    res.actions
                        .push(SerialCheckAction::Visit { n, parent, ctx });
                }
            }
            Token::INC | Token::DEC => {
                let Some(ty) = existing_ty else {
                    res.actions
                        .push(SerialCheckAction::Visit { n, parent, ctx });
                    return;
                };
                let left = n.get_first_child(ast).unwrap();
                let ok = ty == self.number_ty
                    && left.is_name(ast)
                    && left
                        .get_jstype(ast)
                        .is_some_and(|lt| lt == self.number_ty || self.is_unknown_exact(lt));
                if !ok
                    || !self.account_typeable_ro(ty, &mut res.typed_count, &mut res.unknown_count)
                {
                    res.actions
                        .push(SerialCheckAction::Visit { n, parent, ctx });
                }
            }
            Token::RETURN => {
                if let Some(enclosing_fn) = ctx.enclosing_function
                    && !enclosing_fn.is_generator_function(ast)
                    && !enclosing_fn.is_async_function(ast)
                    && let Some(fn_ty) = enclosing_fn.get_jstype(ast)
                    && fn_ty.get_type_class(self.reg) == JSTypeClass::FUNCTION
                    && !fn_ty.is_constructor(self.reg)
                {
                    let ret_ty = fn_ty.get_return_type(self.reg);
                    let actual_ty = match n.get_first_child(ast) {
                        None => Some(self.void_ty),
                        Some(v) => v.get_jstype(ast),
                    };
                    if let Some(actual_ty) = actual_ty
                        && self.reg.is_subtype_ro(actual_ty, ret_ty, mode, 0) == Some(true)
                    {
                        return;
                    }
                }
                res.actions
                    .push(SerialCheckAction::Visit { n, parent, ctx });
            }
            _ => {
                res.actions
                    .push(SerialCheckAction::Visit { n, parent, ctx });
            }
        }
    }
}

impl TypeCheck {
    fn check_function_masks_variable(
        &self,
        compiler: &mut AbstractCompiler,
        outer_scope: TypedScope,
        n: NodeId,
    ) {
        let fn_name_node = n.get_first_child(compiler).unwrap();
        if fn_name_node.get_string_ref(compiler).is_empty() {
            return;
        }
        let name = fn_name_node.get_string(compiler);
        let var = outer_scope.get_var(compiler, name);
        if let Some(var) = var {
            let outer_var_type = var.get_type(compiler);
            if var
                .get_scope(compiler)
                .has_same_container_scope(compiler, outer_scope)
                && !outer_var_type.is_some_and(|ty| Self::is_function_type_instance(compiler, ty))
                && !TypeValidator::has_duplicate_declaration_suppression(
                    compiler,
                    var.get_name_node(compiler).expect("NullPointerException"),
                )
            {
                let var_name = var.get_name(compiler).to_string();
                Self::report(compiler, n, &FUNCTION_MASKS_VARIABLE, &[&var_name]);
            }
        }
    }

    #[inline]
    fn scope_for_direct(
        &mut self,
        compiler: &mut AbstractCompiler,
        n: NodeId,
        parent_scope: TypedScope,
    ) -> TypedScope {
        if let Some(sc) = self.scope_creator.as_mut() {
            if let Some(s) = sc.get_memoized_scope(n) {
                return s;
            }
            return sc.create_scope(compiler, n, Some(parent_scope));
        }
        panic!("missing scope_creator in TypeCheck")
    }

    /// Rust-only (performance divergence): direct monomorphized DFS over a JS subtree matching
    /// `NodeTraversal` + `TypeCheck` without `NodeTraversal` dispatch or scope-stack overhead.
    fn walk_js_direct_node(
        &mut self,
        compiler: &mut AbstractCompiler,
        n: NodeId,
        parent: Option<NodeId>,
        ctx: TypeCheckCtx,
        cur_script: &mut Option<NodeId>,
        cur_node: &mut Option<NodeId>,
    ) {
        *cur_node = Some(n);
        match n.get_token(compiler) {
            Token::SCRIPT => {
                *cur_script = Some(n);
                if NodeUtil::is_from_type_summary(compiler, n) {
                    return;
                }
                self.subtyping_mode = if J2clSourceUtils::is_j2cl_source_node(compiler, n) {
                    SubtypingMode::IGNORE_NULL_UNDEFINED
                } else {
                    SubtypingMode::NORMAL
                };
                self.validator.set_subtyping_mode(self.subtyping_mode);
                let mut child = n.get_first_child(compiler);
                while let Some(c) = child {
                    let next = c.get_next(compiler);
                    self.walk_js_direct_node(compiler, c, Some(n), ctx, cur_script, cur_node);
                    child = next;
                }
                *cur_node = Some(n);
                self.visit_with_ctx(compiler, ctx, n, parent);
            }
            Token::FUNCTION => {
                self.check_function_masks_variable(compiler, ctx.scope, n);
                let fn_name = n.get_first_child(compiler).unwrap();
                let is_fn_decl = parent.is_some() && NodeUtil::is_function_declaration(compiler, n);
                if is_fn_decl {
                    self.walk_js_direct_node(compiler, fn_name, Some(n), ctx, cur_script, cur_node);
                }
                let fn_scope = self.scope_for_direct(compiler, n, ctx.scope);
                let inner_ctx = TypeCheckCtx {
                    scope: fn_scope,
                    enclosing_function: Some(n),
                    in_global_scope: false,
                };
                if !is_fn_decl {
                    self.walk_js_direct_node(
                        compiler,
                        fn_name,
                        Some(n),
                        inner_ctx,
                        cur_script,
                        cur_node,
                    );
                }
                let args = fn_name.get_next(compiler).unwrap();
                let body = args.get_next(compiler).unwrap();
                self.walk_js_direct_node(compiler, args, Some(n), inner_ctx, cur_script, cur_node);
                self.walk_js_direct_node(compiler, body, Some(n), inner_ctx, cur_script, cur_node);
                *cur_node = Some(n);
                self.visit_with_ctx(compiler, ctx, n, parent);
            }
            Token::CLASS => {
                let class_name = n.get_first_child(compiler).unwrap();
                let extends_clause = class_name.get_next(compiler).unwrap();
                let body = extends_clause.get_next(compiler).unwrap();
                let is_class_expr = NodeUtil::is_class_expression(compiler, n);
                self.walk_js_direct_node(
                    compiler,
                    extends_clause,
                    Some(n),
                    ctx,
                    cur_script,
                    cur_node,
                );
                if !is_class_expr {
                    self.walk_js_direct_node(
                        compiler,
                        class_name,
                        Some(n),
                        ctx,
                        cur_script,
                        cur_node,
                    );
                }
                let class_scope = self.scope_for_direct(compiler, n, ctx.scope);
                let inner_ctx = TypeCheckCtx {
                    scope: class_scope,
                    enclosing_function: ctx.enclosing_function,
                    in_global_scope: false,
                };
                if is_class_expr {
                    self.walk_js_direct_node(
                        compiler,
                        class_name,
                        Some(n),
                        inner_ctx,
                        cur_script,
                        cur_node,
                    );
                }
                self.walk_js_direct_node(compiler, body, Some(n), inner_ctx, cur_script, cur_node);
                *cur_node = Some(n);
                self.visit_with_ctx(compiler, ctx, n, parent);
            }
            Token::CLASS_MEMBERS => {
                let mut child = n.get_first_child(compiler);
                while let Some(c) = child {
                    let next = c.get_next(compiler);
                    if c.is_computed_prop(compiler) || c.is_computed_field_def(compiler) {
                        self.walk_js_direct_node(
                            compiler,
                            c.get_first_child(compiler).unwrap(),
                            Some(c),
                            ctx,
                            cur_script,
                            cur_node,
                        );
                    }
                    child = next;
                }
                let mut child = n.get_first_child(compiler);
                while let Some(c) = child {
                    let next = c.get_next(compiler);
                    match c.get_token(compiler) {
                        Token::COMPUTED_PROP => {
                            self.walk_js_direct_node(
                                compiler,
                                c.get_last_child(compiler).unwrap(),
                                Some(c),
                                ctx,
                                cur_script,
                                cur_node,
                            );
                            *cur_node = Some(n);
                            self.visit_with_ctx(compiler, ctx, c, Some(n));
                        }
                        Token::COMPUTED_FIELD_DEF => {
                            let field_scope = self.scope_for_direct(compiler, c, ctx.scope);
                            let field_ctx = TypeCheckCtx {
                                scope: field_scope,
                                enclosing_function: ctx.enclosing_function,
                                in_global_scope: false,
                            };
                            if c.has_two_children(compiler) {
                                self.walk_js_direct_node(
                                    compiler,
                                    c.get_last_child(compiler).unwrap(),
                                    Some(c),
                                    field_ctx,
                                    cur_script,
                                    cur_node,
                                );
                            }
                            *cur_node = Some(n);
                            self.visit_with_ctx(compiler, field_ctx, c, Some(n));
                        }
                        Token::MEMBER_FIELD_DEF => {
                            let field_scope = self.scope_for_direct(compiler, c, ctx.scope);
                            let field_ctx = TypeCheckCtx {
                                scope: field_scope,
                                enclosing_function: ctx.enclosing_function,
                                in_global_scope: false,
                            };
                            let mut fc = c.get_first_child(compiler);
                            while let Some(f) = fc {
                                let fnext = f.get_next(compiler);
                                self.walk_js_direct_node(
                                    compiler,
                                    f,
                                    Some(c),
                                    field_ctx,
                                    cur_script,
                                    cur_node,
                                );
                                fc = fnext;
                            }
                            *cur_node = Some(c);
                            self.visit_with_ctx(compiler, field_ctx, c, Some(n));
                        }
                        Token::BLOCK
                        | Token::MEMBER_FUNCTION_DEF
                        | Token::MEMBER_VARIABLE_DEF
                        | Token::GETTER_DEF
                        | Token::SETTER_DEF => {
                            self.walk_js_direct_node(
                                compiler,
                                c,
                                Some(n),
                                ctx,
                                cur_script,
                                cur_node,
                            );
                        }
                        other => panic!("Invalid class member: {other}"),
                    }
                    child = next;
                }
                *cur_node = Some(n);
                self.visit_with_ctx(compiler, ctx, n, parent);
            }
            Token::MODULE_BODY => {
                let mod_scope = self.scope_for_direct(compiler, n, ctx.scope);
                let inner_ctx = TypeCheckCtx {
                    scope: mod_scope,
                    enclosing_function: ctx.enclosing_function,
                    in_global_scope: false,
                };
                let mut child = n.get_first_child(compiler);
                while let Some(c) = child {
                    let next = c.get_next(compiler);
                    self.walk_js_direct_node(compiler, c, Some(n), inner_ctx, cur_script, cur_node);
                    child = next;
                }
                *cur_node = Some(n);
                self.visit_with_ctx(compiler, inner_ctx, n, parent);
            }
            Token::BLOCK => {
                let creates = n.get_parent(compiler).is_some_and(|p| {
                    !NodeUtil::is_switch_case(compiler, p) && !p.is_catch(compiler)
                });
                let child_ctx = if creates {
                    let block_scope = self.scope_for_direct(compiler, n, ctx.scope);
                    TypeCheckCtx {
                        scope: block_scope,
                        enclosing_function: ctx.enclosing_function,
                        in_global_scope: false,
                    }
                } else {
                    ctx
                };
                let mut child = n.get_first_child(compiler);
                while let Some(c) = child {
                    let next = c.get_next(compiler);
                    self.walk_js_direct_node(compiler, c, Some(n), child_ctx, cur_script, cur_node);
                    child = next;
                }
                *cur_node = Some(n);
                self.visit_with_ctx(compiler, ctx, n, parent);
            }
            Token::FOR
            | Token::FOR_IN
            | Token::FOR_OF
            | Token::FOR_AWAIT_OF
            | Token::SWITCH_BODY => {
                let block_scope = self.scope_for_direct(compiler, n, ctx.scope);
                let child_ctx = TypeCheckCtx {
                    scope: block_scope,
                    enclosing_function: ctx.enclosing_function,
                    in_global_scope: false,
                };
                let mut child = n.get_first_child(compiler);
                while let Some(c) = child {
                    let next = c.get_next(compiler);
                    self.walk_js_direct_node(compiler, c, Some(n), child_ctx, cur_script, cur_node);
                    child = next;
                }
                *cur_node = Some(n);
                self.visit_with_ctx(compiler, ctx, n, parent);
            }
            _ => {
                let mut child = n.get_first_child(compiler);
                while let Some(c) = child {
                    let next = c.get_next(compiler);
                    self.walk_js_direct_node(compiler, c, Some(n), ctx, cur_script, cur_node);
                    child = next;
                }
                *cur_node = Some(n);
                self.visit_with_ctx(compiler, ctx, n, parent);
            }
        }
    }

    fn check_js_direct_or_parallel(
        &mut self,
        compiler: &mut AbstractCompiler,
        js_root: NodeId,
        top_scope: TypedScope,
        force_parallel: bool,
    ) {
        let root_ctx = TypeCheckCtx {
            scope: top_scope,
            enclosing_function: None,
            in_global_scope: top_scope.is_global(compiler),
        };
        let mut cur_script: Option<NodeId> = None;
        let mut cur_node: Option<NodeId> = Some(js_root);
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            if !js_root.is_root(compiler) || self.scope_creator.is_none() {
                self.walk_js_direct_node(
                    compiler,
                    js_root,
                    None,
                    root_ctx,
                    &mut cur_script,
                    &mut cur_node,
                );
                return;
            }
            let chars = crate::parallel_parse::root_source_chars(compiler, js_root);
            let max_threads = if force_parallel {
                2
            } else {
                crate::parallel_parse::parallel_thread_count_for_chars(64, 2, chars, 250_000, 6)
            };
            if max_threads < 2 {
                self.walk_js_direct_node(
                    compiler,
                    js_root,
                    None,
                    root_ctx,
                    &mut cur_script,
                    &mut cur_node,
                );
                return;
            }
            self.check_js_parallel_inner(
                compiler,
                js_root,
                top_scope,
                root_ctx,
                max_threads,
                &mut cur_script,
                &mut cur_node,
            );
        }));
        if let Err(err) = result {
            NodeTraversal::throw_unexpected_exception_at(compiler, cur_script, cur_node, err);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn check_js_parallel_inner(
        &mut self,
        compiler: &mut AbstractCompiler,
        js_root: NodeId,
        top_scope: TypedScope,
        root_ctx: TypeCheckCtx,
        max_threads: usize,
        cur_script: &mut Option<NodeId>,
        cur_node: &mut Option<NodeId>,
    ) {
        enum ScriptPlan {
            SliceRange {
                script: NodeId,
                mode: SubtypingMode,
                start_slice: usize,
                end_slice: usize,
                /// Optional post-slice visits in exact post-order (e.g. MODULE_BODY, SCRIPT).
                post_visits: Vec<(NodeId, Option<NodeId>, TypeCheckCtx)>,
            },
            DirectScript(NodeId),
        }

        let mut slices: Vec<ParallelCheckSlice> = Vec::new();
        let mut plans: Vec<ScriptPlan> = Vec::new();
        let mut scripts: Vec<NodeId> = Vec::new();
        let mut sc = js_root.get_first_child(compiler);
        while let Some(s) = sc {
            if s.is_script(compiler) && !NodeUtil::is_from_type_summary(compiler, s) {
                scripts.push(s);
            }
            sc = s.get_next(compiler);
        }
        let target_slices = (max_threads * 4).max(8);
        let multi_script = scripts.len() >= max_threads * 2;

        for &script in &scripts {
            let mode = if J2clSourceUtils::is_j2cl_source_node(compiler, script) {
                SubtypingMode::IGNORE_NULL_UNDEFINED
            } else {
                SubtypingMode::NORMAL
            };
            let first = script.get_first_child(compiler);
            let Some(first) = first else {
                plans.push(ScriptPlan::DirectScript(script));
                continue;
            };
            if multi_script {
                let start_slice = slices.len();
                let mut nodes = Vec::new();
                let mut c = Some(first);
                while let Some(ch) = c {
                    nodes.push((ch, Some(script), root_ctx));
                    c = ch.get_next(compiler);
                }
                slices.push(ParallelCheckSlice { mode, nodes });
                plans.push(ScriptPlan::SliceRange {
                    script,
                    mode,
                    start_slice,
                    end_slice: slices.len(),
                    post_visits: vec![(script, Some(js_root), root_ctx)],
                });
                continue;
            }
            // Single/few large scripts: split top-level statements, MODULE_BODY, or top-level IIFE.
            let is_single_child = first.get_next(compiler).is_none();
            if is_single_child
                && first.is_module_body(compiler)
                && let Some(mod_scope) = self
                    .scope_creator
                    .as_ref()
                    .unwrap()
                    .get_memoized_scope(first)
            {
                let mod_ctx = TypeCheckCtx {
                    scope: mod_scope,
                    enclosing_function: None,
                    in_global_scope: false,
                };
                let stmts: Vec<NodeId> = first.children(compiler).collect();
                let start_slice = slices.len();
                let chunk_sz = stmts.len().div_ceil(target_slices).max(1);
                for chunk in stmts.chunks(chunk_sz) {
                    slices.push(ParallelCheckSlice {
                        mode,
                        nodes: chunk.iter().map(|&s| (s, Some(first), mod_ctx)).collect(),
                    });
                }
                plans.push(ScriptPlan::SliceRange {
                    script,
                    mode,
                    start_slice,
                    end_slice: slices.len(),
                    post_visits: vec![
                        (first, Some(script), mod_ctx),
                        (script, Some(js_root), root_ctx),
                    ],
                });
                continue;
            }
            // Check for giant single-IIFE wrapper: `(function() { ... })()` (no extra call args).
            if is_single_child
                && first.is_expr_result(compiler)
                && let Some(call) = first.get_first_child(compiler)
                && call.is_call(compiler)
                && call.has_one_child(compiler)
                && let Some(func) = call.get_first_child(compiler)
                && func.is_function(compiler)
                && let Some(fn_name) = func.get_first_child(compiler)
                && fn_name.get_string_ref(compiler).is_empty()
                && fn_name.get_jstype(compiler).is_none()
                && !compiler
                    .ast
                    .node_has_any_prop(fn_name, 1 << closure_rhino::node::Prop::JSDOC_INFO as u8)
                && let Some(params) = fn_name.get_next(compiler)
                && !params.has_children(compiler)
                && params.get_jstype(compiler).is_none()
                && !compiler
                    .ast
                    .node_has_any_prop(params, 1 << closure_rhino::node::Prop::JSDOC_INFO as u8)
                && let Some(body) = params.get_next(compiler)
                && body.is_block(compiler)
                && body.has_children(compiler)
            {
                let sc_ref = self.scope_creator.as_ref().unwrap();
                if let (Some(fn_scope), Some(body_scope)) = (
                    sc_ref.get_memoized_scope(func),
                    sc_ref.get_memoized_scope(body),
                ) {
                    let stmts: Vec<NodeId> = body.children(compiler).collect();
                    if stmts.len() >= 16 {
                        let fn_ctx = TypeCheckCtx {
                            scope: fn_scope,
                            enclosing_function: Some(func),
                            in_global_scope: false,
                        };
                        let body_ctx = TypeCheckCtx {
                            scope: body_scope,
                            enclosing_function: Some(func),
                            in_global_scope: false,
                        };
                        let start_slice = slices.len();
                        let chunk_sz = stmts.len().div_ceil(target_slices).max(1);
                        for chunk in stmts.chunks(chunk_sz) {
                            slices.push(ParallelCheckSlice {
                                mode,
                                nodes: chunk.iter().map(|&s| (s, Some(body), body_ctx)).collect(),
                            });
                        }
                        plans.push(ScriptPlan::SliceRange {
                            script,
                            mode,
                            start_slice,
                            end_slice: slices.len(),
                            post_visits: vec![
                                (fn_name, Some(func), fn_ctx),
                                (params, Some(func), fn_ctx),
                                (body, Some(func), fn_ctx),
                                (func, Some(call), root_ctx),
                                (call, Some(first), root_ctx),
                                (first, Some(script), root_ctx),
                                (script, Some(js_root), root_ctx),
                            ],
                        });
                        continue;
                    }
                }
            }
            let stmts: Vec<NodeId> = script.children(compiler).collect();
            let start_slice = slices.len();
            if stmts.len() >= 8 {
                let chunk_sz = stmts.len().div_ceil(target_slices).max(1);
                for chunk in stmts.chunks(chunk_sz) {
                    slices.push(ParallelCheckSlice {
                        mode,
                        nodes: chunk.iter().map(|&s| (s, Some(script), root_ctx)).collect(),
                    });
                }
            } else {
                slices.push(ParallelCheckSlice {
                    mode,
                    nodes: stmts
                        .into_iter()
                        .map(|s| (s, Some(script), root_ctx))
                        .collect(),
                });
            }
            plans.push(ScriptPlan::SliceRange {
                script,
                mode,
                start_slice,
                end_slice: slices.len(),
                post_visits: vec![(script, Some(js_root), root_ctx)],
            });
        }

        if slices.is_empty() {
            self.walk_js_direct_node(compiler, js_root, None, root_ctx, cur_script, cur_node);
            return;
        }

        let unknown_ty = self.cached_unknown_type.unwrap();
        let checked_unknown_ty = self.cached_checked_unknown_type.unwrap();
        let all_ty = self.cached_all_type.unwrap();
        let number_ty = self.cached_number_type.unwrap();
        let string_ty = self.cached_string_type.unwrap();
        let boolean_ty = self.cached_boolean_type.unwrap();
        let void_ty = self.get_native_type(compiler, VOID_TYPE);
        let array_ty = self.get_native_type(compiler, ARRAY_TYPE);
        let readonly_array_ty = self
            .cached_readonly_array_type
            .unwrap_or_else(|| self.get_native_type(compiler, READONLY_ARRAY_TYPE));
        let symbol_ctor_ty = self.get_native_type(compiler, SYMBOL_OBJECT_FUNCTION_TYPE);
        let bigint_ctor_ty = self.get_native_type(compiler, BIGINT_OBJECT_FUNCTION_TYPE);
        let fn_proto_ty = self.get_native_type(compiler, JSTypeNative::FUNCTION_PROTOTYPE);
        let object_index_key = compiler.get_type_registry().get_object_index_key();
        let fn_is_non_null_ok = {
            let (reg, ast) = compiler.get_type_registry_and_ast();
            !fn_proto_ty.is_unknown_type(reg, ast)
        };
        let threads = max_threads.min(slices.len());

        // Dispatch largest slices first (LPT) so huge UMD/IIFE chunks start immediately at t=0,
        // while scattering results back by original slice index for exact deterministic order.
        let mut dispatch_order: Vec<(usize, usize)> = slices
            .iter()
            .enumerate()
            .map(|(i, s)| {
                let weight: usize = s
                    .nodes
                    .iter()
                    .map(|&(n, _, _)| n.get_length(compiler).max(1) as usize)
                    .sum();
                (i, weight)
            })
            .collect();
        dispatch_order.sort_unstable_by_key(|a| std::cmp::Reverse(a.1));

        let mut ordered_results: Vec<Option<ParallelCheckResult>> =
            (0..slices.len()).map(|_| None).collect();
        {
            let coding_convention = compiler.get_coding_convention();
            let ast = &compiler.ast;
            let reg = compiler
                .type_registry_if_present()
                .expect("type registry must exist during TypeCheck");
            let arena = compiler.typed_scope_arena();
            let memoized_scopes = self.scope_creator.as_ref().unwrap().memoized_scopes();
            let env = ParallelCheckEnv {
                ast,
                reg,
                arena,
                memoized_scopes,
                coding_convention,
                fn_is_non_null_ok,
                report_unknown_types: self.report_unknown_types,
                report_missing_properties: self.report_missing_properties,
                strict_missing_props_enabled: self.strict_missing_props_enabled,
                possible_missing_props_enabled: self.possible_missing_props_enabled,
                inexistent_props_enabled: self.inexistent_props_enabled,
                unknown_ty,
                checked_unknown_ty,
                all_ty,
                number_ty,
                string_ty,
                boolean_ty,
                void_ty,
                array_ty,
                readonly_array_ty,
                symbol_ctor_ty,
                bigint_ctor_ty,
                object_index_key,
            };
            let batches = crate::parallel_parse::run_scoped_indexed(
                "closure-typecheck",
                threads,
                &dispatch_order,
                |_pos, &(orig_idx, _)| {
                    let slice = &slices[orig_idx];
                    let mut res = ParallelCheckResult {
                        typed_count: 0,
                        unknown_count: 0,
                        actions: Vec::new(),
                    };
                    for &(n, parent, ctx) in &slice.nodes {
                        env.walk_node(n, parent, ctx, slice.mode, &mut res);
                    }
                    Some((orig_idx, res))
                },
            );
            for batch in batches {
                for (_pos, (orig_idx, res)) in batch {
                    ordered_results[orig_idx] = Some(res);
                }
            }
        }

        // Merge counts and replay serial actions in exact deterministic source order!
        for plan in plans {
            match plan {
                ScriptPlan::DirectScript(script) => {
                    self.walk_js_direct_node(
                        compiler,
                        script,
                        Some(js_root),
                        root_ctx,
                        cur_script,
                        cur_node,
                    );
                }
                ScriptPlan::SliceRange {
                    script,
                    mode,
                    start_slice,
                    end_slice,
                    post_visits,
                } => {
                    *cur_script = Some(script);
                    self.subtyping_mode = mode;
                    self.validator.set_subtyping_mode(mode);
                    for slot in &mut ordered_results[start_slice..end_slice] {
                        let res = slot.take().unwrap();
                        self.typed_count += res.typed_count;
                        self.unknown_count += res.unknown_count;
                        for action in res.actions {
                            match action {
                                SerialCheckAction::FunctionPreorder { n, outer_scope } => {
                                    *cur_node = Some(n);
                                    self.check_function_masks_variable(compiler, outer_scope, n);
                                }
                                SerialCheckAction::Visit { n, parent, ctx } => {
                                    *cur_node = Some(n);
                                    self.visit_with_ctx(compiler, ctx, n, parent);
                                }
                                SerialCheckAction::SubtreeDirect { n, parent, ctx } => {
                                    self.walk_js_direct_node(
                                        compiler, n, parent, ctx, cur_script, cur_node,
                                    );
                                }
                            }
                        }
                    }
                    for (n, parent, ctx) in post_visits {
                        *cur_node = Some(n);
                        self.visit_with_ctx(compiler, ctx, n, parent);
                    }
                }
            }
        }
        let _ = top_scope;
        *cur_node = Some(js_root);
        self.visit_with_ctx(compiler, root_ctx, js_root, None);
    }

    /// Rust-only (`CLOSURE_RS_PARALLEL_TYPECHECK=verify`): runs both the parallel read-only +
    /// direct walker and the full `NodeTraversal` reference path, asserting identical diagnostics,
    /// mismatches, `(typed_count, unknown_count, null_count)`, and per-node `JSType`s.
    fn check_js_verified(
        &mut self,
        compiler: &mut AbstractCompiler,
        js_root: NodeId,
        top_scope: TypedScope,
    ) {
        fn snapshot_types(ast: &Ast, n: NodeId, out: &mut Vec<(NodeId, Option<TypeId>)>) {
            out.push((n, n.get_jstype(ast)));
            let mut child = n.get_first_child(ast);
            while let Some(c) = child {
                snapshot_types(ast, c, out);
                child = c.get_next(ast);
            }
        }

        let mut orig_node_types = Vec::new();
        snapshot_types(&compiler.ast, js_root, &mut orig_node_types);
        let orig_counts = (self.typed_count, self.unknown_count, self.null_count);
        let orig_error_manager = compiler.get_error_manager_handle();
        let orig_validator = Arc::clone(&self.validator);

        // 1. Run parallel/direct path into an isolated error manager & validator.
        compiler.set_error_manager(Box::new(BlackHoleErrorManager::new()));
        let fast_validator = Arc::new(TypeValidator::new(compiler));
        self.validator = Arc::clone(&fast_validator);
        self.check_js_direct_or_parallel(compiler, js_root, top_scope, true);

        let fast_errors = compiler.get_errors();
        let fast_warnings = compiler.get_warnings();
        let fast_mismatches = fast_validator.get_mismatches();
        let fast_counts = (self.typed_count, self.unknown_count, self.null_count);
        let fast_node_types: Vec<Option<TypeId>> = orig_node_types
            .iter()
            .map(|&(n, _)| n.get_jstype(&compiler.ast))
            .collect();

        // 2. Restore original node JSTypes, counts, validator, and run full NodeTraversal.
        for &(n, orig_ty) in &orig_node_types {
            if n.get_jstype(&compiler.ast) != orig_ty {
                n.set_jstype(&mut compiler.ast, orig_ty);
            }
        }
        (self.typed_count, self.unknown_count, self.null_count) = orig_counts;
        self.validator = orig_validator;
        let full_captured = Arc::new(Mutex::new(BlackHoleErrorManager::new()));
        compiler.set_error_manager(Box::new(TeeErrorManager {
            real: Arc::clone(&orig_error_manager),
            captured: Arc::clone(&full_captured),
        }));
        let before_mismatches_len = self.validator.get_mismatches().len();
        self.run_traversal(compiler, js_root, top_scope);
        compiler.set_error_manager_handle(orig_error_manager);

        let full_errors = full_captured.lock().unwrap().get_errors();
        let full_warnings = full_captured.lock().unwrap().get_warnings();
        let full_mismatches = self.validator.get_mismatches()[before_mismatches_len..].to_vec();
        let full_counts = (self.typed_count, self.unknown_count, self.null_count);
        let full_node_types: Vec<Option<TypeId>> = orig_node_types
            .iter()
            .map(|&(n, _)| n.get_jstype(&compiler.ast))
            .collect();

        assert_eq!(
            fast_counts, full_counts,
            "CLOSURE_RS_PARALLEL_TYPECHECK=verify: typed/unknown/null counts differ"
        );
        assert_eq!(
            fast_errors, full_errors,
            "CLOSURE_RS_PARALLEL_TYPECHECK=verify: js error diagnostics differ"
        );
        assert_eq!(
            fast_warnings, full_warnings,
            "CLOSURE_RS_PARALLEL_TYPECHECK=verify: js warning diagnostics differ"
        );
        let mismatch_key =
            |compiler: &mut AbstractCompiler, list: &[crate::type_mismatch::TypeMismatch]| {
                let (reg, ast) = compiler.get_type_registry_and_ast();
                list.iter()
                    .map(|m| {
                        (
                            m.location(),
                            m.found().to_string(reg, ast),
                            m.required().to_string(reg, ast),
                        )
                    })
                    .collect::<Vec<_>>()
            };
        let fast_mm_keys = mismatch_key(compiler, &fast_mismatches);
        let full_mm_keys = mismatch_key(compiler, &full_mismatches);
        assert_eq!(
            fast_mm_keys, full_mm_keys,
            "CLOSURE_RS_PARALLEL_TYPECHECK=verify: js type mismatches differ"
        );
        if fast_node_types != full_node_types {
            for (idx, (&(n, _), (&ft, &rt))) in orig_node_types
                .iter()
                .zip(fast_node_types.iter().zip(full_node_types.iter()))
                .enumerate()
            {
                if ft != rt {
                    panic!(
                        "CLOSURE_RS_PARALLEL_TYPECHECK=verify: node JSType mismatch at idx={idx} node={} ({}): fast={ft:?}, full={rt:?}",
                        n.to_string(&compiler.ast),
                        n.get_location(&compiler.ast)
                    );
                }
            }
        }
    }
}

/// Rust-only: the TypeCheck's `TypedScopeCreator` as the NodeTraversal's scope creator (Java
/// hands the same object to `NodeTraversal.Builder#setScopeCreator`).
struct TypedScopeCreatorAdapter<'a>(&'a mut TypedScopeCreator);

impl ScopeCreator for TypedScopeCreatorAdapter<'_> {
    fn create_scope(
        &mut self,
        compiler: &mut AbstractCompiler,
        n: NodeId,
        parent: Option<ScopeId>,
    ) -> ScopeId {
        let parent = parent.map(AbstractScopeHandle::from);
        self.create_abstract_scope(compiler, n, parent)
            .untyped(compiler)
    }

    // port: TypedScopeCreator#createScope(Node,AbstractScope)
    fn create_abstract_scope(
        &mut self,
        compiler: &mut AbstractCompiler,
        n: NodeId,
        parent: Option<AbstractScopeHandle>,
    ) -> AbstractScopeHandle {
        // checkArgument(parent == null || parent instanceof TypedScope)
        let parent = parent.map(|parent| parent.typed(compiler));
        AbstractScopeHandle::Typed(self.0.create_scope(compiler, n, parent))
    }
}

/// Logs types for @logTypeInCompiler.
// port: TypeCheck.DebugTypeLogger
struct DebugTypeLogger {
    /// Output log file for @logTypeInCompiler.
    type_log_file: Option<Box<dyn LogFile>>,

    /// The node where we started logging, if we're logging.
    parent_node: Option<NodeId>,
}

impl DebugTypeLogger {
    // port: TypeCheck.DebugTypeLogger#DebugTypeLogger
    fn new(compiler: &AbstractCompiler) -> Self {
        let type_log_file = if compiler.is_debug_logging_enabled() {
            Some(compiler.create_or_reopen_log(
                "DebugTypeLogger",
                "types_logged_in_compiler.log",
                &[],
            ))
        } else {
            None
        };
        Self {
            type_log_file,
            parent_node: None,
        }
    }

    // port: TypeCheck.DebugTypeLogger#maybeStartLoggingAt
    fn maybe_start_logging_at(&mut self, compiler: &AbstractCompiler, n: NodeId) {
        // We don't log outside debug mode.
        if !compiler.is_debug_logging_enabled() {
            return;
        }

        // We're already logging.
        if self.parent_node.is_some() {
            return;
        }

        // We only start logging on @logTypeInCompiler.
        let info = n.get_jsdoc_info(compiler);
        if info.is_none() || !info.unwrap().get_log_type_in_compiler() {
            return;
        }

        // Otherwise start logging here.
        self.parent_node = Some(n);
    }

    // port: TypeCheck.DebugTypeLogger#stopLoggingIfThisIsWhereWeStarted
    fn stop_logging_if_this_is_where_we_started(&mut self, n: NodeId) {
        if Some(n) == self.parent_node {
            self.parent_node = None;
        }
    }

    // port: TypeCheck.DebugTypeLogger#close
    fn close(&mut self) {
        if let Some(type_log_file) = self.type_log_file.as_mut() {
            type_log_file.close();
        }
    }

    // port: TypeCheck.DebugTypeLogger#maybeLogTypeOfNode
    fn maybe_log_type_of_node(&mut self, compiler: &AbstractCompiler, n: NodeId) {
        // If we have no parent, we're not logging.
        if self.parent_node.is_none() {
            return;
        }

        if n.get_jstype(compiler).is_none() {
            return;
        }

        let text = n.to_string_with_options(
            compiler, /* printSource= */ true, /* printAnnotations= */ true,
            /* printType= */ true,
        );
        self.type_log_file
            .as_mut()
            .expect("NullPointerException")
            .log_string(&text);
    }
}
