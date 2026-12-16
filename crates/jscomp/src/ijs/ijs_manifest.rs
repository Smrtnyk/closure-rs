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
// Ported from Closure Compiler (https://github.com/google/closure-compiler), commit 256ac6a:
//   src/com/google/javascript/jscomp/ijs/IjsManifest.java.

//! Port of `com.google.javascript.jscomp.ijs.IjsManifest`: manifest of allowed root-relative
//! source paths produced by JsTrimmer, used to filter `--ijs` inputs before closure-compiler
//! parses them.

use closure_rhino::fast_hash::IndexSet;
use std::borrow::Cow;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::Path;

/// Manifest of allowed root-relative source paths produced by JsTrimmer, used to filter `--ijs`
/// inputs before closure-compiler parses them.
// port: IjsManifest
#[derive(Clone, Debug)]
pub struct IjsManifest {
    allowed_files: IndexSet<String>,
    allowed_dirs: IndexSet<String>,
}

impl IjsManifest {
    const IJS_SUFFIX: &'static str = ".i.js";
    const IJS_OUT_SUFFIX: &'static str = "_ijs_out/";
    const TRUNCATED_FILENAME_PREFIX: &'static str = "transpiled_filename_too_long_";
    const SLASH_TRUNCATED_FILENAME_PREFIX: &'static str = "/transpiled_filename_too_long_";

    /// Reads and parses a JsTrimmer manifest file from `manifest_path`.
    // port: IjsManifest#fromFile
    pub fn from_file(manifest_path: impl AsRef<Path>) -> std::io::Result<Self> {
        let file = File::open(manifest_path)?;
        let reader = BufReader::new(file);
        Self::parse(reader)
    }

    /// Parses manifest lines from `reader`, ignoring empty lines and section headers.
    // port: IjsManifest#parse
    pub fn parse<R: BufRead>(mut reader: R) -> std::io::Result<Self> {
        let mut content = String::new();
        reader.read_to_string(&mut content)?;
        Ok(Self::parse_str(&content))
    }

    fn parse_str(content: &str) -> Self {
        let mut allowed_files = IndexSet::<String>::default();
        let bytes = content.as_bytes();
        let mut start = 0;
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'\n' || bytes[i] == b'\r' {
                let line = &content[start..i];
                if !Self::is_ignored_manifest_line(line) {
                    allowed_files.insert(line.to_owned());
                }
                if bytes[i] == b'\r' && i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
                    i += 2;
                } else {
                    i += 1;
                }
                start = i;
            } else {
                i += 1;
            }
        }
        if start < bytes.len() {
            let line = &content[start..];
            if !Self::is_ignored_manifest_line(line) {
                allowed_files.insert(line.to_owned());
            }
        }
        let allowed_dirs = Self::collect_allowed_directories(&allowed_files);
        Self {
            allowed_files,
            allowed_dirs,
        }
    }

    /// Returns whether a module-root-relative `--ijs` input path should be kept.
    ///
    /// Paths not ending in `.i.js` return `true` so downstream validation can report
    /// `IjsErrors::BAD_IJS_FILE_NAME`.
    // port: IjsManifest#allowsIjsPath
    pub fn allows_ijs_path(&self, relative_ijs_path: &str) -> bool {
        let Some(relative_non_ijs_name) = relative_ijs_path.strip_suffix(Self::IJS_SUFFIX) else {
            return true;
        };
        let normalized = Self::normalize_ijs_tree_artifact_path(relative_non_ijs_name);
        self.is_allowed_normalized_path(&normalized)
    }

    // port: IjsManifest#isIgnoredManifestLine
    fn is_ignored_manifest_line(line: &str) -> bool {
        match line.as_bytes().first() {
            None => true,
            Some(b'{' | b'<' | b'[') => true,
            Some(_) => false,
        }
    }

    // port: IjsManifest#normalizeIjsTreeArtifactPath
    fn normalize_ijs_tree_artifact_path(path: &str) -> Cow<'_, str> {
        let Some(idx) = path.rfind(Self::IJS_OUT_SUFFIX) else {
            return Cow::Borrowed(path);
        };
        let suffix_start = idx + Self::IJS_OUT_SUFFIX.len() - 1;
        let mut out = String::with_capacity(idx + (path.len() - suffix_start));
        out.push_str(&path[..idx]);
        out.push_str(&path[suffix_start..]);
        Cow::Owned(out)
    }

    // port: IjsManifest#collectAllowedDirectories
    fn collect_allowed_directories(allowed_files: &IndexSet<String>) -> IndexSet<String> {
        let mut allowed_dirs = IndexSet::<String>::default();
        for allowed in allowed_files {
            let mut prefix = allowed.as_str();
            while let Some(slash) = prefix.rfind('/') {
                if slash == 0 {
                    break;
                }
                let dir = &prefix[..slash];
                if !allowed_dirs.insert(dir.to_owned()) {
                    break;
                }
                prefix = dir;
            }
        }
        allowed_dirs
    }

    // port: IjsManifest#isAllowedNormalizedPath
    fn is_allowed_normalized_path(&self, normalized_path: &str) -> bool {
        if self.is_directly_allowed(normalized_path) {
            return true;
        }
        // Cross-package srcs in js_library emit .i.js files under the consuming package directory
        // (e.g. pkg_a/pkg_b/file.js.i.js for //pkg_b:file.js), while summaries record the original
        // root-relative path (pkg_b/file.js). Similarly, tree-artifact directory srcs without
        // per-file .i.js outputs emit a concatenated <dir>.i.js while summaries record
        // <dir>/<file>.js inside it.
        if let Some(last_slash) = normalized_path.rfind('/') {
            let mut start = 0;
            while let Some(rel) = normalized_path[start..].find('/') {
                let slash = start + rel;
                if slash >= last_slash {
                    break;
                }
                if self.is_directly_allowed(&normalized_path[slash + 1..]) {
                    return true;
                }
                start = slash + 1;
            }
        }
        // Preserve truncated filenames and files inside truncated tree-artifact directories.
        normalized_path.starts_with(Self::TRUNCATED_FILENAME_PREFIX)
            || normalized_path.contains(Self::SLASH_TRUNCATED_FILENAME_PREFIX)
    }

    // port: IjsManifest#isDirectlyAllowed
    fn is_directly_allowed(&self, path: &str) -> bool {
        self.allowed_files.contains(path) || self.allowed_dirs.contains(path)
    }
}
