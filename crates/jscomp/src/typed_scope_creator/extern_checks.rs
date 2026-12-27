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

//! Rust-only (performance divergence): what `TypeCheck`, `InferJSDocInfo` and
//! `CheckAccessControls` do with the bundled externs, from data prepared when closure-rs is built
//! (the last two sections of `typed_externs.bin`). Java checks every statement of the externs in
//! every compile.
//!
//! The three passes report nothing in the bundled externs (but for a strict missing property, when
//! the options enable that). `TypeCheck` gives some nodes a type (a
//! function's name, an assignment), `InferJSDocInfo` puts JSDoc on types and properties, and
//! `CheckAccessControls` notes where the constant properties of the externs get their value. All
//! of that depends on the externs' nodes and their types, on the types that these lead to, and on
//! the vars and the properties that the nodes name.
//!
//! The recorded effects are taken when these are as in the canonical compile (`check`):
//! * the inference of the externs was the recorded one (`extern_inference`), so that the nodes had
//!   the recorded types after it, and no statement was added to or changed in a script since;
//! * every var of the externs still has the recorded type;
//! * since the types were restored, the program did nothing to a type of the externs but give
//!   properties to the type of the global `this`, which no expression of the externs reads,
//!   and to instances of nominal classes, with names that the externs do not look up, and none of these
//!   matters to a structural interface (`extern_changes_take`, `extern_check_additions`);
//! * the program declares no name that the externs look up, except by the inference of a qualified
//!   name (`extern_inference::check_names`).
//!
//! For `CheckAccessControls` this must still hold after `TypeCheck` and `InferJSDocInfo` went over
//! the program: JSDoc that the program puts on a type or property of the externs is a change.
//!
//! `CLOSURE_RS_EXTERN_CHECKS=off` checks the externs as before; `=verify` checks them as Java does
//! and compares the effects with the data. The sections are made and checked with the rest of the
//! data; `CLOSURE_RS_TYPED_EXTERNS_LOG` has a line for each.

use super::{
    extern_inference::{NamesSeen, Parts, Segment, check_names, check_vars, node_types, reader},
    typed_externs::{Data, Mode, log_outcome},
};
use crate::abstract_compiler::AbstractCompiler;
use crate::serialization::js_type_color_id_hasher::JSTypeColorIdHasher;
use closure_jstype::{
    TypeId,
    function_type::FunctionType,
    js_type::{JSType, WithSourceRef},
    js_type_class::JSTypeClass,
    js_type_registry::{
        extern_changes::ExternTypes, extern_checks::Docs, extern_inference::InferenceBefore,
        snapshot::Writer,
    },
    object_type::ObjectType,
    property::{Property, PropertyAccessAnnotations, PropertyId},
};
use closure_rhino::{
    fast_hash::{LookupMap, LookupSet},
    js_string::JsString,
    jsdoc_info::JSDocInfo,
    node::{Ast, NodeId},
    token::Token,
};
use std::sync::{Arc, OnceLock};

/// The key of the only diagnostic that a pass reports in the bundled externs
/// (`type_check::STRICT_INEXISTENT_PROPERTY`).
const STRICT: &str = "JSC_STRICT_INEXISTENT_PROPERTY";

/// The bundled externs from their inference to `CheckAccessControls`, while their types are the
/// recorded ones.
#[derive(Debug)]
pub(crate) struct Checks {
    segment: Box<Segment>,
    /// The types that the inference gave properties, one for each.
    owners: Vec<TypeId>,
    names: NamesSeen,
    /// The properties declared without a type that get JSDoc, and their nodes.
    stubs: Vec<(PropertyId, NodeId)>,
    /// `Layout::unwatched_statements` after the inference.
    statements: Option<u64>,
    /// The section of the data that the inference was recorded in, while the data is being made.
    captured: Option<Vec<u8>>,
}

