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
//   src/com/google/javascript/jscomp/parsing/parser/Scanner.java.

use std::{collections::VecDeque, sync::Arc};

use closure_rhino::java_lang::parse_int;
use closure_rhino::rhino_string_pool::RhinoStringPool;

use super::{
    JsString,
    identifier_token::IdentifierToken,
    identifiers::Identifiers,
    keywords::Keywords,
    line_number_scanner::LineNumberScanner,
    literal_token::LiteralToken,
    source_file::SourceFile,
    string_literal_token::StringLiteralToken,
    template_literal_token::{ErrorLevel, TemplateLiteralToken},
    token::Token,
    token_type::TokenType,
    trees::comment::{self, Comment},
    util::{Reporter, SourcePosition, SourceRange, format_message},
};

const SOURCE_MAPPING_URL_PREFIX_UNITS: [u16; 21] = [
    b'/' as u16,
    b'/' as u16,
    b'#' as u16,
    b' ' as u16,
    b's' as u16,
    b'o' as u16,
    b'u' as u16,
    b'r' as u16,
    b'c' as u16,
    b'e' as u16,
    b'M' as u16,
    b'a' as u16,
    b'p' as u16,
    b'p' as u16,
    b'i' as u16,
    b'n' as u16,
    b'g' as u16,
    b'U' as u16,
    b'R' as u16,
    b'L' as u16,
    b'=' as u16,
];

#[inline]
fn trim_units(mut slice: &[u16]) -> &[u16] {
    while let Some(&first) = slice.first() {
        if first <= u16::from(b' ') {
            slice = &slice[1..];
        } else {
            break;
        }
    }
    while let Some(&last) = slice.last() {
        if last <= u16::from(b' ') {
            slice = &slice[..slice.len() - 1];
        } else {
            break;
        }
    }
    slice
}

pub trait CommentRecorder {
    // port: Scanner.CommentRecorder#recordComment
    fn record_comment(&mut self, type_: comment::Type, range: SourceRange, value: JsString);
}

// Rust-only (performance divergence): store recorded comments directly on Scanner without
// Rc<RefCell<dyn CommentRecorder>>, and when `!preserve_non_jsdoc_comments`, scan
// `//# sourceMappingURL=` directly on `&[u16]` and skip allocating `JsString` / `SourceRange`
// for discarded LINE/BLOCK/SHEBANG comments.
pub(crate) struct CommentStore {
    pub(crate) comments: Vec<Comment>,
    last_comment_end_offset: i32,
    pub(crate) source_map_url: Option<JsString>,
    preserve_non_jsdoc_comments: bool,
}

impl CommentStore {
    fn new(preserve_non_jsdoc_comments: bool) -> Self {
        Self {
            comments: Vec::new(),
            last_comment_end_offset: -1,
            source_map_url: None,
            preserve_non_jsdoc_comments,
        }
    }
}

// Scans javascript source code into tokens. All entrypoints assume the caller is not expecting a
// regular expression literal except for nextRegularExpressionLiteralToken.
//
// <p>7 Lexical Conventions
pub struct Scanner {
    error_reporter: Reporter,
    source: Arc<SourceFile>,
    line_number_scanner: LineNumberScanner,
    contents_length: i32,
    // Rust-only (performance divergence): store 1-token lookahead inline so `peek_type()` and
    // `next_token()` avoid heap indirection and `VecDeque` allocation on the common path.
    peek0: Option<Token>,
    current_tokens: VecDeque<Token>,
    // Rust-only (performance divergence): a small direct-mapped cache for repeated
    // ASCII identifiers. Keep the allocation out of parsers for small files.
    identifiers: Option<Box<[Option<JsString>; 256]>>,
    index: i32,
    comment_store: CommentStore,
    type_parameter_level: i32,
}

impl Scanner {
    // port: Scanner#<init>
    pub(crate) fn new(
        error_reporter: Reporter,
        preserve_non_jsdoc_comments: bool,
        file: Arc<SourceFile>,
        offset: i32,
    ) -> Self {
        Self {
            error_reporter,
            comment_store: CommentStore::new(preserve_non_jsdoc_comments),
            line_number_scanner: LineNumberScanner::new(file.clone()),
            // To help reason about the expected JVM performance unwrap "file" values.
            // The scanner is key to the parsing speed.
            contents_length: file.contents.length() as i32,
            identifiers: (file.contents.length() >= 4096)
                .then(|| Box::new(std::array::from_fn(|_| None))),
            source: file,
            peek0: None,
            current_tokens: VecDeque::new(),
            index: offset,
            type_parameter_level: 0,
        }
    }
    #[inline]
    pub(crate) fn source_file_id(
        &self,
    ) -> closure_rhino::jscomp_parsing_parser::util::source_position::SourceFileId {
        self.line_number_scanner.source_file_id()
    }
    #[inline]
    pub(crate) fn comments(&self) -> &[Comment] {
        &self.comment_store.comments
    }
    #[inline]
    pub(crate) fn take_comments(&mut self) -> Vec<Comment> {
        std::mem::take(&mut self.comment_store.comments)
    }
    #[inline]
    pub(crate) fn source_map_url(&self) -> Option<JsString> {
        self.comment_store.source_map_url.clone()
    }
    // port: Scanner#getFile
    pub fn get_file(&self) -> Arc<SourceFile> {
        self.source.clone()
    }
    // port: Scanner#getOffset
    pub fn get_offset(&mut self) -> i32 {
        self.peek0
            .as_ref()
            .map_or(self.index, |token| token.location.start.offset)
    }
    // port: Scanner#setPosition
    pub fn set_position(&mut self, position: SourcePosition) {
        self.line_number_scanner.rewind_to(&position);
        self.peek0 = None;
        self.current_tokens.clear();
        self.index = position.offset;
    }
    // port: Scanner#getPosition
    pub fn get_position(&mut self) -> SourcePosition {
        match &self.peek0 {
            Some(token) => token.location.start,
            None => self.get_position_at(self.index),
        }
    }
    // port: Scanner#getPosition
    fn get_position_at(&mut self, offset: i32) -> SourcePosition {
        self.line_number_scanner.get_source_position(offset)
    }
    // port: Scanner#getTokenRange
    #[inline]
    fn get_token_range(&mut self, start_offset: i32) -> SourceRange {
        self.line_number_scanner
            .get_source_range(start_offset, self.index)
    }
    /// Prefer this to {@link #getTokenRange(int)} when the token might span multiple lines.
    // port: Scanner#getTokenRange
    fn get_token_range_at(&mut self, position: SourcePosition) -> SourceRange {
        self.line_number_scanner.rewind_to(&position);
        self.line_number_scanner
            .get_source_range(position.offset, self.index)
    }
    // port: Scanner#nextToken
    #[inline]
    pub fn next_token(&mut self) -> Token {
        // Rust-only (performance divergence): consume an owned token without cloning its text.
        if let Some(token) = self.peek0.take() {
            if !self.current_tokens.is_empty() {
                self.peek0 = self.current_tokens.pop_front();
            }
            token
        } else {
            self.scan_token()
        }
    }
    /// Rust-only (performance divergence): a parser discarding matched
    /// punctuation only needs the end position. Leave mismatches and deeper
    /// lookahead to next_token so error reporting and queue order are unchanged.
    #[inline]
    pub(super) fn discard_peeked(&mut self, expected: TokenType) -> Option<SourcePosition> {
        let token = self.peek0.as_ref()?;
        if token.type_ != expected || !self.current_tokens.is_empty() {
            return None;
        }
        let end = token.location.end;
        self.peek0 = None;
        Some(end)
    }

