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
// Ported from Closure Compiler (https://github.com/google/closure-compiler), commit 256ac6a:
//   src/com/google/javascript/jscomp/deps/JsFileLineParser.java,
//   src/com/google/javascript/jscomp/deps/JsFileRegexParser.java.

use super::{
    dependency_info::{BASE, Require},
    js_file_line_parser::{
        Comments, JsFileLineParser, LineParser, ParseException, SharedErrorManager,
        guava_whitespace,
    },
    module_loader::{EMPTY, MODULE_CONFLICT, ModuleLoader, ModulePath},
    simple_dependency_info::SimpleDependencyInfo,
};
use crate::{check_level::CheckLevel, js_error::JSError};
use closure_rhino::fast_hash::IndexMap;
use closure_rhino::{
    check_state,
    java_lang::{
        charset::utf8_encoded_text,
        regex::{Matcher, Pattern},
    },
    js_string::JsString,
};
use std::{io::Read, sync::LazyLock};

/// Rust-only (performance divergence): controls the zero-allocation UTF-16 slice scanner in
/// `JsFileRegexParser::parse_file` (`CLOSURE_RS_FAST_DEP_SCAN=off|verify`).
#[derive(Clone, Copy, PartialEq, Eq)]
enum FastDepScanMode {
    On,
    Off,
    Verify,
}

static FAST_DEP_SCAN_MODE: LazyLock<FastDepScanMode> =
    LazyLock::new(
        || match std::env::var("CLOSURE_RS_FAST_DEP_SCAN").as_deref() {
            Ok("off") => FastDepScanMode::Off,
            Ok("verify") => FastDepScanMode::Verify,
            _ => FastDepScanMode::On,
        },
    );
