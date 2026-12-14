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
// Ported from Closure Compiler (https://github.com/google/closure-compiler), commit ab8910a:
//   src/com/google/javascript/jscomp/parsing/parser/LineNumberScanner.java.

use closure_rhino::jscomp_parsing_parser::util::source_position::SourceFileId;
use std::sync::Arc;

use super::{
    source_file::SourceFile,
    util::{SourcePosition, SourceRange},
};

/// Utility for finding line and column offsets within a source file.
pub struct LineNumberScanner {
    source_file: Arc<SourceFile>,
    /// Rust-only: the copyable identity of `source_file` that positions carry.
    source_file_id: SourceFileId,
    last_line: i32,
    last_line_start: i32,
    next_line_start: i32,
}

impl LineNumberScanner {
    // port: LineNumberScanner#<init>
    pub fn new(source_file: Arc<SourceFile>) -> Self {
        Self {
            source_file_id: SourceFileId::register(&source_file),
            source_file,
            last_line: -1,
            last_line_start: -1,
            next_line_start: 0,
        }
    }

    /// Returns the source position of character offset {@code offset}. This class expects this method
    /// to be called with increasing values of {@code offset}, more or less. {@link #rewindTo} must be
    /// called before backing up to a previous line.
    // port: LineNumberScanner#getSourcePosition
    #[inline]
    pub fn get_source_position(&mut self, offset: i32) -> SourcePosition {
        assert!(
            offset >= self.last_line_start,
            "Must call rewindTo before calling getSourcePosition for an earlier line ({} < {})",
            offset,
            self.last_line_start
        );
        if offset >= self.next_line_start {
            self.advance_to_offset(offset);
        }
        SourcePosition::new(
            Some(self.source_file_id),
            offset,
            self.last_line,
            offset - self.last_line_start,
        )
    }

    #[cold]
    fn advance_to_offset(&mut self, offset: i32) {
        while offset >= self.next_line_start {
            self.advance_line();
        }
    }

    // port: LineNumberScanner#getSourceRange
    #[inline]
    pub fn get_source_range(&mut self, start_offset: i32, end_offset: i32) -> SourceRange {
        // Rust-only (performance divergence): almost every token sits on the current cached line,
        // so construct both endpoints inline without calling `get_source_position`.
        if start_offset >= self.last_line_start
            && end_offset >= self.last_line_start
            && start_offset < self.next_line_start
            && end_offset < self.next_line_start
        {
            let src = Some(self.source_file_id);
            let line = self.last_line;
            let line_start = self.last_line_start;
            return SourceRange::new(
                SourcePosition::new(src, start_offset, line, start_offset - line_start),
                SourcePosition::new(src, end_offset, line, end_offset - line_start),
            );
        }
        self.get_source_range_slow(start_offset, end_offset)
    }

    #[cold]
    fn get_source_range_slow(&mut self, start_offset: i32, end_offset: i32) -> SourceRange {
        let start = self.get_source_position(start_offset);
        let end = if end_offset < self.next_line_start && end_offset >= self.last_line_start {
            SourcePosition::new(
                Some(self.source_file_id),
                end_offset,
                self.last_line,
                end_offset - self.last_line_start,
            )
        } else {
            self.get_source_position(end_offset)
        };
        SourceRange::new(start, end)
    }

    /// Rust-only: expose this scanner's registered `SourceFileId`.
    #[inline]
    pub(crate) fn source_file_id(&self) -> SourceFileId {
        self.source_file_id
    }

    /// Call this method to rewind the scanner to an earlier position in the source file. This is
    /// necessary if backing up to a previous line.
    // port: LineNumberScanner#rewindTo
    pub fn rewind_to(&mut self, position: &SourcePosition) {
        assert!(position.source == Some(self.source_file_id));
        if position.offset < self.last_line_start {
            self.last_line = position.line - 1;
            self.next_line_start = position.offset - position.column;
            self.advance_line();
        }
    }

    // port: LineNumberScanner#advanceLine
    #[cold]
    fn advance_line(&mut self) {
        self.last_line += 1;
        self.last_line_start = self.next_line_start;
        // Rust-only (performance divergence): scan the UTF-16 slice once for the next delimiter.
        let rest = &self.source_file.contents.as_units()[self.last_line_start as usize..];
        self.next_line_start = match rest.iter().position(|&ch| Self::is_line_terminator(ch)) {
            Some(end) => {
                let crlf =
                    rest[end] == u16::from(b'\r') && rest.get(end + 1) == Some(&u16::from(b'\n'));
                self.last_line_start + end as i32 + 1 + i32::from(crlf)
            }
            None => i32::MAX,
        };
    }

    // port: LineNumberScanner#isLineTerminator
    #[inline]
    fn is_line_terminator(ch: u16) -> bool {
        // Rust-only (performance divergence): printable ASCII and BMP chars in 0x0E..0x2028
        // fail in a single unsigned range check.
        if ch.wrapping_sub(0x000e) < (0x2028 - 0x000e) {
            return false;
        }
        ch == u16::from(b'\n')
            || ch == u16::from(b'\r')
            || ch == '\u{2028}' as u16
            || ch == '\u{2029}' as u16
    }
}
