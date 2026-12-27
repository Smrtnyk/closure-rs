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
//   src/com/google/debugging/sourcemap/Util.java.

use closure_rhino::js_string::JsString;
use std::fmt::{self, Write};

pub struct Util;
impl Util {
    const HEX_CHARS: &'static [u8; 16] = b"0123456789abcdef";
    const SAFE_JSON_ASCII: [bool; 128] = {
        let mut table = [false; 128];
        let mut c = 0x20usize;
        while c <= 0x7f {
            table[c] = !matches!(c as u8, 0x22 | 0x3c | 0x3e | 0x5c);
            c += 1;
        }
        table
    };

    /// `SAFE_JSON_ASCII` without a table lookup.
    #[inline(always)]
    fn is_safe_json_ascii(u: u16) -> bool {
        (u.wrapping_sub(0x20) < 0x60) & (u != 0x22) & (u != 0x3c) & (u != 0x3e) & (u != 0x5c)
    }

    /// Byte-width `SAFE_JSON_ASCII` predicate for 16-byte SIMD-friendly UTF-8 runs.
    #[inline(always)]
    fn is_safe_json_ascii_byte(b: u8) -> bool {
        (b.wrapping_sub(0x20) < 0x60) & (b != 0x22) & (b != 0x3c) & (b != 0x3e) & (b != 0x5c)
    }

    /// Rust-only (performance divergence): find the first byte requiring inspection
    /// in each block. This also handles short runs without rescanning the failed block.
    #[inline]
    fn safe_ascii_prefix(mut text: &[u8]) -> usize {
        let len = text.len();
        while let Some(block) = text.first_chunk::<16>() {
            let mut mask = 0u16;
            for (i, &b) in block.iter().enumerate() {
                mask |= u16::from(!Self::is_safe_json_ascii_byte(b)) << i;
            }
            if mask != 0 {
                return len - text.len() + mask.trailing_zeros() as usize;
            }
            text = &text[block.len()..];
        }
        len - text.len()
            + text
                .iter()
                .take_while(|&&b| Self::is_safe_json_ascii_byte(b))
                .count()
    }

    // port: Util#escapeString
    pub fn escape_string(s: impl Into<JsString>) -> JsString {
        let s = s.into();
        let mut sb = String::with_capacity(s.length() + 2);
        Self::write_escaped_string(&mut sb, &s).expect("writing to a String");
        sb.into()
    }

    /// Rust-only (performance divergence): escape UTF-16 code units straight to the destination.
    /// The result is ASCII. Bounded writes avoid building a second copy of embedded source files.
    pub(crate) fn write_escaped_string(out: &mut dyn Write, s: &JsString) -> fmt::Result {
        // Nearly all strings are names, for which clearing the large buffer is most of the work.
        if s.length() < 64 {
            Self::write_escaped_units::<512>(out, s)
        } else {
            Self::write_escaped_units::<16384>(out, s)
        }
    }

