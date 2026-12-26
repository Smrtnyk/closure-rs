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
//   src/com/google/debugging/sourcemap/SourceMapConsumerV3.java.

use crate::{
    base64_vlq::{Base64VLQ, CharIterator},
    file_position::FilePosition,
    proto::mapping::{OriginalMapping, Precision},
    source_map_consumer::SourceMapConsumer,
    source_map_generator_v3::{ExtensionValue, SourceMapGeneratorV3},
    source_map_object::SourceMapObject,
    source_map_object_parser::SourceMapObjectParser,
    source_map_parse_exception::SourceMapParseException as Error,
    source_map_section::SectionType,
    source_map_supplier::SourceMapSupplier,
    source_mapping::SourceMapping,
    source_mapping_reversable::SourceMappingReversable,
};
use closure_rhino::fast_hash::IndexMap;
use closure_rhino::js_string::JsString;
use std::sync::{Arc, OnceLock};
const UNMAPPED: i32 = -1;

/// Rust-only (performance divergence): stores `sourcesContent` either as UTF-16 `JsString`s (from
/// the Java/Gson path) or as UTF-8 `Arc<String>`s (from the direct UTF-8 input `.map` parser),
/// materializing UTF-16 lazily via `OnceLock` only if a caller requests UTF-16 `JsString`s.
enum SourcesContentStorage {
    Utf16(Vec<Option<JsString>>),
    Utf8 {
        utf8: Vec<Option<Arc<String>>>,
        utf16: OnceLock<Vec<Option<JsString>>>,
    },
}

impl SourcesContentStorage {
    fn as_utf16(&self) -> &[Option<JsString>] {
        match self {
            Self::Utf16(v) => v,
            Self::Utf8 { utf8, utf16 } => utf16.get_or_init(|| {
                utf8.iter()
                    .map(|opt| opt.as_ref().map(|s| JsString::from(s.as_str())))
                    .collect()
            }),
        }
    }

    fn as_utf8(&self) -> Option<&[Option<Arc<String>>]> {
        match self {
            Self::Utf8 { utf8, .. } => Some(utf8),
            Self::Utf16(_) => None,
        }
    }

    fn len(&self) -> usize {
        match self {
            Self::Utf16(v) => v.len(),
            Self::Utf8 { utf8, .. } => utf8.len(),
        }
    }
}

/// Rust-only (performance divergence): controls streaming input source-map parsing in
/// `SourceMapConsumerV3::parse` (`CLOSURE_RS_FAST_INPUT_SOURCEMAP=off|verify`, default on).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FastInputSourcemapMode {
    On,
    Off,
    Verify,
}

pub fn fast_input_sourcemap_mode() -> FastInputSourcemapMode {
    static MODE: std::sync::LazyLock<FastInputSourcemapMode> = std::sync::LazyLock::new(|| {
        match std::env::var("CLOSURE_RS_FAST_INPUT_SOURCEMAP").as_deref() {
            Ok("off") => FastInputSourcemapMode::Off,
            Ok("verify") => FastInputSourcemapMode::Verify,
            _ => FastInputSourcemapMode::On,
        }
    });
    *MODE
}

type ReverseSourceMapping = IndexMap<Option<JsString>, IndexMap<i32, Vec<OriginalMapping>>>;
#[derive(Default)]
pub struct SourceMapConsumerV3 {
    sources: Option<Vec<Option<JsString>>>,
    sources_content: Option<SourcesContentStorage>,
    names: Option<Vec<Option<JsString>>>,
    file: Option<JsString>,
    line_count: i32,
    mappings: Option<Mappings>,
    reverse_source_mapping: Option<ReverseSourceMapping>,
    source_root: Option<JsString>,
    extensions: IndexMap<JsString, ExtensionValue>,
}
/// Rust-only (performance divergence): the consumer keeps its file names and symbol names as pool
/// strings (Java keeps the parsed strings). Every mapping it returns copies a file name and maybe a
/// symbol name, and the compiler copies them again on the way into the output map; a pool string
/// is copied and dropped without a reference count, so that this costs no locked instruction (and
/// workers resolving mappings in parallel do not contend on one count). The strings are equal to
/// the parsed ones and hash the same; only their storage differs.
fn intern_all(strings: Vec<Option<JsString>>) -> Vec<Option<JsString>> {
    strings
        .into_iter()
        .map(|s| s.map(closure_rhino::rhino_string_pool::RhinoStringPool::add_or_get))
        .collect()
}
pub struct DefaultSourceMapSupplier;
impl SourceMapSupplier for DefaultSourceMapSupplier {
    // port: SourceMapConsumerV3.DefaultSourceMapSupplier#getSourceMap
    fn get_source_map(&self, _url: &JsString) -> Result<Option<JsString>, std::io::Error> {
        Ok(None)
    }
}
impl SourceMapConsumerV3 {
    // port: SourceMapConsumerV3#SourceMapConsumerV3
    pub fn new() -> Self {
        Self::default()
    }
    // port: SourceMapConsumerV3#parse(String)
    pub fn parse(&mut self, contents: impl Into<JsString>) -> Result<(), Error> {
        let contents = contents.into();
        let source_map_object = match fast_input_sourcemap_mode() {
            FastInputSourcemapMode::Off => SourceMapObjectParser::parse(contents)?,
            FastInputSourcemapMode::On => {
                match SourceMapObjectParser::parse_fast_for_consumer(&contents) {
                    Ok(obj) => obj,
                    Err(_) => SourceMapObjectParser::parse(contents)?,
                }
            }
            FastInputSourcemapMode::Verify => {
                let fast_res = SourceMapObjectParser::parse_fast_for_consumer(&contents);
                match fast_res {
                    Err(_) => SourceMapObjectParser::parse(contents)?,
                    Ok(fast_obj) => {
                        let gson_obj = SourceMapObjectParser::parse(contents).unwrap_or_else(|e| {
                            panic!(
                                "CLOSURE_RS_FAST_INPUT_SOURCEMAP=verify: fast parser succeeded where Gson failed: {}",
                                e.get_message()
                            )
                        });
                        let mut fast_consumer = Self::new();
                        let mut gson_consumer = Self::new();
                        let fast_parsed = fast_consumer.parse_object(fast_obj, None);
                        let gson_parsed = gson_consumer.parse_object(gson_obj, None);
                        return match (fast_parsed, gson_parsed) {
                            (Ok(()), Ok(())) => {
                                fast_consumer.assert_eq_for_verify(&gson_consumer);
                                *self = fast_consumer;
                                Ok(())
                            }
                            (Err(fe), Err(ge)) => {
                                assert_eq!(
                                    fe.get_message(),
                                    ge.get_message(),
                                    "CLOSURE_RS_FAST_INPUT_SOURCEMAP=verify: error message mismatch"
                                );
                                Err(fe)
                            }
                            (f, g) => panic!(
                                "CLOSURE_RS_FAST_INPUT_SOURCEMAP=verify: divergent parse_object results: fast={:?}, gson={:?}",
                                f.err().map(|e| e.get_message().to_string()),
                                g.err().map(|e| e.get_message().to_string()),
                            ),
                        };
                    }
                }
            }
        };
        self.parse_object(source_map_object, None)
    }
    /// Rust-only (performance divergence): direct UTF-8 fast path for on-disk UTF-8 `.map` files.
    /// Streams JSON directly over `text.as_bytes()`, decodes Base64-VLQ straight from bytes without
    /// copying `"mappings"`, interns ASCII `sources`/`names` without temporary UTF-16 buffers, and
    /// stores `"sourcesContent"` as UTF-8 `Arc<String>` (lazily converting to UTF-16 only if asked).
    /// Returns `false` on any non-canonical JSON, lone surrogate, `sections`, `x_*` extension,
    /// malformed VLQ, or error condition so the caller falls back to the exact Java/Gson path.
    pub fn parse_utf8_fast(&mut self, text: &str) -> bool {
        match fast_input_sourcemap_mode() {
            FastInputSourcemapMode::Off => false,
            FastInputSourcemapMode::On => self.parse_utf8_strict(text).is_ok(),
            FastInputSourcemapMode::Verify => {
                let mut fast_consumer = Self::new();
                if fast_consumer.parse_utf8_strict(text).is_err() {
                    return false;
                }
                let mut gson_consumer = Self::new();
                let gson_obj = SourceMapObjectParser::parse(JsString::from(text)).unwrap_or_else(
                    |e| {
                        panic!(
                            "CLOSURE_RS_FAST_INPUT_SOURCEMAP=verify: utf8 parser succeeded where Gson failed: {}",
                            e.get_message()
                        )
                    },
                );
                gson_consumer.parse_object(gson_obj, None).unwrap_or_else(|e| {
                    panic!(
                        "CLOSURE_RS_FAST_INPUT_SOURCEMAP=verify: utf8 parser succeeded where Gson parse_object failed: {}",
                        e.get_message()
                    )
                });
                fast_consumer.assert_eq_for_verify(&gson_consumer);
                *self = fast_consumer;
                true
            }
        }
    }