/// How a pass goes over the bundled externs.
pub(crate) enum Plan {
    /// As without this module.
    Ordinary,
    /// The recorded effects are made: it passes over these scripts, in order.
    Recorded(Vec<NodeId>),
    /// The pass runs as Java's, and its effects are compared with the data or recorded.
    Watched(Box<Watched>),
}

/// The state before a watched pass.
pub(crate) struct Watched {
    checks: Box<Checks>,
    capture: bool,
    /// The number of reports before (when the data is being made).
    reports: usize,
    registry: InferenceBefore,
    node_types: Vec<Option<TypeId>>,
}

/// A constant property of the externs that gets its value there.
pub(crate) struct ConstantInit {
    pub(crate) type_: TypeId,
    pub(crate) node: NodeId,
    pub(crate) is_final: bool,
}

fn mode(compiler: &AbstractCompiler) -> Mode {
    if let Some(mode) = compiler.typed_externs.checks_mode {
        return mode;
    }
    static MODE: OnceLock<Mode> = OnceLock::new();
    *MODE.get_or_init(
        || match std::env::var("CLOSURE_RS_EXTERN_CHECKS").as_deref() {
            Ok("off") => Mode::Off,
            Ok("verify") => Mode::Verify,
            _ => Mode::Restore,
        },
    )
}

/// Called when the inference of the externs has made the recorded changes.
pub(super) fn inferred(
    compiler: &mut AbstractCompiler,
    segment: Box<Segment>,
    owners: Vec<TypeId>,
    names: NamesSeen,
    captured: Option<Vec<u8>>,
) {
    let statements = segment.layout.unwatched_statements(compiler);
    compiler.typed_externs.checks = Some(Box::new(Checks {
        segment,
        owners,
        names,
        stubs: Vec::new(),
        statements,
        captured,
    }));
}

fn is_capture(compiler: &AbstractCompiler) -> bool {
    matches!(compiler.typed_externs.capture, Some(Some(_)))
}

fn note_outcome(compiler: &mut AbstractCompiler, pass: &str, outcome: &str) {
    log_outcome(&format!("{pass} {outcome}"));
    compiler
        .typed_externs
        .checked
        .push(format!("{pass} {outcome}"));
}

/// Whether the externs are as recorded (see the module comment). `additions`: the names of the
/// properties that the program gave types of the externs.
fn check(
    compiler: &AbstractCompiler,
    checks: &mut Checks,
    additions: Vec<JsString>,
) -> Result<(), String> {
    let segment = &*checks.segment;
    let parts = Parts::of(match &checks.captured {
        Some(section) => section,
        None => Data::get().ok_or("no data")?.inference,
    });
    let registry = compiler
        .type_registry_if_present()
        .ok_or_else(|| "no type registry".to_string())?;
    let ids = registry.extern_ids().ok_or("no recorded types")?;
    check_vars(compiler, segment, &mut reader(parts.changes, ids))?;
    check_names(
        compiler,
        segment,
        parts.names,
        additions,
        &mut checks.names,
        true,
    )?;
    if !registry.has_inferred_properties(checks.owners.iter().copied()) {
        return Err("the program changes a property of window".into());
    }
    let statements = segment.layout.unwatched_statements(compiler);
    if statements.is_none() || statements != checks.statements {
        return Err("a bundled script changed".into());
    }
    Ok(())
}