// port: JsFileRegexParser#GOOG_PROVIDE_REQUIRE_PATTERN
static GOOG_PROVIDE_REQUIRE_PATTERN: LazyLock<Pattern> = LazyLock::new(|| {
    Pattern::compile(concat!(
        r"(?:^|;)(?:[\p{L}\p{Nl}\p{Nd}$_,:{}\s]+=)?\s*",
        r"goog\.(?<func>provide|module|require|requireType|forwardDeclare|addDependency|declareModuleId)",
        r"\s*\(\s*(?<args>.*?)\s*\)"
    ))
});
// port: JsFileRegexParser#ES6_MODULE_PATTERN
static ES6_MODULE_PATTERN: LazyLock<Pattern> = LazyLock::new(|| {
    Pattern::compile(concat!(
        r"^",
        r"(?:import|export)\b\s*",
        r"(?:[a-zA-Z0-9$_*,{}\s]+\bfrom\s*|)",
        r#"(?:['"]([^'"]+)['"])?"#,
        r"\s*;"
    ))
});
// port: JsFileRegexParser#ES6_EXPORT_PATTERN
static ES6_EXPORT_PATTERN: LazyLock<Pattern> = LazyLock::new(|| Pattern::compile(r"^export\b"));
#[derive(Clone, Copy, PartialEq, Eq)]
enum ModuleType {
    NON_MODULE,
    GOOG_MODULE,
    GOOG_PROVIDE,
    ES6_MODULE,
}
pub struct JsFileRegexParser {
    pub base: JsFileLineParser,
    goog_matcher: Matcher,
    es6_matcher: Matcher,
    goog_matcher_buffer: JsString,
    goog_matcher_buffer_units: Vec<u16>,
    goog_buffer_has_goog_dot: bool,
    goog_concat_scratch: Vec<u16>,
    comment_scratch: Vec<u16>,
    doc_scratch: Vec<u16>,
    provides: Vec<String>,
    requires: Vec<Require>,
    type_requires: Vec<String>,
    file_has_provides_or_requires: bool,
    has_externs_annotation: bool,
    has_no_compile_annotation: bool,
    loader: ModuleLoader,
    file: ModulePath,
    module_type: ModuleType,
    seen_load_module: bool,
    include_goog_base: bool,
}
impl JsFileRegexParser {
    const PROVIDES_GOOG_COMMENT: &'static str = "@provideGoog";
    const EXTERNS_COMMENT: &'static str = "@externs";
    const NOCOMPILE_COMMENT: &'static str = "@nocompile";
    const BUNDLED_GOOG_MODULE_START: &'static str = "goog.loadModule(function(";
    // port: JsFileRegexParser#JsFileRegexParser
    pub fn new(error_manager: SharedErrorManager) -> Self {
        Self {
            base: JsFileLineParser::new(error_manager),
            goog_matcher: GOOG_PROVIDE_REQUIRE_PATTERN.matcher(""),
            es6_matcher: ES6_MODULE_PATTERN.matcher(""),
            goog_matcher_buffer: JsString::from(""),
            goog_matcher_buffer_units: Vec::new(),
            goog_buffer_has_goog_dot: false,
            goog_concat_scratch: Vec::new(),
            comment_scratch: Vec::new(),
            doc_scratch: Vec::new(),
            provides: vec![],
            requires: vec![],
            type_requires: vec![],
            file_has_provides_or_requires: false,
            has_externs_annotation: false,
            has_no_compile_annotation: false,
            loader: EMPTY.clone(),
            file: EMPTY.resolve(""),
            module_type: ModuleType::NON_MODULE,
            seen_load_module: false,
            include_goog_base: false,
        }
    }
    // port: JsFileLineParser#setShortcutMode (inherited)
    pub fn set_shortcut_mode(&mut self, mode: bool) {
        self.base.set_shortcut_mode(mode);
    }
    // port: JsFileRegexParser#setIncludeGoogBase
    pub fn set_include_goog_base(&mut self, include: bool) -> &mut Self {
        check_state!(Self::is_supported());
        self.include_goog_base = include;
        self
    }
    // port: JsFileRegexParser#setModuleLoader
    pub fn set_module_loader(&mut self, loader: ModuleLoader) -> &mut Self {
        self.loader = loader;
        self
    }
    // port: JsFileRegexParser#parseFile
    pub fn parse_file(
        &mut self,
        file_path: &str,
        closure_relative_path: &str,
        file_contents: impl Into<JsString>,
    ) -> SimpleDependencyInfo {
        let contents: JsString = file_contents.into();
        match *FAST_DEP_SCAN_MODE {
            FastDepScanMode::Off => {
                self.parse_reader_with(file_path, closure_relative_path, |parser| {
                    JsFileLineParser::do_parse(parser, file_path, contents);
                })
            }
            FastDepScanMode::On => {
                self.parse_reader_with(file_path, closure_relative_path, |parser| {
                    parser.do_parse_units(file_path, contents.as_units());
                })
            }
            FastDepScanMode::Verify => {
                let fast = self.parse_reader_with(file_path, closure_relative_path, |parser| {
                    parser.do_parse_units(file_path, contents.as_units());
                });
                let fast_ok = self.base.did_parse_succeed();
                let mut shadow =
                    JsFileRegexParser::new(std::sync::Arc::new(std::sync::Mutex::new(
                        crate::black_hole_error_manager::BlackHoleErrorManager::new(),
                    )));
                shadow.set_shortcut_mode(self.base.shortcut_mode);
                shadow.set_include_goog_base(self.include_goog_base);
                shadow.set_module_loader(self.loader.clone());
                let slow = shadow.parse_reader_with(file_path, closure_relative_path, |parser| {
                    JsFileLineParser::do_parse(parser, file_path, contents);
                });
                let slow_ok = shadow.base.did_parse_succeed();
                assert_eq!(
                    fast, slow,
                    "CLOSURE_RS_FAST_DEP_SCAN=verify: DependencyInfo mismatch for {file_path}"
                );
                assert_eq!(
                    fast_ok, slow_ok,
                    "CLOSURE_RS_FAST_DEP_SCAN=verify: parse_succeeded mismatch for {file_path}"
                );
                fast
            }
        }
    }
    // port: JsFileRegexParser#parseReader
    pub fn parse_reader(
        &mut self,
        file_path: &str,
        closure_relative_path: &str,
        file_contents: impl Read,
    ) -> SimpleDependencyInfo {
        self.parse_reader_with(file_path, closure_relative_path, |parser| {
            JsFileLineParser::do_parse_reader(parser, file_path, file_contents);
        })
    }
    // port: JsFileRegexParser#parseReader (shared Reader/StringReader processing)
    fn parse_reader_with(
        &mut self,
        file_path: &str,
        closure_relative_path: &str,
        do_parse: impl FnOnce(&mut Self),
    ) -> SimpleDependencyInfo {
        self.provides.clear();
        self.requires.clear();
        self.type_requires.clear();
        self.file_has_provides_or_requires = false;
        self.has_externs_annotation = false;
        self.has_no_compile_annotation = false;
        self.file = self.loader.resolve(file_path);
        self.module_type = ModuleType::NON_MODULE;
        self.seen_load_module = false;
        self.goog_matcher_buffer = JsString::from("");
        self.goog_matcher_buffer_units.clear();
        self.goog_buffer_has_goog_dot = false;
        // port: JsFileRegexParser#parseReader: Logger FINE is disabled at the default level.
        do_parse(self);
        if self.module_type == ModuleType::ES6_MODULE {
            self.provides.push(self.file.to_module_name());
        }
        let mut load_flags = IndexMap::<_, _>::default();
        match self.module_type {
            ModuleType::GOOG_MODULE => {
                load_flags.insert("module".into(), "goog".into());
            }
            ModuleType::ES6_MODULE => {
                load_flags.insert("module".into(), "es6".into());
            }
            _ => {}
        }
        SimpleDependencyInfo::builder(closure_relative_path, file_path)
            .set_provides(self.provides.clone())
            .set_requires(self.requires.clone())
            .set_type_requires(self.type_requires.clone())
            .set_load_flags(load_flags)
            .set_has_externs_annotation(self.has_externs_annotation)
            .set_has_no_compile_annotation(self.has_no_compile_annotation)
            .build()
    }
    // port: JsFileRegexParser#setModuleType
    fn set_module_type(&mut self, type_: ModuleType) -> bool {
        let provide =
            type_ == ModuleType::GOOG_PROVIDE || self.module_type == ModuleType::GOOG_PROVIDE;
        let es6_module =
            type_ == ModuleType::ES6_MODULE || self.module_type == ModuleType::ES6_MODULE;
        let goog_module =
            type_ == ModuleType::GOOG_MODULE || self.module_type == ModuleType::GOOG_MODULE;
        if goog_module && provide && self.seen_load_module {
            self.module_type = ModuleType::GOOG_PROVIDE;
            return true;
        }
        let provide_goog_module_conflict = goog_module && provide && !self.seen_load_module;
        let provide_es6_module_conflict = es6_module && provide;
        let goog_es6_module_conflict = (goog_module || self.seen_load_module) && es6_module;
        if provide_goog_module_conflict || provide_es6_module_conflict || goog_es6_module_conflict {
            let file = self.file.to_string();
            self.base.error_manager.lock().unwrap().report(
                CheckLevel::WARNING,
                JSError::make_with_source_location(&file, -1, -1, &MODULE_CONFLICT, &[&file]),
            );
            return false;
        }
        self.module_type = type_;
        true
    }
    // port: JsFileRegexParser#applyGoogMatcher
    fn apply_goog_matcher(&mut self, line: &JsString) -> Result<bool, ParseException> {
        // Rust-only (performance divergence): every match of GOOG_PROVIDE_REQUIRE_PATTERN contains
        // the literal "goog.", so reject lines without it before running the Unicode regex.
        if line.index_of("goog.") < 0 {
            return Ok(false);
        }
        let mut line_has_provides_or_requires = false;
        self.goog_matcher.reset(line);
        while self.goog_matcher.find() {
            line_has_provides_or_requires = true;
            if self.include_goog_base && !self.file_has_provides_or_requires {
                self.file_has_provides_or_requires = true;
                self.requires.push(BASE.clone());
            }
            let method_name = self.goog_matcher.group_named("func").unwrap();
            let first_char = method_name.as_bytes()[0];
            let is_declare_module_namespace = first_char == b'd';
            let is_module = !is_declare_module_namespace && first_char == b'm';
            let is_provide = first_char == b'p';
            let mut provides_namespace = is_provide || is_module || is_declare_module_namespace;
            let is_require = first_char == b'r' || first_char == b'f';
            if is_module && !self.seen_load_module {
                provides_namespace = self.set_module_type(ModuleType::GOOG_MODULE);
            }
            if is_provide {
                provides_namespace = self.set_module_type(ModuleType::GOOG_PROVIDE);
            }
            if provides_namespace || is_require {
                let arg = self
                    .base
                    .parse_js_string(self.goog_matcher.group_named_units("args").unwrap())?;
                if is_require {
                    if method_name == "requireType" || method_name == "forwardDeclare" {
                        self.type_requires.push(arg);
                    } else if arg != "goog" {
                        self.requires.push(Require::goog_require_symbol(&arg));
                    }
                } else {
                    self.provides.push(arg);
                }
            }
        }
        Ok(line_has_provides_or_requires)
    }
    // port: JsFileRegexParser#isSupported
    pub fn is_supported() -> bool {
        true
    }