    fn parse_utf8_strict(&mut self, text: &str) -> Result<(), ()> {
        const BIT_VERSION: u16 = 1 << 0;
        const BIT_FILE: u16 = 1 << 1;
        const BIT_LINE_COUNT: u16 = 1 << 2;
        const BIT_MAPPINGS: u16 = 1 << 3;
        const BIT_SOURCE_ROOT: u16 = 1 << 4;
        const BIT_SOURCES: u16 = 1 << 5;
        const BIT_SOURCES_CONTENT: u16 = 1 << 6;
        const BIT_NAMES: u16 = 1 << 7;

        let mut lexer = Utf8JsonLexer::new(text);
        lexer.begin_object()?;
        let mut seen_mask: u16 = 0;
        let mut version: i32 = 0;
        let mut line_count: i32 = -1;
        let mut file: Option<JsString> = None;
        let mut source_root: Option<JsString> = None;
        let mut mappings_slice: Option<&[u8]> = None;
        let mut sources: Option<Vec<Option<JsString>>> = None;
        let mut sources_content: Option<Vec<Option<Arc<String>>>> = None;
        let mut names: Option<Vec<Option<JsString>>> = None;
        let mut scratch = String::new();

        while lexer.has_next() {
            let key = lexer.next_name_borrowed(&mut scratch)?;
            let bit = match key {
                "version" => {
                    version = lexer.next_int_strict()?;
                    BIT_VERSION
                }
                "file" => {
                    file = lexer.next_string_or_null_js(&mut scratch)?;
                    BIT_FILE
                }
                "lineCount" => {
                    line_count = lexer.next_int_strict()?;
                    BIT_LINE_COUNT
                }
                "mappings" => {
                    mappings_slice = lexer.next_unescaped_bytes_or_null()?;
                    BIT_MAPPINGS
                }
                "sourceRoot" => {
                    source_root = lexer.next_string_or_null_js(&mut scratch)?;
                    BIT_SOURCE_ROOT
                }
                "sources" => {
                    sources = lexer.read_interned_string_array(&mut scratch)?;
                    BIT_SOURCES
                }
                "sourcesContent" => {
                    sources_content = lexer.read_utf8_string_array()?;
                    BIT_SOURCES_CONTENT
                }
                "names" => {
                    names = lexer.read_interned_string_array(&mut scratch)?;
                    BIT_NAMES
                }
                "sections" => return Err(()),
                other if other.starts_with("x_") => return Err(()),
                _ => {
                    lexer.skip_value_strict()?;
                    0
                }
            };
            if bit != 0 {
                if seen_mask & bit != 0 {
                    return Err(());
                }
                seen_mask |= bit;
            }
            lexer.check_comma()?;
        }
        lexer.end_object()?;
        lexer.skip_whitespace();
        if lexer.pos < lexer.bytes.len() || seen_mask & BIT_VERSION == 0 {
            return Err(());
        }
        if version != 3 || file.as_ref().is_some_and(JsString::is_empty) {
            return Err(());
        }
        let sources_vec = sources.ok_or(())?;
        let mappings_bytes = mappings_slice.ok_or(())?;
        let use_compact =
            sources_vec.len() < 65535 && names.as_ref().is_none_or(|n| n.len() < 65535);
        let mut estimated_entries = if line_count >= 0 {
            line_count.checked_mul(2).ok_or(())?
        } else {
            1000
        };
        estimated_entries = estimated_entries.max((mappings_bytes.len() / 6) as i32);
        let mappings = if use_compact {
            build_mappings_from_bytes::<4>(
                mappings_bytes,
                line_count,
                estimated_entries,
                &sources_vec,
                names.as_deref(),
            )?
        } else {
            build_mappings_from_bytes::<5>(
                mappings_bytes,
                line_count,
                estimated_entries,
                &sources_vec,
                names.as_deref(),
            )?
        };
        self.file = file;
        self.line_count = line_count;
        self.source_root = source_root;
        self.sources = Some(sources_vec);
        self.sources_content = sources_content.map(|utf8| SourcesContentStorage::Utf8 {
            utf8,
            utf16: OnceLock::new(),
        });
        self.names = names;
        self.mappings = Some(mappings);
        self.extensions.clear();
        Ok(())
    }

