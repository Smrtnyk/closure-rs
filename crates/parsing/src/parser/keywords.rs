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
// Ported from Closure Compiler (https://github.com/google/closure-compiler), commit ab8910a:
//   src/com/google/javascript/jscomp/parsing/parser/Keywords.java.

use std::sync::LazyLock;

use super::{JsString, token_type::TokenType};

/// The JavaScript keywords.
#[allow(clippy::upper_case_acronyms)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Keywords {
    // 7.6.1.1 Keywords
    BREAK,
    CASE,
    CATCH,
    CONTINUE,
    DEBUGGER,
    DEFAULT,
    DELETE,
    DO,
    ELSE,
    FINALLY,
    FOR,
    FUNCTION,
    IF,
    IN,
    INSTANCEOF,
    NEW,
    RETURN,
    SWITCH,
    THIS,
    THROW,
    TRY,
    TYPEOF,
    VAR,
    VOID,
    WHILE,
    WITH,
    // 7.6.1.2 Future Reserved Words
    CLASS,
    CONST,
    ENUM,
    EXPORT,
    EXTENDS,
    IMPORT,
    SUPER,
    // Future Reserved Words in a strict context
    IMPLEMENTS,
    INTERFACE,
    LET,
    PACKAGE,
    PRIVATE,
    PROTECTED,
    PUBLIC,
    STATIC,
    YIELD,
    // 7.8 Literals
    NULL,
    TRUE,
    FALSE,
}
// Rust-only (performance divergence): pre-intern every keyword spelling once so turning a
// keyword token into an identifier (e.g. `obj.default`, `obj.return`) copies an interned
// handle with zero heap allocation or reference-count traffic.
static KEYWORD_STRINGS: LazyLock<[JsString; 45]> = LazyLock::new(|| {
    const NAMES: [&str; 45] = [
        "break",
        "case",
        "catch",
        "continue",
        "debugger",
        "default",
        "delete",
        "do",
        "else",
        "finally",
        "for",
        "function",
        "if",
        "in",
        "instanceof",
        "new",
        "return",
        "switch",
        "this",
        "throw",
        "try",
        "typeof",
        "var",
        "void",
        "while",
        "with",
        "class",
        "const",
        "enum",
        "export",
        "extends",
        "import",
        "super",
        "implements",
        "interface",
        "let",
        "package",
        "private",
        "protected",
        "public",
        "static",
        "yield",
        "null",
        "true",
        "false",
    ];
    NAMES.map(|name| {
        closure_rhino::rhino_string_pool::RhinoStringPool::add_or_get(JsString::from(name))
    })
});

impl Keywords {
    fn type_of(self) -> TokenType {
        match self {
            Self::BREAK => TokenType::BREAK,
            Self::CASE => TokenType::CASE,
            Self::CATCH => TokenType::CATCH,
            Self::CONTINUE => TokenType::CONTINUE,
            Self::DEBUGGER => TokenType::DEBUGGER,
            Self::DEFAULT => TokenType::DEFAULT,
            Self::DELETE => TokenType::DELETE,
            Self::DO => TokenType::DO,
            Self::ELSE => TokenType::ELSE,
            Self::FINALLY => TokenType::FINALLY,
            Self::FOR => TokenType::FOR,
            Self::FUNCTION => TokenType::FUNCTION,
            Self::IF => TokenType::IF,
            Self::IN => TokenType::IN,
            Self::INSTANCEOF => TokenType::INSTANCEOF,
            Self::NEW => TokenType::NEW,
            Self::RETURN => TokenType::RETURN,
            Self::SWITCH => TokenType::SWITCH,
            Self::THIS => TokenType::THIS,
            Self::THROW => TokenType::THROW,
            Self::TRY => TokenType::TRY,
            Self::TYPEOF => TokenType::TYPEOF,
            Self::VAR => TokenType::VAR,
            Self::VOID => TokenType::VOID,
            Self::WHILE => TokenType::WHILE,
            Self::WITH => TokenType::WITH,
            Self::CLASS => TokenType::CLASS,
            Self::CONST => TokenType::CONST,
            Self::ENUM => TokenType::ENUM,
            Self::EXPORT => TokenType::EXPORT,
            Self::EXTENDS => TokenType::EXTENDS,
            Self::IMPORT => TokenType::IMPORT,
            Self::SUPER => TokenType::SUPER,
            Self::IMPLEMENTS => TokenType::IMPLEMENTS,
            Self::INTERFACE => TokenType::INTERFACE,
            Self::LET => TokenType::LET,
            Self::PACKAGE => TokenType::PACKAGE,
            Self::PRIVATE => TokenType::PRIVATE,
            Self::PROTECTED => TokenType::PROTECTED,
            Self::PUBLIC => TokenType::PUBLIC,
            Self::STATIC => TokenType::STATIC,
            Self::YIELD => TokenType::YIELD,
            Self::NULL => TokenType::NULL,
            Self::TRUE => TokenType::TRUE,
            Self::FALSE => TokenType::FALSE,
        }
    }
    pub fn value(self) -> JsString {
        KEYWORD_STRINGS[self as usize].clone()
    }
    pub fn type_(self) -> TokenType {
        // Rust-only: the token type without building the value string (performance divergence).
        self.type_of()
    }

