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
// Ported from Closure Compiler (https://github.com/google/closure-compiler), commit 382240f:
//   src/com/google/javascript/jscomp/regex/RegExpTree.java.

//! Port of `com.google.javascript.jscomp.regex.RegExpTree`.
//!
//! An AST for JavaScript regular expressions. The Java sealed interface and its records become
//! the enum [`RegExpTree`] with one variant per record; each variant wraps a struct of the same
//! name. Record equality is the derived `PartialEq`.

use closure_rhino::check_state;
use closure_rhino::fast_hash::IndexSet;
use closure_rhino::java_lang;
use closure_rhino::js_string::JsString;

/// The Java exceptions `parseRegExp` lets escape and that its callers (`CheckRegExp`,
/// `ReportUntranspilableFeatures`) catch as `IllegalArgumentException | IndexOutOfBoundsException`
/// and report with `getMessage()`. Each variant is the exact Java runtime class; the payload is the
/// message (UTF-16, since messages embed parts of the pattern).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RegExpException {
    IllegalArgumentException(Option<JsString>),
    IndexOutOfBoundsException(Option<JsString>),
    StringIndexOutOfBoundsException(JsString),
}

impl RegExpException {
    /// `Throwable.getMessage()`.
    // port: Throwable#getMessage
    pub fn get_message(&self) -> Option<&JsString> {
        match self {
            RegExpException::IllegalArgumentException(m)
            | RegExpException::IndexOutOfBoundsException(m) => m.as_ref(),
            RegExpException::StringIndexOutOfBoundsException(m) => Some(m),
        }
    }

    /// `getClass().getSimpleName()`.
    // port: Class#getSimpleName
    pub fn class_name(&self) -> &'static str {
        match self {
            RegExpException::IllegalArgumentException(_) => "IllegalArgumentException",
            RegExpException::IndexOutOfBoundsException(_) => "IndexOutOfBoundsException",
            RegExpException::StringIndexOutOfBoundsException(_) => {
                "StringIndexOutOfBoundsException"
            }
        }
    }
}

/// `new IllegalArgumentException(prefix + rest)`.
fn illegal_argument(prefix: &str, rest: &JsString) -> RegExpException {
    RegExpException::IllegalArgumentException(Some(JsString::from(prefix).concat(rest)))
}

const fn ch(b: u8) -> u16 {
    b as u16
}

/// Maps a code unit to a byte for matching against ASCII literals: non-ASCII code units map to
/// 0x80, which equals no ASCII literal, so they reach the `default` arm exactly as in Java.
fn ascii(c: u16) -> u8 {
    if c < 0x80 { c as u8 } else { 0x80 }
}

/// A regular expression tree node.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RegExpTree {
    Empty(Empty),
    Anchor(Anchor),
    WordBoundary(WordBoundary),
    BackReference(BackReference),
    NamedBackReference(NamedBackReference),
    Text(Text),
    Repetition(Repetition),
    Alternation(Alternation),
    LookaheadAssertion(LookaheadAssertion),
    LookbehindAssertion(LookbehindAssertion),
    CapturingGroup(CapturingGroup),
    NamedCaptureGroup(NamedCaptureGroup),
    UnicodePropertyEscape(UnicodePropertyEscape),
    Charset(Charset),
    Concatenation(Concatenation),
}

impl RegExpTree {
    /// The children of this node.
    // port: RegExpTree#children
    pub fn children(&self) -> &[RegExpTree] {
        match self {
            RegExpTree::Empty(_)
            | RegExpTree::Anchor(_)
            | RegExpTree::WordBoundary(_)
            | RegExpTree::BackReference(_)
            | RegExpTree::NamedBackReference(_)
            | RegExpTree::Text(_)
            | RegExpTree::UnicodePropertyEscape(_)
            | RegExpTree::Charset(_) => &[],
            RegExpTree::Repetition(t) => t.children(),
            RegExpTree::Alternation(t) => t.children(),
            RegExpTree::LookaheadAssertion(t) => t.children(),
            RegExpTree::LookbehindAssertion(t) => t.children(),
            RegExpTree::CapturingGroup(t) => t.children(),
            RegExpTree::NamedCaptureGroup(t) => t.children(),
            RegExpTree::Concatenation(t) => t.children(),
        }
    }

    /// Parses a regular expression to an AST.
    ///
    /// `pattern`: The `foo` From `/foo/i`. `flags`: The `i` From `/foo/i`.
    // port: RegExpTree#parseRegExp
    pub fn parse_reg_exp(
        pattern: &JsString,
        flags: &JsString,
    ) -> Result<RegExpTree, RegExpException> {
        Parser {
            pattern,
            flags,
            pos: 0,
            num_capturing_groups: 0,
            capturing_group_names: IndexSet::<_>::default(),
            limit: pattern.length(),
            look_for_named_capture_backreferences: false,
        }
        .parse_top_level()
    }
}

/// The local enum `ParentheticalType` inside `parseRegExp`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ParentheticalType {
    CAPTURING,
    NONCAPTURING,
    POSITIVE_LOOKAHEAD,
    NEGATIVE_LOOKAHEAD,
    POSITIVE_LOOKBEHIND,
    NEGATIVE_LOOKBEHIND,
    NAMED_GROUPS,
}

