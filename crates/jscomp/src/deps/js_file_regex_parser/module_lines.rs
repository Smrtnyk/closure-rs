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

//! Rust-only, not in Java (crates/DESIGN.md, "Performance divergences"): finds the lines of a file
//! that `JsFileRegexParser` can get anything from, without looking at the others one by one.
//!
//! Java strips the comments of every line and runs its patterns on what is left. In a file whose
//! lines, stripped and joined as Java joins them, nowhere contain `goog.`, and which has none of
//! the annotations the parser looks for in JSDoc, only an `import` or `export` at the start of a
//! stripped line does anything. [`find`] reads the text in blocks, stops at line ends, slashes,
//! `@` and dots only, and returns those lines (perhaps some more: the caller parses each as Java
//! does), or `None` for any other file.

use super::{Comments, starts_with_ascii};

/// A line to parse.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct ModuleLine {
    /// The number of lines before it.
    pub lines_before: i32,
    pub start: usize,
    /// Where its terminator is.
    pub end: usize,
    /// Whether it begins inside a block comment.
    pub in_comment: bool,
}

pub(super) struct ModuleLines {
    pub lines: Vec<ModuleLine>,
    pub line_count: i32,
}

/// What the slashes of the current line have shown so far.
#[derive(Clone, Copy)]
enum Line {
    /// Nothing that begins or ends a comment.
    Plain,
    /// The rest of it is a `//` comment.
    Truncated,
    /// The slash of a `/*` that begins a comment, the last slash so far.
    Opened(usize),
    /// The slash that ends the comment the line began in, the last slash so far.
    Closed(usize),
    /// Slashes after one of these: the comments must be stripped to know.
    Several,
}

struct Lines<'a> {
    text: &'a [u16],
    found: ModuleLines,
    start: usize,
    in_comment: bool,
    line: Line,
    scratch: Vec<u16>,
    doc_scratch: Vec<u16>,
}

fn is(unit: Option<&u16>, ascii: u8) -> bool {
    unit == Some(&u16::from(ascii))
}

fn starts_module_line(text: &[u16]) -> bool {
    (is(text.first(), b'i') && starts_with_ascii(text, b"import"))
        || (is(text.first(), b'e') && starts_with_ascii(text, b"export"))
}

impl Lines<'_> {
    #[inline]
    fn slash(&mut self, at: usize) {
        match self.line {
            Line::Plain if self.in_comment => {
                if at > self.start && is(self.text.get(at - 1), b'*') {
                    self.line = Line::Closed(at);
                }
            }
            Line::Plain => {
                if is(self.text.get(at + 1), b'/') {
                    self.line = Line::Truncated;
                } else if is(self.text.get(at + 1), b'*') {
                    self.line = Line::Opened(at);
                }
            }
            Line::Opened(_) | Line::Closed(_) => self.line = Line::Several,
            Line::Truncated | Line::Several => {}
        }
    }

    /// The current line ends before `end`; the next one starts at `next`.
    #[inline]
    fn end_line(&mut self, end: usize, next: usize) {
        let text = self.text;
        let began_in_comment = self.in_comment;
        let wanted = match self.line {
            Line::Plain | Line::Truncated => {
                !self.in_comment && starts_module_line(&text[self.start..end])
            }
            // A quoted `/*` begins no comment.
            Line::Opened(at)
                if !text[self.start..at]
                    .iter()
                    .any(|&c| c == u16::from(b'"') || c == u16::from(b'\'')) =>
            {
                self.in_comment = true;
                starts_module_line(&text[self.start..at])
            }
            Line::Closed(at) => {
                self.in_comment = false;
                starts_module_line(&text[at + 1..end])
            }
            Line::Opened(_) | Line::Several => self.strip(end),
        };
        if wanted {
            self.found.lines.push(ModuleLine {
                lines_before: self.found.line_count,
                start: self.start,
                end,
                in_comment: began_in_comment,
            });
        }
        self.found.line_count += 1;
        self.line = Line::Plain;
        self.start = next;
    }

    #[inline(never)]
    fn strip(&mut self, end: usize) -> bool {
        let mut comments = Comments::resumed(self.in_comment);
        let wanted = comments
            .strip_units(
                &self.text[self.start..end],
                &mut self.scratch,
                &mut self.doc_scratch,
                |_| true,
            )
            .is_some_and(starts_module_line);
        self.in_comment = comments.in_multiline_comment();
        wanted
    }
}

