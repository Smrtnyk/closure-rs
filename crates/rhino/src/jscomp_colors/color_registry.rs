/*
 * Copyright 2020 The Closure Compiler Authors.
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
//   src/com/google/javascript/jscomp/colors/ColorRegistry.java.

use super::{Color, ColorId, standard_colors};
use crate::fast_hash::{IndexMap, IndexSet, LookupMap};
use crate::{check_not_null, check_state};
use std::sync::LazyLock;

pub struct ColorRegistry {
    native_colors: IndexMap<ColorId, Color>,
    supertypes: SupertypeGraph,
    mismatch_locations: IndexMap<ColorId, IndexSet<String>>,
}

/// Rust-only (performance divergence): `colorToDisambiguationSupertypeGraph` in one table: the
/// distinct supertypes of each subtype, in insertion order, one subtype after the other (Java: an
/// `ImmutableSetMultimap`, a hash set per subtype).
#[derive(Default)]
pub struct SupertypeGraph {
    subtypes: Vec<Color>,
    /// The end in `supertypes` of the supertypes of each subtype.
    ends: Vec<u32>,
    supertypes: Vec<Color>,
    positions: LookupMap<Color, u32>,
}

impl SupertypeGraph {
    pub fn with_capacity(subtypes: usize, supertypes: usize) -> Self {
        Self {
            subtypes: Vec::with_capacity(subtypes),
            ends: Vec::with_capacity(subtypes),
            supertypes: Vec::with_capacity(supertypes),
            positions: LookupMap::with_capacity(subtypes),
        }
    }

    /// Adds `subtype`, which may not be in the graph yet, with its supertypes, of which there is at
    /// least one. A repeated supertype is dropped.
    pub fn add(&mut self, subtype: Color, supertypes: impl IntoIterator<Item = Color>) {
        let start = self.supertypes.len();
        for supertype in supertypes {
            // Few types have more than a handful of immediate supertypes.
            if !self.supertypes[start..].contains(&supertype) {
                self.supertypes.push(supertype);
            }
        }
        debug_assert!(self.supertypes.len() > start);
        let end = u32::try_from(self.supertypes.len()).expect("fewer than 2^32 supertype edges");
        let position = self.subtypes.len() as u32;
        let previous = self.positions.insert(subtype.clone(), position);
        assert!(previous.is_none(), "a subtype is added once");
        self.subtypes.push(subtype);
        self.ends.push(end);
    }

    fn range(&self, position: usize) -> std::ops::Range<usize> {
        let start = position.checked_sub(1).map_or(0, |p| self.ends[p] as usize);
        start..self.ends[position] as usize
    }

    fn get(&self, subtype: &Color) -> &[Color] {
        match self.positions.get(subtype) {
            Some(&position) => &self.supertypes[self.range(position as usize)],
            None => &[],
        }
    }
}

// port: ColorRegistry#REQUIRED_IDS
pub static REQUIRED_IDS: LazyLock<IndexSet<ColorId>> =
    LazyLock::new(|| standard_colors::STANDARD_OBJECT_IDS.clone());

impl ColorRegistry {
    // port: ColorRegistry#ColorRegistry
    fn new(
        native_colors: IndexMap<ColorId, Color>,
        supertypes: SupertypeGraph,
        mismatch_locations: IndexMap<ColorId, IndexSet<String>>,
    ) -> Self {
        check_state!(
            native_colors.len() == REQUIRED_IDS.len()
                && native_colors.keys().all(|id| REQUIRED_IDS.contains(id))
        );
        Self {
            native_colors,
            supertypes,
            mismatch_locations,
        }
    }
    // port: ColorRegistry#get
    pub fn get(&self, id: ColorId) -> Color {
        check_not_null!(self.native_colors.get(&id), "Missing Color for %s", id).clone()
    }
    // port: ColorRegistry#getDisambiguationSupertypes
    pub fn get_disambiguation_supertypes(&self, x: &Color) -> &[Color] {
        self.supertypes.get(x)
    }
    /// Rust-only: every color that is the supertype of another one, subtype by subtype (a color
    /// is repeated for each of its subtypes).
    pub fn all_disambiguation_supertypes(&self) -> &[Color] {
        &self.supertypes.supertypes
    }
    /// Rust-only: how many colors have a supertype.
    pub fn subtype_count(&self) -> usize {
        self.supertypes.subtypes.len()
    }
    // port: ColorRegistry#getMismatchLocationsForDebugging
    pub fn get_mismatch_locations_for_debugging(&self) -> &IndexMap<ColorId, IndexSet<String>> {
        &self.mismatch_locations
    }
    /// Rust-only: the private fields `nativeColors` and `colorToDisambiguationSupertypeGraph` (each
    /// subtype with its supertypes, in insertion order), read by the unit-record replay's field
    /// dumps.
    #[allow(clippy::type_complexity)]
    pub fn replay_fields(&self) -> (&IndexMap<ColorId, Color>, Vec<(&Color, &[Color])>) {
        let graph = &self.supertypes;
        (
            &self.native_colors,
            graph
                .subtypes
                .iter()
                .enumerate()
                .map(|(i, subtype)| (subtype, &graph.supertypes[graph.range(i)]))
                .collect(),
        )
    }
    // port: ColorRegistry#builder
    pub fn builder() -> Builder {
        Builder::new()
    }
}

pub struct Builder {
    native_colors: IndexMap<ColorId, Color>,
    color_to_disambiguation_supertype_graph: IndexMap<Color, IndexSet<Color>>,
    mismatch_locations: IndexMap<ColorId, IndexSet<String>>,
}
impl Builder {
    // port: ColorRegistry.Builder#Builder
    fn new() -> Self {
        Self {
            native_colors: IndexMap::<_, _>::default(),
            color_to_disambiguation_supertype_graph: IndexMap::<_, _>::default(),
            mismatch_locations: IndexMap::<_, _>::default(),
        }
    }
    // port: ColorRegistry.Builder#setNativeColor
    pub fn set_native_color(&mut self, x: Color) -> &mut Self {
        check_state!(REQUIRED_IDS.contains(&x.get_id()), "%s", x);
        self.native_colors.insert(x.get_id(), x);
        self
    }
    // port: ColorRegistry.Builder#addDisambiguationEdge
    pub fn add_disambiguation_edge(&mut self, subtype: Color, supertype: Color) -> &mut Self {
        self.color_to_disambiguation_supertype_graph
            .entry(subtype)
            .or_default()
            .insert(supertype);
        self
    }
    // port: ColorRegistry.Builder#addMismatchLocation
    pub fn add_mismatch_location(&mut self, id: ColorId, location: String) -> &mut Self {
        self.mismatch_locations
            .entry(id)
            .or_default()
            .insert(location);
        self
    }
    // port: ColorRegistry.Builder#setDefaultNativeColorsForTesting
    pub fn set_default_native_colors_for_testing(&mut self) -> &mut Self {
        for id in REQUIRED_IDS.iter() {
            self.set_native_color(Color::single_builder().set_id(*id).build());
        }
        // In ES2025 and externs, Generator extends Iterator (inheriting from %IteratorPrototype%).
        // In real compilations this subtyping edge is populated by ColorPool from the type system;
        // for testing, we record it explicitly so that passes checking native subtyping (such as
        // PolyfillUsageFinder or property disambiguation) reflect that Generator is an Iterator
        // subtype.
        let generator = self.native_colors[&standard_colors::GENERATOR_ID].clone();
        let iterator = self.native_colors[&standard_colors::ITERATOR_ID].clone();
        self.add_disambiguation_edge(generator, iterator);
        self
    }
    // port: ColorRegistry.Builder#build
    pub fn build(&self) -> ColorRegistry {
        let edges = &self.color_to_disambiguation_supertype_graph;
        let mut supertypes =
            SupertypeGraph::with_capacity(edges.len(), edges.values().map(IndexSet::len).sum());
        for (subtype, of_subtype) in edges {
            supertypes.add(subtype.clone(), of_subtype.iter().cloned());
        }
        ColorRegistry::new(
            self.native_colors.clone(),
            supertypes,
            self.mismatch_locations.clone(),
        )
    }
    /// Rust-only (performance divergence): `build()` with the supertype edges in `supertypes`
    /// (none may have been added one by one). The builder is left empty.
    pub fn build_with_supertypes(&mut self, supertypes: SupertypeGraph) -> ColorRegistry {
        check_state!(self.color_to_disambiguation_supertype_graph.is_empty());
        ColorRegistry::new(
            std::mem::take(&mut self.native_colors),
            supertypes,
            std::mem::take(&mut self.mismatch_locations),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::js_string::JsString;
    use crate::jscomp_colors::color::{OwnPropertySource, SingleColorFlags};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU32, Ordering};

    fn class(name: &str) -> Color {
        Color::single_builder()
            .set_id(ColorId::from_ascii(name))
            .build()
    }

    fn natives(builder: &mut Builder) {
        for &id in REQUIRED_IDS.iter() {
            builder.set_native_color(Color::single_builder().set_id(id).build());
        }
    }

    #[test]
    fn supertypes_keep_the_order_of_their_edges() {
        let [a, b, c] = ["a", "b", "c"].map(class);
        let mut one_by_one = ColorRegistry::builder();
        natives(&mut one_by_one);
        for (sub, sup) in [(&b, &a), (&a, &c), (&b, &c), (&b, &a)] {
            one_by_one.add_disambiguation_edge(sub.clone(), sup.clone());
        }
        let mut at_once = ColorRegistry::builder();
        natives(&mut at_once);
        let mut graph = SupertypeGraph::with_capacity(2, 3);
        graph.add(b.clone(), [a.clone(), c.clone(), a.clone()]);
        graph.add(a.clone(), [c.clone()]);
        for registry in [one_by_one.build(), at_once.build_with_supertypes(graph)] {
            assert_eq!(
                registry.get_disambiguation_supertypes(&b),
                [a.clone(), c.clone()]
            );
            assert_eq!(
                registry.get_disambiguation_supertypes(&a),
                std::slice::from_ref(&c)
            );
            assert!(registry.get_disambiguation_supertypes(&c).is_empty());
            assert_eq!(
                registry.all_disambiguation_supertypes(),
                [a.clone(), c.clone(), c.clone()]
            );
            let (native, graph) = registry.replay_fields();
            assert_eq!(native.len(), REQUIRED_IDS.len());
            assert_eq!(
                graph,
                [(&b, &[a.clone(), c.clone()][..]), (&a, &[c.clone()][..])]
            );
        }
    }

    #[test]
    fn own_properties_are_collected_when_they_are_asked_for() {
        struct Source(AtomicU32);
        impl OwnPropertySource for Source {
            fn own_properties(&self, (a, b): (u32, u32)) -> IndexSet<JsString> {
                self.0.fetch_add(1, Ordering::Relaxed);
                [format!("p{b}"), format!("p{a}")]
                    .iter()
                    .map(|name| JsString::from(name.as_str()))
                    .collect()
            }
            fn has_own_property(&self, (a, b): (u32, u32), name: &JsString) -> bool {
                [a, b].iter().any(|i| *name == format!("p{i}").as_str())
            }
            fn visit_own_properties(
                &self,
                (a, b): (u32, u32),
                wanted: &dyn Fn(&JsString) -> bool,
                visit: &mut dyn FnMut(&JsString),
            ) {
                for i in [a, b] {
                    let name = JsString::from(format!("p{i}").as_str());
                    if wanted(&name) {
                        visit(&name);
                    }
                }
            }
        }
        let source = Arc::new(Source(AtomicU32::new(0)));
        let make = |name: &str, index| {
            Color::single_with_lazy_own_properties(
                ColorId::from_ascii(name),
                IndexSet::default(),
                IndexSet::default(),
                SingleColorFlags {
                    constructor: true,
                    ..Default::default()
                },
                source.clone(),
                index,
            )
        };
        let [x, y] = [make("x", (2, 1)), make("y", (3, 1))];
        let [p1, p2, p3] = ["p1", "p2", "p3"].map(JsString::from);
        assert!(x.is_constructor() && !x.is_invalidating() && x != y);
        let union = Color::create_union(&[x.clone(), y.clone()].into_iter().collect());
        assert!(union.has_own_property(&p3) && !x.has_own_property(&p3));
        let visited = |color: &Color| {
            let mut names = Vec::new();
            color.visit_own_properties(&|name| *name != p1, &mut |name| names.push(name.clone()));
            names
        };
        assert_eq!(visited(&x), std::slice::from_ref(&p2));
        assert_eq!(source.0.load(Ordering::Relaxed), 0);
        let names =
            |color: &Color| -> Vec<_> { color.get_own_properties().iter().cloned().collect() };
        assert_eq!(names(&union), [p1.clone(), p2.clone(), p3.clone()]);
        assert_eq!(names(&x), [p1.clone(), p2.clone()]);
        assert_eq!(source.0.load(Ordering::Relaxed), 2);
        assert!(x.has_own_property(&p2) && !x.has_own_property(&p3));
        // The names are collected now, and those of a union are those of its elements.
        assert_eq!(visited(&x), std::slice::from_ref(&p2));
        assert_eq!(visited(&union), [p2.clone(), p3.clone()]);
        // A color built from the same fields is equal, one with other properties is not.
        let built = |own: [&JsString; 2]| {
            Color::single_builder()
                .set_id(ColorId::from_ascii("x"))
                .set_constructor(true)
                .set_own_properties(own.into_iter().cloned().collect())
                .build()
        };
        assert_eq!(x, built([&p2, &p1]));
        assert_ne!(x, built([&p2, &p3]));
    }
}