/// A recursive descent parser that closes over pattern and flags above.
struct Parser<'a> {
    pattern: &'a JsString,
    flags: &'a JsString,

    /// The number of characters in pattern consumed.
    pos: usize,

    /// The number of capturing groups seen so far.
    num_capturing_groups: i32,

    /// The names of capturing groups in the regex expression.
    capturing_group_names: IndexSet<JsString>,

    /// The length of pattern.
    limit: usize,

    /// Boolean indicating whether we should look for named capture group backreferences.
    look_for_named_capture_backreferences: bool,
}

impl Parser<'_> {
    /// `pattern.charAt(i)`, including its `StringIndexOutOfBoundsException`.
    // port: String#charAt
    fn char_at(&self, i: usize) -> Result<u16, RegExpException> {
        if i < self.limit {
            Ok(self.pattern.char_at(i))
        } else {
            Err(RegExpException::StringIndexOutOfBoundsException(
                JsString::from(format!("Index {i} out of bounds for length {}", self.limit)),
            ))
        }
    }

    /// `pattern.substring(begin, end)`, including its `StringIndexOutOfBoundsException`.
    // port: String#substring(int, int)
    fn substring(&self, begin: usize, end: usize) -> Result<JsString, RegExpException> {
        if begin <= end && end <= self.limit {
            Ok(self.pattern.substring(begin, end))
        } else {
            Err(RegExpException::StringIndexOutOfBoundsException(
                JsString::from(format!(
                    "Range [{begin}, {end}) out of bounds for length {}",
                    self.limit
                )),
            ))
        }
    }

    // port: String#substring(int)
    fn substring_from(&self, begin: usize) -> Result<JsString, RegExpException> {
        self.substring(begin, self.limit)
    }

    // port: RegExpTree#parseRegExp.Parser#parseTopLevel
    fn parse_top_level(&mut self) -> Result<RegExpTree, RegExpException> {
        // First assume there are no named capture backreferences, because the spec says they
        // should only be recognized if the pattern contains at least one named capture group.
        self.pos = 0;
        self.num_capturing_groups = 0;
        self.look_for_named_capture_backreferences = false;
        let mut out = self.parse()?;

        // If there were named capture groups, we must parse the pattern string again so we can
        // check for any backreferences to them.
        if !self.capturing_group_names.is_empty() {
            self.pos = 0;
            self.num_capturing_groups = 0;
            self.look_for_named_capture_backreferences = true;
            out = self.parse()?;
        }

        if self.pos < self.limit {
            // Unmatched closed paren maybe.
            return Err(RegExpException::IllegalArgumentException(Some(
                self.substring_from(self.pos)?,
            )));
        }
        Ok(out)
    }

    // port: RegExpTree#parseRegExp.Parser#parse
    fn parse(&mut self) -> Result<RegExpTree, RegExpException> {
        // Collects ["foo", "bar", "baz"] for /foo|bar|baz/.
        let mut alternatives: Option<Vec<RegExpTree>> = None;
        // The last item parsed within an alternation.
        let mut preceder: Option<RegExpTree> = None;

        'top_loop: while self.pos < self.limit {
            let c = self.char_at(self.pos)?;
            let mut atom: RegExpTree;
            match ascii(c) {
                b'[' => atom = self.parse_charset()?,
                b'(' => atom = self.parse_parenthetical()?,
                b')' => {
                    break 'top_loop;
                }
                b'\\' => atom = self.parse_escape()?,
                b'^' | b'$' => {
                    atom = RegExpTree::Anchor(Anchor::new(c));
                    self.pos += 1;
                }
                b'.' => {
                    atom = RegExpTree::Charset(Charset::dot());
                    self.pos += 1;
                }
                b'|' => {
                    // An alternative may be empty as in /foo||bar/.
                    // The '|' is consumed below.
                    atom = RegExpTree::Empty(Empty::INSTANCE);
                }
                _ => {
                    // Find a run of concatenated characters to avoid building a tree node per
                    // literal character.
                    let start = self.pos;
                    let mut end = self.pos + 1;
                    'chars_loop: while end < self.limit {
                        match ascii(self.char_at(end)?) {
                            b'[' | b'(' | b')' | b'\\' | b'^' | b'$' | b'|' | b'.' | b'*'
                            | b'+' | b'?' | b'{' => break 'chars_loop,
                            _ => {
                                // Repetition binds more tightly than concatenation.
                                // Only consume up to "foo" in /foob*/ so that the suffix operator
                                // parser below has the right precedence.
                                if end + 1 >= self.limit
                                    || !is_repetition_start(self.char_at(end + 1)?)
                                {
                                    end += 1;
                                } else {
                                    break 'chars_loop;
                                }
                            }
                        }
                    }
                    atom = RegExpTree::Text(Text::new(self.substring(start, end)?));
                    self.pos = end;
                }
            }
            if self.pos < self.limit && is_repetition_start(self.char_at(self.pos)?) {
                atom = self.parse_repetition(atom)?;
            }
            preceder = Some(match preceder.take() {
                None => atom,
                Some(p) => RegExpTree::Concatenation(Concatenation::new2(p, atom)),
            });
            // If this is an alternative in an alternation, then add it to the list of complete
            // alternatives, and reset the parser state for the next alternative.
            if self.pos < self.limit && self.char_at(self.pos)? == ch(b'|') {
                alternatives
                    .get_or_insert_with(Vec::new)
                    .push(preceder.take().unwrap());
                self.pos += 1;
            }
        }
        // An alternative may have no parsed content blank as in /foo|/.
        let preceder = preceder.unwrap_or(RegExpTree::Empty(Empty::INSTANCE));
        if let Some(mut alternatives) = alternatives {
            alternatives.push(preceder);
            Ok(RegExpTree::Alternation(Alternation::new(alternatives)))
        } else {
            Ok(preceder)
        }
    }

    /// Handles capturing groups `(...)`, non-capturing groups `(?:...)`, lookahead assertions
    /// `(?=...)` / `(?!...)`, lookbehind assertions `(?<=...)` / `(?<!...)`, and named groups
    /// `(?<name>)`.
    // port: RegExpTree#parseRegExp.Parser#parseParenthetical
    fn parse_parenthetical(&mut self) -> Result<RegExpTree, RegExpException> {
        check_state!(self.char_at(self.pos)? == ch(b'('));
        let start = self.pos;
        self.pos += 1;
        let r#type: ParentheticalType;
        let mut capture_name: Option<JsString> = None;
        if self.pos < self.limit && self.char_at(self.pos)? == ch(b'?') {
            if self.pos + 1 < self.limit {
                let c = self.char_at(self.pos + 1)?;
                match ascii(c) {
                    b':' => {
                        // (?:...) Non-capturing groups.
                        self.pos += 2;
                        r#type = ParentheticalType::NONCAPTURING;
                    }
                    // (?=...) and (?!...) Lookahead Assertions
                    b'=' => {
                        self.pos += 2;
                        r#type = ParentheticalType::POSITIVE_LOOKAHEAD;
                    }
                    b'!' => {
                        self.pos += 2;
                        r#type = ParentheticalType::NEGATIVE_LOOKAHEAD;
                    }
                    // (?<=...) and (?<!...) Lookbehind Assertions, (?<name>) named groups
                    b'<' => {
                        if self.pos + 2 < self.limit && self.char_at(self.pos + 2)? == ch(b'=') {
                            self.pos += 3;
                            r#type = ParentheticalType::POSITIVE_LOOKBEHIND;
                        } else if self.pos + 2 < self.limit
                            && self.char_at(self.pos + 2)? == ch(b'!')
                        {
                            self.pos += 3;
                            r#type = ParentheticalType::NEGATIVE_LOOKBEHIND;
                        } else {
                            self.pos += 2;
                            let name = self.scan_named_group_name()?;
                            self.capturing_group_names.insert(name.clone());
                            capture_name = Some(name);
                            r#type = ParentheticalType::NAMED_GROUPS;
                        }
                    }
                    _ => {
                        return Err(illegal_argument(
                            "Malformed parenthetical: ",
                            &self.substring_from(start)?,
                        ));
                    }
                }
            } else {
                return Err(illegal_argument(
                    "Malformed parenthetical: ",
                    &self.substring_from(start)?,
                ));
            }
        } else {
            r#type = ParentheticalType::CAPTURING;
        }
        let body = self.parse()?;
        if self.pos < self.limit && self.char_at(self.pos)? == ch(b')') {
            self.pos += 1;
        } else {
            return Err(illegal_argument(
                "Unclosed parenthetical group: ",
                &self.substring_from(start)?,
            ));
        }
        match r#type {
            ParentheticalType::CAPTURING => {
                self.num_capturing_groups += 1;
                Ok(RegExpTree::CapturingGroup(CapturingGroup::new(body)))
            }
            ParentheticalType::NONCAPTURING => Ok(body),
            ParentheticalType::POSITIVE_LOOKAHEAD => Ok(RegExpTree::LookaheadAssertion(
                LookaheadAssertion::new(body, true),
            )),
            ParentheticalType::NEGATIVE_LOOKAHEAD => Ok(RegExpTree::LookaheadAssertion(
                LookaheadAssertion::new(body, false),
            )),
            ParentheticalType::POSITIVE_LOOKBEHIND => Ok(RegExpTree::LookbehindAssertion(
                LookbehindAssertion::new(body, true),
            )),
            ParentheticalType::NEGATIVE_LOOKBEHIND => Ok(RegExpTree::LookbehindAssertion(
                LookbehindAssertion::new(body, false),
            )),
            ParentheticalType::NAMED_GROUPS => {
                if let Some(capture_name) = capture_name {
                    self.num_capturing_groups += 1;
                    Ok(RegExpTree::NamedCaptureGroup(NamedCaptureGroup::new(
                        body,
                        capture_name,
                    )))
                } else {
                    Err(illegal_argument(
                        "Malformed named capture group: ",
                        &self.substring_from(start)?,
                    ))
                }
            }
        }
    }

    /// Scans the pattern for a named group name. Assumes pos points to the character after '<'.
    // port: RegExpTree#parseRegExp.Parser#scanNamedGroupName
    fn scan_named_group_name(&mut self) -> Result<JsString, RegExpException> {
        let start = self.pos;
        let mut end = self.pos;
        if !is_identifier_start(self.char_at(start)?) {
            return Err(illegal_argument(
                "Invalid capture group name: <",
                &self.substring_from(start)?,
            ));
        }
        end += 1;
        while end < self.limit {
            if self.char_at(end)? == ch(b'>') {
                self.pos = end + 1;
                return self.substring(start, end);
            } else if is_identifier_part(self.char_at(end)?) {
                end += 1;
            } else {
                return Err(illegal_argument(
                    "Invalid capture group name: <",
                    &self.substring_from(start)?,
                ));
            }
        }
        Err(illegal_argument(
            "Malformed named capture group: <",
            &self.substring_from(start)?,
        ))
    }

    /// Parses a square bracketed character set. Standalone character groups /\d/ are handled by
    /// parseEscape.
    // port: RegExpTree#parseRegExp.Parser#parseCharset
    fn parse_charset(&mut self) -> Result<RegExpTree, RegExpException> {
        check_state!(self.char_at(self.pos)? == ch(b'['));
        if self.flags.index_of_char(ch(b'v')) >= 0 {
            return self.parse_v_mode_charset();
        }
        let start_pos = self.pos;
        self.pos += 1;

        if self.pos < self.limit && self.char_at(self.pos)? == ch(b'^') {
            self.pos += 1;
        }
        while self.pos < self.limit && self.char_at(self.pos)? != ch(b']') {
            let mut c = self.char_at(self.pos)?;
            let start: i32;
            if c == ch(b'\\') {
                self.pos += 1;
                let possible_group_name = self.char_at(self.pos)?;
                if is_named_char_group(possible_group_name) {
                    self.pos += 1;
                    continue;
                }
                start = self.parse_escape_char()?;
            } else {
                start = c as i32;
                self.pos += 1;
            }
            if self.pos + 1 < self.limit
                && self.char_at(self.pos)? == ch(b'-')
                && self.char_at(self.pos + 1)? != ch(b']')
            {
                self.pos += 1;
                c = self.char_at(self.pos)?;
                let end: i32;
                if c == ch(b'\\') {
                    self.pos += 1;
                    end = self.parse_escape_char()?;
                } else {
                    end = c as i32;
                    self.pos += 1;
                }
                if start > end {
                    return Err(RegExpException::IndexOutOfBoundsException(Some(
                        JsString::from(format!("{start} > {end}")),
                    )));
                }
            }
        }
        self.pos += 1; // Consume ']'
        Ok(RegExpTree::Charset(Charset::new(
            self.substring(start_pos, self.pos.min(self.limit))?,
        )))
    }

    /// Scans a square-bracketed ClassSetExpression in ES2024 v (unicodeSets) mode by tracking
    /// nested [...] bracket depth. Because unescaped '[' and ']' are syntax characters everywhere
    /// inside a valid v-mode character class (including inside \q{...} and \p{...}), balanced
    /// bracket scanning consumes the entire class expression without needing to model set
    /// operators or string disjunctions.
    // port: RegExpTree#parseRegExp.Parser#parseVModeCharset
    fn parse_v_mode_charset(&mut self) -> Result<RegExpTree, RegExpException> {
        let start = self.pos;
        let mut depth = 0;
        while self.pos < self.limit {
            let c = self.char_at(self.pos)?;
            self.pos += 1;
            if c == ch(b'\\') {
                if self.pos >= self.limit {
                    return Err(RegExpException::IllegalArgumentException(Some(
                        JsString::from("Trailing '\\' in character class"),
                    )));
                }
                self.pos += 1;
            } else if c == ch(b'[') {
                depth += 1;
            } else if c == ch(b']') {
                depth -= 1;
                if depth == 0 {
                    return Ok(RegExpTree::Charset(Charset::new(
                        self.substring(start, self.pos)?,
                    )));
                }
            }
        }
        Err(RegExpException::IllegalArgumentException(Some(
            JsString::from("Unclosed character class"),
        )))
    }

    /// Parses an escape to a code point. Some of the characters parsed here have special meanings
    /// in various contexts, so contexts must filter those instead. E.g. '\b' means a different
    /// thing inside a charset than without.
    // port: RegExpTree#parseRegExp.Parser#parseEscapeChar
    fn parse_escape_char(&mut self) -> Result<i32, RegExpException> {
        let mut c = self.char_at(self.pos)?;
        self.pos += 1;
        Ok(match ascii(c) {
            b'b' => 0x08,
            b'f' => 0x0c,
            b'n' => 0x0a,
            b'r' => 0x0d,
            b't' => 0x09,
            b'u' => {
                if (self.flags.index_of_char(ch(b'u')) >= 0
                    || self.flags.index_of_char(ch(b'v')) >= 0)
                    && self.pos < self.limit
                    && self.char_at(self.pos)? == ch(b'{')
                {
                    self.parse_braced_unicode_escape()?
                } else {
                    self.parse_hex(4)?
                }
            }
            b'v' => 0x0b,
            b'x' => self.parse_hex(2)?,
            _ => {
                if ch(b'0') <= c && c <= ch(b'7') {
                    let mut code_unit: u16 = c - ch(b'0');
                    // Allow octal literals in the range \0-\377.
                    // \41 might be a group, but \041 is not a group.
                    let oct_limit = self.limit.min(
                        self.pos
                            + (if c <= ch(b'3') { 2 } else { 1 })
                            + (if c == ch(b'0') { 1 } else { 0 }),
                    );
                    while self.pos < oct_limit {
                        c = self.char_at(self.pos)?;
                        if ch(b'0') <= c && c <= ch(b'7') {
                            code_unit = (((code_unit as i32) << 3) + (c - ch(b'0')) as i32) as u16;
                            self.pos += 1;
                        } else {
                            break;
                        }
                    }
                    code_unit as i32
                } else {
                    c as i32
                }
            }
        })
    }

    /// Parses an escape that appears outside a charset.
    // port: RegExpTree#parseRegExp.Parser#parseEscape
    fn parse_escape(&mut self) -> Result<RegExpTree, RegExpException> {
        check_state!(self.char_at(self.pos)? == ch(b'\\'));
        let start = self.pos;
        self.pos += 1;
        let mut c = self.char_at(self.pos)?;
        if c == ch(b'b') || c == ch(b'B') {
            self.pos += 1;
            Ok(RegExpTree::WordBoundary(WordBoundary::new(c)))
        } else if (c == ch(b'p') || c == ch(b'P'))
            && (self.flags.index_of_char(ch(b'u')) >= 0 || self.flags.index_of_char(ch(b'v')) >= 0)
        {
            // handle ES2018 unicode property tests, e.g.
            // /\p{ASCII_Hex_Digit=true}/ only hex digits
            // /\P{Script=Greek}/  no greek letters
            let negated = c == ch(b'P');
            self.pos += 1;
            if self.pos < self.limit && self.char_at(self.pos)? == ch(b'{') {
                let mut lhs: Vec<u16> = Vec::new();
                loop {
                    self.pos += 1;
                    if self.pos >= self.limit {
                        break;
                    }
                    c = self.char_at(self.pos)?;
                    if !is_property_char(c) {
                        break;
                    }
                    lhs.push(c);
                }
                if self.pos < self.limit && c == ch(b'}') {
                    // Case of shorthand like /\p{ASCII_Hex_Digit}/u
                    self.pos += 1;
                    Ok(RegExpTree::UnicodePropertyEscape(
                        UnicodePropertyEscape::new(None, JsString::from_units(lhs), negated)?,
                    ))
                } else if self.pos < self.limit && c == ch(b'=') {
                    // Case of having '=' like /\p{Script=Greek}/u
                    let mut rhs: Vec<u16> = Vec::new();
                    loop {
                        self.pos += 1;
                        if self.pos >= self.limit {
                            break;
                        }
                        c = self.char_at(self.pos)?;
                        if !is_property_char(c) {
                            break;
                        }
                        rhs.push(c);
                    }
                    if self.pos < self.limit && c == ch(b'}') {
                        self.pos += 1;
                        Ok(RegExpTree::UnicodePropertyEscape(
                            UnicodePropertyEscape::new(
                                Some(JsString::from_units(lhs)),
                                JsString::from_units(rhs),
                                negated,
                            )?,
                        ))
                    } else {
                        Err(illegal_argument(
                            "Malformed Unicode Property Escape: expected '}' after ",
                            &self.substring(start, self.pos)?,
                        ))
                    }
                } else {
                    Err(illegal_argument(
                        "Malformed Unicode Property Escape: expected '=' or '}' after ",
                        &self.substring(start, self.pos)?,
                    ))
                }
            } else {
                Err(illegal_argument(
                    "Malformed Unicode Property Escape: expected '{' after ",
                    &self.substring(start, self.pos)?,
                ))
            }
        } else if ch(b'1') <= c && c <= ch(b'9') {
            self.pos += 1;
            let mut possible_group_index = (c - ch(b'0')) as i32;
            if self.num_capturing_groups >= possible_group_index {
                if self.pos < self.limit {
                    let next = self.char_at(self.pos)?;
                    if ch(b'0') <= next && next <= ch(b'9') {
                        let two_digit_group_index =
                            possible_group_index * 10 + (next - ch(b'0')) as i32;
                        if self.num_capturing_groups >= two_digit_group_index {
                            self.pos += 1;
                            possible_group_index = two_digit_group_index;
                        }
                    }
                }
                Ok(RegExpTree::BackReference(BackReference::new(
                    possible_group_index,
                )?))
            } else {
                // \1 - \7 are octal escapes if there is no such group.
                // \8 and \9 are the literal characters '8' and '9' if there is no such group.
                Ok(RegExpTree::Text(Text::new(JsString::from_units(vec![
                    if possible_group_index <= 7 {
                        possible_group_index as u16
                    } else {
                        c
                    },
                ]))))
            }
        } else if self.look_for_named_capture_backreferences
            && c == ch(b'k')
            && self.pos + 1 < self.limit
            && self.char_at(self.pos + 1)? == ch(b'<')
            // According to the spec
            // https://github.com/tc39/proposal-regexp-named-groups#backwards-compatibility-of-new-syntax
            // we want to treat \k as a normal string if there are no named capturing groups
            // present
            && !self.capturing_group_names.is_empty()
        {
            self.pos += 2;
            let potential_name = self.scan_named_group_name()?;
            if !self.capturing_group_names.contains(&potential_name) {
                return Err(illegal_argument(
                    "Invalid named capture referenced: ",
                    &self.substring_from(start)?,
                ));
            }
            Ok(RegExpTree::NamedBackReference(NamedBackReference::new(
                potential_name,
            )))
        } else {
            if is_named_char_group(c) {
                // Handle \d, etc.
                self.pos += 1;
                return Ok(RegExpTree::Charset(Charset::new(JsString::from_units(
                    vec![ch(b'\\'), c],
                ))));
            }
            let code_point = self.parse_escape_char()?;
            Ok(RegExpTree::Text(Text::new(JsString::from_units(to_chars(
                code_point,
            )?))))
        }
    }

    /// Parses n hex digits to a code-unit.
    // port: RegExpTree#parseRegExp.Parser#parseHex
    fn parse_hex(&mut self, n: usize) -> Result<i32, RegExpException> {
        if self.pos + n > self.limit {
            return Err(illegal_argument(
                "Abbreviated hex escape ",
                &self.substring_from(self.pos)?,
            ));
        }
        if n > 7 {
            // We need to guard the MSB to prevent overflow.
            return Err(illegal_argument(
                "Cannot parse hexadecimal encoding wider than 28 bits: ",
                &self.substring(self.pos, self.pos + n)?,
            ));
        }

        let mut result: i32 = 0;
        let mut n = n as i32;
        loop {
            n -= 1;
            if n < 0 {
                break;
            }
            let c = self.char_at(self.pos)?;
            let digit: i32;
            if ch(b'0') <= c && c <= ch(b'9') {
                digit = (c - ch(b'0')) as i32;
            } else if ch(b'a') <= c && c <= ch(b'f') {
                digit = c as i32 + (10 - b'a' as i32);
            } else if ch(b'A') <= c && c <= ch(b'F') {
                digit = c as i32 + (10 - b'A' as i32);
            } else {
                return Err(RegExpException::IllegalArgumentException(Some(
                    self.substring_from(self.pos)?,
                )));
            }
            self.pos += 1;
            result = (result << 4) | digit;
        }
        Ok(result)
    }

    // port: RegExpTree#parseRegExp.Parser#parseBracedUnicodeEscape
    fn parse_braced_unicode_escape(&mut self) -> Result<i32, RegExpException> {
        let open_brace = self.pos;
        let c = self.char_at(self.pos)?;
        self.pos += 1;
        check_state!(c == ch(b'{'));

        let mut close_brace = self.pos;
        while close_brace < self.limit && self.char_at(close_brace)? != ch(b'}') {
            close_brace += 1;
        }
        if close_brace == self.limit {
            return Err(illegal_argument(
                "Malformed unicode escape: expected '}' after ",
                &self.substring_from(open_brace)?,
            ));
        } else if close_brace == self.pos {
            return Err(RegExpException::IllegalArgumentException(Some(
                JsString::from("Empty unicode escape"),
            )));
        }

        let result = self.parse_hex(close_brace - self.pos)?;
        if result > 0x10FFFF {
            return Err(illegal_argument(
                "Unicode must be at most 0x10FFFF: ",
                &self.substring(open_brace + 1, self.pos)?,
            ));
        }
        self.pos += 1; // Consume the close brace.
        Ok(result)
    }

    /// Parses a repetition. x? is treated as a repetition -- an optional production can be
    /// matched 0 or 1 time.
    // port: RegExpTree#parseRegExp.Parser#parseRepetition
    fn parse_repetition(&mut self, body: RegExpTree) -> Result<RegExpTree, RegExpException> {
        if self.pos == self.limit {
            return Ok(body);
        }
        let min: i32;
        let max: i32;
        match ascii(self.char_at(self.pos)?) {
            b'+' => {
                self.pos += 1;
                min = 1;
                max = i32::MAX;
            }
            b'*' => {
                self.pos += 1;
                min = 0;
                max = i32::MAX;
            }
            b'?' => {
                self.pos += 1;
                min = 0;
                max = 1;
            }
            b'{' => {
                self.pos += 1;
                let start = self.pos;
                let end = index_of_char_from(self.pattern, ch(b'}'), start);
                if end < 0 {
                    self.pos = start - 1;
                    return Ok(body);
                }
                let end = end as usize;
                let counts = self.substring(start, end)?;
                self.pos = end + 1;
                let comma = counts.index_of_char(ch(b','));
                let parsed = (|| -> Result<(i32, i32), java_lang::NumberFormatException> {
                    let min = java_lang::parse_int(
                        if comma >= 0 {
                            &counts.as_units()[..comma as usize]
                        } else {
                            counts.as_units()
                        },
                        10,
                    )?;
                    let max = if comma >= 0 {
                        if comma as usize + 1 != counts.length() {
                            java_lang::parse_int(&counts.as_units()[comma as usize + 1..], 10)?
                        } else {
                            i32::MAX
                        }
                    } else {
                        min
                    };
                    Ok((min, max))
                })();
                match parsed {
                    Ok((parsed_min, parsed_max)) => {
                        min = parsed_min;
                        max = parsed_max;
                    }
                    Err(_) => {
                        min = -1;
                        max = -1;
                    }
                }
                if min < 0 || min > max {
                    // Treat the open curly bracket literally.
                    self.pos = start - 1;
                    return Ok(body);
                }
            }
            _ => {
                return Ok(body);
            }
        }
        let mut greedy = true;
        if self.pos < self.limit && self.char_at(self.pos)? == ch(b'?') {
            greedy = false;
            self.pos += 1;
        }
        Ok(RegExpTree::Repetition(Repetition::new(
            body, min, max, greedy,
        )))
    }
}