    /// Rust-only (performance divergence): scans `units` line-by-line directly on `&[u16]` slices,
    /// avoiding per-line `JsString` allocations, `java_hash` computations, six separate keyword
    /// scans, and Java regex execution for ES6 `import`/`export` statements.
    fn do_parse_units(&mut self, file_path: &str, units: &[u16]) {
        self.base.reset_for_parse(file_path);
        let mut comments = Comments::default();
        let mut comment_scratch = std::mem::take(&mut self.comment_scratch);
        let mut doc_scratch = std::mem::take(&mut self.doc_scratch);
        let mut pos = 0usize;
        let len = units.len();
        while pos < len {
            let start = pos;
            while pos < len {
                let c = units[pos];
                pos += 1;
                if c == 10 || c == 13 {
                    let end = pos - 1;
                    if c == 13 && pos < len && units[pos] == 10 {
                        pos += 1;
                    }
                    let line = &units[start..end];
                    if !self.process_raw_line_units(
                        file_path,
                        line,
                        &mut comments,
                        &mut comment_scratch,
                        &mut doc_scratch,
                    ) {
                        self.comment_scratch = comment_scratch;
                        self.doc_scratch = doc_scratch;
                        return;
                    }
                    break;
                }
                if pos == len {
                    let line = &units[start..len];
                    let _ = self.process_raw_line_units(
                        file_path,
                        line,
                        &mut comments,
                        &mut comment_scratch,
                        &mut doc_scratch,
                    );
                }
            }
        }
        self.comment_scratch = comment_scratch;
        self.doc_scratch = doc_scratch;
    }