/// Called before `TypeCheck` goes over the externs, with their types when the program did nothing
/// but add properties that matter to nobody but the types that have them (`extern_changes_take`),
/// and else with what it did.
/// `applies`: whether the options cannot make the pass report anything in the bundled externs.
pub(crate) fn begin_type_check(
    compiler: &mut AbstractCompiler,
    types: Result<&ExternTypes, &str>,
    applies: bool,
) -> Plan {
    if compiler.typed_externs.checked_state.is_some() {
        let registry = compiler.get_type_registry();
        let (types, properties) = (registry.type_count(), registry.property_count() as usize);
        compiler.typed_externs.checked_state = Some(Checked {
            types,
            properties,
            state: Vec::new(),
        });
    }
    let Some(mut checks) = compiler.typed_externs.checks.take() else {
        return Plan::Ordinary;
    };
    let mode = mode(compiler);
    let capture = is_capture(compiler);
    if mode == Mode::Off && !capture {
        return Plan::Ordinary;
    }
    let checked = types
        .map_err(str::to_owned)
        .and_then(|types| match applies || capture {
            true => Ok(types),
            false => Err("strict missing properties are reported".into()),
        })
        .and_then(|types| {
            let layout = &checks.segment.layout;
            compiler
                .get_type_registry()
                .extern_check_additions(types.extended().iter().copied(), &|node| {
                    layout.node_ref(node).is_some()
                })
        })
        .and_then(|additions| check(compiler, &mut checks, additions));
    if let Err(reason) = checked {
        assert!(!capture, "extern checks capture: {reason}");
        note_outcome(compiler, "checks", &format!("not applicable: {reason}"));
        return Plan::Ordinary;
    }
    if capture || mode == Mode::Verify {
        return Plan::Watched(Watched::new(compiler, checks, capture));
    }
    let [types, _, stubs] = split(Data::get().unwrap().checks);
    let ids = compiler.get_type_registry().extern_ids().unwrap().clone();
    let Some(stubs) = find_stubs(compiler, stubs, &checks.segment) else {
        let reason = "the program declares a property of the externs";
        note_outcome(compiler, "checks", &format!("not applicable: {reason}"));
        return Plan::Ordinary;
    };
    checks.stubs = stubs;
    let mut r = reader(types, &ids);
    let ast: &mut Ast = compiler;
    for (start, _) in checks.segment.node_segments() {
        let mut slot = start;
        for _ in 0..r.u() {
            slot += r.u() as u32;
            NodeId::from_arena_index(slot as usize).set_jstype(ast, Some(r.ty()));
        }
    }
    let scripts = checks.segment.layout.scripts.clone();
    compiler.typed_externs.checks = Some(checks);
    Plan::Recorded(scripts)
}

/// The properties of the third part of the data with the nodes that have their JSDoc, or None when
/// one has another declaration.
fn find_stubs(
    compiler: &AbstractCompiler,
    stubs: &[u8],
    segment: &Segment,
) -> Option<Vec<(PropertyId, NodeId)>> {
    let registry = compiler.type_registry_if_present()?;
    let mut r = reader(stubs, registry.extern_ids()?);
    (0..r.u())
        .map(|_| {
            let owner = r.ty();
            let node = read_node(&mut r, segment);
            let property = registry.extern_stub(compiler, owner, node)?;
            property
                .get_jsdoc_info(registry)
                .is_none()
                .then_some((property, node))
        })
        .collect()
}

/// Called before `InferJSDocInfo` goes over the externs after a `Plan::Recorded`: puts the
/// recorded JSDoc on the types and properties.
pub(crate) fn infer_jsdoc(compiler: &mut AbstractCompiler) {
    let checks = compiler.typed_externs.checks.take().expect("checks");
    let [_, docs, _] = split(Data::get().unwrap().checks);
    let (registry, ast) = compiler.get_type_registry_and_ast();
    let ids = registry.extern_ids().unwrap().clone();
    let mut r = reader(docs, &ids);
    let node = |r: &mut _| read_node(r, &checks.segment).get_jsdoc_info(ast).unwrap();
    for _ in 0..r.u() {
        let t = r.ty();
        let doc = node(&mut r);
        registry.set_extern_type_doc(t, doc);
    }
    let mut number = 0u32;
    let mut place = 0usize;
    for _ in 0..r.u() {
        number += r.u() as u32;
        let code = r.u() as usize;
        if code != 0 {
            place = code - 1;
        }
        let offset = r.u() as u32;
        let doc = checks
            .segment
            .layout
            .node_at(place, offset)
            .get_jsdoc_info(ast)
            .unwrap();
        registry.set_extern_property_doc_plain(ids.property_at(number), doc);
    }
    let mut ann_number = 0u32;
    for _ in 0..r.u() {
        ann_number += r.u() as u32;
        let bits = r.u() as u8;
        registry.note_extern_property_access_annotations(
            ids.property_at(ann_number),
            PropertyAccessAnnotations::from_bits(bits),
        );
    }
    assert!(r.at_end(), "extern checks: trailing data");
    for &(property, node) in &checks.stubs {
        registry.set_extern_property_doc(property, node.get_jsdoc_info(ast).unwrap());
    }
    registry.extern_changes_restart();
    compiler.typed_externs.checks = Some(checks);
    note_outcome(compiler, "checks", "applied");
}

