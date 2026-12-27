/*
 * Copyright 2004 The Closure Compiler Authors.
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
//   src/com/google/javascript/jscomp/CodeConsumer.java.

#![allow(clippy::if_same_then_else)] // Retain Java token-boundary branches.
use closure_rhino::{
    check_state, java_lang,
    js_string::JsString,
    jscomp_base::js_comp_doubles::JSCompDoubles,
    node::{Ast, NodeId},
};
use num_bigint::BigInt;
use std::sync::OnceLock;

// Rust-only (performance divergence): Java passes the same string literal for punctuation.
// Borrow the UTF-16 token across printer and cost-estimator calls.
#[inline]
pub(crate) fn ascii_token(c: u8) -> &'static JsString {
    static TOKENS: [OnceLock<JsString>; 128] = [const { OnceLock::new() }; 128];
    TOKENS[c as usize].get_or_init(|| JsString::from_slice(&[u16::from(c)]))
}

/// Rust-only (performance divergence): borrow cached static UTF-16 tokens for common multi-char
/// JS keywords and operators when a `CodeConsumer` (such as `InlineCostEstimator`) falls back to
/// `append(&JsString)`.
fn common_ascii_token(s: &str) -> Option<&'static JsString> {
    macro_rules! cached {
        ($lit:literal) => {{
            static TOK: OnceLock<JsString> = OnceLock::new();
            Some(TOK.get_or_init(|| JsString::from($lit)))
        }};
    }
    match s {
        "var " => cached!("var "),
        "let " => cached!("let "),
        "const " => cached!("const "),
        "return" => cached!("return"),
        "function" => cached!("function"),
        "async function" => cached!("async function"),
        "this" => cached!("this"),
        "if" => cached!("if"),
        "else" => cached!("else"),
        "for" => cached!("for"),
        "while" => cached!("while"),
        "do" => cached!("do"),
        "new " => cached!("new "),
        "try" => cached!("try"),
        "catch" => cached!("catch"),
        "finally" => cached!("finally"),
        "throw" => cached!("throw"),
        "typeof" => cached!("typeof"),
        "void" => cached!("void"),
        "delete " => cached!("delete "),
        "case " => cached!("case "),
        "default" => cached!("default"),
        "switch(" => cached!("switch("),
        "break" => cached!("break"),
        "continue" => cached!("continue"),
        "in" => cached!("in"),
        "of" => cached!("of"),
        "instanceof" => cached!("instanceof"),
        "null" => cached!("null"),
        "true" => cached!("true"),
        "false" => cached!("false"),
        "class" => cached!("class"),
        "extends" => cached!("extends"),
        "super" => cached!("super"),
        "static " => cached!("static "),
        "static" => cached!("static"),
        "get " => cached!("get "),
        "set " => cached!("set "),
        "async" => cached!("async"),
        "async " => cached!("async "),
        "await " => cached!("await "),
        "yield" => cached!("yield"),
        "export" => cached!("export"),
        "import" => cached!("import"),
        "from" => cached!("from"),
        "as" => cached!("as"),
        "..." => cached!("..."),
        "debugger" => cached!("debugger"),
        "with(" => cached!("with("),
        "(0," => cached!("(0,"),
        "?." => cached!("?."),
        "new.target" => cached!("new.target"),
        "import(" => cached!("import("),
        "import.meta" => cached!("import.meta"),
        "for await" => cached!("for await"),
        "${" => cached!("${"),
        ", " => cached!(", "),
        "'use strict';" => cached!("'use strict';"),
        "[]" => cached!("[]"),
        "==" => cached!("=="),
        "===" => cached!("==="),
        "!=" => cached!("!="),
        "!==" => cached!("!=="),
        "&&" => cached!("&&"),
        "||" => cached!("||"),
        "??" => cached!("??"),
        "<=" => cached!("<="),
        ">=" => cached!(">="),
        "<<" => cached!("<<"),
        ">>" => cached!(">>"),
        ">>>" => cached!(">>>"),
        "++" => cached!("++"),
        "--" => cached!("--"),
        "+=" => cached!("+="),
        "-=" => cached!("-="),
        "*=" => cached!("*="),
        "/=" => cached!("/="),
        "%=" => cached!("%="),
        "&=" => cached!("&="),
        "|=" => cached!("|="),
        "^=" => cached!("^="),
        "<<=" => cached!("<<="),
        ">>=" => cached!(">>="),
        ">>>=" => cached!(">>>="),
        "**" => cached!("**"),
        "**=" => cached!("**="),
        "&&=" => cached!("&&="),
        "||=" => cached!("||="),
        "??=" => cached!("??="),
        "=>" => cached!("=>"),
        _ => None,
    }
}

#[derive(Default)]
pub struct CodeConsumerState {
    pub statement_needs_ended: bool,
    pub statement_started: bool,
    pub saw_function: bool,
    // State tracking for template literals. Remember that template literal substitutions can contain
    // additional template literals.
    template_lit_depth: i32,
    template_lit_sub_depth: i32,
}

/// Abstracted consumer of the CodeGenerator output.
///
/// @see CodeGenerator
/// @see CodePrinter
/// @see InlineCostEstimator
pub trait CodeConsumer {
    fn state(&self) -> &CodeConsumerState;
    fn state_mut(&mut self) -> &mut CodeConsumerState;
    /// Starts the source mapping for the given
    /// node at the current position.
    // port: CodeConsumer#startSourceMapping
    #[inline]
    fn start_source_mapping(&mut self, _ast: &Ast, _node: NodeId) {}
    /// Finishes the source mapping for the given
    /// node at the current position.
    // port: CodeConsumer#endSourceMapping
    #[inline]
    fn end_source_mapping(&mut self, _ast: &Ast, _node: NodeId) {}
    /// Indicates to the CodeConsumer that this Node might carry licensing information, and allows the
    /// code consumer to manage licenses as it sees fit.
    // port: CodeConsumer#trackLicenses
    #[inline]
    fn track_licenses(&mut self, _ast: &Ast, _node: NodeId) {}
    /// Provides a means of interrupting the CodeGenerator. Derived classes should return false to stop
    /// further processing.
    // port: CodeConsumer#continueProcessing
    #[inline]
    fn continue_processing(&self) -> bool {
        true
    }
    /// Retrieve the last character of the last string sent to append.
    // port: CodeConsumer#getLastChar
    fn get_last_char(&self) -> u16;
    /// Appends a (possibly multiline) string to the code, keeping track of the current line length and
    /// count.
    ///
    /// <p>Clients should use this method rather than {@link #append()}. It sanitizes the input to
    /// {@link #append()}.
    // port: CodeConsumer#add
    #[inline]
    fn add(&mut self, newcode: &JsString) {
        self.maybe_end_statement();
        if newcode.is_empty() {
            return;
        }
        let c = newcode.char_at(0);
        let last = self.get_last_char();
        if (is_word_char(c) || c == b'\\' as u16) && is_word_char(last) {
            // need space to separate. This is not pretty printing.
            // For example: "return foo;"
            self.append_char(b' ');
        } else if c == b'/' as u16 && (last == b'/' as u16 || last == b'<' as u16) {
            // Do not allow a forward slash to appear after a DIV or LT.
            // For example,
            // REGEXP DIV REGEXP
            // is valid and should print like
            // / // / /
            self.append_char(b' ');
        } else if (c == b'"' as u16 || c == b'\'' as u16) && is_word_char(last) {
            self.maybe_insert_space();
        }
        // Iterate through the new code and add each contained line, followed by a break. Remember that
        // the string may start and end in the middle of a line. We do this rather primitively because
        // this method is called frequently and most invocations have only one line.
        // TODO(nickreid): There are other possible newline characters recognized by the JS spec. We
        // should also be considering them.
        let mut start_of_line = 0;
        let mut end_of_line = newcode.index_of_char(b'\n' as u16);
        if end_of_line < 0 {
            // Rust-only (performance divergence): the whole token is already borrowed.
            self.append(newcode);
            return;
        }
        while end_of_line >= 0 {
            if end_of_line as usize > start_of_line {
                // Append line only if it is non-empty.
                self.append(&newcode.substring(start_of_line, end_of_line as usize));
            }
            // Breaking is non-optional. Newlines added this way must be preserved (e.g. newlines in
            // template literals).
            self.start_new_line();
            start_of_line = end_of_line as usize + 1; // Jump over the newline char.
            end_of_line = newcode.index_of_from("\n", start_of_line as i32);
        }
        if newcode.length() > start_of_line {
            // Append line only if it is non-empty.
            // Append the last or only line without breaking.
            self.append(&newcode.substring_from(start_of_line));
        }
    }
    /// Appends a string to the code, keeping track of the current line length.
    ///
    /// <p>Clients should not call this method directly, but instead call add {@link #add()}.
    ///
    /// <p>The string must be a complete token; partial strings or partial regexes will run the risk of
    /// being split across lines.
    ///
    /// <p>Implementations of this method need not consider newline characters in {@code str}. Such
    /// characters should either be ignored or cause an {@link Exception}.
    // port: CodeConsumer#append
    fn append(&mut self, str: &JsString);
    /// Rust-only (performance divergence): zero-allocation single ASCII byte append.
    #[inline]
    fn append_char(&mut self, c: u8) {
        self.append(ascii_token(c));
    }
    /// Rust-only (performance divergence): zero-allocation UTF-16 slice equivalent of `append`,
    /// avoiding temporary `JsString` allocations for escaped string literals.
    #[inline]
    fn append_units(&mut self, units: &[u16]) {
        self.append(&JsString::from_slice(units));
    }
    /// Rust-only (performance divergence): zero-allocation UTF-16 slice equivalent of `add`.
    #[inline]
    fn add_units(&mut self, units: &[u16]) {
        self.maybe_end_statement();
        if units.is_empty() {
            return;
        }
        let c = units[0];
        let last = self.get_last_char();
        if (is_word_char(c) || c == b'\\' as u16) && is_word_char(last) {
            self.append_char(b' ');
        } else if c == b'/' as u16 && (last == b'/' as u16 || last == b'<' as u16) {
            self.append_char(b' ');
        } else if (c == b'"' as u16 || c == b'\'' as u16) && is_word_char(last) {
            self.maybe_insert_space();
        }
        if !units.contains(&(b'\n' as u16)) {
            self.append_units(units);
            return;
        }
        let mut start = 0;
        for (i, &u) in units.iter().enumerate() {
            if u == b'\n' as u16 {
                if i > start {
                    self.append_units(&units[start..i]);
                }
                self.start_new_line();
                start = i + 1;
            }
        }
        if start < units.len() {
            self.append_units(&units[start..]);
        }
    }
    /// Rust-only (performance divergence): zero-allocation ASCII equivalent of `append`, avoiding
    /// temporary `JsString` heap allocations for keywords, operators, and formatted numbers.
    #[inline]
    fn append_ascii(&mut self, s: &str) {
        match s.as_bytes() {
            [] => {}
            [c] if c.is_ascii() => self.append_char(*c),
            _ => {
                if let Some(tok) = common_ascii_token(s) {
                    self.append(tok);
                } else {
                    self.append(&s.into());
                }
            }
        }
    }
    /// Rust-only (performance divergence): zero-allocation ASCII equivalent of `add`.
    #[inline]
    fn add_ascii(&mut self, newcode: &str) {
        self.maybe_end_statement();
        let bytes = newcode.as_bytes();
        if bytes.is_empty() {
            return;
        }
        debug_assert!(newcode.is_ascii());
        let c = u16::from(bytes[0]);
        let last = self.get_last_char();
        if (is_word_char(c) || c == b'\\' as u16) && is_word_char(last) {
            self.append_char(b' ');
        } else if c == b'/' as u16 && (last == b'/' as u16 || last == b'<' as u16) {
            self.append_char(b' ');
        } else if (c == b'"' as u16 || c == b'\'' as u16) && is_word_char(last) {
            self.maybe_insert_space();
        }
        if !bytes.contains(&b'\n') {
            self.append_ascii(newcode);
            return;
        }
        let mut start = 0;
        for (i, &b) in bytes.iter().enumerate() {
            if b == b'\n' {
                if i > start {
                    self.append_ascii(&newcode[start..i]);
                }
                self.start_new_line();
                start = i + 1;
            }
        }
        if start < bytes.len() {
            self.append_ascii(&newcode[start..]);
        }
    }
    /// Rust-only (performance divergence): `add_ascii` for a string guaranteed by the caller to
    /// contain no `'\n'`, letting LLVM constant-fold boundary checks on compile-time literals and
    /// dispatch 1-byte punctuation straight to `append_char`.
    #[inline(always)]
    fn add_ascii_no_newline(&mut self, newcode: &str) {
        self.maybe_end_statement();
        let bytes = newcode.as_bytes();
        if bytes.is_empty() {
            return;
        }
        debug_assert!(newcode.is_ascii() && !bytes.contains(&b'\n'));
        let b0 = bytes[0];
        let last = self.get_last_char();
        if (WORD_CHAR_ASCII[b0 as usize] || b0 == b'\\') && is_word_char(last) {
            self.append_char(b' ');
        } else if b0 == b'/' && (last == b'/' as u16 || last == b'<' as u16) {
            self.append_char(b' ');
        } else if (b0 == b'"' || b0 == b'\'') && is_word_char(last) {
            self.maybe_insert_space();
        }
        if bytes.len() == 1 {
            self.append_char(b0);
        } else {
            self.append_ascii(newcode);
        }
    }
    /// Rust-only (performance divergence): emits an already-safe quoted `JsString` (guaranteed to
    /// contain no `'\n'` or escapes) directly into the consumer without copying through a scratch
    /// buffer.
    #[inline]
    fn add_quoted_no_newline(&mut self, quote: u8, s: &JsString) {
        self.maybe_end_statement();
        if is_word_char(self.get_last_char()) {
            self.maybe_insert_space();
        }
        self.append_char(quote);
        if !s.is_empty() {
            self.append(s);
        }
        self.append_char(quote);
    }
    /// Rust-only (performance divergence): ASCII equivalent of `add_constant`. Consumers that do
    /// not override `add_constant` (such as `CodePrinter`) can override this to route straight to
    /// `add_ascii`; consumers that override `add_constant` (such as `InlineCostEstimator`) still
    /// dispatch through `add_constant`.
    #[inline]
    fn add_constant_ascii(&mut self, newcode: &str) {
        match newcode.as_bytes() {
            [c] if c.is_ascii() => self.add_constant(ascii_token(*c)),
            _ => {
                if let Some(tok) = common_ascii_token(newcode) {
                    self.add_constant(tok);
                } else {
                    self.add_constant(&newcode.into());
                }
            }
        }
    }
    /// Rust-only (performance divergence): `add` for a `JsString` guaranteed by the caller to
    /// contain no `'\n'`, skipping the newline scan.
    #[inline]
    fn add_no_newline(&mut self, newcode: &JsString) {
        self.maybe_end_statement();
        if newcode.is_empty() {
            return;
        }
        let c = newcode.char_at(0);
        let last = self.get_last_char();
        if (is_word_char(c) || c == b'\\' as u16) && is_word_char(last) {
            self.append_char(b' ');
        } else if c == b'/' as u16 && (last == b'/' as u16 || last == b'<' as u16) {
            self.append_char(b' ');
        } else if (c == b'"' as u16 || c == b'\'' as u16) && is_word_char(last) {
            self.maybe_insert_space();
        }
        self.append(newcode);
    }
    /// Rust-only (performance divergence): `add_units` for a slice guaranteed by the caller to
    /// contain no `'\n'` (e.g. escaped JS string literals), skipping the newline scan.
    #[inline]
    fn add_units_no_newline(&mut self, units: &[u16]) {
        self.maybe_end_statement();
        if units.is_empty() {
            return;
        }
        let c = units[0];
        let last = self.get_last_char();
        if (is_word_char(c) || c == b'\\' as u16) && is_word_char(last) {
            self.append_char(b' ');
        } else if c == b'/' as u16 && (last == b'/' as u16 || last == b'<' as u16) {
            self.append_char(b' ');
        } else if (c == b'"' as u16 || c == b'\'' as u16) && is_word_char(last) {
            self.maybe_insert_space();
        }
        self.append_units(units);
    }
    // port: CodeConsumer#addIdentifier
    #[inline]
    fn add_identifier(&mut self, identifier: &JsString) {
        self.add(identifier);
    }
    /// Rust-only (performance divergence): equivalent to `add_identifier` when the caller has
    /// verified `identifier` contains no `'\n'`. Default delegates to `add_identifier` so consumers
    /// overriding `add_identifier` (such as `InlineCostEstimator`) observe the same calls.
    #[inline]
    fn add_identifier_no_newline(&mut self, identifier: &JsString) {
        self.add_identifier(identifier);
    }
    // port: CodeConsumer#appendBlockStart
    #[inline]
    fn append_block_start(&mut self) {
        self.append_char(b'{');
    }
    // port: CodeConsumer#appendBlockEnd
    #[inline]
    fn append_block_end(&mut self) {
        self.append_char(b'}');
    }
    // port: CodeConsumer#startNewLine
    #[inline]
    fn start_new_line(&mut self) {}
    // port: CodeConsumer#maybeLineBreak
    #[inline]
    fn maybe_line_break(&mut self) {
        self.maybe_cut_line();
    }
    // port: CodeConsumer#maybeCutLine
    #[inline]
    fn maybe_cut_line(&mut self) {}
    // port: CodeConsumer#endLine
    #[inline]
    fn end_line(&mut self) {}
    // port: CodeConsumer#notePreferredLineBreak
    #[inline]
    fn note_preferred_line_break(&mut self) {}
    // port: CodeConsumer#beginBlock
    #[inline]
    fn begin_block(&mut self) {
        if self.state().statement_needs_ended {
            self.append_char(b';');
            self.maybe_line_break();
        }
        self.append_block_start();
        self.end_line();
        self.state_mut().statement_needs_ended = false;
    }
    // port: CodeConsumer#endBlock()
    #[inline]
    fn end_block(&mut self) {
        self.end_block_with_end_line(false);
    }
    // port: CodeConsumer#endBlock(boolean)
    #[inline]
    fn end_block_with_end_line(&mut self, should_end_line: bool) {
        self.append_block_end();
        if should_end_line {
            self.end_line();
        }
        self.state_mut().statement_needs_ended = false;
    }
    // port: CodeConsumer#listSeparator
    #[inline]
    fn list_separator(&mut self) {
        self.add_ascii_no_newline(",");
        self.maybe_line_break();
    }
    // port: CodeConsumer#optionalListSeparator
    #[inline]
    fn optional_list_separator(&mut self, _ast: &Ast, _list_node: NodeId) {}
    /// Indicates the end of a statement and a ';' may need to be added. But we don't add it now, in
    /// case we're at the end of a block (in which case we don't have to add the ';'). See
    /// maybeEndStatement()
    // port: CodeConsumer#endStatement(boolean)
    #[inline]
    fn end_statement(&mut self, has_trailing_comment_on_same_line: bool) {
        self.end_statement_with_semicolon(false, has_trailing_comment_on_same_line);
    }
    // port: CodeConsumer#endStatement(boolean,boolean)
    #[inline]
    fn end_statement_with_semicolon(
        &mut self,
        need_semi_colon: bool,
        has_trailing_comment_on_same_line: bool,
    ) {
        if need_semi_colon {
            self.append_char(b';');
            if !has_trailing_comment_on_same_line {
                self.maybe_line_break();
            }
            self.state_mut().statement_needs_ended = false;
        } else if self.state().statement_started {
            self.state_mut().statement_needs_ended = true;
        }
    }
    /// This is to be called when we're in a statement. If the prev statement
    /// needs to be ended, add a ';'.
    // port: CodeConsumer#maybeEndStatement
    #[inline]
    fn maybe_end_statement(&mut self) {
        // Add a ';' if we need to.
        if self.state().statement_needs_ended {
            self.append_char(b';');
            self.maybe_line_break();
            self.end_line();
            self.state_mut().statement_needs_ended = false;
        }
        self.state_mut().statement_started = true;
    }
    // port: CodeConsumer#endFunction
    #[inline]
    fn end_function(&mut self, statement_context: bool) {
        self.state_mut().saw_function = true;
        if statement_context {
            self.end_line();
        }
    }
    // port: CodeConsumer#endClass
    #[inline]
    fn end_class(&mut self, statement_context: bool) {
        if statement_context {
            self.end_line();
        }
    }
    // port: CodeConsumer#beginCaseBody
    #[inline]
    fn begin_case_body(&mut self) {
        self.append_char(b':');
    }
    // port: CodeConsumer#endCaseBody
    #[inline]
    fn end_case_body(&mut self) {}
    // port: CodeConsumer#beginTemplateLit
    #[inline]
    fn begin_template_lit(&mut self) {
        check_state!(self.state().template_lit_depth == self.state().template_lit_sub_depth);
        self.maybe_end_statement();
        self.append_char(b'`');
        self.state_mut().template_lit_depth += 1;
    }
    // port: CodeConsumer#beginTemplateLitSub
    #[inline]
    fn begin_template_lit_sub(&mut self) {
        // This method pair exists because '$' behaves differently inside template literals. We want to
        // append it without sanitizing in the generic way {@link #add()} would.
        check_state!(self.is_in_template_literal());
        self.append_ascii("${");
        self.state_mut().template_lit_sub_depth += 1;
    }
    // port: CodeConsumer#endTemplateLitSub
    #[inline]
    fn end_template_lit_sub(&mut self) {
        // This method pair exists because '$' behaves differently inside template literals. We want to
        // append it without sanitizing in the generic way {@link #add()} would.
        check_state!(self.state().template_lit_sub_depth > 0);
        check_state!(self.state().template_lit_depth == self.state().template_lit_sub_depth);
        self.append_char(b'}');
        self.state_mut().template_lit_sub_depth -= 1;
    }
    // port: CodeConsumer#endTemplateLit
    #[inline]
    fn end_template_lit(&mut self) {
        check_state!(self.state().template_lit_depth > 0);
        check_state!(self.is_in_template_literal());
        self.append_char(b'`');
        self.state_mut().template_lit_depth -= 1;
    }
    // port: CodeConsumer#isInTemplateLiteral
    #[inline]
    fn is_in_template_literal(&self) -> bool {
        // We're inside a template literal but not a substitution within that literal.
        self.state().template_lit_depth == self.state().template_lit_sub_depth + 1
    }
    // port: CodeConsumer#appendOp
    #[inline]
    fn append_op(&mut self, op: &str, _bin_op: bool) {
        if op.is_ascii() {
            let bytes = op.as_bytes();
            if bytes.len() == 1 {
                self.append_char(bytes[0]);
            } else {
                self.append_ascii(op);
            }
        } else {
            self.append(&op.into());
        }
    }
    // port: CodeConsumer#addOp
    #[inline]
    fn add_op(&mut self, op: &str, bin_op: bool) {
        self.maybe_end_statement();
        let first = match op.as_bytes().first() {
            Some(&b) if b < 0x80 => u16::from(b),
            _ => op.encode_utf16().next().unwrap(),
        };
        let prev = self.get_last_char();
        let first_is_letter = if first < 0x80 {
            (first as u8).is_ascii_alphabetic()
        } else {
            java_lang::is_letter(first)
        };
        if (first == b'+' as u16 || first == b'-' as u16) && prev == first {
            // This is not pretty printing. This is to prevent misparsing of
            // things like "x + ++y" or "x++ + ++y"
            self.append_char(b' ');
        } else if first_is_letter && is_word_char(prev) {
            // Make sure there is a space after e.g. instanceof , typeof
            self.append_char(b' ');
        } else if (prev == b'-' as u16 && first == b'>' as u16)
            || (prev == b'<' as u16 && first == b'!' as u16)
        {
            // Make sure that we don't emit "<!--" or "-->"
            self.append_char(b' ');
        }
        // Allow formatting around the operator.
        self.append_op(op, bin_op);
        // Line breaking after an operator is always safe. Line breaking before an
        // operator on the other hand is not. We only line break after a bin op
        // because it looks strange.
        if bin_op {
            self.maybe_cut_line();
        }
    }
    // port: CodeConsumer#addNumber
    #[inline]
    fn add_number(&mut self, x: f64, _ast: &Ast, _n: Option<NodeId>) {
        add_number(self, x);
    }
    // port: CodeConsumer#addBigInt
    fn add_big_int(&mut self, bi: &BigInt) {
        let hex_encoded = format!("0x{}n", bi.to_str_radix(16));
        let decimal_encoded = format!("{bi}n");
        self.add_constant(
            &if hex_encoded.len() < decimal_encoded.len() {
                hex_encoded
            } else {
                decimal_encoded
            }
            .into(),
        );
    }
    // port: CodeConsumer#addConstant
    #[inline]
    fn add_constant(&mut self, newcode: &JsString) {
        self.add(newcode);
    }
    /// If the body of a for loop or the then clause of an if statement has a single statement, should
    /// it be wrapped in a block? Doing so can help when pretty-printing the code, and permits putting
    /// a debugging breakpoint on the statement inside the condition.
    ///
    /// @param n node to process
    /// @return {@boolean true} if such expressions should be wrapped
    // port: CodeConsumer#shouldPreserveExtras
    #[inline]
    fn should_preserve_extras(&self, _ast: &Ast, _n: NodeId) -> bool {
        false
    }
    /// Allows a consumer to insert spaces in locations where it is unnecessary
    /// but may improve the readability of the code. This will be called in such
    /// places as after a statement and before opening parentheses, or after the
    /// end of a if block before the start of an else block.
    // port: CodeConsumer#maybeInsertSpace
    #[inline]
    fn maybe_insert_space(&mut self) {}
    /// @return Whether the a line break can be added after the specified BLOCK.
    // port: CodeConsumer#breakAfterBlockFor
    #[inline]
    fn break_after_block_for(&self, _ast: &Ast, _n: NodeId, statement_context: bool) -> bool {
        statement_context
    }
    /// Called when we're at the end of a file.
    // port: CodeConsumer#endFile
    #[inline]
    fn end_file(&mut self) {}
}
// port: CodeConsumer#addNumber
pub fn add_number<C: CodeConsumer + ?Sized>(cc: &mut C, x: f64) {
    check_state!(
        JSCompDoubles::is_positive(x),
        "%s",
        java_lang::double_to_string(x)
    );
    // Rust-only (performance divergence): O(1) static path for single-digit integers `0..=9`
    // (dominant in compiled JS), else stack-format integer literals into a fixed ASCII buffer
    // to avoid double heap allocation (`String` + `JsString`) on every emitted integer.
    let ix = x as i64;
    if ix as f64 == x && (0..=9).contains(&ix) {
        const DIGITS: [&str; 10] = ["0", "1", "2", "3", "4", "5", "6", "7", "8", "9"];
        cc.add_constant_ascii(DIGITS[ix as usize]);
        return;
    }
    let mut buf = [0u8; 32];
    if let Some(s) = format_integer_into(x, &mut buf) {
        cc.add_constant_ascii(s);
    } else {
        let formatted = format_number(x);
        cc.add_constant_ascii(&formatted);
    }
}

/// Rust-only helper: formats a non-negative `i64`-exact `f64` into `buf` with the exact same
/// output as `format_number(x)`, returning `None` for non-integer or negative values.
fn format_integer_into(x: f64, buf: &mut [u8; 32]) -> Option<&str> {
    if (x as i64) as f64 != x {
        return None;
    }
    let value = x as i64;
    if value < 0 {
        return None;
    }
    let mut mantissa = value;
    let mut exp = 0u32;
    if x >= 100.0 {
        while mantissa % 10 == 0 {
            mantissa /= 10;
            exp += 1;
        }
    }
    if exp > 2 {
        let mut len = write_u64_dec(mantissa as u64, buf);
        buf[len] = b'E';
        len += 1;
        let mut exp_buf = [0u8; 16];
        let exp_len = write_u64_dec(u64::from(exp), &mut exp_buf);
        buf[len..len + exp_len].copy_from_slice(&exp_buf[..exp_len]);
        len += exp_len;
        return std::str::from_utf8(&buf[..len]).ok();
    }
    let dec_len = write_u64_dec(value as u64, buf);
    // Values <=1E12 are shorter in decimal
    if value <= 1_000_000_000_000 {
        return std::str::from_utf8(&buf[..dec_len]).ok();
    }
    let mut hex_buf = [0u8; 16];
    let hex_len = write_u64_hex(value as u64, &mut hex_buf);
    if hex_len + 2 < dec_len {
        buf[0] = b'0';
        buf[1] = b'x';
        buf[2..2 + hex_len].copy_from_slice(&hex_buf[..hex_len]);
        std::str::from_utf8(&buf[..2 + hex_len]).ok()
    } else {
        std::str::from_utf8(&buf[..dec_len]).ok()
    }
}

#[inline]
fn write_u64_dec(mut v: u64, out: &mut [u8]) -> usize {
    if v == 0 {
        out[0] = b'0';
        return 1;
    }
    let mut tmp = [0u8; 20];
    let mut i = 0;
    while v > 0 {
        tmp[i] = b'0' + (v % 10) as u8;
        v /= 10;
        i += 1;
    }
    for j in 0..i {
        out[j] = tmp[i - 1 - j];
    }
    i
}

#[inline]
fn write_u64_hex(mut v: u64, out: &mut [u8]) -> usize {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    if v == 0 {
        out[0] = b'0';
        return 1;
    }
    let mut tmp = [0u8; 16];
    let mut i = 0;
    while v > 0 {
        tmp[i] = HEX[(v & 0xf) as usize];
        v >>= 4;
        i += 1;
    }
    for j in 0..i {
        out[j] = tmp[i - 1 - j];
    }
    i
}

// port: CodeConsumer#formatNumber
pub fn format_number(x: f64) -> String {
    if (x as i64) as f64 != x {
        let value = java_lang::double_to_string(x).replace(".0E", "E");
        return value
            .strip_prefix("0.")
            .map_or_else(|| value.clone(), |tail| format!(".{tail}"));
    }
    let value = x as i64;
    let mut mantissa = value;
    let mut exp = 0;
    if x >= 100.0 {
        while mantissa % 10 == 0 {
            mantissa /= 10;
            exp += 1;
        }
    }
    if exp > 2 {
        return format!("{mantissa}E{exp}");
    }
    let dec_value_string = value.to_string();
    // Values <1E12 are shorter in decimal
    if value <= 1_000_000_000_000 {
        return dec_value_string;
    }
    let hex_value_string = format!("{value:x}");
    if hex_value_string.len() + 2 < dec_value_string.len() {
        format!("0x{hex_value_string}")
    } else {
        dec_value_string
    }
}
/// Rust-only (performance divergence): 128-byte lookup table replacing branch cascades in
/// `is_word_char` on every emitted token boundary.
const WORD_CHAR_ASCII: [bool; 128] = {
    let mut table = [false; 128];
    let mut c = 0usize;
    while c < 128 {
        table[c] = matches!(
            c as u8,
            b'_' | b'$' | b'0'..=b'9' | b'A'..=b'Z' | b'a'..=b'z'
        );
        c += 1;
    }
    table
};

// port: CodeConsumer#isWordChar
#[inline(always)]
pub fn is_word_char(ch: u16) -> bool {
    if ch < 0x80 {
        WORD_CHAR_ASCII[ch as usize]
    } else {
        java_lang::is_letter(ch) || java_lang::is_digit(ch)
    }
}