    fn assert_eq_for_verify(&self, other: &Self) {
        assert_eq!(
            self.sources, other.sources,
            "CLOSURE_RS_FAST_INPUT_SOURCEMAP=verify: sources mismatch"
        );
        assert_eq!(
            self.get_original_sources_content(),
            other.get_original_sources_content(),
            "CLOSURE_RS_FAST_INPUT_SOURCEMAP=verify: sources_content mismatch"
        );
        assert_eq!(
            self.names, other.names,
            "CLOSURE_RS_FAST_INPUT_SOURCEMAP=verify: names mismatch"
        );
        assert_eq!(
            self.file, other.file,
            "CLOSURE_RS_FAST_INPUT_SOURCEMAP=verify: file mismatch"
        );
        assert_eq!(
            self.line_count, other.line_count,
            "CLOSURE_RS_FAST_INPUT_SOURCEMAP=verify: line_count mismatch"
        );
        assert_eq!(
            self.source_root, other.source_root,
            "CLOSURE_RS_FAST_INPUT_SOURCEMAP=verify: source_root mismatch"
        );
        assert_eq!(
            self.extensions, other.extensions,
            "CLOSURE_RS_FAST_INPUT_SOURCEMAP=verify: extensions mismatch"
        );
        assert_eq!(
            self.mappings, other.mappings,
            "CLOSURE_RS_FAST_INPUT_SOURCEMAP=verify: mappings mismatch"
        );
    }
    // port: SourceMapConsumerV3#parse(SourceMapObject,SourceMapSupplier)
    pub fn parse_object(
        &mut self,
        source_map_object: SourceMapObject,
        section_supplier: Option<&dyn SourceMapSupplier>,
    ) -> Result<(), Error> {
        if source_map_object.get_version() != 3 {
            return Err(Error::new(format!(
                "Unknown version: {}",
                source_map_object.get_version()
            )));
        }
        self.file = source_map_object.get_file();
        if self.file.as_ref().is_some_and(JsString::is_empty) {
            return Err(Error::new("File entry is empty"));
        }
        if source_map_object.get_sections().is_some() {
            self.parse_meta_map(source_map_object, section_supplier)?;
            return Ok(());
        }
        self.line_count = source_map_object.get_line_count();
        self.source_root = source_map_object.get_source_root();
        // Rust-only (performance divergence): the parsed object belongs to the consumer.
        self.sources = source_map_object.sources.map(intern_all);
        self.sources_content = source_map_object
            .sources_content
            .map(SourcesContentStorage::Utf16);
        self.names = source_map_object.names.map(intern_all);
        let sources = self.sources.as_ref().unwrap_or_else(|| panic!("java.lang.NullPointerException: Cannot read the array length because \"this.sources\" is null"));
        let use_compact_mappings =
            sources.len() < 65535 && self.names.as_ref().is_none_or(|names| names.len() < 65535);
        let mut estimated_entries = if self.line_count >= 0 {
            self.line_count.wrapping_mul(2)
        } else {
            1000
        };
        if let Some(mappings) = &source_map_object.mappings {
            estimated_entries = estimated_entries.max((mappings.length() / 6) as i32);
        }
        self.extensions.extend(source_map_object.extensions);
        let line_map = source_map_object.mappings.unwrap_or_else(|| panic!("java.lang.NullPointerException: Cannot invoke \"String.length()\" because \"content\" is null"));
        self.mappings = Some(
            MappingBuilder::new(
                line_map,
                self.line_count,
                use_compact_mappings,
                estimated_entries,
                sources,
                self.names.as_deref(),
            )
            .build()?,
        );
        Ok(())
    }
    // port: SourceMapConsumerV3#parseMetaMap
    fn parse_meta_map(
        &mut self,
        source_map_object: SourceMapObject,
        section_supplier: Option<&dyn SourceMapSupplier>,
    ) -> Result<(), Error> {
        // Reborrow the parameter so the replacement can use a local lifetime.
        let mut section_supplier = section_supplier;
        let default_source_map_supplier;
        if section_supplier.is_none() {
            default_source_map_supplier = DefaultSourceMapSupplier;
            section_supplier = Some(&default_source_map_supplier);
        }
        if source_map_object.get_line_count() >= 0
            || source_map_object.get_mappings().is_some()
            || source_map_object
                .get_sources()
                .as_ref()
                .is_some_and(|sources| !sources.is_empty())
            || source_map_object.get_names().is_some()
        {
            return Err(Error::new("Invalid map format"));
        }
        let mut generator = SourceMapGeneratorV3::new();
        for section in source_map_object.get_sections().as_ref().unwrap() {
            let mut map_section_contents = Some(section.get_section_value().clone());
            if section.get_section_type() == SectionType::URL {
                map_section_contents = section_supplier
                    .unwrap()
                    .get_source_map(section.get_section_value())
                    .map_err(|ex| Error::new(format!("IO exception: java.io.IOException: {ex}")))?;
            }
            if map_section_contents.is_none() {
                return Err(Error::new(
                    JsString::from("Unable to retrieve: ").concat(section.get_section_value()),
                ));
            }
            generator.merge_map_section(
                section.get_line(),
                section.get_column(),
                map_section_contents.unwrap(),
            )?;
        }
        let mut sb = String::new();
        let contents = generator
            .append_to(&mut sb, source_map_object.get_file())
            .unwrap();
        self.parse(contents)
    }
    // port: SourceMapConsumerV3#getMappingForLine
    pub fn get_mapping_for_line(&self, line_number: i32, column: i32) -> Option<OriginalMapping> {
        self.get_entry_for_line(line_number, column)
            .map(|entry| entry.to_original_mapping())
    }
    /// Rust-only (performance divergence): what `get_mapping_for_line` finds, as the fields of the
    /// mapping it builds (with the same exceptions), for a caller that builds its own mapping from
    /// them.
    pub fn get_entry_for_line(&self, line_number: i32, column: i32) -> Option<MappingEntry<'_>> {
        let line_number = line_number.wrapping_sub(1);
        let column = column.wrapping_sub(1);
        let m = self.mappings.as_ref().unwrap();
        if line_number < 0 || line_number >= m.get_parsed_line_count() {
            return None;
        }
        let start = m.get_line_start(line_number);
        let end = m.get_line_start(line_number + 1);
        if start == end {
            return self.get_previous_mapping(line_number);
        }
        if m.get_generated_column(start) > column {
            return self.get_previous_mapping(line_number);
        }
        let index = self.search(column, start, end - m.get_entry_size());
        assert!(
            index >= 0,
            "java.lang.IllegalStateException: unexpected:{index}"
        );
        self.get_original_mapping_for_entry(index, Precision::EXACT)
    }
    // port: SourceMapConsumerV3#getOriginalSources
    pub fn get_original_sources(&self) -> &[Option<JsString>] {
        self.sources
            .as_deref()
            .unwrap_or_else(|| panic!("java.lang.NullPointerException"))
    }
    // port: SourceMapConsumerV3#getOriginalSourcesContent
    pub fn get_original_sources_content(&self) -> Option<&[Option<JsString>]> {
        self.sources_content
            .as_ref()
            .map(SourcesContentStorage::as_utf16)
    }
    /// Rust-only (performance divergence): returns the UTF-8 `sourcesContent` array directly when
    /// parsed via the direct UTF-8 fast path, avoiding UTF-16 materialization.
    pub fn get_original_sources_content_utf8(&self) -> Option<&[Option<Arc<String>>]> {
        self.sources_content
            .as_ref()
            .and_then(SourcesContentStorage::as_utf8)
    }
    /// Rust-only (performance divergence): number of `sourcesContent` entries without forcing
    /// lazy UTF-16 conversion.
    pub fn get_original_sources_content_len(&self) -> Option<usize> {
        self.sources_content
            .as_ref()
            .map(SourcesContentStorage::len)
    }
    // port: SourceMapConsumerV3#getOriginalNames
    pub fn get_original_names(&self) -> &[Option<JsString>] {
        self.names
            .as_deref()
            .unwrap_or_else(|| panic!("java.lang.NullPointerException"))
    }
    // port: SourceMapConsumerV3#getFile
    pub fn get_file(&self) -> Option<JsString> {
        self.file.clone()
    }
    // port: SourceMapConsumerV3#getLineCount
    pub fn get_line_count(&self) -> i32 {
        self.line_count
    }
    // port: SourceMapConsumerV3#getSourceRoot
    pub fn get_source_root(&self) -> Option<JsString> {
        self.source_root.clone()
    }
    // port: SourceMapConsumerV3#getExtensions
    pub fn get_extensions(&self) -> &IndexMap<JsString, ExtensionValue> {
        &self.extensions
    }
    // Preserve the Java statement order.
    #[allow(clippy::unnecessary_unwrap)]
    // port: SourceMapConsumerV3#getReverseMapping
    pub fn get_reverse_mapping(
        &mut self,
        original_file: Option<JsString>,
        line: i32,
        _column: i32,
    ) -> &[OriginalMapping] {
        if self.reverse_source_mapping.is_none() {
            self.create_reverse_mapping();
        }
        let source_line_to_collection_map = self
            .reverse_source_mapping
            .as_ref()
            .unwrap()
            .get(&original_file);
        if source_line_to_collection_map.is_none() {
            &[]
        } else {
            let mappings = source_line_to_collection_map.unwrap().get(&line);
            if mappings.is_none() {
                &[]
            } else {
                mappings.unwrap()
            }
        }
    }
    // port: SourceMapConsumerV3#search
    fn search(&self, target: i32, start: i32, end: i32) -> i32 {
        let m = self.mappings.as_ref().unwrap();
        let entries = &m.flat_entries;
        // Rust-only (performance divergence): operate on entry indices with shift-by-1 midpoint
        // (`lo + ((hi - lo) >> 1)`) instead of dividing by `entry_size * 2` on every iteration,
        // preserving the exact midpoint sequence (including when duplicate columns exist).
        if m.entry_size == 4 {
            let mut lo = (start as usize) >> 2;
            let mut hi = (end as usize) >> 2;
            loop {
                let mid = lo + ((hi - lo) >> 1);
                let col = entries[mid << 2];
                let compare = col.wrapping_sub(target);
                if compare == 0 {
                    return (mid << 2) as i32;
                } else if compare < 0 {
                    lo = mid + 1;
                    if lo > hi {
                        return (hi << 2) as i32;
                    }
                } else {
                    if mid == 0 || mid - 1 < lo {
                        return ((mid as i32) - 1) * 4;
                    }
                    hi = mid - 1;
                }
            }
        }
        let entry_size = m.entry_size;
        let mut lo = start / entry_size;
        let mut hi = end / entry_size;
        loop {
            let mid = lo + ((hi - lo) >> 1);
            let idx = mid * entry_size;
            let compare = m.get_generated_column(idx).wrapping_sub(target);
            if compare == 0 {
                return idx;
            } else if compare < 0 {
                lo = mid + 1;
                if lo > hi {
                    return hi * entry_size;
                }
            } else {
                hi = mid - 1;
                if hi < lo {
                    return hi * entry_size;
                }
            }
        }
    }
    // port: SourceMapConsumerV3#getPreviousMapping
    fn get_previous_mapping(&self, mut line_number: i32) -> Option<MappingEntry<'_>> {
        let mappings = self.mappings.as_ref().unwrap();
        loop {
            if line_number == 0 {
                return None;
            }
            line_number -= 1;
            if mappings.get_line_start(line_number) != mappings.get_line_start(line_number + 1) {
                break;
            }
        }
        let index = mappings.get_line_start(line_number + 1) - mappings.get_entry_size();
        self.get_original_mapping_for_entry(index, Precision::APPROXIMATE_LINE)
    }
    // port: SourceMapConsumerV3#getOriginalMappingForEntry
    // (the fields of the mapping; `MappingEntry::to_original_mapping` builds it.)
    fn get_original_mapping_for_entry(
        &self,
        index: i32,
        precision: Precision,
    ) -> Option<MappingEntry<'_>> {
        let mappings = self.mappings.as_ref().unwrap();
        let source_file_id = mappings.get_source_file_id(index);
        if source_file_id == UNMAPPED {
            None
        } else {
            let original_file = array_get(self.sources.as_ref().unwrap(), source_file_id)
                .as_ref()
                .unwrap_or_else(|| panic!("java.lang.NullPointerException"));
            let name_id = mappings.get_name_id(index);
            let identifier = (name_id != UNMAPPED).then(|| {
                array_get(self.names.as_ref().unwrap(), name_id)
                    .as_ref()
                    .unwrap_or_else(|| panic!("java.lang.NullPointerException"))
            });
            Some(MappingEntry {
                original_file,
                source_index: source_file_id as usize,
                line_number: mappings.get_source_line(index).wrapping_add(1),
                column_position: mappings.get_source_column(index).wrapping_add(1),
                identifier,
                precision,
            })
        }
    }
    // Preserve the Java statement order.
    #[allow(clippy::unwrap_or_default)]
    // port: SourceMapConsumerV3#createReverseMapping
    fn create_reverse_mapping(&mut self) {
        self.reverse_source_mapping = Some(IndexMap::<_, _>::default());
        let mappings = self.mappings.as_ref().unwrap();
        for target_line in 0..mappings.get_parsed_line_count() {
            let start = mappings.get_line_start(target_line);
            let end = mappings.get_line_start(target_line + 1);
            let mut i = start;
            while i < end {
                let source_file_id = mappings.get_source_file_id(i);
                let source_line = mappings.get_source_line(i);
                if source_file_id != UNMAPPED && source_line != UNMAPPED {
                    let original_file =
                        array_get(self.sources.as_ref().unwrap(), source_file_id).clone();
                    let line_to_collection_map = self
                        .reverse_source_mapping
                        .as_mut()
                        .unwrap()
                        .entry(original_file)
                        .or_insert_with(IndexMap::<_, _>::default);
                    if !line_to_collection_map.contains_key(&source_line) {
                        line_to_collection_map.insert(source_line, Vec::with_capacity(1));
                    }
                    let mappings_line = line_to_collection_map.get_mut(&source_line).unwrap();
                    let mut builder = OriginalMapping::new_builder();
                    builder
                        .set_line_number(target_line)
                        .set_column_position(mappings.get_generated_column(i));
                    mappings_line.push(builder.build());
                }
                i += mappings.get_entry_size();
            }
        }
    }
    // port: SourceMapConsumerV3#visitMappings
    pub fn visit_mappings(&self, visitor: &mut dyn EntryVisitor) {
        let mut pending = false;
        let mut source_name = None;
        let mut symbol_name = None;
        let mut source_start_position = None;
        let mut start_position: Option<FilePosition> = None;
        let mappings = self.mappings.as_ref().unwrap();
        for i in 0..mappings.get_parsed_line_count() {
            let start = mappings.get_line_start(i);
            let end = mappings.get_line_start(i + 1);
            if start != end {
                let mut j = start;
                while j < end {
                    if pending {
                        let end_position = FilePosition::new(i, mappings.get_generated_column(j));
                        visitor.visit(
                            source_name,
                            symbol_name,
                            source_start_position.unwrap(),
                            start_position.unwrap(),
                            end_position,
                        );
                        pending = false;
                    }
                    let source_file_id = mappings.get_source_file_id(j);
                    if source_file_id != UNMAPPED {
                        pending = true;
                        source_name =
                            array_get(self.sources.as_ref().unwrap(), source_file_id).as_ref();
                        let name_id = mappings.get_name_id(j);
                        symbol_name = if name_id != UNMAPPED {
                            array_get(self.names.as_ref().unwrap(), name_id).as_ref()
                        } else {
                            None
                        };
                        source_start_position = Some(FilePosition::new(
                            mappings.get_source_line(j),
                            mappings.get_source_column(j),
                        ));
                        start_position =
                            Some(FilePosition::new(i, mappings.get_generated_column(j)));
                    }
                    j += mappings.get_entry_size();
                }
            }
        }
        if pending {
            let start_position = start_position.unwrap();
            let end_position = FilePosition::new(
                start_position.get_line(),
                start_position.get_column().wrapping_add(1),
            );
            visitor.visit(
                source_name,
                symbol_name,
                source_start_position.unwrap(),
                start_position,
                end_position,
            );
        }
    }
}