/// Called before `CheckAccessControls` goes over the externs. `applies`: whether the pass would
/// not look at anything else than the data was made for.
pub(crate) fn begin_access_controls(
    compiler: &mut AbstractCompiler,
    applies: bool,
) -> (Plan, Vec<ConstantInit>) {
    let ordinary = (Plan::Ordinary, Vec::new());
    let Some(mut checks) = compiler.typed_externs.checks.take() else {
        return ordinary;
    };
    let mode = mode(compiler);
    let capture = is_capture(compiler);
    let checked = if applies {
        let registry = compiler.get_type_registry();
        registry
            .extern_changes_since_restart()
            .and_then(|types| {
                let layout = &checks.segment.layout;
                registry.extern_check_additions(types.into_iter(), &|node| {
                    layout.node_ref(node).is_some()
                })
            })
            .and_then(|additions| check(compiler, &mut checks, additions))
    } else {
        Err("a file with a visibility".into())
    };
    if let Err(reason) = checked {
        assert!(!capture, "extern checks capture: {reason}");
        note_outcome(
            compiler,
            "access controls",
            &format!("not applicable: {reason}"),
        );
        return ordinary;
    }
    if capture || mode == Mode::Verify {
        let watched = Watched::new(compiler, checks, capture);
        return (Plan::Watched(watched), Vec::new());
    }
    let ids = compiler.get_type_registry().extern_ids().unwrap();
    let mut r = reader(Data::get().unwrap().constants, ids);
    let constants = (0..r.u())
        .map(|_| ConstantInit {
            type_: r.ty(),
            is_final: r.b(),
            node: read_node(&mut r, &checks.segment),
        })
        .collect();
    assert!(r.at_end(), "extern checks: trailing data");
    note_outcome(compiler, "access controls", "applied");
    (Plan::Recorded(checks.segment.layout.scripts), constants)
}

fn read_node(
    r: &mut closure_jstype::js_type_registry::snapshot::Reader<'_>,
    segment: &Segment,
) -> NodeId {
    let place = r.u() as usize;
    segment.layout.node_at(place, r.u() as u32)
}

/// The parts of the section of `TypeCheck`: node types, JSDoc, and the properties declared without
/// a type that get JSDoc.
fn split(data: &[u8]) -> [&[u8]; 3] {
    let first = |data: &'_ [u8]| u32::from_le_bytes(data[..4].try_into().unwrap()) as usize;
    let (types, rest) = data[4..].split_at(first(data));
    let (docs, stubs) = rest[4..].split_at(first(rest));
    [types, docs, stubs]
}

impl Watched {
    fn new(compiler: &mut AbstractCompiler, checks: Box<Checks>, capture: bool) -> Box<Self> {
        Box::new(Self {
            reports: compiler.typed_externs.reported.len(),
            registry: compiler.get_type_registry().extern_inference_before(),
            node_types: node_types(compiler, &checks.segment),
            checks,
            capture,
        })
    }

    /// Whether the data is being made.
    pub(crate) fn is_capture(&self) -> bool {
        self.capture
    }

    /// Whether `node` is one of the bundled externs.
    pub(crate) fn is_bundled(&self, node: NodeId) -> bool {
        self.checks.segment.layout.node_ref(node).is_some()
    }

