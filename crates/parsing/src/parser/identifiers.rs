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
//   src/com/google/javascript/jscomp/parsing/parser/Identifiers.java.

#![allow(clippy::manual_range_contains)] // Preserve Java's non-short-circuit ASCII fast path.

use closure_rhino::java_lang::{is_digit, is_letter};

/// JS identifier parsing utilities.
pub struct Identifiers;

// Rust-only (performance divergence): single-load ASCII lookup tables avoid repeated range tests
// across the scanner's identifier scanning loop.
const ASCII_ID_START: [bool; 128] = {
    let mut t = [false; 128];
    let mut i = 0;
    while i < 128 {
        t[i] = (i >= b'A' as usize && i <= b'Z' as usize)
            || (i >= b'a' as usize && i <= b'z' as usize)
            || i == b'_' as usize
            || i == b'$' as usize;
        i += 1;
    }
    t
};

pub(super) const ASCII_ID_PART: [bool; 128] = {
    let mut t = ASCII_ID_START;
    let mut i = b'0' as usize;
    while i <= b'9' as usize {
        t[i] = true;
        i += 1;
    }
    t
};

impl Identifiers {
    // Intentional to minimize branches in this code
    // port: Identifiers#isIdentifierStart
    #[inline]
    pub fn is_identifier_start(ch: u16) -> bool {
        // Most code is written in pure ASCII, so create a fast path here.
        if ch <= 127 {
            return ASCII_ID_START[ch as usize];
        }
        // Handle non-ASCII characters.
        // TODO(tjgq): This should include all characters with the ID_Start property.
        is_letter(ch)
    }
    // Intentional to minimize branches in this code
    // port: Identifiers#isIdentifierPart
    #[inline]
    pub fn is_identifier_part(ch: u16) -> bool {
        // Most code is written in pure ASCII, so create a fast path here.
        if ch <= 127 {
            return ASCII_ID_PART[ch as usize];
        }
        // Handle non-ASCII characters.
        // TODO(tjgq): This should include all characters with the ID_Continue property, plus
        // Zero Width Non-Joiner and Zero Width Joiner.
        Self::is_identifier_start(ch) || is_digit(ch)
    }
    // port: Identifiers#<init>
    pub fn new() -> Self {
        Self
    }
}
impl Default for Identifiers {
    fn default() -> Self {
        Self::new()
    }
}
