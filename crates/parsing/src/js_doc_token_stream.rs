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
// Ported from Closure Compiler (https://github.com/google/closure-compiler), commit ab8910a:
//   src/com/google/javascript/jscomp/parsing/JsDocTokenStream.java.

//! Port of `com.google.javascript.jscomp.parsing.JsDocTokenStream`.

use closure_rhino::js_string::JsString;
use closure_rhino::rhino_string_pool::RhinoStringPool;
use closure_rhino::token_util::TokenUtil;
use std::{cell::OnceCell, ops::Range};

use crate::js_doc_token::JsDocToken;

/*
 * For chars - because we need something out-of-range
 * to check.  (And checking EOF by exception is annoying.)
 * Note distinction from EOF token type!
 */
const EOF_CHAR: i32 = -1;

/// This class implements the scanner for JsDoc strings.
///
/// It is heavily based on Rhino's TokenStream.
#[derive(Debug, Clone)]
pub struct JsDocTokenStream {
    // Set this to an initial non-null value so that the Parser has
    // something to retrieve even if an error has occurred and no
    // string is found.  Fosters one class of error, but saves lots of
    // code.
    // Rust-only (performance divergence): `OnceCell` instead of `OnceLock` (single-threaded).
    string: OnceCell<JsString>,
    /// Source spelling of the last text token when it needed no character normalization.
    string_range: Range<usize>,

    string_buffer: Vec<u16>,

    // Room to backtrace from to < on failed match of the last - in <!--
    unget_buffer: [i32; 3],
    unget_cursor: usize,

    line_start: i32,
    line_end_char: i32,
    lineno: i32,
    charno: i32,
    init_charno: i32,
    init_lineno: i32,

    source_string: JsString,
    source_end: i32,

    // sourceCursor is an index into a small buffer that keeps a
    // sliding window of the source stream.
    source_cursor: i32,

    // cursor is a monotonically increasing index into the original
    // source stream, tracking exactly how far scanning has progressed.
    // Its value is the index of the next character to be scanned.
    cursor: i32,
}

impl JsDocTokenStream {
    // port: JsDocTokenStream#JsDocTokenStream(String)
    pub fn new(source_string: impl Into<JsString>) -> Self {
        Self::new_with_lineno(source_string, 0)
    }

    // port: JsDocTokenStream#JsDocTokenStream(String, int)
    pub fn new_with_lineno(source_string: impl Into<JsString>, lineno: i32) -> Self {
        Self::new_with_lineno_and_charno(source_string, lineno, 0)
    }

    // port: JsDocTokenStream#JsDocTokenStream(String, int, int)
    pub fn new_with_lineno_and_charno(
        source_string: impl Into<JsString>,
        lineno: i32,
        init_charno: i32,
    ) -> Self {
        let source_string: JsString = source_string.into();
        let source_end = source_string.length() as i32;
        Self {
            string: OnceCell::from(JsString::default()),
            string_range: 0..0,
            string_buffer: Vec::new(),
            unget_buffer: [0; 3],
            unget_cursor: 0,
            line_start: 0,
            line_end_char: -1,
            lineno,
            charno: -1,
            init_charno,
            init_lineno: lineno,
            source_string,
            source_end,
            source_cursor: 0,
            cursor: 0,
        }
    }

    /// Rust-only (performance divergence): scan the original comment after its three-character
    /// opener. The logical cursor and columns still start at the beginning of the comment body.
    pub(crate) fn from_comment(comment: JsString, lineno: i32, charno: i32) -> Self {
        let mut stream = Self::new_with_lineno_and_charno(comment, lineno, charno + 3);
        stream.source_cursor = 3;
        stream.line_start = 3;
        stream
    }