    fn fail(&self, what: impl std::fmt::Display) -> ! {
        let what_for = if self.capture { "capture" } else { "verify" };
        panic!("extern checks {what_for}: {what}")
    }

    /// The last bundled script.
    pub(crate) fn last_script(&self) -> NodeId {
        *self.checks.segment.layout.scripts.last().unwrap()
    }

    /// The pass must not have reported anything or changed types (the externs of the user may).
    fn check_unchanged(&self, compiler: &mut AbstractCompiler) {
        if !self.capture {
            return;
        }
        let reported = &compiler.typed_externs.reported[self.reports..];
        if let Some(other) = reported.iter().find(|&&key| key != STRICT) {
            self.fail(format!("a report of {other}"));
        }
        if let Err(reason) = compiler.get_type_registry().unchanged_since(&self.registry) {
            self.fail(reason);
        }
    }

    fn writer(&self, compiler: &mut AbstractCompiler) -> Writer {
        let ids = compiler.get_type_registry().extern_ids().unwrap();
        let mut w = Writer::new();
        w.set_type_norm(ids.types, ids.resolved_types.start - ids.types);
        w
    }

    /// Called when `TypeCheck` has gone over the externs. Returns the JSDoc before
    /// `InferJSDocInfo`.
    pub(crate) fn typed(&self, compiler: &mut AbstractCompiler) -> Docs {
        self.check_unchanged(compiler);
        compiler.get_type_registry().docs()
    }

