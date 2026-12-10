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
/*
 * Copyright 2004 The Closure Compiler Authors.
 * Copyright 2008 The Closure Compiler Authors.
 * Copyright 2017 The Closure Compiler Authors.
 * Copyright 2018 The Closure Compiler Authors.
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
// Ported from closure-rs' own Java oracle tooling:
//   oracle/replay/helpers/com/google/javascript/jscomp/ReferenceCollectorTest_Helpers.java,
//   oracle/replay/src/com/google/javascript/jscomp/ReplayDsl.java,
//   oracle/replay/src/com/google/javascript/jscomp/ReplayValues.java.
// Ported from Closure Compiler (https://github.com/google/closure-compiler), commit ab8910a:
//   src/com/google/javascript/jscomp/AbstractVar.java,
//   src/com/google/javascript/jscomp/Reference.java,
//   src/com/google/javascript/jscomp/ReferenceCollection.java,
//   src/com/google/javascript/jscomp/ReferenceCollector.java,
//   src/com/google/javascript/jscomp/ReferenceMap.java,
//   src/com/google/javascript/jscomp/Scope.java.

//! Port of the replay helper `oracle/replay/helpers/.../ReferenceCollectorTest_Helpers.java`
//! (DSL names `ReferenceCollectorTest_Helpers.Anon<N>` and
//! `ReferenceCollectorTest_Helpers.Lambda_<testMethod>`, `ReferenceCollectorTest_Helpers.VarFilter_<testMethod>`):
//! the ReferenceCollector.Behavior callbacks and the varFilter ReferenceCollectorTest passes to
//! getProcessor, plus the replay constructor of
//! `ReferenceCollector(AbstractCompiler, Behavior, ScopeCreator, Predicate, boolean)` that
//! receives them.
//!
//! The callbacks only assert. Java throws the first failed assertion out of the traversal; the
//! Rust Behavior cannot return an error, so it keeps the first failure, skips its later checks
//! and the pass reports that failure after the traversal (a failed record either way).
use crate::{
    jscomp_api::Compiler,
    replay::replay_dsl::{Ctx, DslValue, NativeObject},
    throwable::Throwable,
};
use closure_jscomp::{
    abstract_var::AbstractVar,
    compiler_pass::CompilerPass,
    node_traversal::NodeTraversal,
    reference::Reference,
    reference_collection::ReferenceCollection,
    reference_collector::{Behavior, ReferenceCollector, VarFilter},
    reference_map::ReferenceMap,
    syntactic_scope_creator::SyntacticScopeCreator,
    var::VarId,
};
use closure_rhino::fast_hash::IndexMap;
use closure_rhino::{js_string::JsString, node::NodeId, token::Token};
use std::{cell::RefCell, rc::Rc};

const PREFIX: &str = "com.google.javascript.jscomp.ReferenceCollectorTest_Helpers$";

type Check = fn(&mut NodeTraversal<'_>, &dyn ReferenceMap) -> Result<(), Throwable>;

/// The `afterVisitNode` body of a generated Behavior: it appends names to the behavior's lists
/// (Java's captured local lists, fields of the generated class).
type Visit = fn(&mut [Vec<JsString>; 2], &mut NodeTraversal<'_>, NodeId, Option<&Reference>);

/// One generated `static final class ... implements Behavior`.
pub struct NativeBehavior {
    class: String,
    check: Check,
    visit: Option<Visit>,
    lists: [Vec<JsString>; 2],
    failure: Option<Throwable>,
}

impl NativeObject for NativeBehavior {
    // port: ReplayDsl#invoke (runtime declaring class)
    fn class_name(&self) -> &str {
        &self.class
    }
    // port: ReplayValues#findField (native object adapter)
    fn fields(&self) -> Result<IndexMap<String, DslValue>, Throwable> {
        Ok(IndexMap::<_, _>::default())
    }
    // port: ReplayDsl#invoke (receiver cast)
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }
}

impl Behavior for NativeBehavior {
    // port: ReferenceCollector.Behavior#afterVisitNode
    fn after_visit_node(
        &mut self,
        t: &mut NodeTraversal<'_>,
        n: NodeId,
        _parent: Option<NodeId>,
        added_reference: Option<&Reference>,
    ) {
        if let Some(visit) = self.visit {
            visit(&mut self.lists, t, n, added_reference);
        }
    }

    // port: ReferenceCollector.Behavior#afterExitScope
    fn after_exit_scope(&mut self, t: &mut NodeTraversal<'_>, reference_map: &dyn ReferenceMap) {
        if self.failure.is_none()
            && let Err(e) = (self.check)(t, reference_map)
        {
            self.failure = Some(e);
        }
    }
}

// port: ReplayDsl#helper (ReferenceCollectorTest_Helpers nested Behavior constructors)
pub fn entry(signature: &str) -> Option<crate::replay::registry::Entry> {
    let name = signature.strip_prefix(PREFIX)?.strip_suffix("#<init>()")?;
    if name == VAR_FILTER_REJECTING_Z {
        return Some(|_, a| {
            if !a.is_empty() {
                return Err(bad());
            }
            Ok(DslValue::Native(Rc::new(RefCell::new(NativeVarFilter))))
        });
    }
    BEHAVIORS
        .iter()
        .find(|(n, _)| *n == name)
        .map(|(_, constructor)| *constructor)
}

// port: ReferenceCollectorTest_Helpers.Anon1#Anon1 (and every other generated Behavior)
fn new_behavior(args: &[DslValue], name: &str, check: Check) -> Result<DslValue, Throwable> {
    new_visiting_behavior(args, name, check, None)
}

// port: ReferenceCollectorTest_Helpers.Anon17#Anon17 (and the other Behaviors with afterVisitNode)
fn new_visiting_behavior(
    args: &[DslValue],
    name: &str,
    check: Check,
    visit: Option<Visit>,
) -> Result<DslValue, Throwable> {
    if !args.is_empty() {
        return Err(bad());
    }
    Ok(DslValue::Native(Rc::new(RefCell::new(NativeBehavior {
        class: format!("{PREFIX}{name}"),
        check,
        visit,
        lists: [Vec::new(), Vec::new()],
        failure: None,
    }))))
}

const VAR_FILTER_REJECTING_Z: &str =
    "VarFilter_testBehavior_afterVisitNode_nullReferenceWhenRejectedByVarFilter";

/// `ReferenceCollectorTest_Helpers.VarFilter_testBehavior_afterVisitNode_nullReferenceWhenRejectedByVarFilter`.
struct NativeVarFilter;

impl NativeObject for NativeVarFilter {
    // port: ReplayDsl#invoke (runtime declaring class)
    fn class_name(&self) -> &str {
        "com.google.javascript.jscomp.ReferenceCollectorTest_Helpers$VarFilter_testBehavior_afterVisitNode_nullReferenceWhenRejectedByVarFilter"
    }
    // port: ReplayValues#findField (native object adapter)
    fn fields(&self) -> Result<IndexMap<String, DslValue>, Throwable> {
        Ok(IndexMap::<_, _>::default())
    }
    // port: ReplayDsl#invoke (receiver cast)
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }
}

/// The `varFilter` argument of the replayed constructor.
#[derive(Clone, Copy)]
enum VarFilterKind {
    /// `Predicates.alwaysTrue()` (recorded as the enum `Predicates$ObjectPredicate.ALWAYS_TRUE`).
    AlwaysTrue,
    /// The helper `VarFilter_testBehavior_afterVisitNode_nullReferenceWhenRejectedByVarFilter`.
    RejectingZ,
}

impl VarFilterKind {
    // port: Predicates.ObjectPredicate.ALWAYS_TRUE#apply / ReferenceCollectorTest_Helpers.VarFilter_testBehavior_afterVisitNode_nullReferenceWhenRejectedByVarFilter#apply
    fn filter(self) -> VarFilter<'static> {
        match self {
            Self::AlwaysTrue => Box::new(|_, _| true),
            Self::RejectingZ => Box::new(|compiler, v| AbstractVar::get_name(v, compiler) != "z"),
        }
    }
}

/// The `ReferenceCollector` built by getProcessor; the collector borrows its behavior and scope
/// creator, so it is created when the pass runs. The views of its reference map that
/// UnitRecorder#postCallSnapshot reads (pass.referenceMap) are taken right after `process`, while
/// the compiler is at hand; the collector does not change them afterwards.
struct NativeReferenceCollector {
    behavior: Rc<RefCell<dyn NativeObject>>,
    var_filter: VarFilterKind,
    collect_hoisted_functions_in_reference_order: bool,
    reference_map: Vec<(DslValue, DslValue)>,
}

impl NativeObject for NativeReferenceCollector {
    // port: ReplayDsl#invoke (runtime declaring class)
    fn class_name(&self) -> &str {
        "com.google.javascript.jscomp.ReferenceCollector"
    }
    // port: ReplayValues#findField (native object adapter)
    // UnitRecorder#collect reaches the behavior (no fields); the collector itself is the result
    // producer the recorder reads through getAllSymbols / getReferences.
    fn fields(&self) -> Result<IndexMap<String, DslValue>, Throwable> {
        let mut fields = IndexMap::<_, _>::default();
        fields.insert("behavior".into(), DslValue::Native(self.behavior.clone()));
        Ok(fields)
    }
    // port: ReferenceCollector#getAllSymbols / ReferenceCollector#getReferences
    fn call(&mut self, method: &str, args: Vec<DslValue>) -> Result<DslValue, Throwable> {
        match (method, args.as_slice()) {
            ("getAllSymbols", []) => Ok(DslValue::List(
                self.reference_map.iter().map(|(v, _)| v.clone()).collect(),
            )),
            ("getReferences", [DslValue::Native(var)]) => Ok(self
                .reference_map
                .iter()
                .find(|(v, _)| matches!(v, DslValue::Native(o) if Rc::ptr_eq(o, var)))
                .map_or(DslValue::Null, |(_, refs)| refs.clone())),
            _ => Err(Throwable::Unported(format!(
                "com.google.javascript.jscomp.ReferenceCollector#{method}"
            ))),
        }
    }
    // port: ReferenceCollector#process
    fn process(
        &mut self,
        compiler: &mut Compiler,
        externs: NodeId,
        root: NodeId,
    ) -> Result<(), Throwable> {
        let mut behavior = self.behavior.borrow_mut();
        let class = behavior.class_name().to_string();
        let behavior = behavior
            .as_any_mut()
            .downcast_mut::<NativeBehavior>()
            .ok_or(Throwable::Unported(class))?;
        let mut scope_creator = SyntacticScopeCreator::new();
        let mut collector = ReferenceCollector::new_with_hoisted_function_order(
            compiler,
            &mut *behavior,
            &mut scope_creator,
            self.var_filter.filter(),
            self.collect_hoisted_functions_in_reference_order,
        );
        CompilerPass::process(&mut collector, compiler, externs, root);
        self.reference_map.clear();
        for var in collector.get_all_symbols() {
            let refs = collector.get_references(var).ok_or_else(npe)?;
            let references = refs
                .iter()
                .map(|r| {
                    view(ReferenceView {
                        node: r.get_node(),
                        is_declaration: r.is_declaration(compiler),
                        is_initializing_declaration: r.is_initializing_declaration(compiler),
                        is_lvalue: r.is_lvalue(compiler),
                    })
                })
                .collect();
            let refs = view(ReferenceCollectionView {
                references,
                is_assigned_once_in_lifetime: refs.is_assigned_once_in_lifetime(compiler),
                is_well_defined: refs.is_well_defined(compiler),
            });
            let var = view(VarView {
                name: AbstractVar::get_name(var, compiler),
                scope_root: AbstractVar::get_scope_root(var, compiler),
            });
            self.reference_map.push((var, refs));
        }
        drop(collector);
        behavior.failure.take().map_or(Ok(()), Err)
    }
    // port: ReplayDsl#invoke (receiver cast)
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }
}

// port: ReplayDsl#invoke (native object identity)
fn view(o: impl NativeObject) -> DslValue {
    DslValue::Native(Rc::new(RefCell::new(o)))
}

/// `com.google.javascript.jscomp.Var`, read through `getName` and `getScopeRoot`.
struct VarView {
    name: JsString,
    scope_root: NodeId,
}

impl NativeObject for VarView {
    // port: ReplayDsl#invoke (runtime declaring class)
    fn class_name(&self) -> &str {
        "com.google.javascript.jscomp.Var"
    }
    // port: AbstractVar#getName / AbstractVar#getScopeRoot
    fn call(&mut self, method: &str, args: Vec<DslValue>) -> Result<DslValue, Throwable> {
        match (method, args.len()) {
            ("getName", 0) => Ok(DslValue::String(self.name.clone())),
            ("getScopeRoot", 0) => Ok(DslValue::Node(self.scope_root)),
            _ => Err(Throwable::Unported(format!(
                "{}#{method}",
                self.class_name()
            ))),
        }
    }
    // port: ReplayDsl#invoke (receiver cast)
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }
}

/// `com.google.javascript.jscomp.ReferenceCollection`.
struct ReferenceCollectionView {
    references: Vec<DslValue>,
    is_assigned_once_in_lifetime: bool,
    is_well_defined: bool,
}

impl NativeObject for ReferenceCollectionView {
    // port: ReplayDsl#invoke (runtime declaring class)
    fn class_name(&self) -> &str {
        "com.google.javascript.jscomp.ReferenceCollection"
    }
    // port: ReferenceCollection#isAssignedOnceInLifetime / ReferenceCollection#isWellDefined
    fn call(&mut self, method: &str, args: Vec<DslValue>) -> Result<DslValue, Throwable> {
        match (method, args.len()) {
            ("isAssignedOnceInLifetime", 0) => {
                Ok(DslValue::Bool(self.is_assigned_once_in_lifetime))
            }
            ("isWellDefined", 0) => Ok(DslValue::Bool(self.is_well_defined)),
            _ => Err(Throwable::Unported(format!(
                "{}#{method}",
                self.class_name()
            ))),
        }
    }
    // port: ReplayValues#findField (ReferenceCollection#references)
    fn fields(&self) -> Result<IndexMap<String, DslValue>, Throwable> {
        Ok(IndexMap::<_, _>::from_iter([(
            "references".to_string(),
            DslValue::List(self.references.clone()),
        )]))
    }
    // port: ReplayDsl#invoke (receiver cast)
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }
}

/// `com.google.javascript.jscomp.Reference`.
struct ReferenceView {
    node: NodeId,
    is_declaration: bool,
    is_initializing_declaration: bool,
    is_lvalue: bool,
}

impl NativeObject for ReferenceView {
    // port: ReplayDsl#invoke (runtime declaring class)
    fn class_name(&self) -> &str {
        "com.google.javascript.jscomp.Reference"
    }
    // port: Reference#getNode / #isDeclaration / #isInitializingDeclaration / #isLvalue
    fn call(&mut self, method: &str, args: Vec<DslValue>) -> Result<DslValue, Throwable> {
        match (method, args.len()) {
            ("getNode", 0) => Ok(DslValue::Node(self.node)),
            ("isDeclaration", 0) => Ok(DslValue::Bool(self.is_declaration)),
            ("isInitializingDeclaration", 0) => {
                Ok(DslValue::Bool(self.is_initializing_declaration))
            }
            ("isLvalue", 0) => Ok(DslValue::Bool(self.is_lvalue)),
            _ => Err(Throwable::Unported(format!(
                "{}#{method}",
                self.class_name()
            ))),
        }
    }
    // port: ReplayDsl#invoke (receiver cast)
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }
}

// port: ReferenceCollector#ReferenceCollector(AbstractCompiler,Behavior,ScopeCreator,Predicate,boolean)
pub fn reference_collector(_ctx: &mut Ctx, args: Vec<DslValue>) -> Result<DslValue, Throwable> {
    let [
        DslValue::Compiler(_),
        DslValue::Native(behavior),
        DslValue::Native(_creator),
        var_filter,
        DslValue::Bool(collect_hoisted_functions_in_reference_order),
    ] = args.as_slice()
    else {
        return Err(bad());
    };
    let var_filter = match var_filter {
        DslValue::Enum { class, name }
            if class == "com.google.common.base.Predicates$ObjectPredicate"
                && name == "ALWAYS_TRUE" =>
        {
            VarFilterKind::AlwaysTrue
        }
        DslValue::Native(f) if f.borrow_mut().as_any_mut().is::<NativeVarFilter>() => {
            VarFilterKind::RejectingZ
        }
        _ => return Err(bad()),
    };
    Ok(DslValue::Native(Rc::new(RefCell::new(
        NativeReferenceCollector {
            behavior: behavior.clone(),
            var_filter,
            collect_hoisted_functions_in_reference_order:
                *collect_hoisted_functions_in_reference_order,
            reference_map: vec![],
        },
    ))))
}

// port: ReferenceCollectorTest_Helpers.Anon17#afterVisitNode / Anon18#afterVisitNode / Anon19#afterVisitNode
fn visit_added_reference_names(
    lists: &mut [Vec<JsString>; 2],
    t: &mut NodeTraversal<'_>,
    _n: NodeId,
    added_reference: Option<&Reference>,
) {
    if let Some(added_reference) = added_reference {
        lists[0].push(added_reference.get_node().get_string(t));
    }
}

// port: ReferenceCollectorTest_Helpers.Anon20#afterVisitNode
fn visit_names_by_filter_result(
    lists: &mut [Vec<JsString>; 2],
    t: &mut NodeTraversal<'_>,
    n: NodeId,
    added_reference: Option<&Reference>,
) {
    if n.is_name(t) {
        if added_reference.is_some() {
            lists[0].push(n.get_string(t));
        } else {
            lists[1].push(n.get_string(t));
        }
    }
}

// port: ReferenceCollectorTest_Helpers.Anon17#afterExitScope (and Anon19, Anon20): empty
fn no_check(_t: &mut NodeTraversal<'_>, _rm: &dyn ReferenceMap) -> Result<(), Throwable> {
    Ok(())
}

// port: ReferenceCollectorTest_Helpers.Anon18#afterExitScope
fn anon18(t: &mut NodeTraversal<'_>, rm: &dyn ReferenceMap) -> Result<(), Throwable> {
    let scope = t.get_scope();
    if scope.is_global(t.get_compiler()) {
        let z = refs(t, rm, "z")?;
        // TODO(b/581117790): Even with collectHoistedFunctionsInReferenceOrder = true,
        // shouldTraverse() traverses `function f()` immediately on first AST encounter when
        // `f` has not been referenced yet, recording the read of `z` inside `f()` before
        // `let z;` rather than deferring traversal of `f()` until its first reference at
        // `f();`.
        declarations_are(t, z, &[false, true])?;
    }
    Ok(())
}

const BEHAVIORS: [(&str, crate::replay::registry::Entry); 35] = [
    ("Anon1", |_, a| new_behavior(&a, "Anon1", anon1)),
    ("Anon2", |_, a| new_behavior(&a, "Anon2", anon2)),
    ("Anon3", |_, a| new_behavior(&a, "Anon3", anon3)),
    ("Anon4", |_, a| new_behavior(&a, "Anon4", anon4)),
    ("Anon5", |_, a| new_behavior(&a, "Anon5", anon5)),
    ("Anon6", |_, a| new_behavior(&a, "Anon6", anon6)),
    ("Anon7", |_, a| new_behavior(&a, "Anon7", anon7)),
    ("Anon8", |_, a| new_behavior(&a, "Anon8", anon8)),
    ("Anon9", |_, a| new_behavior(&a, "Anon9", anon9)),
    ("Anon10", |_, a| new_behavior(&a, "Anon10", anon10)),
    ("Anon11", |_, a| new_behavior(&a, "Anon11", anon11)),
    ("Anon12", |_, a| new_behavior(&a, "Anon12", anon12)),
    ("Anon13", |_, a| new_behavior(&a, "Anon13", anon13)),
    ("Anon14", |_, a| new_behavior(&a, "Anon14", anon14)),
    ("Anon15", |_, a| new_behavior(&a, "Anon15", anon15)),
    ("Anon17", |_, a| {
        new_visiting_behavior(&a, "Anon17", no_check, Some(visit_added_reference_names))
    }),
    ("Anon18", |_, a| {
        new_visiting_behavior(&a, "Anon18", anon18, Some(visit_added_reference_names))
    }),
    ("Anon19", |_, a| {
        new_visiting_behavior(&a, "Anon19", no_check, Some(visit_added_reference_names))
    }),
    ("Anon20", |_, a| {
        new_visiting_behavior(&a, "Anon20", no_check, Some(visit_names_by_filter_result))
    }),
    ("Lambda_testIterableRest_declaration", |_, a| {
        new_behavior(
            &a,
            "Lambda_testIterableRest_declaration",
            lambda_test_iterable_rest_declaration,
        )
    }),
    ("Lambda_testObjectRest_declaration", |_, a| {
        new_behavior(
            &a,
            "Lambda_testObjectRest_declaration",
            lambda_test_object_rest_declaration,
        )
    }),
    ("Lambda_testClass", |_, a| {
        new_behavior(&a, "Lambda_testClass", lambda_test_class)
    }),
    ("Lambda_testClass_withInstantiation", |_, a| {
        new_behavior(
            &a,
            "Lambda_testClass_withInstantiation",
            lambda_test_class_with_instantiation,
        )
    }),
    (
        "Lambda_testClassExpression_assignedToConst_andInstantiated",
        |_, a| {
            new_behavior(
                &a,
                "Lambda_testClassExpression_assignedToConst_andInstantiated",
                lambda_test_class_expression_assigned_to_const_and_instantiated,
            )
        },
    ),
    (
        "Lambda_testNamedClassExpression_assignedToConst_andInstantiated",
        |_, a| {
            new_behavior(
                &a,
                "Lambda_testNamedClassExpression_assignedToConst_andInstantiated",
                lambda_test_named_class_expression_assigned_to_const_and_instantiated,
            )
        },
    ),
    (
        "Lambda_testClassField_referencingGlobalVariable_escapeIffInstanceFields",
        |_, a| {
            new_behavior(
                &a,
                "Lambda_testClassField_referencingGlobalVariable_escapeIffInstanceFields",
                lambda_test_class_field_referencing_global_variable_escape_iff_instance_fields,
            )
        },
    ),
    ("Lambda_testImport1", |_, a| {
        new_behavior(&a, "Lambda_testImport1", lambda_test_import1)
    }),
    ("Lambda_testImport2", |_, a| {
        new_behavior(&a, "Lambda_testImport2", lambda_test_import2)
    }),
    ("Lambda_testImport2_alternate", |_, a| {
        new_behavior(
            &a,
            "Lambda_testImport2_alternate",
            lambda_test_import2_alternate,
        )
    }),
    ("Lambda_testImport3", |_, a| {
        new_behavior(&a, "Lambda_testImport3", lambda_test_import3)
    }),
    ("Lambda_testImport4", |_, a| {
        new_behavior(&a, "Lambda_testImport4", lambda_test_import4)
    }),
    ("Lambda_testLetInLoopAssignedOnceInLifetime", |_, a| {
        new_behavior(
            &a,
            "Lambda_testLetInLoopAssignedOnceInLifetime",
            lambda_test_let_in_loop_assigned_once_in_lifetime,
        )
    }),
    (
        "Lambda_testDestructuringAssign_rhsCollectedBeforePattern",
        |_, a| {
            new_behavior(
                &a,
                "Lambda_testDestructuringAssign_rhsCollectedBeforePattern",
                lambda_test_destructuring_assign_rhs_collected_before_pattern,
            )
        },
    ),
    (
        "Lambda_testDefaultValueWithPropertyTarget_targetCollectedBeforeDefault",
        |_, a| {
            new_behavior(
                &a,
                "Lambda_testDefaultValueWithPropertyTarget_targetCollectedBeforeDefault",
                lambda_test_default_value_with_property_target_target_collected_before_default,
            )
        },
    ),
    (
        "Lambda_testDefaultValueWithNameTarget_defaultCollectedBeforeTarget",
        |_, a| {
            new_behavior(
                &a,
                "Lambda_testDefaultValueWithNameTarget_defaultCollectedBeforeTarget",
                lambda_test_default_value_with_name_target_default_collected_before_target,
            )
        },
    ),
];

// port: java.lang.NullPointerException (dereferencing a null result)
fn npe() -> Throwable {
    Throwable::Exception {
        class: "java.lang.NullPointerException".into(),
        message: None,
    }
}

// port: Scope#getVar
fn get_var(t: &mut NodeTraversal<'_>, name: &str) -> Option<VarId> {
    let scope = t.get_scope();
    scope.get_var(t.get_compiler(), JsString::from(name))
}

// port: ReferenceMap#getReferences (rm.getReferences(t.getScope().getVar(name)), null-checked
// where the test dereferences it)
fn refs<'m>(
    t: &mut NodeTraversal<'_>,
    rm: &'m dyn ReferenceMap,
    name: &str,
) -> Result<&'m ReferenceCollection, Throwable> {
    let var = get_var(t, name).ok_or_else(npe)?;
    rm.get_references(var).ok_or_else(npe)
}

// port: Truth BooleanSubject#isTrue / #isFalse
fn assert_bool(actual: bool, expected: bool) -> Result<(), Throwable> {
    crate::throwable::assert_that(actual == expected, format!("expected to be {expected}"))
}

// port: ReferenceCollection#isAssignedOnceInLifetime
fn assigned_once(t: &mut NodeTraversal<'_>, x: &ReferenceCollection) -> bool {
    x.is_assigned_once_in_lifetime(t.get_compiler())
}

// port: ReferenceCollection#isWellDefined
fn well_defined(t: &NodeTraversal<'_>, x: &ReferenceCollection) -> bool {
    x.is_well_defined(t)
}

// port: assertThat(x).comparingElementsUsing(IS_DECLARATION).containsExactly(...).inOrder()
fn declarations_are(
    t: &NodeTraversal<'_>,
    x: &ReferenceCollection,
    expected: &[bool],
) -> Result<(), Throwable> {
    let actual = x.iter().map(|r| r.is_declaration(t)).collect::<Vec<_>>();
    crate::throwable::assert_that(
        actual == expected,
        format!("isDeclaration() is {actual:?}, expected {expected:?} in order"),
    )
}

// port: assertNode(x.references.get(i).getBasicBlock().getRoot()).hasType(token)
fn block_root_has_type(
    t: &NodeTraversal<'_>,
    x: &ReferenceCollection,
    i: usize,
    token: Token,
) -> Result<(), Throwable> {
    let reference = x.references.get(i).ok_or_else(|| Throwable::Exception {
        class: "java.lang.IndexOutOfBoundsException".into(),
        message: None,
    })?;
    let root = reference.get_basic_block().ok_or_else(npe)?.get_root();
    crate::throwable::assert_that(
        root.get_token(t) == token,
        format!("expected node of type {token:?}"),
    )
}

// port: assertNode(x.references.get(i).getBasicBlock().getParent().getRoot()).hasType(token)
fn block_parent_root_has_type(
    t: &NodeTraversal<'_>,
    x: &ReferenceCollection,
    i: usize,
    token: Token,
) -> Result<(), Throwable> {
    let reference = x.references.get(i).ok_or_else(|| Throwable::Exception {
        class: "java.lang.IndexOutOfBoundsException".into(),
        message: None,
    })?;
    let block = reference.get_basic_block().ok_or_else(npe)?;
    let root = block.get_parent().ok_or_else(npe)?.get_root();
    crate::throwable::assert_that(
        root.get_token(t) == token,
        format!("expected node of type {token:?}"),
    )
}

// port: assertThat(x).comparingElementsUsing(IS_LVALUE).containsExactly(...).inOrder()
fn lvalues_are(
    t: &NodeTraversal<'_>,
    x: &ReferenceCollection,
    expected: &[bool],
) -> Result<(), Throwable> {
    let actual = x.iter().map(|r| r.is_lvalue(t)).collect::<Vec<_>>();
    crate::throwable::assert_that(
        actual == expected,
        format!("isLvalue() is {actual:?}, expected {expected:?} in order"),
    )
}

// port: assertThat(x.references.get(i).getParent().isX()).isTrue()
fn parent_has_type(
    t: &NodeTraversal<'_>,
    x: &ReferenceCollection,
    i: usize,
    token: Token,
) -> Result<(), Throwable> {
    let reference = x.references.get(i).ok_or_else(|| Throwable::Exception {
        class: "java.lang.IndexOutOfBoundsException".into(),
        message: None,
    })?;
    assert_bool(reference.get_parent(t).get_token(t) == token, true)
}

// port: IterableSubject#hasSize
fn has_size(x: &ReferenceCollection, size: usize) -> Result<(), Throwable> {
    crate::throwable::assert_that(
        x.references.len() == size,
        format!("expected to have size {size}"),
    )
}

// port: ReferenceCollectorTest_Helpers.Anon1#afterExitScope
fn anon1(t: &mut NodeTraversal<'_>, rm: &dyn ReferenceMap) -> Result<(), Throwable> {
    let scope = t.get_scope();
    if scope.is_block_scope(t.get_compiler())
        && scope
            .get_parent(t.get_compiler())
            .ok_or_else(npe)?
            .is_function_block_scope(t.get_compiler())
    {
        let y = refs(t, rm, "y")?;
        assert_bool(assigned_once(t, y), true)?;
        assert_bool(well_defined(t, y), true)?;
    }
    Ok(())
}

// port: ReferenceCollectorTest_Helpers.Anon2#afterExitScope
fn anon2(t: &mut NodeTraversal<'_>, rm: &dyn ReferenceMap) -> Result<(), Throwable> {
    let scope = t.get_scope();
    if scope.is_block_scope(t.get_compiler()) {
        let x = refs(t, rm, "x")?;
        assert_bool(assigned_once(t, x), false)?;
    }
    Ok(())
}

// port: ReferenceCollectorTest_Helpers.Anon3#afterExitScope
fn anon3(t: &mut NodeTraversal<'_>, rm: &dyn ReferenceMap) -> Result<(), Throwable> {
    let scope = t.get_scope();
    if scope.is_global(t.get_compiler()) {
        let x = refs(t, rm, "x")?;
        assert_bool(assigned_once(t, x), false)?;
    }
    Ok(())
}

// port: ReferenceCollectorTest_Helpers.Anon4#afterExitScope
fn anon4(t: &mut NodeTraversal<'_>, rm: &dyn ReferenceMap) -> Result<(), Throwable> {
    let scope = t.get_scope();
    if scope.is_function_scope(t.get_compiler()) {
        let x = refs(t, rm, "x")?;
        assert_bool(assigned_once(t, x), true)?;
    }
    Ok(())
}

// port: ReferenceCollectorTest_Helpers.Anon5#afterExitScope
fn anon5(t: &mut NodeTraversal<'_>, rm: &dyn ReferenceMap) -> Result<(), Throwable> {
    let scope = t.get_scope();
    if scope.is_function_scope(t.get_compiler()) {
        let x = refs(t, rm, "x")?;
        assert_bool(assigned_once(t, x), false)?;
    }
    Ok(())
}

// port: ReferenceCollectorTest_Helpers.Anon6#afterExitScope
fn anon6(t: &mut NodeTraversal<'_>, rm: &dyn ReferenceMap) -> Result<(), Throwable> {
    let scope = t.get_scope();
    if scope.is_function_block_scope(t.get_compiler()) {
        let x = refs(t, rm, "x")?;
        assert_bool(assigned_once(t, x), true)?;
    }
    Ok(())
}

// port: ReferenceCollectorTest_Helpers.Anon7#afterExitScope
fn anon7(t: &mut NodeTraversal<'_>, rm: &dyn ReferenceMap) -> Result<(), Throwable> {
    let scope = t.get_scope();
    if scope.is_block_scope(t.get_compiler()) && !scope.is_function_block_scope(t.get_compiler()) {
        let x = refs(t, rm, "x")?;
        assert_bool(assigned_once(t, x), true)?;
    }
    Ok(())
}

// port: ReferenceCollectorTest_Helpers.Anon8#afterExitScope
fn anon8(t: &mut NodeTraversal<'_>, rm: &dyn ReferenceMap) -> Result<(), Throwable> {
    catch_e_and_y(t, rm)
}

// port: ReferenceCollectorTest_Helpers.Anon9#afterExitScope
fn anon9(t: &mut NodeTraversal<'_>, rm: &dyn ReferenceMap) -> Result<(), Throwable> {
    catch_e_and_y(t, rm)
}

// port: ReferenceCollectorTest_Helpers.Anon10#afterExitScope
fn anon10(t: &mut NodeTraversal<'_>, rm: &dyn ReferenceMap) -> Result<(), Throwable> {
    catch_e_and_y(t, rm)
}

// port: ReferenceCollectorTest_Helpers.Anon8#afterExitScope (body shared verbatim by Anon9, Anon10)
fn catch_e_and_y(t: &mut NodeTraversal<'_>, rm: &dyn ReferenceMap) -> Result<(), Throwable> {
    let scope = t.get_scope();
    if scope.is_catch_scope(t.get_compiler()) {
        let e = refs(t, rm, "e")?;
        assert_bool(assigned_once(t, e), true)?;
        let y = refs(t, rm, "y")?;
        assert_bool(assigned_once(t, y), true)?;
        assert_bool(well_defined(t, y), true)?;
    }
    Ok(())
}

// port: ReferenceCollectorTest_Helpers.Anon11#afterExitScope
fn anon11(t: &mut NodeTraversal<'_>, rm: &dyn ReferenceMap) -> Result<(), Throwable> {
    let scope = t.get_scope();
    if scope.is_global(t.get_compiler()) {
        let x = refs(t, rm, "x")?;
        has_size(x, 3)?;
        block_root_has_type(t, x, 0, Token::ROOT)?;
        block_root_has_type(t, x, 1, Token::ROOT)?;
        // The case body is its own block, nested in the CASE's block, because it can be
        // reached by fallthrough without evaluating the case test.
        block_root_has_type(t, x, 2, Token::BLOCK)?;
        block_parent_root_has_type(t, x, 2, Token::CASE)?;
    }
    Ok(())
}

// port: ReferenceCollectorTest_Helpers.Anon12#afterExitScope
fn anon12(t: &mut NodeTraversal<'_>, rm: &dyn ReferenceMap) -> Result<(), Throwable> {
    let scope = t.get_scope();
    if scope.is_global(t.get_compiler()) {
        let x = refs(t, rm, "x")?;
        has_size(x, 4)?;
        // first child of || is not a boundary, but the second child is.
        block_root_has_type(t, x, 0, Token::ROOT)?;
        block_root_has_type(t, x, 1, Token::ROOT)?;
        block_root_has_type(t, x, 2, Token::NAME)?;
        // second child of `y = (x = 1)` is a boundary
        block_root_has_type(t, x, 3, Token::ASSIGN)?;
    }
    Ok(())
}

// port: ReferenceCollectorTest_Helpers.Anon13#afterExitScope
fn anon13(t: &mut NodeTraversal<'_>, rm: &dyn ReferenceMap) -> Result<(), Throwable> {
    let scope = t.get_scope();
    if scope.is_global(t.get_compiler()) {
        let x = refs(t, rm, "x")?;
        has_size(x, 3)?;
        block_root_has_type(t, x, 0, Token::ROOT)?;
        block_root_has_type(t, x, 1, Token::ROOT)?;
        // first child of ?? is not a boundary, but the second child is.
        block_root_has_type(t, x, 2, Token::ASSIGN)?;
    }
    Ok(())
}

// port: ReferenceCollectorTest_Helpers.Anon14#afterExitScope
fn anon14(t: &mut NodeTraversal<'_>, rm: &dyn ReferenceMap) -> Result<(), Throwable> {
    let scope = t.get_scope();
    if scope.is_global(t.get_compiler()) {
        let x = refs(t, rm, "x")?;
        has_size(x, 3)?;
        block_root_has_type(t, x, 0, Token::ROOT)?;
        block_root_has_type(t, x, 1, Token::ROOT)?;
        // first child of `?.` is not a boundary, but the second child is.
        block_root_has_type(t, x, 2, Token::ASSIGN)?;
    }
    Ok(())
}

// port: ReferenceCollectorTest_Helpers.Anon15#afterExitScope
fn anon15(t: &mut NodeTraversal<'_>, rm: &dyn ReferenceMap) -> Result<(), Throwable> {
    let scope = t.get_scope();
    if scope.is_function_block_scope(t.get_compiler()) && {
        let root = t.get_scope_root().ok_or_else(npe)?;
        let parent = root.get_parent(t).ok_or_else(npe)?;
        let first = parent.get_first_child(t).ok_or_else(npe)?;
        first.matches_name(t, "m")
    } {
        let this = refs(t, rm, "self")?;
        let escaped = this.is_escaped(t.get_compiler());
        assert_bool(escaped, false)?;
    }
    Ok(())
}

// port: ReferenceCollectorTest_Helpers.Lambda_testIterableRest_declaration#afterExitScope
fn lambda_test_iterable_rest_declaration(
    t: &mut NodeTraversal<'_>,
    rm: &dyn ReferenceMap,
) -> Result<(), Throwable> {
    let arr_reference_collection = refs(t, rm, "arr")?;
    declarations_are(t, arr_reference_collection, &[true, false])
}

// port: ReferenceCollectorTest_Helpers.Lambda_testDestructuringAssign_rhsCollectedBeforePattern#afterExitScope
fn lambda_test_destructuring_assign_rhs_collected_before_pattern(
    t: &mut NodeTraversal<'_>,
    rm: &dyn ReferenceMap,
) -> Result<(), Throwable> {
    let x_refs = refs(t, rm, "x")?;
    // declaration, read in the RHS, then write in the pattern
    lvalues_are(t, x_refs, &[true, false, true])?;
    parent_has_type(t, x_refs, 1, Token::ARRAYLIT)?;
    parent_has_type(t, x_refs, 2, Token::ARRAY_PATTERN)
}

// port: ReferenceCollectorTest_Helpers.Lambda_testDefaultValueWithPropertyTarget_targetCollectedBeforeDefault#afterExitScope
fn lambda_test_default_value_with_property_target_target_collected_before_default(
    t: &mut NodeTraversal<'_>,
    rm: &dyn ReferenceMap,
) -> Result<(), Throwable> {
    let x_refs = refs(t, rm, "x")?;
    has_size(x_refs, 3)?;
    // `o[x]` is evaluated before the default value `x`.
    parent_has_type(t, x_refs, 1, Token::GETELEM)?;
    parent_has_type(t, x_refs, 2, Token::DEFAULT_VALUE)
}

// port: ReferenceCollectorTest_Helpers.Lambda_testDefaultValueWithNameTarget_defaultCollectedBeforeTarget#afterExitScope
fn lambda_test_default_value_with_name_target_default_collected_before_target(
    t: &mut NodeTraversal<'_>,
    rm: &dyn ReferenceMap,
) -> Result<(), Throwable> {
    let x_refs = refs(t, rm, "x")?;
    lvalues_are(t, x_refs, &[true, false, true])
}

// port: ReferenceCollectorTest_Helpers.Lambda_testObjectRest_declaration#afterExitScope
fn lambda_test_object_rest_declaration(
    t: &mut NodeTraversal<'_>,
    rm: &dyn ReferenceMap,
) -> Result<(), Throwable> {
    let obj_reference_collection = refs(t, rm, "obj")?;
    declarations_are(t, obj_reference_collection, &[true, false])
}

// port: ReferenceCollectorTest_Helpers.Lambda_testClass#afterExitScope
fn lambda_test_class(t: &mut NodeTraversal<'_>, rm: &dyn ReferenceMap) -> Result<(), Throwable> {
    let scope = t.get_scope();
    if scope.is_global(t.get_compiler()) {
        let x = refs(t, rm, "Foo")?;
        assert_bool(assigned_once(t, x), true)?;
        assert_bool(well_defined(t, x), true)?;
        declarations_are(t, x, &[true])?;
    }
    Ok(())
}

// port: ReferenceCollectorTest_Helpers.Lambda_testClass_withInstantiation#afterExitScope
fn lambda_test_class_with_instantiation(
    t: &mut NodeTraversal<'_>,
    rm: &dyn ReferenceMap,
) -> Result<(), Throwable> {
    let scope = t.get_scope();
    if scope.is_global(t.get_compiler()) {
        let x = refs(t, rm, "Foo")?;
        assert_bool(assigned_once(t, x), true)?;
        // TODO(lharker): we should consider this well-defined.
        assert_bool(well_defined(t, x), false)?;
        declarations_are(t, x, &[true, false])?;
    }
    Ok(())
}

// port: ReferenceCollectorTest_Helpers.Lambda_testClassExpression_assignedToConst_andInstantiated#afterExitScope
fn lambda_test_class_expression_assigned_to_const_and_instantiated(
    t: &mut NodeTraversal<'_>,
    rm: &dyn ReferenceMap,
) -> Result<(), Throwable> {
    global_foo_assigned_once_and_well_defined(t, rm)
}

// port: ReferenceCollectorTest_Helpers.Lambda_testNamedClassExpression_assignedToConst_andInstantiated#afterExitScope
fn lambda_test_named_class_expression_assigned_to_const_and_instantiated(
    t: &mut NodeTraversal<'_>,
    rm: &dyn ReferenceMap,
) -> Result<(), Throwable> {
    global_foo_assigned_once_and_well_defined(t, rm)
}

// port: ReferenceCollectorTest_Helpers.Lambda_testClassExpression_assignedToConst_andInstantiated#afterExitScope
// (body shared verbatim by Lambda_testNamedClassExpression_assignedToConst_andInstantiated)
fn global_foo_assigned_once_and_well_defined(
    t: &mut NodeTraversal<'_>,
    rm: &dyn ReferenceMap,
) -> Result<(), Throwable> {
    let scope = t.get_scope();
    if scope.is_global(t.get_compiler()) {
        let x = refs(t, rm, "Foo")?;
        assert_bool(assigned_once(t, x), true)?;
        assert_bool(well_defined(t, x), true)?;
    }
    Ok(())
}

// port: ReferenceCollectorTest_Helpers.Lambda_testClassField_referencingGlobalVariable_escapeIffInstanceFields#afterExitScope
fn lambda_test_class_field_referencing_global_variable_escape_iff_instance_fields(
    t: &mut NodeTraversal<'_>,
    rm: &dyn ReferenceMap,
) -> Result<(), Throwable> {
    let scope = t.get_scope();
    if scope.is_global(t.get_compiler()) {
        let instance1 = refs(t, rm, "instance1")?;
        let instance2 = refs(t, rm, "instance2")?;
        let static1 = refs(t, rm, "static1")?;
        let static2 = refs(t, rm, "static2")?;
        let computed_key_ref = refs(t, rm, "computedKeyRef")?;

        assert_bool(instance1.is_escaped(t.get_compiler()), true)?;
        assert_bool(instance2.is_escaped(t.get_compiler()), true)?;
        assert_bool(static1.is_escaped(t.get_compiler()), false)?;
        assert_bool(static2.is_escaped(t.get_compiler()), false)?;
        assert_bool(computed_key_ref.is_escaped(t.get_compiler()), false)?;
    }
    Ok(())
}

// port: ReferenceCollectorTest_Helpers.Lambda_testImport1#afterExitScope
fn lambda_test_import1(t: &mut NodeTraversal<'_>, rm: &dyn ReferenceMap) -> Result<(), Throwable> {
    module_x_import(t, rm)
}

// port: ReferenceCollectorTest_Helpers.Lambda_testImport2#afterExitScope
fn lambda_test_import2(t: &mut NodeTraversal<'_>, rm: &dyn ReferenceMap) -> Result<(), Throwable> {
    module_x_import(t, rm)
}

// port: ReferenceCollectorTest_Helpers.Lambda_testImport2_alternate#afterExitScope
fn lambda_test_import2_alternate(
    t: &mut NodeTraversal<'_>,
    rm: &dyn ReferenceMap,
) -> Result<(), Throwable> {
    module_x_import(t, rm)
}

// port: ReferenceCollectorTest_Helpers.Lambda_testImport1#afterExitScope (body shared verbatim
// by Lambda_testImport2 and Lambda_testImport2_alternate)
fn module_x_import(t: &mut NodeTraversal<'_>, rm: &dyn ReferenceMap) -> Result<(), Throwable> {
    let scope = t.get_scope();
    if scope.is_module_scope(t.get_compiler()) {
        let x = refs(t, rm, "x")?;
        assert_bool(assigned_once(t, x), true)?;
        assert_bool(well_defined(t, x), true)?;
        declarations_are(t, x, &[true])?;
    }
    Ok(())
}

// port: ReferenceCollectorTest_Helpers.Lambda_testImport3#afterExitScope
fn lambda_test_import3(t: &mut NodeTraversal<'_>, rm: &dyn ReferenceMap) -> Result<(), Throwable> {
    let scope = t.get_scope();
    if scope.is_module_scope(t.get_compiler()) {
        crate::throwable::assert_that(get_var(t, "y").is_none(), "expected to be null")?;
        let x = refs(t, rm, "x")?;
        assert_bool(assigned_once(t, x), true)?;
        assert_bool(well_defined(t, x), true)?;
        declarations_are(t, x, &[true])?;
    }
    Ok(())
}

// port: ReferenceCollectorTest_Helpers.Lambda_testImport4#afterExitScope
fn lambda_test_import4(t: &mut NodeTraversal<'_>, rm: &dyn ReferenceMap) -> Result<(), Throwable> {
    let scope = t.get_scope();
    if scope.is_module_scope(t.get_compiler()) {
        let var = get_var(t, "x");
        var.ok_or_else(npe)?; // checkNotNull(var)
        // checkNotNull(x)
        let x = refs(t, rm, "x")?;
        assert_bool(assigned_once(t, x), true)?;
        assert_bool(well_defined(t, x), true)?;
        declarations_are(t, x, &[true])?;
    }
    Ok(())
}

// port: ReferenceCollectorTest_Helpers.Lambda_testLetInLoopAssignedOnceInLifetime#afterExitScope
fn lambda_test_let_in_loop_assigned_once_in_lifetime(
    t: &mut NodeTraversal<'_>,
    rm: &dyn ReferenceMap,
) -> Result<(), Throwable> {
    let scope = t.get_scope();
    if scope.is_block_scope(t.get_compiler()) {
        let x_var = get_var(t, "x");
        crate::throwable::assert_that(x_var.is_some(), "expected not to be null")?;
        let x_var = x_var.unwrap();
        assert_bool(x_var.is_let(t.get_compiler()), true)?;
        let x = rm.get_references(x_var).ok_or_else(npe)?;
        assert_bool(assigned_once(t, x), true)?;
    }
    Ok(())
}

// port: ReplayValues.Undecodable#Undecodable
fn bad() -> Throwable {
    Throwable::HarnessError(
        "native method arguments do not match the resolved Java signature".into(),
    )
}
