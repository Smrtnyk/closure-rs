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
use closure_rhino::helper_threads::{available_cpus, run_on_threads};
use closure_rhino::js_string::JsString;
const UNMAPPED: i32 = -1;
use std::fmt::{self, Write};
use std::sync::atomic::{AtomicUsize, Ordering};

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
        let entries: Vec<Option<&SourceContent>> = self
            .source_file_map
            .emitted_names()
            .map(|name| {
                self.source_file_content_map
                    .get(name)
                    .and_then(Option::as_ref)
            })
            .collect();
        let threads = available_cpus().clamp(1, 8);
        Self::write_sources_content_entries(out, &entries, threads)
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

    /// The entries with their indices, a long text in several parts of its code units.
    fn source_content_pieces(
        entries: &[Option<&SourceContent>],
    ) -> Vec<(usize, Option<std::ops::Range<usize>>)> {
        const PART: usize = 1 << 17;
        let mut pieces = Vec::with_capacity(entries.len());
        for (index, entry) in entries.iter().enumerate() {
            match entry {
                Some(SourceContent::Text(text)) if text.length() >= 2 * PART => {
                    let parts = (0..text.length()).step_by(PART);
                    pieces.extend(
                        parts.map(|from| (index, Some(from..(from + PART).min(text.length())))),
                    );
                }
                _ => pieces.push((index, None)),
            }
        }
        pieces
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

    /// Rust-only (performance divergence): reads and JSON-escapes `sourcesContent` entries in
    /// bounded parallel batches so multi-megabyte source lists parallelize across cores without
    /// buffering every escaped file in RAM at once. A long text in memory is escaped in parts
    /// (`Util::escape_part`), as the only source of a bundle's input map is one.
    fn write_sources_content_entries(
        out: &mut JavaAppendable<'_>,
        entries: &[Option<&SourceContent>],
        threads: usize,
    ) -> fmt::Result {
        let non_empty = entries.iter().filter(|e| e.is_some()).count();
        if non_empty == 0 {
            return Ok(());
        }
        Self::append_field_start(out, "sourcesContent")?;
        out.write_char('[')?;
        let mode = parallel_sourcemap_mode();
        let verify = mode == ParallelSourcemapMode::Verify;
        let pieces = if mode != ParallelSourcemapMode::Off && threads >= 2 {
            Self::source_content_pieces(entries)
        } else {
            Vec::new()
        };
        if pieces.len() >= 4 && (non_empty >= 4 || pieces.len() > entries.len()) {
            // Rust-only (performance divergence): single persistent worker scope with a bounded
            // ring window overlaps parallel disk reads + JSON escaping with sequential output writes,
            // avoiding repeated OS thread spawn/join barriers across batches.
            type EscapedResult = Result<Option<String>, Box<dyn std::any::Any + Send>>;
            struct PipelineState {
                next_to_claim: usize,
                next_to_write: usize,
                aborted: bool,
                slots: Vec<Option<EscapedResult>>,
            }
            let escape = |(entry, part): &(usize, Option<std::ops::Range<usize>>)| {
                Some(match (entries[*entry]?, part) {
                    (SourceContent::Text(text), Some(part)) => {
                        Util::escape_part(text, part.clone())
                    }
                    (content, _) => Self::escape_source_content_to_string(content, verify),
                })
            };
            let total = pieces.len();
            let workers = threads.min(total);
            let window = (workers * 4).min(total).max(1);
            let state = std::sync::Mutex::new(PipelineState {
                next_to_claim: 0,
                next_to_write: 0,
                aborted: false,
                slots: (0..window).map(|_| None).collect(),
            });
            let cvar_space = std::sync::Condvar::new();
            let cvar_ready = std::sync::Condvar::new();
            let mut write_res: Result<(), Result<fmt::Error, Box<dyn std::any::Any + Send>>> =
                Ok(());
            std::thread::scope(|scope| {
                let mut helpers = 0;
                for _ in 0..workers {
                    let helper = std::thread::Builder::new().spawn_scoped(scope, || {
                        loop {
                            let idx = {
                                let mut guard = state.lock().unwrap();
                                loop {
                                    if guard.aborted || guard.next_to_claim >= total {
                                        return;
                                    }
                                    if guard.next_to_claim < guard.next_to_write + window {
                                        let claimed = guard.next_to_claim;
                                        guard.next_to_claim += 1;
                                        break claimed;
                                    }
                                    guard = cvar_space.wait(guard).unwrap();
                                }
                            };
                            let res =
                                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                    escape(&pieces[idx])
                                }));
                            let mut guard = state.lock().unwrap();
                            if guard.aborted {
                                return;
                            }
                            guard.slots[idx % window] = Some(res);
                            if idx == guard.next_to_write {
                                cvar_ready.notify_one();
                            }
                        }
                    });
                    match helper {
                        Ok(_) => helpers += 1,
                        // Another one would not start either.
                        Err(_) => break,
                    }
                }
                for write_idx in 0..total {
                    let res = if helpers == 0 {
                        // No helper could be started: this thread does their work too.
                        Ok(escape(&pieces[write_idx]))
                    } else {
                        let mut guard = state.lock().unwrap();
                        loop {
                            if let Some(res) = guard.slots[write_idx % window].take() {
                                guard.next_to_write = write_idx + 1;
                                cvar_space.notify_one();
                                break res;
                            }
                            guard = cvar_ready.wait(guard).unwrap();
                        }
                    };
                    let step =
                        (|| -> Result<(), Result<fmt::Error, Box<dyn std::any::Any + Send>>> {
                            let (entry, part) = &pieces[write_idx];
                            if *entry != 0 && part.as_ref().is_none_or(|part| part.start == 0) {
                                out.write_char(',').map_err(Ok)?;
                            }
                            match res {
                                Ok(Some(escaped)) => out.write_str(&escaped).map_err(Ok),
                                Ok(None) => out.write_str("\"\"").map_err(Ok),
                                Err(panic) => Err(Err(panic)),
                            }
                        })();
                    if let Err(err) = step {
                        let mut guard = state.lock().unwrap();
                        guard.aborted = true;
                        cvar_space.notify_all();
                        write_res = Err(err);
                        break;
                    }
                }
            });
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
        for (i, key) in map.emitted_names().enumerate() {
            if i != 0 {
                out.write_char(',')?;
            }
            Util::write_escaped_string(out, key)?;
        }
        Ok(())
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
#[derive(Clone, Copy)]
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
    segments: Vec<EmittedSeg>,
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
    segments: Vec<EmittedSeg>,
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