// port: RegExpTree#parseRegExp.Parser#isRepetitionStart
fn is_repetition_start(c: u16) -> bool {
    matches!(ascii(c), b'?' | b'*' | b'+' | b'{')
}

/// The character class of `\p{...}` names and values: `_`, `a-z`, `A-Z`, `0-9`.
fn is_property_char(c: u16) -> bool {
    c == ch(b'_')
        || (ch(b'a') <= c && c <= ch(b'z'))
        || (ch(b'A') <= c && c <= ch(b'Z'))
        || (ch(b'0') <= c && c <= ch(b'9'))
}

/// `String.indexOf(int ch, int fromIndex)` for a BMP code unit.
// port: String#indexOf(int, int)
fn index_of_char_from(s: &JsString, c: u16, from: usize) -> i32 {
    let units = s.as_units();
    let mut i = from;
    while i < units.len() {
        if units[i] == c {
            return i as i32;
        }
        i += 1;
    }
    -1
}

/// `Character.toChars(int)`.
// port: Character#toChars(int)
fn to_chars(code_point: i32) -> Result<Vec<u16>, RegExpException> {
    if (0..0x10000).contains(&code_point) {
        Ok(vec![code_point as u16])
    } else if (0x10000..=0x10FFFF).contains(&code_point) {
        let offset = code_point - 0x10000;
        Ok(vec![
            (0xD800 + (offset >> 10)) as u16,
            (0xDC00 + (offset & 0x3FF)) as u16,
        ])
    } else {
        Err(RegExpException::IllegalArgumentException(Some(
            JsString::from(format!("Not a valid Unicode code point: 0x{code_point:X}")),
        )))
    }
}

