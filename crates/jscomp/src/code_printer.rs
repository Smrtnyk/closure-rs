/*
 * Copyright 2004 The Closure Compiler Authors.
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
//   src/com/google/javascript/jscomp/CodePrinter.java.

#![allow(clippy::collapsible_if, clippy::too_many_arguments)] // Retain Java control flow and signatures.
use crate::{
    code_consumer::{CodeConsumer, CodeConsumerState},
    code_generator::CodeGeneration as _,
    compiler_options::CompilerOptions,
    node_util::NodeUtil,
    source_file::SourceFile,
    source_map::{DetailLevel, Mapping},
};
use closure_jstype::JSTypeRegistry;
use closure_parsing::parser::feature_set::Feature;
use closure_rhino::fast_hash::IndexSet;
use closure_rhino::{
    check_state,
    js_string::JsString,
    node::{Ast, NodeId},
    token::Token,
};
use closure_sourcemap::file_position::FilePosition;
use std::{any::Any, ops::Deref};

/// CodePrinter prints out JS code in either pretty format or compact format.
///
/// @see CodeGenerator
pub struct CodePrinter;
impl CodePrinter {
    // port: CodePrinter#CodePrinter
    #[allow(dead_code)] // Java utility-class constructor is intentionally private.
    fn new() -> Self {
        Self
    }
}

// There are two separate CodeConsumers, one for pretty-printing and
// another for compact printing.
// There are two implementations because the CompactCodePrinter
// potentially has a very different implementation to the pretty
// version.
pub struct MappedCodePrinter<'a> {
    state: CodeConsumerState,
    /// Rust-only (performance divergence): stores `(all_mappings_idx, node)` directly without
    /// `Option` wrapping so `end_source_mapping` checks `mapped_node == node` without touching
    /// `all_mappings`. Empty `Vec`s allocate nothing when `!create_src_map`.
    mappings: Vec<(usize, NodeId)>,
    all_mappings: Vec<Mapping>,
    // The ordered list of finalized mappings since the last line break. See #reportLineCut.
    complete_mappings: Vec<usize>,
    // The index into allMappings to find the mappings added since the last line
    // break. See #reportLineCut.
    first_candidate_mapping_for_cut: usize,
    create_src_map: bool,
    detail_all: bool,
    source_map_detail_level: DetailLevel,
    license_tracker: Option<&'a mut dyn LicenseTracker>,
    /// Rust-only (performance divergence): when `license_tracker` supports deduped replay (all
    /// production compiler trackers), consecutive non-root/non-script nodes with the same inline
    /// `source_file_id` (or no source file) skip the virtual `track_licenses_for_node` call.
    license_tracker_dedupable: bool,
    last_license_source_id: u16,
    pub code: Vec<u16>,
    /// Rust-only (performance divergence): line lengths recorded incrementally on every newline
    /// and line cut when `create_src_map` is true, avoiding rescanning the full output string in
    /// `finish`.
    line_lengths: Vec<i32>,
    line_length_threshold: i32,
    line_length: i32,
    line_index: i32,
}
impl<'a> MappedCodePrinter<'a> {
    // port: CodePrinter.MappedCodePrinter#MappedCodePrinter
    pub fn new(
        line_length_threshold: i32,
        create_src_map: bool,
        source_map_detail_level: DetailLevel,
        license_tracker: Option<&'a mut dyn LicenseTracker>,
    ) -> Self {
        let license_tracker_dedupable = license_tracker
            .as_deref()
            .is_some_and(LicenseTracker::supports_deduped_replay);
        Self {
            state: CodeConsumerState::default(),
            mappings: Vec::new(),
            all_mappings: Vec::new(),
            complete_mappings: Vec::new(),
            first_candidate_mapping_for_cut: 0,
            create_src_map,
            detail_all: matches!(source_map_detail_level, DetailLevel::ALL),
            source_map_detail_level,
            license_tracker,
            license_tracker_dedupable,
            last_license_source_id: 0,
            code: Vec::with_capacity(1024),
            line_lengths: Vec::new(),
            line_length_threshold: if line_length_threshold <= 0 {
                i32::MAX
            } else {
                line_length_threshold
            },
            line_length: 0,
            line_index: 0,
        }
    }
    /// Rust-only (performance divergence): room for the code and mappings estimated in O(1) from
    /// the script's original source length instead of pre-walking every AST node (`count_nodes`).
    fn reserve_for_source_len(&mut self, source_len: i32) {
        if source_len <= 0 {
            return;
        }
        let len = source_len as usize;
        let code_cap = (len / 2).clamp(1024, 2 * 1024 * 1024);
        if self.code.is_empty() && self.code.capacity() < code_cap {
            self.code = Vec::with_capacity(code_cap);
        }
        if self.create_src_map && self.all_mappings.is_empty() {
            let map_cap = if matches!(self.source_map_detail_level, DetailLevel::ALL) {
                (len / 12).clamp(64, 512 * 1024)
            } else {
                (len / 16).clamp(64, 512 * 1024)
            };
            self.all_mappings.reserve(map_cap);
        }
    }
    /// Returns a list of sourcemap mappings that were generated while printing this code. Only
    /// useful if createSrcMap was true for this MappedCodePrinter.
    // port: CodePrinter.MappedCodePrinter#getSourceMappings
    pub fn get_source_mappings(&self, code: &JsString) -> Option<Vec<Mapping>> {
        self.create_src_map
            .then(|| Self::adjust_mappings(code, self.all_mappings.clone()))
    }
    fn adjust_mappings(code: &JsString, mappings: Vec<Mapping>) -> Vec<Mapping> {
        let line_lengths = Self::compute_line_lengths(code);
        Self::adjust_mappings_with_line_lengths(&line_lengths, mappings)
    }
    fn adjust_mappings_with_line_lengths(
        line_lengths: &[i32],
        mut mappings: Vec<Mapping>,
    ) -> Vec<Mapping> {
        for mapping in &mut mappings {
            mapping.end = Some(Self::adjust_end_position(
                line_lengths,
                mapping
                    .end
                    .expect("NullPointerException: source mapping end"),
            ));
        }
        mappings
    }
    // Rust-only (performance divergence): after the final token, the builder owns both
    // buffers and the incrementally recorded line lengths. Reuse them while adjusting line ends.
    // Public getters can still be read again.
    fn finish(self) -> SourceAndMappings {
        let source = JsString::from_units(self.code);
        let mappings = self.create_src_map.then(|| {
            debug_assert_eq!(self.line_lengths, Self::compute_line_lengths(&source));
            Self::adjust_mappings_with_line_lengths(&self.line_lengths, self.all_mappings)
        });
        SourceAndMappings { source, mappings }
    }
    /// Rust-only (performance divergence): returns the raw UTF-16 code buffer without allocating
    /// and hashing an intermediate `JsString` (`Arc<[u16]>`), for parallel worker chunk assembly.
    fn finish_raw(self) -> RawSourceAndMappings {
        let mappings = self.create_src_map.then(|| {
            Self::adjust_mappings_with_line_lengths(&self.line_lengths, self.all_mappings)
        });
        RawSourceAndMappings {
            code: self.code,
            mappings,
        }
    }
    /// Reports to the code consumer that the given line has been cut at the given position, i.e. a
    /// \n has been inserted there. All mappings in the source maps after that position will be
    /// renormalized as needed.
    // port: CodePrinter.MappedCodePrinter#reportLineCut
    pub fn report_line_cut(&mut self, line_index: i32, char_index: i32) {
        if self.create_src_map {
            // To avoid iterating over every mapping, every time we cut a line (which can get
            // excessively expensive for large files), we keep track of mappings that must be
            // before the next cut. For the start of mappings, we can use the order in allMappings.
            // However, mapping ends do not have their own entry in the list so we must track those
            // separately.
            let mapping_count = self.all_mappings.len();
            for mapping in
                &mut self.all_mappings[self.first_candidate_mapping_for_cut..mapping_count]
            {
                mapping.start =
                    Self::convert_position_after_line_cut(mapping.start, line_index, char_index);
            }
            self.first_candidate_mapping_for_cut = mapping_count;
            for &mapping in &self.complete_mappings {
                self.all_mappings[mapping].end = Some(Self::convert_position_after_line_cut(
                    self.all_mappings[mapping]
                        .end
                        .expect("NullPointerException: source mapping end"),
                    line_index,
                    char_index,
                ));
            }
            // To avoid iterating over every mapping, every time we cut a line, keep track of
            // mappings that must end before the next cut.
            self.complete_mappings.clear();
        }
    }
    /// Converts the given position by normalizing it against the insertion at the given line and
    /// character position.
    ///
    /// @param position The existing position before the newline was inserted.
    /// @param lineIndex The index of the line at which the newline was inserted.
    /// @param characterPosition The position on the line at which the newline was inserted.
    /// @return The normalized position.
    /// @throws IllegalStateException if an attempt to reverse a line cut is made on a previous line
    /// rather than the current line.
    // port: CodePrinter.MappedCodePrinter#convertPositionAfterLineCut
    pub fn convert_position_after_line_cut(
        position: FilePosition,
        line_index: i32,
        character_position: i32,
    ) -> FilePosition {
        let original_line = position.get_line();
        let original_char = position.get_column();
        if original_line == line_index && original_char >= character_position {
            // If the position falls on the line itself, then normalize it
            // if it falls at or after the place the newline was inserted.
            FilePosition::new(original_line + 1, original_char - character_position)
        } else {
            position
        }
    }
    // port: CodePrinter.MappedCodePrinter#getCode
    pub fn get_code(&self) -> JsString {
        // Rust-only (performance divergence): one copy of the code, not a copy of a copy.
        JsString::from_slice(&self.code)
    }
    // port: CodePrinter.MappedCodePrinter#getCurrentCharIndex
    pub fn get_current_char_index(&self) -> i32 {
        self.line_length
    }
    // port: CodePrinter.MappedCodePrinter#getCurrentLineIndex
    pub fn get_current_line_index(&self) -> i32 {
        self.line_index
    }
    /// Calculates length of each line in compiled code.
    // port: CodePrinter.MappedCodePrinter#computeLineLengths
    fn compute_line_lengths(code: &JsString) -> Vec<i32> {
        let mut builder = Vec::new();
        let mut line_start_pos = 0;
        let mut line_end_pos = code.index_of_char(b'\n' as u16);
        while line_end_pos > -1 {
            builder.push(line_end_pos - line_start_pos);
            // Next line starts where current line ends + 1 to skip "\n" character.
            line_start_pos = line_end_pos + 1;
            line_end_pos = code.index_of_from("\n", line_start_pos);
        }
        builder
    }
    /// Adjusts end position of a mapping. End position points to a column *after* the last character
    /// that is covered by a mapping. And if it's end of the line there are 2 possibilities: either
    /// point to the non-existent character after the last char on a line or point to the first
    /// character on the next line. In some cases we end up with 2 mappings which should have the
    /// same end position, but they use different styles as described above it leads to invalid
    /// source maps.
    ///
    /// This method adjusts all such end positions, so if it points to the non-existing character
    /// at the end of line - it is changed to point to the first character on the next line.
    ///
    /// @param lineLengths List of all line lengths in compiled code.
    /// @param endPosition End position of a mapping.
    // port: CodePrinter.MappedCodePrinter#adjustEndPosition
    fn adjust_end_position(line_lengths: &[i32], end_position: FilePosition) -> FilePosition {
        let line = end_position.get_line();
        // if position points to non-existing line, return it unmodified
        if line >= line_lengths.len() as i32 {
            return end_position;
        }
        check_state!(
            end_position.get_column() <= line_lengths[line as usize],
            "End position %s points to a column larger than line length %s",
            end_position,
            line_lengths[line as usize]
        );
        // if end position points to the column just after the last character on the line -
        // change it to point the first character on the next line
        if end_position.get_column() == line_lengths[line as usize] {
            return FilePosition::new(line + 1, 0);
        }
        end_position
    }
}
impl CodeConsumer for MappedCodePrinter<'_> {
    #[inline]
    fn state(&self) -> &CodeConsumerState {
        &self.state
    }
    #[inline]
    fn state_mut(&mut self) -> &mut CodeConsumerState {
        &mut self.state
    }
    /// Appends a string to the code, keeping track of the current line length.
    // port: CodePrinter.MappedCodePrinter#append
    #[inline]
    fn append(&mut self, str: &JsString) {
        self.code.extend_from_slice(str.as_units());
        self.line_length += str.length() as i32;
    }
    /// Rust-only (performance divergence): direct single-byte push into `self.code`.
    #[inline(always)]
    fn append_char(&mut self, c: u8) {
        self.code.push(u16::from(c));
        self.line_length += 1;
    }
    /// Rust-only (performance divergence): zero-alloc UTF-16 slice append directly into `self.code`.
    #[inline]
    fn append_units(&mut self, units: &[u16]) {
        self.code.extend_from_slice(units);
        self.line_length += units.len() as i32;
    }
    /// Rust-only (performance divergence): zero-alloc ASCII append directly into `self.code`.
    #[inline]
    fn append_ascii(&mut self, s: &str) {
        let bytes = s.as_bytes();
        if bytes.len() == 1 {
            self.code.push(u16::from(bytes[0]));
            self.line_length += 1;
            return;
        }
        self.code.reserve(bytes.len());
        for &b in bytes {
            self.code.push(u16::from(b));
        }
        self.line_length += bytes.len() as i32;
    }
    #[inline]
    fn add_constant_ascii(&mut self, newcode: &str) {
        self.add_ascii_no_newline(newcode);
    }
    #[inline]
    fn add_identifier_no_newline(&mut self, identifier: &JsString) {
        self.add_no_newline(identifier);
    }
    // port: CodePrinter.MappedCodePrinter#trackLicenses
    #[inline]
    fn track_licenses(&mut self, ast: &Ast, node: NodeId) {
        if let Some(tracker) = &mut self.license_tracker {
            if self.license_tracker_dedupable {
                let tok = node.get_token(ast);
                if tok != Token::SCRIPT && tok != Token::ROOT {
                    let id = node.inline_source_file_id(ast);
                    if id != 0 {
                        if id == self.last_license_source_id {
                            return;
                        }
                        self.last_license_source_id = id;
                    } else if !node.has_source_file(ast) {
                        return;
                    } else {
                        self.last_license_source_id = 0;
                    }
                } else {
                    self.last_license_source_id = 0;
                }
            }
            tracker.track_licenses_for_node(ast, node);
        }
    }
    /// Starts the source mapping for the given
    /// node at the current position.
    // port: CodePrinter.MappedCodePrinter#startSourceMapping
    #[inline]
    fn start_source_mapping(&mut self, ast: &Ast, node: NodeId) {
        if self.create_src_map
            && (self.detail_all || self.source_map_detail_level.apply(ast, node))
            && node.has_source_file(ast)
            && node.get_lineno(ast) > 0
        {
            let line = self.line_index;
            let index = self.line_length;
            check_state!(line >= 0);
            let idx = self.all_mappings.len();
            self.mappings.push((idx, node));
            self.all_mappings.push(Mapping {
                node,
                start: FilePosition::new(line, index),
                end: None,
            });
        }
    }
    /// Finishes the source mapping for the given
    /// node at the current position.
    // port: CodePrinter.MappedCodePrinter#endSourceMapping
    #[inline]
    fn end_source_mapping(&mut self, _ast: &Ast, node: NodeId) {
        if self.create_src_map
            && let Some(&(idx, mapped_node)) = self.mappings.last()
            && mapped_node == node
        {
            self.mappings.pop();
            let line = self.line_index;
            let index = self.line_length;
            check_state!(line >= 0);
            self.all_mappings[idx].end = Some(FilePosition::new(line, index));
            self.complete_mappings.push(idx);
        }
    }
    // port: CodePrinter.MappedCodePrinter#getLastChar
    #[inline]
    fn get_last_char(&self) -> u16 {
        self.code.last().copied().unwrap_or(0)
    }
}

pub struct PrettyCodePrinter<'a> {
    pub mapped: MappedCodePrinter<'a>,
    indent: i32,
}
impl<'a> PrettyCodePrinter<'a> {
    pub const INDENT: &'static str = "  ";
    /// @param lineLengthThreshold The length of a line after which we force a newline when possible.
    /// @param createSourceMap Whether to generate source map data.
    /// @param sourceMapDetailLevel A filter to control which nodes get mapped into the source map.
    /// @param licenseTracker A license tracking implementation to manage license text emit. The
    /// CodePrinter will never emit license information directly.
    // port: CodePrinter.PrettyCodePrinter#PrettyCodePrinter
    pub fn new(
        line_length_threshold: i32,
        create_source_map: bool,
        source_map_detail_level: DetailLevel,
        license_tracker: Option<&'a mut dyn LicenseTracker>,
    ) -> Self {
        Self {
            mapped: MappedCodePrinter::new(
                line_length_threshold,
                create_source_map,
                source_map_detail_level,
                license_tracker,
            ),
            indent: 0,
        }
    }
    /// @return The TRY node for the specified CATCH node.
    // port: CodePrinter.PrettyCodePrinter#getTryForCatch
    fn get_try_for_catch(ast: &Ast, n: NodeId) -> NodeId {
        n.get_grandparent(ast).unwrap()
    }
    // port: CodePrinter.PrettyCodePrinter#getNumberFromSource
    pub fn get_number_from_source(ast: &Ast, n: NodeId) -> Option<JsString> {
        if !n.is_number(ast) {
            return None;
        }
        let static_src = NodeUtil::get_source_file(ast, Some(n))?;
        let src = (static_src.as_ref() as &dyn Any).downcast_ref::<SourceFile>()?;
        if src.is_stub_source_file_for_already_provided_input() {
            // source file is a stub file, so we can not get number from source.
            return None;
        }
        let src_code = src.get_code().ok()?;
        // Mirrors Java's catch (IllegalArgumentException e) from SourceFile.getLineOffset.
        // Its checkArgument requires 1 <= lineno <= lineOffsets.length.
        let lineno = n.get_lineno(ast);
        if lineno >= 0 && (lineno < 1 || lineno > src.get_num_lines()) {
            return None;
        }
        let offset = n.get_source_offset(ast);
        let end_offset = offset.wrapping_add(n.get_length(ast));
        if offset < 0 || end_offset > src_code.length() as i32 {
            return None;
        }
        Some(src_code.substring(offset as usize, end_offset as usize))
    }
    #[inline]
    fn write_indent(&mut self) {
        if self.indent > 0 {
            let spaces = (self.indent as usize) * 2;
            self.mapped
                .code
                .resize(self.mapped.code.len() + spaces, b' ' as u16);
            self.mapped.line_length += spaces as i32;
        }
    }
}
impl CodeConsumer for PrettyCodePrinter<'_> {
    #[inline]
    fn state(&self) -> &CodeConsumerState {
        self.mapped.state()
    }
    #[inline]
    fn state_mut(&mut self) -> &mut CodeConsumerState {
        self.mapped.state_mut()
    }
    #[inline]
    fn get_last_char(&self) -> u16 {
        self.mapped.get_last_char()
    }
    #[inline]
    fn start_source_mapping(&mut self, ast: &Ast, node: NodeId) {
        self.mapped.start_source_mapping(ast, node);
    }
    #[inline]
    fn end_source_mapping(&mut self, ast: &Ast, node: NodeId) {
        self.mapped.end_source_mapping(ast, node);
    }
    #[inline]
    fn track_licenses(&mut self, ast: &Ast, node: NodeId) {
        self.mapped.track_licenses(ast, node);
    }
    /// Appends an appropriately indented string to the code, keeping track of the current line count
    /// and line length.
    // port: CodePrinter.PrettyCodePrinter#append
    #[inline]
    fn append(&mut self, str: &JsString) {
        // For pretty printing: indent at the beginning of the line, except template literal lines.
        if self.mapped.line_length == 0 && !self.is_in_template_literal() {
            self.write_indent();
        }
        self.mapped.append(str);
    }
    #[inline]
    fn append_char(&mut self, c: u8) {
        if self.mapped.line_length == 0 && !self.is_in_template_literal() {
            self.write_indent();
        }
        self.mapped.append_char(c);
    }
    #[inline]
    fn append_units(&mut self, units: &[u16]) {
        if self.mapped.line_length == 0 && !self.is_in_template_literal() {
            self.write_indent();
        }
        self.mapped.append_units(units);
    }
    #[inline]
    fn append_ascii(&mut self, s: &str) {
        if self.mapped.line_length == 0 && !self.is_in_template_literal() {
            self.write_indent();
        }
        self.mapped.append_ascii(s);
    }
    #[inline]
    fn add_constant_ascii(&mut self, newcode: &str) {
        self.add_ascii_no_newline(newcode);
    }
    #[inline]
    fn add_identifier_no_newline(&mut self, identifier: &JsString) {
        self.add_no_newline(identifier);
    }
    /// Attempt to read the number format out of the original source location, falling back to the
    /// default behavior if we cannot locate it.
    // port: CodePrinter.PrettyCodePrinter#addNumber
    fn add_number(&mut self, x: f64, ast: &Ast, n: Option<NodeId>) {
        check_state!(
            closure_rhino::jscomp_base::js_comp_doubles::JSCompDoubles::is_positive(x),
            "%s",
            closure_rhino::java_lang::double_to_string(x)
        );
        // Java getNumberFromSource dereferences n before checking its token.
        let number_from_source =
            Self::get_number_from_source(ast, n.expect("NullPointerException: number node"));
        let Some(number_from_source) = number_from_source else {
            crate::code_consumer::add_number(self, x);
            return;
        };
        // The string we extract from the source code is not always a number.
        // Conservatively, we only use it if we can verify that it is as a number
        // with the right value. This excludes some valid constants (hex, etc.)
        // for simplicity.
        let d = match closure_rhino::java_lang::double::parse_double(&number_from_source) {
            Ok(d) => d,
            Err(_) => {
                crate::code_consumer::add_number(self, x);
                return;
            }
        };
        if x != d {
            crate::code_consumer::add_number(self, x);
            return;
        }
        self.add_constant(&number_from_source);
    }
    /// Adds a newline to the code, resetting the line length and handling indenting for pretty
    /// printing.
    // port: CodePrinter.PrettyCodePrinter#startNewLine
    fn start_new_line(&mut self) {
        if self.mapped.line_length <= 0 && !self.is_in_template_literal() {
            return;
        }
        if self.mapped.create_src_map {
            self.mapped.line_lengths.push(self.mapped.line_length);
        }
        self.mapped.code.push(b'\n' as u16);
        self.mapped.line_index += 1;
        self.mapped.line_length = 0;
    }
    // port: CodePrinter.PrettyCodePrinter#maybeLineBreak
    fn maybe_line_break(&mut self) {
        self.maybe_cut_line();
    }
    /// This may start a new line if the current line is longer than the line
    /// length threshold.
    // port: CodePrinter.PrettyCodePrinter#maybeCutLine
    fn maybe_cut_line(&mut self) {
        if self.mapped.line_length > self.mapped.line_length_threshold {
            self.start_new_line();
        }
    }
    // port: CodePrinter.PrettyCodePrinter#endLine
    fn end_line(&mut self) {
        self.start_new_line();
    }
    // port: CodePrinter.PrettyCodePrinter#appendBlockStart
    #[inline]
    fn append_block_start(&mut self) {
        self.maybe_insert_space();
        self.add_ascii_no_newline("{");
        self.indent += 1;
    }
    // port: CodePrinter.PrettyCodePrinter#appendBlockEnd
    #[inline]
    fn append_block_end(&mut self) {
        self.maybe_end_statement();
        self.end_line();
        self.indent -= 1;
        self.add_ascii_no_newline("}");
    }
    // port: CodePrinter.PrettyCodePrinter#listSeparator
    #[inline]
    fn list_separator(&mut self) {
        self.add_ascii_no_newline(", ");
        self.maybe_line_break();
    }
    // port: CodePrinter.PrettyCodePrinter#optionalListSeparator
    #[inline]
    fn optional_list_separator(&mut self, ast: &Ast, list_node: NodeId) {
        if list_node.has_trailing_comma(ast) {
            self.add_ascii_no_newline(",");
            self.maybe_line_break();
        }
    }
    // port: CodePrinter.PrettyCodePrinter#endFunction
    fn end_function(&mut self, statement_context: bool) {
        self.state_mut().saw_function = true;
        if statement_context {
            self.end_line();
        }
        if statement_context {
            self.start_new_line();
        }
    }
    // port: CodePrinter.PrettyCodePrinter#beginCaseBody
    #[inline]
    fn begin_case_body(&mut self) {
        self.append_char(b':');
        self.indent += 1;
        self.end_line();
    }
    // port: CodePrinter.PrettyCodePrinter#endCaseBody
    fn end_case_body(&mut self) {
        self.indent -= 1;
    }
    // port: CodePrinter.PrettyCodePrinter#appendOp
    #[inline]
    fn append_op(&mut self, op: &str, bin_op: bool) {
        if self.get_last_char() != b' ' as u16 && bin_op && !op.starts_with(',') {
            self.add_ascii_no_newline(" ");
        }
        if op.is_ascii() {
            self.add_ascii_no_newline(op);
        } else {
            self.add(&op.into());
        }
        if bin_op {
            self.add_ascii_no_newline(" ");
        }
    }
    /// If the body of a for loop or the then clause of an if statement has a single statement,
    /// should it be wrapped in a block? And similar. {@inheritDoc}
    // port: CodePrinter.PrettyCodePrinter#shouldPreserveExtras
    fn should_preserve_extras(&self, ast: &Ast, n: NodeId) -> bool {
        // When pretty-printing, always place the statement in its own block so it is printed on a
        // separate line. This allows breakpoints to be placed on the statement.
        // The only exception is an added block around an else-if statement. Example code:
        // if (0) {
        // 0;
        // } else if (1) {
        // 1;
        // }
        // Resulting node tree:
        // IF
        // NUMBER
        // BLOCK
        // EXPR_RESULT
        // NUMBER
        // BLOCK [added_block: 1] <-- we don't want to print this block
        // IF
        // NUMBER
        // BLOCK
        // EXPR_RESULT
        // NUMBER
        if !n.is_block(ast) || !n.is_added_block(ast) || !n.has_parent(ast) {
            return true;
        }
        let parent = n.get_parent(ast).unwrap();
        let is_else = parent.is_if(ast)
            && parent.has_x_children(ast, 3)
            && Some(n) == parent.get_last_child(ast);
        let only_child_is_if = n.has_one_child(ast) && n.get_first_child(ast).unwrap().is_if(ast);
        !(is_else && only_child_is_if)
    }
    // port: CodePrinter.PrettyCodePrinter#maybeInsertSpace
    #[inline]
    fn maybe_insert_space(&mut self) {
        if self.get_last_char() != b' ' as u16 && self.get_last_char() != b'\n' as u16 {
            self.add_ascii_no_newline(" ");
        }
    }
    /// @return Whether the a line break should be added after the specified
    /// BLOCK.
    // port: CodePrinter.PrettyCodePrinter#breakAfterBlockFor
    fn break_after_block_for(&self, ast: &Ast, n: NodeId, _is_statement_context: bool) -> bool {
        check_state!(n.is_block(ast), "%s", n.to_string(ast));
        let parent = n.get_parent(ast).unwrap();
        match parent.get_token(ast) {
            closure_rhino::token::Token::DO => false,
            // Don't break before 'while' in DO-WHILE statements.
            closure_rhino::token::Token::FUNCTION => false,
            // FUNCTIONs are handled separately, don't break here.
            closure_rhino::token::Token::TRY => Some(n) != parent.get_first_child(ast),
            // Don't break before catch
            closure_rhino::token::Token::CATCH => {
                !NodeUtil::has_finally(ast, Self::get_try_for_catch(ast, parent))
            }
            // Don't break before finally
            closure_rhino::token::Token::IF => Some(n) == parent.get_last_child(ast),
            // Don't break before else
            _ => true,
        }
    }
    // port: CodePrinter.PrettyCodePrinter#endStatement
    #[inline]
    fn end_statement_with_semicolon(
        &mut self,
        _needs_semicolon: bool,
        has_trailing_comment_on_same_line: bool,
    ) {
        self.add_ascii_no_newline(";");
        if !has_trailing_comment_on_same_line {
            self.end_line();
        }
        self.state_mut().statement_needs_ended = false;
    }
    // port: CodePrinter.PrettyCodePrinter#endFile
    fn end_file(&mut self) {
        self.maybe_end_statement();
    }
}
pub struct CompactCodePrinter<'a> {
    pub mapped: MappedCodePrinter<'a>,
    // The CompactCodePrinter tries to emit just enough newlines to stop there
    // being lines longer than the threshold.  Since the output is going to be
    // gzipped, it makes sense to try to make the newlines appear in similar
    // contexts so that gzip can encode them for 'free'.
    // This version tries to break the lines at 'preferred' places, which are
    // between the top-level forms.  This works because top-level forms tend to
    // be more uniform than arbitrary legal contexts.  Better compression would
    // probably require explicit modeling of the gzip algorithm.
    line_break: bool,
    line_start_position: i32,
    preferred_break_position: i32,
}
impl<'a> CompactCodePrinter<'a> {
    /// @param lineBreak break the lines a bit more aggressively
    /// @param lineLengthThreshold The length of a line after which we force a newline when possible.
    /// @param createSrcMap Whether to gather source position mapping information when printing.
    /// @param sourceMapDetailLevel A filter to control which nodes get mapped into the source map.
    /// @param licenseTracker A license tracking implementation to manage license text emit. The
    /// CodePrinter will never emit license information directly - it only ever passes nodes to
    /// the license tracker to request tracking.
    // port: CodePrinter.CompactCodePrinter#CompactCodePrinter
    pub fn new(
        line_break: bool,
        line_length_threshold: i32,
        create_src_map: bool,
        source_map_detail_level: DetailLevel,
        license_tracker: Option<&'a mut dyn LicenseTracker>,
    ) -> Self {
        Self {
            mapped: MappedCodePrinter::new(
                line_length_threshold,
                create_src_map,
                source_map_detail_level,
                license_tracker,
            ),
            line_break,
            line_start_position: 0,
            preferred_break_position: 0,
        }
    }
}
impl CodeConsumer for CompactCodePrinter<'_> {
    #[inline]
    fn state(&self) -> &CodeConsumerState {
        self.mapped.state()
    }
    #[inline]
    fn state_mut(&mut self) -> &mut CodeConsumerState {
        self.mapped.state_mut()
    }
    #[inline]
    fn get_last_char(&self) -> u16 {
        self.mapped.get_last_char()
    }
    #[inline]
    fn append(&mut self, str: &JsString) {
        self.mapped.append(str);
    }
    #[inline(always)]
    fn append_char(&mut self, c: u8) {
        self.mapped.append_char(c);
    }
    #[inline]
    fn append_units(&mut self, units: &[u16]) {
        self.mapped.append_units(units);
    }
    #[inline]
    fn append_ascii(&mut self, s: &str) {
        self.mapped.append_ascii(s);
    }
    #[inline]
    fn add_constant_ascii(&mut self, newcode: &str) {
        self.add_ascii_no_newline(newcode);
    }
    #[inline]
    fn add_identifier_no_newline(&mut self, identifier: &JsString) {
        self.add_no_newline(identifier);
    }
    #[inline]
    fn start_source_mapping(&mut self, ast: &Ast, node: NodeId) {
        self.mapped.start_source_mapping(ast, node);
    }
    #[inline]
    fn end_source_mapping(&mut self, ast: &Ast, node: NodeId) {
        self.mapped.end_source_mapping(ast, node);
    }
    #[inline]
    fn track_licenses(&mut self, ast: &Ast, node: NodeId) {
        self.mapped.track_licenses(ast, node);
    }
    /// Adds a newline to the code, resetting the line length.
    // port: CodePrinter.CompactCodePrinter#startNewLine
    fn start_new_line(&mut self) {
        if self.mapped.line_length <= 0 && !self.is_in_template_literal() {
            return;
        }
        if self.mapped.create_src_map {
            self.mapped.line_lengths.push(self.mapped.line_length);
        }
        self.mapped.code.push(b'\n' as u16);
        self.mapped.line_length = 0;
        self.mapped.line_index += 1;
        self.line_start_position = self.mapped.code.len() as i32;
    }
    // port: CodePrinter.CompactCodePrinter#maybeLineBreak
    #[inline]
    fn maybe_line_break(&mut self) {
        if self.line_break {
            if self.state().saw_function {
                self.start_new_line();
                self.state_mut().saw_function = false;
            }
        }
        // Since we are at a legal line break, can we upgrade the
        // preferred break position?  We prefer to break after a
        // semicolon rather than before it.
        let len = self.mapped.code.len() as i32;
        if self.preferred_break_position == len - 1 {
            let ch = self.mapped.code[(len - 1) as usize];
            if ch == b';' as u16 {
                self.preferred_break_position = len;
            }
        }
        self.maybe_cut_line();
    }
    /// This may start a new line if the current line is longer than the line
    /// length threshold.
    // port: CodePrinter.CompactCodePrinter#maybeCutLine
    #[inline]
    fn maybe_cut_line(&mut self) {
        if self.mapped.line_length <= self.mapped.line_length_threshold {
            return;
        }
        self.cut_line_slow();
    }
    // port: CodePrinter.CompactCodePrinter#notePreferredLineBreak
    #[inline]
    fn note_preferred_line_break(&mut self) {
        self.preferred_break_position = self.mapped.code.len() as i32;
    }
}
impl CompactCodePrinter<'_> {
    #[cold]
    fn cut_line_slow(&mut self) {
        // Use the preferred position provided it will break the line.
        if self.preferred_break_position > self.line_start_position
            && self.preferred_break_position < self.line_start_position + self.mapped.line_length
        {
            // If the preferred break position is on the current line.
            let cut_len = self.preferred_break_position - self.line_start_position;
            self.mapped
                .code
                .insert(self.preferred_break_position as usize, b'\n' as u16);
            if self.mapped.create_src_map {
                self.mapped.line_lengths.push(cut_len);
            }
            self.mapped.report_line_cut(self.mapped.line_index, cut_len);
            self.mapped.line_index += 1;
            self.mapped.line_length -= cut_len;
            // Jump over the inserted newline.
            self.line_start_position = self.preferred_break_position + 1;
        } else {
            self.start_new_line();
        }
    }
}
/// License Trackers are responsible for ensuring that any licensing information attached to nodes
/// is retained in the final output of JSCompiler.
///
/// <p>The Code Printer will visit every node being printed and call trackLicensesForNode for that
/// node. Later, some other code can call emitLicenses to retrieve all relevant licenses. Deciding
/// what is relevant varies between implementations of License Trackers - read their javadoc to
/// determine how they are intended to be used.
pub trait LicenseTracker {
    // port: CodePrinter.LicenseTracker#trackLicensesForNode
    fn track_licenses_for_node(&mut self, ast: &Ast, node: NodeId);
    // port: CodePrinter.LicenseTracker#emitLicenses
    fn emit_licenses(&self) -> IndexSet<JsString>;
    /// Rust-only (performance divergence): whether this tracker depends only on root/script
    /// nodes and source-file transitions on non-script nodes, so scripts may be printed in
    /// parallel with a `RecordingLicenseTracker` and replayed in exact script order.
    fn supports_deduped_replay(&self) -> bool {
        false
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
/// Specifies a format for code generation.
pub enum Format {
    COMPACT,
    PRETTY,
    TYPED,
}
impl Format {
    // port: CodePrinter.Format#fromOptions
    pub fn from_options(options: &CompilerOptions, output_types: bool, pretty_print: bool) -> Self {
        if output_types {
            return Self::TYPED;
        }
        if pretty_print
            || options
                .get_output_feature_set()
                .contains(Feature::TYPE_ANNOTATION)
        {
            return Self::PRETTY;
        }
        Self::COMPACT
    }
}
// Java CodePrinter.SourceAndMappings (fields and implicit constructor).
/// SourceAndMappings bundles together the source and generated SourceMap Mappings for that source.
pub struct SourceAndMappings {
    pub source: JsString,
    pub mappings: Option<Vec<Mapping>>,
}
pub trait CodeGeneratorFactory {
    // port: CodePrinter.Builder.CodeGeneratorFactory#getCodeGenerator
    fn get_code_generator<'a>(
        &'a self,
        output_format: Format,
        cc: &'a mut dyn CodeConsumer,
        options: &CompilerOptions,
        registry: Option<&'a mut JSTypeRegistry>,
    ) -> Box<dyn crate::code_generator::CodeGeneration<'a> + 'a>;
}
pub struct DefaultCodeGeneratorFactory;
impl CodeGeneratorFactory for DefaultCodeGeneratorFactory {
    // port: CodePrinter.Builder.anonymous#getCodeGenerator
    fn get_code_generator<'a>(
        &'a self,
        output_format: Format,
        cc: &'a mut dyn CodeConsumer,
        options: &CompilerOptions,
        registry: Option<&'a mut JSTypeRegistry>,
    ) -> Box<dyn crate::code_generator::CodeGeneration<'a> + 'a> {
        if output_format == Format::TYPED {
            Box::new(crate::typed_code_generator::TypedCodeGenerator::new(
                cc,
                options,
                registry.expect("NullPointerException: JSTypeRegistry"),
            ))
        } else {
            Box::new(crate::code_generator::CodeGenerator::new(cc, options))
        }
    }
}
// Java stores either its default options or the caller's options by reference.
enum CompilerOptionsRef<'a> {
    Owned(Box<CompilerOptions>),
    Borrowed(&'a CompilerOptions),
}
impl Deref for CompilerOptionsRef<'_> {
    type Target = CompilerOptions;

    fn deref(&self) -> &Self::Target {
        match self {
            Self::Owned(options) => options,
            Self::Borrowed(options) => options,
        }
    }
}
pub struct Builder<'a> {
    root: NodeId,
    options: CompilerOptionsRef<'a>,
    line_break: bool,
    pretty_print: bool,
    output_types: bool,
    tag_as_type_summary: bool,
    tag_as_strict: bool,
    license_tracker: Option<&'a mut dyn LicenseTracker>,
    registry: Option<&'a mut JSTypeRegistry>,
    // may be null unless using Format.TYPED
    code_generator_factory: Option<Box<dyn CodeGeneratorFactory + 'a>>,
}
/// Rust-only (performance divergence): raw UTF-16 output of `Builder::build_raw_with_source_mappings`
/// before narrowing to `HeldCode` on worker threads.
pub(crate) struct RawSourceAndMappings {
    pub code: Vec<u16>,
    pub mappings: Option<Vec<Mapping>>,
}

impl<'a> Builder<'a> {
    /// Sets the root node from which to generate the source code.
    /// @param node The root node.
    // port: CodePrinter.Builder#Builder
    pub fn new(node: NodeId) -> Self {
        Self {
            root: node,
            options: CompilerOptionsRef::Owned(Box::default()),
            line_break: false,
            pretty_print: false,
            output_types: false,
            tag_as_type_summary: false,
            tag_as_strict: false,
            license_tracker: None,
            registry: None,
            code_generator_factory: None,
        }
    }
    /// Rust-only (performance divergence): constructs a builder borrowing `options` directly,
    /// avoiding allocating a default `Box<CompilerOptions>` only to discard it.
    pub(crate) fn with_compiler_options(node: NodeId, options: &'a CompilerOptions) -> Self {
        Self {
            root: node,
            options: CompilerOptionsRef::Borrowed(options),
            line_break: options.should_add_line_break(),
            pretty_print: options.is_pretty_print(),
            output_types: false,
            tag_as_type_summary: false,
            tag_as_strict: false,
            license_tracker: None,
            registry: None,
            code_generator_factory: None,
        }
    }
    /// Sets the output options from compiler options.
    // port: CodePrinter.Builder#setCompilerOptions
    pub fn set_compiler_options(mut self, options: &'a CompilerOptions) -> Self {
        self.options = CompilerOptionsRef::Borrowed(options);
        self.pretty_print = options.is_pretty_print();
        self.line_break = options.should_add_line_break();
        self
    }
    // port: CodePrinter.Builder#setTypeRegistry
    pub fn set_type_registry(mut self, registry: &'a mut JSTypeRegistry) -> Self {
        self.registry = Some(registry);
        self
    }
    /// Sets whether pretty printing should be used.
    ///
    /// @param prettyPrint If true, pretty printing will be used.
    // port: CodePrinter.Builder#setPrettyPrint
    pub fn set_pretty_print(mut self, pretty_print: bool) -> Self {
        self.pretty_print = pretty_print;
        self
    }
    /// Sets whether line breaking should be done automatically.
    ///
    /// @param lineBreak If true, line breaking is done automatically.
    // port: CodePrinter.Builder#setLineBreak
    pub fn set_line_break(mut self, line_break: bool) -> Self {
        self.line_break = line_break;
        self
    }
    /// Sets whether to output closure-style type annotations.
    ///
    /// @param outputTypes If true, outputs closure-style type annotations.
    // port: CodePrinter.Builder#setOutputTypes
    pub fn set_output_types(mut self, output_types: bool) -> Self {
        self.output_types = output_types;
        self
    }
    /// Sets the license tracker to use when printing.
    ///
    /// @param licenseTracker The tracker to use. Can be null to disable license tracking.
    // port: CodePrinter.Builder#setLicenseTracker
    pub fn set_license_tracker(
        mut self,
        license_tracker: Option<&'a mut dyn LicenseTracker>,
    ) -> Self {
        self.license_tracker = license_tracker;
        self
    }
    /// Set whether the output should be tagged as an .i.js file.
    // port: CodePrinter.Builder#setTagAsTypeSummary
    pub fn set_tag_as_type_summary(mut self, tag_as_type_summary: bool) -> Self {
        self.tag_as_type_summary = tag_as_type_summary;
        self
    }
    /// Set whether the output should be tags as ECMASCRIPT 5 Strict.
    // port: CodePrinter.Builder#setTagAsStrict
    pub fn set_tag_as_strict(mut self, tag_as_strict: bool) -> Self {
        self.tag_as_strict = tag_as_strict;
        self
    }
    /// Set a custom code generator factory to enable custom code generation.
    // port: CodePrinter.Builder#setCodeGeneratorFactory
    pub fn set_code_generator_factory(mut self, factory: impl CodeGeneratorFactory + 'a) -> Self {
        self.code_generator_factory = Some(Box::new(factory));
        self
    }
    /// Generates the source code and returns it.
    // port: CodePrinter.Builder#build
    pub fn build(self, ast: &Ast) -> JsString {
        self.build_with_source_mappings(ast).source
    }
    // port: CodePrinter.Builder#buildWithSourceMappings
    pub fn build_with_source_mappings(self, ast: &Ast) -> SourceAndMappings {
        to_source(
            ast,
            self.root,
            Format::from_options(&self.options, self.output_types, self.pretty_print),
            &self.options,
            self.license_tracker,
            self.registry,
            self.tag_as_type_summary,
            self.tag_as_strict,
            self.line_break,
            self.code_generator_factory.as_deref(),
        )
    }
    /// Rust-only (performance divergence): builds raw UTF-16 code and adjusted mappings without
    /// wrapping the code in an intermediate `JsString`.
    pub(crate) fn build_raw_with_source_mappings(self, ast: &Ast) -> RawSourceAndMappings {
        to_source_raw(
            ast,
            self.root,
            Format::from_options(&self.options, self.output_types, self.pretty_print),
            &self.options,
            self.license_tracker,
            self.registry,
            self.tag_as_type_summary,
            self.tag_as_strict,
            self.line_break,
            self.code_generator_factory.as_deref(),
        )
    }
}

/// Rust-only (performance divergence): monomorphizes `CodeGenerator<C>` over the concrete
/// `CodeConsumer` (`CompactCodePrinter` / `PrettyCodePrinter`) when no custom factory or
/// `Format::TYPED` is active, eliminating double dynamic dispatch per AST node and token.
fn generate_with_consumer<C: CodeConsumer>(
    ast: &Ast,
    root: NodeId,
    output_format: Format,
    options: &CompilerOptions,
    registry: Option<&mut JSTypeRegistry>,
    tag_as_type_summary: bool,
    tag_as_strict: bool,
    code_generator_factory: Option<&dyn CodeGeneratorFactory>,
    consumer: &mut C,
) {
    if let Some(factory) = code_generator_factory {
        let mut cg = factory.get_code_generator(output_format, consumer, options, registry);
        if tag_as_type_summary {
            cg.tag_as_type_summary();
        }
        if tag_as_strict {
            cg.tag_as_strict();
        }
        cg.add_node(ast, root);
    } else if output_format == Format::TYPED {
        let mut cg = crate::typed_code_generator::TypedCodeGenerator::new(
            consumer,
            options,
            registry.expect("NullPointerException: JSTypeRegistry"),
        );
        if tag_as_type_summary {
            cg.tag_as_type_summary();
        }
        if tag_as_strict {
            cg.tag_as_strict();
        }
        cg.add_node(ast, root);
    } else {
        let mut cg = crate::code_generator::CodeGenerator::new(consumer, options);
        if tag_as_type_summary {
            cg.tag_as_type_summary();
        }
        if tag_as_strict {
            cg.tag_as_strict();
        }
        cg.add_node(ast, root);
    }
}

/// Converts a tree to JS code
// port: CodePrinter#toSource
fn to_source(
    ast: &Ast,
    root: NodeId,
    output_format: Format,
    options: &CompilerOptions,
    license_tracker: Option<&mut dyn LicenseTracker>,
    registry: Option<&mut JSTypeRegistry>,
    tag_as_type_summary: bool,
    tag_as_strict: bool,
    line_break: bool,
    code_generator_factory: Option<&dyn CodeGeneratorFactory>,
) -> SourceAndMappings {
    if output_format == Format::COMPACT {
        let mut cp = CompactCodePrinter::new(
            line_break,
            options.get_line_length_threshold(),
            options.should_gather_source_map_info(),
            options.get_source_map_detail_level(),
            license_tracker,
        );
        if root.is_script(ast) {
            cp.mapped.reserve_for_source_len(root.get_length(ast));
        }
        generate_with_consumer(
            ast,
            root,
            output_format,
            options,
            registry,
            tag_as_type_summary,
            tag_as_strict,
            code_generator_factory,
            &mut cp,
        );
        cp.end_file();
        cp.mapped.finish()
    } else {
        let mut pp = PrettyCodePrinter::new(
            options.get_line_length_threshold(),
            options.should_gather_source_map_info(),
            options.get_source_map_detail_level(),
            license_tracker,
        );
        if root.is_script(ast) {
            pp.mapped.reserve_for_source_len(root.get_length(ast));
        }
        generate_with_consumer(
            ast,
            root,
            output_format,
            options,
            registry,
            tag_as_type_summary,
            tag_as_strict,
            code_generator_factory,
            &mut pp,
        );
        pp.end_file();
        pp.mapped.finish()
    }
}

fn to_source_raw(
    ast: &Ast,
    root: NodeId,
    output_format: Format,
    options: &CompilerOptions,
    license_tracker: Option<&mut dyn LicenseTracker>,
    registry: Option<&mut JSTypeRegistry>,
    tag_as_type_summary: bool,
    tag_as_strict: bool,
    line_break: bool,
    code_generator_factory: Option<&dyn CodeGeneratorFactory>,
) -> RawSourceAndMappings {
    if output_format == Format::COMPACT {
        let mut cp = CompactCodePrinter::new(
            line_break,
            options.get_line_length_threshold(),
            options.should_gather_source_map_info(),
            options.get_source_map_detail_level(),
            license_tracker,
        );
        if root.is_script(ast) {
            cp.mapped.reserve_for_source_len(root.get_length(ast));
        }
        generate_with_consumer(
            ast,
            root,
            output_format,
            options,
            registry,
            tag_as_type_summary,
            tag_as_strict,
            code_generator_factory,
            &mut cp,
        );
        cp.end_file();
        cp.mapped.finish_raw()
    } else {
        let mut pp = PrettyCodePrinter::new(
            options.get_line_length_threshold(),
            options.should_gather_source_map_info(),
            options.get_source_map_detail_level(),
            license_tracker,
        );
        if root.is_script(ast) {
            pp.mapped.reserve_for_source_len(root.get_length(ast));
        }
        generate_with_consumer(
            ast,
            root,
            output_format,
            options,
            registry,
            tag_as_type_summary,
            tag_as_strict,
            code_generator_factory,
            &mut pp,
        );
        pp.end_file();
        pp.mapped.finish_raw()
    }
}
