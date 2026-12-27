/*
 * Copyright 2005 The Closure Compiler Authors.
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
//   src/com/google/javascript/jscomp/DefaultNameGenerator.java.

use crate::name_generator::{NameGenerator, ReservedNames};
use closure_rhino::fast_hash::{IndexMap, IndexSet, LookupSet};
use closure_rhino::{
    js_string::JsString, rhino_string_pool::RhinoStringPool, token_stream::TokenStream,
};
use std::sync::{Arc, RwLock};

pub const FIRST_CHAR: &[u16] =
    &ascii_units(b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ$");
pub const NONFIRST_CHAR: &[u16] =
    &ascii_units(b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ_0123456789$");
pub const BAD_NAMES: &[&str] = &["let", "yield", "await", "eval"];

// port: DefaultNameGenerator#FIRST_CHAR / NONFIRST_CHAR (String#toCharArray)
const fn ascii_units<const N: usize>(s: &[u8; N]) -> [u16; N] {
    let mut result = [0; N];
    let mut i = 0;
    while i < N {
        result[i] = s[i] as u16;
        i += 1;
    }
    result
}

#[derive(Debug)]
pub struct CharPriority {
    pub name: u16,
    pub occurrence: i32,
    pub order: i32,
}

impl CharPriority {
    // port: DefaultNameGenerator.CharPriority#CharPriority
    pub fn new(name: u16, order: i32) -> Self {
        Self {
            name,
            order,
            occurrence: 0,
        }
    }
    // port: DefaultNameGenerator.CharPriority#compareTo
    pub fn compare_to(&self, other: &Self) -> i32 {
        let result = other.occurrence.wrapping_sub(self.occurrence);
        if result != 0 {
            return result;
        }
        self.order.wrapping_sub(other.order)
    }
}
impl Clone for CharPriority {
    // port: DefaultNameGenerator.CharPriority#clone
    fn clone(&self) -> Self {
        let mut result = Self::new(self.name, self.order);
        result.occurrence = self.occurrence;
        result
    }
}

pub struct DefaultNameGenerator {
    priority_lookup_map: IndexMap<u16, CharPriority>,
    reserved_names: ReservedNames,
    prefix: JsString,
    name_count: i32,
    // Indices reference the objects owned by priority_lookup_map, including after favors().
    first_chars: Vec<usize>,
    non_first_chars: Vec<usize>,
}

impl DefaultNameGenerator {
    // port: DefaultNameGenerator#clone(Set,String,Set)
    pub fn clone_generator(
        &self,
        reserved_names: ReservedNames,
        prefix: JsString,
        reserved_characters: &IndexSet<u16>,
    ) -> Self {
        Self::with_priority_lookup_map(
            reserved_names,
            prefix,
            reserved_characters,
            &self.priority_lookup_map,
        )
    }
    // port: DefaultNameGenerator#DefaultNameGenerator()
    pub fn new() -> Self {
        let reserved_names = Arc::new(RwLock::new(IndexSet::<_>::default()));
        let mut result = Self {
            priority_lookup_map: IndexMap::<_, _>::default(),
            reserved_names: reserved_names.clone(),
            prefix: JsString::from(""),
            name_count: 0,
            first_chars: Vec::new(),
            non_first_chars: Vec::new(),
        };
        result.build_priority_lookup_map();
        result.reset(
            reserved_names,
            JsString::from(""),
            &IndexSet::<_>::default(),
        );
        result
    }
    // port: DefaultNameGenerator#DefaultNameGenerator(Set,String,Set)
    pub fn with_reserved_characters(
        reserved_names: ReservedNames,
        prefix: JsString,
        reserved_characters: &IndexSet<u16>,
    ) -> Self {
        Self::with_first_and_non_first_characters(
            reserved_names,
            prefix,
            reserved_characters,
            reserved_characters,
        )
    }
    // port: DefaultNameGenerator#DefaultNameGenerator(Set,String,Set,Set)
    pub fn with_first_and_non_first_characters(
        reserved_names: ReservedNames,
        prefix: JsString,
        first: &IndexSet<u16>,
        non_first: &IndexSet<u16>,
    ) -> Self {
        let mut result = Self {
            priority_lookup_map: IndexMap::<_, _>::default(),
            reserved_names: reserved_names.clone(),
            prefix: prefix.clone(),
            name_count: 0,
            first_chars: Vec::new(),
            non_first_chars: Vec::new(),
        };
        result.build_priority_lookup_map();
        result.reset_with_first_and_non_first_characters(reserved_names, prefix, first, non_first);
        result
    }
    // port: DefaultNameGenerator#DefaultNameGenerator(Set,String,Set,Map)
    fn with_priority_lookup_map(
        reserved_names: ReservedNames,
        prefix: JsString,
        reserved_characters: &IndexSet<u16>,
        priority_lookup_map: &IndexMap<u16, CharPriority>,
    ) -> Self {
        let mut result = Self {
            priority_lookup_map: IndexMap::with_capacity_and_hasher(
                NONFIRST_CHAR.len(),
                Default::default(),
            ),
            reserved_names: reserved_names.clone(),
            prefix: prefix.clone(),
            name_count: 0,
            first_chars: Vec::new(),
            non_first_chars: Vec::new(),
        };
        for (key, value) in priority_lookup_map {
            result.priority_lookup_map.insert(*key, value.clone());
        }
        result.reset_with_first_and_non_first_characters(
            reserved_names,
            prefix,
            reserved_characters,
            reserved_characters,
        );
        result
    }
    // port: DefaultNameGenerator#buildPriorityLookupMap
    fn build_priority_lookup_map(&mut self) {
        self.priority_lookup_map =
            IndexMap::with_capacity_and_hasher(NONFIRST_CHAR.len(), Default::default());
        let mut order: i32 = 0;
        for &c in NONFIRST_CHAR {
            self.priority_lookup_map
                .insert(c, CharPriority::new(c, order));
            order = order.wrapping_add(1);
        }
    }
    // port: DefaultNameGenerator#isBadName
    pub fn is_bad_name(name: &JsString) -> bool {
        BAD_NAMES.iter().any(|s| name == s)
    }
    // port: DefaultNameGenerator#favors
    pub fn favors(&mut self, sequence: &JsString) {
        let mut i: i32 = 0;
        while i < sequence.length() as i32 {
            if let Some(c) = self
                .priority_lookup_map
                .get_mut(&sequence.char_at(i as usize))
            {
                c.occurrence = c.occurrence.wrapping_add(1);
            }
            i = i.wrapping_add(1);
        }
    }
    // port: DefaultNameGenerator#reserveCharacters
    pub fn reserve_characters(
        &self,
        chars: &[u16],
        reserved_character_set: &IndexSet<u16>,
    ) -> Vec<usize> {
        if reserved_character_set.is_empty() {
            return chars
                .iter()
                .map(|c| self.priority_lookup_map.get_index_of(c).unwrap())
                .collect();
        }
        let mut char_set: IndexSet<u16> = chars.iter().copied().collect();
        char_set.retain(|c| !reserved_character_set.contains(c));
        char_set
            .iter()
            .map(|c| self.priority_lookup_map.get_index_of(c).unwrap())
            .collect()
    }
    // port: DefaultNameGenerator#checkPrefix
    fn check_prefix(&self, prefix: &JsString) {
        if !prefix.is_empty() {
            if !self.contains(&self.first_chars, prefix.char_at(0)) {
                panic!(
                    "prefix must start with one of: {}",
                    self.chars_to_string(&self.first_chars)
                );
            }
            let mut pos: i32 = 1;
            while pos < prefix.length() as i32 {
                let chars = self.chars_to_string(&self.non_first_chars);
                if !self.contains(&self.non_first_chars, prefix.char_at(pos as usize)) {
                    panic!("prefix has invalid characters, must be one of: {chars}");
                }
                pos = pos.wrapping_add(1);
            }
        }
    }
    // port: DefaultNameGenerator#checkPrefix (Arrays#toString(char[]))
    fn chars_to_string(&self, indices: &[usize]) -> String {
        format!(
            "[{}]",
            indices
                .iter()
                .map(|&i| char::from_u32(self.priority_lookup_map[i].name as u32)
                    .unwrap()
                    .to_string())
                .collect::<Vec<_>>()
                .join(", ")
        )
    }
    // port: DefaultNameGenerator#contains
    fn contains(&self, arr: &[usize], c: u16) -> bool {
        arr.iter().any(|&i| self.priority_lookup_map[i].name == c)
    }

    /// Rust-only (performance divergence): batch-generates `count` interned names under a single
    /// `reserved_names` read lock + filtered short-name table and a thread-local string-pool cache,
    /// avoiding per-name `RwLock` acquisitions, `Vec<u16>`/`JsString` allocations, and 55K-entry
    /// hash probes while producing the exact same name sequence as `generate_next_name`.
    pub(crate) fn generate_next_names_interned(
        &mut self,
        count: usize,
        out: &mut Vec<JsString>,
        add_to_reserved: bool,
    ) {
        if count == 0 {
            return;
        }
        let prefix_units = self.prefix.as_units();
        if prefix_units.len() > 16 || self.first_chars.is_empty() || self.non_first_chars.is_empty()
        {
            let start = out.len();
            out.reserve(count);
            RhinoStringPool::with_thread_cache(|| {
                for _ in 0..count {
                    let name = RhinoStringPool::add_or_get(self.generate_next_name());
                    if add_to_reserved {
                        self.reserved_names.write().unwrap().insert(name.clone());
                    }
                    out.push(name);
                }
            });
            let _ = start;
            return;
        }

        let first_units: Vec<u16> = self
            .first_chars
            .iter()
            .map(|&idx| self.priority_lookup_map[idx].name)
            .collect();
        let non_first_units: Vec<u16> = self
            .non_first_chars
            .iter()
            .map(|&idx| self.priority_lookup_map[idx].name)
            .collect();
        let f_len = first_units.len() as i32;
        let nf_len = non_first_units.len() as i32;

        let start_len = out.len();
        let target_len = start_len + count;
        out.reserve(count);

        {
            let reserved_guard = self.reserved_names.read().unwrap();
            let mut short_reserved: LookupSet<u64> = LookupSet::default();
            let mut short_len_mask: u8 = 0;
            for s in reserved_guard.iter() {
                let u = s.as_units();
                if u.len() <= 7
                    && u.starts_with(prefix_units)
                    && let Some(packed) = pack_short_ascii_units(u)
                {
                    short_len_mask |= 1u8 << (u.len() as u8);
                    short_reserved.insert(packed);
                }
            }

            let mut buf = [0u16; 32];
            buf[..prefix_units.len()].copy_from_slice(prefix_units);

            // Every generated name in a batch is strictly unique, so skip `with_thread_cache`
            // (which would incur a 0% hit rate and allocate/rehash a temporary table).
            while out.len() < target_len {
                let mut len = prefix_units.len();
                let mut i = self.name_count;
                if len == 0 {
                    let pos = (i % f_len) as usize;
                    buf[0] = first_units[pos];
                    len = 1;
                    i /= f_len;
                }
                while i > 0 {
                    i = i.wrapping_sub(1);
                    let pos = (i % nf_len) as usize;
                    buf[len] = non_first_units[pos];
                    len += 1;
                    i /= nf_len;
                }
                self.name_count = self.name_count.wrapping_add(1);
                let cand = &buf[..len];
                if is_keyword_or_bad_units(cand) {
                    continue;
                }
                if len <= 7 {
                    if (short_len_mask & (1u8 << (len as u8))) != 0
                        && let Some(packed) = pack_short_ascii_units(cand)
                        && short_reserved.contains(&packed)
                    {
                        continue;
                    }
                } else {
                    let tmp = JsString::from_slice(cand);
                    if reserved_guard.contains(&tmp) {
                        continue;
                    }
                }
                out.push(RhinoStringPool::add_or_get_slice(cand));
            }
        }

        if add_to_reserved {
            let mut rw = self.reserved_names.write().unwrap();
            rw.reserve(count);
            for name in &out[start_len..target_len] {
                rw.insert(name.clone());
            }
        }
    }
}

#[inline]
fn pack_short_ascii_units(units: &[u16]) -> Option<u64> {
    if units.len() > 7 {
        return None;
    }
    let mut key = (units.len() as u64) << 56;
    for (i, &u) in units.iter().enumerate() {
        if u >= 128 {
            return None;
        }
        key |= u64::from(u) << (i * 8);
    }
    Some(key)
}

#[inline]
fn is_keyword_or_bad_units(units: &[u16]) -> bool {
    match units.len() {
        2 => matches!(
            (units[0], units[1]),
            (0x69, 0x66) /* if */ | (0x69, 0x6e) /* in */ | (0x64, 0x6f) /* do */
        ),
        3 => matches!(
            (units[0], units[1], units[2]),
            (0x66, 0x6f, 0x72) /* for */
                | (0x69, 0x6e, 0x74) /* int */
                | (0x6e, 0x65, 0x77) /* new */
                | (0x74, 0x72, 0x79) /* try */
                | (0x76, 0x61, 0x72) /* var */
                | (0x6c, 0x65, 0x74) /* let */
        ),
        4..=10 | 12 => {
            if !units
                .iter()
                .all(|&c| (b'a' as u16..=b'z' as u16).contains(&c))
            {
                return false;
            }
            let s = JsString::from_slice(units);
            TokenStream::is_keyword(&s) || DefaultNameGenerator::is_bad_name(&s)
        }
        _ => false,
    }
}