// port: RegExpTree#isNamedCharGroup
fn is_named_char_group(c: u16) -> bool {
    matches!(ascii(c), b'd' | b'D' | b's' | b'S' | b'w' | b'W')
}

/// `ch`: the character. Returns true if the character is a valid Javascript identifier start
/// character.
// port: RegExpTree#isIdentifierStart
fn is_identifier_start(c: u16) -> bool {
    // TODO(yitingwang) This and the one in Scanner.java should share the same implementation
    // Most code is written in pure ASCII create a fast path here.
    if c <= 127 {
        return (c >= ch(b'A') && c <= ch(b'Z'))
            || (c >= ch(b'a') && c <= ch(b'z'))
            || (c == ch(b'_') || c == ch(b'$'));
    }

    java_lang::is_letter(c)
}

/// `ch`: the character. Returns true if the character is allowed in Javascript identifiers.
// port: RegExpTree#isIdentifierPart
fn is_identifier_part(c: u16) -> bool {
    // TODO(yitingwang) This and the one in Scanner.java should share the same implementation
    // Most code is written in pure ASCII create a fast path here.
    if c <= 127 {
        return (c >= ch(b'A') && c <= ch(b'Z'))
            || (c >= ch(b'a') && c <= ch(b'z'))
            || (c >= ch(b'0') && c <= ch(b'9'))
            || (c == ch(b'_') || c == ch(b'$')); // _ or $
    }
    // TODO: identifier part character classes
    // CombiningMark
    //   Non-Spacing mark (Mn)
    //   Combining spacing mark(Mc)
    // Connector punctuation (Pc)
    // Zero Width Non-Joiner
    // Zero Width Joiner
    is_identifier_start(c) || java_lang::is_digit(c)
}

