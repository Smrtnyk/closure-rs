/*
 * Copyright 2014 The Closure Compiler Authors.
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
//   test/com/google/javascript/jscomp/regex/RegExpTreeTest.java.

//! Port of `com.google.javascript.jscomp.regex.RegExpTreeTest`.

use closure_regex::reg_exp_tree::{
    BackReference, CapturingGroup, Charset, Concatenation, Empty, LookbehindAssertion,
    NamedBackReference, NamedCaptureGroup, RegExpException, RegExpTree, Repetition, Text,
    UnicodePropertyEscape,
};
use closure_rhino::js_string::JsString;

// port: RegExpTreeTest#exceptionFrom
fn exception_from(regex: &str, flags: &str) -> RegExpException {
    match RegExpTree::parse_reg_exp(&JsString::from(regex), &JsString::from(flags)) {
        Ok(parsed) => {
            panic!("Expected exception, but none was thrown. Instead got back: {parsed:?}")
        }
        Err(thrown_exception) => thrown_exception,
    }
}

// port: RegExpTreeTest#assertRegexParsesTo
fn assert_regex_parses_to(regex: &str, flags: &str, expected: impl Into<RegExpTree>) {
    match RegExpTree::parse_reg_exp(&JsString::from(regex), &JsString::from(flags)) {
        Ok(parsed) => assert_eq!(parsed, expected.into(), "regex {regex:?} flags {flags:?}"),
        Err(e) => panic!("regex {regex:?} flags {flags:?} threw {e:?}"),
    }
}

/// `assertRegexThrowsExceptionThat(regex, flags).hasMessageThat().isEqualTo(message)`
// port: RegExpTreeTest#assertRegexThrowsExceptionThat
fn assert_regex_throws_exception_with_message(regex: &str, flags: &str, message: &str) {
    let e = exception_from(regex, flags);
    assert_eq!(
        e.get_message().map(JsString::to_string_lossy).as_deref(),
        Some(message),
        "regex {regex:?} flags {flags:?}"
    );
}

/// `new UnicodePropertyEscape(propertyName, propertyValue, negated)`, which validates.
fn unicode_property_escape(
    property_name: Option<&str>,
    property_value: &str,
    negated: bool,
) -> UnicodePropertyEscape {
    UnicodePropertyEscape::new(
        property_name.map(JsString::from),
        JsString::from(property_value),
        negated,
    )
    .unwrap()
}

// port: RegExpTreeTest#testValidEs2018LookbehindAssertions
#[test]
fn test_valid_es2018_lookbehind_assertions() {
    assert_regex_parses_to(
        "(?<=asdf)",
        "",
        LookbehindAssertion::new(Text::new("asdf"), true),
    );
    assert_regex_parses_to(
        "(?<!asdf)",
        "",
        LookbehindAssertion::new(Text::new("asdf"), false),
    );
    assert_regex_parses_to(
        "(?<=(?<!asdf))",
        "",
        LookbehindAssertion::new(LookbehindAssertion::new(Text::new("asdf"), false), true),
    );
}

// port: RegExpTreeTest#testInvalidEs2018LookbehindAssertions
#[test]
fn test_invalid_es2018_lookbehind_assertions() {
    assert_regex_throws_exception_with_message(
        "(?<asdf)",
        "",
        "Invalid capture group name: <asdf)",
    );
}

// port: RegExpTreeTest#testValidEs2018UnicodePropertyEscapes
#[test]
fn test_valid_es2018_unicode_property_escapes() {
    assert_regex_parses_to(
        "\\p{Script=Greek}",
        "u",
        unicode_property_escape(Some("Script"), "Greek", false),
    );
    assert_regex_parses_to(
        "\\P{Script=Greek}",
        "u",
        unicode_property_escape(Some("Script"), "Greek", true),
    );
    assert_regex_parses_to(
        "\\p{Letter}",
        "u",
        unicode_property_escape(None, "Letter", false),
    );
    assert_regex_parses_to(
        "\\P{Letter}",
        "u",
        unicode_property_escape(None, "Letter", true),
    );
    assert_regex_parses_to(
        "\\p{Script=Greek}",
        "v",
        unicode_property_escape(Some("Script"), "Greek", false),
    );
    assert_regex_parses_to(
        "\\P{Script=Greek}",
        "v",
        unicode_property_escape(Some("Script"), "Greek", true),
    );
    assert_regex_parses_to(
        "\\p{RGI_Emoji}",
        "v",
        unicode_property_escape(None, "RGI_Emoji", false),
    );
    assert_regex_parses_to(
        "\\p{Script=Greek}",
        "gv",
        unicode_property_escape(Some("Script"), "Greek", false),
    );
    assert_regex_parses_to("\\p", "", Text::new("p")); // Without 'u' or 'v' flag, '\p' is just 'p'
    assert_regex_parses_to("\\P", "", Text::new("P"));
}

// port: RegExpTreeTest#testInvalidEs2018UnicodePropertyEscapes
#[test]
fn test_invalid_es2018_unicode_property_escapes() {
    assert_regex_throws_exception_with_message(
        "\\p{",
        "u",
        "Malformed Unicode Property Escape: expected '=' or '}' after \\p{",
    );

    assert_regex_throws_exception_with_message(
        "\\P{",
        "u",
        "Malformed Unicode Property Escape: expected '=' or '}' after \\P{",
    );

    assert_regex_throws_exception_with_message(
        "\\p{=Greek}",
        "u",
        "if '=' is present in a unicode property escape, the name cannot be empty",
    );

    assert_regex_throws_exception_with_message(
        "\\P{=Greek}",
        "u",
        "if '=' is present in a unicode property escape, the name cannot be empty",
    );

    assert_regex_throws_exception_with_message(
        "\\p{}",
        "u",
        "unicode property escape value cannot be empty",
    );

    assert_regex_throws_exception_with_message(
        "\\P{}",
        "u",
        "unicode property escape value cannot be empty",
    );
}

// port: RegExpTreeTest#testValidEs2018RegexNamedCaptureGroups
#[test]
fn test_valid_es2018_regex_named_capture_groups() {
    assert_regex_parses_to(
        "(?<name>)",
        "",
        NamedCaptureGroup::new(Empty::INSTANCE, "name"),
    );
    assert_regex_parses_to(
        "(?<h$h1h_>)",
        "u",
        NamedCaptureGroup::new(Empty::INSTANCE, "h$h1h_"),
    );
    assert_regex_parses_to(
        "(?<$var_name>blah)",
        "",
        NamedCaptureGroup::new(Text::new("blah"), "$var_name"),
    );
    assert_regex_parses_to(
        "(?<_var_name>>>>)",
        "",
        NamedCaptureGroup::new(Text::new(">>>"), "_var_name"),
    );
}

// port: RegExpTreeTest#testInvalidEs2018RegexNamedCaptureGroups
#[test]
fn test_invalid_es2018_regex_named_capture_groups() {
    assert_regex_throws_exception_with_message(
        "(?<name)",
        "",
        "Invalid capture group name: <name)",
    );
    assert_regex_throws_exception_with_message("(?<1b>)", "", "Invalid capture group name: <1b>)");
    assert_regex_throws_exception_with_message("(?<>)", "", "Invalid capture group name: <>)");
    assert_regex_throws_exception_with_message(
        "(?<.name>)",
        "",
        "Invalid capture group name: <.name>)",
    );
}

// port: RegExpTreeTest#testNumCapturingGroups
#[test]
fn test_num_capturing_groups() {
    let nested = CapturingGroup::new(Concatenation::new2(
        Text::new("h"),
        CapturingGroup::new(Text::new("i")),
    ));
    assert_regex_parses_to(
        "(h(i))\\2",
        "",
        Concatenation::new2(nested.clone(), BackReference::new(2).unwrap()),
    );
    // TODO(b/116048051): reference to non-existent capture group should be an error.
    assert_regex_parses_to(
        "(h(i))\\3",
        "",
        Concatenation::new2(nested, Text::new("\u{3}")),
    );

    assert_regex_parses_to(
        "(?<foo>.*(?<bar>))",
        "",
        NamedCaptureGroup::new(
            Concatenation::new2(
                Repetition::new(Charset::dot(), 0, i32::MAX, true),
                NamedCaptureGroup::new(Empty::INSTANCE, "bar"),
            ),
            "foo",
        ),
    );
}

// port: RegExpTreeTest#testValidEs2018CaptureNameBackreferencing
#[test]
fn test_valid_es2018_capture_name_backreferencing() {
    assert_regex_parses_to(
        "(?<name>)\\k<name>",
        "",
        Concatenation::new2(
            NamedCaptureGroup::new(Empty::INSTANCE, "name"),
            NamedBackReference::new("name"),
        ),
    );
    assert_regex_parses_to(
        "(?<foo>(?<bar>))\\k<foo>\\k<bar>",
        "",
        Concatenation::new2(
            Concatenation::new2(
                NamedCaptureGroup::new(NamedCaptureGroup::new(Empty::INSTANCE, "bar"), "foo"),
                NamedBackReference::new("foo"),
            ),
            NamedBackReference::new("bar"),
        ),
    );
    assert_regex_parses_to(
        "(?<foo>(?<bar>)\\k<bar>)\\k<foo>",
        "",
        Concatenation::new2(
            NamedCaptureGroup::new(
                Concatenation::new2(
                    NamedCaptureGroup::new(Empty::INSTANCE, "bar"),
                    NamedBackReference::new("bar"),
                ),
                "foo",
            ),
            NamedBackReference::new("foo"),
        ),
    );

    // The below examples where the backreference comes before the definition of named groups is
    // allowed syntactically, although it is not able to reference the original group
    // semantically
    assert_regex_parses_to(
        "\\k<foo>(?<foo>)",
        "",
        Concatenation::new2(
            NamedBackReference::new("foo"),
            NamedCaptureGroup::new(Empty::INSTANCE, "foo"),
        ),
    );
    assert_regex_parses_to(
        "\\k<foo>(?<foo>\\k<bar>(?<bar>))",
        "",
        Concatenation::new2(
            NamedBackReference::new("foo"),
            NamedCaptureGroup::new(
                Concatenation::new2(
                    NamedBackReference::new("bar"),
                    NamedCaptureGroup::new(Empty::INSTANCE, "bar"),
                ),
                "foo",
            ),
        ),
    );

    // Backreferencing the name in the group it is defined is also allowed
    assert_regex_parses_to(
        "(?<foo>\\k<foo>)",
        "",
        NamedCaptureGroup::new(NamedBackReference::new("foo"), "foo"),
    );
}

// port: RegExpTreeTest#testInvalidEs2018CaptureNameBackreferencing
#[test]
fn test_invalid_es2018_capture_name_backreferencing() {
    assert_regex_throws_exception_with_message(
        "(?<foo>)\\k<bar>",
        "",
        "Invalid named capture referenced: \\k<bar>",
    );
    assert_regex_throws_exception_with_message(
        "(?<foo>)\\k<foo",
        "",
        "Malformed named capture group: <foo",
    );
    assert_regex_throws_exception_with_message(
        "\\k<1b>(?<foo>)",
        "",
        "Invalid capture group name: <1b>(?<foo>)",
    );

    // Even though enclosed in (?<>), 'foo' not a capture name definition
    assert_regex_throws_exception_with_message(
        "[(?<foo>)](?<bar>)\\k<foo>",
        "",
        "Invalid named capture referenced: \\k<foo>",
    );
}

// port: RegExpTreeTest#testBackreferencingTreatedAsStringIfNoGroup
#[test]
fn test_backreferencing_treated_as_string_if_no_group() {
    // Backreferencing without named group definitions is just treated as normal string
    assert_regex_parses_to(
        "\\k<foo>",
        "",
        Concatenation::new2(Text::new("k"), Text::new("<foo>")),
    );
    assert_regex_parses_to(
        "\\k<.",
        "",
        Concatenation::new2(
            Concatenation::new2(Text::new("k"), Text::new("<")),
            Charset::dot(),
        ),
    );

    // Even though enclosed in (?<>), 'foo' not a capture name definition
    assert_regex_parses_to(
        "[(?<foo>)]\\k<foo>",
        "",
        Concatenation::new2(
            Concatenation::new2(Charset::new("[(?<foo>)]"), Text::new("k")),
            Text::new("<foo>"),
        ),
    );
}

// port: RegExpTreeTest#testCharsets
#[test]
fn test_charsets() {
    assert_regex_parses_to("[a-z]", "", Charset::new("[a-z]"));
    assert_regex_parses_to("\\d", "", Charset::new("\\d"));
    assert_regex_throws_exception_with_message("[z-a]", "", "122 > 97");
}

// port: RegExpTreeTest#testValidUnicodeEscape
#[test]
fn test_valid_unicode_escape() {
    assert_regex_parses_to("\\u0061", "", Text::new("a"));
    assert_regex_parses_to("\\u10b1", "u", Text::new("\u{10b1}"));
    assert_regex_parses_to("\\u{61}", "u", Text::new("a"));
    assert_regex_parses_to("\\u{10b1}", "u", Text::new("\u{10b1}"));
    assert_regex_parses_to("\\u{1bc}", "u", Text::new("\u{01bc}"));
    // "𐂣" in the Java source: the UTF-16 pair of U+100A3.
    assert_regex_parses_to("\\u{100A3}", "u", Text::new("\u{100A3}"));
    assert_regex_parses_to("\\u{61}", "v", Text::new("a"));
    assert_regex_parses_to("\\u{61}", "iv", Text::new("a"));
    assert_regex_parses_to("\\u{100A3}", "v", Text::new("\u{100A3}"));
}

// port: RegExpTreeTest#testValidEs2024RegexVModeCharacterClasses
#[test]
fn test_valid_es2024_regex_v_mode_character_classes() {
    // Set subtraction (--), intersection (&&), union, and nested character classes
    for (regex, flags) in [
        ("[a--b]", "v"),
        ("[a--b]", "iv"),
        ("[\\w--[a-g]]", "gv"),
        ("[[a-z]--[aeiou]]", "v"),
        ("[[a-z]--[aeiou]]", "iv"),
        ("[\\p{Decimal_Number}--[0-9]]", "v"),
        ("[\\p{Script=Greek}&&\\p{Letter}]", "v"),
        ("[[a-z]&&[^aeiou]]", "v"),
        ("[[[a-z]--[aeiou]]&&[a-m]]", "v"),
        // Empty and negated empty character classes
        ("[]", "v"),
        ("[^]", "v"),
        ("[^^]", "v"),
        // Isolated escape-before-bracket boundaries
        ("[\\\\]", "v"),
    ] {
        assert_regex_parses_to(regex, flags, Charset::new(regex));
    }
    assert_regex_parses_to(
        "[\\\\]a",
        "v",
        Concatenation::new2(Charset::new("[\\\\]"), Text::new("a")),
    );
    for regex in [
        "[\\[]",
        "[\\]]",
        // Supplementary code point ranges and escaped brackets/punctuators
        "[\\u{10000}-\\u{10005}]",
        // "[\uD83D\uDE00-\uD83D\uDE4F]" in the Java source: the UTF-16 pairs of U+1F600, U+1F64F.
        "[\u{1F600}-\u{1F64F}]",
        "[\\(\\)\\[\\]\\{\\}\\/\\-\\\\\\|]",
        "[a\\&\\&b]",
        // Multi-character string disjunctions (\q{...}) and repetitions
        "[\\q{abc|def}]",
        "[\\q{}]",
        "[\\q{a\\[b\\]c\\\\}]",
    ] {
        assert_regex_parses_to(regex, "v", Charset::new(regex));
    }
    assert_regex_parses_to(
        "[[\\q{ab|cd}]--[\\q{cd}]]+",
        "v",
        Repetition::new(Charset::new("[[\\q{ab|cd}]--[\\q{cd}]]"), 1, i32::MAX, true),
    );
    assert_regex_parses_to(
        "(?<word>[\\w--[0-9]]+)\\k<word>",
        "v",
        Concatenation::new2(
            NamedCaptureGroup::new(
                Repetition::new(Charset::new("[\\w--[0-9]]"), 1, i32::MAX, true),
                "word",
            ),
            NamedBackReference::new("word"),
        ),
    );
}

// port: RegExpTreeTest#testInvalidEs2024RegexVModeCharacterClasses
#[test]
fn test_invalid_es2024_regex_v_mode_character_classes() {
    // Unclosed character classes (including nested brackets and escaped closing brackets)
    for (regex, flags) in [
        ("[abc", "v"),
        ("[[a-z]", "v"),
        ("[[a-z]", "gv"),
        ("[[a-z]--[aeiou]", "v"),
        ("[a\\]", "v"),
    ] {
        assert_regex_throws_exception_with_message(regex, flags, "Unclosed character class");
    }

    // Trailing backslash inside a character class
    assert_regex_throws_exception_with_message("[abc\\", "v", "Trailing '\\' in character class");

    // Top-level structural errors outside character classes are still caught
    assert_regex_throws_exception_with_message(
        "([a--b]",
        "v",
        "Unclosed parenthetical group: ([a--b]",
    );
    assert_regex_throws_exception_with_message(
        "(?<foo>[a--b])\\k<bar>",
        "v",
        "Invalid named capture referenced: \\k<bar>",
    );
    assert_regex_throws_exception_with_message(
        "\\p{",
        "v",
        "Malformed Unicode Property Escape: expected '=' or '}' after \\p{",
    );
    assert_regex_throws_exception_with_message(
        "\\p{",
        "iv",
        "Malformed Unicode Property Escape: expected '=' or '}' after \\p{",
    );
}

// port: RegExpTreeTest#testInvalidUnicodeEscape
#[test]
fn test_invalid_unicode_escape() {
    for flags in ["u", "v", "iv"] {
        assert_regex_throws_exception_with_message(
            "\\u{a012",
            flags,
            "Malformed unicode escape: expected '}' after {a012",
        );
        assert_regex_throws_exception_with_message("\\u{}", flags, "Empty unicode escape");
        assert_regex_throws_exception_with_message("\\u{10za}", flags, "za}");
        assert_regex_throws_exception_with_message(
            "\\u{FFFFFF}",
            flags,
            "Unicode must be at most 0x10FFFF: FFFFFF",
        );
        assert_regex_throws_exception_with_message(
            "\\u{FF00FFFF}",
            flags,
            "Cannot parse hexadecimal encoding wider than 28 bits: FF00FFFF",
        );
    }
}
