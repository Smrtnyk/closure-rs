/*
 * Copyright 2008 The Closure Compiler Authors.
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
//   src/com/google/javascript/jscomp/deps/JsFileLineParser.java.

use closure_rhino::js_string::JsString;
use std::io;

/// Comment handling is shared with the host build that examines bundled dependency inputs.
#[derive(Default)]
pub(crate) struct Comments {
    in_multiline_comment: bool,
    in_js_doc_comment: bool,
}

impl Comments {
    /// Rust-only: the state at the start of a line, in a block comment or not. (Whether it is JSDoc
    /// matters only to what `strip` shows its caller.)
    #[allow(dead_code)] // Not used by crates/jscomp/build.rs which includes this file via #[path].
    pub(crate) fn resumed(in_multiline_comment: bool) -> Self {
        Self {
            in_multiline_comment,
            in_js_doc_comment: false,
        }
    }

    #[allow(dead_code)] // Not used by crates/jscomp/build.rs.
    pub(crate) fn in_multiline_comment(&self) -> bool {
        self.in_multiline_comment
    }

    /// Rust-only (performance divergence): comment stripping directly on `&[u16]` slices, reusing
    /// caller scratch buffers instead of allocating `JsString` (and computing `java_hash`) per line.
    /// Produces slices identical to `Comments::strip`.
    #[allow(dead_code)] // Not used by crates/jscomp/build.rs which includes this file via #[path].
    pub(crate) fn strip_units<'a>(
        &mut self,
        line: &'a [u16],
        scratch: &'a mut Vec<u16>,
        doc_scratch: &mut Vec<u16>,
        mut visit_doc: impl FnMut(&[u16]) -> bool,
    ) -> Option<&'a [u16]> {
        if !self.in_multiline_comment && !line.contains(&(b'/' as u16)) {
            return Some(line);
        }
        let mut using_scratch = false;
        let mut start_off = 0usize;
        let mut end_off = line.len();
        let mut doc_from_line: Option<(usize, usize)> = None;
        let mut doc_in_scratch = false;

        if self.in_multiline_comment {
            if let Some(end) = find_pair(line, b'*' as u16, b'/' as u16) {
                if self.in_js_doc_comment {
                    doc_from_line = Some((0, end + 2));
                    self.in_js_doc_comment = false;
                }
                start_off = end + 2;
                self.in_multiline_comment = false;
            } else {
                if self.in_js_doc_comment {
                    doc_from_line = Some((0, line.len()));
                }
                end_off = start_off;
            }
        }
        if !self.in_multiline_comment {
            loop {
                let cur = if using_scratch {
                    scratch.as_slice()
                } else {
                    &line[start_off..end_off]
                };
                let Some((start, is_multi)) = find_comment_start(cur) else {
                    break;
                };
                if !is_multi {
                    if using_scratch {
                        scratch.truncate(start);
                    } else {
                        end_off = start_off + start;
                    }
                    break;
                }
                if Self::is_comment_quoted_units(cur, start, b'\'' as u16)
                    || Self::is_comment_quoted_units(cur, start, b'"' as u16)
                {
                    break;
                }
                if cur.get(start + 2) == Some(&(b'*' as u16)) {
                    self.in_js_doc_comment = true;
                }
                if let Some(rel_end) = find_pair(&cur[start + 2..], b'*' as u16, b'/' as u16) {
                    let end = start + 2 + rel_end;
                    if self.in_js_doc_comment {
                        if !visit_doc(&cur[start..end + 2]) {
                            break;
                        }
                        self.in_js_doc_comment = false;
                    }
                    if using_scratch {
                        scratch.drain(start..end + 2);
                    } else {
                        let base = &line[start_off..end_off];
                        scratch.clear();
                        scratch.extend_from_slice(&base[..start]);
                        scratch.extend_from_slice(&base[end + 2..]);
                        using_scratch = true;
                    }
                } else {
                    if self.in_js_doc_comment {
                        if using_scratch {
                            doc_scratch.clear();
                            doc_scratch.extend_from_slice(&scratch[start..]);
                            doc_in_scratch = true;
                            doc_from_line = None;
                        } else {
                            doc_from_line = Some((start_off + start, end_off));
                            doc_in_scratch = false;
                        }
                    }
                    if using_scratch {
                        scratch.truncate(start);
                    } else {
                        end_off = start_off + start;
                    }
                    self.in_multiline_comment = true;
                    break;
                }
            }
        }
        let doc_slice: &[u16] = if doc_in_scratch {
            doc_scratch.as_slice()
        } else if let Some((a, b)) = doc_from_line {
            &line[a..b]
        } else {
            &[]
        };
        if !doc_slice.is_empty() && !visit_doc(doc_slice) {
            return None;
        }
        Some(if using_scratch {
            scratch.as_slice()
        } else {
            &line[start_off..end_off]
        })
    }

    #[allow(dead_code)] // Not used by crates/jscomp/build.rs.
    fn is_comment_quoted_units(
        units: &[u16],
        start_of_multiline_comment: usize,
        quote_char: u16,
    ) -> bool {
        let mut search_from = 0;
        while let Some(rel) = units[search_from..start_of_multiline_comment]
            .iter()
            .position(|&c| c == quote_char)
        {
            let start = search_from + rel;
            let mut close_from = start + 1;
            let end = loop {
                let Some(rel_end) = units[close_from..].iter().position(|&c| c == quote_char)
                else {
                    return false;
                };
                let candidate = close_from + rel_end;
                let escapes = units[..candidate]
                    .iter()
                    .rev()
                    .take_while(|&&c| c == b'\\' as u16)
                    .count();
                if escapes % 2 == 1 {
                    close_from = candidate + 1;
                } else {
                    break candidate;
                }
            };
            if end > start_of_multiline_comment {
                return true;
            }
            search_from = end + 1;
        }
        false
    }

    // port: JsFileLineParser#doParse
    pub(crate) fn strip(
        &mut self,
        line: JsString,
        mut visit_doc: impl FnMut(&JsString) -> bool,
    ) -> Option<JsString> {
        // Rust-only (performance divergence): most lines are outside block comments and contain no
        // `/`, so neither `//` nor `/*` can match.
        if !self.in_multiline_comment && !line.as_units().contains(&(b'/' as u16)) {
            return Some(line);
        }
        let mut revised_line = line;
        let mut revised_js_doc_comment_line = JsString::from("");
        if self.in_multiline_comment {
            if let Some(end) = find(&revised_line, "*/", 0) {
                if self.in_js_doc_comment {
                    revised_js_doc_comment_line = revised_line.substring(0, end + 2);
                    self.in_js_doc_comment = false;
                }
                revised_line = revised_line.substring_from(end + 2);
                self.in_multiline_comment = false;
            } else {
                if self.in_js_doc_comment {
                    revised_js_doc_comment_line = revised_line.clone();
                }
                revised_line = JsString::from("");
            }
        }
        if !self.in_multiline_comment {
            loop {
                let start_line = find(&revised_line, "//", 0);
                let start_multi = find(&revised_line, "/*", 0);
                if let Some(start) = start_line
                    && start_multi.is_none_or(|m| start < m)
                {
                    revised_line = revised_line.substring(0, start);
                    break;
                } else if let Some(start) = start_multi {
                    if Self::is_comment_quoted(&revised_line, start, b'\'' as u16)
                        || Self::is_comment_quoted(&revised_line, start, b'"' as u16)
                    {
                        break;
                    }
                    if find(&revised_line, "/**", 0) == Some(start) {
                        self.in_js_doc_comment = true;
                    }
                    if let Some(end) = find(&revised_line, "*/", start + 2) {
                        if self.in_js_doc_comment {
                            if !visit_doc(&revised_line.substring(start, end + 2)) {
                                break;
                            }
                            self.in_js_doc_comment = false;
                        }
                        revised_line = revised_line
                            .substring(0, start)
                            .concat(&revised_line.substring_from(end + 2));
                    } else {
                        if self.in_js_doc_comment {
                            revised_js_doc_comment_line = revised_line.substring_from(start);
                        }
                        revised_line = revised_line.substring(0, start);
                        self.in_multiline_comment = true;
                        break;
                    }
                } else {
                    break;
                }
            }
        }
        if !revised_js_doc_comment_line.is_empty() && !visit_doc(&revised_js_doc_comment_line) {
            return None;
        }
        Some(revised_line)
    }
    // port: JsFileLineParser#isCommentQuoted
    fn is_comment_quoted(
        line: &JsString,
        start_of_multiline_comment: usize,
        quote_char: u16,
    ) -> bool {
        let quote = JsString::from_units(vec![quote_char]);
        let mut start_quote = usize::try_from(line.index_of(&quote)).ok();
        while let Some(start) = start_quote
            && start < start_of_multiline_comment
        {
            let mut closing = usize::try_from(line.index_of_from(&quote, (start + 1) as i32)).ok();
            while let Some(end) = closing
                && Self::is_escaped(line, end)
            {
                closing = usize::try_from(line.index_of_from(&quote, (end + 1) as i32)).ok();
            }
            let Some(end) = closing else {
                return false;
            };
            if end > start_of_multiline_comment {
                return true;
            }
            start_quote = usize::try_from(line.index_of_from(&quote, (end + 1) as i32)).ok();
        }
        false
    }
    // port: JsFileLineParser#isEscaped
    fn is_escaped(line: &JsString, closing_quote_index: usize) -> bool {
        let escape_char_count = line.as_units()[..closing_quote_index]
            .iter()
            .rev()
            .take_while(|c| **c == b'\\' as u16)
            .count();
        escape_char_count % 2 == 1
    }
}
fn find(s: &JsString, needle: &str, from: usize) -> Option<usize> {
    usize::try_from(s.index_of_from(needle, from as i32)).ok()
}