impl Default for DefaultNameGenerator {
    // port: DefaultNameGenerator#DefaultNameGenerator()
    fn default() -> Self {
        Self::new()
    }
}

impl NameGenerator for DefaultNameGenerator {
    // port: DefaultNameGenerator#reset(Set,String,Set)
    fn reset(
        &mut self,
        reserved_names: ReservedNames,
        prefix: JsString,
        reserved_characters: &IndexSet<u16>,
    ) {
        self.reset_with_first_and_non_first_characters(
            reserved_names,
            prefix,
            reserved_characters,
            reserved_characters,
        );
    }
    // port: DefaultNameGenerator#reset(Set,String,Set,Set)
    fn reset_with_first_and_non_first_characters(
        &mut self,
        reserved_names: ReservedNames,
        prefix: JsString,
        reserved_first_characters: &IndexSet<u16>,
        reserved_non_first_characters: &IndexSet<u16>,
    ) {
        self.reserved_names = reserved_names;
        self.prefix = prefix;
        self.name_count = 0;
        self.first_chars = self.reserve_characters(FIRST_CHAR, reserved_first_characters);
        self.non_first_chars =
            self.reserve_characters(NONFIRST_CHAR, reserved_non_first_characters);
        let priorities = &self.priority_lookup_map;
        self.first_chars
            .sort_by(|&a, &b| priorities[a].compare_to(&priorities[b]).cmp(&0));
        self.non_first_chars
            .sort_by(|&a, &b| priorities[a].compare_to(&priorities[b]).cmp(&0));
        self.check_prefix(&self.prefix);
    }
    // port: DefaultNameGenerator#clone(Set,String,Set)
    fn clone(
        &self,
        reserved_names: ReservedNames,
        prefix: JsString,
        reserved_characters: &IndexSet<u16>,
    ) -> Box<dyn NameGenerator> {
        Box::new(self.clone_generator(reserved_names, prefix, reserved_characters))
    }
    // port: DefaultNameGenerator#generateNextName
    fn generate_next_name(&mut self) -> JsString {
        let prefix_units = self.prefix.as_units();
        let f_len = self.first_chars.len() as i32;
        let nf_len = self.non_first_chars.len() as i32;
        if prefix_units.len() <= 16 {
            let mut buf = [0u16; 32];
            buf[..prefix_units.len()].copy_from_slice(prefix_units);
            loop {
                let mut len = prefix_units.len();
                let mut i: i32 = self.name_count;
                if len == 0 {
                    let pos: i32 = i % f_len;
                    buf[0] = self.priority_lookup_map[self.first_chars[pos as usize]].name;
                    len = 1;
                    i /= f_len;
                }
                while i > 0 {
                    i = i.wrapping_sub(1);
                    let pos: i32 = i % nf_len;
                    buf[len] = self.priority_lookup_map[self.non_first_chars[pos as usize]].name;
                    len += 1;
                    i /= nf_len;
                }
                self.name_count = self.name_count.wrapping_add(1);
                let cand = &buf[..len];
                if is_keyword_or_bad_units(cand) {
                    continue;
                }
                let name = JsString::from_slice(cand);
                if !self.reserved_names.read().unwrap().contains(&name) {
                    return name;
                }
            }
        }
        loop {
            let mut sb = prefix_units.to_vec();
            let mut i: i32 = self.name_count;
            if sb.is_empty() {
                let pos: i32 = i % f_len;
                sb.push(self.priority_lookup_map[self.first_chars[pos as usize]].name);
                i /= f_len;
            }
            while i > 0 {
                i = i.wrapping_sub(1);
                let pos: i32 = i % nf_len;
                sb.push(self.priority_lookup_map[self.non_first_chars[pos as usize]].name);
                i /= nf_len;
            }
            self.name_count = self.name_count.wrapping_add(1);
            let name = JsString::from_units(sb);
            if !TokenStream::is_keyword(&name)
                && !self.reserved_names.read().unwrap().contains(&name)
                && !Self::is_bad_name(&name)
            {
                return name;
            }
        }
    }
}