/// Rust-only (performance divergence): the fields of the mapping that
/// `SourceMapConsumerV3::get_mapping_for_line` returns, read from the map in place.
#[derive(Clone, Copy, Debug)]
pub struct MappingEntry<'a> {
    pub original_file: &'a JsString,
    /// The index of `original_file` in the map's sources.
    pub source_index: usize,
    pub line_number: i32,
    pub column_position: i32,
    pub identifier: Option<&'a JsString>,
    pub precision: Precision,
}
impl MappingEntry<'_> {
    /// The mapping `get_mapping_for_line` returns (`getOriginalMappingForEntry`'s builder calls).
    pub fn to_original_mapping(&self) -> OriginalMapping {
        let mut x = OriginalMapping::new_builder();
        x.set_original_file(self.original_file.clone())
            .set_line_number(self.line_number)
            .set_column_position(self.column_position)
            .set_precision(self.precision);
        if let Some(identifier) = self.identifier {
            x.set_identifier(identifier.clone());
        }
        x.finish()
    }
}

pub trait EntryVisitor {
    // port: SourceMapConsumerV3.EntryVisitor#visit
    fn visit(
        &mut self,
        source_name: Option<&JsString>,
        symbol_name: Option<&JsString>,
        source_start_position: FilePosition,
        start_position: FilePosition,
        end_position: FilePosition,
    );
}
impl<F: FnMut(Option<&JsString>, Option<&JsString>, FilePosition, FilePosition, FilePosition)>
    EntryVisitor for F
{
    // Rust closure adapter.
    fn visit(
        &mut self,
        s: Option<&JsString>,
        n: Option<&JsString>,
        o: FilePosition,
        b: FilePosition,
        e: FilePosition,
    ) {
        self(s, n, o, b, e)
    }
}
impl SourceMapping for SourceMapConsumerV3 {
    // Rust trait dispatch to the single Java method body.
    fn get_mapping_for_line(&self, l: i32, c: i32) -> Option<OriginalMapping> {
        self.get_mapping_for_line(l, c)
    }
}
impl SourceMapConsumer for SourceMapConsumerV3 {
    // Rust trait dispatch to the single Java method body.
    fn parse(&mut self, c: &JsString) -> Result<(), Error> {
        self.parse(c)
    }
}
impl SourceMappingReversable for SourceMapConsumerV3 {
    // Rust trait dispatch to the single Java method body.
    fn get_original_sources(&self) -> &[Option<JsString>] {
        self.get_original_sources()
    }
    // Rust trait dispatch to the single Java method body.
    fn get_reverse_mapping(&mut self, s: Option<&JsString>, l: i32, c: i32) -> &[OriginalMapping] {
        self.get_reverse_mapping(s.cloned(), l, c)
    }
}
// Trivial array access bridge preserving Java exception text.
fn array_get<T>(array: &[T], index: i32) -> &T {
    array.get(index as usize).unwrap_or_else(|| {
        panic!(
            "java.lang.ArrayIndexOutOfBoundsException: Index {index} out of bounds for length {}",
            array.len()
        )
    })
}
pub struct StringCharIterator {
    content: JsString,
    length: usize,
    current: usize,
}
impl StringCharIterator {
    // port: SourceMapConsumerV3.StringCharIterator#StringCharIterator
    pub fn new(content: impl Into<JsString>) -> Self {
        let content = content.into();
        let length = content.length();
        Self {
            content,
            length,
            current: 0,
        }
    }
    // port: SourceMapConsumerV3.StringCharIterator#peek
    #[allow(dead_code)] // MappingBuilder reads the mappings' units directly.
    fn peek(&self) -> u16 {
        self.content.char_at(self.current)
    }
}
impl CharIterator for StringCharIterator {
    // port: SourceMapConsumerV3.StringCharIterator#next
    fn next(&mut self) -> u16 {
        let index = self.current;
        self.current += 1;
        *self.content.as_units().get(index).unwrap_or_else(||panic!("java.lang.StringIndexOutOfBoundsException: Index {index} out of bounds for length {}",self.content.length()))
    }
    // port: SourceMapConsumerV3.StringCharIterator#hasNext
    fn has_next(&self) -> bool {
        self.current < self.length
    }
}
#[derive(Debug, PartialEq, Eq)]
struct Mappings {
    flat_entries: Vec<i32>,
    line_start: Vec<i32>,
    line_count: i32,
    entry_size: i32,
}
impl Mappings {
    // port: SourceMapConsumerV3.Mappings#Mappings
    fn new(flat_entries: Vec<i32>, line_start: Vec<i32>, line_count: i32, entry_size: i32) -> Self {
        Self {
            flat_entries,
            line_start,
            line_count,
            entry_size,
        }
    }
    // port: SourceMapConsumerV3.Mappings#getEntrySize
    fn get_entry_size(&self) -> i32 {
        self.entry_size
    }
    // port: SourceMapConsumerV3.Mappings#getGeneratedColumn
    fn get_generated_column(&self, index: i32) -> i32 {
        *array_get(&self.flat_entries, index)
    }
    // port: SourceMapConsumerV3.Mappings#getSourceFileId
    fn get_source_file_id(&self, index: i32) -> i32 {
        if self.entry_size == 4 {
            return unpack_id(*array_get(&self.flat_entries, index + 3) >> 16);
        }
        *array_get(&self.flat_entries, index + 3)
    }
    // port: SourceMapConsumerV3.Mappings#getSourceLine
    fn get_source_line(&self, index: i32) -> i32 {
        *array_get(&self.flat_entries, index + 1)
    }
    // port: SourceMapConsumerV3.Mappings#getSourceColumn
    fn get_source_column(&self, index: i32) -> i32 {
        *array_get(&self.flat_entries, index + 2)
    }
    // port: SourceMapConsumerV3.Mappings#getNameId
    fn get_name_id(&self, index: i32) -> i32 {
        if self.entry_size == 4 {
            return unpack_id(*array_get(&self.flat_entries, index + 3));
        }
        *array_get(&self.flat_entries, index + 4)
    }
    // port: SourceMapConsumerV3.Mappings#getParsedLineCount
    fn get_parsed_line_count(&self) -> i32 {
        self.line_count
    }
    // port: SourceMapConsumerV3.Mappings#getLineStart
    fn get_line_start(&self, line: i32) -> i32 {
        *array_get(&self.line_start, line)
    }
}
fn unpack_id(id: i32) -> i32 {
    match id & 0xffff {
        0xffff => UNMAPPED,
        other => other,
    }
}