    // port: Keywords#toString
    pub fn to_string_utf16(self) -> super::JsString {
        self.value()
    }
    // port: Keywords#isKeyword
    pub fn is_keyword(value: &JsString) -> bool {
        Self::get_by_name(value).is_some()
    }
    // port: Keywords#isKeyword
    pub fn is_keyword_type(token: TokenType) -> bool {
        Self::get_by_type(token).is_some()
    }
    /// Returns true if {@code token} is a "future reserved word" which can
    /// be used as a variable identifier, but only in non-strict mode.
    // port: Keywords#isStrictKeyword
    pub fn is_strict_keyword(token: TokenType) -> bool {
        matches!(
            token,
            TokenType::IMPLEMENTS
                | TokenType::INTERFACE
                | TokenType::LET
                | TokenType::PACKAGE
                | TokenType::PRIVATE
                | TokenType::PROTECTED
                | TokenType::PUBLIC
                | TokenType::STATIC
                | TokenType::YIELD
        )
    }
    // port: Keywords#getTokenType
    pub fn get_token_type(value: &JsString) -> TokenType {
        Self::get_by_name(value).expect("keyword").type_()
    }
    // port: Keywords#get
    pub fn get_by_name(value: &JsString) -> Option<Self> {
        Self::get_by_units(value.as_units())
    }

