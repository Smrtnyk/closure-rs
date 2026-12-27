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

//! Rust-only (performance divergence): what `TypeInference` finds in the bundled externs, from
//! data prepared when closure-rs is built (the last section of `typed_externs.bin`). Java infers
//! the types of their statements in every compile.
//!
//! The bundled scripts are the first ones of the global scope's control flow graph (after
//! `[synthetic:externs]`, whose `var name;` statements only read their own vars), and their
//! statements run once, in order. The inference reads the nodes, the types those have, the vars
//! and types that the names lead to, and the flow scope, which at that point holds nothing but
//! unbound vars of the program. It changes the types of the nodes, defines the properties of
//! `window.X = X;` (`DeclaredGlobalExternsOnWindow`) and gives inferred vars a flow type.
//!
//! The recorded changes apply when all of that is as in the canonical compile (`check`):
//! * the externs were restored from the data and resolved from it, so that their nodes and types
//!   are the recorded ones, and since then the program has only given properties to the type of
//!   the global `this`, which no statement of the externs reads, and to instances of nominal
//!   classes, with names that none looks up (`extern_inference_additions`);
//! * every var of the externs is still declared and has the recorded type;
//! * the program declares no var with a qualified name that a statement of the externs looks up. A
//!   statement without JSDoc (`opera.postError;`) declares its name only after the program had the
//!   chance to;
//! * the program declares no global type with such a name, and no Closure namespace that starts
//!   with the name of a var of the externs: `TypeInference#getPropertyType` looks a property of
//!   unknown type up there.
//!
//! `CLOSURE_RS_EXTERN_INFERENCE=off` infers as Java does; `=verify` does so and compares what
//! changed with the data. The section is made and checked with the rest of the data.

use super::{
    extern_checks,
    typed_externs::{Data, Layout, Mode, log_outcome, name_hash},
};
use crate::{
    abstract_compiler::AbstractCompiler, linked_flow_scope::LinkedFlowScope,
    typed_scope::TypedScope, typed_var::TypedVar,
};
use closure_jstype::{
    TypeId,
    js_type::JSType,
    js_type_registry::{
        extern_inference::{DefinedProperty, ExternIds, InferenceBefore},
        snapshot::{Reader, Writer},
    },
};
use closure_rhino::{
    js_string::JsString,
    node::{Ast, NodeId},
    token::Token,
};
use std::{
    num::NonZeroU32,
    sync::{Arc, OnceLock},
};

/// The bundled externs of this compile, once their typing is the recorded one.
#[derive(Debug)]
pub(crate) struct Segment {
    pub(super) layout: Layout,
    pub(super) global: TypedScope,
    /// The first var of a synthetic extern, and their number: they are not in the data.
    pub(super) synthetic: (usize, usize),
    /// The vars declared when the bundled externs were typed.
    pub(super) vars: usize,
}

impl Segment {
    /// The slots of the externs' own vars.
    fn var_slots(&self) -> impl Iterator<Item = usize> + use<> {
        let (start, count) = self.synthetic;
        (0..start).chain(start + count..self.vars)
    }

    /// The var's number in the data.
    fn var_number(&self, slot: usize) -> Option<u64> {
        let (start, count) = self.synthetic;
        if slot < start {
            Some(slot as u64)
        } else {
            (start + count..self.vars)
                .contains(&slot)
                .then(|| (slot - count) as u64)
        }
    }

    fn var_at(&self, number: u64) -> TypedVar {
        let (start, count) = self.synthetic;
        let number = number as usize;
        let slot = if number < start {
            number
        } else {
            number + count
        };
        TypedVar(NonZeroU32::new(slot as u32 + 1).unwrap())
    }

    /// The segments of the nodes that may get a type.
    pub(super) fn node_segments(&self) -> Vec<(u32, u32)> {
        let mut segments = self.layout.ranges().to_vec();
        segments.push(self.layout.block());
        segments
    }
}