    /// Tokenizes JSDoc comments.
    // port: JsDocTokenStream#getJsDocToken
    pub fn get_js_doc_token(&mut self) -> JsDocToken {
        let mut c: i32;
        self.string_buffer.clear();
        // Java's outer `for (;;)` is kept; every path through its body returns.
        #[allow(clippy::never_loop)]
        loop {
            // eat white spaces
            loop {
                self.charno = -1;
                c = self.get_char();
                if c == EOF_CHAR {
                    return JsDocToken::EOF;
                } else if c == '\n' as i32 {
                    return JsDocToken::EOL;
                } else if !TokenUtil::is_js_space(c) {
                    break;
                }
            }

            // Every case returns except '.', which falls through into default (after the match).
            match char_of(c) {
                // annotation, e.g. @type or @constructor
                Some('@') if self.read_ascii_token_text(c) => return JsDocToken::ANNOTATION,
                Some('@') => loop {
                    c = self.get_char();
                    if is_alpha(c) {
                        self.add_to_string(c);
                    } else {
                        self.unget_char(c);
                        self.finish_buffered_string();
                        return JsDocToken::ANNOTATION;
                    }
                },

                Some('*') => {
                    if self.match_char('/' as i32) {
                        return JsDocToken::EOC;
                    } else {
                        return JsDocToken::STAR;
                    }
                }

                Some(',') => return JsDocToken::COMMA,

                Some('>') => return JsDocToken::RIGHT_ANGLE,

                Some('(') => return JsDocToken::LEFT_PAREN,

                Some(')') => return JsDocToken::RIGHT_PAREN,

                Some('{') => return JsDocToken::LEFT_CURLY,

                Some('}') => return JsDocToken::RIGHT_CURLY,

                Some('[') => return JsDocToken::LEFT_SQUARE,

                Some(']') => return JsDocToken::RIGHT_SQUARE,

                Some('?') => return JsDocToken::QMARK,

                Some('!') => return JsDocToken::BANG,

                Some(':') => return JsDocToken::COLON,

                Some('=') => return JsDocToken::EQUALS,

                Some('|') => return JsDocToken::PIPE,

                Some('<') => return JsDocToken::LEFT_ANGLE,

                Some('.') => {
                    c = self.get_char();
                    if c == '<' as i32 {
                        return JsDocToken::LEFT_ANGLE;
                    } else {
                        if c == '.' as i32 {
                            c = self.get_char();
                            if c == '.' as i32 {
                                return JsDocToken::ITER_REST;
                            } else {
                                self.add_to_string('.' as i32);
                            }
                        }
                        // we may backtrack across line boundary
                        self.unget_buffer[self.unget_cursor] = c;
                        self.unget_cursor += 1;
                        c = '.' as i32;
                    }
                    // fall through
                }

                _ => {}
            }

            // default:
            {
                if self.read_ascii_token_text(c) {
                    return JsDocToken::STRING;
                }
                // recognize a JsDoc string but discard last . if it is followed by
                // a non-JsDoc comment char, e.g. Array.<
                let mut c1: i32;
                self.add_to_string(c);
                let mut c2 = self.get_char();
                if !is_js_doc_string(c2) {
                    self.unget_char(c2);
                    self.finish_buffered_string();
                    return JsDocToken::STRING;
                } else {
                    loop {
                        c1 = c2;
                        c2 = self.get_char();
                        if c1 == '.' as i32 && c2 == '<' as i32 {
                            self.unget_char(c2);
                            self.unget_char(c1);
                            self.finish_buffered_string();
                            return JsDocToken::STRING;
                        } else if is_js_doc_string(c2) {
                            self.add_to_string(c1);
                        } else {
                            self.unget_char(c2);
                            self.add_to_string(c1);
                            self.finish_buffered_string();
                            return JsDocToken::STRING;
                        }
                    }
                }
            }
        }
    }

    /// Rust-only (performance divergence): retain a range for ordinary ASCII words and
    /// annotations. The parser can discard documentation prose without allocating each word.
    /// The normal reader consumes and pushes back the delimiter, preserving its line bookkeeping.
    fn read_ascii_token_text(&mut self, first: i32) -> bool {
        if self.unget_cursor != 0 || self.line_end_char >= 0 {
            return false;
        }
        let cursor = self.source_cursor as usize;
        let units = self.source_string.as_units();
        let annotation = first == i32::from(b'@');
        let start = if annotation {
            cursor
        } else {
            // A leading dot has its own lookahead and pushback rules.
            if !(0..128).contains(&first)
                || first == i32::from(b'.')
                || cursor == 0
                || units[cursor - 1] != first as u16
            {
                return false;
            }
            cursor - 1
        };
        let tail = &units[cursor..];
        let end = cursor
            + if annotation {
                tail.iter()
                    .take_while(|&&ch| is_alpha(i32::from(ch)))
                    .count()
            } else {
                tail.iter()
                    .take_while(|&&ch| {
                        ch < 128 && ch != u16::from(b'\r') && is_js_doc_string(i32::from(ch))
                    })
                    .count()
            };
        // A format character can disappear inside a word. A trailing dot before '<' is
        // pushed back as part of '.<'. Both go through the original scanner.
        if let Some(&next) = units.get(end)
            && (next >= 128
                || (!annotation && next == u16::from(b'<') && units[end - 1] == u16::from(b'.')))
        {
            return false;
        }
        self.source_cursor = end as i32;
        self.cursor += (end - cursor) as i32;
        let delimiter = self.get_char();
        self.unget_char(delimiter);
        self.string.take();
        self.string_range = start..end;
        true
    }