    #[inline]
    pub(super) fn get_by_units(units: &[u16]) -> Option<Self> {
        // Rust-only (performance divergence): Java looks the name up in a HashMap; dispatch
        // directly on `(len, units[0])` over `&[u16]` so identifiers reject in 1-2 comparisons
        // without copying into a stack buffer.
        #[inline]
        fn eq_tail(units: &[u16], ascii: &[u8]) -> bool {
            units
                .iter()
                .zip(ascii.iter())
                .all(|(&u, &b)| u == u16::from(b))
        }
        let len = units.len();
        if !(2..=10).contains(&len) {
            return None;
        }
        let first = units[0];
        if !(u16::from(b'b')..=u16::from(b'y')).contains(&first) {
            return None;
        }
        let tail = &units[1..];
        match (len, first as u8) {
            (2, b'd') if units[1] == u16::from(b'o') => Some(Self::DO),
            (2, b'i') => match units[1] {
                c if c == u16::from(b'f') => Some(Self::IF),
                c if c == u16::from(b'n') => Some(Self::IN),
                _ => None,
            },
            (3, b'f') if eq_tail(tail, b"or") => Some(Self::FOR),
            (3, b'l') if eq_tail(tail, b"et") => Some(Self::LET),
            (3, b'n') if eq_tail(tail, b"ew") => Some(Self::NEW),
            (3, b't') if eq_tail(tail, b"ry") => Some(Self::TRY),
            (3, b'v') if eq_tail(tail, b"ar") => Some(Self::VAR),
            (4, b'c') if eq_tail(tail, b"ase") => Some(Self::CASE),
            (4, b'e') => {
                if eq_tail(tail, b"lse") {
                    Some(Self::ELSE)
                } else if eq_tail(tail, b"num") {
                    Some(Self::ENUM)
                } else {
                    None
                }
            }
            (4, b'n') if eq_tail(tail, b"ull") => Some(Self::NULL),
            (4, b't') => {
                if eq_tail(tail, b"his") {
                    Some(Self::THIS)
                } else if eq_tail(tail, b"rue") {
                    Some(Self::TRUE)
                } else {
                    None
                }
            }
            (4, b'v') if eq_tail(tail, b"oid") => Some(Self::VOID),
            (4, b'w') if eq_tail(tail, b"ith") => Some(Self::WITH),
            (5, b'b') if eq_tail(tail, b"reak") => Some(Self::BREAK),
            (5, b'c') => {
                if eq_tail(tail, b"atch") {
                    Some(Self::CATCH)
                } else if eq_tail(tail, b"lass") {
                    Some(Self::CLASS)
                } else if eq_tail(tail, b"onst") {
                    Some(Self::CONST)
                } else {
                    None
                }
            }
            (5, b'f') if eq_tail(tail, b"alse") => Some(Self::FALSE),
            (5, b's') if eq_tail(tail, b"uper") => Some(Self::SUPER),
            (5, b't') if eq_tail(tail, b"hrow") => Some(Self::THROW),
            (5, b'w') if eq_tail(tail, b"hile") => Some(Self::WHILE),
            (5, b'y') if eq_tail(tail, b"ield") => Some(Self::YIELD),
            (6, b'd') if eq_tail(tail, b"elete") => Some(Self::DELETE),
            (6, b'e') if eq_tail(tail, b"xport") => Some(Self::EXPORT),
            (6, b'i') if eq_tail(tail, b"mport") => Some(Self::IMPORT),
            (6, b'p') if eq_tail(tail, b"ublic") => Some(Self::PUBLIC),
            (6, b'r') if eq_tail(tail, b"eturn") => Some(Self::RETURN),
            (6, b's') => {
                if eq_tail(tail, b"tatic") {
                    Some(Self::STATIC)
                } else if eq_tail(tail, b"witch") {
                    Some(Self::SWITCH)
                } else {
                    None
                }
            }
            (6, b't') if eq_tail(tail, b"ypeof") => Some(Self::TYPEOF),
            (7, b'd') if eq_tail(tail, b"efault") => Some(Self::DEFAULT),
            (7, b'e') if eq_tail(tail, b"xtends") => Some(Self::EXTENDS),
            (7, b'f') if eq_tail(tail, b"inally") => Some(Self::FINALLY),
            (7, b'p') => {
                if eq_tail(tail, b"ackage") {
                    Some(Self::PACKAGE)
                } else if eq_tail(tail, b"rivate") {
                    Some(Self::PRIVATE)
                } else {
                    None
                }
            }
            (8, b'c') if eq_tail(tail, b"ontinue") => Some(Self::CONTINUE),
            (8, b'd') if eq_tail(tail, b"ebugger") => Some(Self::DEBUGGER),
            (8, b'f') if eq_tail(tail, b"unction") => Some(Self::FUNCTION),
            (9, b'i') if eq_tail(tail, b"nterface") => Some(Self::INTERFACE),
            (9, b'p') if eq_tail(tail, b"rotected") => Some(Self::PROTECTED),
            (10, b'i') => {
                if eq_tail(tail, b"mplements") {
                    Some(Self::IMPLEMENTS)
                } else if eq_tail(tail, b"nstanceof") {
                    Some(Self::INSTANCEOF)
                } else {
                    None
                }
            }
            _ => None,
        }
    }
    // port: Keywords#get
    pub fn get_by_type(token: TokenType) -> Option<Self> {
        match token {
            TokenType::BREAK => Some(Self::BREAK),
            TokenType::CASE => Some(Self::CASE),
            TokenType::CATCH => Some(Self::CATCH),
            TokenType::CONTINUE => Some(Self::CONTINUE),
            TokenType::DEBUGGER => Some(Self::DEBUGGER),
            TokenType::DEFAULT => Some(Self::DEFAULT),
            TokenType::DELETE => Some(Self::DELETE),
            TokenType::DO => Some(Self::DO),
            TokenType::ELSE => Some(Self::ELSE),
            TokenType::FINALLY => Some(Self::FINALLY),
            TokenType::FOR => Some(Self::FOR),
            TokenType::FUNCTION => Some(Self::FUNCTION),
            TokenType::IF => Some(Self::IF),
            TokenType::IN => Some(Self::IN),
            TokenType::INSTANCEOF => Some(Self::INSTANCEOF),
            TokenType::NEW => Some(Self::NEW),
            TokenType::RETURN => Some(Self::RETURN),
            TokenType::SWITCH => Some(Self::SWITCH),
            TokenType::THIS => Some(Self::THIS),
            TokenType::THROW => Some(Self::THROW),
            TokenType::TRY => Some(Self::TRY),
            TokenType::TYPEOF => Some(Self::TYPEOF),
            TokenType::VAR => Some(Self::VAR),
            TokenType::VOID => Some(Self::VOID),
            TokenType::WHILE => Some(Self::WHILE),
            TokenType::WITH => Some(Self::WITH),
            TokenType::CLASS => Some(Self::CLASS),
            TokenType::CONST => Some(Self::CONST),
            TokenType::ENUM => Some(Self::ENUM),
            TokenType::EXPORT => Some(Self::EXPORT),
            TokenType::EXTENDS => Some(Self::EXTENDS),
            TokenType::IMPORT => Some(Self::IMPORT),
            TokenType::SUPER => Some(Self::SUPER),
            TokenType::IMPLEMENTS => Some(Self::IMPLEMENTS),
            TokenType::INTERFACE => Some(Self::INTERFACE),
            TokenType::LET => Some(Self::LET),
            TokenType::PACKAGE => Some(Self::PACKAGE),
            TokenType::PRIVATE => Some(Self::PRIVATE),
            TokenType::PROTECTED => Some(Self::PROTECTED),
            TokenType::PUBLIC => Some(Self::PUBLIC),
            TokenType::STATIC => Some(Self::STATIC),
            TokenType::YIELD => Some(Self::YIELD),
            TokenType::NULL => Some(Self::NULL),
            TokenType::TRUE => Some(Self::TRUE),
            TokenType::FALSE => Some(Self::FALSE),
            _ => None,
        }
    }
}
