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
// Ported from Closure Compiler (https://github.com/google/closure-compiler), commit 256ac6a:
//   src/com/google/javascript/jscomp/deps/ModuleNames.java.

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
        // Rust-only (performance divergence): copy runs between ASCII escapes.
        // Leave the common path borrowed until canonicalization.
        let mut escaped = String::new();
        let mut start = 0;
        for (i, b) in input.bytes().enumerate() {
            let replacement = match b {
                b':' => "-",
                b'\\' => "/",
                b' ' => "%20",
                b'[' => "%5B",
                b']' => "%5D",
                b'<' => "%3C",
                b'>' => "%3E",
                _ => continue,
            };
            if start == 0 {
                escaped.reserve(input.len());
            }
            escaped.push_str(&input[start..i]);
            escaped.push_str(replacement);
            start = i + 1;
        }
        if start == 0 {
            return Self::canonicalize_path(input);
        }
        escaped.push_str(&input[start..]);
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
        // Rust-only (performance divergence): Java split("/") drops all
        // trailing empties, but keeps empties between slashes. The separator
        // is ASCII, so borrowed UTF-8 segments give the same split.
        let path = path.trim_end_matches('/');
        // Both "." and ".." end in a dot followed by a slash or end of input.
        if !path.ends_with('.') && !path.contains("./") {
            return path.to_owned();
        }
        let absolute = path.starts_with('/');
        let mut out = String::with_capacity(path.len());
        let mut count = 0;
        // An absolute root and unmatched leading ".." cannot be removed.
        let mut fixed = usize::from(absolute);
        for part in path.split('/') {
            match part {
                "." => continue,
                ".." if count > fixed => {
                    out.truncate(out.rfind('/').unwrap_or(0));
                    count -= 1;
                    continue;
                }
                ".." if absolute => continue,
                ".." => fixed += 1,
                _ => {}
            }
            // port: ModuleNames#MODULE_JOINER
            if count != 0 {
                out.push('/');
            }
            out.push_str(part);
            count += 1;
        }
        if absolute && count == 1 {
            out.push('/');
        }
        out
    }
}