    /// Gets the remaining JSDoc line without the {@link JsDocToken#EOL},
    /// {@link JsDocToken#EOF} or {@link JsDocToken#EOC}.
    // port: JsDocTokenStream#getRemainingJSDocLine
    pub fn get_remaining_js_doc_line(&mut self) -> JsString {
        let mut c: i32;
        loop {
            c = self.get_char();
            match char_of(c) {
                Some('*') => {
                    if self.peek_char() != '/' as i32 {
                        self.add_to_string(c);
                        continue;
                    }
                    // fall through
                }
                Some('\n') => {}
                None if c == EOF_CHAR => {}
                _ => {
                    self.add_to_string(c);
                    continue;
                }
            }
            // case EOF_CHAR: case '\n':
            self.unget_char(c);
            self.finish_buffered_string();
            return self.get_string();
        }
    }

    // port: JsDocTokenStream#getLineno
    pub fn get_lineno(&self) -> i32 {
        self.lineno
    }

    // port: JsDocTokenStream#getCharno
    pub fn get_charno(&self) -> i32 {
        if self.lineno == self.init_lineno {
            self.init_charno + self.charno
        } else {
            self.charno
        }
    }

    // port: JsDocTokenStream#getString
    pub fn get_string(&self) -> JsString {
        self.string
            .get_or_init(|| {
                JsString::from_slice(&self.source_string.as_units()[self.string_range.clone()])
            })
            .clone()
    }

    /// Rust-only (performance divergence): borrow the current token's UTF-16 code units directly
    /// without materializing a `JsString`.
    #[inline]
    pub(crate) fn current_units(&self) -> &[u16] {
        if let Some(s) = self.string.get() {
            s.as_units()
        } else {
            &self.source_string.as_units()[self.string_range.clone()]
        }
    }

    /// Rust-only (performance divergence): intern the current token directly from the source
    /// slice so type names and parameter names avoid allocating a temporary `JsString`.
    #[inline]
    pub(crate) fn get_interned_string(&self) -> JsString {
        if let Some(s) = self.string.get() {
            RhinoStringPool::add_or_get(s.clone())
        } else {
            RhinoStringPool::add_or_get_slice(
                &self.source_string.as_units()[self.string_range.clone()],
            )
        }
    }