// Typed borrowing views for java.lang.reflect.Field replay; the instance fields remain private.
macro_rules! replay_default_name_generator_fields {
    ($($name:ident: $ty:ty),* $(,)?) => {
        pub struct DefaultNameGeneratorReplayFields<'a> { $(pub $name: &'a $ty,)* }
        pub struct DefaultNameGeneratorReplayFieldsMut<'a> { $(pub $name: &'a mut $ty,)* }
        impl DefaultNameGenerator {
            // port: java.lang.reflect.Field#get (native replay access)
            pub fn replay_fields(&self) -> DefaultNameGeneratorReplayFields<'_> {
                DefaultNameGeneratorReplayFields { $($name: &self.$name,)* }
            }
            // port: java.lang.reflect.Field#set (native replay access)
            pub fn replay_fields_mut(&mut self) -> DefaultNameGeneratorReplayFieldsMut<'_> {
                DefaultNameGeneratorReplayFieldsMut { $($name: &mut self.$name,)* }
            }
        }
    };
}
replay_default_name_generator_fields!(
    priority_lookup_map: IndexMap<u16, CharPriority>,
    reserved_names: ReservedNames,
    prefix: JsString,
    name_count: i32,
    // Indices reference the objects owned by priority_lookup_map, including after favors().
    first_chars: Vec<usize>,
    non_first_chars: Vec<usize>,
);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn batch_interned_matches_single_generate_next_name() {
        let mut reserved = IndexSet::default();
        for w in ["a", "b", "aa", "ab", "aB", "if", "for", "longReservedName"] {
            reserved.insert(JsString::from(w));
        }
        let mut single = DefaultNameGenerator::with_reserved_characters(
            Arc::new(RwLock::new(reserved.clone())),
            JsString::from(""),
            &IndexSet::default(),
        );
        let mut batch = DefaultNameGenerator::with_reserved_characters(
            Arc::new(RwLock::new(reserved)),
            JsString::from(""),
            &IndexSet::default(),
        );
        let expected: Vec<JsString> = (0..4000)
            .map(|_| {
                let s = single.generate_next_name();
                single.reserved_names.write().unwrap().insert(s.clone());
                s
            })
            .collect();
        let mut actual = Vec::new();
        batch.generate_next_names_interned(4000, &mut actual, true);
        assert_eq!(actual, expected);
        assert_eq!(
            *batch.reserved_names.read().unwrap(),
            *single.reserved_names.read().unwrap()
        );
    }

    #[test]
    fn keyword_or_bad_units_matches_token_stream() {
        for s in [
            "a",
            "if",
            "in",
            "do",
            "to",
            "for",
            "int",
            "new",
            "try",
            "var",
            "let",
            "foo",
            "eval",
            "void",
            "yield",
            "await",
            "class",
            "return",
            "default",
            "function",
            "interface",
            "instanceof",
            "synchronized",
            "IF",
            "a1",
        ] {
            let js = JsString::from(s);
            let expected = TokenStream::is_keyword(&js) || DefaultNameGenerator::is_bad_name(&js);
            assert_eq!(is_keyword_or_bad_units(js.as_units()), expected, "{s}");
        }
    }
}