    /// Called when `InferJSDocInfo` has gone over the externs, too.
    pub(crate) fn documented(self, compiler: &mut AbstractCompiler, before: &Docs) {
        let segment = &self.checks.segment;
        let mut w = self.writer(compiler);
        let now = node_types(compiler, segment);
        let mut index = 0;
        let mut others = Vec::new();
        for (_, len) in segment.node_segments() {
            let changed: Vec<(u32, TypeId)> = (0..len)
                .filter_map(|offset| {
                    let k = index + offset as usize;
                    match now[k] {
                        same if same == self.node_types[k] => None,
                        None => self.fail("a node loses its type"),
                        Some(t) => Some((offset, t)),
                    }
                })
                .collect();
            index += len as usize;
            w.u(changed.len() as u64);
            let mut last = 0;
            for (offset, t) in changed {
                w.u(u64::from(offset - last));
                last = offset;
                w.ty(t);
                others.push(t);
            }
        }
        let types = w.finish();
        // The types that the expressions of the externs read: a declaration without a value
        // (`var globalThis;`, `window.globalThis;`) and a type expression look nothing up.
        let read_types: Vec<TypeId> = segment
            .node_segments()
            .into_iter()
            .flat_map(|(start, len)| start..start + len)
            .zip(&now)
            .filter_map(|(i, t)| {
                let node = NodeId::from_arena_index(i as usize);
                let parent = node.get_parent(compiler)?;
                let declares = parent.is_expr_result(compiler)
                    || node.is_name(compiler)
                        && parent.is_var(compiler)
                        && !node.has_children(compiler);
                t.filter(|_| !declares)
            })
            .collect();
        let (registry, ast) = compiler.get_type_registry_and_ast();
        let ids = registry.extern_ids().unwrap().clone();
        if let Some(t) = others.iter().find(|&&t| !ids.has_type(t)) {
            self.fail(format!("type {} is not one of the externs", t.0));
        }
        if registry.extern_types_read_global_this(read_types) {
            self.fail("an expression of the externs reads the type of the global this");
        }
        let added = match registry.docs_added(ast, before) {
            Ok(added) => added,
            Err(reason) => self.fail(reason),
        };
        let mut nodes: LookupMap<usize, (usize, u32)> = LookupMap::default();
        for (start, len) in segment.node_segments() {
            for i in start..start + len {
                let node = NodeId::from_arena_index(i as usize);
                if let Some(doc) = node.get_jsdoc_info_ref(compiler) {
                    nodes
                        .entry(Arc::as_ptr(doc) as usize)
                        .or_insert(segment.layout.node_ref(node).unwrap());
                }
            }
        }
        let node_of = |doc: &Arc<JSDocInfo>| match nodes.get(&(Arc::as_ptr(doc) as usize)) {
            Some(&place) => place,
            None => self.fail("a JSDoc of no node"),
        };
        let mut w = self.writer(compiler);
        w.u(added.types.len() as u64);
        for (t, doc) in &added.types {
            w.ty(*t);
            let (place, offset) = node_of(doc);
            w.u(place as u64);
            w.u(u64::from(offset));
        }
        w.u(added.properties.len() as u64);
        let mut last = 0u32;
        let mut last_place = usize::MAX;
        let mut ann_entries: Vec<(u32, u8)> = Vec::new();
        for (p, doc) in &added.properties {
            let number = ids.property_number(*p).unwrap();
            w.u(u64::from(number - last));
            last = number;
            let (place, offset) = node_of(doc);
            if place == last_place {
                w.u(0);
            } else {
                w.u(place as u64 + 1);
                last_place = place;
            }
            w.u(u64::from(offset));
            let flags = PropertyAccessAnnotations::from_info(doc);
            if flags != PropertyAccessAnnotations::default() {
                ann_entries.push((number, flags.to_bits()));
            }
        }
        w.u(ann_entries.len() as u64);
        let mut last_ann = 0u32;
        for (number, bits) in ann_entries {
            w.u(u64::from(number - last_ann));
            last_ann = number;
            w.u(u64::from(bits));
        }
        let docs = w.finish();
        let mut w = self.writer(compiler);
        w.u(added.stubs.len() as u64);
        for &(owner, node) in &added.stubs {
            w.ty(owner);
            match segment.layout.node_ref(node) {
                Some((place, offset)) => {
                    w.u(place as u64);
                    w.u(u64::from(offset));
                }
                None => self.fail("a property of the externs with a node of the program"),
            }
        }
        let stubs = w.finish();
        let mut section = Vec::new();
        for part in [&types, &docs] {
            section.extend_from_slice(&(part.len() as u32).to_le_bytes());
            section.extend_from_slice(part);
        }
        section.extend_from_slice(&stubs);
        let checks = self.finish(compiler, "checks", &section, |data| data.checks);
        compiler.get_type_registry().extern_changes_restart();
        compiler.typed_externs.checks = Some(checks);
    }

    /// Called when `CheckAccessControls` has gone over the externs: `constants` holds the entries
    /// of its table, in order.
    pub(crate) fn access_checked(
        self,
        compiler: &mut AbstractCompiler,
        constants: &[(ConstantInit, JsString)],
    ) {
        self.check_unchanged(compiler);
        let mut w = self.writer(compiler);
        w.u(constants.len() as u64);
        for (constant, name) in constants {
            w.ty(constant.type_);
            w.b(constant.is_final);
            if constant.node.get_string_ref(compiler) != name {
                self.fail(format!("the node of the constant {name}"));
            }
            match self.checks.segment.layout.node_ref(constant.node) {
                Some((place, offset)) => {
                    w.u(place as u64);
                    w.u(u64::from(offset));
                }
                None => self.fail(format!("the constant {name} is not one of the externs")),
            }
        }
        if w.bad_reference() {
            self.fail("a constant of a type of the program");
        }
        let section = w.finish();
        let capture = self.capture;
        let checks = self.finish(compiler, "access controls", &section, |data| data.constants);
        if capture {
            let colors = encode_extern_colors_section(compiler, &checks.segment);
            if let Some(Some(data)) = &mut compiler.typed_externs.capture {
                Data::add_section(data, &colors);
            }
        }
    }

