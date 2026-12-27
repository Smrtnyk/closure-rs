/*
 * Copyright 2011 The Closure Compiler Authors.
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
//   src/com/google/debugging/sourcemap/SourceMapGeneratorV3.java.

use crate::{
    base64_vlq::Base64VLQ,
    file_position::FilePosition,
    gson::JsonElement,
    source_map_consumer_v3::SourceMapConsumerV3,
    source_map_generator::{SourceContentReader, SourceMapGenerator},
    source_map_parse_exception::SourceMapParseException as Error,
    source_map_section::{SectionType, SourceMapSection},
    util::Util,
};
use closure_rhino::fast_hash::{IndexMap, LookupMap};
use closure_rhino::helper_threads::{available_cpus, spawn_detached_on_pool};
use closure_rhino::js_string::JsString;
const UNMAPPED: i32 = -1;
use std::fmt::{self, Write};
use std::sync::{Arc, Condvar, Mutex};

/// Rust-only (performance divergence): controls the intra-chunk parallel V3 source map pipeline,
/// fast `prep_mappings`, and direct UTF-8 parallel `sourcesContent` escaping.
/// - default: enabled
/// - `off`: disabled (serial path)
/// - `verify`: runs the fast/parallel paths alongside the serial reference and asserts exact parity
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ParallelSourcemapMode {
    On,
    Off,
    Verify,
}

pub fn parallel_sourcemap_mode() -> ParallelSourcemapMode {
    static MODE: std::sync::LazyLock<ParallelSourcemapMode> = std::sync::LazyLock::new(|| {
        match std::env::var("CLOSURE_RS_PARALLEL_SOURCEMAP").as_deref() {
            Ok("off") => ParallelSourcemapMode::Off,
            Ok("verify") => ParallelSourcemapMode::Verify,
            _ => ParallelSourcemapMode::On,
        }
    });
    *MODE
}

/// Rust-only (performance divergence): either raw valid UTF-8 bytes read directly from disk (with
/// optional leading UTF-8 BOM not yet stripped), or a decoded UTF-16 `JsString` fallback.
pub enum RawSourceContent {
    Utf8(Vec<u8>),
    Text(JsString),
}

/// Rust-only (performance divergence): lazy reader returning raw UTF-8 bytes or a `JsString`
/// without retaining the file's code in `SourceFile::state.code`.
pub type RawSourceContentReader = std::sync::Arc<dyn Fn() -> RawSourceContent + Send + Sync>;
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExtensionValue {
    String(JsString),
    Integer(i32),
    JsonElement(JsonElement),
}
impl fmt::Display for ExtensionValue {
    // Rust Display dispatch among the supported Java Object value types.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::String(v) => write!(f, "{v}"),
            Self::Integer(v) => write!(f, "{v}"),
            Self::JsonElement(v) => write!(f, "{v}"),
        }
    }
}
pub trait ExtensionMergeAction {
    // port: SourceMapGeneratorV3.ExtensionMergeAction#merge
    fn merge(
        &mut self,
        extension_key: &JsString,
        current_value: &ExtensionValue,
        new_value: &ExtensionValue,
    ) -> ExtensionValue;
}
impl<F: FnMut(&JsString, &ExtensionValue, &ExtensionValue) -> ExtensionValue> ExtensionMergeAction
    for F
{
    // Rust closure adapter.
    fn merge(&mut self, k: &JsString, c: &ExtensionValue, n: &ExtensionValue) -> ExtensionValue {
        self(k, c, n)
    }
}
/// Rust-only (performance divergence): a source's content (Java keeps a String), or what reads it
/// when the map is written (`add_sources_content_read_later`): a content the map never names is
/// never read.
#[derive(Clone)]
enum SourceContent {
    Text(JsString),
    ReadLater(SourceContentReader),
    ReadLaterRaw(RawSourceContentReader),
}
#[derive(Clone)]
pub struct SourceMapGeneratorV3 {
    mappings: Vec<Mapping>,
    source_file_map: MappingNames,
    source_file_content_map: IndexMap<JsString, Option<SourceContent>>,
    original_name_map: MappingNames,
    max_used_end_line: i32,
    /// Rust-only (performance divergence): tracks whether every added mapping has non-negative
    /// coordinates and a strictly non-empty span (`start < end`), allowing `prep_mappings` to
    /// compute `max_used_end_line` in O(1) without a redundant `MappingTraversal`.
    all_mappings_non_empty_non_neg: bool,
    max_added_end_line: i32,
    offset_position: FilePosition,
    prefix_position: FilePosition,
    extensions: IndexMap<JsString, ExtensionValue>,
    source_root_path: Option<JsString>,
    /// Whether to omit a mapped segment whose original position and name are identical to those
    /// of the previous segment written on the same generated line.
    merge_identical_segments: bool,
    /// Generated code used to omit mapped segments whose span holds only separators (`, ) ; :`
    /// and whitespace), or `None` when separator pruning is disabled.
    generated_code_for_separator_pruning: Option<JsString>,
}
impl Default for SourceMapGeneratorV3 {
    fn default() -> Self {
        Self {
            mappings: Vec::new(),
            source_file_map: MappingNames::default(),
            source_file_content_map: IndexMap::default(),
            original_name_map: MappingNames::default(),
            max_used_end_line: 0,
            all_mappings_non_empty_non_neg: true,
            max_added_end_line: 0,
            offset_position: FilePosition::default(),
            prefix_position: FilePosition::default(),
            extensions: IndexMap::default(),
            source_root_path: None,
            merge_identical_segments: true,
            generated_code_for_separator_pruning: None,
        }
    }
}
impl SourceMapGeneratorV3 {
    // port: SourceMapGeneratorV3#SourceMapGeneratorV3
    pub fn new() -> Self {
        Self::default()
    }
    // port: SourceMapGeneratorV3#reset
    pub fn reset(&mut self) {
        self.mappings.clear();
        self.source_file_map.clear();
        self.original_name_map.clear();
        self.max_used_end_line = 0;
        self.all_mappings_non_empty_non_neg = true;
        self.max_added_end_line = 0;
        self.offset_position = FilePosition::new(0, 0);
        self.prefix_position = FilePosition::new(0, 0);
        self.generated_code_for_separator_pruning = None;
    }
    // port: SourceMapGeneratorV3#validate
    pub fn validate(&mut self, _validate: bool) {}
    /// Sets whether to omit a mapped segment whose source, original line, original column, and
    /// name are identical to those of the previous segment written on the same generated line.
    ///
    /// Lookups from a generated position to an original position are unchanged: a lookup
    /// resolves to the closest preceding segment on the line, which carries the same original
    /// position and name. The first segment of each generated line is always written, and
    /// unmapped segments are never merged. Reverse lookups may report fewer generated columns
    /// for an original position. Enabled by default.
    // port: SourceMapGeneratorV3#setMergeIdenticalSegments
    pub fn set_merge_identical_segments(&mut self, merge_identical_segments: bool) {
        self.merge_identical_segments = merge_identical_segments;
    }
    // port: SourceMapGeneratorV3#setGeneratedCodeForSeparatorPruning
    pub fn set_generated_code_for_separator_pruning(&mut self, generated_code: Option<JsString>) {
        self.generated_code_for_separator_pruning = generated_code;
    }
    // port: SourceMapGeneratorV3#setWrapperPrefix
    pub fn set_wrapper_prefix(&mut self, prefix: impl Into<JsString>) {
        let mut prefix_line = 0i32;
        let mut prefix_index = 0i32;
        let prefix = prefix.into();
        for i in 0..prefix.length() {
            if prefix.char_at(i) == b'\n' as u16 {
                prefix_line = prefix_line.wrapping_add(1);
                prefix_index = 0;
            } else {
                prefix_index = prefix_index.wrapping_add(1);
            }
        }
        self.prefix_position = FilePosition::new(prefix_line, prefix_index);
    }
    // port: SourceMapGeneratorV3#setStartingPosition
    pub fn set_starting_position(&mut self, offset_line: i32, offset_index: i32) {
        assert!(offset_line >= 0, "java.lang.IllegalStateException");
        assert!(offset_index >= 0, "java.lang.IllegalStateException");
        self.offset_position = FilePosition::new(offset_line, offset_index);
    }
    // port: SourceMapGeneratorV3#addMapping
    pub fn add_mapping(
        &mut self,
        source_name: Option<JsString>,
        symbol_name: Option<JsString>,
        source_start_position: FilePosition,
        start_position: FilePosition,
        end_position: FilePosition,
    ) {
        self.add_mapping_ref(
            source_name.as_ref(),
            symbol_name.as_ref(),
            source_start_position,
            start_position,
            end_position,
        );
    }
    /// Rust-only (performance divergence): borrow-based `add_mapping` avoiding `JsString` clones
    /// when consecutive mappings reuse the same source file or interned symbol name.
    pub fn add_mapping_ref(
        &mut self,
        source_name: Option<&JsString>,
        symbol_name: Option<&JsString>,
        source_start_position: FilePosition,
        start_position: FilePosition,
        end_position: FilePosition,
    ) {
        let Some(source_name) = source_name else {
            return;
        };
        if source_start_position.get_line() < 0 {
            return;
        }
        let mut adjusted_start = start_position;
        let mut adjusted_end = end_position;
        if self.offset_position.get_line() != 0 || self.offset_position.get_column() != 0 {
            let offset_line = self.offset_position.get_line();
            let mut start_offset_position = self.offset_position.get_column();
            let mut end_offset_position = self.offset_position.get_column();
            if start_position.get_line() > 0 {
                start_offset_position = 0;
            }
            if end_position.get_line() > 0 {
                end_offset_position = 0;
            }
            adjusted_start = FilePosition::new(
                start_position.get_line().wrapping_add(offset_line),
                start_position
                    .get_column()
                    .wrapping_add(start_offset_position),
            );
            adjusted_end = FilePosition::new(
                end_position.get_line().wrapping_add(offset_line),
                end_position.get_column().wrapping_add(end_offset_position),
            );
        }
        if let Some(last_mapping) = self.mappings.last() {
            let last_line = last_mapping.start_position.get_line();
            let last_column = last_mapping.start_position.get_column();
            let next_line = adjusted_start.get_line();
            let next_column = adjusted_start.get_column();
            assert!(
                next_line > last_line || (next_line == last_line && next_column >= last_column),
                "java.lang.IllegalStateException: Incorrect source mappings order, previous : ({last_line},{last_column})\nnew : ({next_line},{next_column})"
            );
        }
        // Consecutive mappings commonly come from the same file.
        let source_file = match self.mappings.last() {
            Some(last) => {
                let last_name = self.source_file_map.name(last.source_file);
                if last_name.ptr_eq(source_name) || last_name == source_name {
                    last.source_file
                } else {
                    self.source_file_map.intern_ref(source_name)
                }
            }
            None => self.source_file_map.intern_ref(source_name),
        };
        let start_l = adjusted_start.get_line();
        let start_c = adjusted_start.get_column();
        let end_l = adjusted_end.get_line();
        let end_c = adjusted_end.get_column();
        if start_l < 0
            || start_c < 0
            || end_l > 1_000_000_000
            || end_c > 1_000_000_000
            || !(end_l > start_l || (end_l == start_l && end_c > start_c))
        {
            self.all_mappings_non_empty_non_neg = false;
        }
        self.max_added_end_line = self.max_added_end_line.max(end_l);
        self.mappings.push(Mapping {
            source_file,
            original_name: symbol_name
                .map_or(UNMAPPED, |name| self.original_name_map.intern_ref(name)),
            original_position: source_start_position,
            start_position: adjusted_start,
            end_position: adjusted_end,
        });
    }
    // port: SourceMapGeneratorV3#addSourcesContent
    // Java's map value is a nullable String: a null content (e.g. a null "sourcesContent" entry of
    // an input source map) is stored too, replacing earlier content, and is written as "".
    pub fn add_sources_content(&mut self, source: impl Into<JsString>, content: Option<JsString>) {
        self.source_file_content_map
            .insert(source.into(), content.map(SourceContent::Text));
    }
    /// Rust-only (performance divergence): `add_sources_content` of the content `read` gives,
    /// read when the map is written and only if the map names `source` (Java reads it now). The
    /// content is the same whenever it is read; a later `add_sources_content` of `source`
    /// replaces it as it replaces a content.
    pub fn add_sources_content_read_later(
        &mut self,
        source: impl Into<JsString>,
        read: SourceContentReader,
    ) {
        self.source_file_content_map
            .insert(source.into(), Some(SourceContent::ReadLater(read)));
    }
    /// Rust-only (performance divergence): like `add_sources_content_read_later`, but allows the
    /// reader to return raw UTF-8 bytes directly from disk so JSON escaping bypasses UTF-16 decode.
    pub fn add_sources_content_read_later_raw(
        &mut self,
        source: impl Into<JsString>,
        read: RawSourceContentReader,
    ) {
        self.source_file_content_map
            .insert(source.into(), Some(SourceContent::ReadLaterRaw(read)));
    }
    // port: SourceMapGeneratorV3#mergeMapSection(int,int,String)
    pub fn merge_map_section(
        &mut self,
        line: i32,
        column: i32,
        map_section_contents: impl Into<JsString>,
    ) -> Result<(), Error> {
        self.set_starting_position(line, column);
        let mut section = SourceMapConsumerV3::new();
        section.parse(map_section_contents)?;
        section.visit_mappings(&mut ConsumerEntryVisitor(self));
        Ok(())
    }
    // port: SourceMapGeneratorV3#mergeMapSection(int,int,String,ExtensionMergeAction)
    pub fn merge_map_section_with_merge_action(
        &mut self,
        line: i32,
        column: i32,
        map_section_contents: impl Into<JsString>,
        merge_action: &mut dyn ExtensionMergeAction,
    ) -> Result<(), Error> {
        self.set_starting_position(line, column);
        let mut section = SourceMapConsumerV3::new();
        section.parse(map_section_contents)?;
        section.visit_mappings(&mut ConsumerEntryVisitor(self));
        for (key, value) in section.get_extensions() {
            let extension_key = key;
            if self.extensions.contains_key(extension_key) {
                let value = merge_action.merge(
                    extension_key,
                    self.extensions.get(extension_key).unwrap(),
                    value,
                );
                self.extensions.insert(extension_key.clone(), value);
            } else {
                self.extensions.insert(extension_key.clone(), value.clone());
            }
        }
        Ok(())
    }
    // port: SourceMapGeneratorV3#appendTo
    pub fn append_to(
        &mut self,
        out: &mut dyn Write,
        name: Option<JsString>,
    ) -> Result<JsString, fmt::Error> {
        let mut units = Vec::new();
        self.write_map(&mut JavaAppendable::new(out, Some(&mut units)), name)?;
        Ok(JsString::from_units(units))
    }

    fn write_map(&mut self, out: &mut JavaAppendable<'_>, name: Option<JsString>) -> fmt::Result {
        let max_line = self.prep_mappings()?.wrapping_add(1);
        out.write_str("{\n")?;
        Self::append_first_field(out, "version", "3")?;
        if let Some(name) = name {
            Self::append_escaped_field(out, "file", &name)?;
        }
        Self::append_field(out, "lineCount", max_line.to_string())?;
        if let Some(root) = &self.source_root_path
            && !root.is_empty()
        {
            Self::append_escaped_field(out, "sourceRoot", root)?;
        }
        Self::append_field_start(out, "mappings")?;
        let traversal = MappingTraversal::new(&self.mappings, self.prefix_position);
        LineMapper::new(
            out,
            max_line,
            self.merge_identical_segments,
            self.generated_code_for_separator_pruning.as_ref(),
            &mut self.source_file_map,
            &mut self.original_name_map,
        )
        .append_line_mappings(traversal)?;
        Self::append_field_end(out);
        Self::append_field_start(out, "sources")?;
        out.write_char('[')?;
        self.add_source_name_map(out)?;
        out.write_char(']')?;
        Self::append_field_end(out);
        self.add_sources_content_map(out)?;
        Self::append_field_start(out, "names")?;
        out.write_char('[')?;
        self.add_symbol_name_map(out)?;
        out.write_char(']')?;
        Self::append_field_end(out);
        for (key, value) in &self.extensions {
            match value {
                ExtensionValue::String(value) => Self::append_escaped_field(out, key, value)?,
                ExtensionValue::Integer(value) => Self::append_field(out, key, value.to_string())?,
                ExtensionValue::JsonElement(value) => {
                    Self::append_field(out, key, value.to_js_string())?
                }
            }
        }
        out.write_str("\n}\n")
    }
    // port: SourceMapGeneratorV3#setSourceRoot
    pub fn set_source_root(&mut self, path: impl Into<JsString>) {
        self.source_root_path = Some(path.into());
    }
    // port: SourceMapGeneratorV3#addExtension
    pub fn add_extension(
        &mut self,
        name: impl Into<JsString>,
        object: ExtensionValue,
    ) -> Result<(), Error> {
        let name = name.into();
        if !name.starts_with("x_") {
            return Err(Error::new(
                JsString::from("Extension '")
                    .concat(&name)
                    .concat(&"' must start with 'x_'".into()),
            ));
        }
        self.extensions.insert(name, object);
        Ok(())
    }
    // port: SourceMapGeneratorV3#removeExtension
    pub fn remove_extension(&mut self, name: impl Into<JsString>) {
        let name = name.into();
        if self.extensions.contains_key(&name) {
            self.extensions.shift_remove(&name);
        }
    }
    // port: SourceMapGeneratorV3#hasExtension
    pub fn has_extension(&self, name: impl Into<JsString>) -> bool {
        self.extensions.contains_key(&name.into())
    }
    // port: SourceMapGeneratorV3#getExtension
    pub fn get_extension(&self, name: impl Into<JsString>) -> Option<&ExtensionValue> {
        self.extensions.get(&name.into())
    }
    // port: SourceMapGeneratorV3#addSourceNameMap
    fn add_source_name_map(&self, out: &mut JavaAppendable<'_>) -> fmt::Result {
        Self::add_name_map(out, &self.source_file_map)
    }
    // port: SourceMapGeneratorV3#addSourcesContentMap
    fn add_sources_content_map(&self, out: &mut JavaAppendable<'_>) -> fmt::Result {
        // A map without sourcesContent needs neither per-source lookups nor workers.
        if self.source_file_content_map.is_empty() {
            return Ok(());
        }
        let names: Arc<[JsString]> = self.source_file_map.emitted_names().cloned().collect();
        let entries: Arc<[Option<SourceContent>]> = names
            .iter()
            .map(|name| self.source_file_content_map.get(name).cloned().flatten())
            .collect();
        let threads = available_cpus().clamp(1, 8);
        Self::write_sources_content_entries(out, &names, entries, threads, None)
    }

    fn write_source_content_direct(
        out: &mut JavaAppendable<'_>,
        content: &SourceContent,
        verify: bool,
    ) -> fmt::Result {
        match content {
            SourceContent::Text(content) => Util::write_escaped_string(out, content),
            SourceContent::ReadLater(read) => Util::write_escaped_string(out, &read()),
            SourceContent::ReadLaterRaw(read) => match read() {
                RawSourceContent::Utf8(bytes) => {
                    let slice = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(&bytes);
                    let text = std::str::from_utf8(slice).expect("validated UTF-8");
                    if verify {
                        let mut actual = String::with_capacity(text.len() + 2);
                        Util::write_escaped_utf8_bytes(&mut actual, text).unwrap();
                        let mut expected = String::with_capacity(actual.len());
                        Util::write_escaped_string(&mut expected, &JsString::from(text)).unwrap();
                        assert_eq!(
                            actual, expected,
                            "CLOSURE_RS_PARALLEL_SOURCEMAP=verify: direct UTF-8 escape mismatch"
                        );
                        out.write_str(&actual)
                    } else {
                        Util::write_escaped_utf8_bytes(out, text)
                    }
                }
                RawSourceContent::Text(content) => Util::write_escaped_string(out, &content),
            },
        }
    }

    fn escape_source_content_to_string(content: &SourceContent, verify: bool) -> String {
        match content {
            SourceContent::Text(s) => {
                let mut escaped = String::with_capacity(s.length() + s.length() / 16 + 2);
                Util::write_escaped_string(&mut escaped, s).unwrap();
                escaped
            }
            SourceContent::ReadLater(read) => {
                let s = read();
                let mut escaped = String::with_capacity(s.length() + s.length() / 16 + 2);
                Util::write_escaped_string(&mut escaped, &s).unwrap();
                escaped
            }
            SourceContent::ReadLaterRaw(read) => match read() {
                RawSourceContent::Utf8(bytes) => {
                    let slice = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(&bytes);
                    let text = std::str::from_utf8(slice).expect("validated UTF-8");
                    let escaped = Util::escape_utf8_bytes_to_string(text);
                    if verify {
                        let mut expected = String::with_capacity(escaped.len());
                        Util::write_escaped_string(&mut expected, &JsString::from(text)).unwrap();
                        assert_eq!(
                            escaped, expected,
                            "CLOSURE_RS_PARALLEL_SOURCEMAP=verify: direct UTF-8 escape mismatch"
                        );
                    }
                    escaped
                }
                RawSourceContent::Text(s) => {
                    let mut escaped = String::with_capacity(s.length() + s.length() / 16 + 2);
                    Util::write_escaped_string(&mut escaped, &s).unwrap();
                    escaped
                }
            },
        }
    }

    /// Rust-only (performance divergence): reads and JSON-escapes `sourcesContent` entries using
    /// the shared persistent worker pool with a bounded ring window and byte cap so multi-megabyte
    /// source lists parallelize across cores without spawning fresh OS threads or buffering every
    /// escaped file in RAM at once. Long texts (both UTF-16 in memory and UTF-8 from
    /// `ReadLaterRaw` when a map has few entries) are split into 128 KiB parts and escaped in
    /// parallel.
    fn write_sources_content_entries(
        out: &mut JavaAppendable<'_>,
        names: &Arc<[JsString]>,
        entries: Arc<[Option<SourceContent>]>,
        threads: usize,
        shared_escaped: Option<Arc<SharedEscapedSources>>,
    ) -> fmt::Result {
        let non_empty = entries.iter().filter(|e| e.is_some()).count();
        if non_empty == 0 {
            return Ok(());
        }
        Self::append_field_start(out, "sourcesContent")?;
        out.write_char('[')?;
        let mode = parallel_sourcemap_mode();
        let verify = mode == ParallelSourcemapMode::Verify;

        const PART: usize = 1 << 17;
        enum EscapeEntry {
            Empty,
            Content(SourceContent),
            Utf8Whole(Vec<u8>),
        }
        enum EscapedPayload {
            Empty,
            Owned(String),
            Shared(Arc<String>),
        }
        impl EscapedPayload {
            fn byte_len(&self) -> usize {
                match self {
                    Self::Empty => 0,
                    Self::Owned(s) => s.len(),
                    Self::Shared(s) => s.len(),
                }
            }
            fn as_str(&self) -> &str {
                match self {
                    Self::Empty => "\"\"",
                    Self::Owned(s) => s.as_str(),
                    Self::Shared(s) => s.as_str(),
                }
            }
        }

        // When a map has few entries (< 4, e.g. single-file bundles / input maps like
        // `three-srcmap` or `d3-bundle-srcmap`), materialize `ReadLaterRaw` once so large UTF-8
        // sources (>= 256 KiB) can be split into parallel 128 KiB UTF-8 parts.
        let use_parallel_plan = mode != ParallelSourcemapMode::Off && threads >= 2;
        let mut materialized: Vec<EscapeEntry> = Vec::new();
        let mut pieces: Vec<(usize, Option<std::ops::Range<usize>>)> = Vec::new();
        if use_parallel_plan {
            let split_raw = entries.len() < 4 && shared_escaped.is_none();
            materialized.reserve(entries.len());
            pieces.reserve(entries.len());
            for (index, entry) in entries.iter().enumerate() {
                match entry {
                    None => {
                        materialized.push(EscapeEntry::Empty);
                        pieces.push((index, None));
                    }
                    Some(SourceContent::Text(text)) if text.length() >= 2 * PART => {
                        materialized.push(EscapeEntry::Content(SourceContent::Text(text.clone())));
                        let parts = (0..text.length()).step_by(PART);
                        pieces.extend(
                            parts.map(|from| (index, Some(from..(from + PART).min(text.length())))),
                        );
                    }
                    Some(SourceContent::ReadLaterRaw(read)) if split_raw => match read() {
                        RawSourceContent::Utf8(bytes) => {
                            let bom = usize::from(bytes.starts_with(&[0xEF, 0xBB, 0xBF]));
                            let text = std::str::from_utf8(&bytes[bom..]).expect("validated UTF-8");
                            let text_len = text.len();
                            if text_len >= 2 * PART {
                                let mut from = 0usize;
                                while from < text_len {
                                    let mut to = (from + PART).min(text_len);
                                    while to < text_len && !text.is_char_boundary(to) {
                                        to += 1;
                                    }
                                    pieces.push((index, Some(from..to)));
                                    from = to;
                                }
                            } else {
                                pieces.push((index, None));
                            }
                            materialized.push(EscapeEntry::Utf8Whole(bytes));
                        }
                        RawSourceContent::Text(text) => {
                            let len = text.length();
                            materialized.push(EscapeEntry::Content(SourceContent::Text(text)));
                            if len >= 2 * PART {
                                let parts = (0..len).step_by(PART);
                                pieces.extend(
                                    parts.map(|from| (index, Some(from..(from + PART).min(len)))),
                                );
                            } else {
                                pieces.push((index, None));
                            }
                        }
                    },
                    Some(content) => {
                        materialized.push(EscapeEntry::Content(content.clone()));
                        pieces.push((index, None));
                    }
                }
            }
        }

        if pieces.len() >= 4 && (non_empty >= 4 || pieces.len() > entries.len()) {
            // Non-blocking auto-respawning bounded ring-buffer pipeline on the persistent worker
            // pool: helpers claim consecutive items in a tight loop with zero per-item pool
            // allocations, and immediately return to the global pool (never blocking on a condvar)
            // if the sliding window or 8 MiB in-flight cap is temporarily full. Whenever the
            // writer frees space, it respawns only the missing helpers. Calling-thread self-claim
            // guarantees zero deadlock even under heavy cross-chunk concurrency.
            type EscapedResult = Result<EscapedPayload, Box<dyn std::any::Any + Send>>;
            const MAX_IN_FLIGHT_BYTES: usize = 8 * 1024 * 1024;
            struct PipelineState {
                next_to_claim: usize,
                next_to_write: usize,
                in_flight_bytes: usize,
                active_helpers: usize,
                aborted: bool,
                slots: Vec<Option<EscapedResult>>,
            }
            struct SharedPlan {
                names: Arc<[JsString]>,
                entries: Vec<EscapeEntry>,
                pieces: Vec<(usize, Option<std::ops::Range<usize>>)>,
                shared_escaped: Option<Arc<SharedEscapedSources>>,
                verify: bool,
                total: usize,
                window: usize,
                workers: usize,
                max_helpers: usize,
                state: Mutex<PipelineState>,
                cvar_ready: Condvar,
            }
            fn escape_piece(plan: &SharedPlan, idx: usize) -> EscapedPayload {
                let (entry_idx, part) = &plan.pieces[idx];
                match (&plan.entries[*entry_idx], part) {
                    (EscapeEntry::Empty, _) => EscapedPayload::Empty,
                    (EscapeEntry::Content(SourceContent::Text(text)), Some(part)) => {
                        EscapedPayload::Owned(Util::escape_part(text, part.clone()))
                    }
                    (EscapeEntry::Utf8Whole(bytes), part) => {
                        let slice = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
                        let text = std::str::from_utf8(slice).expect("validated UTF-8");
                        let escaped = match part {
                            Some(part) => Util::escape_utf8_part(text, part.clone()),
                            None => Util::escape_utf8_bytes_to_string(text),
                        };
                        if plan.verify && part.is_none() {
                            let mut expected = String::with_capacity(escaped.len());
                            Util::write_escaped_string(&mut expected, &JsString::from(text))
                                .unwrap();
                            assert_eq!(
                                escaped, expected,
                                "CLOSURE_RS_PARALLEL_SOURCEMAP=verify: direct UTF-8 escape mismatch"
                            );
                        }
                        EscapedPayload::Owned(escaped)
                    }
                    (EscapeEntry::Content(content), _) => {
                        if let Some(shared) = &plan.shared_escaped
                            && let Some(name) = plan.names.get(*entry_idx)
                            && let Some(cached) = shared.get_or_compute(name, || {
                                SourceMapGeneratorV3::escape_source_content_to_string(
                                    content,
                                    plan.verify,
                                )
                            })
                        {
                            return EscapedPayload::Shared(cached);
                        }
                        EscapedPayload::Owned(
                            SourceMapGeneratorV3::escape_source_content_to_string(
                                content,
                                plan.verify,
                            ),
                        )
                    }
                }
            }
            fn run_helper(plan: Arc<SharedPlan>) {
                struct ActiveGuard(Arc<SharedPlan>);
                impl Drop for ActiveGuard {
                    fn drop(&mut self) {
                        let mut guard = self.0.state.lock().unwrap();
                        guard.active_helpers -= 1;
                        if guard.active_helpers == 0 {
                            self.0.cvar_ready.notify_all();
                        }
                    }
                }
                let _guard = ActiveGuard(Arc::clone(&plan));
                loop {
                    let idx = {
                        let mut guard = plan.state.lock().unwrap();
                        if guard.aborted || guard.next_to_claim >= plan.total {
                            return;
                        }
                        let within_window = guard.next_to_claim < guard.next_to_write + plan.window;
                        let within_bytes = guard.in_flight_bytes < MAX_IN_FLIGHT_BYTES
                            || guard.next_to_claim <= guard.next_to_write + 1;
                        if !within_window || !within_bytes {
                            return;
                        }
                        let claimed = guard.next_to_claim;
                        guard.next_to_claim += 1;
                        claimed
                    };
                    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        escape_piece(&plan, idx)
                    }));
                    let added_bytes = res.as_ref().map_or(0, EscapedPayload::byte_len);
                    let mut guard = plan.state.lock().unwrap();
                    if guard.aborted {
                        return;
                    }
                    guard.in_flight_bytes = guard.in_flight_bytes.saturating_add(added_bytes);
                    guard.slots[idx % plan.window] = Some(res);
                    if idx == guard.next_to_write {
                        plan.cvar_ready.notify_one();
                    }
                }
            }
            fn spawn_missing_helpers(plan: &Arc<SharedPlan>, count: usize) {
                for i in 0..count {
                    let plan_ref = Arc::clone(plan);
                    if !spawn_detached_on_pool(plan.workers, move || run_helper(plan_ref)) {
                        let mut guard = plan.state.lock().unwrap();
                        guard.active_helpers -= count - i;
                        if guard.active_helpers == 0 {
                            plan.cvar_ready.notify_all();
                        }
                        break;
                    }
                }
            }
            fn claimable_helpers_needed(guard: &PipelineState, plan: &SharedPlan) -> usize {
                if guard.aborted || guard.next_to_claim >= plan.total {
                    return 0;
                }
                let window_end = (guard.next_to_write + plan.window).min(plan.total);
                let avail = window_end.saturating_sub(guard.next_to_claim);
                if avail == 0 {
                    return 0;
                }
                let allowed = if guard.in_flight_bytes < MAX_IN_FLIGHT_BYTES {
                    avail
                } else {
                    (guard.next_to_write + 2)
                        .min(plan.total)
                        .saturating_sub(guard.next_to_claim)
                };
                plan.max_helpers
                    .min(allowed)
                    .saturating_sub(guard.active_helpers)
            }

            let total = pieces.len();
            let workers = threads.min(total);
            let window = (workers * 2).min(total).max(1);
            let max_helpers = workers.saturating_sub(1).max(1).min(total);
            let plan = Arc::new(SharedPlan {
                names: Arc::clone(names),
                entries: materialized,
                pieces,
                shared_escaped,
                verify,
                total,
                window,
                workers,
                max_helpers,
                state: Mutex::new(PipelineState {
                    next_to_claim: 0,
                    next_to_write: 0,
                    in_flight_bytes: 0,
                    active_helpers: max_helpers,
                    aborted: false,
                    slots: (0..window).map(|_| None).collect(),
                }),
                cvar_ready: Condvar::new(),
            });
            spawn_missing_helpers(&plan, max_helpers);

            let mut write_res: Result<(), Result<fmt::Error, Box<dyn std::any::Any + Send>>> =
                Ok(());
            for write_idx in 0..total {
                let (res, to_spawn) = {
                    let mut guard = plan.state.lock().unwrap();
                    loop {
                        if let Some(res) = guard.slots[write_idx % plan.window].take() {
                            let freed = res.as_ref().map_or(0, EscapedPayload::byte_len);
                            guard.in_flight_bytes = guard.in_flight_bytes.saturating_sub(freed);
                            guard.next_to_write = write_idx + 1;
                            let need = claimable_helpers_needed(&guard, &plan);
                            guard.active_helpers += need;
                            break (res, need);
                        }
                        if guard.next_to_claim == write_idx {
                            guard.next_to_claim = write_idx + 1;
                            drop(guard);
                            let res =
                                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                    escape_piece(&plan, write_idx)
                                }));
                            let mut guard = plan.state.lock().unwrap();
                            guard.next_to_write = write_idx + 1;
                            let need = claimable_helpers_needed(&guard, &plan);
                            guard.active_helpers += need;
                            break (res, need);
                        }
                        guard = plan.cvar_ready.wait(guard).unwrap();
                    }
                };
                if to_spawn > 0 {
                    spawn_missing_helpers(&plan, to_spawn);
                }
                let step = (|| -> Result<(), Result<fmt::Error, Box<dyn std::any::Any + Send>>> {
                    let (entry, part) = &plan.pieces[write_idx];
                    if *entry != 0 && part.as_ref().is_none_or(|part| part.start == 0) {
                        out.write_char(',').map_err(Ok)?;
                    }
                    match res {
                        Ok(payload) => out.write_str(payload.as_str()).map_err(Ok),
                        Err(panic) => Err(Err(panic)),
                    }
                })();
                if let Err(err) = step {
                    let mut guard = plan.state.lock().unwrap();
                    guard.aborted = true;
                    write_res = Err(err);
                    break;
                }
            }
            {
                let mut guard = plan.state.lock().unwrap();
                guard.aborted = true;
                while guard.active_helpers > 0 {
                    guard = plan.cvar_ready.wait(guard).unwrap();
                }
            }
            match write_res {
                Ok(()) => {}
                Err(Ok(fmt_err)) => return Err(fmt_err),
                Err(Err(panic)) => std::panic::resume_unwind(panic),
            }
        } else {
            for (i, content) in entries.iter().enumerate() {
                if i != 0 {
                    out.write_char(',')?;
                }
                if let Some(content) = content {
                    if let Some(shared) = &shared_escaped
                        && let Some(name) = names.get(i)
                        && let Some(cached) = shared.get_or_compute(name, || {
                            Self::escape_source_content_to_string(content, verify)
                        })
                    {
                        out.write_str(&cached)?;
                        continue;
                    }
                    Self::write_source_content_direct(out, content, verify)?;
                } else {
                    out.write_str("\"\"")?;
                }
            }
        }
        out.write_char(']')?;
        Self::append_field_end(out);
        Ok(())
    }
    // port: SourceMapGeneratorV3#addSymbolNameMap
    fn add_symbol_name_map(&self, out: &mut JavaAppendable<'_>) -> fmt::Result {
        Self::add_name_map(out, &self.original_name_map)
    }
    // port: SourceMapGeneratorV3#addNameMap
    fn add_name_map(out: &mut JavaAppendable<'_>, map: &MappingNames) -> fmt::Result {
        Util::write_escaped_string_list(out, map.emitted_names(), false)
    }
    // port: SourceMapGeneratorV3#escapeString
    fn append_escaped_field(
        out: &mut JavaAppendable<'_>,
        name: impl Into<JsString>,
        value: &JsString,
    ) -> fmt::Result {
        Self::append_field_start(out, name)?;
        Util::write_escaped_string(out, value)
    }
    // port: SourceMapGeneratorV3#appendFirstField
    fn append_first_field(
        out: &mut JavaAppendable<'_>,
        name: impl Into<JsString>,
        value: impl Into<JsString>,
    ) -> fmt::Result {
        Self::append_field_start_with_first(out, name, true)?;
        out.append(&value.into())
    }
    // port: SourceMapGeneratorV3#appendField
    fn append_field(
        out: &mut JavaAppendable<'_>,
        name: impl Into<JsString>,
        value: impl Into<JsString>,
    ) -> fmt::Result {
        Self::append_field_start_with_first(out, name, false)?;
        out.append(&value.into())
    }
    // port: SourceMapGeneratorV3#appendFieldStart(Appendable,String)
    fn append_field_start(out: &mut JavaAppendable<'_>, name: impl Into<JsString>) -> fmt::Result {
        Self::append_field_start_with_first(out, name, false)
    }
    // port: SourceMapGeneratorV3#appendFieldStart(Appendable,String,boolean)
    fn append_field_start_with_first(
        out: &mut JavaAppendable<'_>,
        name: impl Into<JsString>,
        first: bool,
    ) -> fmt::Result {
        if !first {
            out.write_str(",\n")?;
        }
        out.write_char('"')?;
        out.append(&name.into())?;
        out.write_char('"')?;
        out.write_char(':')
    }
    // port: SourceMapGeneratorV3#appendFieldEnd
    fn append_field_end(_out: &mut JavaAppendable<'_>) {}
    // port: SourceMapGeneratorV3#prepMappings
    fn prep_mappings(&mut self) -> Result<i32, fmt::Error> {
        // Only the greatest end line of the mappings ever visited is observable. Java preserves
        // their used flags across appends; keep that maximum until reset.
        // Rust-only (performance divergence): when every added mapping has non-negative
        // coordinates and a strictly non-empty span (`start < end`), the global maximum end
        // position is always reached by a visited mapped segment, so `max_used_end_line` equals
        // `max_added_end_line` in O(1) without a redundant full `MappingTraversal`.
        let mode = parallel_sourcemap_mode();
        if mode != ParallelSourcemapMode::Off
            && self.all_mappings_non_empty_non_neg
            && self.prefix_position.get_line() >= 0
            && self.prefix_position.get_column() >= 0
            && self.prefix_position.get_line() <= 1_000_000_000
            && self.prefix_position.get_column() <= 1_000_000_000
        {
            let fast = self.max_used_end_line.max(self.max_added_end_line);
            if mode == ParallelSourcemapMode::Verify {
                let mut check = self.max_used_end_line;
                MappingTraversal::new(&self.mappings, self.prefix_position)
                    .traverse(&mut UsedMappingCheck(&mut check))?;
                assert_eq!(
                    fast, check,
                    "CLOSURE_RS_PARALLEL_SOURCEMAP=verify: fast prep_mappings mismatch"
                );
            }
            self.max_used_end_line = fast;
        } else {
            MappingTraversal::new(&self.mappings, self.prefix_position)
                .traverse(&mut UsedMappingCheck(&mut self.max_used_end_line))?;
        }
        Ok(self
            .max_used_end_line
            .wrapping_add(self.prefix_position.get_line()))
    }
    // port: SourceMapGeneratorV3#appendIndexMapTo
    pub fn append_index_map_to(
        &self,
        out: &mut dyn Write,
        name: impl Into<JsString>,
        sections: &[SourceMapSection],
    ) -> Result<JsString, fmt::Error> {
        let name = name.into();
        let mut units = Vec::new();
        let mut appendable = JavaAppendable::new(out, Some(&mut units));
        let out = &mut appendable;
        out.write_str("{\n")?;
        Self::append_first_field(out, "version", "3")?;
        Self::append_escaped_field(out, "file", &name)?;
        Self::append_field_start(out, "sections")?;
        out.write_str("[\n")?;
        let mut first = true;
        for section in sections {
            if first {
                first = false;
            } else {
                out.write_str(",\n")?;
            }
            out.write_str("{\n")?;
            Self::append_field_start_with_first(out, "offset", true)?;
            Self::append_offset_value(out, section.line, section.column)?;
            if section.get_section_type() == SectionType::URL {
                Self::append_escaped_field(out, "url", section.get_section_value())?;
            } else if section.get_section_type() == SectionType::MAP {
                Self::append_field(out, "map", section.get_section_value())?;
            }
            // SectionType is exhaustive in Rust; Java's IOException fallback is unreachable.
            out.write_str("\n}")?;
        }
        out.write_str("\n]")?;
        Self::append_field_end(out);
        out.write_str("\n}\n")?;
        Ok(JsString::from_units(units))
    }
    // port: SourceMapGeneratorV3#appendOffsetValue
    fn append_offset_value(out: &mut JavaAppendable<'_>, line: i32, column: i32) -> fmt::Result {
        out.write_str("{\n")?;
        Self::append_first_field(out, "line", line.to_string())?;
        Self::append_field(out, "column", column.to_string())?;
        out.write_str("\n}")
    }
}
struct ConsumerEntryVisitor<'a>(&'a mut SourceMapGeneratorV3);
impl crate::source_map_consumer_v3::EntryVisitor for ConsumerEntryVisitor<'_> {
    // port: SourceMapGeneratorV3.ConsumerEntryVisitor#visit
    fn visit(
        &mut self,
        source_name: Option<&JsString>,
        symbol_name: Option<&JsString>,
        source_start_position: FilePosition,
        start_position: FilePosition,
        end_position: FilePosition,
    ) {
        self.0.add_mapping_ref(
            source_name,
            symbol_name,
            source_start_position,
            start_position,
            end_position,
        );
    }
}

// Rust-only (performance divergence): the per-mapping record holds compact file/name keys.
// An interned key gets its source-map index only when the traversal actually writes it. A
// covered mapping can therefore arrive first and emit its name later, or never emit it at all.
#[derive(Clone, Default)]
struct MappingNames {
    /// Rust-only (performance divergence): compact `u32 -> u32` lookup table keyed by
    /// `JsString::interned_pool_id()` for globally interned strings (99%+ of identifiers and
    /// source names). `interned` is populated lazily on the first non-interned (`Shared`)
    /// `JsString` and kept in sync thereafter so equal strings with different storage always map
    /// to the same index.
    interned_by_id: LookupMap<u32, u32>,
    interned: LookupMap<JsString, u32>,
    names: Vec<JsString>,
    emitted_ids: Vec<i32>,
    emitted: Vec<i32>,
}
impl MappingNames {
    fn with_capacity(cap: usize) -> Self {
        let mut out = Self::default();
        if cap > 0 {
            out.interned_by_id.reserve(cap);
            out.names.reserve(cap);
            out.emitted_ids.reserve(cap);
        }
        out
    }

    fn clear(&mut self) {
        self.interned_by_id.clear();
        self.interned.clear();
        self.names.clear();
        self.emitted_ids.clear();
        self.emitted.clear();
    }

    #[inline]
    fn intern_ref(&mut self, name: &JsString) -> i32 {
        if let Some(pool_id) = name.interned_pool_id() {
            if let Some(&idx) = self.interned_by_id.get(&pool_id) {
                return idx as i32;
            }
            return self.intern_pool_miss(pool_id, name);
        }
        self.intern_shared_slow(name)
    }

    /// Rust-only (performance divergence): intern directly from a 24-bit `RhinoStringPool` ID,
    /// touching `INTERNED_CHUNKS` only on a first-seen miss.
    #[inline]
    fn intern_pool_id(&mut self, pool_id: u32) -> i32 {
        if let Some(&idx) = self.interned_by_id.get(&pool_id) {
            return idx as i32;
        }
        self.intern_pool_id_miss(pool_id)
    }

    #[inline(never)]
    fn intern_pool_id_miss(&mut self, pool_id: u32) -> i32 {
        let name = JsString::from_interned_id_ref(pool_id);
        self.intern_pool_miss(pool_id, name)
    }

    #[inline(never)]
    fn intern_pool_miss(&mut self, pool_id: u32, name: &JsString) -> i32 {
        if !self.interned.is_empty()
            && let Some(&idx) = self.interned.get(name)
        {
            self.interned_by_id.insert(pool_id, idx);
            return idx as i32;
        }
        let index = i32::try_from(self.names.len()).expect("too many source map names");
        let cloned = name.clone();
        self.interned_by_id.insert(pool_id, index as u32);
        if !self.interned.is_empty() {
            self.interned.insert(cloned.clone(), index as u32);
        }
        self.names.push(cloned);
        self.emitted_ids.push(UNMAPPED);
        index
    }

    #[cold]
    fn intern_shared_slow(&mut self, name: &JsString) -> i32 {
        if self.interned.len() < self.names.len() {
            self.interned
                .reserve(self.names.len() - self.interned.len());
            for (i, existing) in self.names.iter().enumerate() {
                self.interned.insert(existing.clone(), i as u32);
            }
        }
        if let Some(&idx) = self.interned.get(name) {
            return idx as i32;
        }
        let index = i32::try_from(self.names.len()).expect("too many source map names");
        let cloned = name.clone();
        self.interned.insert(cloned.clone(), index as u32);
        self.names.push(cloned);
        self.emitted_ids.push(UNMAPPED);
        index
    }

    #[inline]
    fn name(&self, index: i32) -> &JsString {
        &self.names[index as usize]
    }

    #[inline]
    fn assign_emitted_id(&mut self, index: i32) -> i32 {
        let id = &mut self.emitted_ids[index as usize];
        if *id == UNMAPPED {
            *id = self.emitted.len() as i32;
            self.emitted.push(index);
        }
        *id
    }

    // port: SourceMapGeneratorV3#getSourceId
    // port: SourceMapGeneratorV3#getNameId
    #[inline]
    fn emitted_id(
        &mut self,
        index: i32,
        output: &mut MappingBuffer<'_, '_>,
    ) -> Result<i32, fmt::Error> {
        let id = &mut self.emitted_ids[index as usize];
        if *id == UNMAPPED {
            // With a fallible Appendable, earlier segment bytes must reach the writer before it
            // can observe a new name on a subsequent append.
            output.flush()?;
            *id = self.emitted.len() as i32;
            self.emitted.push(index);
        }
        Ok(*id)
    }

    fn emitted_names(&self) -> impl Iterator<Item = &JsString> {
        self.emitted.iter().map(|&index| self.name(index))
    }

    fn take_emitted_names(&self) -> Vec<JsString> {
        self.emitted
            .iter()
            .map(|&index| self.name(index).clone())
            .collect()
    }
}

#[derive(Clone, Copy)]
struct Mapping {
    source_file: i32,
    original_name: i32,
    original_position: FilePosition,
    start_position: FilePosition,
    end_position: FilePosition,
}

/// Java's `MappingVisitor`; `'m` is the lifetime of the visited mappings, so that a visitor can
/// keep one (Java keeps the object).
trait MappingVisitor<'m> {
    // port: SourceMapGeneratorV3.MappingVisitor#visit
    fn visit(
        &mut self,
        m: Option<&'m Mapping>,
        line: i32,
        col: i32,
        end_line: i32,
        end_col: i32,
    ) -> fmt::Result;
}
struct UsedMappingCheck<'a>(&'a mut i32);
impl<'m> MappingVisitor<'m> for UsedMappingCheck<'_> {
    // port: SourceMapGeneratorV3.UsedMappingCheck#visit
    fn visit(
        &mut self,
        m: Option<&'m Mapping>,
        _line: i32,
        _col: i32,
        _end_line: i32,
        _end_col: i32,
    ) -> fmt::Result {
        if let Some(m) = m {
            *self.0 = (*self.0).max(m.end_position.get_line());
        }
        Ok(())
    }
}
struct MappingTraversal<'a> {
    mappings: &'a [Mapping],
    prefix_position: FilePosition,
    line: i32,
    col: i32,
}
impl<'a> MappingTraversal<'a> {
    // port: SourceMapGeneratorV3.MappingTraversal#MappingTraversal
    fn new(mappings: &'a [Mapping], prefix_position: FilePosition) -> Self {
        Self {
            mappings,
            prefix_position,
            line: 0,
            col: 0,
        }
    }
    // Preserve the Java statement order.
    #[allow(clippy::manual_while_let_some)]
    // port: SourceMapGeneratorV3.MappingTraversal#traverse
    fn traverse(mut self, v: &mut impl MappingVisitor<'a>) -> fmt::Result {
        let mut stack: Vec<&'a Mapping> = Vec::new();
        for m in self.mappings {
            while stack
                .last()
                .is_some_and(|previous| !Self::is_overlapped(previous, m))
            {
                let previous = stack.pop().unwrap();
                self.maybe_visit(v, previous)?;
            }
            let parent = stack.last().copied();
            self.maybe_visit_parent(v, parent, m)?;
            stack.push(m);
        }
        while !stack.is_empty() {
            let m = stack.pop().unwrap();
            self.maybe_visit(v, m)?;
        }
        Ok(())
    }
    // port: SourceMapGeneratorV3.MappingTraversal#getAdjustedLine
    fn get_adjusted_line(&self, p: FilePosition) -> i32 {
        p.get_line().wrapping_add(self.prefix_position.get_line())
    }
    // port: SourceMapGeneratorV3.MappingTraversal#getAdjustedCol
    fn get_adjusted_col(&self, p: FilePosition) -> i32 {
        let raw_line = p.get_line();
        let raw_col = p.get_column();
        if raw_line != 0 {
            raw_col
        } else {
            raw_col.wrapping_add(self.prefix_position.get_column())
        }
    }
    // port: SourceMapGeneratorV3.MappingTraversal#isOverlapped
    fn is_overlapped(m1: &Mapping, m2: &Mapping) -> bool {
        let l1 = m1.end_position.get_line();
        let l2 = m2.start_position.get_line();
        let c1 = m1.end_position.get_column();
        let c2 = m2.start_position.get_column();
        (l1 == l2 && c1 >= c2) || l1 > l2
    }
    // port: SourceMapGeneratorV3.MappingTraversal#maybeVisit
    fn maybe_visit(&mut self, v: &mut impl MappingVisitor<'a>, m: &'a Mapping) -> fmt::Result {
        let next_line = self.get_adjusted_line(m.end_position);
        let next_col = self.get_adjusted_col(m.end_position);
        if self.line < next_line || (self.line == next_line && self.col < next_col) {
            self.visit(v, Some(m), next_line, next_col)?;
        }
        Ok(())
    }
    // port: SourceMapGeneratorV3.MappingTraversal#maybeVisitParent
    fn maybe_visit_parent(
        &mut self,
        v: &mut impl MappingVisitor<'a>,
        parent: Option<&'a Mapping>,
        m: &'a Mapping,
    ) -> fmt::Result {
        let next_line = self.get_adjusted_line(m.start_position);
        let next_col = self.get_adjusted_col(m.start_position);
        assert!(
            self.line < next_line || self.col <= next_col,
            "java.lang.IllegalStateException"
        );
        if self.line < next_line || (self.line == next_line && self.col < next_col) {
            self.visit(v, parent, next_line, next_col)?;
        }
        Ok(())
    }
    // port: SourceMapGeneratorV3.MappingTraversal#visit
    fn visit(
        &mut self,
        v: &mut impl MappingVisitor<'a>,
        m: Option<&'a Mapping>,
        next_line: i32,
        next_col: i32,
    ) -> fmt::Result {
        assert!(self.line <= next_line, "java.lang.IllegalStateException");
        assert!(
            self.line < next_line || self.col < next_col,
            "java.lang.IllegalStateException"
        );
        if self.line == next_line && self.col == next_col {
            panic!("java.lang.IllegalStateException");
        }
        v.visit(m, self.line, self.col, next_line, next_col)?;
        self.line = next_line;
        self.col = next_col;
        Ok(())
    }
}
// Rust-only (performance divergence): collect ASCII mapping bytes in bounded runs. The
// underlying Appendable receives whole segments in one write.
struct MappingBuffer<'a, 'out> {
    dest: &'a mut JavaAppendable<'out>,
    bytes: Vec<u8>,
}
impl MappingBuffer<'_, '_> {
    fn flush(&mut self) -> fmt::Result {
        if !self.bytes.is_empty() {
            let s = std::str::from_utf8(&self.bytes).expect("mapping buffer is ASCII");
            self.dest.write_str(s)?;
            self.bytes.clear();
        }
        Ok(())
    }

    #[inline]
    fn flush_if_full(&mut self) -> fmt::Result {
        if self.bytes.len() >= 65_536 {
            self.flush()?;
        }
        Ok(())
    }
}
struct LineMapper<'a, 'out, 'm> {
    out: MappingBuffer<'a, 'out>,
    max_line: i32,
    /// The outer generator's `mergeIdenticalSegments`.
    merge_identical_segments: bool,
    /// The outer generator's `generatedCodeForSeparatorPruning`.
    generated_code_for_separator_pruning: Option<&'a JsString>,
    previous_line: i32,
    previous_column: i32,
    previous_source_file_id: i32,
    previous_source_line: i32,
    previous_source_column: i32,
    previous_name_id: i32,
    /// The mapping of the last entry written, or null if that entry was unmapped. Only meaningful
    /// when the entry being visited is on previousLine.
    previous_mapping: Option<&'m Mapping>,
    tracked_code_line: i32,
    code_line_start: i32,
    code_line_end: i32,
    source_file_map: &'a mut MappingNames,
    original_name_map: &'a mut MappingNames,
}
impl<'m> MappingVisitor<'m> for LineMapper<'_, '_, 'm> {
    /// As each segment is visited write out the appropriate line mapping.
    // port: SourceMapGeneratorV3.LineMapper#visit
    fn visit(
        &mut self,
        m: Option<&'m Mapping>,
        line: i32,
        col: i32,
        next_line: i32,
        next_col: i32,
    ) -> fmt::Result {
        if self.previous_line != line {
            self.previous_column = 0;
        }
        if line != next_line || col != next_col {
            if line < self.max_line {
                // When merging, skip a segment that the previous entry on this line already covers
                // with the same original position and name. VLQ deltas stay relative to the last
                // written entry.
                let merge = self.merge_identical_segments
                    && self.previous_line == line
                    && Self::has_same_origin(m, self.previous_mapping);
                let prune = !merge
                    && self.generated_code_for_separator_pruning.is_some()
                    && next_line == line
                    && self.is_separator_only_span(m, line, col, next_col);
                if !merge && !prune {
                    if self.previous_line == line {
                        // not the first entry for the line
                        self.out.bytes.push(b',');
                    }
                    self.write_entry(m, col)?;
                    self.previous_line = line;
                    self.previous_column = col;
                    self.previous_mapping = m;
                }
            } else {
                assert!(m.is_none(), "java.lang.IllegalStateException");
            }
        }
        let mut i = line;
        while i <= next_line && i < self.max_line {
            if i == next_line {
                break;
            }
            self.close_line(false)?;
            self.open_line(false)?;
            i += 1;
        }
        Ok(())
    }
}
impl<'m> LineMapper<'_, '_, 'm> {
    // Borrowed outer generator fields are passed explicitly to preserve Rust's aliasing rules.
    // port: SourceMapGeneratorV3.LineMapper#LineMapper
    fn new<'a, 'out>(
        out: &'a mut JavaAppendable<'out>,
        max_line: i32,
        merge_identical_segments: bool,
        generated_code_for_separator_pruning: Option<&'a JsString>,
        source_file_map: &'a mut MappingNames,
        original_name_map: &'a mut MappingNames,
    ) -> LineMapper<'a, 'out, 'm> {
        LineMapper {
            out: MappingBuffer {
                dest: out,
                bytes: Vec::with_capacity(65_536),
            },
            max_line,
            merge_identical_segments,
            generated_code_for_separator_pruning,
            previous_line: -1,
            previous_column: 0,
            previous_source_file_id: 0,
            previous_source_line: 0,
            previous_source_column: 0,
            previous_name_id: 0,
            previous_mapping: None,
            tracked_code_line: -1,
            code_line_start: 0,
            code_line_end: 0,
            source_file_map,
            original_name_map,
        }
    }
    // port: SourceMapGeneratorV3.LineMapper#isSeparatorOnlySpan
    fn is_separator_only_span(
        &mut self,
        m: Option<&Mapping>,
        line: i32,
        col: i32,
        end_col: i32,
    ) -> bool {
        let (Some(_), Some(code)) = (m, self.generated_code_for_separator_pruning) else {
            return false;
        };
        let code_length = code.length() as i32;
        if self.tracked_code_line < 0 {
            self.tracked_code_line = 0;
            self.code_line_start = 0;
            self.code_line_end = Self::index_of_newline(code, 0);
        }
        while self.tracked_code_line < line && self.code_line_start >= 0 {
            self.tracked_code_line += 1;
            if self.code_line_end >= code_length {
                self.code_line_start = -1;
            } else {
                self.code_line_start = self.code_line_end + 1;
                self.code_line_end = Self::index_of_newline(code, self.code_line_start);
            }
        }
        if self.code_line_start < 0 {
            return false;
        }
        if col < 0 || col >= end_col || end_col > self.code_line_end - self.code_line_start {
            return false;
        }
        let start = self.code_line_start + col;
        let end = self.code_line_start + end_col;
        for i in start..end {
            if !Self::is_separator_char(code.char_at(i as usize)) {
                return false;
            }
        }
        true
    }
    // port: SourceMapGeneratorV3.LineMapper#indexOfNewline
    fn index_of_newline(s: &JsString, from: i32) -> i32 {
        let length = s.length() as i32;
        for i in from..length {
            if s.char_at(i as usize) == u16::from(b'\n') {
                return i;
            }
        }
        length
    }
    /// Returns whether `c` is a separator that never starts a token and is not a closing `}` or
    /// `]` (where JS engines record implicit function returns and array stores).
    // port: SourceMapGeneratorV3.LineMapper#isSeparatorChar
    fn is_separator_char(c: u16) -> bool {
        c == u16::from(b',')
            || c == u16::from(b')')
            || c == u16::from(b';')
            || c == u16::from(b':')
            || c == u16::from(b' ')
            || c == u16::from(b'\t')
            || c == u16::from(b'\r')
    }
    /// Returns whether both mappings are non-null and have the same source file, original
    /// position, and original name, i.e. would be written as the same source map segment apart
    /// from the generated column.
    // port: SourceMapGeneratorV3.LineMapper#hasSameOrigin
    fn has_same_origin(m: Option<&Mapping>, previous: Option<&Mapping>) -> bool {
        let (Some(m), Some(previous)) = (m, previous) else {
            return false;
        };
        m.source_file == previous.source_file
            && m.original_position.get_line() == previous.original_position.get_line()
            && m.original_position.get_column() == previous.original_position.get_column()
            && m.original_name == previous.original_name
    }
    // port: SourceMapGeneratorV3.LineMapper#writeEntry
    fn write_entry(&mut self, m: Option<&'m Mapping>, column: i32) -> fmt::Result {
        Base64VLQ::encode_to_bytes(
            &mut self.out.bytes,
            column.wrapping_sub(self.previous_column),
        );
        self.previous_column = column;
        if let Some(m) = m {
            let source_id = self
                .source_file_map
                .emitted_id(m.source_file, &mut self.out)?;
            Base64VLQ::encode_to_bytes(
                &mut self.out.bytes,
                source_id.wrapping_sub(self.previous_source_file_id),
            );
            self.previous_source_file_id = source_id;
            let srcline = m.original_position.get_line();
            let src_column = m.original_position.get_column();
            Base64VLQ::encode_to_bytes(
                &mut self.out.bytes,
                srcline.wrapping_sub(self.previous_source_line),
            );
            self.previous_source_line = srcline;
            Base64VLQ::encode_to_bytes(
                &mut self.out.bytes,
                src_column.wrapping_sub(self.previous_source_column),
            );
            self.previous_source_column = src_column;
            if m.original_name != UNMAPPED {
                let name_id = self
                    .original_name_map
                    .emitted_id(m.original_name, &mut self.out)?;
                Base64VLQ::encode_to_bytes(
                    &mut self.out.bytes,
                    name_id.wrapping_sub(self.previous_name_id),
                );
                self.previous_name_id = name_id;
            }
        }
        self.out.flush_if_full()
    }
    // port: SourceMapGeneratorV3.LineMapper#appendLineMappings
    fn append_line_mappings(&mut self, traversal: MappingTraversal<'m>) -> fmt::Result {
        self.open_line(true)?;
        traversal.traverse(self)?;
        self.close_line(true)
    }
    // port: SourceMapGeneratorV3.LineMapper#openLine
    fn open_line(&mut self, first_entry: bool) -> fmt::Result {
        if first_entry {
            self.out.bytes.push(b'"');
        }
        Ok(())
    }
    // port: SourceMapGeneratorV3.LineMapper#closeLine
    fn close_line(&mut self, final_entry: bool) -> fmt::Result {
        self.out.bytes.push(b';');
        if final_entry {
            self.out.bytes.push(b'"');
            self.out.flush()
        } else {
            self.out.flush_if_full()
        }
    }
}

impl SourceMapGenerator for SourceMapGeneratorV3 {
    // Rust trait dispatch to the single Java method body.
    fn append_to(
        &mut self,
        out: &mut dyn Write,
        name: Option<JsString>,
    ) -> Result<JsString, fmt::Error> {
        self.append_to(out, name)
    }
    fn write_to(&mut self, out: &mut dyn Write, name: Option<JsString>) -> fmt::Result {
        self.write_map(&mut JavaAppendable::new(out, None), name)
    }
    // Rust trait dispatch to the single Java method body.
    fn append_index_map_to(
        &self,
        out: &mut dyn Write,
        name: JsString,
        sections: &[SourceMapSection],
    ) -> Result<JsString, fmt::Error> {
        self.append_index_map_to(out, name, sections)
    }
    // Rust trait dispatch to the single Java method body.
    fn reset(&mut self) {
        self.reset()
    }
    // Rust trait dispatch to the single Java method body.
    fn validate(&mut self, validate: bool) {
        self.validate(validate)
    }
    // Rust trait dispatch to the single Java method body.
    fn set_merge_identical_segments(&mut self, merge_identical_segments: bool) {
        self.set_merge_identical_segments(merge_identical_segments)
    }
    // Rust trait dispatch to the single Java method body.
    fn set_generated_code_for_separator_pruning(&mut self, generated_code: Option<JsString>) {
        self.set_generated_code_for_separator_pruning(generated_code)
    }
    // Rust trait dispatch to the single Java method body.
    fn set_wrapper_prefix(&mut self, prefix: JsString) {
        self.set_wrapper_prefix(prefix)
    }
    // Rust trait dispatch to the single Java method body.
    fn set_starting_position(&mut self, line: i32, column: i32) {
        self.set_starting_position(line, column)
    }
    // Rust trait dispatch to the single Java method body.
    fn add_sources_content(&mut self, source: JsString, content: Option<JsString>) {
        self.add_sources_content(source, content)
    }
    fn add_sources_content_read_later(&mut self, source: JsString, read: SourceContentReader) {
        self.add_sources_content_read_later(source, read)
    }
    // Rust trait dispatch to the single Java method body.
    fn add_mapping(
        &mut self,
        source: Option<JsString>,
        symbol: Option<JsString>,
        original: FilePosition,
        start: FilePosition,
        end: FilePosition,
    ) {
        self.add_mapping(source, symbol, original, start, end)
    }
    fn try_clone(&self) -> Option<Box<dyn SourceMapGenerator + Send>> {
        Some(Box::new(self.clone()))
    }
    fn reserve_mappings(&mut self, additional: usize) {
        self.mappings.reserve_exact(additional);
    }
}

// Util.escapeString produces ASCII, but raw section maps, extension keys and
// JsonElement.toString can contain lone surrogates. This single internal buffer
// preserves those code units; fmt::Write receives their scalar display. Returning
// the completed JsString also lets lossless callers retain the Java output.
struct JavaAppendable<'a> {
    out: &'a mut dyn Write,
    units: Option<&'a mut Vec<u16>>,
}
impl<'a> JavaAppendable<'a> {
    fn new(out: &'a mut dyn Write, units: Option<&'a mut Vec<u16>>) -> Self {
        Self { out, units }
    }
    fn append(&mut self, s: &JsString) -> fmt::Result {
        if let Some(units) = self.units.as_mut() {
            units.extend_from_slice(s.as_units());
        }
        write!(self.out, "{s}")
    }
}
impl Write for JavaAppendable<'_> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        // Rust-only: the code units are appended directly, not through a JS string
        // (performance divergence).
        if let Some(units) = self.units.as_mut() {
            units.extend(s.encode_utf16());
        }
        self.out.write_str(s)
    }
    fn write_char(&mut self, c: char) -> fmt::Result {
        if let Some(units) = self.units.as_mut() {
            let mut buf = [0u16; 2];
            units.extend_from_slice(c.encode_utf16(&mut buf));
        }
        self.out.write_char(c)
    }
}

/// Rust-only (performance divergence): one emitted V3 mapping segment after `MappingTraversal`
/// and `merge_identical_segments`, ready for parallel Base64-VLQ encoding.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct EmittedSeg {
    line: i32,
    col: i32,
    /// Local emitted source ID, or `UNMAPPED` (-1) for an unmapped segment.
    source_file: i32,
    orig_line: i32,
    orig_col: i32,
    /// Local emitted name ID, or `UNMAPPED` (-1) when unnamed.
    original_name: i32,
}

/// Rust-only (performance divergence): compact delta-encoded varint byte stream of `EmittedSeg`s
/// (~4–5 bytes/segment vs 24 bytes/segment), cutting multi-million-mapping peak RSS by ~5x.
#[derive(Default)]
struct CompactSegments {
    bytes: Vec<u8>,
    len: usize,
    first: Option<EmittedSeg>,
    last: Option<EmittedSeg>,
    enc_line: i32,
    enc_col: i32,
    enc_src: i32,
    enc_orig_line: i32,
    enc_orig_col: i32,
    enc_name: i32,
}

impl CompactSegments {
    const TAG_MAPPED: u8 = 1 << 0;
    const TAG_LINE_CHANGED: u8 = 1 << 1;
    const TAG_SRC_CHANGED: u8 = 1 << 2;
    const TAG_ORIG_LINE_CHANGED: u8 = 1 << 3;
    const TAG_HAS_NAME: u8 = 1 << 4;

    fn with_estimated_segments(estimated: usize) -> Self {
        Self {
            // Typical emitted segment after merging takes ~4 bytes; avoid over-reserving on raw
            // pre-merge mapping counts.
            bytes: Vec::with_capacity(estimated.saturating_mul(3)),
            ..Self::default()
        }
    }

    #[inline(always)]
    fn zigzag32(v: i32) -> u32 {
        ((v << 1) ^ (v >> 31)) as u32
    }

    #[inline(always)]
    fn unzigzag32(v: u32) -> i32 {
        ((v >> 1) as i32) ^ -((v & 1) as i32)
    }

    #[inline(always)]
    fn push_varint(buf: &mut Vec<u8>, mut v: u32) {
        if v < 0x80 {
            buf.push(v as u8);
            return;
        }
        while v >= 0x80 {
            buf.push((v as u8) | 0x80);
            v >>= 7;
        }
        buf.push(v as u8);
    }

    #[inline(always)]
    fn read_varint(bytes: &[u8], pos: &mut usize) -> u32 {
        let b0 = bytes[*pos];
        *pos += 1;
        if b0 < 0x80 {
            return u32::from(b0);
        }
        let mut value = u32::from(b0 & 0x7f);
        let mut shift = 7u32;
        loop {
            let b = bytes[*pos];
            *pos += 1;
            value |= u32::from(b & 0x7f) << shift;
            if b < 0x80 {
                return value;
            }
            shift += 7;
        }
    }

    #[inline]
    fn push(&mut self, seg: EmittedSeg) {
        if self.first.is_none() {
            self.first = Some(seg);
        }
        self.last = Some(seg);
        self.len += 1;

        let is_mapped = seg.source_file != UNMAPPED;
        let line_changed = seg.line != self.enc_line;
        let src_changed = is_mapped && seg.source_file != self.enc_src;
        let orig_line_changed = is_mapped && seg.orig_line != self.enc_orig_line;
        let has_name = is_mapped && seg.original_name != UNMAPPED;

        let mut tag = 0u8;
        if is_mapped {
            tag |= Self::TAG_MAPPED;
        }
        if line_changed {
            tag |= Self::TAG_LINE_CHANGED;
        }
        if src_changed {
            tag |= Self::TAG_SRC_CHANGED;
        }
        if orig_line_changed {
            tag |= Self::TAG_ORIG_LINE_CHANGED;
        }
        if has_name {
            tag |= Self::TAG_HAS_NAME;
        }
        self.bytes.push(tag);
        let base_col = if line_changed {
            Self::push_varint(
                &mut self.bytes,
                Self::zigzag32(seg.line.wrapping_sub(self.enc_line)),
            );
            self.enc_line = seg.line;
            0
        } else {
            self.enc_col
        };
        Self::push_varint(
            &mut self.bytes,
            Self::zigzag32(seg.col.wrapping_sub(base_col)),
        );
        self.enc_col = seg.col;
        if is_mapped {
            if src_changed {
                Self::push_varint(
                    &mut self.bytes,
                    Self::zigzag32(seg.source_file.wrapping_sub(self.enc_src)),
                );
                self.enc_src = seg.source_file;
            }
            if orig_line_changed {
                Self::push_varint(
                    &mut self.bytes,
                    Self::zigzag32(seg.orig_line.wrapping_sub(self.enc_orig_line)),
                );
                self.enc_orig_line = seg.orig_line;
            }
            Self::push_varint(
                &mut self.bytes,
                Self::zigzag32(seg.orig_col.wrapping_sub(self.enc_orig_col)),
            );
            self.enc_orig_col = seg.orig_col;
            if has_name {
                Self::push_varint(
                    &mut self.bytes,
                    Self::zigzag32(seg.original_name.wrapping_sub(self.enc_name)),
                );
                self.enc_name = seg.original_name;
            }
        }
    }

    fn shrink_excess(&mut self) {
        if self.bytes.capacity() - self.bytes.len() > self.bytes.len() / 2 + 4096 {
            self.bytes.shrink_to_fit();
        }
    }

    fn iter(&self) -> CompactSegIter<'_> {
        CompactSegIter {
            bytes: &self.bytes,
            pos: 0,
            remaining: self.len,
            line: 0,
            col: 0,
            src: 0,
            orig_line: 0,
            orig_col: 0,
            name: 0,
        }
    }
}

struct CompactSegIter<'a> {
    bytes: &'a [u8],
    pos: usize,
    remaining: usize,
    line: i32,
    col: i32,
    src: i32,
    orig_line: i32,
    orig_col: i32,
    name: i32,
}

impl Iterator for CompactSegIter<'_> {
    type Item = EmittedSeg;

    #[inline]
    fn next(&mut self) -> Option<EmittedSeg> {
        if self.remaining == 0 {
            return None;
        }
        self.remaining -= 1;
        let tag = self.bytes[self.pos];
        self.pos += 1;
        let base_col = if tag & CompactSegments::TAG_LINE_CHANGED != 0 {
            let d = CompactSegments::unzigzag32(CompactSegments::read_varint(
                self.bytes,
                &mut self.pos,
            ));
            self.line = self.line.wrapping_add(d);
            0
        } else {
            self.col
        };
        let d_col =
            CompactSegments::unzigzag32(CompactSegments::read_varint(self.bytes, &mut self.pos));
        self.col = base_col.wrapping_add(d_col);
        if tag & CompactSegments::TAG_MAPPED != 0 {
            if tag & CompactSegments::TAG_SRC_CHANGED != 0 {
                let d = CompactSegments::unzigzag32(CompactSegments::read_varint(
                    self.bytes,
                    &mut self.pos,
                ));
                self.src = self.src.wrapping_add(d);
            }
            if tag & CompactSegments::TAG_ORIG_LINE_CHANGED != 0 {
                let d = CompactSegments::unzigzag32(CompactSegments::read_varint(
                    self.bytes,
                    &mut self.pos,
                ));
                self.orig_line = self.orig_line.wrapping_add(d);
            }
            let d_oc = CompactSegments::unzigzag32(CompactSegments::read_varint(
                self.bytes,
                &mut self.pos,
            ));
            self.orig_col = self.orig_col.wrapping_add(d_oc);
            let original_name = if tag & CompactSegments::TAG_HAS_NAME != 0 {
                let d = CompactSegments::unzigzag32(CompactSegments::read_varint(
                    self.bytes,
                    &mut self.pos,
                ));
                self.name = self.name.wrapping_add(d);
                self.name
            } else {
                UNMAPPED
            };
            Some(EmittedSeg {
                line: self.line,
                col: self.col,
                source_file: self.src,
                orig_line: self.orig_line,
                orig_col: self.orig_col,
                original_name,
            })
        } else {
            Some(EmittedSeg {
                line: self.line,
                col: self.col,
                source_file: UNMAPPED,
                orig_line: 0,
                orig_col: 0,
                original_name: UNMAPPED,
            })
        }
    }
}

/// Rust-only (performance divergence): ref-counted cross-chunk cache of JSON-escaped
/// `sourcesContent` strings for source files referenced by multiple chunks in the same output
/// batch. Avoids reading and escaping shared files multiple times while releasing each entry's
/// memory as soon as its final chunk consumes it.
pub struct SharedEscapedSources {
    slots: LookupMap<JsString, (Mutex<SharedSlotState>, Condvar)>,
}

enum SharedSlotState {
    Empty { remaining: u32 },
    Computing,
    Ready { text: Arc<String>, remaining: u32 },
}

impl SharedEscapedSources {
    /// Builds a shared cache for all source names appearing in `>= 2` chunks.
    pub fn from_source_counts(counts: IndexMap<JsString, u32>) -> Option<Arc<Self>> {
        let mut slots = LookupMap::default();
        for (name, count) in counts {
            if count >= 2 {
                slots.insert(
                    name,
                    (
                        Mutex::new(SharedSlotState::Empty { remaining: count }),
                        Condvar::new(),
                    ),
                );
            }
        }
        if slots.is_empty() {
            None
        } else {
            Some(Arc::new(Self { slots }))
        }
    }

    fn get_or_compute(
        &self,
        name: &JsString,
        compute: impl FnOnce() -> String,
    ) -> Option<Arc<String>> {
        let (lock, cvar) = self.slots.get(name)?;
        let mut guard = lock.lock().unwrap();
        loop {
            match &mut *guard {
                SharedSlotState::Ready { text, remaining } => {
                    let out = Arc::clone(text);
                    *remaining -= 1;
                    if *remaining == 0 {
                        *guard = SharedSlotState::Empty { remaining: 0 };
                    }
                    return Some(out);
                }
                SharedSlotState::Computing => {
                    guard = cvar.wait(guard).unwrap();
                }
                SharedSlotState::Empty { remaining } => {
                    let rem = *remaining;
                    if rem == 0 {
                        return None;
                    }
                    *guard = SharedSlotState::Computing;
                    drop(guard);
                    struct ResetOnPanic<'a> {
                        lock: &'a Mutex<SharedSlotState>,
                        cvar: &'a Condvar,
                        remaining: u32,
                        done: bool,
                    }
                    impl Drop for ResetOnPanic<'_> {
                        fn drop(&mut self) {
                            if !self.done {
                                let mut g = self.lock.lock().unwrap();
                                *g = SharedSlotState::Empty {
                                    remaining: self.remaining,
                                };
                                self.cvar.notify_all();
                            }
                        }
                    }
                    let mut panic_guard = ResetOnPanic {
                        lock,
                        cvar,
                        remaining: rem,
                        done: false,
                    };
                    let escaped = Arc::new(compute());
                    let mut g = lock.lock().unwrap();
                    let next_rem = rem - 1;
                    if next_rem == 0 {
                        *g = SharedSlotState::Empty { remaining: 0 };
                    } else {
                        *g = SharedSlotState::Ready {
                            text: Arc::clone(&escaped),
                            remaining: next_rem,
                        };
                    }
                    panic_guard.done = true;
                    cvar.notify_all();
                    return Some(escaped);
                }
            }
        }
    }
}

/// Rust-only (performance divergence): single-pass streaming `MappingTraversal` +
/// `merge_identical_segments` builder for one contiguous slice of a chunk's scripts, avoiding the
/// monolithic `Vec<Mapping>` allocation.
pub struct SliceSegmentBuilder {
    offset_position: FilePosition,
    prefix_position: FilePosition,
    merge_identical_segments: bool,
    is_first_slice: bool,
    initial_ancestor_mode: bool,
    // Only a nonempty slice has bounds. The first mapping initializes all three.
    first_start: Option<FilePosition>,
    last_start: FilePosition,
    max_end: FilePosition,
    start_adj_pos: (i32, i32),
    max_used_end_line: i32,
    cur_line: i32,
    cur_col: i32,
    stack: Vec<Mapping>,
    local_sources: MappingNames,
    local_names: MappingNames,
    last_source_idx: i32,
    last_emitted_source_in: i32,
    last_emitted_source_out: i32,
    segments: CompactSegments,
    prev_emitted_line: i32,
    // An unmapped source (-1) cannot compare equal to any mapped segment.
    prev_emitted_origin: (i32, i32, i32, i32),
    last_mapped: Option<(i32, i32, i32)>,
    last_named: Option<i32>,
}

/// Rust-only (performance divergence): output of one parallel slice worker before global ID
/// remapping and parallel Base64-VLQ encoding.
pub struct BuiltMappingSlice {
    is_first_slice: bool,
    cut_at_end: bool,
    // Only a nonempty slice has bounds. The first mapping initializes all three.
    first_start: Option<FilePosition>,
    last_start: FilePosition,
    max_end: FilePosition,
    start_adj_pos: (i32, i32),
    end_adj_pos: (i32, i32),
    max_used_end_line: i32,
    emitted_sources: Vec<JsString>,
    emitted_names: Vec<JsString>,
    segments: CompactSegments,
    last_mapped: Option<(i32, i32, i32)>,
    last_named: Option<i32>,
}

#[derive(Clone, Copy)]
struct VlqState {
    prev_line: i32,
    prev_col: i32,
    prev_source_id: i32,
    prev_source_line: i32,
    prev_source_col: i32,
    prev_name_id: i32,
    emitted_semicolons: i32,
}

#[derive(Clone, Copy)]
struct SliceVlqPlan {
    leading_gap: Option<(i32, i32)>,
    skip_first: bool,
    start_state: VlqState,
    is_last: bool,
    final_end_line: i32,
}

struct PendingVlq {
    max_line: i32,
    slices: Vec<CompactSegments>,
    plans: Vec<SliceVlqPlan>,
    source_remaps: Vec<Vec<i32>>,
    name_remaps: Vec<Vec<i32>>,
}

/// Rust-only (performance divergence): deferred streaming body + tail of a parallel-built V3
/// source map (streaming Base64-VLQ `mappings`, `sources`, `sourcesContent`, `names`, extensions,
/// closing brace). Streams VLQ slices and `sourcesContent` directly to the destination writer in
/// bounded parallel windows so neither 25+ MB of VLQ strings nor escaped sources sit in RAM at
/// once.
pub struct ParallelV3Tail {
    pending_vlq: Option<PendingVlq>,
    emitted_sources: Arc<[JsString]>,
    emitted_names: Vec<JsString>,
    sources_content: Arc<[Option<SourceContent>]>,
    extensions: IndexMap<JsString, ExtensionValue>,
    threads: usize,
    shared_escaped: Option<Arc<SharedEscapedSources>>,
}

impl ParallelV3Tail {
    /// Rust-only (performance divergence): overrides the worker thread budget used when
    /// streaming VLQ and `sourcesContent` in parallel batches.
    pub fn set_threads(&mut self, threads: usize) {
        self.threads = threads;
    }

    /// Rust-only (performance divergence): emitted source names of this chunk's source map.
    pub fn emitted_sources(&self) -> &[JsString] {
        &self.emitted_sources
    }

    /// Rust-only (performance divergence): attaches a ref-counted cross-chunk cache for source
    /// files shared by multiple chunks in the same output batch.
    pub fn set_shared_escaped_sources(&mut self, shared: Arc<SharedEscapedSources>) {
        self.shared_escaped = Some(shared);
    }

    fn encode_slice_to_blocks(
        segments: &CompactSegments,
        max_line: i32,
        plan: SliceVlqPlan,
        s_remap: &[i32],
        n_remap: &[i32],
    ) -> Vec<String> {
        const BLOCK: usize = 65_536;
        const BATCH: usize = 128;
        const MAX_SEGMENT: usize = 1 + 5 * 7;
        let mut blocks: Vec<String> = Vec::new();
        let mut buf: Vec<u8> = Vec::with_capacity(BLOCK + BATCH + MAX_SEGMENT);
        let flush = |blocks: &mut Vec<String>, buf: &mut Vec<u8>| {
            if !buf.is_empty() {
                let owned = std::mem::replace(buf, Vec::with_capacity(BLOCK + BATCH + MAX_SEGMENT));
                blocks.push(String::from_utf8(owned).expect("VLQ output is ASCII"));
            }
        };
        let mut st = plan.start_state;
        if let Some((gl, gc)) = plan.leading_gap
            && gl < max_line
        {
            if st.prev_line != gl {
                let semis = (gl - st.emitted_semicolons) as usize;
                if semis > 0 {
                    buf.resize(buf.len() + semis, b';');
                }
                st.emitted_semicolons = gl;
                st.prev_col = 0;
            } else {
                buf.push(b',');
            }
            Base64VLQ::encode_to_bytes(&mut buf, gc.wrapping_sub(st.prev_col));
            st.prev_line = gl;
            st.prev_col = gc;
        }
        let mut seg_buf = [0u8; BATCH + MAX_SEGMENT];
        let mut seg_len = 0usize;
        let mut iter = segments.iter();
        if plan.skip_first {
            let _ = iter.next();
        }
        for seg in iter {
            if seg.line >= max_line {
                assert!(
                    seg.source_file == UNMAPPED,
                    "java.lang.IllegalStateException"
                );
                continue;
            }
            if seg_len >= BATCH || st.prev_line != seg.line {
                buf.extend_from_slice(&seg_buf[..seg_len]);
                seg_len = 0;
                if buf.len() >= BLOCK {
                    flush(&mut blocks, &mut buf);
                }
            }
            if st.prev_line != seg.line {
                let semis = (seg.line - st.emitted_semicolons) as usize;
                if semis > 0 {
                    buf.resize(buf.len() + semis, b';');
                }
                st.emitted_semicolons = seg.line;
                st.prev_col = 0;
            } else {
                seg_buf[seg_len] = b',';
                seg_len += 1;
            }
            Base64VLQ::encode_into_slice(
                &mut seg_buf,
                &mut seg_len,
                seg.col.wrapping_sub(st.prev_col),
            );
            st.prev_col = seg.col;
            if seg.source_file != UNMAPPED {
                let src_id = s_remap[seg.source_file as usize];
                Base64VLQ::encode_into_slice(
                    &mut seg_buf,
                    &mut seg_len,
                    src_id.wrapping_sub(st.prev_source_id),
                );
                st.prev_source_id = src_id;
                Base64VLQ::encode_into_slice(
                    &mut seg_buf,
                    &mut seg_len,
                    seg.orig_line.wrapping_sub(st.prev_source_line),
                );
                st.prev_source_line = seg.orig_line;
                Base64VLQ::encode_into_slice(
                    &mut seg_buf,
                    &mut seg_len,
                    seg.orig_col.wrapping_sub(st.prev_source_col),
                );
                st.prev_source_col = seg.orig_col;
                if seg.original_name != UNMAPPED {
                    let name_id = n_remap[seg.original_name as usize];
                    Base64VLQ::encode_into_slice(
                        &mut seg_buf,
                        &mut seg_len,
                        name_id.wrapping_sub(st.prev_name_id),
                    );
                    st.prev_name_id = name_id;
                }
            }
            st.prev_line = seg.line;
        }
        buf.extend_from_slice(&seg_buf[..seg_len]);
        if plan.is_last {
            let trailing_semis =
                (plan.final_end_line.min(max_line) - st.emitted_semicolons) as usize;
            if trailing_semis > 0 {
                buf.resize(buf.len() + trailing_semis, b';');
            }
            buf.push(b';');
            buf.push(b'"');
        }
        if !buf.is_empty() {
            buf.shrink_to_fit();
            blocks.push(String::from_utf8(buf).expect("VLQ output is ASCII"));
        }
        blocks
    }

    fn stream_slice_direct(
        out: &mut JavaAppendable<'_>,
        segments: &CompactSegments,
        max_line: i32,
        plan: SliceVlqPlan,
        s_remap: &[i32],
        n_remap: &[i32],
        buf: &mut Vec<u8>,
    ) -> fmt::Result {
        const BLOCK: usize = 65_536;
        const BATCH: usize = 128;
        const MAX_SEGMENT: usize = 1 + 5 * 7;
        buf.clear();
        let mut st = plan.start_state;
        if let Some((gl, gc)) = plan.leading_gap
            && gl < max_line
        {
            if st.prev_line != gl {
                let semis = (gl - st.emitted_semicolons) as usize;
                if semis > 0 {
                    buf.resize(buf.len() + semis, b';');
                }
                st.emitted_semicolons = gl;
                st.prev_col = 0;
            } else {
                buf.push(b',');
            }
            Base64VLQ::encode_to_bytes(buf, gc.wrapping_sub(st.prev_col));
            st.prev_line = gl;
            st.prev_col = gc;
        }
        let mut seg_buf = [0u8; BATCH + MAX_SEGMENT];
        let mut seg_len = 0usize;
        let mut iter = segments.iter();
        if plan.skip_first {
            let _ = iter.next();
        }
        for seg in iter {
            if seg.line >= max_line {
                assert!(
                    seg.source_file == UNMAPPED,
                    "java.lang.IllegalStateException"
                );
                continue;
            }
            if seg_len >= BATCH || st.prev_line != seg.line {
                buf.extend_from_slice(&seg_buf[..seg_len]);
                seg_len = 0;
                if buf.len() >= BLOCK {
                    out.write_str(std::str::from_utf8(buf).expect("VLQ output is ASCII"))?;
                    buf.clear();
                }
            }
            if st.prev_line != seg.line {
                let semis = (seg.line - st.emitted_semicolons) as usize;
                if semis > 0 {
                    buf.resize(buf.len() + semis, b';');
                }
                st.emitted_semicolons = seg.line;
                st.prev_col = 0;
            } else {
                seg_buf[seg_len] = b',';
                seg_len += 1;
            }
            Base64VLQ::encode_into_slice(
                &mut seg_buf,
                &mut seg_len,
                seg.col.wrapping_sub(st.prev_col),
            );
            st.prev_col = seg.col;
            if seg.source_file != UNMAPPED {
                let src_id = s_remap[seg.source_file as usize];
                Base64VLQ::encode_into_slice(
                    &mut seg_buf,
                    &mut seg_len,
                    src_id.wrapping_sub(st.prev_source_id),
                );
                st.prev_source_id = src_id;
                Base64VLQ::encode_into_slice(
                    &mut seg_buf,
                    &mut seg_len,
                    seg.orig_line.wrapping_sub(st.prev_source_line),
                );
                st.prev_source_line = seg.orig_line;
                Base64VLQ::encode_into_slice(
                    &mut seg_buf,
                    &mut seg_len,
                    seg.orig_col.wrapping_sub(st.prev_source_col),
                );
                st.prev_source_col = seg.orig_col;
                if seg.original_name != UNMAPPED {
                    let name_id = n_remap[seg.original_name as usize];
                    Base64VLQ::encode_into_slice(
                        &mut seg_buf,
                        &mut seg_len,
                        name_id.wrapping_sub(st.prev_name_id),
                    );
                    st.prev_name_id = name_id;
                }
            }
            st.prev_line = seg.line;
        }
        buf.extend_from_slice(&seg_buf[..seg_len]);
        if plan.is_last {
            let trailing_semis =
                (plan.final_end_line.min(max_line) - st.emitted_semicolons) as usize;
            if trailing_semis > 0 {
                buf.resize(buf.len() + trailing_semis, b';');
            }
            buf.push(b';');
            buf.push(b'"');
        }
        if !buf.is_empty() {
            out.write_str(std::str::from_utf8(buf).expect("VLQ output is ASCII"))?;
            buf.clear();
        }
        Ok(())
    }

    fn write_pending_vlq_consuming(
        out: &mut JavaAppendable<'_>,
        vlq: PendingVlq,
        threads: usize,
    ) -> fmt::Result {
        let PendingVlq {
            max_line,
            slices,
            plans,
            source_remaps,
            name_remaps,
        } = vlq;
        let num_slices = slices.len();
        if num_slices <= 1 || threads < 2 {
            let mut buf = Vec::with_capacity(65_536 + 256);
            for (idx, slice) in slices.into_iter().enumerate() {
                Self::stream_slice_direct(
                    out,
                    &slice,
                    max_line,
                    plans[idx],
                    &source_remaps[idx],
                    &name_remaps[idx],
                    &mut buf,
                )?;
                drop(slice);
            }
            return Ok(());
        }
        // Non-blocking auto-respawning bounded sliding-window VLQ pipeline on the persistent
        // worker pool: helpers drop each `CompactSegments` immediately after encoding, exit back
        // to the pool without blocking whenever the window is full, and respawn automatically as
        // slices flush to disk.
        type VlqResult = Result<Vec<String>, Box<dyn std::any::Any + Send>>;
        struct PipelineState {
            next_to_claim: usize,
            next_to_write: usize,
            active_helpers: usize,
            aborted: bool,
            slots: Vec<Option<VlqResult>>,
        }
        struct SharedVlq {
            max_line: i32,
            num_slices: usize,
            inputs: Vec<Mutex<Option<CompactSegments>>>,
            plans: Vec<SliceVlqPlan>,
            source_remaps: Vec<Vec<i32>>,
            name_remaps: Vec<Vec<i32>>,
            window: usize,
            workers: usize,
            max_helpers: usize,
            state: Mutex<PipelineState>,
            cvar_ready: Condvar,
        }
        fn encode_one(shared: &SharedVlq, idx: usize) -> Vec<String> {
            let slice = shared.inputs[idx].lock().unwrap().take().unwrap();
            let blocks = ParallelV3Tail::encode_slice_to_blocks(
                &slice,
                shared.max_line,
                shared.plans[idx],
                &shared.source_remaps[idx],
                &shared.name_remaps[idx],
            );
            drop(slice);
            blocks
        }
        fn run_vlq_helper(shared: Arc<SharedVlq>) {
            struct ActiveGuard(Arc<SharedVlq>);
            impl Drop for ActiveGuard {
                fn drop(&mut self) {
                    let mut guard = self.0.state.lock().unwrap();
                    guard.active_helpers -= 1;
                    if guard.active_helpers == 0 {
                        self.0.cvar_ready.notify_all();
                    }
                }
            }
            let _guard = ActiveGuard(Arc::clone(&shared));
            loop {
                let idx = {
                    let mut guard = shared.state.lock().unwrap();
                    if guard.aborted
                        || guard.next_to_claim >= shared.num_slices
                        || guard.next_to_claim >= guard.next_to_write + shared.window
                    {
                        return;
                    }
                    let claimed = guard.next_to_claim;
                    guard.next_to_claim += 1;
                    claimed
                };
                let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    encode_one(&shared, idx)
                }));
                let mut guard = shared.state.lock().unwrap();
                if guard.aborted {
                    return;
                }
                guard.slots[idx % shared.window] = Some(res);
                if idx == guard.next_to_write {
                    shared.cvar_ready.notify_one();
                }
            }
        }
        fn spawn_missing_vlq_helpers(shared: &Arc<SharedVlq>, count: usize) {
            for i in 0..count {
                let shared_ref = Arc::clone(shared);
                if !spawn_detached_on_pool(shared.workers, move || run_vlq_helper(shared_ref)) {
                    let mut guard = shared.state.lock().unwrap();
                    guard.active_helpers -= count - i;
                    if guard.active_helpers == 0 {
                        shared.cvar_ready.notify_all();
                    }
                    break;
                }
            }
        }
        fn vlq_helpers_needed(guard: &PipelineState, shared: &SharedVlq) -> usize {
            if guard.aborted || guard.next_to_claim >= shared.num_slices {
                return 0;
            }
            let window_end = (guard.next_to_write + shared.window).min(shared.num_slices);
            let avail = window_end.saturating_sub(guard.next_to_claim);
            shared
                .max_helpers
                .min(avail)
                .saturating_sub(guard.active_helpers)
        }

        let workers = threads.min(num_slices);
        let window = workers.min(num_slices);
        let max_helpers = workers.saturating_sub(1).max(1).min(num_slices);
        let shared = Arc::new(SharedVlq {
            max_line,
            num_slices,
            inputs: slices.into_iter().map(|s| Mutex::new(Some(s))).collect(),
            plans,
            source_remaps,
            name_remaps,
            window,
            workers,
            max_helpers,
            state: Mutex::new(PipelineState {
                next_to_claim: 0,
                next_to_write: 0,
                active_helpers: max_helpers,
                aborted: false,
                slots: (0..window).map(|_| None).collect(),
            }),
            cvar_ready: Condvar::new(),
        });
        spawn_missing_vlq_helpers(&shared, max_helpers);

        let mut write_res: Result<(), Result<fmt::Error, Box<dyn std::any::Any + Send>>> = Ok(());
        for write_idx in 0..num_slices {
            let (res, to_spawn) = {
                let mut guard = shared.state.lock().unwrap();
                loop {
                    if let Some(res) = guard.slots[write_idx % shared.window].take() {
                        guard.next_to_write = write_idx + 1;
                        let need = vlq_helpers_needed(&guard, &shared);
                        guard.active_helpers += need;
                        break (res, need);
                    }
                    if guard.next_to_claim == write_idx {
                        guard.next_to_claim = write_idx + 1;
                        drop(guard);
                        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            encode_one(&shared, write_idx)
                        }));
                        let mut guard = shared.state.lock().unwrap();
                        guard.next_to_write = write_idx + 1;
                        let need = vlq_helpers_needed(&guard, &shared);
                        guard.active_helpers += need;
                        break (res, need);
                    }
                    guard = shared.cvar_ready.wait(guard).unwrap();
                }
            };
            if to_spawn > 0 {
                spawn_missing_vlq_helpers(&shared, to_spawn);
            }
            let step = match res {
                Ok(blocks) => {
                    let mut r = Ok(());
                    for block in blocks {
                        if let Err(e) = out.write_str(&block) {
                            r = Err(Ok(e));
                            break;
                        }
                    }
                    r
                }
                Err(panic) => Err(Err(panic)),
            };
            if let Err(err) = step {
                let mut guard = shared.state.lock().unwrap();
                guard.aborted = true;
                write_res = Err(err);
                break;
            }
        }
        {
            let mut guard = shared.state.lock().unwrap();
            guard.aborted = true;
            while guard.active_helpers > 0 {
                guard = shared.cvar_ready.wait(guard).unwrap();
            }
        }
        match write_res {
            Ok(()) => Ok(()),
            Err(Ok(fmt_err)) => Err(fmt_err),
            Err(Err(panic)) => std::panic::resume_unwind(panic),
        }
    }

    fn write_tail_fields(&self, out: &mut JavaAppendable<'_>) -> fmt::Result {
        SourceMapGeneratorV3::append_field_start(out, "sources")?;
        Util::write_escaped_string_list(out, self.emitted_sources.iter(), true)?;
        SourceMapGeneratorV3::append_field_end(out);
        SourceMapGeneratorV3::write_sources_content_entries(
            out,
            &self.emitted_sources,
            Arc::clone(&self.sources_content),
            self.threads,
            self.shared_escaped.clone(),
        )?;
        SourceMapGeneratorV3::append_field_start(out, "names")?;
        Util::write_escaped_string_list(out, self.emitted_names.iter(), true)?;
        SourceMapGeneratorV3::append_field_end(out);
        for (key, value) in &self.extensions {
            match value {
                ExtensionValue::String(value) => {
                    SourceMapGeneratorV3::append_escaped_field(out, key, value)?;
                }
                ExtensionValue::Integer(value) => {
                    SourceMapGeneratorV3::append_field(out, key, value.to_string())?;
                }
                ExtensionValue::JsonElement(value) => {
                    SourceMapGeneratorV3::append_field(out, key, value.to_js_string())?;
                }
            }
        }
        out.write_str("\n}\n")
    }

    /// Consumes this tail, streaming parallel VLQ segments directly to `out` (freeing each slice
    /// as it encodes) followed by `sources`, `sourcesContent`, `names`, and extensions.
    pub fn write_to_consuming(mut self, out: &mut dyn Write) -> fmt::Result {
        let mut appendable = JavaAppendable::new(out, None);
        if let Some(vlq) = self.pending_vlq.take() {
            Self::write_pending_vlq_consuming(&mut appendable, vlq, self.threads)?;
        }
        self.write_tail_fields(&mut appendable)
    }

    pub fn write_to(&self, out: &mut dyn Write) -> fmt::Result {
        let mut appendable = JavaAppendable::new(out, None);
        if let Some(vlq) = &self.pending_vlq {
            let mut buf = Vec::with_capacity(65_536 + 256);
            for (idx, slice) in vlq.slices.iter().enumerate() {
                Self::stream_slice_direct(
                    &mut appendable,
                    slice,
                    vlq.max_line,
                    vlq.plans[idx],
                    &vlq.source_remaps[idx],
                    &vlq.name_remaps[idx],
                    &mut buf,
                )?;
            }
        }
        self.write_tail_fields(&mut appendable)
    }
}

impl SliceSegmentBuilder {
    pub fn set_starting_position(&mut self, offset_line: i32, offset_index: i32) {
        assert!(offset_line >= 0, "java.lang.IllegalStateException");
        assert!(offset_index >= 0, "java.lang.IllegalStateException");
        self.offset_position = FilePosition::new(offset_line, offset_index);
    }

    /// Rust-only (performance divergence): when enabled, `add_mapping` pushes enclosing ancestor
    /// mappings onto the traversal stack for an intra-script slice without emitting segments or
    /// updating slice bounds.
    pub fn set_initial_ancestor_mode(&mut self, enabled: bool) {
        self.initial_ancestor_mode = enabled;
    }

    /// Rust-only (performance divergence): whether at least one mapping has been accepted.
    pub fn has_started(&self) -> bool {
        self.first_start.is_some()
    }

    #[inline]
    fn get_adjusted_line(&self, p: FilePosition) -> i32 {
        p.get_line().wrapping_add(self.prefix_position.get_line())
    }

    #[inline]
    fn get_adjusted_col(&self, p: FilePosition) -> i32 {
        let raw_line = p.get_line();
        let raw_col = p.get_column();
        if raw_line != 0 {
            raw_col
        } else {
            raw_col.wrapping_add(self.prefix_position.get_column())
        }
    }

    pub fn add_mapping(
        &mut self,
        source_name: Option<JsString>,
        symbol_name: Option<JsString>,
        source_start_position: FilePosition,
        start_position: FilePosition,
        end_position: FilePosition,
    ) {
        self.add_mapping_ref(
            source_name.as_ref(),
            symbol_name.as_ref(),
            source_start_position,
            start_position,
            end_position,
        );
    }

    #[inline(always)]
    fn pack_pos(line: i32, col: i32) -> i64 {
        (i64::from(line) << 32) | i64::from((col as u32) ^ 0x8000_0000)
    }

    #[inline(always)]
    fn pack_file_pos(p: FilePosition) -> i64 {
        Self::pack_pos(p.get_line(), p.get_column())
    }

    #[inline]
    fn intern_source(&mut self, source_name: &JsString) -> i32 {
        if self.last_source_idx != UNMAPPED {
            let last_name = self.local_sources.name(self.last_source_idx);
            if last_name.ptr_eq(source_name) || last_name == source_name {
                return self.last_source_idx;
            }
        }
        let idx = self.local_sources.intern_ref(source_name);
        self.last_source_idx = idx;
        idx
    }

    /// Rust-only (performance divergence): borrow-based `add_mapping` avoiding `JsString` clones
    /// on the hot per-node mapping path.
    pub fn add_mapping_ref(
        &mut self,
        source_name: Option<&JsString>,
        symbol_name: Option<&JsString>,
        source_start_position: FilePosition,
        start_position: FilePosition,
        end_position: FilePosition,
    ) {
        let Some(source_name) = source_name else {
            return;
        };
        if source_start_position.get_line() < 0 {
            return;
        }
        let sym_id = symbol_name.map_or(UNMAPPED, |name| self.local_names.intern_ref(name));
        self.add_mapping_with_sym_id(
            source_name,
            sym_id,
            source_start_position,
            start_position,
            end_position,
        );
    }

    /// Rust-only (performance divergence): hot-path `add_mapping` accepting `OriginalNameRef` so
    /// globally interned original names look up `local_names.interned_by_id` directly by `u32`
    /// without resolving `INTERNED_CHUNKS`.
    #[inline]
    pub fn add_mapping_resolved(
        &mut self,
        source_name: &JsString,
        symbol_name: Option<closure_rhino::node::OriginalNameRef<'_>>,
        source_start_position: FilePosition,
        start_position: FilePosition,
        end_position: FilePosition,
    ) {
        if source_start_position.get_line() < 0 {
            return;
        }
        let sym_id = match symbol_name {
            None => UNMAPPED,
            Some(closure_rhino::node::OriginalNameRef::Interned(pool_id)) => {
                self.local_names.intern_pool_id(pool_id)
            }
            Some(closure_rhino::node::OriginalNameRef::Other(name)) => {
                self.local_names.intern_ref(name)
            }
        };
        self.add_mapping_with_sym_id(
            source_name,
            sym_id,
            source_start_position,
            start_position,
            end_position,
        );
    }

    #[inline]
    fn add_mapping_with_sym_id(
        &mut self,
        source_name: &JsString,
        original_name: i32,
        source_start_position: FilePosition,
        start_position: FilePosition,
        end_position: FilePosition,
    ) {
        let mut adjusted_start = start_position;
        let mut adjusted_end = end_position;
        if (self.offset_position.get_line() | self.offset_position.get_column()) != 0 {
            let offset_line = self.offset_position.get_line();
            let mut start_offset_position = self.offset_position.get_column();
            let mut end_offset_position = self.offset_position.get_column();
            if start_position.get_line() > 0 {
                start_offset_position = 0;
            }
            if end_position.get_line() > 0 {
                end_offset_position = 0;
            }
            adjusted_start = FilePosition::new(
                start_position.get_line().wrapping_add(offset_line),
                start_position
                    .get_column()
                    .wrapping_add(start_offset_position),
            );
            adjusted_end = FilePosition::new(
                end_position.get_line().wrapping_add(offset_line),
                end_position.get_column().wrapping_add(end_offset_position),
            );
        }
        if self.initial_ancestor_mode {
            let source_file = self.intern_source(source_name);
            self.stack.push(Mapping {
                source_file,
                original_name,
                original_position: source_start_position,
                start_position: adjusted_start,
                end_position: adjusted_end,
            });
            return;
        }
        let start_key = Self::pack_file_pos(adjusted_start);
        if self.has_started() {
            if start_key < Self::pack_file_pos(self.last_start) {
                let (last_line, last_column) =
                    (self.last_start.get_line(), self.last_start.get_column());
                let (next_line, next_column) =
                    (adjusted_start.get_line(), adjusted_start.get_column());
                panic!(
                    "java.lang.IllegalStateException: Incorrect source mappings order, previous : ({last_line},{last_column})\nnew : ({next_line},{next_column})"
                );
            }
            if Self::pack_file_pos(adjusted_end) > Self::pack_file_pos(self.max_end) {
                self.max_end = adjusted_end;
            }
        } else {
            self.first_start = Some(adjusted_start);
            self.max_end = adjusted_end;
            let adj_start = (
                self.get_adjusted_line(adjusted_start),
                self.get_adjusted_col(adjusted_start),
            );
            self.start_adj_pos = adj_start;
            if !self.is_first_slice {
                self.cur_line = adj_start.0;
                self.cur_col = adj_start.1;
            }
        }
        self.last_start = adjusted_start;
        let source_file = self.intern_source(source_name);
        let m = Mapping {
            source_file,
            original_name,
            original_position: source_start_position,
            start_position: adjusted_start,
            end_position: adjusted_end,
        };
        while let Some(previous) = self.stack.last() {
            // Inline `MappingTraversal::is_overlapped(previous, &m)` via single i64 compare.
            if Self::pack_file_pos(previous.end_position) >= start_key {
                break;
            }
            let previous = self.stack.pop().unwrap();
            self.maybe_visit(&previous);
        }
        self.maybe_visit_parent(&m);
        self.stack.push(m);
    }

    #[inline]
    fn maybe_visit(&mut self, m: &Mapping) {
        let next_line = self.get_adjusted_line(m.end_position);
        let next_col = self.get_adjusted_col(m.end_position);
        if (self.cur_line, self.cur_col) < (next_line, next_col) {
            self.visit(Some(m), next_line, next_col);
        }
    }

    #[inline]
    fn maybe_visit_parent(&mut self, m: &Mapping) {
        let next_line = self.get_adjusted_line(m.start_position);
        let next_col = self.get_adjusted_col(m.start_position);
        let cur_key = (self.cur_line, self.cur_col);
        let next_key = (next_line, next_col);
        assert!(cur_key <= next_key, "java.lang.IllegalStateException");
        if cur_key < next_key {
            let parent = self.stack.last().copied();
            self.visit(parent.as_ref(), next_line, next_col);
        }
    }

    #[inline]
    fn visit(&mut self, m: Option<&Mapping>, next_line: i32, next_col: i32) {
        assert!(
            (self.cur_line, self.cur_col) < (next_line, next_col),
            "java.lang.IllegalStateException"
        );
        let line = self.cur_line;
        let col = self.cur_col;
        if let Some(m) = m {
            self.max_used_end_line = self.max_used_end_line.max(m.end_position.get_line());
            let orig_line = m.original_position.get_line();
            let orig_col = m.original_position.get_column();
            let origin = (m.source_file, orig_line, orig_col, m.original_name);
            let merge = self.merge_identical_segments
                && self.prev_emitted_line == line
                && origin == self.prev_emitted_origin;
            if !merge {
                let src_eid = if m.source_file == self.last_emitted_source_in {
                    self.last_emitted_source_out
                } else {
                    let eid = self.local_sources.assign_emitted_id(m.source_file);
                    self.last_emitted_source_in = m.source_file;
                    self.last_emitted_source_out = eid;
                    eid
                };
                let name_eid = if m.original_name != UNMAPPED {
                    self.local_names.assign_emitted_id(m.original_name)
                } else {
                    UNMAPPED
                };
                self.segments.push(EmittedSeg {
                    line,
                    col,
                    source_file: src_eid,
                    orig_line,
                    orig_col,
                    original_name: name_eid,
                });
                self.last_mapped = Some((src_eid, orig_line, orig_col));
                if name_eid != UNMAPPED {
                    self.last_named = Some(name_eid);
                }
                self.prev_emitted_line = line;
                self.prev_emitted_origin = origin;
            }
        } else {
            self.segments.push(EmittedSeg {
                line,
                col,
                source_file: UNMAPPED,
                orig_line: 0,
                orig_col: 0,
                original_name: UNMAPPED,
            });
            self.prev_emitted_line = line;
            self.prev_emitted_origin.0 = UNMAPPED;
        }
        self.cur_line = next_line;
        self.cur_col = next_col;
    }

    pub fn finish(mut self) -> BuiltMappingSlice {
        while let Some(m) = self.stack.pop() {
            self.maybe_visit(&m);
        }
        self.segments.shrink_excess();
        let emitted_sources = self.local_sources.take_emitted_names();
        let emitted_names = self.local_names.take_emitted_names();
        BuiltMappingSlice {
            is_first_slice: self.is_first_slice,
            cut_at_end: false,
            first_start: self.first_start,
            last_start: self.last_start,
            max_end: self.max_end,
            start_adj_pos: self.start_adj_pos,
            end_adj_pos: (self.cur_line, self.cur_col),
            max_used_end_line: self.max_used_end_line,
            emitted_sources,
            emitted_names,
            segments: self.segments,
            last_mapped: self.last_mapped,
            last_named: self.last_named,
        }
    }

    /// Rust-only (performance divergence): finishes an intra-script slice at `cut_position`
    /// (the raw start position of the next slice's guaranteed-emitted first mapping), flushing
    /// closed stack entries and advancing the enclosing parent exactly up to `cut_position`.
    pub fn finish_at_cut(mut self, cut_position: FilePosition) -> BuiltMappingSlice {
        if self.first_start.is_some() {
            let mut adjusted_cut = cut_position;
            if self.offset_position.get_line() != 0 || self.offset_position.get_column() != 0 {
                let offset_line = self.offset_position.get_line();
                let cut_offset_col = if cut_position.get_line() > 0 {
                    0
                } else {
                    self.offset_position.get_column()
                };
                adjusted_cut = FilePosition::new(
                    cut_position.get_line().wrapping_add(offset_line),
                    cut_position.get_column().wrapping_add(cut_offset_col),
                );
            }
            let cut_l = adjusted_cut.get_line();
            let cut_c = adjusted_cut.get_column();
            while self.stack.last().is_some_and(|previous| {
                let l1 = previous.end_position.get_line();
                let c1 = previous.end_position.get_column();
                !((l1 == cut_l && c1 >= cut_c) || l1 > cut_l)
            }) {
                let previous = self.stack.pop().unwrap();
                self.maybe_visit(&previous);
            }
            let parent = self.stack.last().copied();
            let next_line = self.get_adjusted_line(adjusted_cut);
            let next_col = self.get_adjusted_col(adjusted_cut);
            assert!(
                self.cur_line < next_line || self.cur_col <= next_col,
                "java.lang.IllegalStateException"
            );
            if self.cur_line < next_line || (self.cur_line == next_line && self.cur_col < next_col)
            {
                self.visit(parent.as_ref(), next_line, next_col);
            }
        }
        self.segments.shrink_excess();
        let emitted_sources = self.local_sources.take_emitted_names();
        let emitted_names = self.local_names.take_emitted_names();
        BuiltMappingSlice {
            is_first_slice: self.is_first_slice,
            cut_at_end: true,
            first_start: self.first_start,
            last_start: self.last_start,
            max_end: self.max_end,
            start_adj_pos: self.start_adj_pos,
            end_adj_pos: (self.cur_line, self.cur_col),
            max_used_end_line: self.max_used_end_line,
            emitted_sources,
            emitted_names,
            segments: self.segments,
            last_mapped: self.last_mapped,
            last_named: self.last_named,
        }
    }
}

impl SourceMapGeneratorV3 {
    /// Rust-only (performance divergence): whether this generator is in a clean initial state
    /// eligible for the intra-chunk parallel V3 segment builder.
    pub fn can_build_parallel(&self) -> bool {
        self.mappings.is_empty()
            && self.max_used_end_line == 0
            && self.generated_code_for_separator_pruning.is_none()
    }

    /// Rust-only (performance divergence): create a streaming segment builder for one contiguous
    /// script slice of this generator.
    pub fn new_slice_builder(
        &self,
        is_first_slice: bool,
        estimated_mappings: usize,
    ) -> SliceSegmentBuilder {
        SliceSegmentBuilder {
            offset_position: FilePosition::default(),
            prefix_position: self.prefix_position,
            merge_identical_segments: self.merge_identical_segments,
            is_first_slice,
            initial_ancestor_mode: false,
            first_start: None,
            last_start: FilePosition::default(),
            max_end: FilePosition::default(),
            start_adj_pos: (0, 0),
            max_used_end_line: 0,
            cur_line: 0,
            cur_col: 0,
            stack: Vec::with_capacity(64),
            local_sources: MappingNames::default(),
            local_names: MappingNames::default(),
            last_source_idx: UNMAPPED,
            last_emitted_source_in: UNMAPPED,
            last_emitted_source_out: UNMAPPED,
            segments: CompactSegments::with_estimated_segments(estimated_mappings),
            prev_emitted_line: -1,
            prev_emitted_origin: (UNMAPPED, 0, 0, 0),
            last_mapped: None,
            last_named: None,
        }
    }

    /// Rust-only (performance divergence): stitch ordered `BuiltMappingSlice`s, assign canonical
    /// `sources`/`names` IDs in first-emitted order, Base64-VLQ encode slices in parallel, and
    /// return the header+mappings blocks plus a deferred `ParallelV3Tail`. Returns `None` if any
    /// adjacent slices overlap and must fall back to the serial generator.
    pub fn assemble_parallel(
        &self,
        name: Option<JsString>,
        slices: Vec<BuiltMappingSlice>,
        threads: usize,
    ) -> Option<(Vec<String>, ParallelV3Tail)> {
        let non_empty: Vec<BuiltMappingSlice> = slices
            .into_iter()
            .filter(|s| s.first_start.is_some())
            .collect();
        // Validate inter-slice ordering and non-overlap before encoding.
        for pair in non_empty.windows(2) {
            let (prev, cur) = (&pair[0], &pair[1]);
            let prev_last = prev.last_start;
            let cur_first = cur.first_start.unwrap();
            let (pl, pc) = (prev_last.get_line(), prev_last.get_column());
            let (nl, nc) = (cur_first.get_line(), cur_first.get_column());
            assert!(
                nl > pl || (nl == pl && nc >= pc),
                "java.lang.IllegalStateException: Incorrect source mappings order, previous : ({pl},{pc})\nnew : ({nl},{nc})"
            );
            if prev.cut_at_end {
                if prev.end_adj_pos > cur.start_adj_pos {
                    return None;
                }
            } else {
                let prev_end = prev.max_end;
                let (el, ec) = (prev_end.get_line(), prev_end.get_column());
                if el > nl || (el == nl && ec > nc) || prev.end_adj_pos > cur.start_adj_pos {
                    return None;
                }
            }
        }
        let global_max_used_end_line = non_empty
            .iter()
            .map(|s| s.max_used_end_line)
            .max()
            .unwrap_or(0);
        let max_line = global_max_used_end_line
            .wrapping_add(self.prefix_position.get_line())
            .wrapping_add(1);
        let mut header = String::with_capacity(256);
        {
            let mut appendable = JavaAppendable::new(&mut header, None);
            let out = &mut appendable;
            out.write_str("{\n").unwrap();
            Self::append_first_field(out, "version", "3").unwrap();
            if let Some(name) = name {
                Self::append_escaped_field(out, "file", &name).unwrap();
            }
            Self::append_field(out, "lineCount", max_line.to_string()).unwrap();
            if let Some(root) = &self.source_root_path
                && !root.is_empty()
            {
                Self::append_escaped_field(out, "sourceRoot", root).unwrap();
            }
            Self::append_field_start(out, "mappings").unwrap();
            out.write_char('"').unwrap();
        }
        if non_empty.is_empty() {
            header.push_str(";\"");
            let tail = ParallelV3Tail {
                pending_vlq: None,
                emitted_sources: Arc::from([]),
                emitted_names: Vec::new(),
                sources_content: Arc::from([]),
                extensions: self.extensions.clone(),
                threads,
                shared_escaped: None,
            };
            return Some((vec![header], tail));
        }

        // Sequential canonical ID remap across ordered slices: O(#slices + #unique_names).
        let est_sources = non_empty
            .iter()
            .map(|s| s.emitted_sources.len())
            .max()
            .unwrap_or(0);
        let est_names = non_empty
            .iter()
            .map(|s| s.emitted_names.len())
            .max()
            .unwrap_or(0);
        let mut global_source_names = MappingNames::with_capacity(est_sources);
        let mut source_remaps: Vec<Vec<i32>> = Vec::with_capacity(non_empty.len());
        let mut global_symbol_names = MappingNames::with_capacity(est_names);
        let mut name_remaps: Vec<Vec<i32>> = Vec::with_capacity(non_empty.len());
        for slice in &non_empty {
            let mut s_remap = Vec::with_capacity(slice.emitted_sources.len());
            for src in &slice.emitted_sources {
                s_remap.push(global_source_names.intern_ref(src));
            }
            source_remaps.push(s_remap);
            let mut n_remap = Vec::with_capacity(slice.emitted_names.len());
            for nm in &slice.emitted_names {
                n_remap.push(global_symbol_names.intern_ref(nm));
            }
            name_remaps.push(n_remap);
        }
        let global_sources: Arc<[JsString]> = global_source_names.names.into();
        let global_names = global_symbol_names.names;

        // Sequential VLQ boundary state computation across ordered slices.
        let mut plans: Vec<SliceVlqPlan> = Vec::with_capacity(non_empty.len());
        let mut cur_state = VlqState {
            prev_line: -1,
            prev_col: 0,
            prev_source_id: 0,
            prev_source_line: 0,
            prev_source_col: 0,
            prev_name_id: 0,
            emitted_semicolons: 0,
        };
        let mut prev_origin: Option<(i32, i32, i32, i32)> = None;
        let mut prev_end_adj: (i32, i32) = (0, 0);
        let mut had_prev = false;
        let num_slices = non_empty.len();
        for (idx, slice) in non_empty.iter().enumerate() {
            let leading_gap = if !had_prev && slice.is_first_slice {
                None
            } else if prev_end_adj < slice.start_adj_pos {
                Some(prev_end_adj)
            } else {
                None
            };
            let skip_first = if leading_gap.is_none()
                && self.merge_identical_segments
                && let Some(prev_orig) = prev_origin
                && let Some(first) = slice.segments.first
                && first.line == cur_state.prev_line
                && first.line < max_line
                && first.source_file != UNMAPPED
            {
                let f_src = source_remaps[idx][first.source_file as usize];
                let f_name = if first.original_name != UNMAPPED {
                    name_remaps[idx][first.original_name as usize]
                } else {
                    UNMAPPED
                };
                (f_src, first.orig_line, first.orig_col, f_name) == prev_orig
            } else {
                false
            };
            plans.push(SliceVlqPlan {
                leading_gap,
                skip_first,
                start_state: cur_state,
                is_last: idx + 1 == num_slices,
                final_end_line: slice.end_adj_pos.0,
            });
            if let Some((gl, gc)) = leading_gap
                && gl < max_line
            {
                cur_state.prev_line = gl;
                cur_state.prev_col = gc;
                cur_state.emitted_semicolons = gl;
                prev_origin = None;
            }
            let last_emitted = if slice.segments.len <= usize::from(skip_first) {
                None
            } else if let Some(last) = slice.segments.last
                && last.line < max_line
            {
                Some(last)
            } else {
                slice
                    .segments
                    .iter()
                    .skip(usize::from(skip_first))
                    .filter(|seg| seg.line < max_line)
                    .last()
            };
            if let Some(last) = last_emitted {
                cur_state.prev_line = last.line;
                cur_state.prev_col = last.col;
                cur_state.emitted_semicolons = last.line;
                prev_origin = if last.source_file != UNMAPPED {
                    let g_src = source_remaps[idx][last.source_file as usize];
                    let g_name = if last.original_name != UNMAPPED {
                        name_remaps[idx][last.original_name as usize]
                    } else {
                        UNMAPPED
                    };
                    Some((g_src, last.orig_line, last.orig_col, g_name))
                } else {
                    None
                };
                if let Some((l_src, o_line, o_col)) = slice.last_mapped {
                    cur_state.prev_source_id = source_remaps[idx][l_src as usize];
                    cur_state.prev_source_line = o_line;
                    cur_state.prev_source_col = o_col;
                }
                if let Some(l_name) = slice.last_named {
                    cur_state.prev_name_id = name_remaps[idx][l_name as usize];
                }
            }
            prev_end_adj = slice.end_adj_pos;
            had_prev = true;
        }

        // Defer Base64-VLQ encoding into `ParallelV3Tail` so `write_to_consuming` streams VLQ
        // blocks directly to disk without materializing 25+ MB of VLQ strings in RAM. Drop
        // per-slice local name vectors now that global remaps are built.
        let compact_slices: Vec<CompactSegments> =
            non_empty.into_iter().map(|s| s.segments).collect();
        let sources_content: Arc<[Option<SourceContent>]> =
            if self.source_file_content_map.is_empty() {
                Arc::from([])
            } else {
                global_sources
                    .iter()
                    .map(|src| self.source_file_content_map.get(src).cloned().flatten())
                    .collect()
            };
        let tail = ParallelV3Tail {
            pending_vlq: Some(PendingVlq {
                max_line,
                slices: compact_slices,
                plans,
                source_remaps,
                name_remaps,
            }),
            emitted_sources: global_sources,
            emitted_names: global_names,
            sources_content,
            extensions: self.extensions.clone(),
            threads,
            shared_escaped: None,
        };
        Some((vec![header], tail))
    }
}

#[cfg(test)]
mod fast_path_tests {
    use super::*;
    use closure_rhino::rhino_string_pool::RhinoStringPool;

    #[test]
    fn staged_vlq_matches_serial_across_lines_slices_and_blocks() {
        let mut serial = SourceMapGeneratorV3::new();
        let parallel = SourceMapGeneratorV3::new();
        let file = JsString::from("src.js");
        let name = RhinoStringPool::add_or_get("value");
        let mut slices = Vec::new();
        for slice in 0..2 {
            let mut builder = parallel.new_slice_builder(slice == 0, 16_000);
            for i in 0..16_000 {
                // Lines with a gap, exact repeats to merge, and deltas requiring seven digits.
                let line = slice * 200 + i / 200 * 2;
                let column = i % 200 * 3;
                let start = FilePosition::new(line, column);
                let end = FilePosition::new(line, column + 3);
                let col = if i % 4 < 2 { i32::MAX } else { 0 };
                let original = FilePosition::new(i / 4, col);
                let symbol = (i % 6 < 4).then_some(&name);
                serial.add_mapping_ref(Some(&file), symbol, original, start, end);
                builder.add_mapping_ref(Some(&file), symbol, original, start, end);
            }
            slices.push(builder.finish());
        }
        let mut expected = String::new();
        serial.write_to(&mut expected, None).unwrap();
        let (blocks, tail) = parallel.assemble_parallel(None, slices, 2).unwrap();
        let mut actual_ref = blocks.concat();
        tail.write_to(&mut actual_ref).unwrap();
        let mut actual_stream = blocks.concat();
        tail.write_to_consuming(&mut actual_stream).unwrap();
        assert!(expected.len() > 2 * 65_536);
        assert_eq!(actual_ref, expected);
        assert_eq!(actual_stream, expected);
    }

    #[test]
    fn long_sources_are_escaped_in_parts_as_a_whole() {
        let long = |seed: usize, length: usize| {
            let units = "x</script>\n<!-- \"q\" --> ]]> \u{e9}\u{1f600}\\"
                .encode_utf16()
                .collect::<Vec<_>>();
            SourceContent::Text(JsString::from_units(
                (0..length)
                    .map(|i| units[(i + seed + i / 1009) % units.len()])
                    .collect::<Vec<_>>(),
            ))
        };
        let long_utf8 = |seed: usize, length: usize| {
            let sample = "x</script>\n<!-- \"q\" --> ]]> \u{e9}\u{1f600}\\";
            let mut s = String::with_capacity(length + sample.len());
            let mut i = seed;
            while s.len() < length {
                s.push_str(sample);
                if i.is_multiple_of(7) {
                    s.push('\n');
                }
                i += 1;
            }
            let bytes = s.into_bytes();
            SourceContent::ReadLaterRaw(Arc::new(move || RawSourceContent::Utf8(bytes.clone())))
        };
        let (a, b, c) = (long(0, 700_001), long(5, 1 << 18), long(9, 40));
        let u = long_utf8(3, 600_000);
        let empty = SourceContent::Text(JsString::from(""));
        for entries in [
            vec![Some(a.clone())],
            vec![Some(u.clone())],
            vec![None, Some(a.clone()), None],
            vec![
                Some(c.clone()),
                Some(b.clone()),
                Some(empty.clone()),
                Some(a.clone()),
                None,
                Some(c.clone()),
            ],
        ] {
            let names: Arc<[JsString]> = (0..entries.len())
                .map(|i| JsString::from(format!("f{i}.js")))
                .collect();
            let write = |threads| {
                let mut out = String::new();
                SourceMapGeneratorV3::write_sources_content_entries(
                    &mut JavaAppendable::new(&mut out, None),
                    &names,
                    Arc::from(entries.as_slice()),
                    threads,
                    None,
                )
                .unwrap();
                out
            };
            let serial = write(1);
            assert_eq!(write(2), serial);
            assert_eq!(write(5), serial);
        }
    }

    #[test]
    fn mapping_names_dedups_interned_and_shared_in_any_order() {
        let mut names = MappingNames::default();
        let interned_a = RhinoStringPool::add_or_get("alpha_dedup_test");
        let shared_a = JsString::from("alpha_dedup_test");
        let shared_b = JsString::from("beta_dedup_test");
        let interned_b = RhinoStringPool::add_or_get("beta_dedup_test");
        let interned_c = RhinoStringPool::add_or_get("gamma_dedup_test");
        let shared_c = JsString::from("gamma_dedup_test");

        // Interned first, then Shared.
        assert_eq!(names.intern_ref(&interned_a), 0);
        assert_eq!(names.intern_ref(&interned_a), 0);
        assert_eq!(names.intern_ref(&shared_a), 0);
        // Shared first, then Interned.
        assert_eq!(names.intern_ref(&shared_b), 1);
        assert_eq!(names.intern_ref(&interned_b), 1);
        assert_eq!(names.intern_ref(&interned_b), 1);
        // Interned after Shared has been seen, then Shared.
        assert_eq!(names.intern_ref(&interned_c), 2);
        assert_eq!(names.intern_ref(&shared_c), 2);
        assert_eq!(names.names.len(), 3);

        names.clear();
        assert_eq!(names.intern_ref(&shared_a), 0);
        assert_eq!(names.intern_ref(&interned_a), 0);
        assert_eq!(names.names.len(), 1);
    }

    #[test]
    fn vlq_encode_into_slice_matches_encode_to_bytes() {
        let values = [
            0,
            1,
            -1,
            15,
            -15,
            16,
            -16,
            511,
            -511,
            512,
            -512,
            16_383,
            -16_383,
            16_384,
            -16_384,
            1_000_000,
            -1_000_000,
            i32::MAX,
            i32::MIN + 1,
            i32::MIN,
        ];
        for v in values {
            let mut expected = String::new();
            Base64VLQ::encode(&mut expected, v).unwrap();
            let mut vec_out = Vec::new();
            Base64VLQ::encode_to_bytes(&mut vec_out, v);
            assert_eq!(vec_out, expected.as_bytes(), "encode_to_bytes({v})");
            let mut slice_out = [0u8; 8];
            let mut pos = 0;
            Base64VLQ::encode_into_slice(&mut slice_out, &mut pos, v);
            assert_eq!(
                &slice_out[..pos],
                expected.as_bytes(),
                "encode_into_slice({v})"
            );
        }
    }

    #[test]
    fn compact_segments_round_trip_and_shared_escaped_sources_release() {
        let input = vec![
            EmittedSeg {
                line: 0,
                col: 0,
                source_file: 0,
                orig_line: 10,
                orig_col: 4,
                original_name: UNMAPPED,
            },
            EmittedSeg {
                line: 0,
                col: 5,
                source_file: 0,
                orig_line: 10,
                orig_col: 9,
                original_name: 2,
            },
            EmittedSeg {
                line: 0,
                col: 12,
                source_file: UNMAPPED,
                orig_line: 0,
                orig_col: 0,
                original_name: UNMAPPED,
            },
            EmittedSeg {
                line: 3,
                col: 0,
                source_file: 5,
                orig_line: 0,
                orig_col: 100_000,
                original_name: 0,
            },
            EmittedSeg {
                line: 3,
                col: 20,
                source_file: 1,
                orig_line: 2,
                orig_col: 0,
                original_name: 42,
            },
        ];
        let mut compact = CompactSegments::with_estimated_segments(input.len());
        for &seg in &input {
            compact.push(seg);
        }
        assert_eq!(compact.len, input.len());
        assert_eq!(compact.first, Some(input[0]));
        assert_eq!(compact.last, Some(*input.last().unwrap()));
        let decoded: Vec<EmittedSeg> = compact.iter().collect();
        assert_eq!(decoded, input);

        // SharedEscapedSources computes once across 2 chunks and releases after the 2nd read.
        let shared_name = JsString::from("shared.js");
        let unique_name = JsString::from("unique.js");
        let mut counts = IndexMap::default();
        counts.insert(shared_name.clone(), 2);
        counts.insert(unique_name.clone(), 1);
        let cache = SharedEscapedSources::from_source_counts(counts).expect("shared slot");
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let first = cache
            .get_or_compute(&shared_name, || {
                calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                "\"escaped\"".to_owned()
            })
            .expect("first hit");
        let second = cache
            .get_or_compute(&shared_name, || {
                calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                "\"should_not_run\"".to_owned()
            })
            .expect("second hit");
        assert_eq!(first.as_str(), "\"escaped\"");
        assert_eq!(second.as_str(), "\"escaped\"");
        assert_eq!(calls.load(std::sync::atomic::Ordering::Relaxed), 1);
        assert!(cache.get_or_compute(&unique_name, String::new).is_none());
        assert!(cache.get_or_compute(&shared_name, String::new).is_none());
    }
}