/// Every record implements the sealed interface, so each converts into a [`RegExpTree`].
macro_rules! record_into_tree {
    ($($record:ident),* $(,)?) => {
        $(
            impl From<$record> for RegExpTree {
                fn from(t: $record) -> RegExpTree {
                    RegExpTree::$record(t)
                }
            }
        )*
    };
}

record_into_tree!(
    Empty,
    Anchor,
    WordBoundary,
    BackReference,
    NamedBackReference,
    Text,
    Repetition,
    Alternation,
    LookaheadAssertion,
    LookbehindAssertion,
    CapturingGroup,
    NamedCaptureGroup,
    UnicodePropertyEscape,
    Charset,
    Concatenation,
);

/// Represents an empty portion of a RegExp such as the middle of "||"
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Empty;

impl Empty {
    // port: RegExpTree.Empty#INSTANCE
    pub const INSTANCE: Empty = Empty;
}

/// Represents an anchor, namely ^ or $.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Anchor {
    pub r#type: u16,
}

impl Anchor {
    // port: RegExpTree.Anchor#Anchor
    pub fn new(r#type: u16) -> Anchor {
        Anchor { r#type }
    }
}

/// Represents \b or \B
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WordBoundary {
    pub r#type: u16,
}

impl WordBoundary {
    // port: RegExpTree.WordBoundary#WordBoundary
    pub fn new(r#type: u16) -> WordBoundary {
        WordBoundary { r#type }
    }
}

/// Represents a reference to a previous group such as \1 or \2
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BackReference {
    pub group_index: i32,
}

impl BackReference {
    // port: RegExpTree.BackReference#BackReference
    pub fn new(group_index: i32) -> Result<BackReference, RegExpException> {
        // checkArgument(groupIndex >= 0 && groupIndex <= 99)
        if !(group_index >= 0 && group_index <= 99) {
            return Err(RegExpException::IllegalArgumentException(None));
        }
        Ok(BackReference { group_index })
    }
}

/// Represents a reference to a previous named group
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NamedBackReference {
    pub group_name: JsString,
}

impl NamedBackReference {
    // port: RegExpTree.NamedBackReference#NamedBackReference
    pub fn new(group_name: impl Into<JsString>) -> NamedBackReference {
        NamedBackReference {
            group_name: group_name.into(),
        }
    }
}

/// Represents a run of non-special characters such as "foobar"
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Text {
    pub text: JsString,
}

impl Text {
    // port: RegExpTree.Text#Text
    pub fn new(text: impl Into<JsString>) -> Text {
        Text { text: text.into() }
    }
}

/// Represents a repeating item such as ...+, ...*, or ...{0,1}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Repetition {
    pub body: Box<RegExpTree>,
    pub min: i32,
    pub max: i32,
    pub greedy: bool,
}

impl Repetition {
    // port: RegExpTree.Repetition#Repetition
    pub fn new(body: impl Into<RegExpTree>, min: i32, max: i32, greedy: bool) -> Repetition {
        Repetition {
            body: Box::new(body.into()),
            min,
            max,
            greedy,
        }
    }