    #[inline]
    fn process_raw_line_units(
        &mut self,
        file_path: &str,
        raw_line: &[u16],
        comments: &mut Comments,
        comment_scratch: &mut Vec<u16>,
        doc_scratch: &mut Vec<u16>,
    ) -> bool {
        self.base.line_num += 1;
        let shortcut = self.base.shortcut_mode;
        let Some(revised_line) =
            comments.strip_units(raw_line, comment_scratch, doc_scratch, |doc| {
                self.parse_js_doc_comment_line_units(doc) || !shortcut
            })
        else {
            return false;
        };
        if revised_line.is_empty() {
            return true;
        }
        match self.parse_line_units(revised_line) {
            Ok(keep_going) => keep_going || !self.base.shortcut_mode,
            Err(e) => {
                self.base.report_parse_exception(file_path, e, raw_line);
                true
            }
        }
    }

    #[inline]
    fn parse_js_doc_comment_line_units(&mut self, line: &[u16]) -> bool {
        let Some(first_at) = line.iter().position(|&c| c == u16::from(b'@')) else {
            return true;
        };
        let tail = &line[first_at..];
        if self.include_goog_base && find_ascii_units(tail, b"@provideGoog").is_some() {
            self.provides.push("goog".into());
            return false;
        } else if find_ascii_units(tail, b"@externs").is_some() {
            self.has_externs_annotation = true;
            return false;
        } else if find_ascii_units(tail, b"@nocompile").is_some() {
            self.has_no_compile_annotation = true;
            return false;
        }
        true
    }

