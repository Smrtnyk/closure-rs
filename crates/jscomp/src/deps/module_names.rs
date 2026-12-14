/*
 * Copyright 2016 The Closure Compiler Authors.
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
//   src/com/google/javascript/jscomp/deps/ModuleNames.java.

use closure_rhino::java_lang::string::split;
pub struct ModuleNames;
impl ModuleNames {
    pub const MODULE_SLASH: &'static str = "/";
    // port: ModuleNames#fileToModuleName
    pub fn file_to_module_name(path: &str) -> String {
        Self::to_module_name(&Self::escape_path(path))
    }
    // port: ModuleNames#fileToJsIdentifier
    pub fn file_to_js_identifier(path: &str) -> String {
        Self::to_js_identifier(&Self::escape_path(path))
    }
    // port: ModuleNames#escapePath
    pub fn escape_path(input: &str) -> String {
        // Rust-only (performance divergence): single-pass escape before canonicalization instead
        // of seven chained `String::replace` allocations.
        let mut escaped = String::with_capacity(input.len());
        for b in input.bytes() {
            match b {
                b':' => escaped.push('-'),
                b'\\' => escaped.push('/'),
                b' ' => escaped.push_str("%20"),
                b'[' => escaped.push_str("%5B"),
                b']' => escaped.push_str("%5D"),
                b'<' => escaped.push_str("%3C"),
                b'>' => escaped.push_str("%3E"),
                _ if b < 0x80 => escaped.push(b as char),
                _ => {
                    // Non-ASCII: fall back to exact char-preserving single-pass loop.
                    escaped.clear();
                    for ch in input.chars() {
                        match ch {
                            ':' => escaped.push('-'),
                            '\\' => escaped.push('/'),
                            ' ' => escaped.push_str("%20"),
                            '[' => escaped.push_str("%5B"),
                            ']' => escaped.push_str("%5D"),
                            '<' => escaped.push_str("%3C"),
                            '>' => escaped.push_str("%3E"),
                            _ => escaped.push(ch),
                        }
                    }
                    break;
                }
            }
        }
        Self::canonicalize_path(&escaped)
    }
    // port: ModuleNames#toJSIdentifier
    pub fn to_js_identifier(path: &str) -> String {
        let mut out = String::with_capacity(path.len());
        Self::push_js_identifier(path, &mut out);
        out
    }
    /// Rust-only (performance divergence): single-pass implementation of `toJSIdentifier` writing
    /// directly into `out`, replacing nine chained `String::replace` allocations.
    fn push_js_identifier(path: &str, out: &mut String) {
        let stripped = Self::strip_js_extension_ref(path);
        let s = stripped.strip_prefix("./").unwrap_or(stripped);
        let bytes = s.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            let b = bytes[i];
            if b < 0x80 {
                match b {
                    b'/' | b'\\' | b'@' | b'+' | b'!' => out.push('$'),
                    b'-' | b':' | b'.' => out.push('_'),
                    b'%' if i + 2 < bytes.len() && bytes[i + 1] == b'2' && bytes[i + 2] == b'0' => {
                        out.push('_');
                        i += 3;
                        continue;
                    }
                    _ => out.push(b as char),
                }
                i += 1;
            } else {
                let ch = s[i..].chars().next().unwrap();
                out.push(ch);
                i += ch.len_utf8();
            }
        }
    }
    // port: ModuleNames#toModuleName
    pub fn to_module_name(path: &str) -> String {
        let trimmed = path.strip_prefix('/').unwrap_or(path);
        let mut out = String::with_capacity(7 + trimmed.len());
        out.push_str("module$");
        Self::push_js_identifier(trimmed, &mut out);
        out
    }
    // port: ModuleNames#stripJsExtension
    fn strip_js_extension_ref(file_name: &str) -> &str {
        if let Some(name) = file_name.strip_suffix(".js") {
            name.strip_suffix(".js.i").unwrap_or(name)
        } else {
            file_name
        }
    }
    // port: ModuleNames#canonicalizePath
    pub fn canonicalize_path(path: &str) -> String {
        let parts = split(path, Self::MODULE_SLASH);
        let mut buffer: Vec<Option<&str>> = vec![None; parts.len()];
        let mut position = 0;
        let mut available = 0;

        let absolute_path = parts.len() > 1 && parts[0].is_empty();
        if absolute_path {
            // If the path starts with "/" (so the left side, index zero, is empty), then the path will
            // always remain absolute. Make the first segment unavailable to touch.
            available -= 1;
        }

        for part in &parts {
            if part == "." {
                continue;
            }

            if part == ".." {
                if available > 0 {
                    // Consume the previous segment.
                    position -= 1;
                    available -= 1;
                    buffer[position] = None;
                } else if !absolute_path {
                    // If this is a relative path, retain "..", as it can't be consumed on the left.
                    buffer[position] = Some(part);
                    position += 1;
                }
                continue;
            }

            buffer[position] = Some(part);
            position += 1;
            available += 1;
        }

        if absolute_path && position == 1 {
            return Self::MODULE_SLASH.into(); // special-case single absolute segment as joining [""] doesn't work
        }
        // port: ModuleNames#MODULE_JOINER (Joiner.on(MODULE_SLASH).join(Arrays.copyOf(buffer, position)))
        buffer[..position]
            .iter()
            .map(|part| part.expect("null"))
            .collect::<Vec<_>>()
            .join(Self::MODULE_SLASH)
    }
}