    /// Adds the section to the data or compares it.
    fn finish(
        self,
        compiler: &mut AbstractCompiler,
        pass: &str,
        section: &[u8],
        recorded: impl Fn(&Data) -> &'static [u8],
    ) -> Box<Checks> {
        if self.capture {
            if let Some(Some(data)) = &mut compiler.typed_externs.capture {
                Data::add_section(data, section);
            }
            note_outcome(compiler, pass, "captured");
        } else {
            if section != recorded(Data::get().unwrap()) {
                self.fail(format!("the {pass} differ; regenerate typed_externs.bin"));
            }
            note_outcome(compiler, pass, "verified");
        }
        self.checks
    }
}

/// Tests: keeps the registry, the types of the nodes and the constants after the checks of the
/// externs.
pub(crate) fn keep_test_state(compiler: &mut AbstractCompiler, root: NodeId, constants: &str) {
    let Some(Checked {
        types, properties, ..
    }) = compiler.typed_externs.checked_state
    else {
        return;
    };
    let (registry, ast) = compiler.get_type_registry_and_ast();
    let mut state = registry.checks_test_state(ast, types, properties);
    let mut stack = vec![root];
    while let Some(n) = stack.pop() {
        if let Some(t) = n.get_jstype(compiler) {
            // The numbers of the types made since differ.
            let t = Some(t).filter(|t| (t.0 as usize) < types);
            state.push(format!("node {} {t:?}", n.arena_index()));
        }
        stack.extend(n.children(compiler));
    }
    state.push(format!("constants {constants}"));
    if let Some(checked) = &mut compiler.typed_externs.checked_state {
        checked.state = state;
    }
}

/// Tests: the numbers of types and properties before the checks of the externs, and the state
/// after them.
#[derive(Debug, Default)]
pub(crate) struct Checked {
    pub(crate) types: usize,
    pub(crate) properties: usize,
    pub(crate) state: Vec<String>,
}

