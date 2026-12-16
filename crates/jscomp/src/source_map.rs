/*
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
// Ported from Closure Compiler (https://github.com/google/closure-compiler), commit 256ac6a:
//   src/com/google/javascript/jscomp/SourceMap.java.

#![allow(clippy::collapsible_if, clippy::unnecessary_unwrap)] // Retain Java nested conditionals and null checks.
use crate::source_file_mapping::SourceFileMapping;
use closure_rhino::fast_hash::LookupMap;
use closure_rhino::{
    js_string::JsString,
    node::{Ast, NodeId},
    rhino_string_pool::RhinoStringPool,
};
use closure_sourcemap::{
    file_position::FilePosition,
    proto::mapping::OriginalMapping,
    source_map_generator::SourceMapGenerator,
    source_map_generator_v3::{
        BuiltMappingSlice, ParallelV3Tail, RawSourceContent, RawSourceContentReader,
        SliceSegmentBuilder, SourceMapGeneratorV3,
    },
};
use std::fmt;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
/// An enumeration of available source map formats
pub enum Format {
    DEFAULT,
    V3,
}
impl Format {
    pub const VALUES: &'static [Self] = &[Self::DEFAULT, Self::V3];
    // port: SourceMap.Format#valueOf
    pub fn value_of(name: &str) -> Option<Self> {
        Self::VALUES.iter().copied().find(|v| v.to_string() == name)
    }
    // port: SourceMap.Format#getInstance
    // port: SourceMap.Format.DEFAULT#getInstance
    // port: SourceMap.Format.V3#getInstance
    pub fn get_instance(self) -> SourceMap {
        SourceMap::new_v3(SourceMapGeneratorV3::new())
    }
}
impl fmt::Display for Format {
    // port: SourceMap.Format#toString
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
/// Source maps can be very large different levels of detail can be specified.
pub enum DetailLevel {
    // ALL is best when the fullest details are needed for debugging or for
    // code-origin analysis.
    ALL,
    // SYMBOLS is intended to be used for stack trace deobfuscation when full
    // detail is not needed.
    SYMBOLS,
}
impl DetailLevel {
    pub const VALUES: &'static [Self] = &[Self::ALL, Self::SYMBOLS];
    // port: SourceMap.DetailLevel#valueOf
    pub fn value_of(name: &str) -> Option<Self> {
        Self::VALUES.iter().copied().find(|v| v.to_string() == name)
    }
    // port: SourceMap.DetailLevel.ALL#apply
    // port: SourceMap.DetailLevel.SYMBOLS#apply
    #[inline]
    pub fn apply(self, ast: &Ast, node: NodeId) -> bool {
        match self {
            Self::ALL => true,
            Self::SYMBOLS => matches!(
                node.get_token(ast),
                closure_rhino::token::Token::CALL
                    | closure_rhino::token::Token::NEW
                    | closure_rhino::token::Token::FUNCTION
                    | closure_rhino::token::Token::NAME
                    | closure_rhino::token::Token::GETPROP
                    | closure_rhino::token::Token::GETELEM
                    | closure_rhino::token::Token::OPTCHAIN_GETPROP
                    | closure_rhino::token::Token::OPTCHAIN_GETELEM
                    | closure_rhino::token::Token::STRING_KEY
                    | closure_rhino::token::Token::GETTER_DEF
                    | closure_rhino::token::Token::SETTER_DEF
                    | closure_rhino::token::Token::MEMBER_FUNCTION_DEF
                    | closure_rhino::token::Token::TAGGED_TEMPLATELIT
            ),
        }
    }
}
impl fmt::Display for DetailLevel {
    // port: SourceMap.DetailLevel#toString
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}
/// Function that mape a "destination" location to use within the source map. Should return null if
/// the value is not mapped.
pub trait LocationMapping: Send + Sync + fmt::Display {
    /// @param location the location to transform
    /// @return the transformed location or null if not transformed
    // port: SourceMap.LocationMapping#map
    fn map(&self, location: &JsString) -> Option<JsString>;
    /// Rust-only: downcasting for Java's `Object#equals` on mappings (DESIGN.md, as `OpaqueProp`).
    fn as_any(&self) -> &dyn std::any::Any;
}
#[derive(Clone, Debug)]
/// Simple {@link LocationMapping} that strips a prefix from a location.
pub struct PrefixLocationMapping {
    pub prefix: JsString,
    pub replacement: JsString,
}
impl PrefixLocationMapping {
    // port: SourceMap.PrefixLocationMapping#PrefixLocationMapping
    pub fn new(prefix: impl Into<JsString>, replacement: impl Into<JsString>) -> Self {
        Self {
            prefix: prefix.into(),
            replacement: replacement.into(),
        }
    }
    // port: SourceMap.PrefixLocationMapping#hashCode
    pub fn hash_code(&self) -> i32 {
        31i32
            .wrapping_add(self.prefix.hash_code())
            .wrapping_mul(31)
            .wrapping_add(self.replacement.hash_code())
    }
}
impl LocationMapping for PrefixLocationMapping {
    // port: SourceMap.PrefixLocationMapping#map
    fn map(&self, location: &JsString) -> Option<JsString> {
        if location.starts_with(&self.prefix) {
            return Some(
                self.replacement
                    .concat(&location.substring_from(self.prefix.length())),
            );
        }
        None
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}
impl PartialEq for PrefixLocationMapping {
    // port: SourceMap.PrefixLocationMapping#equals
    fn eq(&self, other: &Self) -> bool {
        other.prefix == self.prefix && other.replacement == self.replacement
    }
}
impl Eq for PrefixLocationMapping {}
impl fmt::Display for PrefixLocationMapping {
    // port: SourceMap.PrefixLocationMapping#toString
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "({}|{})", self.prefix, self.replacement)
    }
}
#[derive(Clone, Debug)]
/// Maintains a mapping from a given node to the position in the source code at which its generated
/// form was placed. The positions are typically relative to the source file the node is located
/// in, but might be adjusted if that source is being concatenated to other sources.
pub struct Mapping {
    pub node: NodeId,
    pub start: FilePosition,
    pub end: Option<FilePosition>,
}
impl Mapping {
    // port: SourceMap.Mapping#toString
    pub fn to_string(&self, ast: &Ast) -> String {
        // This toString() representation is used for debugging purposes only.
        format!(
            "Mapping: start {}, end {}, node {}",
            self.start,
            self.end
                .map_or_else(|| "null".to_owned(), |end| end.to_string()),
            self.node.to_string(ast)
        )
    }
}
/// Rust-only (performance divergence): concrete V3 generator avoids dynamic dispatch on every
/// mapping and exposes the intra-chunk parallel V3 pipeline and direct UTF-8 `sourcesContent`
/// reader while preserving `SourceMap::new(Box<dyn SourceMapGenerator + Send>)` for custom ones.
enum Generator {
    V3(Box<SourceMapGeneratorV3>),
    Dynamic(Box<dyn SourceMapGenerator + Send>),
}

/// Rust-only (performance divergence): per-worker node/input-map resolver for the intra-chunk
/// parallel V3 pipeline. Borrows no `SourceMapGeneratorV3` state and caches `StaticSourceFile`
/// by pointer identity for the duration of a single immutable `&Ast` borrow.
pub struct SourceMapResolver {
    prefix_mappings: std::sync::Arc<[Box<dyn LocationMapping>]>,
    source_location_fixup_cache: LookupMap<JsString, JsString>,
    mapping: Option<Box<dyn SourceFileMapping + Send>>,
    last_source_file_id: u16,
    last_source_file_ptr: usize,
    last_source_file_name: Option<(String, JsString, JsString)>,
    last_source_has_no_input_map: bool,
    mapping_cache: crate::source_file_mapping::SourceMappingCache,
}

impl SourceMapResolver {
    fn fixup_source_location(&mut self, source_file: &JsString) -> JsString {
        if self.prefix_mappings.is_empty() {
            return source_file.to_owned();
        }
        if let Some(fixed) = self.source_location_fixup_cache.get(source_file) {
            return fixed.clone();
        }
        let mut fixed = None;
        for mapping in self.prefix_mappings.iter() {
            fixed = mapping.map(source_file);
            if fixed.is_some() {
                break;
            }
        }
        let fixed = RhinoStringPool::add_or_get(fixed.unwrap_or_else(|| source_file.to_owned()));
        self.source_location_fixup_cache
            .insert(source_file.to_owned(), fixed.clone());
        fixed
    }

    /// Resolve `mapping` against `ast` and feed the V3 slice builder directly.
    #[allow(clippy::unnecessary_unwrap)]
    pub fn add_mapping(&mut self, ast: &Ast, mapping: &Mapping, builder: &mut SliceSegmentBuilder) {
        let node = mapping.node;
        // Rust-only (performance divergence): single `Ast::cold` lookup reads `(lineno, charno,
        // original_name_key)` together, early-returning when `lineno == -1` before touching
        // `source_file_table` on inline-ID misses.
        let Some((mut line_no, mut char_no, orig_direct)) =
            node.source_pos_and_original_name_key(ast)
        else {
            return;
        };
        // Rust-only (performance divergence): consecutive mappings within a script almost always
        // share the same inline `source_file_id`, avoiding `source_file_table` lookups and `Arc`
        // pointer checks.
        let inline_id = node.inline_source_file_id(ast);
        if inline_id == 0 || inline_id != self.last_source_file_id {
            let Some(source_file) = node.get_static_source_file_ref(ast) else {
                return;
            };
            let ptr = std::sync::Arc::as_ptr(source_file) as *const () as usize;
            if ptr != self.last_source_file_ptr || self.last_source_file_name.is_none() {
                let name = source_file.get_name();
                if self
                    .last_source_file_name
                    .as_ref()
                    .is_none_or(|(prev, _, _)| prev != name)
                {
                    let js_name = RhinoStringPool::add_or_get(name);
                    let fixed_name = if self.prefix_mappings.is_empty() {
                        js_name.clone()
                    } else {
                        self.fixup_source_location(&js_name)
                    };
                    self.last_source_file_name = Some((name.to_owned(), js_name, fixed_name));
                    self.last_source_has_no_input_map = false;
                }
                self.last_source_file_ptr = ptr;
            }
            self.last_source_file_id = inline_id;
        }
        let original_name_key =
            orig_direct.or_else(|| SourceMap::get_fallback_original_name_key(ast, node));
        let line_base_offset = 1;
        if let Some(input_mapping) = &self.mapping
            && !self.last_source_has_no_input_map
        {
            let raw_source_file_name = &self.last_source_file_name.as_ref().unwrap().1;
            let source_mapping = input_mapping.get_source_mapping_cached(
                &mut self.mapping_cache,
                raw_source_file_name,
                line_no,
                char_no,
            );
            if source_mapping.is_none() {
                if let Some(cur) = self.mapping_cache.current
                    && let Some((cached_name, entry)) = self.mapping_cache.files.get_index(cur)
                    && cached_name == raw_source_file_name
                    && entry.consumer.is_none()
                {
                    self.last_source_has_no_input_map = true;
                }
            } else if source_mapping.as_ref().unwrap() == OriginalMapping::get_default_instance() {
                return;
            } else {
                let source_mapping = source_mapping.unwrap();
                let mut mapped_file = source_mapping.get_original_file();
                line_no = source_mapping.get_line_number();
                char_no = source_mapping.get_column_position();
                let identifier = source_mapping.get_identifier();
                let override_name = if source_mapping.has_identifier() && !identifier.is_empty() {
                    Some(identifier)
                } else {
                    None
                };
                if !self.prefix_mappings.is_empty() {
                    mapped_file = self.fixup_source_location(&mapped_file);
                }
                let sym = match &override_name {
                    Some(name) => Some(closure_rhino::node::OriginalNameRef::Other(name)),
                    None => original_name_key,
                };
                builder.add_mapping_resolved(
                    &mapped_file,
                    sym,
                    FilePosition::new(line_no - line_base_offset, char_no),
                    mapping.start,
                    mapping
                        .end
                        .expect("NullPointerException: source mapping end"),
                );
                return;
            }
        }
        builder.add_mapping_resolved(
            &self.last_source_file_name.as_ref().unwrap().2,
            original_name_key,
            FilePosition::new(line_no - line_base_offset, char_no),
            mapping.start,
            mapping
                .end
                .expect("NullPointerException: source mapping end"),
        );
    }
}

/// Collects information mapping the generated (compiled) source back to its original source for
/// debugging purposes.
///
/// @see CodeConsumer
/// @see CodeGenerator
/// @see CodePrinter
pub struct SourceMap {
    generator: Generator,
    /// Rust-only: shared (it is never changed in place) so that `try_clone` copies no mapping.
    prefix_mappings: std::sync::Arc<[Box<dyn LocationMapping>]>,
    source_location_fixup_cache: LookupMap<JsString, JsString>,
    /// A mapping derived from input source maps. Maps back to input sources that inputs to this
    /// compilation job have been generated from, and used to create a source map that maps all the way
    /// back to original inputs. {@code null} if no such mapping is wanted.
    mapping: Option<Box<dyn SourceFileMapping + Send>>,
    /// Rust-only: the last source file name seen by `add_mapping_for_node`, its `JsString`, and
    /// its prefix-fixed `JsString`.
    last_source_file_name: Option<(String, JsString, JsString)>,
    last_source_has_no_input_map: bool,
    /// Rust-only (performance divergence): what `mapping` found for the previous node.
    mapping_cache: crate::source_file_mapping::SourceMappingCache,
}
impl SourceMap {
    // port: SourceMap#SourceMap
    pub fn new(generator: Box<dyn SourceMapGenerator + Send>) -> Self {
        Self {
            generator: Generator::Dynamic(generator),
            prefix_mappings: std::sync::Arc::new([]),
            source_location_fixup_cache: LookupMap::default(),
            last_source_file_name: None,
            last_source_has_no_input_map: false,
            mapping: None,
            mapping_cache: Default::default(),
        }
    }
    fn new_v3(generator: SourceMapGeneratorV3) -> Self {
        Self {
            generator: Generator::V3(Box::new(generator)),
            prefix_mappings: std::sync::Arc::new([]),
            source_location_fixup_cache: LookupMap::default(),
            last_source_file_name: None,
            last_source_has_no_input_map: false,
            mapping: None,
            mapping_cache: Default::default(),
        }
    }
    /// Rust-only, not in Java (performance divergence): a copy of this map in its current state
    /// (generator, prefix mappings, input-map lookup and the caches, which only remember earlier
    /// results), for building the map of one chunk on a worker thread
    /// (`Compiler::prepare_chunk_outputs`). `None` when the generator or the input-map lookup
    /// cannot be copied.
    pub fn try_clone(&self) -> Option<SourceMap> {
        let mapping = match &self.mapping {
            Some(mapping) => Some(mapping.try_clone()?),
            None => None,
        };
        let generator = match &self.generator {
            Generator::V3(v3) => Generator::V3(v3.clone()),
            Generator::Dynamic(g) => Generator::Dynamic(g.try_clone()?),
        };
        Some(Self {
            generator,
            prefix_mappings: self.prefix_mappings.clone(),
            source_location_fixup_cache: self.source_location_fixup_cache.clone(),
            mapping,
            last_source_file_name: self.last_source_file_name.clone(),
            last_source_has_no_input_map: false,
            mapping_cache: self.mapping_cache.clone(),
        })
    }
    /// Rust-only (performance divergence): clone only the node/input-map resolver for a parallel
    /// slice worker without duplicating `SourceMapGeneratorV3`'s `sourcesContent` map.
    pub fn try_clone_resolver(&self) -> Option<SourceMapResolver> {
        let mapping = match &self.mapping {
            Some(mapping) => Some(mapping.try_clone()?),
            None => None,
        };
        Some(SourceMapResolver {
            prefix_mappings: self.prefix_mappings.clone(),
            source_location_fixup_cache: self.source_location_fixup_cache.clone(),
            mapping,
            last_source_file_id: 0,
            last_source_file_ptr: 0,
            last_source_file_name: self.last_source_file_name.clone(),
            last_source_has_no_input_map: false,
            mapping_cache: self.mapping_cache.clone(),
        })
    }
    /// Rust-only (performance divergence): whether this map can use the intra-chunk parallel V3
    /// segment builder and VLQ encoder.
    pub fn can_build_parallel(&self) -> bool {
        matches!(&self.generator, Generator::V3(v3) if v3.can_build_parallel())
    }
    /// Rust-only (performance divergence): create a streaming segment builder for one contiguous
    /// script slice of this V3 map.
    pub fn new_slice_builder(
        &self,
        is_first_slice: bool,
        estimated_mappings: usize,
    ) -> SliceSegmentBuilder {
        match &self.generator {
            Generator::V3(v3) => v3.new_slice_builder(is_first_slice, estimated_mappings),
            Generator::Dynamic(_) => panic!("parallel slice builder requires V3 generator"),
        }
    }
    /// Rust-only (performance divergence): stitch ordered `BuiltMappingSlice`s and encode the V3
    /// map in parallel.
    pub fn assemble_parallel(
        &mut self,
        file_name: impl Into<JsString>,
        slices: Vec<BuiltMappingSlice>,
        threads: usize,
    ) -> Option<(Vec<String>, ParallelV3Tail)> {
        let name = self.fixup_source_location(&file_name.into());
        match &self.generator {
            Generator::V3(v3) => v3.assemble_parallel(Some(name), slices, threads),
            Generator::Dynamic(_) => None,
        }
    }
    /// Rust-only, not in Java (performance divergence): room for `additional` more mappings in
    /// the generator (`SourceMapGenerator::reserve_mappings`), for a caller that knows how many
    /// it will add at most.
    pub fn reserve_mappings(&mut self, additional: usize) {
        match &mut self.generator {
            Generator::V3(v3) => v3.reserve_mappings(additional),
            Generator::Dynamic(g) => g.reserve_mappings(additional),
        }
    }
    // port: SourceMap#addMapping(Mapping)
    pub fn add_mapping(&mut self, ast: &Ast, mapping: &Mapping) {
        self.add_mapping_for_node(ast, mapping.node, mapping.start, mapping.end);
    }
    // port: SourceMap#addMapping(Node,FilePosition,FilePosition)
    #[allow(clippy::unnecessary_unwrap)] // Retain Java null/default/mapped branches.
    pub fn add_mapping_for_node(
        &mut self,
        ast: &Ast,
        node: NodeId,
        output_start_position: FilePosition,
        output_end_position: Option<FilePosition>,
    ) {
        // If the node does not have an associated source file or
        // its line number is -1, then the node does not have sufficient
        // information for a mapping to be useful.
        // Rust-only (performance divergence): the source file is read in place instead of copied.
        let source_file = node.get_static_source_file_ref(ast);
        if source_file.is_none() || node.get_lineno(ast) < 0 {
            return;
        }
        // Rust-only: the file name converted (and prefix-fixed) for the previous node is reused
        // (performance divergence).
        let source_file = source_file.unwrap();
        if self
            .last_source_file_name
            .as_ref()
            .is_none_or(|(name, _, _)| name != source_file.get_name())
        {
            let name = source_file.get_name();
            // Rust-only (performance divergence): pool strings, which every mapping of a node of
            // this file copies (and the generator drops) without a reference count.
            let js_name = RhinoStringPool::add_or_get(name);
            let fixed_name = if self.prefix_mappings.is_empty() {
                js_name.clone()
            } else {
                self.fixup_source_location(&js_name)
            };
            self.last_source_file_name = Some((name.to_owned(), js_name, fixed_name));
            self.last_source_has_no_input_map = false;
        }
        let mut line_no = node.get_lineno(ast);
        let mut char_no = node.get_charno(ast);
        let original_name_ref = Self::get_original_name_ref(ast, node);
        let mut mapped_owned: Option<(JsString, Option<JsString>)> = None;
        if let Some(mapping) = &self.mapping
            && !self.last_source_has_no_input_map
        {
            let raw_source_file_name = &self.last_source_file_name.as_ref().unwrap().1;
            let source_mapping = mapping.get_source_mapping_cached(
                &mut self.mapping_cache,
                raw_source_file_name,
                line_no,
                char_no,
            );
            if source_mapping.is_none() {
                // The source file does not have a input map. We consider this to be an
                // original source range and include it in the output map.
                if let Some(cur) = self.mapping_cache.current
                    && let Some((cached_name, entry)) = self.mapping_cache.files.get_index(cur)
                    && cached_name == raw_source_file_name
                    && entry.consumer.is_none()
                {
                    self.last_source_has_no_input_map = true;
                }
            } else if source_mapping.as_ref().unwrap() == OriginalMapping::get_default_instance() {
                // The source file does have an input map, but it does not map the
                // location. We consider this to be a synthetic code range and do not
                // include it in the output map.
                // TODO b/452676030 - Report the sourceless mapping.
                return;
            } else {
                // The source file mapped our code range to its original source location.
                let source_mapping = source_mapping.unwrap();
                let mut mapped_file = source_mapping.get_original_file();
                line_no = source_mapping.get_line_number();
                char_no = source_mapping.get_column_position();
                let identifier = source_mapping.get_identifier();
                let override_name = if source_mapping.has_identifier() && !identifier.is_empty() {
                    Some(identifier)
                } else {
                    None
                };
                if !self.prefix_mappings.is_empty() {
                    mapped_file = self.fixup_source_location(&mapped_file);
                }
                mapped_owned = Some((mapped_file, override_name));
            }
        }
        let (source_file_name, original_name) = match &mapped_owned {
            Some((mapped_file, override_name)) => {
                (mapped_file, override_name.as_ref().or(original_name_ref))
            }
            None => (
                &self.last_source_file_name.as_ref().unwrap().2,
                original_name_ref,
            ),
        };
        // Rhino source lines are one based but for v3 source maps, we make
        // them zero based.
        let line_base_offset = 1;
        let orig = FilePosition::new(line_no - line_base_offset, char_no);
        let end = output_end_position.expect("NullPointerException: source mapping end");
        match &mut self.generator {
            Generator::V3(v3) => {
                v3.add_mapping_ref(
                    Some(source_file_name),
                    original_name,
                    orig,
                    output_start_position,
                    end,
                );
            }
            Generator::Dynamic(g) => {
                g.add_mapping(
                    Some(source_file_name.clone()),
                    original_name.cloned(),
                    orig,
                    output_start_position,
                    end,
                );
            }
        }
    }
    // port: SourceMap#addSourceFile
    pub fn add_source_file(&mut self, name: &JsString, code: Option<&JsString>) {
        let name = self.fixup_source_location(name);
        match &mut self.generator {
            Generator::V3(v3) => v3.add_sources_content(name, code.cloned()),
            Generator::Dynamic(g) => g.add_sources_content(name, code.cloned()),
        }
    }
    /// Rust-only (performance divergence): `add_source_file` with the code `read` gives, read
    /// when a map that names the file is written (`add_sources_content_read_later`).
    pub fn add_source_file_read_later(
        &mut self,
        name: &JsString,
        read: closure_sourcemap::source_map_generator::SourceContentReader,
    ) {
        let name = self.fixup_source_location(name);
        match &mut self.generator {
            Generator::V3(v3) => v3.add_sources_content_read_later(name, read),
            Generator::Dynamic(g) => g.add_sources_content_read_later(name, read),
        }
    }
    /// Rust-only (performance divergence): `add_source_file_read_later` with raw UTF-8 bytes from
    /// disk so V3 map emission escapes UTF-8 directly without UTF-16 decode or caching.
    pub fn add_source_file_read_later_raw(
        &mut self,
        name: &JsString,
        read: RawSourceContentReader,
    ) {
        let name = self.fixup_source_location(name);
        match &mut self.generator {
            Generator::V3(v3) => v3.add_sources_content_read_later_raw(name, read),
            Generator::Dynamic(g) => g.add_sources_content_read_later(
                name,
                std::sync::Arc::new(move || match read() {
                    RawSourceContent::Utf8(bytes) => {
                        let slice = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(&bytes);
                        JsString::from(std::str::from_utf8(slice).expect("validated UTF-8"))
                    }
                    RawSourceContent::Text(text) => text,
                }),
            ),
        }
    }
    // port: SourceMap#getOriginalName
    /// Rust-only (performance divergence): borrows original name directly without cloning
    /// `JsString` and dispatches on `node.get_token(ast)` once.
    #[inline]
    fn get_original_name_ref(ast: &Ast, node: NodeId) -> Option<&JsString> {
        if let Some(original_name) = node.get_original_name_ref(ast) {
            return Some(original_name);
        }
        // If this is the name identifier of a function declaration/expression and the name node itself
        // has no originalName, fall back to the enclosing FUNCTION node's originalName.
        // This covers functions that were originally anonymous (class methods compiled to prototype
        // assignments, `var f = function(){}` patterns): SourceInformationAnnotator skips empty-string
        // NAME nodes but always annotates the FUNCTION node. When the renaming pass later fills in the
        // NAME, the node's originalName remains null. The FUNCTION node's originalName is the correct
        // original name to use.
        match node.get_token(ast) {
            closure_rhino::token::Token::NAME => {
                if let Some(parent) = node.get_parent(ast)
                    && parent.is_function(ast)
                    && parent.get_first_child(ast) == Some(node)
                {
                    return parent.get_original_name_ref(ast);
                }
                None
            }
            closure_rhino::token::Token::MEMBER_FUNCTION_DEF => node
                .get_first_child(ast)
                .unwrap()
                .get_original_name_ref(ast),
            _ => None,
        }
    }
    /// Rust-only (performance divergence): fallback original-name key for `NAME` (enclosing
    /// `FUNCTION` name) and `MEMBER_FUNCTION_DEF` when `node`'s own `original_name` is absent.
    #[inline]
    fn get_fallback_original_name_key(
        ast: &Ast,
        node: NodeId,
    ) -> Option<closure_rhino::node::OriginalNameRef<'_>> {
        match node.get_token(ast) {
            closure_rhino::token::Token::NAME => {
                if let Some(parent) = node.get_parent(ast)
                    && parent.is_function(ast)
                    && parent.get_first_child(ast) == Some(node)
                {
                    return parent.get_original_name_key(ast);
                }
                None
            }
            closure_rhino::token::Token::MEMBER_FUNCTION_DEF => node
                .get_first_child(ast)
                .unwrap()
                .get_original_name_key(ast),
            _ => None,
        }
    }
    /// @param sourceFile The source file location to fixup.
    /// @return a remapped source file.
    // port: SourceMap#fixupSourceLocation
    fn fixup_source_location(&mut self, source_file: &JsString) -> JsString {
        if self.prefix_mappings.is_empty() {
            return source_file.to_owned();
        }
        let mut fixed = self.source_location_fixup_cache.get(source_file).cloned();
        if let Some(fixed) = fixed {
            return fixed;
        }
        // Replace the first prefix found with its replacement
        for mapping in self.prefix_mappings.iter() {
            fixed = mapping.map(source_file);
            if fixed.is_some() {
                break;
            }
        }
        // If none of the mappings match then use the original file path.
        // Rust-only (performance divergence): the cache keeps a pool string, which the mappings
        // of every node of the file copy without a reference count.
        let fixed = RhinoStringPool::add_or_get(fixed.unwrap_or_else(|| source_file.to_owned()));
        self.source_location_fixup_cache
            .insert(source_file.to_owned(), fixed.clone());
        fixed
    }
    // port: SourceMap#appendTo
    pub fn append_to(
        &mut self,
        out: &mut dyn fmt::Write,
        name: impl Into<JsString>,
    ) -> fmt::Result {
        let name = self.fixup_source_location(&name.into());
        match &mut self.generator {
            Generator::V3(v3) => v3.write_to(out, Some(name)),
            Generator::Dynamic(g) => g.write_to(out, Some(name)),
        }
    }
    // port: SourceMap#reset
    pub fn reset(&mut self) {
        match &mut self.generator {
            Generator::V3(v3) => v3.reset(),
            Generator::Dynamic(g) => g.reset(),
        }
        self.source_location_fixup_cache.clear();
        self.last_source_file_name = None;
        self.last_source_has_no_input_map = false;
    }
    // port: SourceMap#setStartingPosition
    pub fn set_starting_position(&mut self, offset_line: i32, offset_index: i32) {
        match &mut self.generator {
            Generator::V3(v3) => v3.set_starting_position(offset_line, offset_index),
            Generator::Dynamic(g) => g.set_starting_position(offset_line, offset_index),
        }
    }
    // port: SourceMap#setWrapperPrefix
    pub fn set_wrapper_prefix(&mut self, prefix: &JsString) {
        match &mut self.generator {
            Generator::V3(v3) => v3.set_wrapper_prefix(prefix.clone()),
            Generator::Dynamic(g) => g.set_wrapper_prefix(prefix.clone()),
        }
    }
    // port: SourceMap#validate
    pub fn validate(&mut self, validate: bool) {
        match &mut self.generator {
            Generator::V3(v3) => v3.validate(validate),
            Generator::Dynamic(g) => g.validate(validate),
        }
    }
    /// Sets whether to omit a mapped segment whose original position and name are identical to
    /// those of the previous segment on the same generated line.
    // port: SourceMap#setMergeIdenticalSegments
    pub fn set_merge_identical_segments(&mut self, merge_identical_segments: bool) {
        match &mut self.generator {
            Generator::V3(v3) => v3.set_merge_identical_segments(merge_identical_segments),
            Generator::Dynamic(g) => g.set_merge_identical_segments(merge_identical_segments),
        }
    }
    /// Provides the generated code so mapped segments whose span contains only separator
    /// characters (`, ) ; :` and whitespace) are omitted when `append_to` writes the map. Pass
    /// `None` to disable.
    ///
    /// Because mappings are checked using final shifted line and column coordinates (including any
    /// `set_wrapper_prefix` and `set_starting_position` offsets), `generated_code` must contain the
    /// final offset/wrapped output, including any prefix or preceding buffer text.
    // port: SourceMap#setGeneratedCodeForSeparatorPruning
    pub fn set_generated_code_for_separator_pruning(&mut self, generated_code: Option<JsString>) {
        match &mut self.generator {
            Generator::V3(v3) => v3.set_generated_code_for_separator_pruning(generated_code),
            Generator::Dynamic(g) => g.set_generated_code_for_separator_pruning(generated_code),
        }
    }
    ///
    // port: SourceMap#setPrefixMappings
    #[allow(clippy::empty_docs)] // Retain Java's empty Javadoc.
    pub fn set_prefix_mappings(
        &mut self,
        source_map_location_mappings: Vec<Box<dyn LocationMapping>>,
    ) {
        self.prefix_mappings = source_map_location_mappings.into();
        self.last_source_file_name = None;
        self.last_source_has_no_input_map = false;
    }
    // port: SourceMap#setSourceFileMapping
    pub fn set_source_file_mapping(&mut self, mapping: Option<Box<dyn SourceFileMapping + Send>>) {
        self.mapping = mapping;
        self.mapping_cache = Default::default();
        self.last_source_has_no_input_map = false;
    }
}