    /// Rust-only (performance divergence): fast-skip discarded prose up to `EOL`, `EOC`, or
    /// `EOF` by scanning the UTF-16 slice directly instead of tokenizing word-by-word.
    pub(crate) fn skip_to_eol_or_eoc(&mut self) -> JsDocToken {
        self.string_buffer.clear();
        if self.unget_cursor == 1 {
            let c = self.unget_buffer[0];
            if c == '\n' as i32 {
                self.unget_cursor = 0;
                self.cursor += 1;
                self.charno = self.get_line_offset();
                return JsDocToken::EOL;
            }
            if c == EOF_CHAR {
                self.unget_cursor = 0;
                self.cursor += 1;
                self.charno = self.get_line_offset();
                return JsDocToken::EOF;
            }
            if self.line_end_char < 0
                && (0..128).contains(&c)
                && c != '\r' as i32
                && c != '*' as i32
            {
                self.unget_cursor = 0;
                self.cursor += 1;
            }
        }
        if self.line_end_char < 0 && self.unget_cursor == 0 {
            let units = self.source_string.as_units();
            let start = self.source_cursor as usize;
            let mut i = start;
            while i < units.len() {
                let ch = units[i];
                if ch >= 128 {
                    self.source_cursor = i as i32;
                    self.cursor += (i - start) as i32;
                    break;
                }
                if ch == u16::from(b'\n') || ch == u16::from(b'\r') {
                    self.source_cursor = (i + 1) as i32;
                    self.cursor += (i + 1 - start) as i32;
                    self.line_end_char = i32::from(ch);
                    self.charno = self.get_line_offset();
                    return JsDocToken::EOL;
                }
                if ch == u16::from(b'*') && i + 1 < units.len() {
                    let next = units[i + 1];
                    if next == u16::from(b'/') {
                        self.charno = (i as i32) - self.line_start;
                        self.source_cursor = (i + 2) as i32;
                        self.cursor += (i + 2 - start) as i32;
                        return JsDocToken::EOC;
                    }
                    if next >= 128 {
                        self.source_cursor = i as i32;
                        self.cursor += (i - start) as i32;
                        break;
                    }
                }
                i += 1;
            }
            if i == units.len() {
                self.source_cursor = i as i32;
                self.cursor += (i - start) as i32;
                self.charno = self.get_line_offset();
                return JsDocToken::EOF;
            }
        }
        loop {
            let token = self.get_js_doc_token();
            if matches!(token, JsDocToken::EOL | JsDocToken::EOC | JsDocToken::EOF) {
                return token;
            }
        }
    }

    /// Rust-only (performance divergence): returns true if the remaining comment body reaches
    /// `*/` using pure ASCII without encountering any `@` annotation.
    pub(crate) fn has_no_annotations_before_eoc(&self) -> bool {
        for &c in &self.unget_buffer[..self.unget_cursor] {
            if !(0..128).contains(&c) || c == '@' as i32 || c == '*' as i32 {
                return false;
            }
        }
        let units = self.source_string.as_units();
        let mut i = self.source_cursor as usize;
        while i < units.len() {
            let ch = units[i];
            if ch >= 128 || ch == u16::from(b'@') {
                return false;
            }
            if ch == u16::from(b'*') && i + 1 < units.len() {
                let next = units[i + 1];
                if next == u16::from(b'/') {
                    return true;
                }
                if next >= 128 {
                    return false;
                }
            }
            i += 1;
        }
        false
    }

    // port: JsDocTokenStream#getStringFromBuffer
    fn finish_buffered_string(&mut self) {
        self.string = OnceCell::from(JsString::from_slice(&self.string_buffer));
        self.string_buffer.clear();
    }

    // port: JsDocTokenStream#addToString
    fn add_to_string(&mut self, c: i32) {
        self.string_buffer.push(c as u16);
    }

    // port: JsDocTokenStream#ungetChar
    pub fn unget_char(&mut self, c: i32) {
        // can not unread past across line boundary
        // (a Java `assert`, which is disabled at run time unless -ea is given)
        debug_assert!(
            !(self.unget_cursor != 0 && self.unget_buffer[self.unget_cursor - 1] == '\n' as i32)
        );
        self.unget_buffer[self.unget_cursor] = c;
        self.unget_cursor += 1;
        self.cursor -= 1;
    }

    // port: JsDocTokenStream#matchChar
    fn match_char(&mut self, test: i32) -> bool {
        let c = self.get_char_ignore_line_end();
        if c == test {
            true
        } else {
            self.unget_char_ignore_line_end(c);
            false
        }
    }

    /// Allows the JSDocParser to update the character offset
    /// so that getCharno() returns a valid character position.
    // port: JsDocTokenStream#update
    pub fn update(&mut self) {
        self.charno = self.get_line_offset();
    }

    // port: JsDocTokenStream#peekChar
    fn peek_char(&mut self) -> i32 {
        let c = self.get_char();
        self.unget_char(c);
        c
    }