    #[inline]
    fn parse_line_units(&mut self, line: &[u16]) -> Result<bool, ParseException> {
        let mut line_has_provides_or_requires = false;
        if starts_with_ascii(line, b"goog.loadModule(function(") {
            self.seen_load_module = true;
        }
        let (line_has_provides_or_requires_words, line_has_goog_dot) =
            scan_goog_keywords_and_dot(line);
        if !self.goog_matcher_buffer_units.is_empty()
            && (self.goog_buffer_has_goog_dot
                || line_has_goog_dot
                || boundary_forms_goog_dot(&self.goog_matcher_buffer_units, line))
        {
            self.goog_concat_scratch.clear();
            self.goog_concat_scratch
                .extend_from_slice(&self.goog_matcher_buffer_units);
            self.goog_concat_scratch.extend_from_slice(line);
            let combined = JsString::from_slice(&self.goog_concat_scratch);
            line_has_provides_or_requires = self.apply_goog_matcher(&combined)?;
        }
        if !line_has_provides_or_requires
            && line_has_provides_or_requires_words
            && line_has_goog_dot
        {
            let js_line = JsString::from_slice(line);
            line_has_provides_or_requires = self.apply_goog_matcher(&js_line)?;
        }
        if !line_has_provides_or_requires && line_has_provides_or_requires_words {
            self.goog_matcher_buffer_units.clear();
            self.goog_matcher_buffer_units.extend_from_slice(line);
            self.goog_buffer_has_goog_dot = line_has_goog_dot;
        } else {
            self.goog_matcher_buffer_units.clear();
            self.goog_buffer_has_goog_dot = false;
        }
        let first = line[0];
        if (first == u16::from(b'i') && starts_with_ascii(line, b"import"))
            || (first == u16::from(b'e') && starts_with_ascii(line, b"export"))
        {
            if let Some(cap) = match_es6_module_units(line) {
                self.set_module_type(ModuleType::ES6_MODULE);
                line_has_provides_or_requires = true;
                if let Some(arg_units) = cap {
                    let arg = utf8_encoded_text(arg_units);
                    if let Some(symbol) = arg.strip_prefix("goog:") {
                        self.requires.push(Require::goog_require_symbol(symbol));
                    } else {
                        let path = self
                            .file
                            .resolve_js_module(
                                &arg,
                                Some(&self.base.file_path),
                                self.base.line_num,
                                0,
                            )
                            .unwrap_or_else(|| self.file.resolve_module_as_path(&arg));
                        self.requires
                            .push(Require::es6_import(&path.to_module_name(), &arg));
                    }
                }
            }
            if self.module_type != ModuleType::ES6_MODULE
                && first == u16::from(b'e')
                && !line.get(6).copied().is_some_and(is_regex_word)
            {
                self.set_module_type(ModuleType::ES6_MODULE);
            }
        }
        Ok(!self.base.shortcut_mode
            || line_has_provides_or_requires
            || !self.goog_matcher_buffer_units.is_empty()
            || line.iter().copied().all(guava_whitespace)
            || !line.contains(&(b';' as u16))
            || (line_has_goog_dot
                && (find_ascii_units(line, b"goog.setTestOnly").is_some()
                    || find_ascii_units(line, b"goog.module.declareLegacyNamespace").is_some())))
    }
}

#[inline]
fn starts_with_ascii(units: &[u16], prefix: &[u8]) -> bool {
    units.len() >= prefix.len()
        && units[..prefix.len()]
            .iter()
            .zip(prefix)
            .all(|(&u, &b)| u == u16::from(b))
}

#[inline]
fn find_ascii_units(hay: &[u16], needle: &[u8]) -> Option<usize> {
    let (&first, rest) = needle.split_first()?;
    let first_u16 = u16::from(first);
    let last_start = hay.len().checked_sub(needle.len())?;
    let mut i = 0;
    while i <= last_start {
        let off = hay[i..=last_start].iter().position(|&u| u == first_u16)?;
        let at = i + off;
        if hay[at + 1..at + needle.len()]
            .iter()
            .zip(rest)
            .all(|(&u, &b)| u == u16::from(b))
        {
            return Some(at);
        }
        i = at + 1;
    }
    None
}