    // port: Scanner#clearTokenLookahead
    fn clear_token_lookahead(&mut self) {
        if let Some(token) = &self.peek0 {
            self.set_position(token.location.start);
        }
    }
    // port: Scanner#nextRegularExpressionLiteralToken
    pub fn next_regular_expression_literal_token(&mut self) -> Token {
        self.clear_token_lookahead();
        let begin_token = self.index;
        // leading '/'
        self.next_char();
        // body
        if !self.skip_regular_expression_body() {
            return LiteralToken::new_source_backed(
                TokenType::REGULAR_EXPRESSION,
                self.get_token_range(begin_token),
                false,
            );
        }
        // separating '/'
        if self.peek_char() != u16::from(b'/') {
            self.report_error("Expected '/' in regular expression literal", &[]);
            return LiteralToken::new_source_backed(
                TokenType::REGULAR_EXPRESSION,
                self.get_token_range(begin_token),
                false,
            );
        }
        self.next_char();
        // flags
        while Identifiers::is_identifier_part(self.peek_char()) {
            self.next_char();
        }
        LiteralToken::new_source_backed(
            TokenType::REGULAR_EXPRESSION,
            self.get_token_range(begin_token),
            false,
        )
    }
    // port: Scanner#nextTemplateLiteralToken
    pub fn next_template_literal_token(&mut self) -> Token {
        let token = self.next_token();
        if self.is_at_end() || token.type_ != TokenType::CLOSE_CURLY {
            let position = self.get_position_at(self.index);
            self.report_error_at(
                position,
                "Expected '}' after expression in template literal",
                &[],
            );
        }
        self.next_template_literal_token_shared(
            TokenType::TEMPLATE_TAIL,
            TokenType::TEMPLATE_MIDDLE,
        )
    }
    // port: Scanner#skipRegularExpressionBody
    fn skip_regular_expression_body(&mut self) -> bool {
        if !Self::is_regular_expression_first_char(self.peek_char()) {
            self.report_error("Expected regular expression first char", &[]);
            return false;
        }
        if !self.skip_regular_expression_char() {
            return false;
        }
        while !self.is_at_end() && Self::is_regular_expression_char(self.peek_char()) {
            if !self.skip_regular_expression_char() {
                return false;
            }
        }
        true
    }
    // port: Scanner#skipRegularExpressionChar
    fn skip_regular_expression_char(&mut self) -> bool {
        match self.peek_char() {
            ch if ch == u16::from(b'\\') => self.skip_regular_expression_backslash_sequence(),
            ch if ch == u16::from(b'[') => self.skip_regular_expression_class(),
            _ => {
                self.next_char();
                true
            }
        }
    }
    // port: Scanner#skipRegularExpressionBackslashSequence
    fn skip_regular_expression_backslash_sequence(&mut self) -> bool {
        // TODO(tbreisacher): Warn if this is an unnecessary escape, like we do for string literals.
        self.next_char();
        if Self::is_line_terminator(self.peek_char()) {
            self.report_error("New line not allowed in regular expression literal", &[]);
            return false;
        }
        self.next_char();
        true
    }
    // port: Scanner#skipRegularExpressionClass
    fn skip_regular_expression_class(&mut self) -> bool {
        self.next_char();
        while !self.is_at_end() && self.peek_regular_expression_class_char() {
            if !self.skip_regular_expression_class_char() {
                return false;
            }
        }
        if self.peek_char() != u16::from(b']') {
            self.report_error("']' expected", &[]);
            return false;
        }
        self.next_char();
        true
    }
    // port: Scanner#peekRegularExpressionClassChar
    fn peek_regular_expression_class_char(&self) -> bool {
        self.peek_char() != u16::from(b']') && !Self::is_line_terminator(self.peek_char())
    }
    // port: Scanner#skipRegularExpressionClassChar
    fn skip_regular_expression_class_char(&mut self) -> bool {
        if self.peek(u16::from(b'\\')) {
            return self.skip_regular_expression_backslash_sequence();
        }
        self.next_char();
        true
    }
    // port: Scanner#isRegularExpressionFirstChar
    fn is_regular_expression_first_char(ch: u16) -> bool {
        Self::is_regular_expression_char(ch) && ch != u16::from(b'*')
    }
    // port: Scanner#isRegularExpressionChar
    fn is_regular_expression_char(ch: u16) -> bool {
        match ch {
            ch if ch == u16::from(b'/') => false,
            ch if ch == u16::from(b'\\') || ch == u16::from(b'[') => true,
            _ => !Self::is_line_terminator(ch),
        }
    }
    // port: Scanner#peekToken
    pub fn peek_token(&mut self) -> Token {
        self.peek_token_at(0)
    }
    // port: Scanner#peekToken
    pub fn peek_token_at(&mut self, index: usize) -> Token {
        self.peek_token_ref_at(index).clone()
    }
    /// Not in Java: `peekToken(0)` from the inline slot without `VecDeque` indirection.
    #[inline]
    pub fn peek_token_ref_0(&mut self) -> &Token {
        if self.peek0.is_none() {
            return self.fill_lookahead();
        }
        self.peek0.as_ref().unwrap()
    }

    // Rust-only (performance divergence): keep the code for constructing and
    // storing a token out of every inlined lookahead check in the parser.
    #[inline(never)]
    fn fill_lookahead(&mut self) -> &Token {
        let token = self.scan_token();
        self.peek0.insert(token)
    }

    /// Not in Java: `peekToken(index)` without cloning the token (its source positions hold
    /// reference-counted pointers), for the parser's very frequent peeks.
    #[inline]
    pub fn peek_token_ref_at(&mut self, index: usize) -> &Token {
        if index == 0 {
            return self.peek_token_ref_0();
        }
        if self.peek0.is_none() {
            self.fill_lookahead();
        }
        while self.current_tokens.len() < index {
            let token = self.scan_token();
            self.current_tokens.push_back(token);
        }
        &self.current_tokens[index - 1]
    }
    // port: Scanner#isAtEnd
    #[inline]
    fn is_at_end(&self) -> bool {
        !self.is_valid_index(self.index)
    }
    // port: Scanner#isValidIndex
    #[inline]
    fn is_valid_index(&self, index: i32) -> bool {
        index >= 0 && index < self.contents_length
    }
    // 7.2 White Space
    // Returns true if the whitespace that was skipped included any line terminators.
    // port: Scanner#skipWhitespace
    #[allow(dead_code)] // Inlined into `scan_token` fast path.
    #[inline]
    fn skip_whitespace(&mut self) -> bool {
        // Rust-only (performance divergence): scan the UTF-16 slice directly instead of
        // calling `is_at_end` + `peek_whitespace` + `next_char` per whitespace code unit.
        let units = self.source.contents.as_units();
        let mut i = self.index as usize;
        let len = units.len();
        let mut found_line_terminator = false;
        while i < len {
            let ch = units[i];
            if ch == u16::from(b' ') || ch == u16::from(b'\t') {
                i += 1;
            } else if ch == u16::from(b'\n') || ch == u16::from(b'\r') {
                found_line_terminator = true;
                i += 1;
            } else if ch <= 0x0020 {
                if ch == u16::from(b'\x0b') || ch == u16::from(b'\x0c') {
                    i += 1;
                } else {
                    break;
                }
            } else if ch < 0x0080 {
                break;
            } else if ch == '\u{2028}' as u16 || ch == '\u{2029}' as u16 {
                found_line_terminator = true;
                i += 1;
            } else if ch == '\u{00a0}' as u16 || ch == '\u{feff}' as u16 || ch == '\u{3000}' as u16
            {
                i += 1;
            } else {
                break;
            }
        }
        self.index = i as i32;
        found_line_terminator
    }
    // 7.3 Line Terminators
    // port: Scanner#isLineTerminator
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
    // 7.4 Comments
    // port: Scanner#skipComments
    #[allow(dead_code)] // Inlined into `scan_token` fast path.
    #[inline]
    fn skip_comments(&mut self) {
        // Rust-only (performance divergence): fast-skip whitespace and only dispatch to comment
        // handling when the next character can actually begin a comment (`/` `<` `-` `#`).
        loop {
            let is_start_of_line = self.skip_whitespace();
            let idx = self.index as usize;
            let units = self.source.contents.as_units();
            if idx >= units.len() {
                return;
            }
            let ch = units[idx];
            if ch != u16::from(b'/')
                && ch != u16::from(b'<')
                && ch != u16::from(b'-')
                && ch != u16::from(b'#')
            {
                return;
            }
            if !self.skip_comment_at_char(ch, is_start_of_line) {
                return;
            }
        }
    }
    // port: Scanner#skipComment
    #[cold]
    fn skip_comment_at_char(&mut self, ch: u16, is_start_of_line: bool) -> bool {
        match ch as u8 {
            b'/' => match self.peek_char_at(1) {
                c if c == u16::from(b'/') => {
                    self.skip_single_line_comment();
                    true
                }
                c if c == u16::from(b'*') => {
                    self.skip_multi_line_comment();
                    true
                }
                _ => false,
            },
            // Check if this is the start of an HTML comment ("<!--").
            // http://www.w3.org/TR/REC-html40/interact/scripts.html#h-18.3.2
            b'<' if self.peek_char_at(1) == u16::from(b'!')
                && self.peek_char_at(2) == u16::from(b'-')
                && self.peek_char_at(3) == u16::from(b'-') =>
            {
                self.report_html_comment_warning();
                self.skip_single_line_comment();
                true
            }
            // Check if this is the start of an HTML comment ("-->").
            // Note that the spec does not require us to check for this case,
            // but there is some legacy code that depends on this behavior.
            b'-' if is_start_of_line
                && self.peek_char_at(1) == u16::from(b'-')
                && self.peek_char_at(2) == u16::from(b'>') =>
            {
                self.report_html_comment_warning();
                self.skip_single_line_comment();
                true
            }
            b'#' if self.index == 0 && self.peek_char_at(1) == u16::from(b'!') => {
                self.skip_single_line_comment_type(comment::Type::SHEBANG);
                true
            }
            _ => false,
        }
    }
    // port: Scanner#reportHtmlCommentWarning
    fn report_html_comment_warning(&mut self) {
        self.report_warning("In some cases, '<!--' and '-->' are treated as a '//' for legacy reasons. Removing this from your code is safe for all browsers currently in use.", &[]);
    }
    // port: Scanner#skipSingleLineComment
    fn skip_single_line_comment(&mut self) {
        self.skip_single_line_comment_type(comment::Type::LINE);
    }
    // port: Scanner#skipSingleLineComment
    fn skip_single_line_comment_type(&mut self, type_: comment::Type) {
        let start_offset = self.index;
        let units = self.source.contents.as_units();
        let rest = &units[start_offset as usize..];
        self.index += LineNumberScanner::find_line_terminator(rest).unwrap_or(rest.len()) as i32;
        if self.index <= self.comment_store.last_comment_end_offset {
            return;
        }
        self.comment_store.last_comment_end_offset = self.index;
        // Rust-only (performance divergence): inspect `//# sourceMappingURL=` directly on
        // `&[u16]` and skip range computation + `JsString` allocation for discarded line comments.
        let raw = &units[start_offset as usize..self.index as usize];
        let trimmed = trim_units(raw);
        if trimmed.len() >= SOURCE_MAPPING_URL_PREFIX_UNITS.len()
            && trimmed[..SOURCE_MAPPING_URL_PREFIX_UNITS.len()] == SOURCE_MAPPING_URL_PREFIX_UNITS
        {
            self.comment_store.source_map_url = Some(JsString::from_slice(
                &trimmed[SOURCE_MAPPING_URL_PREFIX_UNITS.len()..],
            ));
        }
        if !self.comment_store.preserve_non_jsdoc_comments {
            return;
        }
        let value = JsString::from_slice(trimmed);
        let range = self
            .line_number_scanner
            .get_source_range(start_offset, self.index);
        self.comment_store
            .comments
            .push(Comment::new(value, range, type_));
    }
    // port: Scanner#skipMultiLineComment
    fn skip_multi_line_comment(&mut self) {
        let start_offset = self.index;
        // Rust-only (performance divergence): find the terminator in the source slice. Computing
        // the comment's range below still accounts for every intervening line break.
        let units = self.source.contents.as_units();
        let rest = &units[start_offset as usize + 2..];
        if let Some(end) = rest
            .windows(2)
            .position(|pair| pair == [u16::from(b'*'), u16::from(b'/')])
        {
            self.index = start_offset + end as i32 + 4;
            if self.index <= self.comment_store.last_comment_end_offset {
                return;
            }
            self.comment_store.last_comment_end_offset = self.index;
            let mut type_ = comment::Type::BLOCK;
            if self.index - start_offset > 4 {
                let third = units[(start_offset + 2) as usize];
                if third == u16::from(b'*') {
                    type_ = comment::Type::JSDOC;
                } else if third == u16::from(b'!') {
                    type_ = comment::Type::IMPORTANT;
                }
            }
            if type_ == comment::Type::BLOCK && !self.comment_store.preserve_non_jsdoc_comments {
                return;
            }
            let raw = &units[start_offset as usize..self.index as usize];
            let value = JsString::from_slice(trim_units(raw));
            let range = self
                .line_number_scanner
                .get_source_range(start_offset, self.index);
            self.comment_store
                .comments
                .push(Comment::new(value, range, type_));
        } else {
            self.index = self.contents_length;
            self.report_error("unterminated comment", &[]);
        }
    }