#[allow(dead_code)] // Not used by crates/jscomp/build.rs.
#[inline]
fn find_pair(hay: &[u16], a: u16, b: u16) -> Option<usize> {
    let mut i = 0;
    let limit = hay.len().checked_sub(1)?;
    while i < limit {
        let rel = hay[i..limit].iter().position(|&u| u == a)?;
        let at = i + rel;
        if hay[at + 1] == b {
            return Some(at);
        }
        i = at + 1;
    }
    None
}

/// Find the earliest `//` (`is_multi = false`) or `/*` (`is_multi = true`) in `hay` in one pass.
#[allow(dead_code)] // Not used by crates/jscomp/build.rs.
#[inline]
fn find_comment_start(hay: &[u16]) -> Option<(usize, bool)> {
    let mut i = 0;
    let limit = hay.len().checked_sub(1)?;
    while i < limit {
        let rel = hay[i..limit].iter().position(|&u| u == b'/' as u16)?;
        let at = i + rel;
        let next = hay[at + 1];
        if next == b'/' as u16 {
            return Some((at, false));
        }
        if next == b'*' as u16 {
            return Some((at, true));
        }
        i = at + 1;
    }
    None
}
pub(crate) struct StringLines {
    input: JsString,
    position: usize,
}
impl StringLines {
    // port: StringReader#StringReader
    pub(crate) fn new(input: JsString) -> Self {
        Self { input, position: 0 }
    }
}
impl Iterator for StringLines {
    type Item = io::Result<JsString>;
    // port: BufferedReader#readLine (StringReader source, preserving UTF-16)
    fn next(&mut self) -> Option<Self::Item> {
        if self.position == self.input.length() {
            return None;
        }
        let start = self.position;
        while self.position < self.input.length() {
            let c = self.input.char_at(self.position);
            self.position += 1;
            if c == 10 || c == 13 {
                let end = self.position - 1;
                if c == 13
                    && self.position < self.input.length()
                    && self.input.char_at(self.position) == 10
                {
                    self.position += 1;
                }
                return Some(Ok(self.input.substring(start, end)));
            }
        }
        Some(Ok(self.input.substring_from(start)))
    }
}
