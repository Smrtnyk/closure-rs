/*
 * Copyright 2017 The Closure Compiler Authors.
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
//   src/com/google/javascript/jscomp/SourceMapInput.java.

use crate::{
    diagnostic_type::DiagnosticType, error_manager::ErrorManager, js_error::JSError,
    source_file::SourceFile,
};
use closure_rhino::{js_string::JsString, static_source_file::StaticSourceFile};
use closure_sourcemap::source_map_consumer_v3::SourceMapConsumerV3;
use std::sync::{Arc, Condvar, Mutex};
pub static SOURCEMAP_RESOLVE_FAILED: DiagnosticType = DiagnosticType::warning(
    "SOURCEMAP_RESOLVE_FAILED",
    "Failed to resolve sourcemap at {0}: {1}",
);
pub static SOURCEMAP_PARSE_FAILED: DiagnosticType = DiagnosticType::warning(
    "SOURCEMAP_PARSE_FAILED",
    "Failed to parse malformed sourcemap in {0}: {1}",
);
enum DecodeError {
    Resolve(String),
    Parse(String),
}
pub struct SourceMapInput {
    source_file: Arc<SourceFile>,
    state: Mutex<State>,
    ready: Condvar,
}
struct State {
    parsed_source_map: Option<Arc<SourceMapConsumerV3>>,
    decode_error: Option<DecodeError>,
    in_progress: bool,
    decoded: bool,
    cached: bool,
    /// Rust-only: the decode succeeded (`decode_error` is taken when it is reported).
    decoded_ok: bool,
}
impl SourceMapInput {
    // port: SourceMapInput#SourceMapInput
    pub fn new(source_file: Arc<SourceFile>) -> Self {
        Self {
            source_file,
            state: Mutex::new(State {
                parsed_source_map: None,
                decode_error: None,
                in_progress: false,
                decoded: false,
                cached: false,
                decoded_ok: false,
            }),
            ready: Condvar::new(),
        }
    }
    fn decode_raw(&self) -> Result<Option<Arc<SourceMapConsumerV3>>, DecodeError> {
        let finalize = |consumer: SourceMapConsumerV3| -> Option<Arc<SourceMapConsumerV3>> {
            let file = consumer.get_file();
            let default_map = file.as_ref().is_some_and(|file| !file.is_empty())
                && consumer.get_original_sources().len() == 1
                && consumer.get_original_sources().contains(&file)
                && consumer
                    .get_original_sources_content_len()
                    .unwrap_or_else(|| panic!("java.lang.NullPointerException"))
                    == 1
                && consumer.get_original_names().is_empty()
                && consumer.get_line_count() == -1;
            if default_map {
                None
            } else {
                Some(Arc::new(consumer))
            }
        };
        // Rust-only (performance divergence): for on-disk UTF-8 `.map` files without in-memory
        // code, stream-parse directly from UTF-8 bytes without expanding the file to UTF-16.
        // Any I/O error, non-UTF-8 byte, lone surrogate, or edge-case JSON falls back cleanly to
        // `load_code_uncached` + `SourceMapConsumerV3::parse` for 100% Java parity.
        if !self.source_file.has_source_in_memory()
            && !self.source_file.is_zip_entry()
            && let Some(path) = self.source_file.file_read()
            && self.source_file.charset() == closure_rhino::java_lang::charset::Charset::UTF_8
            && self.source_file.can_be_read_again()
            && let Ok(bytes) = std::fs::read(path)
            && let Ok(text) =
                std::str::from_utf8(bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(&bytes))
        {
            let mut consumer = SourceMapConsumerV3::new();
            if consumer.parse_utf8_fast(text) {
                return Ok(finalize(consumer));
            }
        }
        // Rust-only (performance divergence): Java keeps the text in the source file
        // (`getCode`); it is read without keeping it (the same text), and dropped once parsed.
        match self.source_file.load_code_uncached() {
            Ok(source_map_contents) => {
                let mut consumer = SourceMapConsumerV3::new();
                match consumer.parse(source_map_contents) {
                    Ok(()) => Ok(finalize(consumer)),
                    Err(e) => Err(DecodeError::Parse(e.get_message().to_string())),
                }
            }
            Err(e) => Err(DecodeError::Resolve(e.to_string())),
        }
    }
    /// Rust-only (performance divergence): decodes this input source map without reporting errors
    /// so a worker thread can parse it while the compiler runs. Any decode error is replayed when
    /// `get_source_map` is first called on the compiler thread.
    pub(crate) fn predecode_into_cache(&self) {
        {
            let mut state = self.state.lock().unwrap();
            if state.decoded || state.in_progress {
                return;
            }
            state.in_progress = true;
        }
        // If the decode panics, the first use of the map decodes it again, and panics there.
        let decoded = crate::parallel_parse::catch_unwind_quietly(|| self.decode_raw());
        let mut state = self.state.lock().unwrap();
        state.in_progress = false;
        let Some(decoded) = decoded else {
            self.ready.notify_all();
            return;
        };
        match decoded {
            Ok(map) => {
                state.parsed_source_map = map;
                state.decode_error = None;
                state.cached = true;
                state.decoded_ok = true;
            }
            Err(err) => {
                state.parsed_source_map = None;
                state.decode_error = Some(err);
            }
        }
        state.decoded = true;
        self.ready.notify_all();
    }
    /// Rust-only (performance divergence): whether decoding this map later, on another thread,
    /// reads the text that Java reads at once, as long as nobody writes its file.
    pub(crate) fn can_be_decoded_later(&self) -> bool {
        self.source_file.can_be_read_again()
    }
    /// Rust-only (performance divergence): whether this map is an on-disk UTF-8 file eligible for
    /// low-memory direct UTF-8 decoding in `decode_raw`.
    pub(crate) fn can_use_fast_utf8_decode(&self) -> bool {
        !self.source_file.has_source_in_memory()
            && !self.source_file.is_zip_entry()
            && self.source_file.file_read().is_some()
            && self.source_file.charset() == closure_rhino::java_lang::charset::Charset::UTF_8
            && self.source_file.can_be_read_again()
    }
    /// Rust-only: about how long the text of the map is: the bytes of its file, or the code units
    /// in memory.
    pub(crate) fn size(&self) -> u64 {
        match self.source_file.file_read() {
            Some(path) => std::fs::metadata(path).map_or(0, |metadata| metadata.len()),
            None => self
                .source_file
                .load_code_uncached()
                .map_or(0, |code| code.length() as u64),
        }
    }
    // port: SourceMapInput#getSourceMap
    pub fn get_source_map(
        &self,
        error_manager: &mut dyn ErrorManager,
    ) -> Option<Arc<SourceMapConsumerV3>> {
        let mut state = self.state.lock().unwrap();
        while state.in_progress {
            state = self.ready.wait(state).unwrap();
        }
        if !state.cached {
            if !state.decoded {
                let decoded = self.decode_raw();
                state.decoded = true;
                match decoded {
                    Ok(map) => {
                        state.parsed_source_map = map;
                        state.decode_error = None;
                        state.decoded_ok = true;
                    }
                    Err(err) => {
                        state.parsed_source_map = None;
                        state.decode_error = Some(err);
                    }
                }
            }
            state.cached = true;
            if let Some(err) = state.decode_error.take() {
                let source_map_path = self.source_file.get_name();
                let error = match err {
                    DecodeError::Parse(message) => JSError::make_without_location(
                        &SOURCEMAP_PARSE_FAILED,
                        &[source_map_path, &message],
                    ),
                    DecodeError::Resolve(message) => JSError::make_without_location(
                        &SOURCEMAP_RESOLVE_FAILED,
                        &[source_map_path, &message],
                    ),
                };
                error_manager.report(error.default_level(), error);
            }
        }
        state.parsed_source_map.clone()
    }
    /// Rust-only (performance divergence): takes the decoded map of `earlier`, an input source map
    /// of the same input that this one replaces, when `earlier` decoded without an error and its
    /// text is the text of this one (typically `--source_map_input` and the file named by the
    /// input's `//# sourceMappingURL` comment, which Java reads and decodes twice). Decoding
    /// depends on the text alone, so this map is then in the state a successful decode leaves
    /// (with nothing to report), sharing the immutable consumer. Waits for a decode of `earlier`
    /// in progress on a worker. With `decode_earlier` (the compiler decodes both maps either way)
    /// it first decodes `earlier` as the worker would, reporting nothing, when no decode of it
    /// has started. Does nothing when this map could not be read: its own decode reports that.
    /// `CLOSURE_RS_SHARED_INPUT_MAPS=off` disables it.
    pub(crate) fn adopt_decoded_from(&self, earlier: &SourceMapInput, decode_earlier: bool) {
        static ENABLED: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
            std::env::var("CLOSURE_RS_SHARED_INPUT_MAPS").as_deref() != Ok("off")
        });
        if !*ENABLED || std::ptr::eq(self, earlier) {
            return;
        }
        // Java reads a map when it decodes it, if it does; what a pipe holds can be read once.
        if !self.source_file.can_be_read_again() || !earlier.source_file.can_be_read_again() {
            return;
        }
        if decode_earlier {
            earlier.predecode_into_cache();
        }
        let map = {
            let mut state = earlier.state.lock().unwrap();
            while state.in_progress {
                state = earlier.ready.wait(state).unwrap();
            }
            if !state.decoded_ok {
                return;
            }
            state.parsed_source_map.clone()
        };
        // The texts are read without keeping them (see `decode_raw`), and compared as bytes when
        // both are files on disk.
        if !self.source_file.has_code_of_by_bytes(&earlier.source_file) {
            let (Ok(text), Ok(earlier_text)) = (
                self.source_file.load_code_uncached(),
                earlier.source_file.load_code_uncached(),
            ) else {
                return;
            };
            if text != earlier_text {
                return;
            }
        }
        let mut state = self.state.lock().unwrap();
        if state.decoded || state.in_progress {
            return;
        }
        state.parsed_source_map = map;
        state.decode_error = None;
        state.decoded = true;
        state.cached = true;
        state.decoded_ok = true;
    }
    /// Rust-only: `getSourceMap()` once it has been parsed (it then reports nothing), else
    /// `None`.
    pub fn get_cached_source_map(&self) -> Option<Option<Arc<SourceMapConsumerV3>>> {
        let state = self.state.lock().unwrap();
        state.cached.then(|| state.parsed_source_map.clone())
    }
    // port: SourceMapInput#getOriginalPath
    pub fn get_original_path(&self) -> &str {
        self.source_file.get_name()
    }
    // port: SourceMapInput#getRawSourceMapContents
    pub fn get_raw_source_map_contents(&self) -> Option<JsString> {
        self.source_file.get_code().ok()
    }
}

// Typed views for java.lang.reflect.Field replay (unit-harness); the instance fields remain private.
pub struct SourceMapInputReplayFields {
    pub source_file: Arc<SourceFile>,
    pub parsed_source_map: Option<Arc<SourceMapConsumerV3>>,
    pub cached: bool,
}
impl SourceMapInput {
    // port: java.lang.reflect.Field#get (native replay access)
    pub fn replay_fields(&self) -> SourceMapInputReplayFields {
        let state = self.state.lock().unwrap();
        SourceMapInputReplayFields {
            source_file: self.source_file.clone(),
            parsed_source_map: state.parsed_source_map.clone(),
            cached: state.cached,
        }
    }
    // port: java.lang.reflect.Field#set (native replay access)
    pub fn from_replay_fields(fields: SourceMapInputReplayFields) -> Self {
        Self {
            source_file: fields.source_file,
            state: Mutex::new(State {
                parsed_source_map: fields.parsed_source_map,
                decode_error: None,
                in_progress: false,
                decoded: fields.cached,
                cached: fields.cached,
                decoded_ok: false,
            }),
            ready: Condvar::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sorting_error_manager::SortingErrorManager;

    const MAP: &str = r#"{"version":3,"file":"a.js","sources":["s.js"],"sourcesContent":["x"],"names":["n"],"mappings":"AAAAA"}"#;

    fn input(name: &str, text: &str) -> SourceMapInput {
        SourceMapInput::new(Arc::new(SourceFile::from_code(name, text)))
    }

    #[test]
    fn adopts_a_successful_decode_of_the_same_text_only() {
        let mut errors = SortingErrorManager::new(Vec::new());
        let earlier = input("a.js.map", MAP);
        let decoded = earlier.get_source_map(&mut errors).unwrap();
        // The same text in another file: shares the consumer, reports nothing.
        let same = input("./a.js.map", MAP);
        same.adopt_decoded_from(&earlier, false);
        let shared = same.get_cached_source_map().unwrap().unwrap();
        assert!(Arc::ptr_eq(&decoded, &shared));
        assert!(Arc::ptr_eq(
            &same.get_source_map(&mut errors).unwrap(),
            &decoded
        ));
        // Another text decodes itself.
        let other = input("a.js.map", &MAP.replace("AAAAA", "AACAA"));
        other.adopt_decoded_from(&earlier, false);
        assert!(other.get_cached_source_map().is_none());
        assert!(other.get_source_map(&mut errors).is_some());
        // A failed decode is not shared: each map reports its own error (the sorting manager
        // drops a repeated error, so the files differ).
        let broken = input("b.js.map", "{");
        assert!(broken.get_source_map(&mut errors).is_none());
        let again = input("c.js.map", "{");
        again.adopt_decoded_from(&broken, true);
        assert!(again.get_cached_source_map().is_none());
        assert!(again.get_source_map(&mut errors).is_none());
        assert_eq!(errors.get_warning_count(), 2);
        assert_eq!(errors.get_error_count(), 0);
    }

    /// Maps on disk are compared by their bytes, or by their texts when the bytes differ (here a
    /// byte order mark, which reading drops); neither text is kept in its source file.
    #[test]
    fn adopts_a_map_on_disk_by_bytes_or_text() {
        let dir = std::env::temp_dir().join(format!("closure-rs-smi-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let on_disk = |name: &str, bytes: &[u8]| {
            let path = dir.join(name);
            std::fs::write(&path, bytes).unwrap();
            SourceMapInput::new(Arc::new(SourceFile::from_file(path.to_str().unwrap())))
        };
        let mut errors = SortingErrorManager::new(Vec::new());
        let earlier = on_disk("a.js.map", MAP.as_bytes());
        earlier.predecode_into_cache();
        let decoded = earlier.get_source_map(&mut errors).unwrap();
        assert!(!earlier.source_file.has_source_in_memory());
        let same = on_disk("same.js.map", MAP.as_bytes());
        assert!(same.source_file.has_code_of_by_bytes(&earlier.source_file));
        same.adopt_decoded_from(&earlier, false);
        assert!(Arc::ptr_eq(
            &same.get_cached_source_map().unwrap().unwrap(),
            &decoded
        ));
        let marked = on_disk("bom.js.map", &[b"\xef\xbb\xbf", MAP.as_bytes()].concat());
        assert!(
            !marked
                .source_file
                .has_code_of_by_bytes(&earlier.source_file)
        );
        marked.adopt_decoded_from(&earlier, false);
        assert!(Arc::ptr_eq(
            &marked.get_cached_source_map().unwrap().unwrap(),
            &decoded
        ));
        let other = on_disk("other.js.map", MAP.replace("AAAAA", "AACAA").as_bytes());
        other.adopt_decoded_from(&earlier, false);
        assert!(other.get_cached_source_map().is_none());
        for input in [&same, &marked, &other] {
            assert!(!input.source_file.has_source_in_memory());
        }
        assert_eq!(errors.get_warning_count() + errors.get_error_count(), 0);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
