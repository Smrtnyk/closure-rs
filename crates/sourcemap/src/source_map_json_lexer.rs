/*
 * Copyright 2026 The Closure Compiler Authors.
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
// Ported from Closure Compiler (https://github.com/google/closure-compiler), commit 89e9466:
//   src/com/google/debugging/sourcemap/SourceMapJsonLexer.java.

use crate::source_map_parse_exception::SourceMapParseException as Error;
use closure_rhino::js_string::JsString;
#[inline]
pub(crate) fn starts_with_ascii(units: &[u16], pos: usize, lit: &[u8]) -> bool {
    units
        .get(pos..pos + lit.len())
        .is_some_and(|slice| slice.iter().zip(lit).all(|(&u, &b)| u == u16::from(b)))
}

#[inline]
fn hex_digit(u: u16) -> Option<u16> {
    match u {
        0x30..=0x39 => Some(u - 0x30),
        0x41..=0x46 => Some(u - 0x41 + 10),
        0x61..=0x66 => Some(u - 0x61 + 10),
        _ => None,
    }
}

pub struct SourceMapJsonLexer {
    pub json: JsString,
    pub pos: usize,
    pub length: usize,
}
impl SourceMapJsonLexer {
    // port: SourceMapJsonLexer#SourceMapJsonLexer
    pub fn new(json: impl Into<JsString>) -> Self {
        let json = json.into();
        let length = json.length();
        Self {
            json,
            pos: 0,
            length,
        }
    }
    // port: SourceMapJsonLexer#skipWhitespace
    pub fn skip_whitespace(&mut self) {
        let units = self.json.as_units();
        let mut pos = self.pos;
        let len = self.length;
        while pos < len {
            let c = units[pos];
            if c == b' ' as u16 || c == b'\t' as u16 || c == b'\n' as u16 || c == b'\r' as u16 {
                pos += 1;
            } else {
                break;
            }
        }
        self.pos = pos;
    }
    // port: SourceMapJsonLexer#hasNext
    pub fn has_next(&mut self) -> bool {
        self.skip_whitespace();
        if self.pos >= self.length {
            return false;
        }
        let c = self.json.as_units()[self.pos];
        c != b']' as u16 && c != b'}' as u16
    }
    // port: SourceMapJsonLexer#beginObject
    pub fn begin_object(&mut self) -> Result<(), Error> {
        self.skip_whitespace();
        if self.pos < self.length && self.json.as_units()[self.pos] == b'{' as u16 {
            self.pos += 1;
        } else {
            return Err(Error::new("Expected '{'"));
        }
        Ok(())
    }
    // port: SourceMapJsonLexer#endObject
    pub fn end_object(&mut self) -> Result<(), Error> {
        self.skip_whitespace();
        if self.pos < self.length && self.json.as_units()[self.pos] == b'}' as u16 {
            self.pos += 1;
        } else {
            return Err(Error::new("Expected '}'"));
        }
        Ok(())
    }
    // port: SourceMapJsonLexer#beginArray
    pub fn begin_array(&mut self) -> Result<(), Error> {
        self.skip_whitespace();
        if self.pos < self.length && self.json.as_units()[self.pos] == b'[' as u16 {
            self.pos += 1;
        } else {
            return Err(Error::new("Expected '['"));
        }
        Ok(())
    }
    // port: SourceMapJsonLexer#endArray
    pub fn end_array(&mut self) -> Result<(), Error> {
        self.skip_whitespace();
        if self.pos < self.length && self.json.as_units()[self.pos] == b']' as u16 {
            self.pos += 1;
        } else {
            return Err(Error::new("Expected ']'"));
        }
        Ok(())
    }
    // port: SourceMapJsonLexer#nextName
    pub fn next_name(&mut self) -> Result<JsString, Error> {
        let name = self.next_string()?;
        self.skip_whitespace();
        if self.pos < self.length && self.json.as_units()[self.pos] == b':' as u16 {
            self.pos += 1;
        } else {
            return Err(Error::new("Expected ':'"));
        }
        Ok(name)
    }
    pub(crate) fn next_name_strict(&mut self) -> Result<JsString, Error> {
        let name = self.next_string_strict()?;
        self.skip_whitespace();
        if self.pos < self.length && self.json.as_units()[self.pos] == b':' as u16 {
            self.pos += 1;
        } else {
            return Err(Error::new("Expected ':'"));
        }
        Ok(name)
    }
    // port: SourceMapJsonLexer#nextStringOrNull
    pub fn next_string_or_null(&mut self) -> Result<Option<JsString>, Error> {
        self.skip_whitespace();
        if starts_with_ascii(self.json.as_units(), self.pos, b"null") {
            self.pos += 4;
            return Ok(None);
        }
        Ok(Some(self.next_string()?))
    }
    pub(crate) fn next_string_or_null_strict(&mut self) -> Result<Option<JsString>, Error> {
        self.skip_whitespace();
        if starts_with_ascii(self.json.as_units(), self.pos, b"null") {
            self.pos += 4;
            return Ok(None);
        }
        Ok(Some(self.next_string_strict()?))
    }
    // Preserve the Java statement order.
    #[allow(clippy::needless_late_init)]
    // port: SourceMapJsonLexer#nextString
    pub fn next_string(&mut self) -> Result<JsString, Error> {
        self.next_string_impl(false)
    }
    pub(crate) fn next_string_strict(&mut self) -> Result<JsString, Error> {
        self.next_string_impl(true)
    }
    fn next_string_impl(&mut self, strict: bool) -> Result<JsString, Error> {
        self.skip_whitespace();
        let units = self.json.as_units();
        if self.pos >= self.length || units[self.pos] != b'"' as u16 {
            return Err(Error::new("Expected string"));
        }
        self.pos += 1;
        let start = self.pos;
        let mut pos = start;
        let len = self.length;
        let mut has_escape = false;
        while pos < len {
            let c = units[pos];
            if c == b'"' as u16 {
                break;
            }
            if c == b'\\' as u16 {
                has_escape = true;
                pos += 2;
                continue;
            }
            if strict && c < 0x20 {
                return Err(Error::new("Unescaped control character in string"));
            }
            pos += 1;
        }
        self.pos = pos;
        if pos >= len {
            return Err(Error::new("Unterminated string"));
        }
        let result = if !has_escape {
            self.json.substring(start, pos)
        } else {
            Self::unescape(&self.json, start, pos, strict)?
        };
        self.pos = pos + 1;
        Ok(result)
    }
    // port: SourceMapJsonLexer#nextInt
    pub fn next_int(&mut self) -> Result<i32, Error> {
        self.skip_whitespace();
        let units = self.json.as_units();
        let start = self.pos;
        let mut pos = start;
        let neg = pos < self.length && units[pos] == b'-' as u16;
        if neg {
            pos += 1;
        }
        let digit_start = pos;
        let mut acc: i64 = 0;
        let mut overflow = false;
        while pos < self.length {
            let c = units[pos];
            if c >= b'0' as u16 && c <= b'9' as u16 {
                let d = i64::from(c - b'0' as u16);
                acc = acc.saturating_mul(10).saturating_add(d);
                if acc > i64::from(i32::MAX) + 1 {
                    overflow = true;
                }
                pos += 1;
            } else {
                break;
            }
        }
        self.pos = pos;
        if start == pos {
            return Err(Error::new("Expected integer"));
        }
        if digit_start < pos && !overflow {
            let signed = if neg { -acc } else { acc };
            if let Ok(v) = i32::try_from(signed) {
                return Ok(v);
            }
        }
        closure_rhino::java_lang::parse_int(&units[start..pos], 10).map_err(|_| {
            Error::new(JsString::from("Invalid integer: ").concat(&self.json.substring(start, pos)))
        })
    }
    pub(crate) fn next_int_strict(&mut self) -> Result<i32, Error> {
        self.skip_whitespace();
        let units = self.json.as_units();
        let start = self.pos;
        let mut pos = start;
        let neg = pos < self.length && units[pos] == b'-' as u16;
        if neg {
            pos += 1;
        }
        let digit_start = pos;
        if pos >= self.length || units[pos] < b'0' as u16 || units[pos] > b'9' as u16 {
            return Err(Error::new("Expected integer"));
        }
        // Reject leading zero followed by digits (e.g. `01`) so Gson handles lenient syntax.
        if units[pos] == b'0' as u16
            && pos + 1 < self.length
            && units[pos + 1] >= b'0' as u16
            && units[pos + 1] <= b'9' as u16
        {
            return Err(Error::new("Leading zero in integer"));
        }
        let mut acc: i64 = 0;
        while pos < self.length {
            let c = units[pos];
            if c >= b'0' as u16 && c <= b'9' as u16 {
                acc = acc
                    .checked_mul(10)
                    .and_then(|v| v.checked_add(i64::from(c - b'0' as u16)))
                    .ok_or_else(|| Error::new("Integer overflow"))?;
                pos += 1;
            } else {
                break;
            }
        }
        self.pos = pos;
        if digit_start == pos {
            return Err(Error::new("Expected integer"));
        }
        let signed = if neg { -acc } else { acc };
        i32::try_from(signed).map_err(|_| Error::new("Integer overflow"))
    }
    // port: SourceMapJsonLexer#nextRawValue
    pub fn next_raw_value(&mut self) -> Result<JsString, Error> {
        self.skip_whitespace();
        let start = self.pos;
        self.skip_value()?;
        Ok(self.json.substring(start, self.pos))
    }
    // port: SourceMapJsonLexer#skipValue
    pub fn skip_value(&mut self) -> Result<(), Error> {
        self.skip_value_impl(false)
    }
    pub(crate) fn skip_value_strict(&mut self) -> Result<(), Error> {
        self.skip_value_impl(true)
    }
    fn skip_string_strict(&mut self) -> Result<(), Error> {
        let units = self.json.as_units();
        if self.pos >= self.length || units[self.pos] != b'"' as u16 {
            return Err(Error::new("Expected string"));
        }
        let mut pos = self.pos + 1;
        let len = self.length;
        while pos < len {
            let c = units[pos];
            if c == b'"' as u16 {
                self.pos = pos + 1;
                return Ok(());
            }
            if c == b'\\' as u16 {
                pos += 1;
                if pos >= len {
                    return Err(Error::new("Unterminated string"));
                }
                match units[pos] {
                    0x22 | 0x5c | 0x2f | 0x62 | 0x66 | 0x6e | 0x72 | 0x74 => {
                        pos += 1;
                    }
                    0x75 => {
                        if pos + 4 >= len {
                            return Err(Error::new("Invalid unicode escape sequence"));
                        }
                        for &u in &units[pos + 1..pos + 5] {
                            if hex_digit(u).is_none() {
                                return Err(Error::new("Invalid unicode escape"));
                            }
                        }
                        pos += 5;
                    }
                    _ => return Err(Error::new("Invalid escape sequence")),
                }
            } else if c < 0x20 {
                return Err(Error::new("Unescaped control character in string"));
            } else {
                pos += 1;
            }
        }
        Err(Error::new("Unterminated string"))
    }
    fn skip_value_impl(&mut self, strict: bool) -> Result<(), Error> {
        self.skip_whitespace();
        if self.pos >= self.length {
            return Err(Error::new("Unexpected end of input"));
        }
        let units = self.json.as_units();
        let c = units[self.pos];
        if c == b'{' as u16 {
            self.pos += 1;
            while self.has_next() {
                if strict {
                    self.skip_string_strict()?;
                    self.skip_whitespace();
                    if self.pos < self.length && self.json.as_units()[self.pos] == b':' as u16 {
                        self.pos += 1;
                    } else {
                        return Err(Error::new("Expected ':'"));
                    }
                } else {
                    self.next_name()?;
                }
                self.skip_value_impl(strict)?;
                self.check_comma()?;
            }
            self.end_object()?;
        } else if c == b'[' as u16 {
            self.pos += 1;
            while self.has_next() {
                self.skip_value_impl(strict)?;
                self.check_comma()?;
            }
            self.end_array()?;
        } else if c == b'"' as u16 {
            if strict {
                self.skip_string_strict()?;
            } else {
                self.next_string()?;
            }
        } else if c == b't' as u16 && starts_with_ascii(units, self.pos, b"true") {
            self.pos += 4;
        } else if c == b'f' as u16 && starts_with_ascii(units, self.pos, b"false") {
            self.pos += 5;
        } else if c == b'n' as u16 && starts_with_ascii(units, self.pos, b"null") {
            self.pos += 4;
        } else if c == b'-' as u16 || (c >= b'0' as u16 && c <= b'9' as u16) {
            if strict {
                let mut pos = self.pos;
                let len = self.length;
                if units[pos] == b'-' as u16 {
                    pos += 1;
                }
                if pos >= len {
                    return Err(Error::new("Invalid number"));
                }
                if units[pos] == b'0' as u16 {
                    pos += 1;
                } else if units[pos] >= b'1' as u16 && units[pos] <= b'9' as u16 {
                    pos += 1;
                    while pos < len && units[pos] >= b'0' as u16 && units[pos] <= b'9' as u16 {
                        pos += 1;
                    }
                } else {
                    return Err(Error::new("Invalid number"));
                }
                if pos < len && units[pos] == b'.' as u16 {
                    pos += 1;
                    let frac_start = pos;
                    while pos < len && units[pos] >= b'0' as u16 && units[pos] <= b'9' as u16 {
                        pos += 1;
                    }
                    if pos == frac_start {
                        return Err(Error::new("Invalid number"));
                    }
                }
                if pos < len && (units[pos] == b'e' as u16 || units[pos] == b'E' as u16) {
                    pos += 1;
                    if pos < len && (units[pos] == b'+' as u16 || units[pos] == b'-' as u16) {
                        pos += 1;
                    }
                    let exp_start = pos;
                    while pos < len && units[pos] >= b'0' as u16 && units[pos] <= b'9' as u16 {
                        pos += 1;
                    }
                    if pos == exp_start {
                        return Err(Error::new("Invalid number"));
                    }
                }
                self.pos = pos;
            } else {
                if c == b'-' as u16 {
                    self.pos += 1;
                }
                while self.pos < self.length {
                    let ch = units[self.pos];
                    if (ch >= b'0' as u16 && ch <= b'9' as u16)
                        || ch == b'.' as u16
                        || ch == b'e' as u16
                        || ch == b'E' as u16
                        || ch == b'+' as u16
                        || ch == b'-' as u16
                    {
                        self.pos += 1;
                    } else {
                        break;
                    }
                }
            }
        } else {
            return Err(Error::new(
                JsString::from("Unexpected character: ").concat(&JsString::from_units(vec![c])),
            ));
        }
        Ok(())
    }
    // port: SourceMapJsonLexer#checkComma
    pub fn check_comma(&mut self) -> Result<(), Error> {
        let has_comma = self.try_consume_comma();
        if has_comma && !self.has_next() {
            return Err(Error::new("Unexpected trailing comma"));
        }
        if !has_comma && self.has_next() {
            return Err(Error::new("Expected ','"));
        }
        Ok(())
    }
    // port: SourceMapJsonLexer#tryConsumeComma
    pub fn try_consume_comma(&mut self) -> bool {
        self.skip_whitespace();
        if self.pos < self.length && self.json.as_units()[self.pos] == b',' as u16 {
            self.pos += 1;
            return true;
        }
        false
    }
    // port: SourceMapJsonLexer#unescape
    fn unescape(s: &JsString, start: usize, end: usize, strict: bool) -> Result<JsString, Error> {
        let units = s.as_units();
        let mut sb = Vec::with_capacity(end - start);
        let mut i = start;
        while i < end {
            let chunk_start = i;
            while i < end && units[i] != b'\\' as u16 {
                i += 1;
            }
            if i > chunk_start {
                sb.extend_from_slice(&units[chunk_start..i]);
            }
            if i < end {
                // units[i] == '\\'
                if i + 1 < end {
                    i += 1;
                    let next = units[i];
                    match next {
                        0x22 => sb.push(b'"' as u16),
                        0x5c => sb.push(b'\\' as u16),
                        0x2f => sb.push(b'/' as u16),
                        0x62 => sb.push(b'\x08' as u16),
                        0x66 => sb.push(b'\x0c' as u16),
                        0x6e => sb.push(b'\n' as u16),
                        0x72 => sb.push(b'\r' as u16),
                        0x74 => sb.push(b'\t' as u16),
                        0x75 => {
                            if i + 4 >= end {
                                return Err(Error::new("Invalid unicode escape sequence"));
                            }
                            let v = if let (Some(d0), Some(d1), Some(d2), Some(d3)) = (
                                hex_digit(units[i + 1]),
                                hex_digit(units[i + 2]),
                                hex_digit(units[i + 3]),
                                hex_digit(units[i + 4]),
                            ) {
                                (d0 << 12) | (d1 << 8) | (d2 << 4) | d3
                            } else if strict {
                                return Err(Error::new(
                                    JsString::from("Invalid unicode escape: ")
                                        .concat(&s.substring(i + 1, i + 5)),
                                ));
                            } else {
                                closure_rhino::java_lang::parse_int(&units[i + 1..i + 5], 16)
                                    .map_err(|_| {
                                        Error::new(
                                            JsString::from("Invalid unicode escape: ")
                                                .concat(&s.substring(i + 1, i + 5)),
                                        )
                                    })? as u16
                            };
                            sb.push(v);
                            i += 4;
                        }
                        _ if strict => {
                            return Err(Error::new("Invalid escape sequence"));
                        }
                        _ => sb.push(next),
                    }
                    i += 1;
                } else {
                    sb.push(units[i]);
                    i += 1;
                }
            }
        }
        Ok(JsString::from_units(sb))
    }
}