    // port: JsDocTokenStream#getChar
    pub fn get_char(&mut self) -> i32 {
        if self.unget_cursor != 0 {
            self.cursor += 1;
            self.unget_cursor -= 1;
            if self.charno == -1 {
                self.charno = self.get_line_offset();
            }
            return self.unget_buffer[self.unget_cursor];
        }

        loop {
            let mut c: i32;
            if self.source_cursor == self.source_end {
                if self.charno == -1 {
                    self.charno = self.get_line_offset();
                }
                return EOF_CHAR;
            }
            self.cursor += 1;
            c = self.source_string.char_at(self.source_cursor as usize) as i32;
            self.source_cursor += 1;

            if self.line_end_char >= 0 {
                if self.line_end_char == '\r' as i32 && c == '\n' as i32 {
                    self.line_end_char = '\n' as i32;
                    continue;
                }
                self.line_end_char = -1;
                self.line_start = self.source_cursor - 1;
                self.lineno += 1;
            }

            if c <= 127 {
                if c == '\n' as i32 || c == '\r' as i32 {
                    self.line_end_char = c;
                    c = '\n' as i32;
                }
            } else {
                if TokenUtil::is_js_format_char(c) {
                    continue;
                }
                if is_js_line_terminator(c) {
                    self.line_end_char = c;
                    c = '\n' as i32;
                }
            }

            if self.charno == -1 {
                self.charno = self.get_line_offset();
            }

            return c;
        }
    }

    // port: JsDocTokenStream#getCharIgnoreLineEnd
    fn get_char_ignore_line_end(&mut self) -> i32 {
        if self.unget_cursor != 0 {
            self.cursor += 1;
            self.unget_cursor -= 1;
            if self.charno == -1 {
                self.charno = self.get_line_offset();
            }
            return self.unget_buffer[self.unget_cursor];
        }

        loop {
            let mut c: i32;
            if self.source_cursor == self.source_end {
                if self.charno == -1 {
                    self.charno = self.get_line_offset();
                }
                return EOF_CHAR;
            }
            self.cursor += 1;
            c = self.source_string.char_at(self.source_cursor as usize) as i32;
            self.source_cursor += 1;

            if c <= 127 {
                if c == '\n' as i32 || c == '\r' as i32 {
                    self.line_end_char = c;
                    c = '\n' as i32;
                }
            } else {
                if TokenUtil::is_js_format_char(c) {
                    continue;
                }
                if is_js_line_terminator(c) {
                    self.line_end_char = c;
                    c = '\n' as i32;
                }
            }

            if self.charno == -1 {
                self.charno = self.get_line_offset();
            }

            return c;
        }
    }

    // port: JsDocTokenStream#ungetCharIgnoreLineEnd
    fn unget_char_ignore_line_end(&mut self, c: i32) {
        self.unget_buffer[self.unget_cursor] = c;
        self.unget_cursor += 1;
        self.cursor -= 1;
    }

    /// Returns the offset into the current line.
    // port: JsDocTokenStream#getLineOffset
    fn get_line_offset(&self) -> i32 {
        self.source_cursor - self.line_start - self.unget_cursor as i32 - 1
    }

    // port: JsDocTokenStream#getCursor
    pub fn get_cursor(&self) -> i32 {
        self.cursor
    }
}

/// The ASCII character `c` stands for, for matching Java `switch (c)` cases on char literals.
fn char_of(c: i32) -> Option<char> {
    if (0..=127).contains(&c) {
        Some(c as u8 as char)
    } else {
        None
    }
}

// port: JsDocTokenStream#isAlpha
fn is_alpha(c: i32) -> bool {
    // Use 'Z' < 'a'
    if c <= 'Z' as i32 {
        'A' as i32 <= c
    } else {
        'a' as i32 <= c && c <= 'z' as i32
    }
}

// port: JsDocTokenStream#isJSDocString
fn is_js_doc_string(c: i32) -> bool {
    match c {
        EOF_CHAR => false,
        _ => match char_of(c) {
            Some(
                '@' | '*' | ',' | '<' | '>' | ':' | '(' | ')' | '{' | '}' | '[' | ']' | '?' | '!'
                | '|' | '=' | '\n',
            ) => false,
            _ => !TokenUtil::is_js_space(c),
        },
    }
}

// port: JsDocTokenStream#isJSLineTerminator
fn is_js_line_terminator(c: i32) -> bool {
    // Optimization for faster check for eol character:
    // they do not have 0xDFD0 bits set
    if (c & 0xDFD0) != 0 {
        return false;
    }
    c == '\n' as i32 || c == '\r' as i32 || c == 0x2028 || c == 0x2029
}