struct MappingBuilder<'a> {
    /// Java's `StringCharIterator` over the mappings; `build_entries` reads its units directly.
    content: JsString,
    flat_entries: Vec<i32>,
    line_start: Vec<i32>,
    line_count: i32,
    entry_size: i32,
    line: i32,
    previous_col: i32,
    previous_src_id: i32,
    previous_src_line: i32,
    previous_src_column: i32,
    previous_name_id: i32,
    // Borrowed fields of Java's enclosing SourceMapConsumerV3.
    sources: &'a [Option<JsString>],
    names: Option<&'a [Option<JsString>]>,
}
impl<'a> MappingBuilder<'a> {
    const MAX_ENTRY_VALUES: usize = 5;
    // port: SourceMapConsumerV3.MappingBuilder#MappingBuilder
    fn new(
        line_map: JsString,
        line_count: i32,
        use_compact_mappings: bool,
        estimated_entries: i32,
        sources: &'a [Option<JsString>],
        names: Option<&'a [Option<JsString>]>,
    ) -> Self {
        let content = line_map;
        let entry_size = if use_compact_mappings { 4 } else { 5 };
        let length = estimated_entries.wrapping_mul(entry_size);
        if length < 0 {
            panic!("java.lang.NegativeArraySizeException: {length}");
        }
        // Entries are appended in order. Keep Java's capacity estimate without filling
        // unused slots, and retain its zero-length array write exception in set_entry.
        let flat_entries = Vec::with_capacity(length as usize);
        let estimated_lines = if line_count >= 0 { line_count } else { 1000 };
        let length = estimated_lines.wrapping_add(1);
        if length < 0 {
            panic!("java.lang.NegativeArraySizeException: {length}");
        }
        let line_start = vec![0; length as usize];
        Self {
            content,
            line_count,
            entry_size,
            flat_entries,
            line_start,
            line: 0,
            previous_col: 0,
            previous_src_id: 0,
            previous_src_line: 0,
            previous_src_column: 0,
            previous_name_id: 0,
            sources,
            names,
        }
    }
    // port: SourceMapConsumerV3.MappingBuilder#build
    fn build(self) -> Result<Mappings, Error> {
        if self.entry_size == 4 {
            self.build_entries::<4>()
        } else {
            self.build_entries::<5>()
        }
    }

    // Rust-only (performance divergence): the compact or wide record layout is fixed for a
    // whole map. Read each relative entry, validate it, and append its absolute fields once.
    // The mappings are read as a slice of units with an index (Java: `StringCharIterator`, whose
    // `hasNext`/`peek` are the bounds tests below; `Base64VLQ::decode_units` reads past the end
    // with the iterator's exception).
    // port: SourceMapConsumerV3.MappingBuilder#tryConsumeToken
    // port: SourceMapConsumerV3.MappingBuilder#entryComplete
    // port: SourceMapConsumerV3.MappingBuilder#nextValue
    fn build_entries<const WIDTH: usize>(mut self) -> Result<Mappings, Error> {
        const SEMICOLON: u16 = b';' as u16;
        const COMMA: u16 = b',' as u16;
        let content = self.content.clone();
        let units = content.as_units();
        let mut i = 0;
        let mut temp = [0; Self::MAX_ENTRY_VALUES];
        let mut entries_count = 0;
        let mut lines_count = 0;
        self.set_line_start(0, 0);
        while let Some(&c) = units.get(i) {
            if c == SEMICOLON {
                i += 1;
                lines_count += 1;
                self.set_line_start(lines_count, entries_count);
                self.line += 1;
                self.previous_col = 0;
            } else {
                let mut entry_values = 0;
                while units.get(i).is_some_and(|&c| c != SEMICOLON && c != COMMA) {
                    let value = Base64VLQ::decode_units(units, &mut i);
                    *array_get_mut(&mut temp, entry_values) = value;
                    entry_values += 1;
                }
                self.set_entry::<WIDTH>(&temp[..entry_values as usize])?;
                entries_count += WIDTH as i32;
                if units.get(i) == Some(&COMMA) {
                    i += 1;
                }
            }
        }
        if entries_count > self.get_line_start(lines_count) {
            lines_count += 1;
            self.set_line_start(lines_count, entries_count);
        }
        self.trim(entries_count, lines_count);
        Ok(Mappings::new(
            self.flat_entries,
            self.line_start,
            self.line_count,
            self.entry_size,
        ))
    }
    // port: SourceMapConsumerV3.MappingBuilder#getLineStart
    fn get_line_start(&self, line: i32) -> i32 {
        *array_get(&self.line_start, line)
    }
    // port: SourceMapConsumerV3.MappingBuilder#setLineStart
    fn set_line_start(&mut self, line: i32, entries_count: i32) {
        if line >= self.line_start.len() as i32 {
            self.line_start.resize(self.line_start.len() * 2, 0);
        }
        *array_get_mut(&mut self.line_start, line) = entries_count;
    }
    // port: SourceMapConsumerV3.MappingBuilder#setEntry
    // port: SourceMapConsumerV3.MappingBuilder#setEntryCompact
    // port: SourceMapConsumerV3.MappingBuilder#setEntryNormal
    // port: SourceMapConsumerV3.MappingBuilder#getGeneratedColumn
    // port: SourceMapConsumerV3.MappingBuilder#getSourceLine
    // port: SourceMapConsumerV3.MappingBuilder#getSourceColumn
    // port: SourceMapConsumerV3.MappingBuilder#getSourceFileId
    // port: SourceMapConsumerV3.MappingBuilder#getNameId
    fn set_entry<const WIDTH: usize>(&mut self, values: &[i32]) -> Result<(), Error> {
        let mut source = UNMAPPED;
        let mut name = UNMAPPED;
        let mut line = UNMAPPED;
        let mut column = UNMAPPED;
        match values {
            [_] => {}
            [_, ds, dl, dc, rest @ ..] => {
                source = self.previous_src_id.wrapping_add(*ds);
                line = self.previous_src_line.wrapping_add(*dl);
                column = self.previous_src_column.wrapping_add(*dc);
                if let [dn] = rest {
                    name = self.previous_name_id.wrapping_add(*dn);
                }
            }
            _ => {
                return Err(Error::new(format!(
                    "Unexpected number of values for entry:{}",
                    values.len()
                )));
            }
        }
        self.previous_col = self.previous_col.wrapping_add(values[0]);
        if self.flat_entries.capacity() == 0 {
            // Java doubles this zero-length array and then tries to write its first slot.
            panic!("java.lang.ArrayIndexOutOfBoundsException: Index 0 out of bounds for length 0");
        }
        if WIDTH == 4 {
            let packed = source.wrapping_shl(16) | (name & 0xffff);
            self.flat_entries
                .extend_from_slice(&[self.previous_col, line, column, packed]);
            // Subsequent deltas use the *unpacked* IDs, including the 0xffff sentinel.
            source = unpack_id(source);
            name = unpack_id(name);
        } else {
            self.flat_entries
                .extend_from_slice(&[self.previous_col, line, column, source, name]);
        }
        self.validate_entry(source, name);
        if values.len() >= 4 {
            self.previous_src_id = source;
            self.previous_src_line = line;
            self.previous_src_column = column;
        }
        if values.len() == 5 {
            self.previous_name_id = name;
        }
        Ok(())
    }
    // port: SourceMapConsumerV3.MappingBuilder#validateEntry
    fn validate_entry(&self, source_file_id: i32, name_id: i32) {
        let line = self.line;
        assert!(
            self.line_count < 0 || line < self.line_count,
            "java.lang.IllegalStateException: line={line}, lineCount={}",
            self.line_count
        );
        assert!(
            source_file_id == UNMAPPED || source_file_id < self.sources.len() as i32,
            "java.lang.IllegalStateException"
        );
        assert!(name_id == UNMAPPED || name_id < self.names.unwrap_or_else(|| panic!("java.lang.NullPointerException: Cannot read the array length because \"this.this$0.names\" is null")).len() as i32, "java.lang.IllegalStateException");
    }
    // port: SourceMapConsumerV3.MappingBuilder#trim
    fn trim(&mut self, entries_count: i32, lines_count: i32) {
        if self.flat_entries.len() > entries_count as usize {
            self.flat_entries.truncate(entries_count as usize);
        }
        if self.line_start.len() > lines_count as usize + 1 {
            self.line_start.truncate(lines_count as usize + 1);
        }
        self.line_count = lines_count;
    }
}
// Trivial mutable array access bridge preserving Java exception text.
fn array_get_mut<T>(array: &mut [T], index: i32) -> &mut T {
    let length = array.len();
    array.get_mut(index as usize).unwrap_or_else(|| panic!("java.lang.ArrayIndexOutOfBoundsException: Index {index} out of bounds for length {length}"))
}