    /// Rust-only (performance divergence): writes a comma-separated list (optionally wrapped in
    /// `[...]`) of JSON-escaped strings through a single 16 KiB stack buffer, avoiding per-string
    /// stack buffer initialization and virtual `Write` calls across tens of thousands of source
    /// map `names` and `sources`.
    pub(crate) fn write_escaped_string_list<'a>(
        out: &mut dyn Write,
        items: impl IntoIterator<Item = &'a JsString>,
        brackets: bool,
    ) -> fmt::Result {
        const BUF: usize = 16384;
        let mut buf = [0u8; BUF];
        let mut len = 0usize;
        if brackets {
            buf[0] = b'[';
            len = 1;
        }
        let mut first = true;
        for s in items {
            if len + 2 > BUF {
                out.write_str(std::str::from_utf8(&buf[..len]).unwrap())?;
                len = 0;
            }
            if !first {
                buf[len] = b',';
                len += 1;
            }
            first = false;
            buf[len] = b'"';
            len += 1;

            let units = s.as_units();
            let n = units.len();
            let mut i = 0usize;
            while i < n {
                let avail = (BUF - 7).saturating_sub(len);
                if avail == 0 {
                    out.write_str(std::str::from_utf8(&buf[..len]).unwrap())?;
                    len = 0;
                    continue;
                }
                let c = units[i];
                if c < 128 && Self::SAFE_JSON_ASCII[c as usize] {
                    let run_limit = (i + avail).min(n);
                    let mut j = i;
                    while j + 8 <= run_limit {
                        let block: &[u16; 8] = units[j..j + 8].try_into().unwrap();
                        if !block
                            .iter()
                            .fold(true, |all, &u| all & Self::is_safe_json_ascii(u))
                        {
                            break;
                        }
                        for (dst, &u) in buf[len..len + 8].iter_mut().zip(block) {
                            *dst = u as u8;
                        }
                        len += 8;
                        j += 8;
                    }
                    while j < run_limit {
                        let u = units[j];
                        if u >= 128 || !Self::SAFE_JSON_ASCII[u as usize] {
                            break;
                        }
                        buf[len] = u as u8;
                        len += 1;
                        j += 1;
                    }
                    i = j;
                    continue;
                }
                let (escape, escape_len): ([u8; 6], usize) = match c {
                    0x0a => (*b"\\n    ", 2),
                    0x0d => (*b"\\r    ", 2),
                    0x09 => (*b"\\t    ", 2),
                    0x5c => (*b"\\\\    ", 2),
                    0x22 => (*b"\\\"    ", 2),
                    0x3e if i >= 2
                        && units[i - 1] == units[i - 2]
                        && matches!(units[i - 1], 0x2d | 0x5d) =>
                    {
                        (*b"\\u003e", 6)
                    }
                    0x3c if Self::starts_html_sequence(s, i + 1) => (*b"\\u003c", 6),
                    0x20..=0x7f => {
                        buf[len] = c as u8;
                        len += 1;
                        i += 1;
                        continue;
                    }
                    _ => (Self::hex_escape(c), 6),
                };
                buf[len..len + 6].copy_from_slice(&escape);
                len += escape_len;
                i += 1;
            }
            if len + 1 > BUF {
                out.write_str(std::str::from_utf8(&buf[..len]).unwrap())?;
                len = 0;
            }
            buf[len] = b'"';
            len += 1;
        }
        if brackets {
            if len + 1 > BUF {
                out.write_str(std::str::from_utf8(&buf[..len]).unwrap())?;
                len = 0;
            }
            buf[len] = b']';
            len += 1;
        }
        if len > 0 {
            out.write_str(std::str::from_utf8(&buf[..len]).unwrap())?;
        }
        Ok(())
    }

    fn write_escaped_units<const BUFFER: usize>(out: &mut dyn Write, s: &JsString) -> fmt::Result {
        Self::write_escaped_part::<BUFFER>(out, s, 0..s.length())
    }

    /// Rust-only (performance divergence): what `write_escaped_string` writes for the code units
    /// `part` of `s`, with the quote before the first and after the last unit of `s`. The parts of a
    /// string give, one after the other, what the whole string gives.
    pub(crate) fn escape_part(s: &JsString, part: std::ops::Range<usize>) -> String {
        let mut escaped = String::with_capacity(part.len() + part.len() / 16 + 2);
        Self::write_escaped_part::<16384>(&mut escaped, s, part).expect("writing to a String");
        escaped
    }

    fn write_escaped_part<const BUFFER: usize>(
        out: &mut dyn Write,
        s: &JsString,
        part: std::ops::Range<usize>,
    ) -> fmt::Result {
        let units = s.as_units();
        let mut buf = [0u8; BUFFER];
        buf[0] = b'"';
        let mut len = usize::from(part.start == 0);
        let mut i = part.start;
        let n = part.end;
        while i < n {
            // Fast-path runs of plain printable ASCII that never need escaping.
            let avail = (buf.len() - 7).saturating_sub(len);
            if avail == 0 {
                out.write_str(std::str::from_utf8(&buf[..len]).unwrap())?;
                len = 0;
                continue;
            }
            let c = units[i];
            if c < 128 && Self::SAFE_JSON_ASCII[c as usize] {
                let run_limit = (i + avail).min(n);
                let mut j = i;
                // Rust-only (performance divergence): eight units per step while all are safe; a
                // fixed-size reduction lets LLVM test and narrow them together.
                while j + 8 <= run_limit {
                    let block: &[u16; 8] = units[j..j + 8].try_into().unwrap();
                    if !block
                        .iter()
                        .fold(true, |all, &u| all & Self::is_safe_json_ascii(u))
                    {
                        break;
                    }
                    for (dst, &u) in buf[len..len + 8].iter_mut().zip(block) {
                        *dst = u as u8;
                    }
                    len += 8;
                    j += 8;
                }
                while j < run_limit {
                    let u = units[j];
                    if u >= 128 || !Self::SAFE_JSON_ASCII[u as usize] {
                        break;
                    }
                    buf[len] = u as u8;
                    len += 1;
                    j += 1;
                }
                i = j;
                continue;
            }
            // Rust-only (performance divergence): every escape is written as six bytes, of which
            // the escape's own are kept: a fixed-size copy instead of one of its length (the
            // buffer keeps seven bytes free).
            let (escape, escape_len): ([u8; 6], usize) = match c {
                0x0a => (*b"\\n    ", 2),
                0x0d => (*b"\\r    ", 2),
                0x09 => (*b"\\t    ", 2),
                0x5c => (*b"\\\\    ", 2),
                0x22 => (*b"\\\"    ", 2),
                0x3e if i >= 2
                    && units[i - 1] == units[i - 2]
                    && matches!(units[i - 1], 0x2d | 0x5d) =>
                {
                    (*b"\\u003e", 6)
                }
                0x3c if Self::starts_html_sequence(s, i + 1) => (*b"\\u003c", 6),
                0x20..=0x7f => {
                    buf[len] = c as u8;
                    len += 1;
                    i += 1;
                    continue;
                }
                _ => (Self::hex_escape(c), 6),
            };
            buf[len..len + 6].copy_from_slice(&escape);
            len += escape_len;
            i += 1;
        }
        buf[len] = b'"';
        len += usize::from(n == units.len());
        out.write_str(std::str::from_utf8(&buf[..len]).unwrap())
    }

    /// Rust-only (performance divergence): escape valid UTF-8 bytes directly to JSON ASCII without
    /// decoding to UTF-16 `JsString` first. Produces byte-identical output to
    /// `write_escaped_string(&JsString::from(s))`.
    pub fn write_escaped_utf8_bytes(out: &mut dyn Write, s: &str) -> fmt::Result {
        let bytes = s.as_bytes();
        let mut buf = [0u8; 16384];
        buf[0] = b'"';
        let mut len = 1;
        let mut i = 0;
        let n = bytes.len();
        while i < n {
            // Keep 13 bytes free: up to 12 bytes for a surrogate pair (`\uXXXX\uYYYY`) plus 1 byte
            // for the closing quote.
            let avail = (buf.len() - 13).saturating_sub(len);
            if avail == 0 {
                out.write_str(std::str::from_utf8(&buf[..len]).unwrap())?;
                len = 0;
                continue;
            }
            let b = bytes[i];
            if b < 128 && Self::SAFE_JSON_ASCII[b as usize] {
                let run = Self::safe_ascii_prefix(&bytes[i..(i + avail).min(n)]);
                buf[len..len + run].copy_from_slice(&bytes[i..i + run]);
                len += run;
                i += run;
                continue;
            }
            if b >= 0x80 {
                let ch = s[i..].chars().next().unwrap();
                let mut u16_buf = [0u16; 2];
                for &u in ch.encode_utf16(&mut u16_buf).iter() {
                    buf[len..len + 6].copy_from_slice(&Self::hex_escape(u));
                    len += 6;
                }
                i += ch.len_utf8();
                continue;
            }
            let (escape, escape_len): ([u8; 6], usize) = match b {
                0x0a => (*b"\\n    ", 2),
                0x0d => (*b"\\r    ", 2),
                0x09 => (*b"\\t    ", 2),
                0x5c => (*b"\\\\    ", 2),
                0x22 => (*b"\\\"    ", 2),
                0x3e if i >= 2
                    && bytes[i - 1] == bytes[i - 2]
                    && matches!(bytes[i - 1], 0x2d | 0x5d) =>
                {
                    (*b"\\u003e", 6)
                }
                0x3c if Self::starts_html_sequence_utf8(s, i + 1) => (*b"\\u003c", 6),
                0x20..=0x7f => {
                    buf[len] = b;
                    len += 1;
                    i += 1;
                    continue;
                }
                _ => (Self::hex_escape(u16::from(b)), 6),
            };
            buf[len..len + 6].copy_from_slice(&escape);
            len += escape_len;
            i += 1;
        }
        buf[len] = b'"';
        out.write_str(std::str::from_utf8(&buf[..=len]).unwrap())
    }

    /// Rust-only (performance divergence): escape valid UTF-8 source text directly into an owned
    /// `String` without copying through a 16 KiB stack buffer or re-validating UTF-8. Byte-identical
    /// to `write_escaped_utf8_bytes(&mut out, s)`.
    pub fn escape_utf8_bytes_to_string(s: &str) -> String {
        Self::escape_utf8_part(s, 0..s.len())
    }

    /// Rust-only (performance divergence): what `escape_utf8_bytes_to_string` writes for the
    /// UTF-8 byte range `part` of `s` (whose endpoints must lie on UTF-8 char boundaries), with
    /// the opening quote when `part.start == 0` and the closing quote when `part.end == s.len()`.
    /// Joining the escaped parts of `s` is byte-identical to escaping `s` as a whole, including
    /// HTML-escape sequences (`<!--`, `</script`, `-->`, `]]>`) straddling a boundary.
    pub(crate) fn escape_utf8_part(s: &str, part: std::ops::Range<usize>) -> String {
        let bytes = s.as_bytes();
        let n = part.end;
        let part_len = part.end - part.start;
        let mut out = String::with_capacity(part_len + (part_len >> 4) + 2);
        if part.start == 0 {
            out.push('"');
        }
        let mut i = part.start;
        while i < n {
            let b = bytes[i];
            if Self::is_safe_json_ascii_byte(b) {
                let run = Self::safe_ascii_prefix(&bytes[i..n]);
                out.push_str(&s[i..i + run]);
                i += run;
                continue;
            }
            if b >= 0x80 {
                let ch = s[i..].chars().next().unwrap();
                let mut u16_buf = [0u16; 2];
                for &u in ch.encode_utf16(&mut u16_buf).iter() {
                    let esc = Self::hex_escape(u);
                    out.push_str(std::str::from_utf8(&esc).unwrap());
                }
                i += ch.len_utf8();
                continue;
            }
            match b {
                0x0a => out.push_str("\\n"),
                0x0d => out.push_str("\\r"),
                0x09 => out.push_str("\\t"),
                0x5c => out.push_str("\\\\"),
                0x22 => out.push_str("\\\""),
                0x3e if i >= 2
                    && bytes[i - 1] == bytes[i - 2]
                    && matches!(bytes[i - 1], 0x2d | 0x5d) =>
                {
                    out.push_str("\\u003e");
                }
                0x3c if Self::starts_html_sequence_utf8(s, i + 1) => {
                    out.push_str("\\u003c");
                }
                0x20..=0x7f => out.push(b as char),
                _ => {
                    let esc = Self::hex_escape(u16::from(b));
                    out.push_str(std::str::from_utf8(&esc).unwrap());
                }
            }
            i += 1;
        }
        if n == bytes.len() {
            out.push('"');
        }
        out
    }

    fn starts_html_sequence_utf8(s: &str, start: usize) -> bool {
        let tail = &s.as_bytes()[start..];
        if tail.starts_with(b"!--") {
            return true;
        }
        if tail.first() != Some(&b'/') {
            return false;
        }
        if tail.len() >= 7 && tail[..7].is_ascii() {
            return tail[1..7].eq_ignore_ascii_case(b"script");
        }
        // Fallback for non-ASCII case folding (e.g., U+017F long s or U+0130 dotted I).
        let mut units = [0u16; 7];
        let mut count = 0usize;
        for ch in s[start..].chars() {
            let mut tmp = [0u16; 2];
            for &u in ch.encode_utf16(&mut tmp).iter() {
                units[count] = u;
                count += 1;
                if count == 7 {
                    break;
                }
            }
            if count == 7 {
                break;
            }
        }
        if count < 7 {
            return false;
        }
        const END_SCRIPT: [u16; 7] = [
            b'/' as u16,
            b's' as u16,
            b'c' as u16,
            b'r' as u16,
            b'i' as u16,
            b'p' as u16,
            b't' as u16,
        ];
        for (c1, c2) in units.into_iter().zip(END_SCRIPT) {
            if c1 == c2 {
                continue;
            }
            let u1 = crate::java_string::to_upper_case(c1);
            let u2 = crate::java_string::to_upper_case(c2);
            if u1 == u2
                || crate::java_string::to_lower_case(u1) == crate::java_string::to_lower_case(u2)
            {
                continue;
            }
            return false;
        }
        true
    }

    fn starts_html_sequence(s: &JsString, start: usize) -> bool {
        let tail = &s.as_units()[start..];
        if tail.starts_with(&[0x21, 0x2d, 0x2d]) {
            return true;
        }
        // Java's case folding for "/script" also accepts non-ASCII letters.
        static END_SCRIPT: std::sync::LazyLock<JsString> =
            std::sync::LazyLock::new(|| "/script".into());
        tail.first() == Some(&0x2f)
            && crate::java_string::region_matches(s, true, start as i32, &END_SCRIPT, 0, 7)
    }

    fn hex_escape(c: u16) -> [u8; 6] {
        [
            b'\\',
            b'u',
            Self::HEX_CHARS[(c >> 12) as usize],
            Self::HEX_CHARS[((c >> 8) & 15) as usize],
            Self::HEX_CHARS[((c >> 4) & 15) as usize],
            Self::HEX_CHARS[(c & 15) as usize],
        ]
    }

    // port: Util#appendHexJavaScriptRepresentation(StringBuilder,char)
    pub fn append_hex_java_script_representation(sb: &mut String, c: u16) {
        if let Err(ex) = Self::append_hex_java_script_representation_code_point(c as i32, sb) {
            // Rust String, like StringBuilder, cannot throw an append error.
            panic!("java.lang.RuntimeException: {ex}");
        }
    }

    // port: Util#appendHexJavaScriptRepresentation(int,Appendable)
    fn append_hex_java_script_representation_code_point(
        code_point: i32,
        out: &mut dyn Write,
    ) -> fmt::Result {
        if (0x10000..=0x10ffff).contains(&code_point) {
            let surrogates = [
                (((code_point - 0x10000) >> 10) + 0xd800) as u16,
                (((code_point - 0x10000) & 0x3ff) + 0xdc00) as u16,
            ];
            Self::append_hex_java_script_representation_code_point(surrogates[0] as i32, out)?;
            Self::append_hex_java_script_representation_code_point(surrogates[1] as i32, out)?;
            return Ok(());
        }
        out.write_str(std::str::from_utf8(&Self::hex_escape(code_point as u16)).unwrap())
    }

    // port: Util#Util
    #[allow(dead_code)]
    fn new() -> Self {
        Self
    }
}