/// Rust-only (performance divergence): builds Section 11 (`colors`) of `typed_externs.bin`,
/// containing:
/// 1. Precomputed `ColorId`s for all named non-module bundled extern object types (so cold CLI
///    runs skip ~5,150 FarmHash64 hashes in `JSTypeReconserializer::record_object_type`).
/// 2. The unique first-occurrence property node offsets in the 128 unchanged bundled extern
///    scripts (so `ConvertTypesToColors::gather_and_convert` skips collecting & deduplicating
///    ~26,500 extern property tokens on every compile).
fn encode_extern_colors_section(compiler: &mut AbstractCompiler, segment: &Segment) -> Vec<u8> {
    let (reg, ast) = compiler.get_type_registry_and_ast();
    let ids = reg.extern_ids().expect("extern_ids").clone();
    let total_extern_types = (ids.types + ids.resolved_types.len() as u32) as usize;
    let hasher = JSTypeColorIdHasher::new(reg);
    let mut index_table: Vec<u16> = vec![0; total_extern_types];
    let mut unique_map: LookupMap<i64, u16> = LookupMap::with_capacity(6144);
    let mut unique_ids: Vec<i64> = Vec::with_capacity(6144);
    for (norm_idx, slot_out) in index_table.iter_mut().enumerate() {
        let t = if (norm_idx as u32) < ids.types {
            TypeId(norm_idx as u32)
        } else {
            TypeId(ids.resolved_types.start + norm_idx as u32 - ids.types)
        };
        let cacheable = match t.get_type_class(reg) {
            JSTypeClass::FUNCTION => {
                !t.is_unknown_type(reg, ast)
                    && t.get_canonical_representation(reg).is_none()
                    && (t.has_instance_type(reg) || t.get_closure_primitive(reg).is_some())
                    && t.get_reference_name(reg).is_some()
                    && WithSourceRef::get_goog_module_id(t, reg).is_none()
            }
            JSTypeClass::INSTANCE_OBJECT => {
                !t.is_unknown_type(reg, ast)
                    && t.get_constructor(reg).is_some_and(|c| {
                        c.get_reference_name(reg).is_some()
                            && WithSourceRef::get_goog_module_id(c, reg).is_none()
                    })
            }
            JSTypeClass::PROTOTYPE_OBJECT => {
                !t.is_unknown_type(reg, ast)
                    && t.get_reference_name(reg).is_some()
                    && t.get_owner_function(reg)
                        .is_none_or(|o| WithSourceRef::get_goog_module_id(o, reg).is_none())
            }
            JSTypeClass::ENUM => {
                !t.is_unknown_type(reg, ast)
                    && t.get_reference_name(reg).is_some()
                    && WithSourceRef::get_goog_module_id(t, reg).is_none()
            }
            _ => false,
        };
        if !cacheable {
            continue;
        }
        let raw_id = hasher.hash_object_type(reg, ast, t).right_aligned();
        let slot = if let Some(&existing) = unique_map.get(&raw_id) {
            existing
        } else {
            assert!(
                unique_ids.len() < u16::MAX as usize,
                "too many unique extern ColorIds"
            );
            unique_ids.push(raw_id);
            let slot = unique_ids.len() as u16;
            unique_map.insert(raw_id, slot);
            slot
        };
        *slot_out = slot;
    }

    let mut part1 = Vec::with_capacity(8 + index_table.len() * 2 + unique_ids.len() * 8);
    part1.extend_from_slice(&(total_extern_types as u32).to_le_bytes());
    part1.extend_from_slice(&(unique_ids.len() as u32).to_le_bytes());
    for slot in index_table {
        part1.extend_from_slice(&slot.to_le_bytes());
    }
    for raw_id in unique_ids {
        part1.extend_from_slice(&raw_id.to_le_bytes());
    }

    // Part 2: unique first-occurrence property node offsets in each loaded bundled extern script.
    let ast: &Ast = compiler;
    let mut seen_props: LookupSet<JsString> = LookupSet::with_capacity(9000);
    let mut w = Writer::new();
    let scripts = &segment.layout.scripts;
    let ranges = segment.layout.ranges();
    w.u(scripts.len() as u64);
    let mut stack = Vec::new();
    for (i, &script) in scripts.iter().enumerate() {
        let (start, len) = ranges[i];
        let end = start + len;
        let mut offsets: Vec<u32> = Vec::new();
        let mut stmt = script.get_first_child(ast);
        while let Some(st) = stmt {
            let idx = st.arena_index() as u32;
            if idx >= start && idx < end {
                stack.push(st);
                while let Some(n) = stack.pop() {
                    let is_prop = match n.get_token(ast) {
                        Token::GETPROP | Token::OPTCHAIN_GETPROP => true,
                        Token::STRING_KEY
                        | Token::MEMBER_FUNCTION_DEF
                        | Token::MEMBER_FIELD_DEF
                        | Token::GETTER_DEF
                        | Token::SETTER_DEF => !n.is_quoted_string_key(ast),
                        _ => false,
                    };
                    if is_prop {
                        let s = n.get_string_ref(ast);
                        if !seen_props.contains(s) {
                            seen_props.insert(s.clone());
                            let n_idx = n.arena_index() as u32;
                            debug_assert!(n_idx >= start && n_idx < end);
                            offsets.push(n_idx - start);
                        }
                    }
                    let mut child = n.get_last_child(ast);
                    while let Some(c) = child {
                        stack.push(c);
                        child = c.get_previous(ast);
                    }
                }
            }
            stmt = st.get_next(ast);
        }
        offsets.sort_unstable();
        w.u(offsets.len() as u64);
        let mut last = 0u32;
        for off in offsets {
            w.u(u64::from(off - last));
            last = off;
        }
    }
    let part2 = w.finish();

    let mut section = Vec::with_capacity(4 + part1.len() + part2.len());
    section.extend_from_slice(&(part1.len() as u32).to_le_bytes());
    section.extend_from_slice(&part1);
    section.extend_from_slice(&part2);
    section
}
