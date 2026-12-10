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
//   src/com/google/javascript/jscomp/parsing/parser/Token.java.

use super::{
    JsString,
    identifier_token::IdentifierToken,
    keywords::Keywords,
    template_literal_token::TemplateLiteralToken,
    token_type::TokenType,
    util::{SourcePosition, SourceRange},
};

pub(super) const FLAG_PRIVATE_IDENTIFIER: u8 = 1 << 0;
pub(super) const FLAG_UNESCAPED_UNICODE_SEP: u8 = 1 << 1;
pub(super) const FLAG_HAS_NUMERIC_SEPARATOR: u8 = 1 << 2;

// Rust-only (performance divergence): literal tokens (NUMBER, STRING, BIGINT, REGULAR_EXPRESSION)
// store no JsString — their raw text is sliced directly from the SourceFile using `location` in
// IRFactory. Identifier metadata (`flags` + `keyword`) sits next to `type_` on `Token`, keeping
// `Token` 64 bytes (one cache line).
#[derive(Clone, Debug)]
pub enum TokenData {
    Plain,
    Identifier(JsString),
    SourceLiteral,
    // Template diagnostics include a message and position. Only a template token needs them.
    TemplateLiteral(Box<TemplateLiteralToken>),
}

/// A Token in a javascript file.
/// Immutable.
/// A plain old data structure. Should contain data members and simple accessors only.
#[derive(Clone, Debug)]
pub struct Token {
    pub location: SourceRange,
    pub data: TokenData,
    pub type_: TokenType,
    pub(super) flags: u8,
    pub(super) keyword: Option<Keywords>,
}
const _: () = assert!(std::mem::size_of::<Token>() == 64);

impl Token {
    // port: Token#<init>
    #[inline]
    pub fn new(type_: TokenType, location: SourceRange) -> Self {
        Self {
            type_,
            location,
            data: TokenData::Plain,
            flags: 0,
            keyword: None,
        }
    }

    // port: Token#getStart
    #[inline]
    pub fn get_start(&self) -> SourcePosition {
        self.location.start
    }

    // port: Token#toString
    pub fn to_string_utf16(&self) -> JsString {
        match &self.data {
            TokenData::Plain | TokenData::SourceLiteral => self.type_.to_string_utf16(),
            TokenData::Identifier(value) => value.clone(),
            TokenData::TemplateLiteral(value) => value.to_string_utf16(),
        }
    }

    // port: Token#asTemplateLiteral
    pub fn as_template_literal(&self) -> &TemplateLiteralToken {
        match &self.data {
            TokenData::TemplateLiteral(value) => value,
            _ => panic!("ClassCastException: TemplateLiteralToken"),
        }
    }

    #[inline]
    pub(super) fn keyword(&self) -> Option<Keywords> {
        debug_assert!(matches!(self.data, TokenData::Identifier(_)));
        self.keyword
    }

    #[inline]
    pub fn has_unescaped_unicode_line_or_paragraph_separator(&self) -> bool {
        (self.flags & FLAG_UNESCAPED_UNICODE_SEP) != 0
    }

    #[inline]
    pub fn has_numeric_separator(&self) -> bool {
        (self.flags & FLAG_HAS_NUMERIC_SEPARATOR) != 0
    }

    #[inline]
    pub fn value_equals(&self, string: &JsString) -> bool {
        self.get_maybe_private_value() == string
    }
    #[inline]
    pub fn is_keyword(&self) -> bool {
        debug_assert!(matches!(self.data, TokenData::Identifier(_)));
        self.keyword.is_some()
    }
    #[inline]
    pub fn is_private_identifier(&self) -> bool {
        debug_assert!(matches!(self.data, TokenData::Identifier(_)));
        (self.flags & FLAG_PRIVATE_IDENTIFIER) != 0
    }
    #[inline]
    pub fn get_value(&self) -> &JsString {
        assert!(!self.is_private_identifier());
        self.get_maybe_private_value()
    }
    #[inline]
    pub fn get_maybe_private_value(&self) -> &JsString {
        match &self.data {
            TokenData::Identifier(value) => value,
            _ => panic!("ClassCastException: IdentifierToken"),
        }
    }
    #[inline]
    pub(crate) fn into_identifier(self) -> IdentifierToken {
        let private = (self.flags & FLAG_PRIVATE_IDENTIFIER) != 0;
        let keyword = self.keyword;
        match self.data {
            TokenData::Identifier(value) => IdentifierToken::from_parts(value, private, keyword),
            _ => panic!("ClassCastException: IdentifierToken"),
        }
    }
}

impl std::fmt::Display for Token {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Display is Java UTF-8 output; parser messages use to_string_utf16() directly.
        f.write_str(&closure_rhino::java_lang::charset::utf8_encoded_text(
            self.to_string_utf16().as_units(),
        ))
    }
}