    // port: RegExpTree.Repetition#children
    pub fn children(&self) -> &[RegExpTree] {
        std::slice::from_ref(&*self.body)
    }
}

/// Represents the possibilities ["foo", "bar"] for a RegExp /foo|bar/
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Alternation {
    pub alternatives: Vec<RegExpTree>,
}

impl Alternation {
    // port: RegExpTree.Alternation#Alternation
    pub fn new(alternatives: Vec<RegExpTree>) -> Alternation {
        Alternation { alternatives }
    }

    // port: RegExpTree.Alternation#children
    pub fn children(&self) -> &[RegExpTree] {
        &self.alternatives
    }
}

/// Represents a lookahead assertion such as (?=...) or (?!...)
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LookaheadAssertion {
    pub body: Box<RegExpTree>,
    pub positive: bool,
}

impl LookaheadAssertion {
    // port: RegExpTree.LookaheadAssertion#LookaheadAssertion
    pub fn new(body: impl Into<RegExpTree>, positive: bool) -> LookaheadAssertion {
        LookaheadAssertion {
            body: Box::new(body.into()),
            positive,
        }
    }

    // port: RegExpTree.LookaheadAssertion#children
    pub fn children(&self) -> &[RegExpTree] {
        std::slice::from_ref(&*self.body)
    }
}

/// Represents a lookbehind assertion such as `(?<=...)` or `(?<!...)`
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LookbehindAssertion {
    pub body: Box<RegExpTree>,
    pub positive: bool,
}

impl LookbehindAssertion {
    // port: RegExpTree.LookbehindAssertion#LookbehindAssertion
    pub fn new(body: impl Into<RegExpTree>, positive: bool) -> LookbehindAssertion {
        LookbehindAssertion {
            body: Box::new(body.into()),
            positive,
        }
    }