fn mode(compiler: &AbstractCompiler) -> Mode {
    if let Some(mode) = compiler.typed_externs.inference_mode {
        return mode;
    }
    static MODE: OnceLock<Mode> = OnceLock::new();
    *MODE.get_or_init(
        || match std::env::var("CLOSURE_RS_EXTERN_INFERENCE").as_deref() {
            Ok("off") => Mode::Off,
            Ok("verify") => Mode::Verify,
            _ => Mode::Restore,
        },
    )
}

/// The inference of the bundled externs in one `TypeInference` of the global scope.
pub(crate) struct ExternInference {
    /// The bundled scripts, in order.
    scripts: Vec<NodeId>,
    work: Work,
}

enum Work {
    /// The recorded changes were made; the flow scope gets these types at the first script.
    Restored(Vec<(TypedVar, TypeId)>),
    /// The ordinary inference runs, and what it changes is compared or recorded.
    Watching(Box<Watching>),
}

struct Watching {
    segment: Box<Segment>,
    registry: InferenceBefore,
    node_types: Vec<Option<TypeId>>,
    capture: bool,
}

impl ExternInference {
    /// The scripts whose statements need no inference.
    pub(crate) fn restored_scripts(&self) -> &[NodeId] {
        match self.work {
            Work::Restored(_) => &self.scripts,
            Work::Watching(_) => &[],
        }
    }

    /// Called when the flow enters `script` with `flow`: the flow scope its statements see.
    pub(crate) fn enter_script(
        &self,
        compiler: &mut AbstractCompiler,
        script: NodeId,
        mut flow: Arc<LinkedFlowScope>,
    ) -> Arc<LinkedFlowScope> {
        if self.scripts.first() != Some(&script) {
            return flow;
        }
        match &self.work {
            Work::Restored(slots) => {
                for &(var, type_) in slots {
                    let name = var.get_name(compiler);
                    flow =
                        flow.infer_simple_slot_type_owned(compiler, &name, Some(var), Some(type_));
                }
            }
            Work::Watching(watching) => {
                let slots = extern_slots(compiler, &watching.segment, &flow);
                assert!(
                    slots.is_empty(),
                    "extern inference: an extern var has a flow type at the start"
                );
            }
        }
        flow
    }

    /// Called when the statements of `script` are done, which left `flow`.
    pub(crate) fn leave_script(
        &mut self,
        compiler: &mut AbstractCompiler,
        script: NodeId,
        flow: &LinkedFlowScope,
    ) {
        if self.scripts.last() == Some(&script)
            && matches!(self.work, Work::Watching(_))
            && let Work::Watching(watching) =
                std::mem::replace(&mut self.work, Work::Restored(Vec::new()))
        {
            watching.finish(compiler, &self.scripts, flow);
            self.scripts.clear();
        }
    }
}

/// The flow types of the externs' vars in `flow`.
fn extern_slots(
    compiler: &AbstractCompiler,
    segment: &Segment,
    flow: &LinkedFlowScope,
) -> Vec<(u64, Option<TypeId>)> {
    let vars = &compiler.typed_scope_arena().scopes[segment.global.index()]
        .abstract_scope
        .vars;
    let mut slots: Vec<(u64, Option<TypeId>)> = flow
        .overlay_slots(segment.global)
        .into_iter()
        .filter_map(|(name, type_)| {
            let var = vars.get(&name)?;
            Some((segment.var_number(var.index())?, type_))
        })
        .collect();
    slots.sort_unstable_by_key(|&(number, _)| number);
    slots
}