/// Whether the dot at `dot` can end a `goog.` once comments are stripped and lines are joined:
/// the letters before it are those of `goog`, up to all of them or to the end of a comment or line.
fn may_end_goog_dot(text: &[u16], dot: usize) -> bool {
    let mut before = &text[..dot];
    for expected in *b"goog" {
        match before {
            [rest @ .., c] if *c == u16::from(expected) => before = rest,
            [.., c] if *c == u16::from(b'\n') || *c == u16::from(b'\r') => return true,
            [.., star, slash] => {
                return *star == u16::from(b'*') && *slash == u16::from(b'/');
            }
            _ => return false,
        }
    }
    true
}

fn is_annotation(text: &[u16]) -> bool {
    [&b"@externs"[..], b"@nocompile", b"@provideGoog"]
        .iter()
        .any(|annotation| starts_with_ascii(text, annotation))
}

/// A bit for each unit of a block, which the compiler makes with one instruction per 16.
#[inline]
fn bits(block: &[u8; BLOCK], matches: impl Fn(u8) -> bool) -> u64 {
    let mut bits = 0;
    let (quarters, _) = block.as_chunks::<16>();
    for (i, quarter) in quarters.iter().enumerate() {
        let mut mask = 0u16;
        for (k, &c) in quarter.iter().enumerate() {
            mask |= u16::from(matches(c)) << k;
        }
        bits |= u64::from(mask) << (16 * i);
    }
    bits
}

const BLOCK: usize = 64;

pub(super) fn find(text: &[u16]) -> Option<ModuleLines> {
    let mut lines = Lines {
        text,
        found: ModuleLines {
            lines: Vec::new(),
            line_count: 0,
        },
        start: 0,
        in_comment: false,
        line: Line::Plain,
        scratch: Vec::new(),
        doc_scratch: Vec::new(),
    };
    // Whether the unit before the block can stand before the dot of a `goog.`.
    let mut before_dot = 0;
    for (index, chunk) in text.chunks(BLOCK).enumerate() {
        let block_start = index * BLOCK;
        // Units beyond Latin-1 become 255, which is not looked for.
        let mut block = [0u8; BLOCK];
        for (narrow, &unit) in block.iter_mut().zip(chunk) {
            *narrow = unit.min(255) as u8;
        }
        let stops = bits(&block, |c| (c == b'\n') | (c == b'\r') | (c == b'/'));
        let may_precede = stops | bits(&block, |c| c == b'g');
        let dots = bits(&block, |c| c == b'.') & (may_precede << 1 | before_dot);
        before_dot = may_precede >> (BLOCK - 1);
        let mut rare = dots | bits(&block, |c| c == b'@');
        while rare != 0 {
            let at = block_start + rare.trailing_zeros() as usize;
            rare &= rare - 1;
            if is(text.get(at), b'.') {
                if may_end_goog_dot(text, at) {
                    return None;
                }
            } else if is_annotation(&text[at..]) {
                return None;
            }
        }
        let mut stops = stops;
        while stops != 0 {
            let bit = stops.trailing_zeros() as usize;
            stops &= stops - 1;
            let at = block_start + bit;
            match block[bit] {
                b'/' => lines.slash(at),
                b'\r' if is(text.get(at + 1), b'\n') => lines.end_line(at, at + 2),
                // The end of a CR LF, whose line has ended.
                _ if at < lines.start => {}
                _ => lines.end_line(at, at + 1),
            }
        }
    }
    if lines.start < text.len() {
        lines.end_line(text.len(), text.len());
    }
    Some(lines.found)
}