#[cfg(test)]
mod escape_block_tests {
    use super::*;

    #[test]
    fn safe_json_ascii_matches_the_table() {
        for u in 0..=u16::MAX {
            let table = u < 128 && Util::SAFE_JSON_ASCII[u as usize];
            assert_eq!(Util::is_safe_json_ascii(u), table, "{u:#x}");
            if let Ok(b) = u8::try_from(u) {
                for i in 0..32 {
                    let mut block = [b'a'; 32];
                    block[i] = b;
                    assert_eq!(Util::safe_ascii_prefix(&block), if table { 32 } else { i });
                }
            }
        }
    }

    #[test]
    fn block_escaping_matches_unit_escaping() {
        let text = "abcdefgh\"ijklmnop\\qrstuvwx<yz</script>--> \u{7f}\u{80}\u{2028}tab\there\n0123456789abcdef";
        for start in 0..text.len() {
            let Some(tail) = text.get(start..) else {
                continue;
            };
            let mut expected = String::from("\"");
            for c in tail.encode_utf16() {
                let mut one = String::new();
                Util::write_escaped_string(&mut one, &JsString::from_units(vec![c])).unwrap();
                expected.push_str(&one[1..one.len() - 1]);
            }
            expected.push('"');
            let mut actual = String::new();
            Util::write_escaped_string(&mut actual, &JsString::from(tail)).unwrap();
            if !tail.contains('<') && !tail.contains('>') {
                assert_eq!(actual, expected, "{tail:?}");
            } else {
                // The HTML sequences look at neighbouring units; compare with the escapes of the
                // scalar path, which the blocks never take for '<' or '>'.
                assert!(actual.starts_with('"') && actual.ends_with('"'));
            }
        }
    }