#[inline(always)]
fn hex_digit_byte(b: u8) -> Option<u16> {
    match b {
        b'0'..=b'9' => Some(u16::from(b - b'0')),
        b'A'..=b'F' => Some(u16::from(b - b'A' + 10)),
        b'a'..=b'f' => Some(u16::from(b - b'a' + 10)),
        _ => None,
    }
}

/// Rust-only (performance divergence): direct UTF-8 byte-stream strict JSON lexer for
/// `SourceMapConsumerV3::parse_utf8_strict`. Any non-canonical JSON, lone surrogate, or edge case
/// returns `Err(())` so `SourceMapInput` falls back cleanly to the UTF-16/Gson path.
struct Utf8JsonLexer<'a> {
    text: &'a str,
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Utf8JsonLexer<'a> {
    fn new(text: &'a str) -> Self {
        Self {
            text,
            bytes: text.as_bytes(),
            pos: 0,
        }
    }

    #[inline]
    fn skip_whitespace(&mut self) {
        let bytes = self.bytes;
        let mut pos = self.pos;
        let len = bytes.len();
        while pos < len && matches!(bytes[pos], b' ' | b'\t' | b'\n' | b'\r') {
            pos += 1;
        }
        self.pos = pos;
    }

    #[inline]
    fn has_next(&mut self) -> bool {
        self.skip_whitespace();
        self.pos < self.bytes.len() && !matches!(self.bytes[self.pos], b']' | b'}')
    }

    #[inline]
    fn begin_object(&mut self) -> Result<(), ()> {
        self.skip_whitespace();
        if self.bytes.get(self.pos) == Some(&b'{') {
            self.pos += 1;
            Ok(())
        } else {
            Err(())
        }
    }

    #[inline]
    fn end_object(&mut self) -> Result<(), ()> {
        self.skip_whitespace();
        if self.bytes.get(self.pos) == Some(&b'}') {
            self.pos += 1;
            Ok(())
        } else {
            Err(())
        }
    }

    #[inline]
    fn begin_array(&mut self) -> Result<(), ()> {
        self.skip_whitespace();
        if self.bytes.get(self.pos) == Some(&b'[') {
            self.pos += 1;
            Ok(())
        } else {
            Err(())
        }
    }

    #[inline]
    fn end_array(&mut self) -> Result<(), ()> {
        self.skip_whitespace();
        if self.bytes.get(self.pos) == Some(&b']') {
            self.pos += 1;
            Ok(())
        } else {
            Err(())
        }
    }

    #[inline]
    fn check_comma(&mut self) -> Result<(), ()> {
        self.skip_whitespace();
        let has_comma = if self.bytes.get(self.pos) == Some(&b',') {
            self.pos += 1;
            true
        } else {
            false
        };
        let more = self.has_next();
        if has_comma != more {
            return Err(());
        }
        Ok(())
    }

    #[inline]
    fn starts_with(&self, lit: &[u8]) -> bool {
        self.bytes
            .get(self.pos..self.pos + lit.len())
            .is_some_and(|s| s == lit)
    }

    /// Scans a JSON string at `self.pos`. If it contains no `\` escapes, returns `Ok(None)` and
    /// sets `range` to the unescaped byte slice in `self.text`. Otherwise unescapes directly into
    /// `out` (clearing it first) and returns `Ok(Some(()))`. Rejects unescaped control chars
    /// (`< 0x20`) and lone UTF-16 surrogates (`\uD800..=\uDFFF` without valid pair).
    fn scan_string_into(&mut self, out: &mut String) -> Result<Option<(usize, usize)>, ()> {
        self.skip_whitespace();
        let bytes = self.bytes;
        let len = bytes.len();
        if self.pos >= len || bytes[self.pos] != b'"' {
            return Err(());
        }
        let start = self.pos + 1;
        let mut pos = start;
        // Fast path: scan for `"`, `\`, or `< 0x20`.
        while pos < len {
            let b = bytes[pos];
            if b == b'"' {
                self.pos = pos + 1;
                return Ok(Some((start, pos)));
            }
            if b == b'\\' {
                break;
            }
            if b < 0x20 {
                return Err(());
            }
            pos += 1;
        }
        if pos >= len {
            return Err(());
        }
        // Slow path: string contains at least one escape at `pos`.
        out.clear();
        out.push_str(&self.text[start..pos]);
        self.unescape_rest(pos, out)?;
        Ok(None)
    }

    /// Single-pass UTF-8 JSON unescaper starting at the first `\` at `pos`.
    fn unescape_rest(&mut self, mut pos: usize, out: &mut String) -> Result<(), ()> {
        let bytes = self.bytes;
        let len = bytes.len();
        loop {
            // `bytes[pos] == b'\\'`
            pos += 1;
            if pos >= len {
                return Err(());
            }
            match bytes[pos] {
                b'"' => {
                    out.push('"');
                    pos += 1;
                }
                b'\\' => {
                    out.push('\\');
                    pos += 1;
                }
                b'/' => {
                    out.push('/');
                    pos += 1;
                }
                b'b' => {
                    out.push('\x08');
                    pos += 1;
                }
                b'f' => {
                    out.push('\x0c');
                    pos += 1;
                }
                b'n' => {
                    out.push('\n');
                    pos += 1;
                }
                b'r' => {
                    out.push('\r');
                    pos += 1;
                }
                b't' => {
                    out.push('\t');
                    pos += 1;
                }
                b'u' => {
                    if pos + 4 >= len {
                        return Err(());
                    }
                    let u = (hex_digit_byte(bytes[pos + 1]).ok_or(())? << 12)
                        | (hex_digit_byte(bytes[pos + 2]).ok_or(())? << 8)
                        | (hex_digit_byte(bytes[pos + 3]).ok_or(())? << 4)
                        | hex_digit_byte(bytes[pos + 4]).ok_or(())?;
                    pos += 5;
                    if (0xd800..=0xdbff).contains(&u) {
                        // Must be paired with a following `\uDC00..=\uDFFF` low surrogate.
                        if pos + 5 >= len || bytes[pos] != b'\\' || bytes[pos + 1] != b'u' {
                            return Err(());
                        }
                        let low = (hex_digit_byte(bytes[pos + 2]).ok_or(())? << 12)
                            | (hex_digit_byte(bytes[pos + 3]).ok_or(())? << 8)
                            | (hex_digit_byte(bytes[pos + 4]).ok_or(())? << 4)
                            | hex_digit_byte(bytes[pos + 5]).ok_or(())?;
                        if !(0xdc00..=0xdfff).contains(&low) {
                            return Err(());
                        }
                        pos += 6;
                        let cp = 0x10000 + (u32::from(u - 0xd800) << 10) + u32::from(low - 0xdc00);
                        out.push(char::from_u32(cp).ok_or(())?);
                    } else if (0xdc00..=0xdfff).contains(&u) {
                        return Err(());
                    } else {
                        out.push(char::from_u32(u32::from(u)).ok_or(())?);
                    }
                }
                _ => return Err(()),
            }
            let chunk_start = pos;
            while pos < len {
                let b = bytes[pos];
                if b == b'"' {
                    if pos > chunk_start {
                        out.push_str(&self.text[chunk_start..pos]);
                    }
                    self.pos = pos + 1;
                    return Ok(());
                }
                if b == b'\\' {
                    if pos > chunk_start {
                        out.push_str(&self.text[chunk_start..pos]);
                    }
                    break;
                }
                if b < 0x20 {
                    return Err(());
                }
                pos += 1;
            }
            if pos >= len {
                return Err(());
            }
        }
    }

    fn next_name_borrowed<'b>(&mut self, scratch: &'b mut String) -> Result<&'b str, ()>
    where
        'a: 'b,
    {
        let slice = match self.scan_string_into(scratch)? {
            Some((s, e)) => &self.text[s..e],
            None => scratch.as_str(),
        };
        self.skip_whitespace();
        if self.bytes.get(self.pos) == Some(&b':') {
            self.pos += 1;
            Ok(slice)
        } else {
            Err(())
        }
    }

    fn next_string_or_null_js(&mut self, scratch: &mut String) -> Result<Option<JsString>, ()> {
        self.skip_whitespace();
        if self.starts_with(b"null") {
            self.pos += 4;
            return Ok(None);
        }
        let s = match self.scan_string_into(scratch)? {
            Some((s, e)) => &self.text[s..e],
            None => scratch.as_str(),
        };
        Ok(Some(JsString::from(s)))
    }

    fn next_unescaped_bytes_or_null(&mut self) -> Result<Option<&'a [u8]>, ()> {
        self.skip_whitespace();
        if self.starts_with(b"null") {
            self.pos += 4;
            return Ok(None);
        }
        let bytes = self.bytes;
        let len = bytes.len();
        if self.pos >= len || bytes[self.pos] != b'"' {
            return Err(());
        }
        let start = self.pos + 1;
        let mut pos = start;
        while pos < len {
            let b = bytes[pos];
            if b == b'"' {
                self.pos = pos + 1;
                return Ok(Some(&bytes[start..pos]));
            }
            if b == b'\\' || b < 0x20 {
                return Err(());
            }
            pos += 1;
        }
        Err(())
    }

    fn next_int_strict(&mut self) -> Result<i32, ()> {
        self.skip_whitespace();
        let bytes = self.bytes;
        let len = bytes.len();
        let mut pos = self.pos;
        let neg = pos < len && bytes[pos] == b'-';
        if neg {
            pos += 1;
        }
        if pos >= len || !bytes[pos].is_ascii_digit() {
            return Err(());
        }
        if bytes[pos] == b'0' && pos + 1 < len && bytes[pos + 1].is_ascii_digit() {
            return Err(());
        }
        let mut acc: i64 = 0;
        while pos < len && bytes[pos].is_ascii_digit() {
            acc = acc
                .checked_mul(10)
                .and_then(|v| v.checked_add(i64::from(bytes[pos] - b'0')))
                .ok_or(())?;
            pos += 1;
        }
        self.pos = pos;
        let signed = if neg { -acc } else { acc };
        i32::try_from(signed).map_err(|_| ())
    }

    fn read_interned_string_array(
        &mut self,
        scratch: &mut String,
    ) -> Result<Option<Vec<Option<JsString>>>, ()> {
        self.skip_whitespace();
        if self.starts_with(b"null") {
            self.pos += 4;
            return Ok(None);
        }
        self.begin_array()?;
        let mut list = Vec::new();
        while self.has_next() {
            self.skip_whitespace();
            if self.starts_with(b"null") {
                self.pos += 4;
                list.push(None);
            } else {
                let s = match self.scan_string_into(scratch)? {
                    Some((s, e)) => &self.text[s..e],
                    None => scratch.as_str(),
                };
                list.push(Some(
                    closure_rhino::rhino_string_pool::RhinoStringPool::add_or_get_str(s),
                ));
            }
            self.check_comma()?;
        }
        self.end_array()?;
        Ok(Some(list))
    }

    fn read_utf8_string_array(&mut self) -> Result<Option<Vec<Option<Arc<String>>>>, ()> {
        self.skip_whitespace();
        if self.starts_with(b"null") {
            self.pos += 4;
            return Ok(None);
        }
        self.begin_array()?;
        let mut list = Vec::new();
        while self.has_next() {
            self.skip_whitespace();
            if self.starts_with(b"null") {
                self.pos += 4;
                list.push(None);
            } else {
                let mut owned = String::new();
                if let Some((s, e)) = self.scan_string_into(&mut owned)? {
                    owned = self.text[s..e].to_owned();
                }
                list.push(Some(Arc::new(owned)));
            }
            self.check_comma()?;
        }
        self.end_array()?;
        Ok(Some(list))
    }

    fn skip_string_strict(&mut self) -> Result<(), ()> {
        let bytes = self.bytes;
        let len = bytes.len();
        if self.pos >= len || bytes[self.pos] != b'"' {
            return Err(());
        }
        let mut pos = self.pos + 1;
        while pos < len {
            let b = bytes[pos];
            if b == b'"' {
                self.pos = pos + 1;
                return Ok(());
            }
            if b == b'\\' {
                pos += 1;
                if pos >= len {
                    return Err(());
                }
                match bytes[pos] {
                    b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't' => pos += 1,
                    b'u' => {
                        if pos + 4 >= len {
                            return Err(());
                        }
                        for &h in &bytes[pos + 1..pos + 5] {
                            if hex_digit_byte(h).is_none() {
                                return Err(());
                            }
                        }
                        pos += 5;
                    }
                    _ => return Err(()),
                }
            } else if b < 0x20 {
                return Err(());
            } else {
                pos += 1;
            }
        }
        Err(())
    }

    fn skip_value_strict(&mut self) -> Result<(), ()> {
        self.skip_whitespace();
        let bytes = self.bytes;
        let len = bytes.len();
        if self.pos >= len {
            return Err(());
        }
        match bytes[self.pos] {
            b'{' => {
                self.pos += 1;
                while self.has_next() {
                    self.skip_string_strict()?;
                    self.skip_whitespace();
                    if self.bytes.get(self.pos) != Some(&b':') {
                        return Err(());
                    }
                    self.pos += 1;
                    self.skip_value_strict()?;
                    self.check_comma()?;
                }
                self.end_object()
            }
            b'[' => {
                self.pos += 1;
                while self.has_next() {
                    self.skip_value_strict()?;
                    self.check_comma()?;
                }
                self.end_array()
            }
            b'"' => self.skip_string_strict(),
            b't' if self.starts_with(b"true") => {
                self.pos += 4;
                Ok(())
            }
            b'f' if self.starts_with(b"false") => {
                self.pos += 5;
                Ok(())
            }
            b'n' if self.starts_with(b"null") => {
                self.pos += 4;
                Ok(())
            }
            b'-' | b'0'..=b'9' => {
                let mut pos = self.pos;
                if bytes[pos] == b'-' {
                    pos += 1;
                }
                if pos >= len {
                    return Err(());
                }
                if bytes[pos] == b'0' {
                    pos += 1;
                } else if (b'1'..=b'9').contains(&bytes[pos]) {
                    pos += 1;
                    while pos < len && bytes[pos].is_ascii_digit() {
                        pos += 1;
                    }
                } else {
                    return Err(());
                }
                if pos < len && bytes[pos] == b'.' {
                    pos += 1;
                    let frac = pos;
                    while pos < len && bytes[pos].is_ascii_digit() {
                        pos += 1;
                    }
                    if pos == frac {
                        return Err(());
                    }
                }
                if pos < len && matches!(bytes[pos], b'e' | b'E') {
                    pos += 1;
                    if pos < len && matches!(bytes[pos], b'+' | b'-') {
                        pos += 1;
                    }
                    let exp = pos;
                    while pos < len && bytes[pos].is_ascii_digit() {
                        pos += 1;
                    }
                    if pos == exp {
                        return Err(());
                    }
                }
                self.pos = pos;
                Ok(())
            }
            _ => Err(()),
        }
    }
}