    // port: Scanner#scanToken
    fn scan_token(&mut self) -> Token {
        // Rust-only (performance divergence): inline the common ASCII-whitespace / no-comment
        // fast path on a single `&[u16]` borrow before dispatching on the first code unit.
        let ch = loop {
            let units = self.source.contents.as_units();
            let len = units.len();
            let mut i = self.index as usize;
            let mut found_line_terminator = false;
            while i < len {
                let c = units[i];
                if c.wrapping_sub(0x21) < 0x80 - 0x21 {
                    break;
                } else if c == u16::from(b' ') || c == u16::from(b'\t') {
                    i += 1;
                } else if c == u16::from(b'\n') || c == u16::from(b'\r') {
                    found_line_terminator = true;
                    i += 1;
                } else if c == u16::from(b'\x0b')
                    || c == u16::from(b'\x0c')
                    || c == '\u{00a0}' as u16
                    || c == '\u{feff}' as u16
                    || c == '\u{3000}' as u16
                {
                    i += 1;
                } else if c == '\u{2028}' as u16 || c == '\u{2029}' as u16 {
                    found_line_terminator = true;
                    i += 1;
                } else {
                    break;
                }
            }
            self.index = i as i32;
            if i >= len {
                return self.create_token(TokenType::END_OF_FILE, i as i32);
            }
            let c = units[i];
            if c != u16::from(b'/')
                && c != u16::from(b'<')
                && c != u16::from(b'-')
                && c != u16::from(b'#')
            {
                break c;
            }
            if !self.skip_comment_at_char(c, found_line_terminator) {
                break c;
            }
        };
        let begin_token = self.index;
        self.index = begin_token + 1;
        // Rust-only (performance divergence): dispatch ASCII characters via a dense byte match
        // (jump table) and fast-path plain ASCII identifiers/keywords directly.
        if ch >= 128 {
            return self.scan_identifier_or_keyword(begin_token, ch);
        }
        match ch as u8 {
            b'a'..=b'z' | b'A'..=b'Z' | b'_' | b'$' => {
                self.scan_ascii_identifier_or_keyword(begin_token, ch)
            }
            b'{' => self.create_token(TokenType::OPEN_CURLY, begin_token),
            b'}' => self.create_token(TokenType::CLOSE_CURLY, begin_token),
            b'(' => self.create_token(TokenType::OPEN_PAREN, begin_token),
            b')' => self.create_token(TokenType::CLOSE_PAREN, begin_token),
            b'[' => self.create_token(TokenType::OPEN_SQUARE, begin_token),
            b']' => self.create_token(TokenType::CLOSE_SQUARE, begin_token),
            b'.' => {
                if Self::is_decimal_digit(self.peek_char()) {
                    return self.scan_number_post_period(begin_token);
                }

                // Harmony spread operator
                if self.peek(u16::from(b'.')) && self.peek_char_at(1) == u16::from(b'.') {
                    self.next_char();
                    self.next_char();
                    return self.create_token(TokenType::ELLIPSIS, begin_token);
                }

                self.create_token(TokenType::PERIOD, begin_token)
            }
            b';' => self.create_token(TokenType::SEMI_COLON, begin_token),
            b',' => self.create_token(TokenType::COMMA, begin_token),
            b'~' => self.create_token(TokenType::TILDE, begin_token),
            b'?' => {
                if self.peek(u16::from(b'?')) {
                    // see ??
                    self.next_char();
                    if self.peek(u16::from(b'=')) {
                        self.next_char();
                        return self.create_token(TokenType::QUESTION_QUESTION_EQUAL, begin_token);
                    }
                    return self.create_token(TokenType::QUESTION_QUESTION, begin_token);
                }
                if self.peek(u16::from(b'.')) {
                    // see ?.
                    if !Self::is_decimal_digit(self.peek_char_at(1)) {
                        self.next_char();
                        // a?.1:2 should be a ? 0.1 : 2 not a ?. 1 : 2 (syntax error)
                        return self.create_token(TokenType::QUESTION_DOT, begin_token);
                    }
                }
                self.create_token(TokenType::QUESTION, begin_token)
            }
            b':' => self.create_token(TokenType::COLON, begin_token),
            b'<' => match self.peek_char() {
                ch if ch == u16::from(b'<') => {
                    self.next_char();
                    if self.peek(u16::from(b'=')) {
                        self.next_char();
                        return self.create_token(TokenType::LEFT_SHIFT_EQUAL, begin_token);
                    }
                    self.create_token(TokenType::LEFT_SHIFT, begin_token)
                }
                ch if ch == u16::from(b'=') => {
                    self.next_char();
                    self.create_token(TokenType::LESS_EQUAL, begin_token)
                }
                _ => self.create_token(TokenType::OPEN_ANGLE, begin_token),
            },
            b'>' => {
                if self.type_parameter_level > 0 {
                    return self.create_token(TokenType::CLOSE_ANGLE, begin_token);
                }
                match self.peek_char() {
                    ch if ch == u16::from(b'>') => {
                        self.next_char();
                        match self.peek_char() {
                            ch if ch == u16::from(b'=') => {
                                self.next_char();
                                self.create_token(TokenType::RIGHT_SHIFT_EQUAL, begin_token)
                            }
                            ch if ch == u16::from(b'>') => {
                                self.next_char();
                                if self.peek(u16::from(b'=')) {
                                    self.next_char();
                                    return self.create_token(
                                        TokenType::UNSIGNED_RIGHT_SHIFT_EQUAL,
                                        begin_token,
                                    );
                                }
                                self.create_token(TokenType::UNSIGNED_RIGHT_SHIFT, begin_token)
                            }
                            _ => self.create_token(TokenType::RIGHT_SHIFT, begin_token),
                        }
                    }
                    ch if ch == u16::from(b'=') => {
                        self.next_char();
                        self.create_token(TokenType::GREATER_EQUAL, begin_token)
                    }
                    _ => self.create_token(TokenType::CLOSE_ANGLE, begin_token),
                }
            }
            b'=' => match self.peek_char() {
                ch if ch == u16::from(b'=') => {
                    self.next_char();
                    if self.peek(u16::from(b'=')) {
                        self.next_char();
                        return self.create_token(TokenType::EQUAL_EQUAL_EQUAL, begin_token);
                    }
                    self.create_token(TokenType::EQUAL_EQUAL, begin_token)
                }
                ch if ch == u16::from(b'>') => {
                    self.next_char();
                    self.create_token(TokenType::ARROW, begin_token)
                }
                _ => self.create_token(TokenType::EQUAL, begin_token),
            },
            b'!' => {
                if self.peek(u16::from(b'=')) {
                    self.next_char();
                    if self.peek(u16::from(b'=')) {
                        self.next_char();
                        return self.create_token(TokenType::NOT_EQUAL_EQUAL, begin_token);
                    }
                    return self.create_token(TokenType::NOT_EQUAL, begin_token);
                }
                self.create_token(TokenType::BANG, begin_token)
            }
            b'*' => {
                if self.peek(u16::from(b'=')) {
                    self.next_char();
                    return self.create_token(TokenType::STAR_EQUAL, begin_token);
                } else if self.peek(u16::from(b'*')) {
                    self.next_char();
                    // '**' seen so far
                    if self.peek(u16::from(b'=')) {
                        self.next_char();
                        return self.create_token(TokenType::STAR_STAR_EQUAL, begin_token);
                    } else {
                        return self.create_token(TokenType::STAR_STAR, begin_token);
                    }
                }
                self.create_token(TokenType::STAR, begin_token)
            }
            b'%' => {
                if self.peek(u16::from(b'=')) {
                    self.next_char();
                    return self.create_token(TokenType::PERCENT_EQUAL, begin_token);
                }
                self.create_token(TokenType::PERCENT, begin_token)
            }
            b'^' => {
                if self.peek(u16::from(b'=')) {
                    self.next_char();
                    return self.create_token(TokenType::CARET_EQUAL, begin_token);
                }
                self.create_token(TokenType::CARET, begin_token)
            }
            b'/' => {
                if self.peek(u16::from(b'=')) {
                    self.next_char();
                    return self.create_token(TokenType::SLASH_EQUAL, begin_token);
                }
                self.create_token(TokenType::SLASH, begin_token)
            }
            b'+' => match self.peek_char() {
                ch if ch == u16::from(b'+') => {
                    self.next_char();
                    self.create_token(TokenType::PLUS_PLUS, begin_token)
                }
                ch if ch == u16::from(b'=') => {
                    self.next_char();
                    self.create_token(TokenType::PLUS_EQUAL, begin_token)
                }
                _ => self.create_token(TokenType::PLUS, begin_token),
            },
            b'-' => match self.peek_char() {
                ch if ch == u16::from(b'-') => {
                    self.next_char();
                    self.create_token(TokenType::MINUS_MINUS, begin_token)
                }
                ch if ch == u16::from(b'=') => {
                    self.next_char();
                    self.create_token(TokenType::MINUS_EQUAL, begin_token)
                }
                _ => self.create_token(TokenType::MINUS, begin_token),
            },
            b'&' => match self.peek_char() {
                ch if ch == u16::from(b'&') => {
                    self.next_char();
                    if self.peek(u16::from(b'=')) {
                        self.next_char();
                        return self.create_token(TokenType::AND_EQUAL, begin_token);
                    }
                    self.create_token(TokenType::AND, begin_token)
                }
                ch if ch == u16::from(b'=') => {
                    self.next_char();
                    self.create_token(TokenType::AMPERSAND_EQUAL, begin_token)
                }
                _ => self.create_token(TokenType::AMPERSAND, begin_token),
            },
            b'|' => match self.peek_char() {
                ch if ch == u16::from(b'|') => {
                    self.next_char();
                    if self.peek(u16::from(b'=')) {
                        self.next_char();
                        return self.create_token(TokenType::OR_EQUAL, begin_token);
                    }
                    self.create_token(TokenType::OR, begin_token)
                }
                ch if ch == u16::from(b'=') => {
                    self.next_char();
                    self.create_token(TokenType::BAR_EQUAL, begin_token)
                }
                _ => self.create_token(TokenType::BAR, begin_token),
            },
            b'#' => {
                // Shebang is not actually ever parsed here (when used correctly, it's handled above in the
                // skipComments() call) so its token is an error.
                if self.peek(u16::from(b'!')) {
                    let position = self.get_position_at(self.index);
                    self.report_error_at(
                        position,
                        "Shebang comment must be at the start of the file",
                        &[],
                    );
                    return self.create_token(TokenType::ERROR, begin_token);
                }
                // Handle private identifiers.
                self.scan_identifier_or_keyword(begin_token, ch)
            }
            // TODO: add NumberToken
            // TODO: character following NumericLiteral must not be an IdentifierStart or DecimalDigit
            b'0' => self.scan_post_zero(begin_token),
            b'1'..=b'9' => self.scan_post_digit(begin_token),
            b'"' | b'\'' => self.scan_string_literal(begin_token, ch),
            b'`' => self.scan_template_literal(begin_token),
            _ => self.scan_identifier_or_keyword(begin_token, ch),
        }
    }
    /// Rust-only (performance divergence): fast-path unescaped ASCII identifiers and keywords
    /// starting with `[A-Za-z_$]`, falling back to `scan_identifier_or_keyword` on escapes or
    /// non-ASCII code units.
    #[inline]
    fn scan_ascii_identifier_or_keyword(&mut self, begin_token: i32, first_ch: u16) -> Token {
        let units = self.source.contents.as_units();
        let len = units.len();
        let mut i = self.index as usize;
        while i < len {
            let c = units[i];
            if c < 128 && super::identifiers::ASCII_ID_PART[c as usize] {
                i += 1;
            } else {
                break;
            }
        }
        if i < len && (units[i] >= 128 || units[i] == u16::from(b'\\')) {
            return self.scan_identifier_or_keyword(begin_token, first_ch);
        }
        self.index = i as i32;
        let slice = &units[begin_token as usize..i];
        // A single ASCII unit goes straight to the pool's one-character table.
        // For longer spellings, verify the entire slice before skipping keyword
        // recognition and interning. Keywords never enter this cache.
        let slot = if slice.len() > 1
            && let Some(cache) = &mut self.identifiers
        {
            let mask = cache.len() - 1;
            let index = usize::from(first_ch) * 7
                + (slice.len() & mask) * 31
                + usize::from(slice[slice.len() - 1]);
            Some(&mut cache[index & mask])
        } else {
            None
        };
        let value = if let Some(Some(cached)) = slot.as_deref()
            && cached.as_units() == slice
        {
            cached.clone()
        } else {
            if let Some(k) = Keywords::get_by_units(slice) {
                return Token::new(k.type_(), self.get_token_range(begin_token));
            }
            let name = RhinoStringPool::add_or_get_slice(slice);
            if let Some(slot) = slot {
                *slot = Some(name.clone());
            }
            name
        };
        IdentifierToken::new_non_private(self.get_token_range(begin_token), value)
    }
    // port: Scanner#scanNumberPostPeriod
    fn scan_number_post_period(&mut self, begin_token: i32) -> Token {
        let has_sep = self.skip_decimal_digits();
        self.scan_exponent_of_numeric_literal(begin_token, has_sep)
    }
    // port: Scanner#scanPostDigit
    fn scan_post_digit(&mut self, begin_token: i32) -> Token {
        let has_sep = self.skip_decimal_digits();
        if self.peek(u16::from(b'n')) {
            self.next_char();
            return LiteralToken::new_source_backed(
                TokenType::BIGINT,
                self.get_token_range(begin_token),
                has_sep,
            );
        }
        self.scan_fractional_numeric_literal(begin_token, has_sep)
    }
    // port: Scanner#scanPostZero
    fn scan_post_zero(&mut self, begin_token: i32) -> Token {
        match self.peek_char() {
            ch if ch == u16::from(b'b') || ch == u16::from(b'B') => {
                // binary
                self.next_char();
                if !Self::is_binary_digit(self.peek_char()) {
                    self.report_error(
                        "Binary Integer Literal must contain at least one digit",
                        &[],
                    );
                }
                let has_sep = self.skip_binary_digits();
                let is_big_int = self.peek(u16::from(b'n'));
                if is_big_int {
                    self.next_char();
                }
                LiteralToken::new_source_backed(
                    if is_big_int {
                        TokenType::BIGINT
                    } else {
                        TokenType::NUMBER
                    },
                    self.get_token_range(begin_token),
                    has_sep,
                )
            }
            ch if ch == u16::from(b'o') || ch == u16::from(b'O') => {
                // octal
                self.next_char();
                if !Self::is_octal_digit(self.peek_char()) {
                    self.report_error("Octal Integer Literal must contain at least one digit", &[]);
                }
                let has_sep = self.skip_octal_digits();
                if self.peek(u16::from(b'8')) || self.peek(u16::from(b'9')) {
                    self.report_error("Invalid octal digit in octal literal.", &[]);
                }
                let is_big_int = self.peek(u16::from(b'n'));
                if is_big_int {
                    self.next_char();
                }
                LiteralToken::new_source_backed(
                    if is_big_int {
                        TokenType::BIGINT
                    } else {
                        TokenType::NUMBER
                    },
                    self.get_token_range(begin_token),
                    has_sep,
                )
            }
            ch if ch == u16::from(b'x') || ch == u16::from(b'X') => {
                self.next_char();
                if !self.peek_hex_digit() {
                    self.report_error("Hex Integer Literal must contain at least one digit", &[]);
                }
                let has_sep = self.skip_hex_digits();
                let is_big_int = self.peek(u16::from(b'n'));
                if is_big_int {
                    self.next_char();
                }
                LiteralToken::new_source_backed(
                    if is_big_int {
                        TokenType::BIGINT
                    } else {
                        TokenType::NUMBER
                    },
                    self.get_token_range(begin_token),
                    has_sep,
                )
            }
            ch if ch == u16::from(b'e') || ch == u16::from(b'E') => {
                self.scan_exponent_of_numeric_literal(begin_token, false)
            }
            ch if ch == u16::from(b'.') => self.scan_fractional_numeric_literal(begin_token, false),
            ch if (u16::from(b'0')..=u16::from(b'9')).contains(&ch) => {
                let mut has_sep = self.skip_decimal_digits();
                if self.peek(u16::from(b'.')) {
                    self.next_char();
                    has_sep |= self.skip_decimal_digits_leading(/* hasLeadingDigit= */ false);
                }
                if self.peek(u16::from(b'n')) {
                    self.report_error("SyntaxError: nonzero BigInt can't have leading zero", &[]);
                }
                LiteralToken::new_source_backed(
                    TokenType::NUMBER,
                    self.get_token_range(begin_token),
                    has_sep,
                )
            }
            ch if ch == u16::from(b'n') => {
                self.next_char();
                LiteralToken::new_source_backed(
                    TokenType::BIGINT,
                    self.get_token_range(begin_token),
                    false,
                )
            }
            _ => LiteralToken::new_source_backed(
                TokenType::NUMBER,
                self.get_token_range(begin_token),
                false,
            ),
        }
    }
    // port: Scanner#createToken
    #[inline]
    fn create_token(&mut self, type_: TokenType, begin_token: i32) -> Token {
        Token::new(type_, self.get_token_range(begin_token))
    }
    // port: Scanner#scanIdentifierOrKeyword
    fn scan_identifier_or_keyword(&mut self, begin_token: i32, mut ch: u16) -> Token {
        // NOTE: This code previously used a StringBuilder to collect the characters of the identifier
        // or keyword. Recording the staring position and using contents.substring() below instead was
        // found to eliminate 1.84% of all JVM "frequently collected garbage" in the compilation of a
        // large project.
        let value_start_index = self.index - 1;
        let mut contains_unicode_escape = ch == u16::from(b'\\');
        let mut braced_unicode_escape = false;
        let is_private_identifier = ch == u16::from(b'#');
        let mut unicode_escape_len = if contains_unicode_escape { 1 } else { 0 };
        // Rust-only (performance divergence): consume an unescaped run directly from the source.
        // A backslash resumes the escape state machine at the same input position.
        if !contains_unicode_escape {
            let rest = &self.source.contents.as_units()[self.index as usize..];
            self.index += rest
                .iter()
                .position(|&c| !Identifiers::is_identifier_part(c))
                .unwrap_or(rest.len()) as i32;
        }
        ch = self.peek_char();
        while Identifiers::is_identifier_part(ch)
            || ch == u16::from(b'\\')
            || (ch == u16::from(b'{') && unicode_escape_len == 2)
            || (ch == u16::from(b'}') && braced_unicode_escape)
        {
            if ch == u16::from(b'\\') {
                contains_unicode_escape = true;
            }
            // Update length of current Unicode escape.
            if ch == u16::from(b'\\') || unicode_escape_len > 0 {
                unicode_escape_len += 1;
            }
            // Enter Unicode point escape.
            if ch == u16::from(b'{') {
                braced_unicode_escape = true;
            }
            // Exit Unicode escape
            if ch == u16::from(b'}') || (unicode_escape_len >= 6 && !braced_unicode_escape) {
                braced_unicode_escape = false;
                unicode_escape_len = 0;
            }
            // Add character to token
            self.next_char();
            ch = self.peek_char();
        }
        // Escaped keywords are identifiers (ECMA-262 11.6.2). A plain keyword can be
        // recognized without allocating a string for its spelling.
        if !contains_unicode_escape
            && let Some(k) = Keywords::get_by_units(
                &self.source.contents.as_units()[value_start_index as usize..self.index as usize],
            )
        {
            return Token::new(k.type_(), self.get_token_range(begin_token));
        }
        let mut value = if contains_unicode_escape {
            self.source
                .contents
                .substring(value_start_index as usize, self.index as usize)
        } else {
            // Rust-only (performance divergence): Java takes a substring here and the IR factory
            // interns it when it makes the node. A spelling without escapes is the identifier's
            // value, so it is interned here instead: the pool returns the entry the IR factory's
            // `addOrGet` would, the token shares it without reference counting, and no temporary
            // string is made and freed per identifier.
            RhinoStringPool::add_or_get_slice(
                &self.source.contents.as_units()[value_start_index as usize..self.index as usize],
            )
        };
        if is_private_identifier && value == "#" {
            let position = self.get_position_at(begin_token);
            self.report_error_at(position, "Invalid usage of #", &[]);
            return self.create_token(TokenType::ERROR, begin_token);
        }
        // Process unicode escapes.
        if contains_unicode_escape {
            match Self::process_unicode_escapes(value) {
                Some(processed) => value = processed,
                None => {
                    let position = self.get_position_at(self.index);
                    self.report_error_at(position, "Invalid escape sequence", &[]);
                    return self.create_token(TokenType::ERROR, begin_token);
                }
            }
        }
        // Check to make sure the first character (or the unicode escape at the
        // beginning of the identifier) is a valid identifier start character.
        let mut start = value.char_at(0);
        if is_private_identifier {
            // Skip the leading # for name validation.
            start = value.char_at(1);
        }
        if !Identifiers::is_identifier_start(start) {
            let position = self.get_position_at(begin_token);
            self.report_error_at(
                position,
                "Character '%c' (U+%04X) is not a valid identifier start char",
                &[
                    JsString::from_units(vec![start]),
                    JsString::from(start.to_string()),
                ],
            );
            return self.create_token(TokenType::ERROR, begin_token);
        }
        let location = self.get_token_range(begin_token);
        if contains_unicode_escape {
            IdentifierToken::new(location, value)
        } else {
            IdentifierToken::with_keyword(location, value, None)
        }
    }
    // Converts unicode escapes in the given string to the equivalent unicode character. If there are
    // no escapes, returns the input unchanged. If there is an invalid escape sequence, returns null.
    // port: Scanner#processUnicodeEscapes
    fn process_unicode_escapes(value: JsString) -> Option<JsString> {
        let mut value = value.as_units().to_vec();
        while let Some(escape_start) = value.iter().position(|&ch| ch == u16::from(b'\\')) {
            if *value.get(escape_start + 1)? != u16::from(b'u') {
                return None;
            }
            let hex_digits;
            let mut escape_end;
            if *value.get(escape_start + 2)? != u16::from(b'{') {
                // Simple escape with exactly four hex digits: \\uXXXX
                escape_end = escape_start + 6;
                // TODO(b/155480859): Don't trust String#substring to throw on out of bounds. J2CL
                // implements it incorrectly.
                if escape_end > value.len() {
                    return None;
                }
                hex_digits = &value[escape_start + 2..escape_end];
            } else {
                // Escape with braces can have any number of hex digits: \\u{XXXXXXX}
                escape_end = escape_start + 3;
                while Self::is_hex_digit(*value.get(escape_end)?) {
                    escape_end += 1;
                }
                if *value.get(escape_end)? != u16::from(b'}') {
                    return None;
                }
                hex_digits = &value[escape_start + 3..escape_end];
                escape_end += 1;
            }
            // `parse_int` accepts any Unicode digit, so the digits have to be checked here rather
            // than relying on it to reject them.
            if !Self::is_hex_digits(hex_digits) {
                return None;
            }
            // Identifiers are carried around the compiler as sequences of char (UTF-16 code
            // units), so a code point that does not fit in a single char cannot be represented
            // here. The value used to be cast straight to char, which silently kept only the low
            // 16 bits: a braced escape for U+10041 was accepted as the identifier "A", and even
            // code points above the U+10FFFF maximum (e.g. U+110041) slipped through the same
            // way. Reject anything outside the BMP rather than aliasing it to a different character.
            // TODO(mattloring): Allow code points >= 0xFFFF (greater than the size of a char).
            let code_point = parse_int(hex_digits, 0x10).ok()?;
            if code_point > 0xffff {
                return None;
            }
            let ch = code_point as u16;
            if !Identifiers::is_identifier_part(ch) {
                return None;
            }
            let mut new_value = value[..escape_start].to_vec();
            new_value.push(ch);
            new_value.extend_from_slice(&value[escape_end..]);
            value = new_value;
        }
        Some(JsString::from_units(value))
    }
    // port: Scanner#scanStringLiteral
    fn scan_string_literal(&mut self, begin_index: i32, terminator: u16) -> Token {
        let mut has_unescaped_unicode_line_or_paragraph_separator = false;
        // Rust-only (performance divergence): fast-scan plain unescaped single-line strings
        // directly over `&[u16]` and resolve `get_token_range(begin_index)` once, avoiding
        // `get_position_at` + `rewind_to` on the common path.
        let units = self.source.contents.as_units();
        let mut i = self.index as usize;
        let len = units.len();
        while i < len {
            let c = units[i];
            if c == terminator {
                self.index = (i + 1) as i32;
                return StringLiteralToken::new_source_backed(
                    self.get_token_range(begin_index),
                    has_unescaped_unicode_line_or_paragraph_separator,
                );
            }
            if c == u16::from(b'\\') || c == u16::from(b'\n') || c == u16::from(b'\r') {
                break;
            }
            if c == '\u{2028}' as u16 || c == '\u{2029}' as u16 {
                has_unescaped_unicode_line_or_paragraph_separator = true;
            }
            i += 1;
        }
        self.index = i as i32;
        // Slow path: escapes, line breaks, or unterminated string literal.
        let starting_position = self.get_position_at(begin_index);
        loop {
            let units = self.source.contents.as_units();
            let mut i = self.index as usize;
            let len = units.len();
            while i < len {
                let c = units[i];
                if c == terminator
                    || c == u16::from(b'\\')
                    || c == u16::from(b'\n')
                    || c == u16::from(b'\r')
                {
                    break;
                }
                if c == '\u{2028}' as u16 || c == '\u{2029}' as u16 {
                    has_unescaped_unicode_line_or_paragraph_separator = true;
                }
                i += 1;
            }
            self.index = i as i32;
            if i < len && units[i] == u16::from(b'\\') {
                if !self.skip_string_literal_escape_sequence() {
                    return StringLiteralToken::new_source_backed(
                        self.get_token_range_at(starting_position),
                        has_unescaped_unicode_line_or_paragraph_separator,
                    );
                }
                continue;
            }
            break;
        }
        if self.peek_char() != terminator {
            self.report_error_at(starting_position, "Unterminated string literal", &[]);
        } else {
            self.next_char();
        }
        StringLiteralToken::new_source_backed(
            self.get_token_range_at(starting_position),
            has_unescaped_unicode_line_or_paragraph_separator,
        )
    }
    // port: Scanner#scanTemplateLiteral
    fn scan_template_literal(&mut self, begin_index: i32) -> Token {
        if self.is_at_end() {
            let position = self.get_position_at(begin_index);
            self.report_error_at(position, "Unterminated template literal", &[]);
        }
        self.next_template_literal_token_shared(
            TokenType::NO_SUBSTITUTION_TEMPLATE,
            TokenType::TEMPLATE_HEAD,
        )
    }
    // port: Scanner#nextTemplateLiteralTokenShared
    fn next_template_literal_token_shared(
        &mut self,
        end_type: TokenType,
        middle_type: TokenType,
    ) -> Token {
        let begin_index = self.index;
        // Save the starting position to use with the multi-line safe version of getTokenRange().
        let starting_position = self.get_position_at(begin_index);
        let skip_template_characters_result = self.skip_template_characters();
        if self.is_at_end() {
            self.report_error_at(starting_position, "Unterminated template literal", &[]);
        }
        let value = self.get_token_string(begin_index);
        let type_ = match self.peek_char() {
            ch if ch == u16::from(b'`') => {
                self.next_char();
                end_type
            }
            ch if ch == u16::from(b'$') => {
                self.next_char(); // $
                self.next_char(); // {
                middle_type
            }
            _ => end_type, // Should have reported error already
        };
        TemplateLiteralToken::new(
            type_,
            value,
            skip_template_characters_result.get_error_message(),
            skip_template_characters_result.get_error_level(),
            Some(skip_template_characters_result.get_position()),
            self.get_token_range_at(starting_position),
        )
    }
    // port: Scanner#getTokenString
    fn get_token_string(&self, begin_index: i32) -> JsString {
        self.source
            .contents
            .substring(begin_index as usize, self.index as usize)
    }
    // port: Scanner#skipTemplateCharacters
    fn skip_template_characters(&mut self) -> SkipTemplateCharactersResult {
        let mut result = self.create_skip_template_characters_result(None, None);
        while !self.is_at_end() {
            match self.peek_char() {
                ch if ch == u16::from(b'`') => return result,
                ch if ch == u16::from(b'\\') => {
                    // There might be multiple errors or warnings. Take the first error, or the first
                    // warning if there are no errors, but continue scanning.
                    let new_error = self.skip_template_literal_escape_sequence();
                    if let Some(new_error) = new_error
                        && (!result.has_message() || (!result.has_error() && new_error.has_error()))
                    {
                        result = new_error;
                    }
                }
                ch if ch == u16::from(b'$') => {
                    if self.peek_char_at(1) == u16::from(b'{') {
                        return result;
                    }
                    // Fall through.
                    self.next_char();
                }
                _ => {
                    self.next_char();
                }
            }
        }
        result
    }
    // for "skipHexDigit() && skipHexDigit()"
    // port: Scanner#skipTemplateLiteralEscapeSequence
    fn skip_template_literal_escape_sequence(&mut self) -> Option<SkipTemplateCharactersResult> {
        self.next_char();
        if self.is_at_end() {
            self.report_error("Unterminated template literal escape sequence", &[]);
            return None;
        }
        if Self::is_line_terminator(self.peek_char()) {
            self.skip_line_terminator();
            return None;
        }
        let next = self.next_char();
        match next {
            ch if ch == u16::from(b'0') => {
                if Self::is_decimal_digit(self.peek_char()) {
                    return Some(self.create_skip_template_characters_result(
                        Some(JsString::from("Invalid escape sequence")),
                        Some(ErrorLevel::ERROR),
                    ));
                }
                None
            }
            ch if (u16::from(b'1')..=u16::from(b'9')).contains(&ch) => {
                Some(self.create_skip_template_characters_result(
                    Some(JsString::from("Invalid escape sequence")),
                    Some(ErrorLevel::ERROR),
                ))
            }
            ch if ch == u16::from(b'x') => {
                let double_hex_digit = self.skip_hex_digit() && self.skip_hex_digit();
                if !double_hex_digit {
                    return Some(self.create_skip_template_characters_result(
                        Some(JsString::from("Hex digit expected")),
                        Some(ErrorLevel::ERROR),
                    ));
                }
                None
            }
            ch if ch == u16::from(b'u') => {
                if self.peek(u16::from(b'{')) {
                    self.next_char();
                    if self.peek(u16::from(b'}')) {
                        return Some(self.create_skip_template_characters_result(
                            Some(JsString::from("Empty unicode escape")),
                            Some(ErrorLevel::ERROR),
                        ));
                    }
                    let mut all_hex_digits = true;
                    while !self.peek(u16::from(b'}')) && all_hex_digits {
                        all_hex_digits = all_hex_digits && self.skip_hex_digit();
                    }
                    if !all_hex_digits {
                        return Some(self.create_skip_template_characters_result(
                            Some(JsString::from("Hex digit expected")),
                            Some(ErrorLevel::ERROR),
                        ));
                    }
                    self.next_char();
                    None
                } else {
                    let quad_hex_digit = self.skip_hex_digit()
                        && self.skip_hex_digit()
                        && self.skip_hex_digit()
                        && self.skip_hex_digit();
                    if !quad_hex_digit {
                        return Some(self.create_skip_template_characters_result(
                            Some(JsString::from("Hex digit expected")),
                            Some(ErrorLevel::ERROR),
                        ));
                    }
                    None
                }
                // https://tc39.es/ecma262/#prod-TemplateEscapeSequence
            }
            // special meaning in template literal
            ch if ch == u16::from(b'\\')
                || ch == u16::from(b'b')
                || ch == u16::from(b'f')
                || ch == u16::from(b'n')
                || ch == u16::from(b'r')
                || ch == u16::from(b't')
                || ch == u16::from(b'v')
                || ch == u16::from(b'$')
                || ch == u16::from(b'`') =>
            {
                None
            }
            ch if ch == u16::from(b'\'') => {
                // special the error message for a single quote
                let message = format_message(
                    &JsString::from("Unnecessary escape: \"\\%s\" is equivalent to just \"%s\""),
                    &[
                        JsString::from_units(vec![next]),
                        JsString::from_units(vec![next]),
                    ],
                );
                Some(self.create_skip_template_characters_result(
                    Some(message),
                    Some(ErrorLevel::WARNING),
                ))
            }
            _ => {
                let message = format_message(
                    &JsString::from("Unnecessary escape: '\\%s' is equivalent to just '%s'"),
                    &[
                        JsString::from_units(vec![next]),
                        JsString::from_units(vec![next]),
                    ],
                );
                Some(self.create_skip_template_characters_result(
                    Some(message),
                    Some(ErrorLevel::WARNING),
                ))
            }
        }
    }
    // for "skipHexDigit() && skipHexDigit()"
    // port: Scanner#skipStringLiteralEscapeSequence
    fn skip_string_literal_escape_sequence(&mut self) -> bool {
        self.next_char();
        if self.is_at_end() {
            self.report_error("Unterminated string literal escape sequence", &[]);
            return false;
        }
        // A backslash followed by any LineTerminator, including <LS> and <PS>, is a line
        // continuation.
        if Self::is_line_terminator(self.peek_char()) {
            self.skip_line_terminator();
            return true;
        }
        let next = self.next_char();
        match next {
            ch if ch == u16::from(b'\'')
                || ch == u16::from(b'"')
                || ch == u16::from(b'`')
                || ch == u16::from(b'\\')
                || ch == u16::from(b'b')
                || ch == u16::from(b'f')
                || ch == u16::from(b'n')
                || ch == u16::from(b'r')
                || ch == u16::from(b't')
                || ch == u16::from(b'v')
                || ch == u16::from(b'0') =>
            {
                return true;
            }
            ch if ch == u16::from(b'x') => {
                let double_hex_digit = self.skip_hex_digit() && self.skip_hex_digit();
                if !double_hex_digit {
                    self.report_error("Hex digit expected", &[]);
                }
                return double_hex_digit;
            }
            ch if ch == u16::from(b'u') => {
                if self.peek(u16::from(b'{')) {
                    self.next_char();
                    if self.peek(u16::from(b'}')) {
                        self.report_error("Empty unicode escape", &[]);
                        return false;
                    }
                    let mut all_hex_digits = true;
                    while !self.peek(u16::from(b'}')) && all_hex_digits {
                        all_hex_digits = all_hex_digits && self.skip_hex_digit();
                    }
                    if !all_hex_digits {
                        self.report_error("Hex digit expected", &[]);
                    }
                    self.next_char();
                    return all_hex_digits;
                } else {
                    let quad_hex_digit = self.skip_hex_digit()
                        && self.skip_hex_digit()
                        && self.skip_hex_digit()
                        && self.skip_hex_digit();
                    if !quad_hex_digit {
                        self.report_error("Hex digit expected", &[]);
                    }
                    return quad_hex_digit;
                }
            }
            _ => {}
        }
        if next == u16::from(b'/') {
            // Don't warn for '\/' (for now) since it's common in "<\/script>"
        } else {
            self.report_warning(
                "Unnecessary escape: '\\%s' is equivalent to just '%s'",
                &[
                    JsString::from_units(vec![next]),
                    JsString::from_units(vec![next]),
                ],
            );
        }
        true
    }
    // port: Scanner#skipHexDigit
    fn skip_hex_digit(&mut self) -> bool {
        if !self.peek_hex_digit() {
            return false;
        }
        self.next_char();
        true
    }
    // port: Scanner#skipLineTerminator
    fn skip_line_terminator(&mut self) {
        let first = self.next_char();
        if first == u16::from(b'\r') && self.peek(u16::from(b'\n')) {
            self.next_char();
        }
    }
    // port: Scanner#scanFractionalNumericLiteral
    fn scan_fractional_numeric_literal(&mut self, begin_token: i32, mut has_sep: bool) -> Token {
        if self.peek(u16::from(b'.')) {
            self.next_char();
            has_sep |= self.skip_decimal_digits_leading(/* hasLeadingDigit= */ false);
        }
        self.scan_exponent_of_numeric_literal(begin_token, has_sep)
    }
    // port: Scanner#scanExponentOfNumericLiteral
    fn scan_exponent_of_numeric_literal(&mut self, begin_token: i32, mut has_sep: bool) -> Token {
        match self.peek_char() {
            ch if ch == u16::from(b'e') || ch == u16::from(b'E') => {
                self.next_char();
                match self.peek_char() {
                    ch if ch == u16::from(b'+') || ch == u16::from(b'-') => {
                        self.next_char();
                    }
                    _ => {} // fall out
                }
                if !Self::is_decimal_digit(self.peek_char()) {
                    self.report_error("Exponent part must contain at least one digit", &[]);
                }
                has_sep |= self.skip_decimal_digits();
            }
            _ => {}
        }
        LiteralToken::new_source_backed(
            TokenType::NUMBER,
            self.get_token_range(begin_token),
            has_sep,
        )
    }
    // port: Scanner#skipDecimalDigits
    fn skip_decimal_digits(&mut self) -> bool {
        self.skip_decimal_digits_leading(/* hasLeadingDigit= */ true)
    }
    // port: Scanner#skipDecimalDigits
    #[inline]
    fn skip_decimal_digits_leading(&mut self, has_leading_digit: bool) -> bool {
        // Rust-only (performance divergence): scan plain ASCII digits directly from `&[u16]`,
        // falling back to the full separator-handling loop only on `'_'`.
        let units = self.source.contents.as_units();
        let len = units.len();
        let mut i = self.index as usize;
        let start_i = i;
        while i < len && Self::is_decimal_digit(units[i]) {
            i += 1;
        }
        self.index = i as i32;
        if i >= len || units[i] != u16::from(b'_') {
            return false;
        }
        let mut has_digit = has_leading_digit || i > start_i;
        let mut has_sep = false;
        let mut ch = self.peek_char();
        while Self::is_decimal_digit(ch) || ch == u16::from(b'_') {
            self.next_char();
            if ch == u16::from(b'_') {
                has_sep = true;
                if has_digit && Self::is_decimal_digit(self.peek_char()) {
                    self.next_char();
                } else {
                    self.report_error("Trailing numeric separator", &[]);
                }
            } else {
                has_digit = true;
            }
            ch = self.peek_char();
        }
        has_sep
    }
    // port: Scanner#isDecimalDigit
    #[inline]
    fn is_decimal_digit(ch: u16) -> bool {
        (u16::from(b'0')..=u16::from(b'9')).contains(&ch)
    }
    // port: Scanner#peekHexDigit
    fn peek_hex_digit(&self) -> bool {
        Self::is_hex_digit(self.peek_char())
    }
    /// Whether `ch` is an ECMAScript `HexDigit`, i.e. one of ASCII 0-9, a-f or A-F.
    ///
    /// Not `Character.digit(ch, 16)`: that also accepts the digits of every other script and the
    /// fullwidth forms of a-f, which are not `HexDigit`s.
    // port: Scanner#isHexDigit
    fn is_hex_digit(ch: u16) -> bool {
        u8::try_from(ch).is_ok_and(|ch| ch.is_ascii_hexdigit())
    }
    /// Whether every character of `s` is a `HexDigit`. Vacuously true for the empty string, which
    /// the sole caller already rejects through `parse_int`.
    // port: Scanner#isHexDigits
    fn is_hex_digits(s: &[u16]) -> bool {
        s.iter().all(|&ch| Self::is_hex_digit(ch))
    }
    // port: Scanner#skipHexDigits
    fn skip_hex_digits(&mut self) -> bool {
        let mut has_sep = false;
        let mut ch = self.peek_char();
        while Self::is_hex_digit(ch) || ch == u16::from(b'_') {
            self.next_char();
            if ch == u16::from(b'_') {
                has_sep = true;
                if self.peek_hex_digit() {
                    self.next_char();
                } else {
                    self.report_error("Trailing numeric separator", &[]);
                }
            }
            ch = self.peek_char();
        }
        has_sep
    }
    // port: Scanner#skipOctalDigits
    fn skip_octal_digits(&mut self) -> bool {
        let mut has_sep = false;
        let mut ch = self.peek_char();
        while Self::is_octal_digit(ch) || ch == u16::from(b'_') {
            self.next_char();
            if ch == u16::from(b'_') {
                has_sep = true;
                if Self::is_octal_digit(self.peek_char()) {
                    self.next_char();
                } else {
                    self.report_error("Trailing numeric separator", &[]);
                }
            }
            ch = self.peek_char();
        }
        has_sep
    }
    // port: Scanner#isOctalDigit
    fn is_octal_digit(ch: u16) -> bool {
        Self::value_of_octal_digit(ch) >= 0
    }
    // port: Scanner#valueOfOctalDigit
    fn value_of_octal_digit(ch: u16) -> i32 {
        match ch {
            ch if (u16::from(b'0')..=u16::from(b'7')).contains(&ch) => {
                i32::from(ch) - i32::from(b'0')
            }
            _ => -1,
        }
    }
    // port: Scanner#skipBinaryDigits
    fn skip_binary_digits(&mut self) -> bool {
        let mut has_sep = false;
        let mut ch = self.peek_char();
        while Self::is_binary_digit(ch) || ch == u16::from(b'_') {
            self.next_char();
            if ch == u16::from(b'_') {
                has_sep = true;
                if Self::is_binary_digit(self.peek_char()) {
                    self.next_char();
                } else {
                    self.report_error("Trailing numeric separator", &[]);
                }
            }
            ch = self.peek_char();
        }
        has_sep
    }
    // port: Scanner#isBinaryDigit
    fn is_binary_digit(ch: u16) -> bool {
        Self::value_of_binary_digit(ch) >= 0
    }
    // port: Scanner#valueOfBinaryDigit
    fn value_of_binary_digit(ch: u16) -> i32 {
        match ch {
            ch if ch == u16::from(b'0') => 0,
            ch if ch == u16::from(b'1') => 1,
            _ => -1,
        }
    }
    // port: Scanner#nextChar
    #[inline]
    fn next_char(&mut self) -> u16 {
        if self.is_at_end() {
            return 0;
        }
        let ch = self.source.contents.char_at(self.index as usize);
        self.index += 1;
        ch
    }
    // port: Scanner#peek
    #[inline]
    fn peek(&self, ch: u16) -> bool {
        self.peek_char() == ch
    }
    // port: Scanner#peekChar
    #[inline]
    fn peek_char(&self) -> u16 {
        self.peek_char_at(0)
    }
    // port: Scanner#peekChar
    #[inline]
    fn peek_char_at(&self, offset: i32) -> u16 {
        if !self.is_valid_index(self.index + offset) {
            0
        } else {
            self.source.contents.char_at((self.index + offset) as usize)
        }
    }
    // port: Scanner#reportError
    #[cold]
    #[inline(never)]
    fn report_error(&mut self, format: &str, arguments: &[JsString]) {
        let position = self.get_position();
        self.report_error_at(position, format, arguments);
    }
    // port: Scanner#reportError
    #[cold]
    #[inline(never)]
    fn report_error_at(&self, position: SourcePosition, format: &str, arguments: &[JsString]) {
        self.error_reporter
            .report_error(position, format, arguments);
    }
    // port: Scanner#reportWarning
    #[cold]
    #[inline(never)]
    fn report_warning(&mut self, format: &str, arguments: &[JsString]) {
        let position = self.get_position();
        self.error_reporter
            .report_warning(position, format, arguments);
    }
    // port: Scanner#incTypeParameterLevel
    pub fn inc_type_parameter_level(&mut self) {
        self.type_parameter_level = self.type_parameter_level.wrapping_add(1);
    }
    // port: Scanner#decTypeParameterLevel
    pub fn dec_type_parameter_level(&mut self) {
        self.type_parameter_level = self.type_parameter_level.wrapping_sub(1);
    }
    // port: Scanner#createSkipTemplateCharactersResult
    fn create_skip_template_characters_result(
        &mut self,
        message: Option<JsString>,
        error_level: Option<ErrorLevel>,
    ) -> SkipTemplateCharactersResult {
        SkipTemplateCharactersResult::new(message, error_level, self.get_position())
    }
}