    // port: RegExpTree.LookbehindAssertion#children
    pub fn children(&self) -> &[RegExpTree] {
        std::slice::from_ref(&*self.body)
    }
}

/// Represents a capturing group such as (asdf)
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CapturingGroup {
    pub body: Box<RegExpTree>,
}

impl CapturingGroup {
    // port: RegExpTree.CapturingGroup#CapturingGroup
    pub fn new(body: impl Into<RegExpTree>) -> CapturingGroup {
        CapturingGroup {
            body: Box::new(body.into()),
        }
    }

    // port: RegExpTree.CapturingGroup#children
    pub fn children(&self) -> &[RegExpTree] {
        std::slice::from_ref(&*self.body)
    }
}

/// Represents a named capture group
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NamedCaptureGroup {
    pub body: Box<RegExpTree>,
    pub name: JsString,
}

impl NamedCaptureGroup {
    // port: RegExpTree.NamedCaptureGroup#NamedCaptureGroup
    pub fn new(body: impl Into<RegExpTree>, name: impl Into<JsString>) -> NamedCaptureGroup {
        NamedCaptureGroup {
            body: Box::new(body.into()),
            name: name.into(),
        }
    }

    // port: RegExpTree.NamedCaptureGroup#children
    pub fn children(&self) -> &[RegExpTree] {
        std::slice::from_ref(&*self.body)
    }
}

/// Represents a Unicode Property Escape such as in /\p{Script=Greek}/u
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnicodePropertyEscape {
    pub property_name: Option<JsString>,
    pub property_value: JsString,
    pub negated: bool,
}

impl UnicodePropertyEscape {
    // port: RegExpTree.UnicodePropertyEscape#UnicodePropertyEscape
    pub fn new(
        property_name: Option<JsString>,
        property_value: JsString,
        negated: bool,
    ) -> Result<UnicodePropertyEscape, RegExpException> {
        // checkState(propertyValue != null): the Rust type cannot be null.
        let name_ok = property_name.is_none() || !property_name.as_ref().unwrap().is_empty();
        if !name_ok {
            return Err(RegExpException::IllegalArgumentException(Some(
                JsString::from(
                    "if '=' is present in a unicode property escape, the name cannot be empty",
                ),
            )));
        }
        if property_value.is_empty() {
            return Err(RegExpException::IllegalArgumentException(Some(
                JsString::from("unicode property escape value cannot be empty"),
            )));
        }
        Ok(UnicodePropertyEscape {
            property_name,
            property_value,
            negated,
        })
    }
}

/// Represents a character set such as [a-zA-Z], [^a-zA-Z], \d, or .
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Charset {
    pub source: JsString,
}

impl Charset {
    // port: RegExpTree.Charset#DOT
    pub fn dot() -> Charset {
        Charset::new(".")
    }

    // port: RegExpTree.Charset#Charset
    pub fn new(source: impl Into<JsString>) -> Charset {
        // checkNotNull(source): the Rust type cannot be null.
        Charset {
            source: source.into(),
        }
    }
}

/// Represents a series of nodes chained one after another such as (?:...)[a-z]*(...)
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Concatenation {
    pub elements: Vec<RegExpTree>,
}

impl Concatenation {
    // port: RegExpTree.Concatenation#Concatenation(RegExpTree, RegExpTree)
    pub fn new2(a: impl Into<RegExpTree>, b: impl Into<RegExpTree>) -> Concatenation {
        Concatenation::new(vec![a.into(), b.into()])
    }

    // port: RegExpTree.Concatenation#Concatenation(ImmutableList)
    pub fn new(elements: Vec<RegExpTree>) -> Concatenation {
        Concatenation { elements }
    }

    // port: RegExpTree.Concatenation#children
    pub fn children(&self) -> &[RegExpTree] {
        &self.elements
    }
}
