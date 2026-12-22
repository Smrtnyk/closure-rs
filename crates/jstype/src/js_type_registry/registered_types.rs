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

//! Rust-only (performance divergence): the types registered for a property name
//! (`JSTypeRegistry::register_property_on_type`; Java's `Map<Integer, JSType>`).

use crate::TypeId;
use std::ops::Deref;

/// The hash codes and types, in the order of registration. Most names have one type, which needs no
/// allocation.
#[derive(Clone, Debug)]
pub(super) enum RegisteredTypes {
    One([(i32, TypeId); 1]),
    Many(Vec<(i32, TypeId)>),
}

impl Default for RegisteredTypes {
    fn default() -> Self {
        Self::Many(Vec::new())
    }
}

impl Deref for RegisteredTypes {
    type Target = [(i32, TypeId)];

    #[inline]
    fn deref(&self) -> &Self::Target {
        match self {
            Self::One(entry) => entry,
            Self::Many(entries) => entries,
        }
    }
}

impl RegisteredTypes {
    pub(super) fn insert(&mut self, index: usize, entry: (i32, TypeId)) {
        match self {
            Self::Many(entries) if entries.is_empty() => *self = Self::One([entry]),
            Self::Many(entries) => entries.insert(index, entry),
            Self::One([only]) => {
                let mut entries = vec![*only];
                entries.insert(index, entry);
                *self = Self::Many(entries);
            }
        }
    }

    pub(super) fn push(&mut self, entry: (i32, TypeId)) {
        self.insert(self.len(), entry);
    }

    /// `next` gives the `count` entries.
    pub(super) fn from_entries(count: usize, mut next: impl FnMut() -> (i32, TypeId)) -> Self {
        match count {
            1 => Self::One([next()]),
            _ => Self::Many((0..count).map(|_| next()).collect()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_the_order() {
        let entry = |i: i32| (i, TypeId(i as u32));
        let mut types = RegisteredTypes::default();
        assert!(types.is_empty());
        types.push(entry(1));
        assert_eq!(*types, [entry(1)]);
        types.push(entry(2));
        types.insert(0, entry(0));
        assert_eq!(*types, [entry(0), entry(1), entry(2)]);
        let mut one = RegisteredTypes::from_entries(1, || entry(5));
        one.insert(0, entry(4));
        assert_eq!(*one, [entry(4), entry(5)]);
        // The niche of the vector's capacity.
        assert_eq!(
            size_of::<RegisteredTypes>(),
            size_of::<Vec<(i32, TypeId)>>()
        );
    }
}