struct SkipTemplateCharactersResult {
    error_message: Option<JsString>,
    position: SourcePosition,
    error_level: Option<ErrorLevel>,
}
impl SkipTemplateCharactersResult {
    // port: Scanner.SkipTemplateCharactersResult#<init>
    fn new(
        message: Option<JsString>,
        error_level: Option<ErrorLevel>,
        position: SourcePosition,
    ) -> Self {
        Self {
            error_message: message,
            error_level,
            position,
        }
    }
    // port: Scanner.SkipTemplateCharactersResult#getErrorMessage
    fn get_error_message(&self) -> Option<JsString> {
        self.error_message.clone()
    }
    // port: Scanner.SkipTemplateCharactersResult#getErrorLevel
    fn get_error_level(&self) -> Option<ErrorLevel> {
        self.error_level
    }
    // port: Scanner.SkipTemplateCharactersResult#getPosition
    fn get_position(&self) -> SourcePosition {
        self.position
    }
    // port: Scanner.SkipTemplateCharactersResult#hasMessage
    fn has_message(&self) -> bool {
        self.error_message.is_some()
    }
    // port: Scanner.SkipTemplateCharactersResult#hasError
    fn has_error(&self) -> bool {
        self.error_level == Some(ErrorLevel::ERROR)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::util::ErrorReporter;

    struct NoDiagnostics;
    impl ErrorReporter for NoDiagnostics {
        fn report_error(&mut self, pos: SourcePosition, msg: JsString) {
            panic!("unexpected error at {pos}: {msg}");
        }

        fn report_warning(&mut self, pos: SourcePosition, msg: JsString) {
            panic!("unexpected warning at {pos}: {msg}");
        }
    }

    #[test]
    fn colliding_identifiers_and_keywords_keep_their_spelling_and_location() {
        // These four spellings have the same first and last units and length.
        let words = ["lat", "lat", "let", "lit", "let", "lot", "lat", "x", "if"];
        let text = words.join(" ") + &" ".repeat(4096);
        let source = Arc::new(SourceFile::new("names.js", text));
        let mut scanner = Scanner::new(Reporter::new(NoDiagnostics), false, source, 0);
        let first = scanner.peek_token_at(0).get_start();
        for _ in 0..2 {
            assert_eq!(scanner.peek_token_at(2).type_, TokenType::LET);
            assert!(scanner.discard_peeked(TokenType::IDENTIFIER).is_none());
            let mut offset = 0;
            for word in words {
                let token = scanner.next_token();
                let expected = match word {
                    "let" => TokenType::LET,
                    "if" => TokenType::IF,
                    _ => TokenType::IDENTIFIER,
                };
                assert_eq!(token.type_, expected);
                assert_eq!(token.to_string_utf16(), JsString::from(word));
                assert_eq!(token.location.start.offset, offset);
                offset += word.len() as i32;
                assert_eq!(token.location.end.offset, offset);
                offset += 1;
            }
            assert_eq!(scanner.next_token().type_, TokenType::END_OF_FILE);
            scanner.set_position(first);
        }
    }
}