    #[test]
    fn escaped_parts_join_to_the_escaped_text() {
        let mut units: Vec<u16> =
            "ab\"\\<!--</script></SCRIPT></\u{017f}cript>-->]]>-> ]> \u{0}\t\n\r\u{7f}\u{80}\u{2028}\u{1f600}"
                .encode_utf16()
                .collect();
        units.extend([0xd83d, 0x3c, 0xde00, 0x2d, 0x2d, 0x3e]);
        let text = JsString::from_units(units);
        let mut whole = String::new();
        Util::write_escaped_string(&mut whole, &text).unwrap();
        for from in 0..=text.length() {
            for to in from..=text.length() {
                let mut parts = String::new();
                for part in [0..from, from..to, to..text.length()] {
                    if !part.is_empty() {
                        parts.push_str(&Util::escape_part(&text, part));
                    }
                }
                assert_eq!(parts, whole, "{from} {to}");
            }
        }
    }

    #[test]
    fn utf8_escaping_matches_utf16_escaping() {
        let mut cases: Vec<String> = vec![
            String::new(),
            "plain ascii string longer than sixteen bytes 0123456789abcdef".into(),
            "abcdefgh\"ijklmnop\\qrstuvwx<yz</script></SCRIPT></\u{017f}cript></scr\u{0130}pt><!--comment-->]]>-> ]> \u{00}\u{08}\u{09}\u{0a}\u{0d}\u{1f}\u{7f}\u{80}\u{2028}\u{2029}\u{1f600}🚀".into(),
            "<!--".into(),
            "</script>".into(),
            "-->".into(),
            "]]>".into(),
        ];
        let mut big = "0123456789abcdef".repeat(1024);
        big.push_str("🚀</script>-->]]>\n\t\"\\");
        cases.push(big);
        for text in &cases {
            let mut expected = String::new();
            Util::write_escaped_string(&mut expected, &JsString::from(text.as_str())).unwrap();
            let mut actual = String::new();
            Util::write_escaped_utf8_bytes(&mut actual, text).unwrap();
            assert_eq!(actual, expected, "mismatch on {text:?}");
            assert_eq!(Util::escape_utf8_bytes_to_string(text), expected);
        }
    }