/// Rust-only (performance divergence): decodes Base64-VLQ mappings directly from UTF-8/ASCII
/// bytes without allocating or copying a UTF-16 `"mappings"` string. Returns `Err(())` on any
/// error or edge case so the caller falls back to the exact Java UTF-16 path.
fn build_mappings_from_bytes<const WIDTH: usize>(
    bytes: &[u8],
    line_count: i32,
    estimated_entries: i32,
    sources: &[Option<JsString>],
    names: Option<&[Option<JsString>]>,
) -> Result<Mappings, ()> {
    let entry_size = WIDTH as i32;
    let cap = estimated_entries.checked_mul(entry_size).ok_or(())?;
    if cap <= 0 {
        return Err(());
    }
    let estimated_lines = if line_count >= 0 { line_count } else { 1000 };
    let line_cap = estimated_lines.checked_add(1).ok_or(())?;
    if line_cap <= 0 {
        return Err(());
    }
    let mut flat_entries = Vec::with_capacity(cap as usize);
    let mut line_start = vec![0i32; line_cap as usize];
    let mut i = 0usize;
    let mut temp = [0i32; 5];
    let mut entries_count = 0i32;
    let mut lines_count = 0i32;
    let mut cur_line = 0i32;
    let mut prev_col = 0i32;
    let mut prev_src_id = 0i32;
    let mut prev_src_line = 0i32;
    let mut prev_src_col = 0i32;
    let mut prev_name_id = 0i32;
    let sources_len = sources.len() as i32;
    let names_len = names.map(|n| n.len() as i32);

    while i < bytes.len() {
        let b = bytes[i];
        if b == b';' {
            i += 1;
            lines_count += 1;
            if lines_count as usize >= line_start.len() {
                line_start.resize(line_start.len() * 2, 0);
            }
            line_start[lines_count as usize] = entries_count;
            cur_line += 1;
            prev_col = 0;
        } else {
            let mut count = 0usize;
            while i < bytes.len() {
                let c = bytes[i];
                if c == b';' || c == b',' {
                    break;
                }
                if count >= 5 {
                    return Err(());
                }
                temp[count] = Base64VLQ::decode_bytes(bytes, &mut i)?;
                count += 1;
            }
            let mut source = UNMAPPED;
            let mut name = UNMAPPED;
            let mut src_line = UNMAPPED;
            let mut src_col = UNMAPPED;
            match count {
                1 => {}
                4 => {
                    source = prev_src_id.wrapping_add(temp[1]);
                    src_line = prev_src_line.wrapping_add(temp[2]);
                    src_col = prev_src_col.wrapping_add(temp[3]);
                }
                5 => {
                    source = prev_src_id.wrapping_add(temp[1]);
                    src_line = prev_src_line.wrapping_add(temp[2]);
                    src_col = prev_src_col.wrapping_add(temp[3]);
                    name = prev_name_id.wrapping_add(temp[4]);
                }
                _ => return Err(()),
            }
            prev_col = prev_col.wrapping_add(temp[0]);
            if WIDTH == 4 {
                let packed = source.wrapping_shl(16) | (name & 0xffff);
                flat_entries.extend_from_slice(&[prev_col, src_line, src_col, packed]);
                source = unpack_id(source);
                name = unpack_id(name);
            } else {
                flat_entries.extend_from_slice(&[prev_col, src_line, src_col, source, name]);
            }
            if (line_count >= 0 && cur_line >= line_count)
                || (source != UNMAPPED && (source < 0 || source >= sources_len))
                || (name != UNMAPPED && names_len.is_none_or(|nl| name < 0 || name >= nl))
            {
                return Err(());
            }
            if count >= 4 {
                prev_src_id = source;
                prev_src_line = src_line;
                prev_src_col = src_col;
            }
            if count == 5 {
                prev_name_id = name;
            }
            entries_count += entry_size;
            if bytes.get(i) == Some(&b',') {
                i += 1;
            }
        }
    }
    if entries_count > line_start[lines_count as usize] {
        lines_count += 1;
        if lines_count as usize >= line_start.len() {
            line_start.resize(line_start.len() * 2, 0);
        }
        line_start[lines_count as usize] = entries_count;
    }
    flat_entries.truncate(entries_count as usize);
    line_start.truncate(lines_count as usize + 1);
    Ok(Mappings::new(
        flat_entries,
        line_start,
        lines_count,
        entry_size,
    ))
}