/// Called before `TypeInference` looks at the global scope `global`: makes the recorded changes
/// when they apply. None when the ordinary inference runs unwatched.
pub(crate) fn begin(
    compiler: &mut AbstractCompiler,
    global: TypedScope,
) -> Option<ExternInference> {
    let segment = compiler.typed_externs.segment.take()?;
    let capture = matches!(compiler.typed_externs.capture, Some(Some(_)));
    let mode = mode(compiler);
    if segment.global != global || (mode == Mode::Off && !capture) {
        return None;
    }
    if capture {
        return Some(watch(compiler, segment, true));
    }
    let parts = Parts::of(Data::get().expect("restored data").inference);
    let additions = compiler.get_type_registry().extern_inference_additions();
    let mut names = NamesSeen::default();
    let checked =
        additions.and_then(|additions| check(compiler, &segment, &parts, additions, &mut names));
    match checked {
        Err(reason) => {
            note_outcome(compiler, format!("not applicable: {reason}"));
            None
        }
        Ok(_) if mode == Mode::Verify => Some(watch(compiler, segment, false)),
        Ok(changes) => {
            let (slots, owners) = apply(compiler, &segment, changes, parts.known);
            note_outcome(compiler, "applied".into());
            let scripts = segment.layout.scripts.clone();
            extern_checks::inferred(compiler, segment, owners, names, None);
            Some(ExternInference {
                scripts,
                work: Work::Restored(slots),
            })
        }
    }
}

fn note_outcome(compiler: &mut AbstractCompiler, outcome: String) {
    log_outcome(&format!("inference {outcome}"));
    compiler.typed_externs.inference = Some(outcome);
}

fn watch(compiler: &mut AbstractCompiler, segment: Box<Segment>, capture: bool) -> ExternInference {
    let node_types = node_types(compiler, &segment);
    ExternInference {
        scripts: segment.layout.scripts.clone(),
        work: Work::Watching(Box::new(Watching {
            segment,
            registry: compiler.get_type_registry().extern_inference_before(),
            node_types,
            capture,
        })),
    }
}

pub(super) fn node_types(ast: &Ast, segment: &Segment) -> Vec<Option<TypeId>> {
    segment
        .node_segments()
        .into_iter()
        .flat_map(|(start, len)| start..start + len)
        .map(|i| NodeId::from_arena_index(i as usize).get_jstype(ast))
        .collect()
}

/// The section's parts, each after its length: the vars and the changes, the names looked up, and
/// the types found to be known.
pub(super) struct Parts<'d> {
    pub(super) changes: &'d [u8],
    pub(super) names: &'d [u8],
    known: &'d [u8],
}

impl<'d> Parts<'d> {
    pub(super) fn of(data: &'d [u8]) -> Self {
        let mut rest = data;
        let mut next = || {
            let len = u32::from_le_bytes(rest[..4].try_into().unwrap()) as usize;
            let (part, after) = rest[4..].split_at(len);
            rest = after;
            part
        };
        Self {
            changes: next(),
            names: next(),
            known: next(),
        }
    }

    fn encode(parts: [Vec<u8>; 3]) -> Vec<u8> {
        let mut out = Vec::new();
        for part in parts {
            out.extend_from_slice(&(part.len() as u32).to_le_bytes());
            out.extend_from_slice(&part);
        }
        out
    }
}

/// A reader of `bytes` that moves the types resolution made to their ids in this compile.
pub(super) fn reader<'d>(bytes: &'d [u8], ids: &ExternIds) -> Reader<'d> {
    let mut r = Reader::new(bytes);
    r.set_type_shift(ids.types, ids.resolved_types.start - ids.types);
    r
}

/// Whether the recorded changes apply (see the module comment). `additions`: the names and nodes
/// of the properties that types of the externs have and the restore and resolution did not make.
/// Returns a reader of the changes.
fn check<'d>(
    compiler: &AbstractCompiler,
    segment: &Segment,
    parts: &Parts<'d>,
    additions: Vec<(JsString, Option<NodeId>)>,
    seen: &mut NamesSeen,
) -> Result<Reader<'d>, String> {
    let registry = compiler
        .type_registry_if_present()
        .ok_or_else(|| "no type registry".to_string())?;
    let ids = registry.extern_ids().ok_or("no recorded types")?;
    // The externs' own deferred declarations made the additions with nodes in the externs.
    let additions = additions
        .into_iter()
        .filter(|(_, node)| node.is_none_or(|node| segment.layout.node_ref(node).is_none()))
        .map(|(name, _)| name)
        .collect();
    check_names(compiler, segment, parts.names, additions, seen, false)?;
    let mut r = reader(parts.changes, ids);
    check_vars(compiler, segment, &mut r)?;
    Ok(r)
}