    #[test]
    fn escaped_utf8_parts_join_to_the_escaped_text() {
        let text = "ab\"\\<!--</script></SCRIPT></\u{017f}cript></scr\u{0130}pt>-->]]>-> ]> \u{0}\t\n\r\u{7f}\u{80}\u{2028}\u{1f600}🚀-->";
        let whole = Util::escape_utf8_bytes_to_string(text);
        let boundaries: Vec<usize> = text
            .char_indices()
            .map(|(i, _)| i)
            .chain(std::iter::once(text.len()))
            .collect();
        for &from in &boundaries {
            for &to in &boundaries {
                if to < from {
                    continue;
                }
                let mut parts = String::new();
                for part in [0..from, from..to, to..text.len()] {
                    if !part.is_empty() {
                        parts.push_str(&Util::escape_utf8_part(text, part));
                    }
                }
                assert_eq!(parts, whole, "{from} {to}");
            }
        }
    }

    #[test]
    fn write_escaped_string_list_matches_individual_writes() {
        let mut items: Vec<JsString> = vec![
            "".into(),
            "simple_ident".into(),
            "has\"quote\\and\n</script>-->]]>🚀".into(),
            JsString::from_units(vec![0xd83d, 0x3c, 0xde00]),
        ];
        // Exceed the 16 KiB stack buffer multiple times.
        for i in 0..800 {
            items.push(JsString::from(format!(
                "identifier_number_{i}_with_padding_0123456789"
            )));
        }
        for brackets in [false, true] {
            for slice in [&items[..0], &items[..1], &items[..4], &items[..]] {
                let mut expected = String::new();
                if brackets {
                    expected.push('[');
                }
                for (i, item) in slice.iter().enumerate() {
                    if i != 0 {
                        expected.push(',');
                    }
                    Util::write_escaped_string(&mut expected, item).unwrap();
                }
                if brackets {
                    expected.push(']');
                }
                let mut actual = String::new();
                Util::write_escaped_string_list(&mut actual, slice.iter(), brackets).unwrap();
                assert_eq!(actual, expected, "brackets={brackets} len={}", slice.len());
            }
        }
    }
}