/// Single-pass scan for the six Closure dependency keywords (`provide`, `require`, `module`,
/// `forwardDeclare`, `addDependency`, `declareModuleId`) and `"goog."`, triggering only on their
/// distinguishing rare characters (`v`, `q`, `u`, `D`, `M`, `.`).
#[inline]
fn scan_goog_keywords_and_dot(line: &[u16]) -> (bool, bool) {
    const TRIGGERS: [u8; 128] = {
        let mut t = [0u8; 128];
        t[b'v' as usize] = 1; // pro[v]ide
        t[b'q' as usize] = 2; // re[q]uire
        t[b'u' as usize] = 3; // mod[u]le
        t[b'D' as usize] = 4; // forward[D]eclare / add[D]ependency
        t[b'M' as usize] = 5; // declare[M]oduleId
        t[b'.' as usize] = 6; // goog[.]
        t
    };
    let len = line.len();
    if len < 5 {
        return (false, false);
    }
    let mut has_word = false;
    let mut has_goog_dot = false;
    for (i, &u) in line.iter().enumerate() {
        if u >= 128 {
            continue;
        }
        let kind = TRIGGERS[u as usize];
        if kind == 0 {
            continue;
        }
        match kind {
            1 if !has_word && i >= 3 && starts_with_ascii(&line[i - 3..], b"provide") => {
                has_word = true;
            }
            2 if !has_word && i >= 2 && starts_with_ascii(&line[i - 2..], b"require") => {
                has_word = true;
            }
            3 if !has_word && i >= 3 && starts_with_ascii(&line[i - 3..], b"module") => {
                has_word = true;
            }
            4 if !has_word
                && ((i >= 7 && starts_with_ascii(&line[i - 7..], b"forwardDeclare"))
                    || (i >= 3 && starts_with_ascii(&line[i - 3..], b"addDependency"))) =>
            {
                has_word = true;
            }
            5 if !has_word && i >= 7 && starts_with_ascii(&line[i - 7..], b"declareModuleId") => {
                has_word = true;
            }
            6 if !has_goog_dot
                && i >= 4
                && line[i - 4] == u16::from(b'g')
                && line[i - 3] == u16::from(b'o')
                && line[i - 2] == u16::from(b'o')
                && line[i - 1] == u16::from(b'g') =>
            {
                has_goog_dot = true;
            }
            _ => {}
        }
        if has_word && has_goog_dot {
            break;
        }
    }
    (has_word, has_goog_dot)
}

#[inline]
fn boundary_forms_goog_dot(prefix: &[u16], suffix: &[u16]) -> bool {
    const NEEDLE: [u16; 5] = [
        b'g' as u16,
        b'o' as u16,
        b'o' as u16,
        b'g' as u16,
        b'.' as u16,
    ];
    for split in 1..=4usize {
        if prefix.len() >= split
            && suffix.len() >= 5 - split
            && prefix[prefix.len() - split..] == NEEDLE[..split]
            && suffix[..5 - split] == NEEDLE[split..]
        {
            return true;
        }
    }
    false
}

#[inline]
fn is_regex_word(c: u16) -> bool {
    matches!(c, 48..=57 | 65..=90 | 97..=122 | 95)
}

#[inline]
fn is_regex_space(c: u16) -> bool {
    matches!(c, 0x20 | 0x09 | 0x0a | 0x0b | 0x0c | 0x0d)
}

#[inline]
fn is_es6_clause_char(c: u16) -> bool {
    c < 128
        && matches!(
            c as u8,
            b'a'..=b'z'
                | b'A'..=b'Z'
                | b'0'..=b'9'
                | b'$'
                | b'_'
                | b'*'
                | b','
                | b'{'
                | b'}'
                | 0x20
                | 0x09
                | 0x0a
                | 0x0b
                | 0x0c
                | 0x0d
        )
}

/// Exact hand-written matcher for `ES6_MODULE_PATTERN`:
/// `^(?:import|export)\b\s*(?:[a-zA-Z0-9$_*,{}\s]+\bfrom\s*|)(?:['"]([^'"]+)['"])?\s*;`
/// Caller guarantees `line` starts with `"import"` or `"export"`.
#[inline]
fn match_es6_module_units(line: &[u16]) -> Option<Option<&[u16]>> {
    if line.get(6).copied().is_some_and(is_regex_word) {
        return None;
    }
    let len = line.len();
    let mut p = 6usize;
    while p < len && is_regex_space(line[p]) {
        p += 1;
    }
    let mut run_end = p;
    while run_end < len && is_es6_clause_char(line[run_end]) {
        run_end += 1;
    }
    if run_end >= p + 5 {
        let mut from_pos = run_end - 4;
        while from_pos > p {
            if line[from_pos] == u16::from(b'f')
                && line[from_pos + 1] == u16::from(b'r')
                && line[from_pos + 2] == u16::from(b'o')
                && line[from_pos + 3] == u16::from(b'm')
                && !is_regex_word(line[from_pos - 1])
            {
                let mut q = from_pos + 4;
                while q < len && is_regex_space(line[q]) {
                    q += 1;
                }
                if let Some(cap) = match_es6_tail_units(line, q) {
                    return Some(cap);
                }
            }
            from_pos -= 1;
        }
    }
    match_es6_tail_units(line, p)
}