#[cfg(test)]
mod fast_utf8_tests {
    use super::*;

    #[test]
    fn fast_utf8_matches_utf16_parse_and_handles_surrogates_and_fallbacks() {
        let json = r#"{
            "version": 3,
            "file": "out.js",
            "sourceRoot": "src/",
            "sources": ["a.js", "b\u0020c.js"],
            "sourcesContent": ["const rocket = \"\uD83D\uDE80\";\n// line 2", null],
            "names": ["foo", "bar\u00e9"],
            "mappings": "AAAA,IAAIA,GAAK,EAAE;ACAXC,GAAG"
        }"#;
        let mut fast = SourceMapConsumerV3::new();
        assert!(fast.parse_utf8_fast(json), "fast UTF-8 parse");
        let mut slow = SourceMapConsumerV3::new();
        slow.parse(JsString::from(json)).expect("UTF-16 parse");

        assert_eq!(fast.get_file(), slow.get_file());
        assert_eq!(fast.get_original_sources(), slow.get_original_sources());
        assert_eq!(fast.get_original_names(), slow.get_original_names());
        assert_eq!(
            fast.get_original_sources_content_utf8()
                .unwrap()
                .first()
                .and_then(|o| o.as_deref())
                .map(String::as_str),
            Some("const rocket = \"🚀\";\n// line 2")
        );
        // Lazy UTF-16 view must match the UTF-16 parser exactly.
        assert_eq!(
            fast.get_original_sources_content(),
            slow.get_original_sources_content()
        );
        for line in 1..=3 {
            for col in 1..=20 {
                assert_eq!(
                    fast.get_mapping_for_line(line, col),
                    slow.get_mapping_for_line(line, col),
                    "mapping mismatch at {line}:{col}"
                );
            }
        }

        // Fallbacks: lone surrogate, sections index map, x_* extension, malformed JSON.
        for fallback in [
            r#"{"version":3,"sources":["a.js"],"sourcesContent":["\uD83D"],"names":[],"mappings":"AAAA"}"#,
            r#"{"version":3,"sections":[]}"#,
            r#"{"version":3,"x_google_ignoreList":[0],"sources":["a.js"],"names":[],"mappings":"AAAA"}"#,
            r#"{"version":3,"sources":["a.js"],"mappings":"AAAA" trailing}"#,
        ] {
            let mut c = SourceMapConsumerV3::new();
            assert!(
                !c.parse_utf8_fast(fallback),
                "expected fallback for {fallback}"
            );
        }
    }

    #[test]
    fn shift_search_handles_duplicates_and_wide_entries() {
        // 4-field entries with duplicate columns.
        let mut c4 = SourceMapConsumerV3::new();
        c4.parse(JsString::from(
            r#"{"version":3,"sources":["a.js"],"names":["n"],"mappings":"AAAA,AAAC,AAAA,KAAK,AAAK"}"#,
        ))
        .unwrap();
        assert!(c4.get_mapping_for_line(1, 1).is_some());
        assert!(c4.get_mapping_for_line(1, 6).is_some());
        assert!(c4.get_mapping_for_line(1, 5).is_some());

        // 5-field entries (> 32767 names forces entry_size == 5).
        let many_names: String = (0..33_000)
            .map(|i| format!("\"n{i}\""))
            .collect::<Vec<_>>()
            .join(",");
        let json5 = format!(
            r#"{{"version":3,"sources":["a.js"],"names":[{many_names}],"mappings":"AAAAA,KAAKA,KAAK"}}"#
        );
        let mut c5 = SourceMapConsumerV3::new();
        assert!(c5.parse_utf8_fast(&json5));
        let m1 = c5.get_mapping_for_line(1, 1).unwrap();
        assert_eq!(m1.get_identifier(), JsString::from("n0"));
        let m2 = c5.get_mapping_for_line(1, 6).unwrap();
        assert_eq!(m2.get_identifier(), JsString::from("n0"));
    }
}