/// The names that `check_names` found not to be looked up by the externs.
#[derive(Debug, Default)]
pub(super) struct NamesSeen {
    /// The hashes of the names of properties, sorted.
    properties: Vec<u32>,
    /// The number of declarations in the global scope, type names and Closure namespaces.
    declared: [usize; 3],
}

/// Whether the program declares a name that the externs look up, or gives one of their types a
/// property with such a name (`additions`). `names`: the names, `seen`: those checked before.
/// `inferred`: the externs' types are inferred. A qualified name that the inference of the program
/// declares (`FlowScope::infer_qualified_slot`, as for `Date.prototype.toISOString ? a : b` in a
/// function) does not matter then: only `TypeCheck::check_can_assign_to_with_scope` looks one up, and
/// there a var with an inferred type only leaves out a comparison of types that finds nothing.
pub(super) fn check_names(
    compiler: &AbstractCompiler,
    segment: &Segment,
    names: &[u8],
    additions: Vec<JsString>,
    seen: &mut NamesSeen,
    inferred: bool,
) -> Result<(), String> {
    let registry = compiler
        .type_registry_if_present()
        .ok_or_else(|| "no type registry".to_string())?;
    let arena = compiler.typed_scope_arena();
    if arena.watch.declared_externs() != Some(segment.vars) {
        return Err("the program declares an extern var".into());
    }
    let mut properties: Vec<u32> = additions.iter().map(name_hash).collect();
    properties.sort_unstable();
    properties.dedup();
    let vars = &arena.scopes[segment.global.index()].abstract_scope.vars;
    let types = registry
        .type_names_after_externs()
        .ok_or("the program declares a type of the externs again")?;
    let declared = [
        arena.watch.global_declarations(),
        types.clone().count(),
        registry.closure_namespace_names().count(),
    ];
    if seen.declared == declared
        && properties
            .iter()
            .all(|hash| seen.properties.binary_search(hash).is_ok())
    {
        return Ok(());
    }
    // The program's vars were made after those of the externs, and so were the vars of the externs'
    // own deferred declarations.
    let in_externs = |var: TypedVar| {
        let node = arena.vars[var.index()].abstract_var.name_node;
        node.is_some_and(|node| segment.layout.node_ref(node).is_some())
    };
    let qualified = |name: &JsString| name.as_units().contains(&u16::from(b'.'));
    let mut declarations: Vec<u32> = vars
        .iter()
        .filter(|&(_, &var)| var.index() >= segment.vars && !in_externs(var))
        .filter(|&(name, &var)| {
            !(inferred && arena.vars[var.index()].type_inferred && qualified(name))
        })
        .map(|(name, _)| name_hash(name))
        .collect();
    declarations.extend(types.map(name_hash));
    declarations.sort_unstable();
    for namespace in registry.closure_namespace_names() {
        let units = namespace.as_units();
        let end = units.iter().position(|&c| c == u16::from(b'.'));
        let root = namespace.substring(0, end.unwrap_or(units.len()));
        if vars
            .get(&root)
            .is_some_and(|var| var.index() < segment.vars)
        {
            return Err(format!("the Closure namespace {namespace}"));
        }
    }
    // The names that must not be properties or be declared.
    let mut rest = names;
    for (what, targets) in [
        ("gives an extern type", &properties),
        ("declares", &declarations),
    ] {
        let (count, hashes) = rest.split_first_chunk::<4>().unwrap();
        let hashes = hashes.as_chunks::<4>().0;
        let (hashes, _) = hashes.split_at(u32::from_le_bytes(*count) as usize);
        rest = &rest[4 + hashes.as_flattened().len()..];
        // The program has few names, and the externs have many.
        if targets.iter().any(|target| {
            hashes
                .binary_search_by_key(target, |&hash| u32::from_le_bytes(hash))
                .is_ok()
        }) {
            return Err(format!("the program {what} a name the externs look up"));
        }
    }
    *seen = NamesSeen {
        properties,
        declared,
    };
    Ok(())
}