#[inline]
fn match_es6_tail_units(line: &[u16], pos: usize) -> Option<Option<&[u16]>> {
    let len = line.len();
    if pos < len && (line[pos] == u16::from(b'\'') || line[pos] == u16::from(b'"')) {
        let mut end = pos + 1;
        while end < len && line[end] != u16::from(b'\'') && line[end] != u16::from(b'"') {
            end += 1;
        }
        if end > pos + 1 && end < len {
            let mut after = end + 1;
            while after < len && is_regex_space(line[after]) {
                after += 1;
            }
            if after < len && line[after] == u16::from(b';') {
                return Some(Some(&line[pos + 1..end]));
            }
        }
    }
    let mut after = pos;
    while after < len && is_regex_space(line[after]) {
        after += 1;
    }
    if after < len && line[after] == u16::from(b';') {
        return Some(None);
    }
    None
}
impl LineParser for JsFileRegexParser {
    // port: JsFileLineParser#JsFileLineParser (base fields)
    fn base(&mut self) -> &mut JsFileLineParser {
        &mut self.base
    }
    // port: JsFileRegexParser#parseJsDocCommentLine
    fn parse_js_doc_comment_line(&mut self, line: &JsString) -> bool {
        if self.include_goog_base && line.index_of(Self::PROVIDES_GOOG_COMMENT) >= 0 {
            self.provides.push("goog".into());
            return false;
        } else if line.index_of(Self::EXTERNS_COMMENT) >= 0 {
            self.has_externs_annotation = true;
            return false;
        } else if line.index_of(Self::NOCOMPILE_COMMENT) >= 0 {
            self.has_no_compile_annotation = true;
            return false;
        }
        true
    }
    // port: JsFileRegexParser#parseLine
    fn parse_line(&mut self, line: &JsString) -> Result<bool, ParseException> {
        let mut line_has_provides_or_requires = false;
        if line.starts_with(Self::BUNDLED_GOOG_MODULE_START) {
            self.seen_load_module = true;
        }
        let line_has_provides_or_requires_words = line.index_of("provide") >= 0
            || line.index_of("require") >= 0
            || line.index_of("forwardDeclare") >= 0
            || line.index_of("module") >= 0
            || line.index_of("addDependency") >= 0
            || line.index_of("declareModuleId") >= 0;
        if !self.goog_matcher_buffer.is_empty() {
            line_has_provides_or_requires =
                self.apply_goog_matcher(&self.goog_matcher_buffer.concat(line))?;
        }
        if !line_has_provides_or_requires && line_has_provides_or_requires_words {
            line_has_provides_or_requires = self.apply_goog_matcher(line)?;
        }
        if !line_has_provides_or_requires && line_has_provides_or_requires_words {
            self.goog_matcher_buffer = line.clone();
        } else {
            self.goog_matcher_buffer = JsString::from("");
        }
        if line.starts_with("import") || line.starts_with("export") {
            self.es6_matcher.reset(line);
            while self.es6_matcher.find() {
                self.set_module_type(ModuleType::ES6_MODULE);
                line_has_provides_or_requires = true;
                if let Some(arg) = self.es6_matcher.group(1) {
                    if let Some(symbol) = arg.strip_prefix("goog:") {
                        self.requires.push(Require::goog_require_symbol(symbol));
                    } else {
                        let path = self
                            .file
                            .resolve_js_module(
                                &arg,
                                Some(&self.base.file_path),
                                self.base.line_num,
                                self.es6_matcher.start() as i32,
                            )
                            .unwrap_or_else(|| self.file.resolve_module_as_path(&arg));
                        self.requires
                            .push(Require::es6_import(&path.to_module_name(), &arg));
                    }
                }
            }
            if self.module_type != ModuleType::ES6_MODULE
                && ES6_EXPORT_PATTERN.matcher(line).looking_at()
            {
                self.set_module_type(ModuleType::ES6_MODULE);
            }
        }
        Ok(!self.base.shortcut_mode
            || line_has_provides_or_requires
            || !self.goog_matcher_buffer.is_empty()
            || line.as_units().iter().copied().all(guava_whitespace)
            || line.index_of_char(b';' as u16) == -1
            || line.index_of("goog.setTestOnly") >= 0
            || line.index_of("goog.module.declareLegacyNamespace") >= 0)
    }
}
#[cfg(test)]
mod tests;