/// Rust-only (performance divergence): deferred tail of a parallel-built V3 source map
/// (`sources`, `sourcesContent`, `names`, extensions, closing brace). Written directly to the
/// destination stream so multi-megabyte `sourcesContent` is escaped in small parallel batches
/// without buffering the entire escaped source text in RAM.
pub struct ParallelV3Tail {
    emitted_sources: Vec<JsString>,
    emitted_names: Vec<JsString>,
    sources_content: Vec<Option<SourceContent>>,
    extensions: IndexMap<JsString, ExtensionValue>,
    threads: usize,
}

impl ParallelV3Tail {
    /// Rust-only (performance divergence): overrides the worker thread budget used when
    /// `write_to` streams `sourcesContent` in parallel batches.
    pub fn set_threads(&mut self, threads: usize) {
        self.threads = threads;
    }

    pub fn write_to(&self, out: &mut dyn Write) -> fmt::Result {
        let mut appendable = JavaAppendable::new(out, None);
        let out = &mut appendable;
        SourceMapGeneratorV3::append_field_start(out, "sources")?;
        out.write_char('[')?;
        for (i, key) in self.emitted_sources.iter().enumerate() {
            if i != 0 {
                out.write_char(',')?;
            }
            Util::write_escaped_string(out, key)?;
        }
        out.write_char(']')?;
        SourceMapGeneratorV3::append_field_end(out);
        let entries: Vec<Option<&SourceContent>> =
            self.sources_content.iter().map(Option::as_ref).collect();
        SourceMapGeneratorV3::write_sources_content_entries(out, &entries, self.threads)?;
        SourceMapGeneratorV3::append_field_start(out, "names")?;
        out.write_char('[')?;
        for (i, key) in self.emitted_names.iter().enumerate() {
            if i != 0 {
                out.write_char(',')?;
            }
            Util::write_escaped_string(out, key)?;
        }
        out.write_char(']')?;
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
            segments: Vec::with_capacity(estimated_mappings),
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
                emitted_sources: Vec::new(),
                emitted_names: Vec::new(),
                sources_content: Vec::new(),
                extensions: self.extensions.clone(),
                threads,
            };
            return Some((vec![header], tail));
        }

        // Sequential canonical ID remap across ordered slices: O(#slices + #unique_names).
        let mut global_source_names = MappingNames::default();
        let mut source_remaps: Vec<Vec<i32>> = Vec::with_capacity(non_empty.len());
        let mut global_symbol_names = MappingNames::default();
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
        let global_sources = global_source_names.names;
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
                && let Some(first) = slice.segments.first()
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
            let segs = &slice.segments[usize::from(skip_first)..];
            if let Some(last) = segs.iter().rfind(|seg| seg.line < max_line) {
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

        // Parallel Base64-VLQ encoding across slices, freeing each slice's `Vec<EmittedSeg>`
        // immediately after it finishes encoding.
        let encode_slice = |slice: BuiltMappingSlice,
                            plan: SliceVlqPlan,
                            s_remap: &[i32],
                            n_remap: &[i32]|
         -> Vec<String> {
            const BLOCK: usize = 65_536;
            // Rust-only (performance divergence): copy many VLQ segments at a time.
            // A comma and up to five 32-bit values fit in 36 bytes (7 digits each).
            const BATCH: usize = 128;
            const MAX_SEGMENT: usize = 1 + 5 * 7;
            let mut blocks: Vec<String> = Vec::new();
            let mut buf: Vec<u8> = Vec::with_capacity(BLOCK + BATCH + MAX_SEGMENT);
            let flush = |blocks: &mut Vec<String>, buf: &mut Vec<u8>| {
                if !buf.is_empty() {
                    let owned =
                        std::mem::replace(buf, Vec::with_capacity(BLOCK + BATCH + MAX_SEGMENT));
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
            for seg in &slice.segments[usize::from(plan.skip_first)..] {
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
            drop(slice);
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
        };

        let encoded_slices: Vec<Vec<String>> = if num_slices >= 2 && threads >= 2 {
            let workers = threads.min(num_slices);
            let inputs: Vec<std::sync::Mutex<Option<BuiltMappingSlice>>> = non_empty
                .into_iter()
                .map(|s| std::sync::Mutex::new(Some(s)))
                .collect();
            let outputs: Vec<std::sync::Mutex<Option<Vec<String>>>> = (0..num_slices)
                .map(|_| std::sync::Mutex::new(None))
                .collect();
            let next_idx = AtomicUsize::new(0);
            run_on_threads(workers, std::thread::Builder::new, || {
                loop {
                    let idx = next_idx.fetch_add(1, Ordering::Relaxed);
                    if idx >= num_slices {
                        break;
                    }
                    let slice = inputs[idx].lock().unwrap().take().unwrap();
                    let blocks =
                        encode_slice(slice, plans[idx], &source_remaps[idx], &name_remaps[idx]);
                    *outputs[idx].lock().unwrap() = Some(blocks);
                }
            });
            outputs
                .into_iter()
                .map(|slot| slot.into_inner().unwrap().unwrap())
                .collect()
        } else {
            non_empty
                .into_iter()
                .enumerate()
                .map(|(idx, slice)| {
                    encode_slice(slice, plans[idx], &source_remaps[idx], &name_remaps[idx])
                })
                .collect()
        };

        let mut prefix_blocks =
            Vec::with_capacity(1 + encoded_slices.iter().map(Vec::len).sum::<usize>());
        prefix_blocks.push(header);
        for mut slice_blocks in encoded_slices {
            prefix_blocks.append(&mut slice_blocks);
        }
        let sources_content = if self.source_file_content_map.is_empty() {
            Vec::new()
        } else {
            global_sources
                .iter()
                .map(|src| self.source_file_content_map.get(src).cloned().flatten())
                .collect()
        };
        let tail = ParallelV3Tail {
            emitted_sources: global_sources,
            emitted_names: global_names,
            sources_content,
            extensions: self.extensions.clone(),
            threads,
        };
        Some((prefix_blocks, tail))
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
        let mut actual = blocks.concat();
        tail.write_to(&mut actual).unwrap();
        assert!(expected.len() > 2 * 65_536);
        assert_eq!(actual, expected);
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
        let (a, b, c) = (long(0, 700_001), long(5, 1 << 18), long(9, 40));
        let empty = SourceContent::Text(JsString::from(""));
        for entries in [
            vec![Some(&a)],
            vec![None, Some(&a), None],
            vec![Some(&c), Some(&b), Some(&empty), Some(&a), None, Some(&c)],
        ] {
            let write = |threads| {
                let mut out = String::new();
                SourceMapGeneratorV3::write_sources_content_entries(
                    &mut JavaAppendable::new(&mut out, None),
                    &entries,
                    threads,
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
}