/// Whether the vars of the externs have the recorded types, which `r` starts with.
pub(super) fn check_vars(
    compiler: &AbstractCompiler,
    segment: &Segment,
    r: &mut Reader<'_>,
) -> Result<(), String> {
    if r.u() != segment.var_slots().count() as u64 {
        return Err("other extern vars".into());
    }
    let vars = &compiler.typed_scope_arena().vars;
    for slot in segment.var_slots() {
        let var = &vars[slot];
        let inferred = r.b();
        if r.oty() != var.type_ || inferred != var.type_inferred {
            return Err(format!(
                "the program changes the type of {}",
                var.abstract_var.name
            ));
        }
    }
    Ok(())
}

/// Makes the changes, `r` being after the vars. Returns the flow types of inferred vars and the
/// types that got a property, one for each.
fn apply(
    compiler: &mut AbstractCompiler,
    segment: &Segment,
    mut r: Reader<'_>,
    known: &[u8],
) -> (Vec<(TypedVar, TypeId)>, Vec<TypeId>) {
    let ids = compiler.get_type_registry().extern_ids().unwrap().clone();
    let mut owners = Vec::new();
    {
        let ast: &mut Ast = compiler;
        for (start, _) in segment.node_segments() {
            let mut slot = start;
            for _ in 0..r.u() {
                slot += r.u() as u32;
                NodeId::from_arena_index(slot as usize).set_jstype(ast, Some(r.ty()));
            }
        }
    }
    {
        let (registry, ast) = compiler.get_type_registry_and_ast();
        let first = registry.property_count();
        let count = r.u();
        owners.reserve(count as usize);
        registry.reserve_properties(count as usize);
        let mut owner_cache = None;
        let mut last_owner: Option<TypeId> = None;
        let mut same_owner_streak = 0u32;
        for idx in 0..count {
            let owner = r.ty();
            owners.push(owner);
            if last_owner == Some(owner) {
                same_owner_streak += 1;
                if same_owner_streak == 8 {
                    registry.reserve_owner_properties(owner, (count - idx) as usize);
                }
            } else {
                last_owner = Some(owner);
                same_owner_streak = 1;
            }
            let type_ = r.ty();
            let (name, node) = match r.u() {
                0 => (r.js(), None),
                place => {
                    let node = segment.layout.node_at(place as usize - 1, r.u() as u32);
                    (node.get_string(ast), Some(node))
                }
            };
            let defined = registry.define_declared_property_cached(
                ast,
                owner,
                name,
                type_,
                node,
                &mut owner_cache,
            );
            assert!(defined, "extern inference: a property is declared already");
        }
        let end = registry.property_count();
        assert_eq!(
            u64::from(end - first),
            count,
            "extern inference: properties"
        );
        registry.extern_changes_after_inference(first..end);
    }
    let slots = (0..r.u())
        .map(|_| {
            let var = segment.var_at(r.u());
            (var, r.ty())
        })
        .collect();
    assert!(r.at_end(), "extern inference: trailing data");
    let mut r = reader(known, &ids);
    let count = r.u();
    compiler
        .get_type_registry()
        .extern_inference_set_known((0..count).map(|_| r.ty()));
    (slots, owners)
}

impl Watching {
    /// Compares what changed with the data or adds it there.
    fn finish(self, compiler: &mut AbstractCompiler, scripts: &[NodeId], flow: &LinkedFlowScope) {
        let failure = |what: String| -> ! {
            panic!(
                "extern inference {}: {what}",
                if self.capture { "capture" } else { "verify" }
            )
        };
        let segment = &*self.segment;
        let ids = match compiler.get_type_registry().extern_ids() {
            Some(ids) => ids.clone(),
            None => failure("no recorded types".into()),
        };
        let changes = match compiler
            .get_type_registry()
            .extern_inference_changes(&self.registry)
        {
            Ok(changes) => changes,
            Err(reason) => failure(reason),
        };
        let writer = || {
            let mut w = Writer::new();
            w.set_type_norm(ids.types, ids.resolved_types.start - ids.types);
            w
        };
        let recorded = |t: TypeId| {
            if t.0 >= ids.types && !ids.resolved_types.contains(&t.0) {
                failure(format!("type {} is not one of the externs", t.0));
            }
            t
        };
        let mut w = writer();
        w.u(segment.var_slots().count() as u64);
        for slot in segment.var_slots() {
            let var = &compiler.typed_scope_arena().vars[slot];
            w.b(var.type_inferred);
            w.oty(var.type_.map(recorded));
        }
        let now = node_types(compiler, segment);
        let mut index = 0;
        for (_, len) in segment.node_segments() {
            let changed: Vec<(u32, TypeId)> = (0..len)
                .filter_map(|offset| {
                    let k = index + offset as usize;
                    match now[k] {
                        same if same == self.node_types[k] => None,
                        None => failure("a node loses its type".into()),
                        Some(t) => Some((offset, recorded(t))),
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
            }
        }
        w.u(changes.defined.len() as u64);
        for property in &changes.defined {
            w.ty(recorded(property.owner));
            w.ty(recorded(property.type_));
            let Some(node) = property.node else {
                w.u(0);
                w.js(&property.name);
                continue;
            };
            match segment.layout.node_ref(node) {
                Some((place, offset)) if *node.get_string_ref(compiler) == property.name => {
                    w.u(place as u64 + 1);
                    w.u(u64::from(offset));
                }
                _ => failure(format!("the node of the property {}", property.name)),
            }
        }
        let slots = extern_slots(compiler, segment, flow);
        w.u(slots.len() as u64);
        for (number, t) in slots {
            w.u(number);
            w.ty(recorded(
                t.unwrap_or_else(|| failure("a slot without type".into())),
            ));
        }
        if w.bad_reference() {
            failure("a type of the program".into());
        }
        let changed = w.finish();
        let known: Vec<TypeId> = changes
            .known
            .into_iter()
            .filter(|t| t.0 < ids.types || ids.resolved_types.contains(&t.0))
            .collect();
        if self.capture {
            let names = names_looked_up(compiler, segment, scripts, &failure);
            let mut w = writer();
            w.u(known.len() as u64);
            for t in known {
                w.ty(t);
            }
            let section = Parts::encode([changed, names, w.finish()]);
            if let Some(Some(data)) = &mut compiler.typed_externs.capture {
                Data::add_section(data, &section);
            }
            note_outcome(compiler, "captured".into());
            self.inferred(compiler, &changes.defined, Some(section));
            return;
        }
        let parts = Parts::of(Data::get().expect("restored data").inference);
        if changed != parts.changes {
            failure("the changes differ; regenerate typed_externs.bin".into());
        }
        // The program may have asked for some of the others.
        let mut r = reader(parts.known, &ids);
        let count = r.u();
        let recorded: Vec<TypeId> = (0..count).map(|_| r.ty()).collect();
        if let Some(t) = known.iter().find(|t| !recorded.contains(t)) {
            failure(format!("type {} is not known in the data", t.0));
        }
        note_outcome(compiler, "verified".into());
        self.inferred(compiler, &changes.defined, None);
    }

    /// The inference left the recorded state.
    fn inferred(
        self,
        compiler: &mut AbstractCompiler,
        defined: &[DefinedProperty],
        captured: Option<Vec<u8>>,
    ) {
        let registry = compiler.get_type_registry();
        let end = registry.property_count();
        registry.extern_changes_after_inference(end - defined.len() as u32..end);
        let owners = defined.iter().map(|property| property.owner).collect();
        let names = NamesSeen::default();
        extern_checks::inferred(compiler, self.segment, owners, names, captured);
    }
}

/// Tests: keeps the registry, the vars and the types of the nodes after the type inference of the
/// global scope.
pub(crate) fn keep_test_state(compiler: &mut AbstractCompiler, root: NodeId) {
    let mut state = compiler.get_type_registry().resolution_test_state();
    for var in &compiler.typed_scope_arena().vars {
        let name = &var.abstract_var.name;
        state.push(format!("var {name} {:?} {}", var.type_, var.type_inferred));
    }
    let mut stack = vec![root];
    while let Some(n) = stack.pop() {
        if let Some(t) = n.get_jstype(compiler) {
            state.push(format!("node {} {t:?}", n.arena_index()));
        }
        stack.extend(n.children(compiler));
    }
    compiler.typed_externs.inferred_state = Some(Some(state));
}

/// The hashes of the names the statements of the externs look up: those of properties (and of all
/// properties of the externs, which `addMissingInterfaceProperties` looks up), and the qualified
/// names. The names without a dot have vars of the externs. Two sorted lists, each after its length,
/// of four bytes each.
fn names_looked_up(
    compiler: &AbstractCompiler,
    segment: &Segment,
    scripts: &[NodeId],
    failure: &dyn Fn(String) -> !,
) -> Vec<u8> {
    let vars = &compiler.typed_scope_arena().scopes[segment.global.index()]
        .abstract_scope
        .vars;
    let registry = compiler.type_registry_if_present().unwrap();
    let mut properties: Vec<u32> = registry.extern_property_names().map(name_hash).collect();
    let mut names = Vec::new();
    let mut types = Vec::new();
    let mut stack = Vec::new();
    let mut others = Vec::new();
    for script in scripts {
        let mut statement = script.get_first_child(compiler);
        while let Some(s) = statement {
            if !s.is_function(compiler) {
                stack.push(s);
            }
            statement = s.get_next(compiler);
        }
        while let Some(n) = stack.pop() {
            // Values that are only copied may have any type.
            let read = match n.get_parent(compiler) {
                Some(parent) if parent.is_get_prop(compiler) || parent.is_get_elem(compiler) => {
                    true
                }
                _ => n
                    .get_jstype(compiler)
                    .is_some_and(|t| t.is_function_type(registry)),
            };
            if read {
                types.extend(n.get_jstype(compiler));
            }
            match n.get_token(compiler) {
                // The body belongs to another graph.
                Token::FUNCTION => continue,
                Token::NAME => {
                    if vars.get(n.get_string_ref(compiler)).is_none() {
                        failure(format!("{} is not declared", n.get_string(compiler)));
                    }
                }
                Token::GETPROP => {
                    properties.push(name_hash(n.get_string_ref(compiler)));
                    names.extend(n.get_qualified_name(compiler).as_ref().map(name_hash));
                }
                // Properties named by a symbol: the program gave no type one.
                Token::GETELEM
                | Token::EXPR_RESULT
                | Token::VAR
                | Token::LET
                | Token::CONST
                | Token::ASSIGN
                | Token::OBJECTLIT
                | Token::STRING_KEY
                | Token::STRINGLIT
                | Token::NUMBER
                | Token::TRUE
                | Token::FALSE
                | Token::NULL
                | Token::NEG
                | Token::EMPTY => {}
                token => {
                    let file = n.get_source_file_name(compiler).unwrap_or_default();
                    others.push(format!("{token:?} in {file}:{}", n.get_lineno(compiler)));
                }
            }
            stack.extend(n.children(compiler));
        }
    }
    if !others.is_empty() {
        failure(format!("other extern statements: {others:?}"));
    }
    if registry.extern_types_read_global_this(types) {
        failure("an extern statement reads the type of the global this".into());
    }
    let mut out = Vec::new();
    for mut hashes in [properties, names] {
        hashes.sort_unstable();
        hashes.dedup();
        out.extend_from_slice(&(hashes.len() as u32).to_le_bytes());
        out.extend(hashes.iter().flat_map(|hash| hash.to_le_bytes()));
    }
    out
}
