/*
 *
 * ***** BEGIN LICENSE BLOCK *****
 * Version: MPL 1.1/GPL 2.0
 *
 * The contents of this file are subject to the Mozilla Public License Version
 * 1.1 (the "License"); you may not use this file except in compliance with
 * the License. You may obtain a copy of the License at
 * http://www.mozilla.org/MPL/
 *
 * Software distributed under the License is distributed on an "AS IS" basis,
 * WITHOUT WARRANTY OF ANY KIND, either express or implied. See the License
 * for the specific language governing rights and limitations under the
 * License.
 *
 * The Original Code is Rhino code, released
 * May 6, 1999.
 *
 * The Initial Developer of the Original Code is
 * Netscape Communications Corporation.
 * Portions created by the Initial Developer are Copyright (C) 1997-1999
 * the Initial Developer. All Rights Reserved.
 *
 * Contributor(s):
 *   Norris Boyd
 *   Roger Lawrence
 *   Mike McCabe
 *
 * Alternatively, the contents of this file may be used under the terms of
 * the GNU General Public License Version 2 or later (the "GPL"), in which
 * case the provisions of the GPL are applicable instead of those above. If
 * you wish to allow use of your version of this file only under the terms of
 * the GPL and not to allow others to use your version of this file under the
 * MPL, indicate your decision by deleting the provisions above and replacing
 * them with the notice and other provisions required by the GPL. If you do
 * not delete the provisions above, a recipient may use your version of this
 * file under either the MPL or the GPL.
 *
 * ***** END LICENSE BLOCK ***** */
// Ported from Closure Compiler (https://github.com/google/closure-compiler), commit 9e36fe5:
//   src/com/google/javascript/rhino/Node.java.

// Keep the Java control flow visible for side-by-side port review.
#![allow(
    clippy::collapsible_if,
    clippy::collapsible_match,
    clippy::if_same_then_else,
    clippy::question_mark
)]
//! Rhino's Node API, with object identity represented by arena handles.
mod property_declaration;
mod range_conversion;
mod skim;
pub mod snapshot;
mod snapshot_watch;
pub mod typed_snapshot;
pub use range_conversion::{DocConversion, PendingColors};
pub use skim::TokenSet;
pub use snapshot_watch::{ParsedNodes, ScriptRecord, SnapshotUse};

use crate::fast_hash::IndexSet;
use crate::input_id::InputId;
use crate::ir::IR;
use crate::java_lang::double_to_string;
use crate::js_string::{JsStrLike, JsString};
use crate::js_type_expression::JSTypeExpression;
use crate::jscomp_base::JSCompDoubles;
use crate::jscomp_colors::Color;
use crate::jscomp_serialization::node_property::NodeProperty;
use crate::jsdoc_info::{JSDocInfo, SeenTags, Visibility};
use crate::jstype::TypeId;
use crate::non_jsdoc_comment::NonJSDocComment;
use crate::prop_translator::PropTranslator;
use crate::qualified_name::QualifiedName;
use crate::rhino_string_pool::{LazyInternedStringList, RhinoStringPool};
use crate::simple_source_file::SimpleSourceFile;
use crate::static_source_file::{SourceKind, StaticSourceFile};
use crate::token::Token;
use crate::{check_argument, check_not_null, check_state};
use num_bigint::{BigInt, Sign};
use std::{
    any::Any,
    fmt,
    hash::{Hash, Hasher},
    num::NonZeroU32,
    ops::{Index, IndexMut},
    sync::Arc,
};
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
pub enum Prop {
    IS_PARENTHESIZED,
    NON_JSDOC_COMMENT,
    TRAILING_NON_JSDOC_COMMENT,
    JSDOC_INFO,
    INCRDECR,
    QUOTED,
    SYNTHETIC,
    ADDED_BLOCK,
    SIDE_EFFECT_FLAGS,
    IS_CONSTANT_NAME,
    IS_NAMESPACE,
    USE_STRICT,
    DIRECT_EVAL,
    FREE_CALL,
    SOURCE_FILE,
    INPUT_ID,
    CHANGE_TIME,
    REFLECTED_OBJECT,
    STATIC_MEMBER,
    GENERATOR_FN,
    ARROW_FN,
    ASYNC_FN,
    YIELD_ALL,
    EXPORT_DEFAULT,
    EXPORT_ALL_FROM,
    CONSTANT_VAR_FLAGS,
    IS_GENERATOR_MARKER,
    IS_GENERATOR_SAFE,
    COMPUTED_PROP_METHOD,
    COMPUTED_PROP_GETTER,
    COMPUTED_PROP_SETTER,
    COMPUTED_PROP_VARIABLE,
    DECLARED_TYPE_EXPR,
    TYPE_BEFORE_CAST,
    COLOR_FROM_CAST,
    OPT_ES6_TYPED,
    GENERIC_TYPE,
    IMPLEMENTS,
    CONSTRUCT_SIGNATURE,
    ACCESS_MODIFIER,
    NON_INDEXABLE,
    GOOG_MODULE,
    FEATURE_SET,
    IS_TYPESCRIPT_ABSTRACT,
    DELETED,
    MODULE_ALIAS,
    IS_UNUSED_PARAMETER,
    MODULE_EXPORT,
    IS_SHORTHAND_PROPERTY,
    ES6_MODULE,
    TYPEDEF_TYPE,
    START_OF_OPT_CHAIN,
    TRAILING_COMMA,
    SYNTHESIZED_UNFULFILLED_NAME_DECLARATION,
    CLOSURE_UNAWARE_SHADOW,
    PRIVATE_IDENTIFIER,
    IS_IN_CLOSURE_UNAWARE_SUBTREE,
    SCRIPT_JSDOC_TAGS,
}
impl Prop {
    pub const VALUES: [Self; 58] = [
        Self::IS_PARENTHESIZED,
        Self::NON_JSDOC_COMMENT,
        Self::TRAILING_NON_JSDOC_COMMENT,
        Self::JSDOC_INFO,
        Self::INCRDECR,
        Self::QUOTED,
        Self::SYNTHETIC,
        Self::ADDED_BLOCK,
        Self::SIDE_EFFECT_FLAGS,
        Self::IS_CONSTANT_NAME,
        Self::IS_NAMESPACE,
        Self::USE_STRICT,
        Self::DIRECT_EVAL,
        Self::FREE_CALL,
        Self::SOURCE_FILE,
        Self::INPUT_ID,
        Self::CHANGE_TIME,
        Self::REFLECTED_OBJECT,
        Self::STATIC_MEMBER,
        Self::GENERATOR_FN,
        Self::ARROW_FN,
        Self::ASYNC_FN,
        Self::YIELD_ALL,
        Self::EXPORT_DEFAULT,
        Self::EXPORT_ALL_FROM,
        Self::CONSTANT_VAR_FLAGS,
        Self::IS_GENERATOR_MARKER,
        Self::IS_GENERATOR_SAFE,
        Self::COMPUTED_PROP_METHOD,
        Self::COMPUTED_PROP_GETTER,
        Self::COMPUTED_PROP_SETTER,
        Self::COMPUTED_PROP_VARIABLE,
        Self::DECLARED_TYPE_EXPR,
        Self::TYPE_BEFORE_CAST,
        Self::COLOR_FROM_CAST,
        Self::OPT_ES6_TYPED,
        Self::GENERIC_TYPE,
        Self::IMPLEMENTS,
        Self::CONSTRUCT_SIGNATURE,
        Self::ACCESS_MODIFIER,
        Self::NON_INDEXABLE,
        Self::GOOG_MODULE,
        Self::FEATURE_SET,
        Self::IS_TYPESCRIPT_ABSTRACT,
        Self::DELETED,
        Self::MODULE_ALIAS,
        Self::IS_UNUSED_PARAMETER,
        Self::MODULE_EXPORT,
        Self::IS_SHORTHAND_PROPERTY,
        Self::ES6_MODULE,
        Self::TYPEDEF_TYPE,
        Self::START_OF_OPT_CHAIN,
        Self::TRAILING_COMMA,
        Self::SYNTHESIZED_UNFULFILLED_NAME_DECLARATION,
        Self::CLOSURE_UNAWARE_SHADOW,
        Self::PRIVATE_IDENTIFIER,
        Self::IS_IN_CLOSURE_UNAWARE_SUBTREE,
        Self::SCRIPT_JSDOC_TAGS,
    ];
}
pub trait OpaqueProp: Any + Send + Sync + fmt::Display + fmt::Debug {
    fn as_any(&self) -> &dyn Any;
}
impl<T: Any + Send + Sync + fmt::Display + fmt::Debug> OpaqueProp for T {
    fn as_any(&self) -> &dyn Any {
        self
    }
}
#[derive(Clone, Debug)]
pub enum ObjectProp {
    NonJSDocComment(Arc<NonJSDocComment>),
    JSDocInfo(Arc<JSDocInfo>),
    StaticSourceFile(Arc<dyn StaticSourceFile>),
    InputId(Arc<InputId>),
    Node(NodeId),
    JSType(TypeId),
    SeenTags(SeenTags),
    Opaque(Arc<dyn OpaqueProp>),
}
/// Prints a JSType the way Java's `JSType#toString` does. Rhino has no access to the
/// `JSTypeRegistry` (crates/jstype), so the registry-aware printing of `Node#toString`,
/// `Node#toStringTree` and `ObjectPropListItem#toString` takes it from the caller.
pub type JSTypePrinter<'p> = dyn FnMut(TypeId) -> JsString + 'p;

/// The printer of the registry-free entry points: Java has none, its JSType prints itself.
pub(crate) fn no_registry_jstype_printer(_: TypeId) -> JsString {
    panic!("Type printing requires JSTypeRegistry or ColorRegistry")
}

impl ObjectProp {
    // port: ObjectPropListItem#toString
    fn to_string_utf16(&self, ast: &Ast, type_printer: &mut JSTypePrinter<'_>) -> JsString {
        match self {
            Self::NonJSDocComment(c) => {
                JsString::from("NonJSDocComment : ").concat(&c.get_comment_string())
            }
            Self::JSDocInfo(i) => i.to_string_with_types_utf16(ast, type_printer),
            Self::StaticSourceFile(f) => f.to_string().into(),
            Self::InputId(i) => i.to_string().into(),
            Self::Node(n) => {
                n.to_string_with_options_and_types_utf16(ast, true, true, true, type_printer)
            }
            Self::JSType(t) => type_printer(*t),
            Self::SeenTags(tags) => tags.to_string().into(),
            Self::Opaque(o) => o.to_string().into(),
        }
    }
}

#[derive(Clone, Debug)]
pub enum PropValue {
    Int(i32),
    Object(ObjectProp),
}
/// Rust-only (performance divergence): the alignment makes the shared allocation 64 bytes, which
/// it took anyway: mimalloc's aligned allocation is quick for powers of two and over-allocates for
/// other sizes.
#[derive(Debug)]
#[repr(align(16))]
pub struct PropListItem {
    pub prop_type: u8,
    pub value: PropValue,
    pub next: Option<Arc<PropListItem>>,
}
impl PropListItem {
    // port: PropListItem#PropListItem
    fn new(prop_type: u8, value: PropValue, next: Option<Arc<Self>>) -> Arc<Self> {
        Arc::new(Self {
            prop_type,
            value,
            next,
        })
    }
    // port: ObjectPropListItem#ObjectPropListItem
    fn object(prop_type: u8, object_value: ObjectProp, next: Option<Arc<Self>>) -> Arc<Self> {
        Self::new(prop_type, PropValue::Object(object_value), next)
    }
    // port: IntPropListItem#IntPropListItem
    fn int(prop_type: u8, int_value: i32, next: Option<Arc<Self>>) -> Arc<Self> {
        check_state!(int_value != 0);
        Self::new(prop_type, PropValue::Int(int_value), next)
    }
    // port: PropListItem#getIntValue
    // port: IntPropListItem#getIntValue
    // port: ObjectPropListItem#getIntValue
    pub fn get_int_value(&self) -> i32 {
        match self.value {
            PropValue::Int(v) => v,
            _ => panic!("UnsupportedOperationException"),
        }
    }
    // port: PropListItem#getObjectValue
    // port: IntPropListItem#getObjectValue
    // port: ObjectPropListItem#getObjectValue
    pub fn get_object_value(&self) -> ObjectProp {
        match &self.value {
            PropValue::Object(v) => v.clone(),
            _ => panic!("UnsupportedOperationException"),
        }
    }
    // port: ObjectPropListItem#toString
    // port: IntPropListItem#toString
    pub fn to_string(&self, ast: &Ast) -> String {
        crate::java_lang::charset::utf8_encoded_text(self.to_string_utf16(ast).as_units())
    }
    // port: ObjectPropListItem#toString
    // port: IntPropListItem#toString
    pub fn to_string_utf16(&self, ast: &Ast) -> JsString {
        self.to_string_with_types_utf16(ast, &mut no_registry_jstype_printer)
    }
    // port: ObjectPropListItem#toString
    // port: IntPropListItem#toString
    /// `toString` with a registry-aware JSType printer (see [`JSTypePrinter`]).
    pub fn to_string_with_types_utf16(
        &self,
        ast: &Ast,
        type_printer: &mut JSTypePrinter<'_>,
    ) -> JsString {
        match &self.value {
            PropValue::Int(v) => v.to_string().into(),
            PropValue::Object(v) => v.to_string_utf16(ast, type_printer),
        }
    }
    // port: PropListItem#chain
    // port: ObjectPropListItem#chain
    // port: IntPropListItem#chain
    pub fn chain(&self, next: Option<Arc<Self>>) -> Arc<Self> {
        match &self.value {
            PropValue::Int(v) => Self::int(self.prop_type, *v, next),
            PropValue::Object(v) => Self::object(self.prop_type, v.clone(), next),
        }
    }
}
#[derive(Clone, Debug)]
pub enum NodeKind {
    Node,
    Number { number: f64 },
    BigInt { bigint: Arc<BigInt> },
    String { str: JsString },
    // Boxed (rare) so that the node stays small (performance divergence).
    TemplateLiteralSubstring(Box<TemplateLiteralStrings>),
}
/// Rust-only (performance divergence): 3-bit kind tag packed into the top 3 bits of
/// `NodeLinks::subtree_size_and_kind`, keeping `NodeLinks` 20 bytes and `Ast::strings` 8 bytes
/// per node.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum NodeKindTag {
    #[default]
    Node = 0,
    Number = 1,
    BigInt = 2,
    String = 3,
    OwnedString = 4,
    TemplateLiteralSubstring = 5,
    /// Rust-only (performance divergence): exact integer `0..=8191` (`0..=SUBTREE_SIZE_MASK`)
    /// stored inline in the low 13 bits of `NodeLinks::subtree_size_and_kind` on leaf `NUMBER`
    /// nodes (leaf nodes never cache a subtree size), avoiding `Ast::other_kinds` lookups and
    /// entries for ~95%+ of all JS numeric literals.
    InlineNumber = 6,
}
impl NodeKindTag {
    const SHIFT: u32 = 13;
    const SUBTREE_SIZE_MASK: u16 = (1 << Self::SHIFT) - 1;
    #[inline]
    fn from_bits(bits: u16) -> Self {
        match bits >> Self::SHIFT {
            0 => Self::Node,
            1 => Self::Number,
            2 => Self::BigInt,
            3 => Self::String,
            4 => Self::OwnedString,
            5 => Self::TemplateLiteralSubstring,
            6 => Self::InlineNumber,
            _ => unreachable!(),
        }
    }
    #[inline]
    pub(crate) fn normalized(self) -> u8 {
        match self {
            Self::OwnedString => Self::String as u8,
            Self::InlineNumber => Self::Number as u8,
            other => other as u8,
        }
    }
}
/// Rust-only (performance divergence): non-interned-string payloads stored sparsely in
/// `Ast::other_kinds` (fewer than 5% of nodes), keeping the hot `Ast::strings` column 8 bytes
/// per node instead of 32 bytes per node.
#[derive(Clone, Debug)]
pub(crate) enum OtherNodeKind {
    Number(f64),
    BigInt(Arc<BigInt>),
    OwnedString(Box<JsString>),
    TemplateLiteralSubstring(Box<TemplateLiteralStrings>),
}
#[derive(Clone, Debug)]
pub struct TemplateLiteralStrings {
    cooked: Option<JsString>,
    raw: JsString,
}
/// A node's type or color, as `Ast::types` stores it. Rust-only (performance divergence): a color
/// is an index into `Ast::colors` (Java: a reference to the Color), so that giving a node the color
/// of another node, or a color a pass holds, copies an index instead of a reference-counted
/// handle; reads lend the color from the table (`NodeTypeRef`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NodeType {
    JSType(TypeId),
    Color(u32),
}
/// A node's type or color, as `Ast::node_type` reads it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NodeTypeRef<'a> {
    JSType(TypeId),
    Color(&'a Color),
}
/// Rust-only (performance divergence): pack exact integer numbers `0..=8191` (positive zero
/// `+0.0` through `8191.0`, excluding `-0.0`, fractional, negative, NaN, and infinity) into the
/// low 13 bits of `NodeLinks::subtree_size_and_kind` with `NodeKindTag::InlineNumber`.
#[inline]
pub(crate) fn try_inline_number(x: f64) -> Option<u16> {
    let n = x as u16;
    if n <= NodeKindTag::SUBTREE_SIZE_MASK && f64::from(n).to_bits() == x.to_bits() {
        Some(n)
    } else {
        None
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SubtreeCacheMode {
    On,
    Off,
    Verify,
}

/// Rust-only (performance divergence): collect these token groups while sizing a subtree.
/// A missing bit proves the traversal can skip the subtree. Before sizing, on invalidation,
/// and in the legacy counter, all groups are possible. Leaves never need a cached value.
#[derive(Debug, Clone, Copy)]
pub struct SubtreeTokens(u8);

impl Default for SubtreeTokens {
    fn default() -> Self {
        Self(u8::MAX)
    }
}

impl SubtreeTokens {
    const FUNCTION_OR_CLASS: u8 = 1;
    const DECLARATION: u8 = 2;
    const ASSIGNMENT: u8 = 4;
    const ACCESSOR: u8 = 8;
    const CALL: u8 = 16;
    const CHANGE_SCOPE: u8 = 32;
    const GROUPS: [u8; Token::PLACEHOLDER3 as usize + 1] = {
        let mut groups = [0; Token::PLACEHOLDER3 as usize + 1];
        groups[Token::FUNCTION as usize] = Self::FUNCTION_OR_CLASS | Self::CHANGE_SCOPE;
        groups[Token::SCRIPT as usize] = Self::CHANGE_SCOPE;
        groups[Token::CALL as usize] = Self::CALL;
        groups[Token::OPTCHAIN_CALL as usize] = Self::CALL;
        groups[Token::CLASS as usize] = Self::FUNCTION_OR_CLASS;
        groups[Token::VAR as usize] = Self::DECLARATION;
        groups[Token::LET as usize] = Self::DECLARATION;
        groups[Token::CONST as usize] = Self::DECLARATION;
        groups[Token::CATCH as usize] = Self::DECLARATION;
        groups[Token::IMPORT as usize] = Self::DECLARATION;
        let mut i = Token::ASSIGN as usize;
        while i <= Token::ASSIGN_COALESCE as usize {
            groups[i] = Self::ASSIGNMENT;
            i += 1;
        }
        groups[Token::INC as usize] = Self::ASSIGNMENT;
        groups[Token::DEC as usize] = Self::ASSIGNMENT;
        // Object.defineProperty, Object.defineProperties and Object.create can only
        // supply accessors via an object literal descriptor. Most calls have none.
        groups[Token::OBJECTLIT as usize] = Self::ACCESSOR;
        groups[Token::GETTER_DEF as usize] = Self::ACCESSOR;
        groups[Token::SETTER_DEF as usize] = Self::ACCESSOR;
        groups
    };

    #[inline]
    fn of(token: Token) -> u8 {
        Self::GROUPS[token as usize]
    }
    /// Whether the groups of the subtree were collected; if not, every group is possible.
    #[inline]
    pub fn is_known(self) -> bool {
        // No group uses the highest bit.
        self.0 & 0x80 == 0
    }
    #[inline]
    pub fn may_have_function_or_class(self) -> bool {
        self.0 & Self::FUNCTION_OR_CLASS != 0
    }
    #[inline]
    pub fn may_have_change_scope(self) -> bool {
        self.0 & Self::CHANGE_SCOPE != 0
    }
    #[inline]
    pub fn may_have_declaration(self) -> bool {
        self.0 & Self::DECLARATION != 0
    }
    #[inline]
    pub fn may_have_assignment(self) -> bool {
        self.0 & Self::ASSIGNMENT != 0
    }
    #[inline]
    pub fn may_have_call(self) -> bool {
        self.0 & Self::CALL != 0
    }
    #[inline]
    pub fn may_have_accessors(self) -> bool {
        self.0 & Self::ACCESSOR != 0
    }
}

/// Rust-only (performance divergence): the tree links and token of a node, the fields every
/// traversal reads. They live in their own dense array (`Ast::links`), apart from the rest of the
/// node, so that walking the tree touches 20 bytes per node instead of the whole node.
#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize)]
pub struct NodeLinks {
    token: Token,
    #[serde(skip)]
    subtree_tokens: SubtreeTokens,
    /// Low 13 bits: cached subtree size (0 = uncounted, `SUBTREE_SIZE_MASK` = large subtree), OR
    /// for `NodeKindTag::InlineNumber` (leaf nodes only) the exact integer value `0..=8191`.
    /// High 3 bits: `NodeKindTag`.
    #[serde(skip)]
    subtree_size_and_kind: u16,
    parent: Option<NodeId>,
    first: Option<NodeId>,
    next: Option<NodeId>,
    previous: Option<NodeId>,
}
const _: () = assert!(std::mem::size_of::<NodeLinks>() == 20);
impl NodeLinks {
    #[inline]
    pub(crate) fn kind_tag(self) -> NodeKindTag {
        NodeKindTag::from_bits(self.subtree_size_and_kind)
    }
    #[inline]
    pub(crate) fn set_kind_tag(&mut self, tag: NodeKindTag) {
        self.subtree_size_and_kind = (self.subtree_size_and_kind & NodeKindTag::SUBTREE_SIZE_MASK)
            | ((tag as u16) << NodeKindTag::SHIFT);
    }
    #[inline]
    pub(crate) fn pack_inline_number(value: u16) -> u16 {
        debug_assert!(value <= NodeKindTag::SUBTREE_SIZE_MASK);
        ((NodeKindTag::InlineNumber as u16) << NodeKindTag::SHIFT) | value
    }
    #[inline]
    fn inline_number_value(self) -> u16 {
        debug_assert!(self.kind_tag() == NodeKindTag::InlineNumber);
        self.subtree_size_and_kind & NodeKindTag::SUBTREE_SIZE_MASK
    }
    #[inline]
    fn subtree_size(self) -> u16 {
        self.subtree_size_and_kind & NodeKindTag::SUBTREE_SIZE_MASK
    }
    #[inline]
    fn set_subtree_size(&mut self, size: u16, tokens: u8) {
        self.subtree_tokens = SubtreeTokens(tokens);
        debug_assert!(self.kind_tag() != NodeKindTag::InlineNumber);
        self.subtree_size_and_kind = (self.subtree_size_and_kind & !NodeKindTag::SUBTREE_SIZE_MASK)
            | (size & NodeKindTag::SUBTREE_SIZE_MASK);
    }
    #[inline]
    pub(crate) fn pack_kind(tag: NodeKindTag) -> u16 {
        (tag as u16) << NodeKindTag::SHIFT
    }
}

/// Rust-only: indexes `Ast` for a node's `NodeLinks` (`ast[L(n)].next`).
#[derive(Clone, Copy)]
struct L(NodeId);
/// Rust-only: the source position and original name of a node.
#[derive(Debug)]
struct NodeCold {
    lineno_charno: i32,
    length: i32,
    original_name: Option<OriginalNameId>,
}

/// Rust-only (performance divergence): high bit of `OriginalNameId` tags a global 24-bit
/// `RhinoStringPool` interned string ID directly, bypassing `Ast::original_names` lookups and
/// `Ast::append_preparsed` remapping for all interned original names.
const ORIGINAL_NAME_INTERNED_BIT: u32 = 1 << 31;

/// Rust-only (performance divergence): compact reference to a node's `original_name`, keeping
/// globally interned pool IDs as raw `u32` so hot source-map mapping paths avoid resolving
/// `INTERNED_CHUNKS` unless the symbol table misses.
#[derive(Clone, Copy, Debug)]
pub enum OriginalNameRef<'a> {
    Interned(u32),
    Other(&'a JsString),
}

impl<'a> OriginalNameRef<'a> {
    #[inline]
    pub fn as_js_string(self) -> &'a JsString {
        match self {
            Self::Interned(pool_id) => JsString::from_interned_id_ref(pool_id),
            Self::Other(s) => s,
        }
    }
}

/// An index in this arena's table of original names, or (when `ORIGINAL_NAME_INTERNED_BIT` is
/// set) a global `RhinoStringPool` interned string ID. Zero represents an absent name in NodeCold.
#[derive(Clone, Copy, Debug)]
struct OriginalNameId(NonZeroU32);

impl OriginalNameId {
    #[inline]
    fn from_interned_pool_id(pool_id: u32) -> Self {
        debug_assert!(pool_id < ORIGINAL_NAME_INTERNED_BIT);
        Self(NonZeroU32::new(pool_id | ORIGINAL_NAME_INTERNED_BIT).unwrap())
    }
    #[inline]
    fn is_interned(self) -> bool {
        self.0.get() & ORIGINAL_NAME_INTERNED_BIT != 0
    }
    #[inline]
    fn interned_pool_id(self) -> u32 {
        self.0.get() & !ORIGINAL_NAME_INTERNED_BIT
    }
    #[inline]
    fn index(self) -> usize {
        debug_assert!(!self.is_interned());
        self.0.get() as usize - 1
    }
}

/// Keep the exact string restored from a snapshot or supplied by a string pool. Equal text
/// from two independently allocated strings can have different Java object identities.
#[derive(Debug, Eq)]
struct OriginalName(JsString);

impl PartialEq for OriginalName {
    fn eq(&self, other: &Self) -> bool {
        self.0.ptr_eq(&other.0)
    }
}
impl Hash for OriginalName {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.0.as_units().as_ptr().hash(state);
    }
}
/// Rust-only: indexes `Ast` for a node's `NodeCold` (`ast[C(n)].length`).
#[derive(Clone, Copy)]
struct C(NodeId);
// `Ast::prop_masks` has one bit per property type (bits 0..57), plus packed metadata in high bits:
// - bits 58..59: inline `Prop::CONSTANT_VAR_FLAGS` value (`DECLARED=1`, `INFERRED=2`)
// - bit 63: `PROP_MASK_SPILLED_INLINE` (set only when an inline-eligible prop had to be stored in
//   `prop_list_head`, e.g., an unusual non-1 int or object value or raw `set_prop_list_head`).
const _: () = assert!(Prop::VALUES.len() <= 58);
const PROP_BITS_MASK: u64 = (1u64 << 58) - 1;
/// Rust-only: the properties that `validateProperties` looks at.
const VALIDATED_MASK: u64 = (1u64 << Prop::IS_PARENTHESIZED as u8)
    | (1u64 << Prop::ARROW_FN as u8)
    | (1u64 << Prop::ASYNC_FN as u8)
    | (1u64 << Prop::SYNTHETIC as u8)
    | (1u64 << Prop::COLOR_FROM_CAST as u8)
    | (1u64 << Prop::START_OF_OPT_CHAIN as u8)
    | (1u64 << Prop::CONSTANT_VAR_FLAGS as u8)
    | (1u64 << Prop::SYNTHESIZED_UNFULFILLED_NAME_DECLARATION as u8)
    | (1u64 << Prop::CLOSURE_UNAWARE_SHADOW as u8)
    | (1u64 << Prop::SCRIPT_JSDOC_TAGS as u8);
const PROP_MASK_CONST_SHIFT: u32 = 58;
const PROP_MASK_CONST_BITS: u64 = 0b11u64 << PROP_MASK_CONST_SHIFT;
const PROP_MASK_SPILLED_INLINE: u64 = 1u64 << 63;

/// Rust-only (performance divergence): pure boolean properties stored directly in `Ast::prop_masks`
/// (value `1` when set, `0` when absent) instead of heap-allocating `Arc<PropListItem>` nodes.
/// Excludes `Prop::IS_IN_CLOSURE_UNAWARE_SUBTREE` because `validate_prop_list_tail_ordering`
/// inspects its link position right before `SOURCE_FILE`.
const INLINE_BOOL_PROPS_MASK: u64 = (1u64 << Prop::IS_PARENTHESIZED as u8)
    | (1u64 << Prop::INCRDECR as u8)
    | (1u64 << Prop::QUOTED as u8)
    | (1u64 << Prop::SYNTHETIC as u8)
    | (1u64 << Prop::ADDED_BLOCK as u8)
    | (1u64 << Prop::IS_CONSTANT_NAME as u8)
    | (1u64 << Prop::IS_NAMESPACE as u8)
    | (1u64 << Prop::USE_STRICT as u8)
    | (1u64 << Prop::DIRECT_EVAL as u8)
    | (1u64 << Prop::FREE_CALL as u8)
    | (1u64 << Prop::STATIC_MEMBER as u8)
    | (1u64 << Prop::GENERATOR_FN as u8)
    | (1u64 << Prop::ARROW_FN as u8)
    | (1u64 << Prop::ASYNC_FN as u8)
    | (1u64 << Prop::YIELD_ALL as u8)
    | (1u64 << Prop::EXPORT_DEFAULT as u8)
    | (1u64 << Prop::EXPORT_ALL_FROM as u8)
    | (1u64 << Prop::IS_GENERATOR_MARKER as u8)
    | (1u64 << Prop::IS_GENERATOR_SAFE as u8)
    | (1u64 << Prop::COMPUTED_PROP_METHOD as u8)
    | (1u64 << Prop::COMPUTED_PROP_GETTER as u8)
    | (1u64 << Prop::COMPUTED_PROP_SETTER as u8)
    | (1u64 << Prop::COMPUTED_PROP_VARIABLE as u8)
    | (1u64 << Prop::OPT_ES6_TYPED as u8)
    | (1u64 << Prop::CONSTRUCT_SIGNATURE as u8)
    | (1u64 << Prop::NON_INDEXABLE as u8)
    | (1u64 << Prop::GOOG_MODULE as u8)
    | (1u64 << Prop::IS_TYPESCRIPT_ABSTRACT as u8)
    | (1u64 << Prop::DELETED as u8)
    | (1u64 << Prop::MODULE_ALIAS as u8)
    | (1u64 << Prop::IS_UNUSED_PARAMETER as u8)
    | (1u64 << Prop::MODULE_EXPORT as u8)
    | (1u64 << Prop::IS_SHORTHAND_PROPERTY as u8)
    | (1u64 << Prop::ES6_MODULE as u8)
    | (1u64 << Prop::START_OF_OPT_CHAIN as u8)
    | (1u64 << Prop::TRAILING_COMMA as u8)
    | (1u64 << Prop::SYNTHESIZED_UNFULFILLED_NAME_DECLARATION as u8)
    | (1u64 << Prop::PRIVATE_IDENTIFIER as u8)
    | (1u64 << Prop::COLOR_FROM_CAST as u8);

const INLINE_INT_PROPS_MASK: u64 = INLINE_BOOL_PROPS_MASK
    | (1u64 << Prop::CONSTANT_VAR_FLAGS as u8)
    | (1u64 << Prop::CHANGE_TIME as u8)
    | (1u64 << Prop::SIDE_EFFECT_FLAGS as u8);

pub(crate) const SOURCE_FILE_BIT: u64 = 1u64 << (Prop::SOURCE_FILE as u8);
const INLINE_PROPS_MASK: u64 = INLINE_INT_PROPS_MASK | SOURCE_FILE_BIT;

/// Rust-only: splits any inline-eligible integer properties (and optionally `Prop::SOURCE_FILE`
/// matching `inline_source_id`) out of a `PropListItem` chain (used when loading bundled extern
/// snapshots) so restored nodes avoid keeping boolean or source-file props in linked lists.
#[expect(
    clippy::type_complexity,
    reason = "Internal unpacked property tuple for snapshot loading"
)]
pub(crate) fn split_inline_from_list(
    head: Option<Arc<PropListItem>>,
    inline_source_id: Option<u16>,
) -> (
    Option<Arc<PropListItem>>,
    u64,
    Option<Arc<JSDocInfo>>,
    i32,
    u8,
    u16,
) {
    let mut items = Vec::new();
    let mut x = head.as_deref();
    let mut any_hoistable = false;
    while let Some(item) = x {
        let bit = 1u64 << item.prop_type;
        let hoistable = match &item.value {
            PropValue::Int(1) if INLINE_BOOL_PROPS_MASK & bit != 0 => true,
            PropValue::Int(v)
                if item.prop_type == Prop::CONSTANT_VAR_FLAGS as u8 && (1..=3).contains(v) =>
            {
                true
            }
            PropValue::Int(v) if item.prop_type == Prop::CHANGE_TIME as u8 && *v != 0 => true,
            PropValue::Int(v)
                if item.prop_type == Prop::SIDE_EFFECT_FLAGS as u8 && (1..=255).contains(v) =>
            {
                true
            }
            PropValue::Object(ObjectProp::StaticSourceFile(_))
                if item.prop_type == Prop::SOURCE_FILE as u8 && inline_source_id.is_some() =>
            {
                true
            }
            _ => false,
        };
        if hoistable {
            any_hoistable = true;
        }
        items.push((item, hoistable));
        x = item.next.as_deref();
    }
    if !any_hoistable {
        let (list_mask, jsdoc, _) = prop_list_summary(head.as_ref());
        let jsdoc = jsdoc.cloned();
        let mask = list_mask
            | if list_mask & INLINE_PROPS_MASK != 0 {
                PROP_MASK_SPILLED_INLINE
            } else {
                0
            };
        return (head, mask, jsdoc, 0, 0, 0);
    }
    let mut remaining: Option<Arc<PropListItem>> = None;
    let mut inline_mask = 0u64;
    let mut change_time = 0i32;
    let mut side_effect = 0u8;
    let mut source_file_id = 0u16;
    // Walk back-to-front so retained items preserve their exact linked-list order and tail sharing.
    let mut seen_mask = 0u64;
    // First find which props are shadowed by earlier entries in the list (Java's lookupProperty
    // returns the first match).
    let mut keep_flags = vec![false; items.len()];
    for (idx, &(item, _)) in items.iter().enumerate() {
        let bit = 1u64 << item.prop_type;
        if seen_mask & bit == 0 {
            seen_mask |= bit;
            keep_flags[idx] = true;
        }
    }
    for (idx, (item, hoistable)) in items.into_iter().enumerate().rev() {
        if !keep_flags[idx] {
            continue;
        }
        if hoistable {
            let bit = 1u64 << item.prop_type;
            if INLINE_BOOL_PROPS_MASK & bit != 0 {
                inline_mask |= bit;
            } else if item.prop_type == Prop::CONSTANT_VAR_FLAGS as u8 {
                let v = item.get_int_value() as u64;
                inline_mask |= bit | (v << PROP_MASK_CONST_SHIFT);
            } else if item.prop_type == Prop::CHANGE_TIME as u8 {
                inline_mask |= bit;
                change_time = item.get_int_value();
            } else if item.prop_type == Prop::SIDE_EFFECT_FLAGS as u8 {
                inline_mask |= bit;
                side_effect = item.get_int_value() as u8;
            } else if item.prop_type == Prop::SOURCE_FILE as u8 {
                inline_mask |= bit;
                source_file_id = inline_source_id.unwrap();
            }
        } else {
            remaining = Some(item.chain(remaining));
        }
    }
    let (list_mask, jsdoc, _) = prop_list_summary(remaining.as_ref());
    let jsdoc = jsdoc.cloned();
    let mask = list_mask
        | inline_mask
        | if list_mask & INLINE_PROPS_MASK != 0 {
            PROP_MASK_SPILLED_INLINE
        } else {
            0
        };
    (
        remaining,
        mask,
        jsdoc,
        change_time,
        side_effect,
        source_file_id,
    )
}

/// Rust-only (performance divergence): whether `info` holds any `NodeId` or `JSTypeExpression`
/// references that require remapping when moving nodes out of a preparse arena.
#[inline]
fn jsdoc_refers_to_nodes(info: &JSDocInfo) -> bool {
    use crate::jsdoc_info::PropertyValue;
    info.snapshot_properties().2.iter().any(|v| match v {
        PropertyValue::TypeExpr(Some(_)) => true,
        PropertyValue::TypeList(list) => !list.is_empty(),
        PropertyValue::TypeMap(m) => m.values().any(Option::is_some),
        PropertyValue::NodeMap(m) => !m.is_empty(),
        PropertyValue::Markers(m) => !m.is_empty(),
        _ => false,
    })
}

/// Rust-only: compute the property mask and find the value of the first
/// JSDOC_INFO item (the one lookupProperty finds).
/// The third result marks property lists that need remapping after preparse.
fn prop_list_summary(head: Option<&Arc<PropListItem>>) -> (u64, Option<&Arc<JSDocInfo>>, bool) {
    let mut mask = 0u64;
    let mut jsdoc = None;
    let mut refers_to_nodes = false;
    let mut x = head.map(|h| &**h);
    while let Some(item) = x {
        match &item.value {
            PropValue::Object(ObjectProp::Node(_)) => refers_to_nodes = true,
            PropValue::Object(ObjectProp::JSDocInfo(info)) => {
                if !refers_to_nodes && jsdoc_refers_to_nodes(info) {
                    refers_to_nodes = true;
                }
            }
            _ => {}
        }
        if item.prop_type == Prop::JSDOC_INFO as u8 && mask & (1u64 << item.prop_type) == 0 {
            jsdoc = Some(match &item.value {
                PropValue::Object(ObjectProp::JSDocInfo(info)) => info,
                PropValue::Object(_) => panic!("ClassCastException"),
                PropValue::Int(_) => panic!("UnsupportedOperationException"),
            });
        }
        mask |= 1u64 << item.prop_type;
        x = item.next.as_deref();
    }
    (mask, jsdoc, refers_to_nodes)
}
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
pub struct NodeId(NonZeroU32);
/// Rust-only: how `Ast::append_preparsed` renumbered the nodes of a preparse arena.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PreparsedIdMap {
    base: u32,
    bound_at: Option<u32>,
}
impl PreparsedIdMap {
    /// The id in the target arena of node `n` of the preparse arena.
    pub fn map(&self, n: NodeId) -> NodeId {
        let local = n.0.get();
        let shift = u32::from(self.bound_at.is_some_and(|at| local > at));
        NodeId(NonZeroU32::new(self.base + local + shift).unwrap())
    }
    fn node_at(&self, index: usize) -> NodeId {
        let local = NonZeroU32::new(u32::try_from(index + 1).unwrap()).unwrap();
        self.map(NodeId(local))
    }
}
/// Rust-only: rewrites the property lists of appended preparse nodes for their new ids,
/// keeping the sharing of lists, JSDoc infos and type expressions (memoized by identity).
struct PropRemapper<'m> {
    map: &'m PreparsedIdMap,
    placeholder: Arc<JSTypeExpression>,
    bound: Option<Arc<JSTypeExpression>>,
    items: crate::fast_hash::LookupMap<usize, Option<Arc<PropListItem>>>,
    infos: crate::fast_hash::LookupMap<usize, Arc<JSDocInfo>>,
    exprs: crate::fast_hash::LookupMap<usize, Arc<JSTypeExpression>>,
}
impl PropRemapper<'_> {
    /// The list `item` for the new ids: the same list when no item refers to a node.
    fn list(&mut self, item: Arc<PropListItem>) -> Arc<PropListItem> {
        self.rebuild_if_needed(&item).unwrap_or(item)
    }
    fn refers_to_nodes(item: &PropListItem) -> bool {
        let mut x = Some(item);
        while let Some(item) = x {
            match &item.value {
                PropValue::Object(ObjectProp::Node(_)) => return true,
                PropValue::Object(ObjectProp::JSDocInfo(info)) if jsdoc_refers_to_nodes(info) => {
                    return true;
                }
                _ => {}
            }
            x = item.next.as_deref();
        }
        false
    }
    /// Single-pass bottom-up remap: returns `Some(new_arc)` only if this link or a tail link
    /// contains a remapped node/JSDoc reference, avoiding repeated `refers_to_nodes` scans.
    fn rebuild_if_needed(&mut self, item: &Arc<PropListItem>) -> Option<Arc<PropListItem>> {
        let key = Arc::as_ptr(item) as usize;
        if let Some(done) = self.items.get(&key) {
            return done.clone();
        }
        let next_remapped = item.next.as_ref().and_then(|n| self.rebuild_if_needed(n));
        let value_remapped = match &item.value {
            PropValue::Object(ObjectProp::Node(n)) => {
                Some(PropValue::Object(ObjectProp::Node(self.map.map(*n))))
            }
            PropValue::Object(ObjectProp::JSDocInfo(info)) if jsdoc_refers_to_nodes(info) => {
                Some(PropValue::Object(ObjectProp::JSDocInfo(self.info(info))))
            }
            _ => None,
        };
        let done = if value_remapped.is_some() || next_remapped.is_some() {
            Some(Arc::new(PropListItem {
                prop_type: item.prop_type,
                value: value_remapped.unwrap_or_else(|| item.value.clone()),
                next: next_remapped.or_else(|| item.next.clone()),
            }))
        } else {
            None
        };
        self.items.insert(key, done.clone());
        done
    }
    fn info(&mut self, info: &Arc<JSDocInfo>) -> Arc<JSDocInfo> {
        let key = Arc::as_ptr(info) as usize;
        if let Some(done) = self.infos.get(&key) {
            return done.clone();
        }
        let map = *self.map;
        let done = Arc::new(info.map_nodes(&mut |e| self.expr(e), &|n| map.map(n)));
        self.infos.insert(key, done.clone());
        done
    }
    fn expr(&mut self, expr: &Arc<JSTypeExpression>) -> Arc<JSTypeExpression> {
        if Arc::ptr_eq(expr, &self.placeholder) {
            return self.bound.clone().expect("implicit template bound");
        }
        let key = Arc::as_ptr(expr) as usize;
        if let Some(done) = self.exprs.get(&key) {
            return done.clone();
        }
        let done = Arc::new(expr.with_root(self.map.map(expr.get_root())));
        self.exprs.insert(key, done.clone());
        done
    }
}
/// Rust-only (performance divergence): a name, prefix or suffix of a node string that
/// `Ast::has_seen_name` reports on. Java has no such record; it lets the compiler skip a pass
/// whose every effect needs one of these strings in the tree (`closure_jscomp::pass_gates`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WatchedName {
    /// Exactly `goog`.
    Goog,
    /// Starts with `goog$` (a collapsed `goog` property, such as `goog$object$create`).
    GoogDollarPrefix,
    /// Starts with `goog:` (the module specifier of an ES import of a Closure namespace, such as
    /// `goog:foo.Bar`).
    GoogColonPrefix,
    /// Starts with `module$contents$goog$` (a rewritten goog.module of Closure Library).
    ModuleContentsGoogPrefix,
    /// Starts with `MSG_` (a message name).
    MsgPrefix,
    /// Starts with `$jscomp$scope$` (a name made by goog.scope rewriting).
    JscompScopePrefix,
    /// Ends with `declareIcuTemplate` (JsMessageVisitor's ICU message function).
    DeclareIcuTemplateSuffix,
    /// Exactly `CLOSURE_TOGGLE_ORDINALS`.
    ClosureToggleOrdinals,
    /// Exactly `CLOSURE_DEFINES`.
    ClosureDefines,
}
impl WatchedName {
    const fn bit(self) -> u16 {
        1 << self as u16
    }
}
/// Java's `String#hashCode` of an ASCII literal, at compile time.
const fn ascii_hash_code(s: &str) -> i32 {
    let bytes = s.as_bytes();
    let mut h = 0i32;
    let mut i = 0;
    while i < bytes.len() {
        h = h.wrapping_mul(31).wrapping_add(bytes[i] as i32);
        i += 1;
    }
    h
}
/// Whether the code units `u` start with the ASCII text `p`.
#[inline]
fn units_start_with(u: &[u16], p: &str) -> bool {
    u.len() >= p.len() && p.bytes().zip(u).all(|(b, &c)| c == u16::from(b))
}
/// Whether `s` is the ASCII text `e` (compared by the cached hash code first).
#[inline]
fn is_exactly(s: &JsString, e: &str, e_hash: i32) -> bool {
    s.hash_code() == e_hash && s.length() == e.len() && units_start_with(s.as_units(), e)
}
/// The `WatchedName` bits of a node string. Constant time: the first code unit selects the
/// candidates, the suffix is tested only for strings ending in its last unit.
#[inline]
fn watched_name_bits(s: &JsString) -> u16 {
    const DECLARE_ICU_TEMPLATE: &str = "declareIcuTemplate";
    let u = s.as_units();
    let n = u.len();
    if n < 4 {
        return 0;
    }
    let mut bits = 0;
    match u[0] {
        0x67 /* g */ => {
            if is_exactly(s, "goog", const { ascii_hash_code("goog") }) {
                bits |= WatchedName::Goog.bit();
            } else if n > 4 && units_start_with(u, "goog") {
                match u[4] {
                    0x24 /* $ */ => bits |= WatchedName::GoogDollarPrefix.bit(),
                    0x3a /* : */ => bits |= WatchedName::GoogColonPrefix.bit(),
                    _ => {}
                }
            }
        }
        0x6d /* m */ => {
            if units_start_with(u, "module$contents$goog$") {
                bits |= WatchedName::ModuleContentsGoogPrefix.bit();
            }
        }
        0x4d /* M */ => {
            if units_start_with(u, "MSG_") {
                bits |= WatchedName::MsgPrefix.bit();
            }
        }
        0x24 /* $ */ => {
            if units_start_with(u, "$jscomp$scope$") {
                bits |= WatchedName::JscompScopePrefix.bit();
            }
        }
        0x43 /* C */ => {
            if is_exactly(
                s,
                "CLOSURE_TOGGLE_ORDINALS",
                const { ascii_hash_code("CLOSURE_TOGGLE_ORDINALS") },
            ) {
                bits |= WatchedName::ClosureToggleOrdinals.bit();
            } else if is_exactly(s, "CLOSURE_DEFINES", const { ascii_hash_code("CLOSURE_DEFINES") }) {
                bits |= WatchedName::ClosureDefines.bit();
            }
        }
        _ => {}
    }
    if u[n - 1] == 0x65 /* e */
        && n >= DECLARE_ICU_TEMPLATE.len()
        && units_start_with(&u[n - DECLARE_ICU_TEMPLATE.len()..], DECLARE_ICU_TEMPLATE)
    {
        bits |= WatchedName::DeclareIcuTemplateSuffix.bit();
    }
    bits
}
// `PresenceSummary::tokens` has one bit per token.
const _: () = assert!((Token::PLACEHOLDER3 as usize) < 192);
/// Lazy postings for a token selection. Appends, including complete parser snapshots, are
/// picked up at the next read. Only setToken can make an existing slot newly eligible.
#[derive(Debug)]
struct TokenCandidates {
    tokens: &'static [Token],
    includes: [bool; Token::PLACEHOLDER3 as usize + 1],
    scanned: usize,
    present: Vec<u64>,
    nodes: Vec<NodeId>,
}

impl TokenCandidates {
    fn new(tokens: &'static [Token]) -> Self {
        let mut includes = [false; Token::PLACEHOLDER3 as usize + 1];
        for &token in tokens {
            includes[token as usize] = true;
        }
        Self {
            tokens,
            includes,
            scanned: 0,
            present: Vec::new(),
            nodes: Vec::new(),
        }
    }

    fn note_token(&mut self, node: NodeId, token: Token) {
        let slot = node.arena_index();
        if slot < self.scanned && self.includes[token as usize] {
            let mask = 1u64 << (slot % 64);
            if self.present[slot / 64] & mask == 0 {
                self.present[slot / 64] |= mask;
                self.nodes.push(node);
            }
        }
    }
}

/// Rust-only (performance divergence): a record of what has ever existed in an arena, kept so
/// that the compiler can skip a pass that only reacts to names, tokens or JSDoc flags the code
/// does not contain (`closure_jscomp::pass_gates`; Java runs every pass).
///
/// Invariant: if a node of the arena, attached or detached, has or ever had token T, the summary
/// says T was seen; if its string, a template literal string (cooked or raw) or its original name
/// is or ever was a `WatchedName`, the summary says that name was seen; if a JSDocInfo with a
/// flag set is or ever was in its property list, the summary says that flag was seen; if
/// `set_trailing_comma` ever set its flag, the summary says so. The record
/// only grows: it is a superset of the arena's contents, never exact. It is kept by every write
/// of a token, string, original name or property list in this file and merged in by
/// `append_preparsed`.
// Synthetic high bits inside `PresenceSummary::jsdoc_bits` for non-boolean JSDoc properties
// (`JSDocInfo::ID_GENERATOR` and `JSDocInfo::CLOSURE_PRIMITIVE_ID`). Kept outside `Bit::*`.
const JSDOC_KEY_ID_GENERATOR_BIT: u64 = 1u64 << 62;
const JSDOC_KEY_CLOSURE_PRIMITIVE_BIT: u64 = 1u64 << 63;
const JSDOC_SYNTHETIC_KEY_BITS: u64 = JSDOC_KEY_ID_GENERATOR_BIT | JSDOC_KEY_CLOSURE_PRIMITIVE_BIT;
const _: () = assert!((crate::jsdoc_info::Bit::LEGACY_NAMED_TS_EXPORT as u32) < 62);
// Synthetic high bit inside `PresenceSummary::names`: `Prop::TRAILING_COMMA` was set on a node.
const TRAILING_COMMA_BIT: u16 = 1 << 15;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PresenceSummary {
    tokens: [u64; 3],
    #[serde(
        serialize_with = "PresenceSummary::serialize_names",
        deserialize_with = "PresenceSummary::deserialize_names"
    )]
    names: u16,
    #[serde(
        serialize_with = "PresenceSummary::serialize_jsdoc_bits",
        deserialize_with = "PresenceSummary::deserialize_jsdoc_bits"
    )]
    jsdoc_bits: u64,
}
impl PresenceSummary {
    // Older snapshots did not track CLOSURE_DEFINES or trailing commas and left these bits zero.
    // On disk they denote absence, so loading an older snapshot conservatively enables the define
    // scan and the removal of trailing commas.
    const NAMES_WRITTEN_INVERTED: u16 = WatchedName::ClosureDefines.bit() | TRAILING_COMMA_BIT;

    fn serialize_names<S: serde::Serializer>(
        names: &u16,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.serialize_u16(names ^ Self::NAMES_WRITTEN_INVERTED)
    }
    fn deserialize_names<'de, D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> Result<u16, D::Error> {
        let names = <u16 as serde::Deserialize>::deserialize(deserializer)?;
        Ok(names ^ Self::NAMES_WRITTEN_INVERTED)
    }
    // Older snapshots did not track ID_GENERATOR / CLOSURE_PRIMITIVE_ID in `jsdoc_bits` and left
    // those high bits zero; XOR-encoding conservatively marks them present for older snapshots.
    fn serialize_jsdoc_bits<S: serde::Serializer>(
        bits: &u64,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.serialize_u64(bits ^ JSDOC_SYNTHETIC_KEY_BITS)
    }
    fn deserialize_jsdoc_bits<'de, D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> Result<u64, D::Error> {
        let bits = <u64 as serde::Deserialize>::deserialize(deserializer)?;
        Ok(bits ^ JSDOC_SYNTHETIC_KEY_BITS)
    }

    #[inline]
    fn note_token(&mut self, token: Token) {
        let t = token as usize;
        self.tokens[t >> 6] |= 1u64 << (t & 63);
    }
    #[inline]
    fn note_string(&mut self, s: &JsString) {
        self.names |= watched_name_bits(s);
    }
    #[inline]
    fn note_jsdoc(&mut self, info: &JSDocInfo) {
        self.jsdoc_bits |= info.property_bits();
        if info.is_any_id_generator() {
            self.jsdoc_bits |= JSDOC_KEY_ID_GENERATOR_BIT;
        }
        if info.has_closure_primitive_id() {
            self.jsdoc_bits |= JSDOC_KEY_CLOSURE_PRIMITIVE_BIT;
        }
    }
    fn merge(&mut self, other: &Self) {
        for (a, b) in self.tokens.iter_mut().zip(other.tokens) {
            *a |= b;
        }
        self.names |= other.names;
        self.jsdoc_bits |= other.jsdoc_bits;
    }
}
/// Position in one arena's syntax-change log. Independent readers can detect when a previous
/// reader drained changes, or when an embedding application replaced the entire arena.
#[derive(Default, Debug)]
pub struct AstChangeCursor {
    arena: Option<Arc<()>>,
    drain: u64,
}

#[derive(Default, Debug)]
pub struct Ast {
    /// Rust-only (performance divergence): per-node interned string handle (8 bytes/node, 8 nodes
    /// per 64-byte cache line) instead of a 32-byte `NodeData` array; property lists live in
    /// `props` and non-string payloads (`Number`, `BigInt`, `TemplateLiteralSubstring`) live
    /// sparsely in `other_kinds`.
    strings: Vec<Option<&'static JsString>>,
    props: Vec<Option<Arc<PropListItem>>>,
    other_kinds: crate::fast_hash::LookupMap<NodeId, OtherNodeKind>,
    has_owned_strings: bool,
    cold: Vec<NodeCold>,
    /// A missing suffix has no types or colors. Untyped compilations leave the vector empty.
    types: Vec<Option<NodeType>>,
    /// Rust-only (performance divergence): the colors of `types`, each color object once (see
    /// `NodeType`); entries are never removed while the arena lives.
    colors: Vec<Color>,
    /// The index of each color in `colors`, by the address of the color object (which `colors`
    /// keeps alive, so that no other color gets the same address), and the color found last.
    color_slots: crate::fast_hash::LookupMap<usize, u32>,
    last_color_slot: Option<(usize, u32)>,
    original_names: IndexSet<OriginalName>,
    /// Rust-only (performance divergence): per node, bit `p` is set when property `p` is present
    /// (inline or in `prop_list_head`), bits 57..58 pack `CONSTANT_VAR_FLAGS`, and bit 63 marks
    /// any spilled inline-eligible property stored in `prop_list_head`.
    prop_masks: Vec<u64>,
    /// Rust-only (performance divergence): lazily grown per-node `Prop::CHANGE_TIME` values,
    /// avoiding `Arc<PropListItem>` allocations on every AST edit during optimization loops.
    change_times: Vec<i32>,
    /// Rust-only (performance divergence): lazily grown per-node `Prop::SIDE_EFFECT_FLAGS` values
    /// (5-bit flags), avoiding `Arc<PropListItem>` allocations on call/new sites.
    side_effect_flags: Vec<u8>,
    /// Rust-only (performance divergence): per-node inline `Prop::SOURCE_FILE` index (`0` = absent
    /// or spilled in `props`; `id > 0` indexes `source_file_table[id as usize - 1]`). Leaves
    /// `Ast::props[i] == None` for ~95% of nodes and avoids millions of `Arc` refcount operations.
    source_files: Vec<u16>,
    source_file_table: Vec<Arc<dyn StaticSourceFile>>,
    links: Vec<NodeLinks>,
    /// Enabled on the first subtree size query so earlier child edits skip invalidation.
    tracking_subtree_sizes: bool,
    /// Rust-only (performance divergence): exact subtree sizes for nodes whose subtree has at
    /// least `NodeKindTag::SUBTREE_SIZE_MASK` (8191) nodes, keyed by sentinel `SUBTREE_SIZE_MASK`
    /// in `NodeLinks::subtree_size_and_kind`. Evicted in `invalidate_subtree_size`.
    large_subtree_sizes: crate::fast_hash::LookupMap<NodeId, u32>,
    pub(crate) implicit_template_bound: Option<Arc<JSTypeExpression>>,
    /// port: JSDocSerializer#placeholderType (a Java static holding nodes, so one per arena; the
    /// serialization code in closure-jscomp creates it on first use).
    pub jsdoc_serializer_placeholder_type: Option<Arc<JSTypeExpression>>,
    /// Rust-only: this arena parses one input apart from the compiler's arena (see
    /// `Ast::new_for_preparse`).
    pub(crate) preparse: bool,
    /// Rust-only: in a preparse arena, the node count when the parse first asked for the
    /// implicit template bound.
    pub(crate) preparse_bound_first_use: Option<u32>,
    /// Rust-only (performance divergence): in a preparse arena, node arena indices whose
    /// property list held a `NodeId` or `JSDocInfo` and therefore need remapping on append.
    preparse_node_prop_slots: Vec<u32>,
    /// Rust-only (performance divergence): whether `changed_nodes` is kept (see `track_changes`).
    tracking_changes: bool,
    /// Rust-only (performance divergence): whether in-place changes of node data beyond the four
    /// flags are recorded as flag changes too (see `track_data_changes`).
    tracking_data_changes: bool,
    change_log_id: Option<Arc<()>>,
    change_log_drain: u64,
    /// Lazily built by repeated syntax queries. Moving this arena also moves its index.
    /// The getter/setter and object-literal passes alternate their token selections.
    token_candidates: [Option<Box<TokenCandidates>>; 2],
    snapshot_watches: snapshot_watch::Watches,
    /// Rust-only (performance divergence): see `take_replaced_props`.
    replaced_props: Vec<Arc<PropListItem>>,
    /// Rust-only (performance divergence): the nodes whose children, token or string changed since
    /// the last `take_changed_nodes`, in order, without immediate repeats.
    changed_nodes: Vec<NodeId>,
    /// Rust-only (performance divergence): what has ever been in this arena (see
    /// `PresenceSummary`).
    presence: PresenceSummary,
    /// Rust-only (performance divergence): nodes whose `JSDOC_INFO`, `SIDE_EFFECT_FLAGS`,
    /// `IS_CONSTANT_NAME`, or `CONSTANT_VAR_FLAGS` changed since the last
    /// `take_changed_flag_nodes`, without immediate repeats.
    changed_flag_nodes: Vec<NodeId>,
}
impl Index<C> for Ast {
    type Output = NodeCold;
    #[inline]
    fn index(&self, n: C) -> &NodeCold {
        &self.cold[n.0.0.get() as usize - 1]
    }
}
impl IndexMut<C> for Ast {
    #[inline]
    fn index_mut(&mut self, n: C) -> &mut NodeCold {
        &mut self.cold[n.0.0.get() as usize - 1]
    }
}
impl Index<L> for Ast {
    type Output = NodeLinks;
    #[inline]
    fn index(&self, n: L) -> &NodeLinks {
        &self.links[n.0.0.get() as usize - 1]
    }
}
impl IndexMut<L> for Ast {
    #[inline]
    fn index_mut(&mut self, n: L) -> &mut NodeLinks {
        &mut self.links[n.0.0.get() as usize - 1]
    }
}
/// Rust-only (performance divergence): bitmask of node properties whose in-place mutation is
/// tracked per subtree via `Ast::changed_flag_nodes` for cross-round inlining caches.
const TRACKED_FLAG_PROPS_MASK: u64 = (1u64 << (Prop::JSDOC_INFO as u8))
    | (1u64 << (Prop::SIDE_EFFECT_FLAGS as u8))
    | (1u64 << (Prop::IS_CONSTANT_NAME as u8))
    | (1u64 << (Prop::CONSTANT_VAR_FLAGS as u8));
/// Rust-only (performance divergence): the node properties whose in-place changes
/// `Ast::track_data_changes` leaves unrecorded: the change tracker's own bookkeeping
/// (`CHANGE_TIME`, `DELETED`), where a node comes from (`SOURCE_FILE`, `INPUT_ID`), comments, and a
/// script's `FEATURE_SET` (its one reader, `PeepholeOptimizationsPass`, keys it apart).
const UNTRACKED_DATA_PROPS_MASK: u64 = (1u64 << (Prop::CHANGE_TIME as u8))
    | (1u64 << (Prop::DELETED as u8))
    | (1u64 << (Prop::SOURCE_FILE as u8))
    | (1u64 << (Prop::INPUT_ID as u8))
    | (1u64 << (Prop::NON_JSDOC_COMMENT as u8))
    | (1u64 << (Prop::TRAILING_NON_JSDOC_COMMENT as u8))
    | (1u64 << (Prop::FEATURE_SET as u8))
    | (1u64 << (Prop::SCRIPT_JSDOC_TAGS as u8));

impl Ast {
    pub fn new() -> Self {
        Self::default()
    }

    /// Rust-only (performance divergence): moves nodes whose `JSDOC_INFO`, `SIDE_EFFECT_FLAGS`,
    /// `IS_CONSTANT_NAME`, or `CONSTANT_VAR_FLAGS` changed since the last call to the end of
    /// `into`.
    pub fn take_changed_flag_nodes(&mut self, into: &mut Vec<NodeId>) {
        if !self.changed_flag_nodes.is_empty() {
            if into.is_empty() {
                std::mem::swap(into, &mut self.changed_flag_nodes);
            } else {
                into.append(&mut self.changed_flag_nodes);
            }
        }
    }

    #[inline]
    fn record_flag_change(&mut self, n: NodeId) {
        if self.tracking_changes && self.changed_flag_nodes.last() != Some(&n) {
            self.changed_flag_nodes.push(n);
        }
    }

    /// Rust-only (performance divergence): from now on, also records as flag changes
    /// (`take_changed_flag_nodes`) every in-place change of a node's other data: its number or
    /// bigint, its color or type, and every property except those in `UNTRACKED_DATA_PROPS_MASK`.
    /// A number, bigint, color or type of a node without a parent that can only be an expression
    /// is left out: such a node is in no statement, and attaching it records its new parent.
    /// Together with the structural log, the stamps of a statement then change whenever anything a
    /// reader of its subtree can see changes (`PeepholeOptimizationsPass`). Implies
    /// `track_changes`.
    pub fn track_data_changes(&mut self) {
        self.tracking_changes = true;
        self.tracking_data_changes = true;
    }

    /// The properties besides the four flags whose changes are recorded as flag changes: none, or
    /// after `track_data_changes` all but `UNTRACKED_DATA_PROPS_MASK`. Derived from the flag
    /// rather than kept in a field: a field that made `Ast` larger cost about 4 MB of peak
    /// memory in the release build (measured on a two-line compile).
    #[inline]
    fn data_props_mask(&self) -> u64 {
        !UNTRACKED_DATA_PROPS_MASK & u64::from(self.tracking_data_changes).wrapping_neg()
    }

    /// `track_data_changes`: records that data of `n` changed.
    #[cold]
    #[inline(never)]
    fn record_data_change_now(&mut self, n: NodeId) {
        if self[L(n)].parent.is_some()
            || !crate::ir::IR::may_be_expression(self, n)
            || crate::ir::IR::may_be_statement(self, n)
        {
            self.record_flag_change(n);
        }
    }

    /// `track_data_changes`: records that the type or color of `node` changes to `value` (the
    /// public setters call it; a clone's copy goes to a new node).
    #[inline]
    fn note_node_type_change(&mut self, node: NodeId, value: Option<NodeType>) {
        if self.tracking_data_changes && self.node_type_slot(node) != value {
            self.record_data_change_now(node);
        }
    }

    #[inline]
    fn note_payload_mut(&mut self, node: NodeId) {
        self.snapshot_watches
            .change(node, snapshot_watch::STRUCTURE);
    }

    fn install_kind(&mut self, node: NodeId, kind: NodeKind) {
        let slot = node.arena_index();
        match kind {
            NodeKind::Node => {
                self.links[slot].set_kind_tag(NodeKindTag::Node);
                self.strings[slot] = None;
            }
            NodeKind::Number { number } => {
                self.strings[slot] = None;
                if self.links[slot].first.is_none()
                    && let Some(small) = try_inline_number(number)
                {
                    self.links[slot].subtree_size_and_kind = NodeLinks::pack_inline_number(small);
                } else {
                    self.links[slot].set_kind_tag(NodeKindTag::Number);
                    self.other_kinds.insert(node, OtherNodeKind::Number(number));
                }
            }
            NodeKind::BigInt { bigint } => {
                self.links[slot].set_kind_tag(NodeKindTag::BigInt);
                self.strings[slot] = None;
                self.other_kinds.insert(node, OtherNodeKind::BigInt(bigint));
            }
            NodeKind::String { str } => {
                if let Some(static_s) = str.as_static_ref() {
                    self.links[slot].set_kind_tag(NodeKindTag::String);
                    self.strings[slot] = Some(static_s);
                } else {
                    self.links[slot].set_kind_tag(NodeKindTag::OwnedString);
                    self.strings[slot] = None;
                    self.has_owned_strings = true;
                    self.other_kinds
                        .insert(node, OtherNodeKind::OwnedString(Box::new(str)));
                }
            }
            NodeKind::TemplateLiteralSubstring(strings) => {
                self.links[slot].set_kind_tag(NodeKindTag::TemplateLiteralSubstring);
                self.strings[slot] = None;
                self.other_kinds
                    .insert(node, OtherNodeKind::TemplateLiteralSubstring(strings));
            }
        }
    }

    #[inline]
    fn original_name_id(&mut self, name: OriginalName) -> OriginalNameId {
        if let Some(pool_id) = name.0.interned_pool_id() {
            return OriginalNameId::from_interned_pool_id(pool_id);
        }
        self.original_name_id_shared(name)
    }

    #[cold]
    #[inline(never)]
    fn original_name_id_shared(&mut self, name: OriginalName) -> OriginalNameId {
        let (index, _) = self.original_names.insert_full(name);
        let raw = u32::try_from(index + 1).expect("Too many original names");
        assert!(raw < ORIGINAL_NAME_INTERNED_BIT, "Too many original names");
        OriginalNameId(NonZeroU32::new(raw).unwrap())
    }

    #[inline]
    fn original_name(&self, id: OriginalNameId) -> &JsString {
        if id.is_interned() {
            JsString::from_interned_id_ref(id.interned_pool_id())
        } else {
            &self.original_names[id.index()].0
        }
    }

    #[inline]
    fn node_type_slot(&self, node: NodeId) -> Option<NodeType> {
        let index = node.arena_index();
        match self.types.get(index) {
            Some(ty) => *ty,
            None => {
                assert!(index < self.links.len());
                None
            }
        }
    }

    #[inline]
    fn node_type(&self, node: NodeId) -> Option<NodeTypeRef<'_>> {
        self.node_type_slot(node).map(|ty| match ty {
            NodeType::JSType(t) => NodeTypeRef::JSType(t),
            NodeType::Color(slot) => NodeTypeRef::Color(&self.colors[slot as usize]),
        })
    }

    /// Rust-only: the index of `color` in `colors`, added when it is new (see `NodeType`).
    #[inline]
    fn color_slot(&mut self, color: &Color) -> u32 {
        let address = color.address();
        match self.last_color_slot {
            Some((last, slot)) if last == address => slot,
            _ => self.color_slot_slow(color, address),
        }
    }

    /// Rust-only (performance divergence): the slot of `color` in the node color table, which
    /// `NodeId::set_color_ref` stores for a node (the color is added on first use).
    pub fn color_slot_of(&mut self, color: &Color) -> u32 {
        self.color_slot(color)
    }

    fn color_slot_slow(&mut self, color: &Color, address: usize) -> u32 {
        let next = self.colors.len();
        let slot = *self
            .color_slots
            .entry(address)
            .or_insert_with(|| u32::try_from(next).expect("fewer than 2^32 node colors"));
        if slot as usize == next {
            self.colors.push(color.clone());
        }
        self.last_color_slot = Some((address, slot));
        slot
    }

    #[inline]
    fn set_node_type(&mut self, node: NodeId, value: Option<NodeType>) {
        let index = node.arena_index();
        if let Some(slot) = self.types.get_mut(index) {
            *slot = value;
        } else if value.is_some() {
            assert!(index < self.links.len());
            if self.types.capacity() == 0 {
                Self::reserve_lazy_column(&mut self.types, self.links.capacity());
            }
            self.types.resize_with(index + 1, || None);
            self.types[index] = value;
        }
    }

    /// Rust-only, not in Java (performance divergence): from now on, records every node whose list
    /// of children, token or string changes (`take_changed_nodes`), so that what was computed from
    /// a part of the tree (the compiler's reused syntactic scopes) is known to be stale whether or
    /// not the change was reported to the compiler.
    pub fn track_changes(&mut self) {
        self.tracking_changes = true;
    }
    /// Whether callers are collecting the parser's individual node mutations.
    pub fn is_tracking_changes(&self) -> bool {
        self.tracking_changes
    }
    /// Rust-only (performance divergence): moves the nodes recorded since the last call to the end
    /// of `into`.
    pub fn take_changed_nodes(&mut self, into: &mut Vec<NodeId>) {
        if !self.changed_nodes.is_empty() {
            self.change_log_drain = self.change_log_drain.checked_add(1).unwrap();
            // Rust-only (performance divergence): let the scope cache exchange
            // its empty scratch buffer for the log instead of copying each ID.
            if into.is_empty() {
                std::mem::swap(into, &mut self.changed_nodes);
            } else {
                into.append(&mut self.changed_nodes);
            }
        }
    }

    /// Rust-only (performance divergence): whether `take_changes_since(cursor, ..)` would drain
    /// nothing and return true, and `take_changed_flag_nodes` would drain nothing: no edit was
    /// recorded since, and `cursor` saw every drain of this arena.
    #[inline]
    pub fn no_changes_since(&self, cursor: &AstChangeCursor) -> bool {
        self.changed_nodes.is_empty()
            && self.changed_flag_nodes.is_empty()
            && cursor.drain == self.change_log_drain
            && matches!(
                (&cursor.arena, &self.change_log_id),
                (Some(seen), Some(id)) if Arc::ptr_eq(seen, id)
            )
    }
    /// Drains recorded edits and returns whether `cursor` had seen every preceding drain in
    /// this arena. A consumer must discard its old analyses when this returns false.
    pub fn take_changes_since(
        &mut self,
        cursor: &mut AstChangeCursor,
        into: &mut Vec<NodeId>,
    ) -> bool {
        let id = self.change_log_id.get_or_insert_with(|| Arc::new(()));
        let same_arena = cursor
            .arena
            .as_ref()
            .is_some_and(|previous| Arc::ptr_eq(previous, id));
        if !same_arena {
            cursor.arena = Some(Arc::clone(id));
        }
        let continuous = same_arena && cursor.drain == self.change_log_drain;
        self.take_changed_nodes(into);
        cursor.drain = self.change_log_drain;
        continuous
    }
    /// Rust-only (performance divergence): records that the children, token or string of `n`
    /// changed.
    #[inline]
    fn note_changed(&mut self, n: NodeId) {
        self.snapshot_watches.change(n, snapshot_watch::STRUCTURE);
        self.record_scope_change(n);
    }

    #[inline]
    fn record_scope_change(&mut self, n: NodeId) {
        if self.tracking_changes && self.changed_nodes.last() != Some(&n) {
            self.changed_nodes.push(n);
        }
    }
    /// Rust-only: allocates a fresh `source_file_table` slot (`1..=u16::MAX`), preserving Java's
    /// distinct `PropListItem` identity per `setStaticSourceFile` call for memory-guarantee tests.
    /// Returns `None` if the table is full (callers spill into `props`).
    #[inline]
    pub(crate) fn alloc_source_file_id(&mut self, file: Arc<dyn StaticSourceFile>) -> Option<u16> {
        if self.source_file_table.len() >= u16::MAX as usize {
            return None;
        }
        self.source_file_table.push(file);
        Some(self.source_file_table.len() as u16)
    }

    #[inline]
    pub(crate) fn inline_source_file(&self, slot: usize) -> Option<&Arc<dyn StaticSourceFile>> {
        let id = self.source_files[slot];
        if id == 0 {
            None
        } else {
            Some(&self.source_file_table[usize::from(id) - 1])
        }
    }

    /// Rust-only: replaces `prop_list_head` of `n` while preserving any inline properties stored
    /// in `prop_masks`, `source_files`, `change_times`, or `side_effect_flags`.
    fn set_prop_list_preserving_inline(&mut self, n: NodeId, head: Option<Arc<PropListItem>>) {
        let (list_mask, jsdoc, refers_to_nodes) = prop_list_summary(head.as_ref());
        let slot = n.arena_index();
        if self.preparse && refers_to_nodes {
            let slot_u32 = slot as u32;
            if self.preparse_node_prop_slots.last() != Some(&slot_u32) {
                self.preparse_node_prop_slots.push(slot_u32);
            }
        }
        let old = self.prop_masks[slot];
        let keep_inline = old & (INLINE_PROPS_MASK | PROP_MASK_CONST_BITS);
        let spilled = if list_mask & INLINE_PROPS_MASK != 0 {
            PROP_MASK_SPILLED_INLINE
        } else {
            0
        };
        self.prop_masks[slot] = keep_inline | list_mask | spilled;
        if let Some(info) = jsdoc {
            self.presence.note_jsdoc(info);
        }
        self.props[slot] = head;
    }
    /// Rust-only: replaces ALL properties of `n` (both list and inline) from `head`.
    fn set_props_replacing_all(&mut self, n: NodeId, head: Option<Arc<PropListItem>>) {
        let (list_mask, jsdoc, refers_to_nodes) = prop_list_summary(head.as_ref());
        let slot = n.arena_index();
        if self.preparse && refers_to_nodes {
            let slot_u32 = slot as u32;
            if self.preparse_node_prop_slots.last() != Some(&slot_u32) {
                self.preparse_node_prop_slots.push(slot_u32);
            }
        }
        if slot < self.change_times.len() {
            self.change_times[slot] = 0;
        }
        if slot < self.side_effect_flags.len() {
            self.side_effect_flags[slot] = 0;
        }
        self.source_files[slot] = 0;
        let spilled = if list_mask & INLINE_PROPS_MASK != 0 {
            PROP_MASK_SPILLED_INLINE
        } else {
            0
        };
        self.prop_masks[slot] = list_mask | spilled;
        if let Some(info) = jsdoc {
            self.presence.note_jsdoc(info);
        }
        self.props[slot] = head;
    }
    /// Rust-only test helper: swaps raw node payloads (props, string, kind tag, sparse kind)
    /// between two arenas without updating `PresenceSummary`, mirroring raw `NodeData` replacement
    /// for snapshot recovery and cache invalidation tests.
    pub fn swap_node_payload_for_testing(&mut self, a: NodeId, other: &mut Ast, b: NodeId) {
        let sa = a.arena_index();
        let sb = b.arena_index();
        assert!(sa < self.links.len(), "index out of bounds");
        assert!(sb < other.links.len(), "index out of bounds");
        self.record_scope_change(a);
        other.record_scope_change(b);
        self.note_payload_mut(a);
        other.note_payload_mut(b);
        std::mem::swap(&mut self.props[sa], &mut other.props[sb]);
        std::mem::swap(&mut self.strings[sa], &mut other.strings[sb]);
        let ta = self.links[sa].kind_tag();
        let tb = other.links[sb].kind_tag();
        if ta == NodeKindTag::InlineNumber {
            self.spill_inline_number(a);
        }
        if tb == NodeKindTag::InlineNumber {
            other.spill_inline_number(b);
        }
        let ta = self.links[sa].kind_tag();
        let tb = other.links[sb].kind_tag();
        self.links[sa].set_kind_tag(tb);
        other.links[sb].set_kind_tag(ta);
        let oa = self.other_kinds.remove(&a);
        let ob = other.other_kinds.remove(&b);
        if let Some(v) = ob {
            if matches!(v, OtherNodeKind::OwnedString(_)) {
                self.has_owned_strings = true;
            }
            self.other_kinds.insert(a, v);
        }
        if let Some(v) = oa {
            if matches!(v, OtherNodeKind::OwnedString(_)) {
                other.has_owned_strings = true;
            }
            other.other_kinds.insert(b, v);
        }
    }
    /// Rust-only: takes `prop_list_head` of `n` without clearing inline properties.
    fn take_prop_list(&mut self, n: NodeId) -> Option<Arc<PropListItem>> {
        let slot = n.arena_index();
        let old = self.prop_masks[slot];
        self.prop_masks[slot] = old & (INLINE_PROPS_MASK | PROP_MASK_CONST_BITS);
        self.props[slot].take()
    }
    #[inline]
    pub(crate) fn set_inline_change_time(&mut self, slot: usize, value: i32) {
        if value != 0 {
            if slot >= self.change_times.len() {
                if self.change_times.capacity() == 0 {
                    Self::reserve_lazy_column(&mut self.change_times, self.links.capacity());
                }
                self.change_times.resize(slot + 1, 0);
            }
            self.change_times[slot] = value;
        } else if slot < self.change_times.len() {
            self.change_times[slot] = 0;
        }
    }
    #[inline]
    pub(crate) fn set_inline_side_effect_flags(&mut self, slot: usize, value: u8) {
        if value != 0 {
            if slot >= self.side_effect_flags.len() {
                if self.side_effect_flags.capacity() == 0 {
                    Self::reserve_lazy_column(&mut self.side_effect_flags, self.links.capacity());
                }
                self.side_effect_flags.resize(slot + 1, 0);
            }
            self.side_effect_flags[slot] = value;
        } else if slot < self.side_effect_flags.len() {
            self.side_effect_flags[slot] = 0;
        }
    }
    /// Rust-only: appends `tail` at the end of `head` (preserving item order).
    pub(crate) fn chain_prop_tail(
        head: Option<&Arc<PropListItem>>,
        tail: Arc<PropListItem>,
    ) -> Arc<PropListItem> {
        let Some(head) = head else {
            return tail;
        };
        let mut items = Vec::new();
        let mut cur = Some(head.as_ref());
        while let Some(item) = cur {
            items.push(item);
            cur = item.next.as_deref();
        }
        let mut out = tail;
        for item in items.into_iter().rev() {
            out = item.chain(Some(out));
        }
        out
    }
    /// Rust-only: materializes any inline properties on `n` onto `prop_list_head` for snapshot
    /// capture or testing. Returns the original `prop_list_head` without allocation when no
    /// inline props exist.
    pub(crate) fn materialize_full_prop_list(&self, n: NodeId) -> Option<Arc<PropListItem>> {
        let slot = n.arena_index();
        let mask = self.prop_masks[slot];
        let mut head = self.props[slot].clone();
        let inline_candidates = mask & INLINE_PROPS_MASK;
        if inline_candidates == 0 {
            return head;
        }
        let mut list_mask = 0u64;
        if mask & PROP_MASK_SPILLED_INLINE != 0 {
            let mut x = head.as_deref();
            while let Some(item) = x {
                list_mask |= 1u64 << item.prop_type;
                x = item.next.as_deref();
            }
        }
        if (inline_candidates & !list_mask) & SOURCE_FILE_BIT != 0
            && let Some(file) = self.inline_source_file(slot)
        {
            let tail = PropListItem::object(
                Prop::SOURCE_FILE as u8,
                ObjectProp::StaticSourceFile(Arc::clone(file)),
                None,
            );
            head = Some(Self::chain_prop_tail(head.as_ref(), tail));
        }
        let mut bits = (inline_candidates & INLINE_INT_PROPS_MASK) & !list_mask;
        while bits != 0 {
            let p = bits.trailing_zeros() as u8;
            bits &= bits - 1;
            let prop = Prop::VALUES[p as usize];
            let val = n.get_int_prop(self, prop);
            if val != 0 {
                head = Some(PropListItem::int(p, val, head));
            }
        }
        head
    }
    /// Rust-only, not in Java (performance divergence): an arena in which a worker thread parses
    /// one input (Java parses into the one shared object graph). `append_preparsed` then moves the
    /// result into the compiler's arena with exactly the node ids, and the same object sharing,
    /// that parsing directly into that arena at that point would have produced. The one piece of
    /// arena state a parse reads is the lazily created implicit template bound (Java's
    /// `JSTypeExpression.IMPLICIT_TEMPLATE_BOUND`); a preparse arena hands out a placeholder for
    /// it and records when it was first asked for, so that the append can create the real one at
    /// the same point if the target arena does not have it yet.
    pub fn new_for_preparse() -> Self {
        Self {
            implicit_template_bound: Some(Arc::new(JSTypeExpression::new(
                NodeId(NonZeroU32::MAX),
                crate::js_type_expression::IMPLICIT_TEMPLATE_BOUND_SOURCE,
            ))),
            preparse: true,
            ..Self::default()
        }
    }
    /// Reads the slots that have held one of the requested tokens since this scan first ran.
    /// The result includes detached and subsequently retagged nodes. The caller checks the
    /// current token and its place in the tree; no pass change notifications are needed.
    pub fn with_token_candidates<R>(
        &mut self,
        tokens: &'static [Token],
        read: impl FnOnce(&Ast, &[NodeId]) -> R,
    ) -> R {
        if self.token_candidates[0]
            .as_ref()
            .is_none_or(|index| index.tokens != tokens)
        {
            self.token_candidates.swap(0, 1);
            if self.token_candidates[0]
                .as_ref()
                .is_none_or(|index| index.tokens != tokens)
            {
                self.token_candidates[0] = Some(Box::new(TokenCandidates::new(tokens)));
            }
        }
        let index = self.token_candidates[0].as_mut().unwrap();
        index.present.resize(self.links.len().div_ceil(64), 0);
        for (slot, link) in self.links.iter().enumerate().skip(index.scanned) {
            if index.includes[link.token as usize] {
                index.present[slot / 64] |= 1u64 << (slot % 64);
                index
                    .nodes
                    .push(NodeId(NonZeroU32::new(slot as u32 + 1).unwrap()));
            }
        }
        index.scanned = self.links.len();
        read(self, &self.token_candidates[0].as_ref().unwrap().nodes)
    }

    /// Count exactly the nodes reachable from this root. The optimizer compares the
    /// result over several rounds that leave most of the tree intact.
    pub fn cached_subtree_size(&mut self, root: NodeId) -> i32 {
        static MODE: std::sync::OnceLock<SubtreeCacheMode> = std::sync::OnceLock::new();
        let mode = *MODE.get_or_init(|| {
            match std::env::var("CLOSURE_RS_LARGE_SUBTREE_CACHE")
                .ok()
                .as_deref()
                .map(str::to_ascii_lowercase)
                .as_deref()
            {
                Some("off" | "0" | "false") => SubtreeCacheMode::Off,
                Some("verify") => SubtreeCacheMode::Verify,
                _ => SubtreeCacheMode::On,
            }
        });
        self.cached_subtree_size_in_mode(root, mode)
    }

    fn cached_subtree_size_in_mode(&mut self, root: NodeId, mode: SubtreeCacheMode) -> i32 {
        fn parallel_threads(work_items: usize) -> usize {
            static ENABLED_CPUS: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
            let cpus = *ENABLED_CPUS.get_or_init(|| {
                if matches!(
                    std::env::var("CLOSURE_RS_PARALLEL")
                        .ok()
                        .as_deref()
                        .map(str::to_ascii_lowercase)
                        .as_deref(),
                    Some("0" | "off" | "false")
                ) {
                    return 1;
                }
                crate::helper_threads::available_cpus().min(8)
            });
            cpus.min(work_items)
        }
        fn count_legacy(links: &mut [NodeLinks], node: NodeId) -> u32 {
            let index = node.arena_index();
            if links[index].kind_tag() == NodeKindTag::InlineNumber {
                debug_assert!(links[index].first.is_none());
                return 1;
            }
            let cached = links[index].subtree_size();
            if cached != 0 && cached != NodeKindTag::SUBTREE_SIZE_MASK {
                return u32::from(cached);
            }
            let mut total = 1u32;
            let mut child = links[index].first;
            while let Some(c) = child {
                total = total.wrapping_add(count_legacy(links, c));
                child = links[c.arena_index()].next;
            }
            let clamped = if total < u32::from(NodeKindTag::SUBTREE_SIZE_MASK) {
                total as u16
            } else {
                NodeKindTag::SUBTREE_SIZE_MASK
            };
            links[index].set_subtree_size(clamped, u8::MAX);
            total
        }
        fn count_uncapped(
            links: &mut [NodeLinks],
            large: &mut crate::fast_hash::LookupMap<NodeId, u32>,
            node: NodeId,
        ) -> (u32, u8) {
            let index = node.arena_index();
            let Some(first) = links[index].first else {
                return (1, SubtreeTokens::of(links[index].token));
            };
            let cached = links[index].subtree_size();
            if cached != 0 {
                if cached != NodeKindTag::SUBTREE_SIZE_MASK {
                    return (u32::from(cached), links[index].subtree_tokens.0);
                }
                if let Some(&exact) = large.get(&node) {
                    return (exact, links[index].subtree_tokens.0);
                }
            }
            let mut total = 1u32;
            let mut tokens = SubtreeTokens::of(links[index].token);
            let mut child = Some(first);
            while let Some(c) = child {
                let link = &links[c.arena_index()];
                child = link.next;
                if link.first.is_none() {
                    total = total.wrapping_add(1);
                    tokens |= SubtreeTokens::of(link.token);
                } else {
                    let (count, groups) = count_uncapped(links, large, c);
                    total = total.wrapping_add(count);
                    tokens |= groups;
                }
            }
            let clamped = if total < u32::from(NodeKindTag::SUBTREE_SIZE_MASK) {
                total as u16
            } else {
                large.insert(node, total);
                NodeKindTag::SUBTREE_SIZE_MASK
            };
            links[index].set_subtree_size(clamped, tokens);
            (total, tokens)
        }
        // Rust-only (performance divergence): keep the current frame in local variables.
        // Only suspended parents need stack space, reused across scripts by each worker.
        struct SizeFrame {
            node: NodeId,
            next_child: Option<NodeId>,
            total: u32,
            tokens: u8,
        }
        impl SizeFrame {
            fn new(node: NodeId, first: NodeId, token: Token) -> Self {
                Self {
                    node,
                    next_child: Some(first),
                    total: 1,
                    tokens: SubtreeTokens::of(token),
                }
            }
        }
        fn count_script_readonly(
            links: &[NodeLinks],
            existing_large: &crate::fast_hash::LookupMap<NodeId, u32>,
            script: NodeId,
            stack: &mut Vec<SizeFrame>,
            small_out: &mut Vec<(u32, u16, u8)>,
            large_out: &mut Vec<(NodeId, u32)>,
        ) -> u32 {
            let idx = script.arena_index();
            let Some(first) = links[idx].first else {
                return 1;
            };
            let cached = links[idx].subtree_size();
            if cached != 0 {
                if cached != NodeKindTag::SUBTREE_SIZE_MASK {
                    return u32::from(cached);
                }
                if let Some(&exact) = existing_large.get(&script) {
                    return exact;
                }
            }
            debug_assert!(stack.is_empty());
            let mut top = SizeFrame::new(script, first, links[idx].token);
            loop {
                if let Some(child) = top.next_child {
                    let c_idx = child.arena_index();
                    let c_link = &links[c_idx];
                    top.next_child = c_link.next;
                    let Some(c_first) = c_link.first else {
                        top.total = top.total.wrapping_add(1);
                        top.tokens |= SubtreeTokens::of(c_link.token);
                        continue;
                    };
                    let c_cached = c_link.subtree_size();
                    if c_cached != 0 {
                        if c_cached != NodeKindTag::SUBTREE_SIZE_MASK {
                            top.total = top.total.wrapping_add(u32::from(c_cached));
                            top.tokens |= c_link.subtree_tokens.0;
                            continue;
                        }
                        if let Some(&exact) = existing_large.get(&child) {
                            top.total = top.total.wrapping_add(exact);
                            top.tokens |= c_link.subtree_tokens.0;
                            continue;
                        }
                    }
                    stack.push(top);
                    top = SizeFrame::new(child, c_first, c_link.token);
                } else {
                    let SizeFrame {
                        node,
                        total,
                        tokens,
                        ..
                    } = top;
                    let clamped = if total < u32::from(NodeKindTag::SUBTREE_SIZE_MASK) {
                        total as u16
                    } else {
                        large_out.push((node, total));
                        NodeKindTag::SUBTREE_SIZE_MASK
                    };
                    small_out.push((node.arena_index() as u32, clamped, tokens));
                    if let Some(parent) = stack.pop() {
                        top = parent;
                        top.total = top.total.wrapping_add(total);
                        top.tokens |= tokens;
                    } else {
                        return total;
                    }
                }
            }
        }
        fn verify_subtree_sizes(
            links: &[NodeLinks],
            large: &crate::fast_hash::LookupMap<NodeId, u32>,
            node: NodeId,
        ) -> (u32, u8) {
            let index = node.arena_index();
            if links[index].kind_tag() == NodeKindTag::InlineNumber {
                assert!(
                    links[index].first.is_none(),
                    "inline number node {node:?} unexpectedly has children"
                );
                assert!(
                    !large.contains_key(&node),
                    "inline number node {node:?} present in large_subtree_sizes"
                );
                return (1, SubtreeTokens::of(links[index].token));
            }
            let cached = links[index].subtree_size();
            let Some(first) = links[index].first else {
                assert_eq!(
                    cached, 0,
                    "leaf node {node:?} unexpectedly cached subtree size {cached}"
                );
                assert!(
                    !large.contains_key(&node),
                    "leaf node {node:?} present in large_subtree_sizes"
                );
                return (1, SubtreeTokens::of(links[index].token));
            };
            let mut total = 1u32;
            let mut tokens = SubtreeTokens::of(links[index].token);
            let mut child = Some(first);
            while let Some(c) = child {
                let (count, groups) = verify_subtree_sizes(links, large, c);
                total = total.wrapping_add(count);
                tokens |= groups;
                child = links[c.arena_index()].next;
            }
            if total < u32::from(NodeKindTag::SUBTREE_SIZE_MASK) {
                assert_eq!(
                    u32::from(cached),
                    total,
                    "cached subtree size mismatch at {node:?}"
                );
                assert!(
                    !large.contains_key(&node),
                    "small node {node:?} present in large_subtree_sizes"
                );
            } else {
                assert_eq!(
                    cached,
                    NodeKindTag::SUBTREE_SIZE_MASK,
                    "large node {node:?} missing SUBTREE_SIZE_MASK sentinel"
                );
                assert_eq!(
                    large.get(&node).copied(),
                    Some(total),
                    "large_subtree_sizes mismatch at {node:?}"
                );
            }
            assert_eq!(
                links[index].subtree_tokens.0, tokens,
                "subtree token mismatch at {node:?}"
            );
            (total, tokens)
        }

        self.tracking_subtree_sizes = true;
        if mode == SubtreeCacheMode::Off {
            return count_legacy(&mut self.links, root) as i32;
        }
        let root_idx = root.arena_index();
        let root_link = self.links[root_idx];
        let total = if root_link.first.is_none() {
            1
        } else {
            let root_cached = root_link.subtree_size();
            if root_cached != 0 && root_cached != NodeKindTag::SUBTREE_SIZE_MASK {
                u32::from(root_cached)
            } else if root_cached == NodeKindTag::SUBTREE_SIZE_MASK
                && let Some(&exact) = self.large_subtree_sizes.get(&root)
            {
                exact
            } else {
                // Parallel cold sizing for large multi-script `js_root` (`>= 4` scripts and
                // `>= 50_000` user-code nodes). Small jobs never spawn threads.
                let extern_nodes = self
                    .snapshot_watches
                    .ranges
                    .last()
                    .map_or(0, |r| r.end as usize);
                let user_nodes = self.links.len().saturating_sub(extern_nodes);
                let mut did_parallel = false;
                let mut parallel_total = 0u32;
                if root_link.token == Token::ROOT && user_nodes >= 50_000 {
                    let mut all_children = Vec::new();
                    let mut uncached_children = Vec::new();
                    let mut uncached_chars = 0usize;
                    let mut child = root_link.first;
                    while let Some(c) = child {
                        all_children.push(c);
                        let c_idx = c.arena_index();
                        let c_link = self.links[c_idx];
                        if c_link.first.is_some() && c_link.subtree_size() == 0 {
                            uncached_children.push(c);
                            uncached_chars = uncached_chars
                                .saturating_add(self.cold[c_idx].length.max(0) as usize);
                        }
                        child = c_link.next;
                    }
                    let enough_work = uncached_children.len() >= 4
                        && (uncached_children.len() == all_children.len()
                            || uncached_chars >= 250_000);
                    let threads = if enough_work {
                        parallel_threads(uncached_children.len())
                    } else {
                        1
                    };
                    if threads >= 2 {
                        let links_ref: &[NodeLinks] = &self.links;
                        let large_ref = &self.large_subtree_sizes;
                        let scripts_ref: &[NodeId] = &uncached_children;
                        let next_idx = std::sync::atomic::AtomicUsize::new(0);
                        type ScriptSizeBatch = (Vec<(u32, u16, u8)>, Vec<(NodeId, u32)>);
                        let results: Vec<ScriptSizeBatch> = crate::helper_threads::run_on_threads(
                            threads,
                            std::thread::Builder::new,
                            || {
                                let mut stack = Vec::new();
                                let mut small_out = Vec::new();
                                let mut large_out = Vec::new();
                                loop {
                                    let i =
                                        next_idx.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                                    if i >= scripts_ref.len() {
                                        break;
                                    }
                                    count_script_readonly(
                                        links_ref,
                                        large_ref,
                                        scripts_ref[i],
                                        &mut stack,
                                        &mut small_out,
                                        &mut large_out,
                                    );
                                }
                                (small_out, large_out)
                            },
                        );
                        for (small_out, large_out) in results {
                            for (idx, clamped, tokens) in small_out {
                                self.links[idx as usize].set_subtree_size(clamped, tokens);
                            }
                            if !large_out.is_empty() {
                                self.large_subtree_sizes.reserve(large_out.len());
                                for (node, exact) in large_out {
                                    self.large_subtree_sizes.insert(node, exact);
                                }
                            }
                        }
                        let mut sum = 1u32;
                        let mut tokens = SubtreeTokens::of(root_link.token);
                        for c in all_children {
                            let (c_val, groups) =
                                count_uncapped(&mut self.links, &mut self.large_subtree_sizes, c);
                            sum = sum.wrapping_add(c_val);
                            tokens |= groups;
                        }
                        let clamped = if sum < u32::from(NodeKindTag::SUBTREE_SIZE_MASK) {
                            sum as u16
                        } else {
                            self.large_subtree_sizes.insert(root, sum);
                            NodeKindTag::SUBTREE_SIZE_MASK
                        };
                        self.links[root_idx].set_subtree_size(clamped, tokens);
                        parallel_total = sum;
                        did_parallel = true;
                    }
                }
                if did_parallel {
                    parallel_total
                } else {
                    count_uncapped(&mut self.links, &mut self.large_subtree_sizes, root).0
                }
            }
        };
        if mode == SubtreeCacheMode::Verify {
            let (expected, _) = verify_subtree_sizes(&self.links, &self.large_subtree_sizes, root);
            assert_eq!(total, expected, "cached_subtree_size verify mismatch");
        }
        total as i32
    }

    #[cold]
    #[inline(never)]
    fn spill_inline_number(&mut self, node: NodeId) {
        let slot = node.arena_index();
        let val = f64::from(self.links[slot].inline_number_value());
        self.links[slot].subtree_size_and_kind = NodeLinks::pack_kind(NodeKindTag::Number);
        self.other_kinds.insert(node, OtherNodeKind::Number(val));
    }

    #[inline]
    fn invalidate_subtree_size(&mut self, node: NodeId) {
        if self.tracking_subtree_sizes {
            let link = &mut self.links[node.arena_index()];
            if link.kind_tag() != NodeKindTag::InlineNumber {
                let prev = link.subtree_size();
                if prev != 0 {
                    if prev == NodeKindTag::SUBTREE_SIZE_MASK {
                        self.large_subtree_sizes.remove(&node);
                    }
                    link.set_subtree_size(0, u8::MAX);
                }
            }
            let mut current = link.parent;
            while let Some(n) = current {
                let link = &mut self.links[n.arena_index()];
                if link.kind_tag() == NodeKindTag::InlineNumber {
                    current = link.parent;
                    continue;
                }
                let prev = link.subtree_size();
                if prev == 0 {
                    break;
                }
                if prev == NodeKindTag::SUBTREE_SIZE_MASK {
                    self.large_subtree_sizes.remove(&n);
                }
                link.set_subtree_size(0, u8::MAX);
                current = link.parent;
            }
        }
    }

    #[inline]
    fn note_children_changed(&mut self, parent: NodeId) {
        if self.links[parent.arena_index()].kind_tag() == NodeKindTag::InlineNumber {
            self.spill_inline_number(parent);
        }
        self.invalidate_subtree_size(parent);
        self.note_changed(parent);
    }

    /// Rust-only: the number of nodes in the arena.
    pub fn node_count(&self) -> u32 {
        u32::try_from(self.links.len()).unwrap()
    }
    /// Rust-only (performance divergence): makes room for `additional` more nodes in the columns
    /// that every node has, so that an arena whose final size is known or estimated before it
    /// fills does not grow them by doubling (each growth copies the whole column, and holds the
    /// old and the new block at once). Memory reserved but never written is address space only:
    /// nothing here writes it. The columns grown lazily (`types`, `change_times`,
    /// `side_effect_flags`) take this capacity when they are first grown.
    pub fn reserve_nodes(&mut self, additional: usize) {
        self.strings.reserve_exact(additional);
        self.props.reserve_exact(additional);
        self.links.reserve_exact(additional);
        self.cold.reserve_exact(additional);
        self.prop_masks.reserve_exact(additional);
        self.source_files.reserve_exact(additional);
    }
    /// Rust-only (performance divergence): about how many nodes parsing `units` code units of
    /// JavaScript makes, for `reserve_nodes`: a sixth of the units (esbuild's output on the
    /// benchmark bundles has one node per 8.6 units in all, from one per 5.2 to one per 10.1 in
    /// single files; the bundled externs, which are mostly comments, have one per 16). Denser
    /// (minified) code grows the arena once more; sparser code leaves reserved room unused.
    pub fn estimated_parse_nodes(units: usize) -> usize {
        units / 6
    }
    /// Rust-only (performance divergence): the room a lazily grown column (one entry per node up
    /// to the highest node that has a value) takes when it first grows: the room reserved for
    /// nodes (see `reserve_nodes`).
    #[cold]
    fn reserve_lazy_column<T>(column: &mut Vec<T>, nodes_capacity: usize) {
        column.reserve_exact(nodes_capacity);
    }
    /// Rust-only (performance divergence): grows `column`, a table kept elsewhere with one entry
    /// per node of this arena up to the highest node it has a value for, to cover arena index
    /// `index`, filling new entries with `fill`. Its first growth takes the room reserved for
    /// nodes (see `reserve_nodes`), so that a table that comes to cover most nodes is not copied
    /// each time it doubles.
    pub fn grow_node_column<T: Clone>(&self, column: &mut Vec<T>, index: usize, fill: T) {
        if column.capacity() == 0 {
            Self::reserve_lazy_column(column, self.links.capacity().max(index + 1));
        }
        column.resize(index + 1, fill);
    }
    /// Rust-only (performance divergence): whether a node of this arena has, or ever had, token
    /// `token` (see `PresenceSummary`; false means certainly never).
    pub fn has_seen_token(&self, token: Token) -> bool {
        let t = token as usize;
        self.presence.tokens[t >> 6] & (1u64 << (t & 63)) != 0
    }
    /// Rust-only (performance divergence): whether a string, template literal string or original
    /// name of a node of this arena is, or ever was, `name` (see `PresenceSummary`; false means
    /// certainly never).
    pub fn has_seen_name(&self, name: WatchedName) -> bool {
        self.presence.names & name.bit() != 0
    }
    /// Rust-only (performance divergence): whether `Node#setTrailingComma` ever marked a node of
    /// this arena (see `PresenceSummary`; false means certainly never).
    pub fn has_seen_trailing_comma(&self) -> bool {
        self.presence.names & TRAILING_COMMA_BIT != 0
    }
    /// Rust-only (performance divergence): `set_trailing_comma(false)` on every node below `roots`
    /// that carries the flag and whose token is in `tokens`, in one scan of the property masks
    /// instead of a traversal.
    pub fn clear_trailing_commas_below(&mut self, roots: [NodeId; 2], tokens: &[Token]) {
        if !self.has_seen_trailing_comma() {
            return;
        }
        const BIT: u64 = 1u64 << (Prop::TRAILING_COMMA as u8);
        // Nodes of a script have neighbouring ids: remember whether the last script is attached.
        let mut last_script: Option<(NodeId, bool)> = None;
        for slot in 0..self.prop_masks.len() {
            if self.prop_masks[slot] & BIT == 0 {
                continue;
            }
            let n = NodeId(NonZeroU32::new(slot as u32 + 1).unwrap());
            if !tokens.contains(&n.get_token(self)) {
                continue;
            }
            let mut script = None;
            let mut cur = Some(n);
            let attached = loop {
                let Some(c) = cur else { break false };
                if roots.contains(&c) {
                    break true;
                }
                if c.is_script(self) {
                    if let Some((known, attached)) = last_script
                        && known == c
                    {
                        break attached;
                    }
                    script = Some(c);
                }
                cur = c.get_parent(self);
            };
            if let Some(script) = script {
                last_script = Some((script, attached));
            }
            if attached {
                n.set_trailing_comma(self, false);
            }
        }
    }
    /// Rust-only (performance divergence): whether a JSDocInfo with flag `bit` is, or ever was,
    /// in the property list of a node of this arena (see `PresenceSummary`; false means certainly
    /// never).
    pub fn has_seen_jsdoc_bit(&self, bit: crate::jsdoc_info::Bit) -> bool {
        self.presence.jsdoc_bits & bit.mask() != 0
    }
    /// Rust-only (performance divergence): whether any JSDocInfo in this arena has ever carried an
    /// `@idGenerator` (or consistent/stable/mapped/xid) annotation.
    pub fn has_seen_jsdoc_id_generator(&self) -> bool {
        self.presence.jsdoc_bits & JSDOC_KEY_ID_GENERATOR_BIT != 0
    }
    /// Rust-only (performance divergence): whether any JSDocInfo in this arena has ever carried a
    /// `@closurePrimitive` annotation.
    pub fn has_seen_jsdoc_closure_primitive(&self) -> bool {
        self.presence.jsdoc_bits & JSDOC_KEY_CLOSURE_PRIMITIVE_BIT != 0
    }
    /// Rust-only (performance divergence): whether any node in this arena has ever had a JSType or
    /// Color assigned.
    #[inline]
    pub fn has_types(&self) -> bool {
        !self.types.is_empty()
    }
    /// Rust-only (performance divergence): tests whether `n` currently carries any property in
    /// `mask` with a single dense array load.
    #[inline]
    pub fn node_has_any_prop(&self, n: NodeId, mask: u64) -> bool {
        self.prop_masks[n.arena_index()] & mask != 0
    }
    /// Rust-only (performance divergence): merges a saved presence summary into this arena.
    pub fn merge_presence_summary(&mut self, other: &PresenceSummary) {
        self.presence.merge(other);
    }
    /// Rust-only (performance divergence): replaces this arena's presence summary (used to isolate
    /// transient JSON parses that may be pruned away before attaching surviving inputs).
    pub fn set_presence_summary(&mut self, summary: PresenceSummary) {
        self.presence = summary;
    }
    /// Rust-only (performance divergence): every node in this arena whose current `JSDocInfo` has
    /// `bit` set. Returns an empty vector in O(1) when `bit` has never been seen.
    pub fn nodes_with_jsdoc_bit(&self, bit: crate::jsdoc_info::Bit) -> Vec<NodeId> {
        if !self.has_seen_jsdoc_bit(bit) {
            return Vec::new();
        }
        let mask = bit.mask();
        let jsdoc_bit = 1u64 << (Prop::JSDOC_INFO as u8);
        let mut out = Vec::new();
        for (idx, &pm) in self.prop_masks.iter().enumerate() {
            if pm & jsdoc_bit != 0 {
                let n = NodeId(NonZeroU32::new(idx as u32 + 1).unwrap());
                if let Some(info) = n.get_jsdoc_info_ref(self)
                    && info.property_bits() & mask != 0
                {
                    out.push(n);
                }
            }
        }
        out
    }
    /// Rust-only: the presence summary, for the verification mode of the pass gates only.
    pub fn presence_summary(&self) -> PresenceSummary {
        self.presence
    }
    /// Rust-only: puts back a summary taken by `presence_summary` before a pass ran, for the
    /// verification mode of the pass gates only. That mode runs a pass the gates would skip and
    /// checks that the trees did not change; the pass may still have made detached nodes it then
    /// dropped (such as nodes to match against), which the normal mode never makes, and the
    /// summary must then go on as in the normal mode.
    pub fn restore_presence_summary_for_verification(&mut self, summary: PresenceSummary) {
        self.presence = summary;
    }
    /// Rust-only: feeds everything stored for the tree below `root` into `state`, for the
    /// verification mode of the pass gates only: per node its token, payload (string, number,
    /// template literal strings), source position, original name, type or color and property list
    /// (each item, the identity and contents of each object, and the type expressions of each
    /// JSDocInfo, which are trees of their own), and the shape of the tree.
    pub fn hash_tree_for_verification(&self, root: NodeId, state: &mut impl std::hash::Hasher) {
        let mut stack = vec![root];
        while let Some(n) = stack.pop() {
            n.hash(state);
            let links = &self[L(n)];
            links.token.hash(state);
            links.parent.hash(state);
            match links.kind_tag() {
                NodeKindTag::Node => 0u8.hash(state),
                NodeKindTag::Number | NodeKindTag::InlineNumber => {
                    n.get_double(self).to_bits().hash(state)
                }
                NodeKindTag::BigInt => n.get_big_int(self).hash(state),
                NodeKindTag::String | NodeKindTag::OwnedString => {
                    n.get_string_ref(self).as_units().hash(state)
                }
                NodeKindTag::TemplateLiteralSubstring => {
                    let Some(OtherNodeKind::TemplateLiteralSubstring(strings)) =
                        self.other_kinds.get(&n)
                    else {
                        unreachable!()
                    };
                    strings.cooked.as_ref().map(JsString::as_units).hash(state);
                    strings.raw.as_units().hash(state);
                }
            }
            let cold = &self[C(n)];
            cold.lineno_charno.hash(state);
            cold.length.hash(state);
            cold.original_name
                .map(|id| self.original_name(id).as_units())
                .hash(state);
            match self.node_type(n) {
                None => 0u8.hash(state),
                Some(NodeTypeRef::JSType(t)) => (1u8, t).hash(state),
                Some(NodeTypeRef::Color(c)) => (2u8, c).hash(state),
            }
            let slot = n.arena_index();
            let mask = self.prop_masks[slot];
            (mask & !PROP_MASK_SPILLED_INLINE).hash(state);
            if mask & (1u64 << Prop::CHANGE_TIME as u8) != 0 {
                self.change_times
                    .get(slot)
                    .copied()
                    .unwrap_or(0)
                    .hash(state);
            }
            if mask & (1u64 << Prop::SIDE_EFFECT_FLAGS as u8) != 0 {
                self.side_effect_flags
                    .get(slot)
                    .copied()
                    .unwrap_or(0)
                    .hash(state);
            }
            if mask & SOURCE_FILE_BIT != 0
                && let Some(f) = self.inline_source_file(slot)
            {
                (3u8, Arc::as_ptr(f) as *const () as usize, f.get_name()).hash(state);
            }
            let head = self.props[slot].as_ref();
            head.map(|h| Arc::as_ptr(h) as usize).hash(state);
            let mut item = head.map(|h| &**h);
            while let Some(i) = item {
                i.prop_type.hash(state);
                match &i.value {
                    PropValue::Int(v) => (0u8, v).hash(state),
                    PropValue::Object(ObjectProp::NonJSDocComment(c)) => {
                        (1u8, Arc::as_ptr(c) as usize, format!("{c:?}")).hash(state)
                    }
                    PropValue::Object(ObjectProp::JSDocInfo(info)) => {
                        (2u8, Arc::as_ptr(info) as usize, format!("{info:?}")).hash(state);
                        stack.extend(info.get_type_nodes());
                    }
                    PropValue::Object(ObjectProp::StaticSourceFile(f)) => {
                        (3u8, Arc::as_ptr(f) as *const () as usize, f.get_name()).hash(state)
                    }
                    PropValue::Object(ObjectProp::InputId(id)) => {
                        (4u8, Arc::as_ptr(id) as usize, format!("{id:?}")).hash(state)
                    }
                    PropValue::Object(ObjectProp::Node(node)) => (5u8, node).hash(state),
                    PropValue::Object(ObjectProp::JSType(t)) => (6u8, t).hash(state),
                    PropValue::Object(ObjectProp::SeenTags(tags)) => (8u8, tags.bits()).hash(state),
                    PropValue::Object(ObjectProp::Opaque(o)) => {
                        (7u8, Arc::as_ptr(o) as *const () as usize, o.to_string()).hash(state)
                    }
                }
                item = i.next.as_deref();
            }
            // The children, first child on top.
            let first_child_index = stack.len();
            let mut child = links.first;
            let mut count = 0u32;
            while let Some(c) = child {
                stack.push(c);
                count += 1;
                child = self[L(c)].next;
            }
            count.hash(state);
            stack[first_child_index..].reverse();
        }
    }
    /// Rust-only (performance divergence): moves the nodes of `other`, a `new_for_preparse` arena
    /// holding one parsed input, to the end of this arena; see `new_for_preparse`. Returns how the
    /// ids of `other` map to ids of this arena.
    pub fn append_preparsed(&mut self, other: Ast) -> PreparsedIdMap {
        assert!(other.preparse && !self.preparse);
        let placeholder = other.implicit_template_bound.clone().unwrap();
        // The preparse arena kept its own summary of these nodes.
        self.presence.merge(&other.presence);
        let Ast {
            strings,
            props,
            other_kinds,
            has_owned_strings,
            links,
            mut cold,
            types,
            colors,
            original_names,
            prop_masks,
            change_times,
            side_effect_flags,
            source_files,
            source_file_table,
            preparse_bound_first_use,
            mut preparse_node_prop_slots,
            ..
        } = other;
        if has_owned_strings {
            self.has_owned_strings = true;
        }
        if !original_names.is_empty() {
            let names: Vec<_> = original_names
                .into_iter()
                .map(|name| self.original_name_id(name))
                .collect();
            for row in &mut cold {
                if let Some(id) = row.original_name
                    && !id.is_interned()
                {
                    row.original_name = Some(names[id.index()]);
                }
            }
        }
        let sf_remap: Vec<Option<u16>> = source_file_table
            .iter()
            .map(|f| self.alloc_source_file_id(Arc::clone(f)))
            .collect();
        let all_sf_inline = sf_remap.iter().all(Option::is_some);
        let mut overflow_sf_slots: Vec<(usize, usize)> = Vec::new();
        let map = PreparsedIdMap {
            base: u32::try_from(self.links.len()).unwrap(),
            // Parsing into this arena would have created the bound (one node) at that point.
            bound_at: preparse_bound_first_use.filter(|_| self.implicit_template_bound.is_none()),
        };
        let extra = links.len() + usize::from(map.bound_at.is_some());
        self.strings.reserve(extra);
        self.props.reserve(extra);
        self.links.reserve(extra);
        self.cold.reserve(extra);
        self.prop_masks.reserve(extra);
        self.source_files.reserve(extra);
        if map.bound_at.is_none() {
            // Fast bulk append when no implicit template bound splits the renumbered node range:
            // property masks and inline source file ids move intact and only slots referencing
            // NodeIds or JSDocInfos are remapped below.
            let base = map.base;
            let shift = |n: NodeId| NodeId(NonZeroU32::new(base + n.0.get()).unwrap());
            self.links.extend(links.into_iter().map(|link| NodeLinks {
                subtree_tokens: Default::default(),
                subtree_size_and_kind: if link.kind_tag() == NodeKindTag::InlineNumber {
                    link.subtree_size_and_kind
                } else {
                    NodeLinks::pack_kind(link.kind_tag())
                },
                token: link.token,
                parent: link.parent.map(shift),
                first: link.first.map(shift),
                next: link.next.map(shift),
                previous: link.previous.map(shift),
            }));
            self.strings.extend(strings);
            self.props.extend(props);
            self.cold.extend(cold);
            self.prop_masks.extend(prop_masks);
            if all_sf_inline {
                if sf_remap.len() == 1 {
                    let dst_id = sf_remap[0].unwrap();
                    self.source_files.extend(
                        source_files
                            .into_iter()
                            .map(|id| if id == 0 { 0 } else { dst_id }),
                    );
                } else {
                    self.source_files.extend(source_files.into_iter().map(|id| {
                        if id == 0 {
                            0
                        } else {
                            sf_remap[usize::from(id) - 1].unwrap()
                        }
                    }));
                }
            } else {
                for (i, id) in source_files.into_iter().enumerate() {
                    if id == 0 {
                        self.source_files.push(0);
                    } else if let Some(dst_id) = sf_remap[usize::from(id) - 1] {
                        self.source_files.push(dst_id);
                    } else {
                        self.source_files.push(0);
                        overflow_sf_slots.push((i, usize::from(id) - 1));
                    }
                }
            }
        } else {
            let count = links.len();
            for (i, (((((s, prop), link), cold), mask), sf_id)) in strings
                .into_iter()
                .zip(props)
                .zip(links)
                .zip(cold)
                .zip(prop_masks)
                .zip(source_files)
                .enumerate()
            {
                if map.bound_at == Some(u32::try_from(i).unwrap()) {
                    crate::js_type_expression::JSTypeExpression::implicit_template_bound(self);
                }
                self.prop_masks.push(mask);
                if sf_id == 0 {
                    self.source_files.push(0);
                } else if let Some(dst_id) = sf_remap[usize::from(sf_id) - 1] {
                    self.source_files.push(dst_id);
                } else {
                    self.source_files.push(0);
                    overflow_sf_slots.push((i, usize::from(sf_id) - 1));
                }
                self.links.push(NodeLinks {
                    subtree_tokens: Default::default(),
                    subtree_size_and_kind: if link.kind_tag() == NodeKindTag::InlineNumber {
                        link.subtree_size_and_kind
                    } else {
                        NodeLinks::pack_kind(link.kind_tag())
                    },
                    token: link.token,
                    parent: link.parent.map(|n| map.map(n)),
                    first: link.first.map(|n| map.map(n)),
                    next: link.next.map(|n| map.map(n)),
                    previous: link.previous.map(|n| map.map(n)),
                });
                self.strings.push(s);
                self.props.push(prop);
                self.cold.push(cold);
            }
            if map.bound_at == Some(u32::try_from(count).unwrap()) {
                crate::js_type_expression::JSTypeExpression::implicit_template_bound(self);
            }
        }
        if !overflow_sf_slots.is_empty() {
            let spilled_tails: Vec<Option<Arc<PropListItem>>> = source_file_table
                .iter()
                .enumerate()
                .map(|(idx, f)| {
                    sf_remap[idx].is_none().then(|| {
                        PropListItem::object(
                            Prop::SOURCE_FILE as u8,
                            ObjectProp::StaticSourceFile(Arc::clone(f)),
                            None,
                        )
                    })
                })
                .collect();
            for (local_i, table_idx) in overflow_sf_slots {
                let dst = map.node_at(local_i);
                let tail = Arc::clone(spilled_tails[table_idx].as_ref().unwrap());
                let head = self.props[dst.arena_index()].take();
                let chained = Self::chain_prop_tail(head.as_ref(), tail);
                self.set_prop_list_preserving_inline(dst, Some(chained));
            }
        }
        if !other_kinds.is_empty() {
            self.other_kinds.reserve(other_kinds.len());
            other_kinds.drain_into(|local_node, kind| {
                self.other_kinds.insert(map.map(local_node), kind);
            });
        }
        for (i, ty) in types.into_iter().enumerate() {
            if let Some(ty) = ty {
                let ty = match ty {
                    NodeType::JSType(t) => NodeType::JSType(t),
                    NodeType::Color(slot) => {
                        NodeType::Color(self.color_slot(&colors[slot as usize]))
                    }
                };
                self.set_node_type(map.node_at(i), Some(ty));
            }
        }
        for (i, ct) in change_times.into_iter().enumerate() {
            if ct != 0 {
                self.set_inline_change_time(map.node_at(i).arena_index(), ct);
            }
        }
        for (i, se) in side_effect_flags.into_iter().enumerate() {
            if se != 0 {
                self.set_inline_side_effect_flags(map.node_at(i).arena_index(), se);
            }
        }
        // Only properties that contain a NodeId or JSDocInfo with node/type refs need remapping,
        // after the bound exists. Remapping only rewrites NodeIds inside existing entries, leaving
        // `prop_masks`, inline props, and `PresenceSummary` unchanged.
        if !preparse_node_prop_slots.is_empty() {
            if !preparse_node_prop_slots.is_sorted() {
                preparse_node_prop_slots.sort_unstable();
            }
            preparse_node_prop_slots.dedup();
            let bound = self.implicit_template_bound.clone();
            let mut remapper = PropRemapper {
                map: &map,
                placeholder,
                bound,
                items: Default::default(),
                infos: Default::default(),
                exprs: Default::default(),
            };
            for slot in preparse_node_prop_slots {
                let dst = map.node_at(slot as usize);
                let dst_idx = dst.arena_index();
                if let Some(head) = self.props[dst_idx].take() {
                    let remapped = remapper.list(head);
                    self.props[dst_idx] = Some(remapped);
                }
            }
        }
        map
    }
    // Allocate in the original order, including the singleton implicit template bound. The
    // property heads are installed once every referenced node has its final id.
    fn append_preparsed_nodes<H>(
        &mut self,
        bound_first_use: Option<u32>,
        rows: impl ExactSizeIterator<Item = (NodeKind, NodeLinks, NodeCold, H)>,
    ) -> (PreparsedIdMap, Vec<H>) {
        let map = PreparsedIdMap {
            base: u32::try_from(self.links.len()).unwrap(),
            // Parsing into this arena would have created the bound (one node) at that point.
            bound_at: bound_first_use.filter(|_| self.implicit_template_bound.is_none()),
        };
        let extra = rows.len() + usize::from(map.bound_at.is_some());
        self.strings.reserve(extra);
        self.props.reserve(extra);
        self.links.reserve(extra);
        self.cold.reserve(extra);
        self.prop_masks.reserve(extra);
        self.source_files.reserve(extra);
        let mut heads = Vec::with_capacity(rows.len());
        for (i, (kind, link, cold, head)) in rows.enumerate() {
            if map.bound_at == Some(u32::try_from(i).unwrap()) {
                crate::js_type_expression::JSTypeExpression::implicit_template_bound(self);
            }
            heads.push(head);
            let dst = NodeId(
                NonZeroU32::new(
                    u32::try_from(self.links.len() + 1).expect("Node arena capacity exceeded"),
                )
                .unwrap(),
            );
            self.prop_masks.push(0);
            self.source_files.push(0);
            self.links.push(NodeLinks {
                subtree_tokens: Default::default(),
                subtree_size_and_kind: 0,
                token: link.token,
                parent: link.parent.map(|n| map.map(n)),
                first: link.first.map(|n| map.map(n)),
                next: link.next.map(|n| map.map(n)),
                previous: link.previous.map(|n| map.map(n)),
            });
            self.strings.push(None);
            self.props.push(None);
            self.cold.push(cold);
            self.install_kind(dst, kind);
        }
        if map.bound_at == Some(u32::try_from(heads.len()).unwrap()) {
            crate::js_type_expression::JSTypeExpression::implicit_template_bound(self);
        }
        (map, heads)
    }
    // port: Node#Node(Token)
    pub fn new_node(&mut self, token: Token) -> NodeId {
        let id = NodeId(
            NonZeroU32::new(
                u32::try_from(self.links.len() + 1).expect("Node arena capacity exceeded"),
            )
            .unwrap(),
        );
        self.presence.note_token(token);
        self.links.push(NodeLinks {
            subtree_tokens: Default::default(),
            subtree_size_and_kind: 0,
            token,
            parent: None,
            first: None,
            next: None,
            previous: None,
        });
        self.strings.push(None);
        self.props.push(None);
        self.cold.push(NodeCold {
            lineno_charno: -1,
            length: 0,
            original_name: None,
        });
        self.prop_masks.push(0);
        self.source_files.push(0);
        id
    }
    // port: Node#Node(Token, Node)
    pub fn new_node_with_child(&mut self, token: Token, child: NodeId) -> NodeId {
        let n = self.new_node(token);
        self[L(n)].first = Some(child);
        child.check_detached(self);
        self[L(child)].previous = Some(child);
        self[L(child)].parent = Some(n);
        n
    }
    // port: Node#Node(Token, Node, Node)
    pub fn new_node_with_children2(&mut self, token: Token, left: NodeId, right: NodeId) -> NodeId {
        let n = self.new_node(token);
        self[L(n)].first = Some(left);
        left.check_detached(self);
        self[L(left)].next = Some(right);
        self[L(left)].previous = Some(right);
        self[L(left)].parent = Some(n);
        right.check_detached(self);
        self[L(right)].previous = Some(left);
        self[L(right)].parent = Some(n);
        n
    }
    // port: Node#Node(Token, Node, Node, Node)
    pub fn new_node_with_children3(
        &mut self,
        token: Token,
        left: NodeId,
        mid: NodeId,
        right: NodeId,
    ) -> NodeId {
        let n = self.new_node(token);
        self[L(n)].first = Some(left);
        left.check_detached(self);
        self[L(left)].next = Some(mid);
        self[L(left)].previous = Some(right);
        self[L(left)].parent = Some(n);
        mid.check_detached(self);
        self[L(mid)].next = Some(right);
        self[L(mid)].previous = Some(left);
        self[L(mid)].parent = Some(n);
        right.check_detached(self);
        self[L(right)].previous = Some(mid);
        self[L(right)].parent = Some(n);
        n
    }
    // port: NumberNode#NumberNode(double)
    // port: Node#newNumber
    pub fn new_number(&mut self, number: f64) -> NodeId {
        let n = self.new_node(Token::NUMBER);
        self.note_payload_mut(n);
        self[L(n)].subtree_size_and_kind = NodeLinks::pack_inline_number(0);
        n.set_double(self, number);
        n
    }
    // port: BigIntNode#BigIntNode(BigInteger)
    // port: Node#newBigInt
    pub fn new_big_int(&mut self, bigint: impl Into<Arc<BigInt>>) -> NodeId {
        let n = self.new_node(Token::BIGINT);
        self.note_payload_mut(n);
        self[L(n)].set_kind_tag(NodeKindTag::BigInt);
        self.other_kinds
            .insert(n, OtherNodeKind::BigInt(Arc::new(BigInt::from(0))));
        n.set_big_int(self, bigint);
        n
    }
    // port: Node#newString(String)
    pub fn new_string(&mut self, str: impl Into<JsString>) -> NodeId {
        self.new_string_with_token(Token::STRINGLIT, str)
    }
    // port: StringNode#StringNode(Token)
    fn new_string_node(&mut self, token: Token) -> NodeId {
        let n = self.new_node(token);
        self.note_payload_mut(n);
        if let Some(empty) = crate::js_string::empty_static() {
            self[L(n)].set_kind_tag(NodeKindTag::String);
            self.strings[n.arena_index()] = Some(empty);
        } else {
            self[L(n)].set_kind_tag(NodeKindTag::OwnedString);
            self.has_owned_strings = true;
            self.other_kinds
                .insert(n, OtherNodeKind::OwnedString(Box::default()));
        }
        n
    }
    // port: StringNode#StringNode(Token, String)
    // port: Node#newString(Token, String)
    pub fn new_string_with_token(&mut self, token: Token, str: impl Into<JsString>) -> NodeId {
        let s = RhinoStringPool::add_or_get(str);
        let n = self.new_node(token);
        self.record_scope_change(n);
        self.presence.note_string(&s);
        let slot = n.arena_index();
        if let Some(static_s) = s.as_static_ref() {
            self.links[slot].set_kind_tag(NodeKindTag::String);
            self.strings[slot] = Some(static_s);
        } else {
            self.links[slot].set_kind_tag(NodeKindTag::OwnedString);
            self.has_owned_strings = true;
            self.other_kinds
                .insert(n, OtherNodeKind::OwnedString(Box::new(s)));
        }
        n
    }
    // port: StringNode#StringNode(Token, LazyInternedStringList, int)
    // port: Node#newString(Token, LazyInternedStringList, int)
    pub fn new_string_from_string_pool(
        &mut self,
        token: Token,
        string_pool: &LazyInternedStringList,
        offset: i32,
    ) -> NodeId {
        let n = self.new_string_node(token);
        n.set_string_from_string_pool(self, string_pool, offset);
        n
    }
    // port: TemplateLiteralSubstringNode#TemplateLiteralSubstringNode(String, String)
    // port: Node#newTemplateLitString(String, String)
    pub fn new_template_lit_string(
        &mut self,
        cooked: Option<JsString>,
        raw: impl Into<JsString>,
    ) -> NodeId {
        let n = self.new_node(Token::TEMPLATELIT_STRING);
        self.set_template_lit_strings(
            n,
            TemplateLiteralStrings {
                cooked: cooked.map(RhinoStringPool::add_or_get),
                raw: RhinoStringPool::add_or_get(raw),
            },
        );
        n
    }
    /// Rust-only: stores the strings of a template literal substring node, the one place that
    /// writes them (so that the presence summary sees them).
    fn set_template_lit_strings(&mut self, n: NodeId, strings: TemplateLiteralStrings) {
        if let Some(cooked) = &strings.cooked {
            self.presence.note_string(cooked);
        }
        self.presence.note_string(&strings.raw);
        self.note_payload_mut(n);
        self[L(n)].set_kind_tag(NodeKindTag::TemplateLiteralSubstring);
        self.other_kinds.insert(
            n,
            OtherNodeKind::TemplateLiteralSubstring(Box::new(strings)),
        );
    }
    // port: TemplateLiteralSubstringNode#TemplateLiteralSubstringNode(LazyInternedStringList, int, int)
    // port: Node#newTemplateLitString(LazyInternedStringList, int, int)
    pub fn new_template_lit_string_from_string_pool(
        &mut self,
        pool: &LazyInternedStringList,
        cooked_offset_or_negative_one: i32,
        raw_offset: i32,
    ) -> NodeId {
        let n = self.new_node(Token::TEMPLATELIT_STRING);
        self.set_template_lit_strings(
            n,
            TemplateLiteralStrings {
                cooked: if cooked_offset_or_negative_one == -1 {
                    None
                } else {
                    Some(pool.get(cooked_offset_or_negative_one))
                },
                raw: pool.get(raw_offset),
            },
        );
        n
    }
}
impl NodeId {
    /// Rust-only: the node's slot in its arena (0 for the first node), for side tables indexed
    /// by node.
    pub fn arena_index(self) -> usize {
        self.0.get() as usize - 1
    }
    // port: Object#getClass (the runtime classes represented by NodeKind)
    pub fn get_class(self, ast: &Ast) -> &'static str {
        match ast[L(self)].kind_tag() {
            NodeKindTag::Node => "com.google.javascript.rhino.Node",
            NodeKindTag::Number | NodeKindTag::InlineNumber => {
                "com.google.javascript.rhino.Node$NumberNode"
            }
            NodeKindTag::BigInt => "com.google.javascript.rhino.Node$BigIntNode",
            NodeKindTag::String | NodeKindTag::OwnedString => {
                "com.google.javascript.rhino.Node$StringNode"
            }
            NodeKindTag::TemplateLiteralSubstring => {
                "com.google.javascript.rhino.Node$TemplateLiteralSubstringNode"
            }
        }
    }
    pub const INCRDECR_PROP: Prop = Prop::INCRDECR;
    pub const QUOTED_PROP: Prop = Prop::QUOTED;
    pub const IS_CONSTANT_NAME: Prop = Prop::IS_CONSTANT_NAME;
    pub const IS_NAMESPACE: Prop = Prop::IS_NAMESPACE;
    pub const DIRECT_EVAL: Prop = Prop::DIRECT_EVAL;
    pub const FREE_CALL: Prop = Prop::FREE_CALL;
    pub const REFLECTED_OBJECT: Prop = Prop::REFLECTED_OBJECT;
    pub const STATIC_MEMBER: Prop = Prop::STATIC_MEMBER;
    pub const GENERATOR_FN: Prop = Prop::GENERATOR_FN;
    pub const YIELD_ALL: Prop = Prop::YIELD_ALL;
    pub const EXPORT_DEFAULT: Prop = Prop::EXPORT_DEFAULT;
    pub const EXPORT_ALL_FROM: Prop = Prop::EXPORT_ALL_FROM;
    pub const COMPUTED_PROP_METHOD: Prop = Prop::COMPUTED_PROP_METHOD;
    pub const COMPUTED_PROP_GETTER: Prop = Prop::COMPUTED_PROP_GETTER;
    pub const COMPUTED_PROP_SETTER: Prop = Prop::COMPUTED_PROP_SETTER;
    pub const COMPUTED_PROP_VARIABLE: Prop = Prop::COMPUTED_PROP_VARIABLE;
    pub const OPT_ES6_TYPED: Prop = Prop::OPT_ES6_TYPED;
    pub const GENERIC_TYPE_LIST: Prop = Prop::GENERIC_TYPE;
    pub const IMPLEMENTS: Prop = Prop::IMPLEMENTS;
    pub const CONSTRUCT_SIGNATURE: Prop = Prop::CONSTRUCT_SIGNATURE;
    pub const ACCESS_MODIFIER: Prop = Prop::ACCESS_MODIFIER;
    pub const GOOG_MODULE: Prop = Prop::GOOG_MODULE;
    pub const FEATURE_SET: Prop = Prop::FEATURE_SET;
    pub const IS_TYPESCRIPT_ABSTRACT: Prop = Prop::IS_TYPESCRIPT_ABSTRACT;
    pub const MODULE_ALIAS: Prop = Prop::MODULE_ALIAS;
    pub const MODULE_EXPORT: Prop = Prop::MODULE_EXPORT;
    pub const IS_SHORTHAND_PROPERTY: Prop = Prop::IS_SHORTHAND_PROPERTY;
    pub const ES6_MODULE: Prop = Prop::ES6_MODULE;
    pub const CHARNO_BITS: u32 = 12;
    pub const MAX_COLUMN_NUMBER: i32 = (1 << Self::CHARNO_BITS) - 1;
    // port: Node#getNonJSDocCommentString
    pub fn get_non_jsdoc_comment_string(self, ast: &Ast) -> JsString {
        self.get_non_jsdoc_comment(ast)
            .map_or_else(JsString::default, |c| c.get_comment_string())
    }
    // port: Node#getNonJSDocComment
    pub fn get_non_jsdoc_comment(self, ast: &Ast) -> Option<Arc<NonJSDocComment>> {
        self.get_prop(ast, Prop::NON_JSDOC_COMMENT)
            .map(|v| match v {
                ObjectProp::NonJSDocComment(c) => c,
                _ => panic!("ClassCastException"),
            })
    }
    // port: Node#getTrailingNonJSDocCommentString
    pub fn get_trailing_non_jsdoc_comment_string(self, ast: &Ast) -> JsString {
        self.get_trailing_non_jsdoc_comment(ast)
            .map_or_else(JsString::default, |c| c.get_comment_string())
    }
    // port: Node#getTrailingNonJSDocComment
    pub fn get_trailing_non_jsdoc_comment(self, ast: &Ast) -> Option<Arc<NonJSDocComment>> {
        self.get_prop(ast, Prop::TRAILING_NON_JSDOC_COMMENT)
            .map(|v| match v {
                ObjectProp::NonJSDocComment(c) => c,
                _ => panic!("ClassCastException"),
            })
    }
    // port: Node#setNonJSDocComment
    pub fn set_non_jsdoc_comment(
        self,
        ast: &mut Ast,
        comment: Option<Arc<NonJSDocComment>>,
    ) -> Self {
        self.put_prop(
            ast,
            Prop::NON_JSDOC_COMMENT,
            comment.map(ObjectProp::NonJSDocComment),
        );
        self
    }
    // port: Node#setTrailingNonJSDocComment
    pub fn set_trailing_non_jsdoc_comment(
        self,
        ast: &mut Ast,
        comment: Option<Arc<NonJSDocComment>>,
    ) -> Self {
        self.put_prop(
            ast,
            Prop::TRAILING_NON_JSDOC_COMMENT,
            comment.map(ObjectProp::NonJSDocComment),
        );
        self
    }
    // port: Node#setIsParenthesized
    pub fn set_is_parenthesized(self, ast: &mut Ast, b: bool) {
        check_state!(IR::may_be_expression(ast, self));
        self.put_boolean_prop(ast, Prop::IS_PARENTHESIZED, b);
    }
    // port: Node#getIsParenthesized
    pub fn get_is_parenthesized(self, ast: &Ast) -> bool {
        self.get_boolean_prop(ast, Prop::IS_PARENTHESIZED)
    }
    // port: Node#getToken
    pub fn get_token(self, ast: &Ast) -> Token {
        ast[L(self)].token
    }
    /// Inspect a node returned by a public callback which may use an ID from another arena.
    pub fn token_if_present(self, ast: &Ast) -> Option<Token> {
        ast.links.get(self.arena_index()).map(|links| links.token)
    }
    #[inline]
    pub fn subtree_tokens(self, ast: &Ast) -> SubtreeTokens {
        ast[L(self)].subtree_tokens
    }
    // port: Node#setToken
    pub fn set_token(self, ast: &mut Ast, token: Token) {
        ast.presence.note_token(token);
        // The size is unchanged, but cached groups include the old token.
        if SubtreeTokens::of(ast[L(self)].token) != SubtreeTokens::of(token) {
            ast.invalidate_subtree_size(self);
        }
        ast[L(self)].token = token;
        for index in ast.token_candidates.iter_mut().flatten() {
            index.note_token(self, token);
        }
        ast.note_changed(self);
        if let Some(parent) = ast[L(self)].parent {
            ast.note_changed(parent);
        }
    }
    // port: Node#hasChildren
    pub fn has_children(self, ast: &Ast) -> bool {
        ast[L(self)].first.is_some()
    }
    // port: Node#getOnlyChild
    pub fn get_only_child(self, ast: &Ast) -> NodeId {
        check_state!(self.has_one_child(ast));
        ast[L(self)].first.unwrap()
    }
    // port: Node#getFirstChild
    pub fn get_first_child(self, ast: &Ast) -> Option<NodeId> {
        ast[L(self)].first
    }
    // port: Node#getFirstFirstChild
    pub fn get_first_first_child(self, ast: &Ast) -> Option<NodeId> {
        ast[L(ast[L(self)].first.unwrap())].first
    }
    // port: Node#getSecondChild
    pub fn get_second_child(self, ast: &Ast) -> Option<NodeId> {
        ast[L(ast[L(self)].first.unwrap())].next
    }
    // port: Node#getLastChild
    pub fn get_last_child(self, ast: &Ast) -> Option<NodeId> {
        ast[L(self)].first.and_then(|f| ast[L(f)].previous)
    }
    // port: Node#getNext
    pub fn get_next(self, ast: &Ast) -> Option<NodeId> {
        ast[L(self)].next
    }
    // port: Node#getPrevious
    pub fn get_previous(self, ast: &Ast) -> Option<NodeId> {
        if ast[L(ast[L(self)].parent.unwrap())].first == Some(self) {
            None
        } else {
            ast[L(self)].previous
        }
    }
    // port: Node#setClosureUnawareShadow
    pub fn set_closure_unaware_shadow(self, ast: &mut Ast, shadow_root: Option<NodeId>) {
        check_state!(
            ast[L(self)].first.is_none(),
            "Cannot set shadow root on a node with children"
        );
        check_state!(
            ast[L(self)].token == Token::NAME,
            "Only NAME nodes can be used as shadows"
        );
        self.put_prop(
            ast,
            Prop::CLOSURE_UNAWARE_SHADOW,
            shadow_root.map(ObjectProp::Node),
        );
    }
    // port: Node#getClosureUnawareShadow
    pub fn get_closure_unaware_shadow(self, ast: &Ast) -> Option<NodeId> {
        if ast[L(self)].token != Token::NAME {
            return None;
        }
        self.get_prop(ast, Prop::CLOSURE_UNAWARE_SHADOW)
            .map(|v| match v {
                ObjectProp::Node(n) => n,
                _ => panic!("ClassCastException"),
            })
    }
    // port: Node#setIsInClosureUnawareSubtree
    pub fn set_is_in_closure_unaware_subtree(self, ast: &mut Ast, value: bool) {
        let slot = self.arena_index();
        check_argument!(
            (ast.prop_masks[slot] & PROP_BITS_MASK) == SOURCE_FILE_BIT
                && (ast.props[slot].is_none()
                    || ast.props[slot].as_ref().is_some_and(|h| h.prop_type
                        == Prop::SOURCE_FILE as u8
                        && h.next.is_none())),
            "Cannot set IS_IN_CLOSURE_UNAWARE_SUBTREE property on a node which proplist is not a single SOURCE_FILE prop: %s %s",
            self.to_string(ast),
            self.get_prop_list_debug_string(ast)
        );
        self.put_boolean_prop(ast, Prop::IS_IN_CLOSURE_UNAWARE_SUBTREE, value);
    }
    // port: Node#getIsInClosureUnawareSubtree
    pub fn get_is_in_closure_unaware_subtree(self, ast: &Ast) -> bool {
        self.get_boolean_prop(ast, Prop::IS_IN_CLOSURE_UNAWARE_SUBTREE)
    }
    // port: Node#getChildAtIndex
    pub fn get_child_at_index(self, ast: &Ast, mut i: i32) -> Option<NodeId> {
        let mut n = ast[L(self)].first;
        while i > 0 {
            n = ast[L(n.unwrap())].next;
            i -= 1;
        }
        n
    }
    // port: Node#getIndexOfChild
    pub fn get_index_of_child(self, ast: &Ast, child: NodeId) -> i32 {
        let mut n = ast[L(self)].first;
        let mut i = 0;
        while let Some(cur) = n {
            if child == cur {
                return i;
            }
            n = ast[L(cur)].next;
            i += 1;
        }
        -1
    }
    // port: Node#addChildToFront
    pub fn add_child_to_front(self, ast: &mut Ast, child: NodeId) {
        ast.note_children_changed(self);
        check_argument!(ast[L(child)].parent.is_none());
        check_argument!(ast[L(child)].next.is_none());
        check_argument!(ast[L(child)].previous.is_none());
        ast[L(child)].parent = Some(self);
        ast[L(child)].next = ast[L(self)].first;
        if let Some(first) = ast[L(self)].first {
            let last = ast[L(first)].previous;
            ast[L(child)].previous = last;
            ast[L(child)].next = Some(first);
            ast[L(first)].previous = Some(child);
        } else {
            ast[L(child)].previous = Some(child);
        }
        ast[L(self)].first = Some(child);
    }
    // port: Node#addChildToBack
    pub fn add_child_to_back(self, ast: &mut Ast, child: NodeId) {
        check_argument!(
            ast[L(child)].parent.is_none(),
            "Cannot add already-owned child node.\nChild: %s\nExisting parent: %s\nNew parent: %s",
            child.to_string(ast),
            ast[L(child)]
                .parent
                .map_or_else(|| "null".into(), |p| p.to_string(ast)),
            self.to_string(ast)
        );
        check_argument!(ast[L(child)].next.is_none());
        check_argument!(ast[L(child)].previous.is_none());
        ast.snapshot_watches.append_child(self);
        ast.record_scope_change(self);
        if ast[L(self)].kind_tag() == NodeKindTag::InlineNumber {
            ast.spill_inline_number(self);
        }
        ast.invalidate_subtree_size(self);
        if let Some(first) = ast[L(self)].first {
            let last = ast[L(first)].previous.unwrap();
            ast[L(last)].next = Some(child);
            ast[L(child)].previous = Some(last);
            ast[L(first)].previous = Some(child);
        } else {
            ast[L(child)].previous = Some(child);
            ast[L(self)].first = Some(child);
        }
        ast[L(child)].parent = Some(self);
    }
    // port: Node#addChildrenToFront
    pub fn add_children_to_front(self, ast: &mut Ast, children: Option<NodeId>) {
        let Some(children) = children else {
            return;
        };
        check_not_null!(ast[L(children)].previous, "%s", children.to_string(ast));
        ast.note_children_changed(self);
        let mut child = Some(children);
        while let Some(c) = child {
            check_argument!(ast[L(c)].parent.is_none());
            ast[L(c)].parent = Some(self);
            child = ast[L(c)].next;
        }
        let last_sib = ast[L(children)].previous.unwrap();
        if let Some(first) = ast[L(self)].first {
            let last = ast[L(first)].previous;
            ast[L(children)].previous = last;
            ast[L(last_sib)].next = Some(first);
            ast[L(first)].previous = Some(last_sib);
        }
        ast[L(self)].first = Some(children);
    }
    // port: Node#addChildrenToBack
    pub fn add_children_to_back(self, ast: &mut Ast, children: Option<NodeId>) {
        self.add_children_after(ast, children, self.get_last_child(ast));
    }
    // port: Node#insertAfter
    pub fn insert_after(self, ast: &mut Ast, existing: NodeId) {
        existing.check_attached(ast);
        self.check_detached(ast);
        let existing_parent = ast[L(existing)].parent.unwrap();
        ast.note_children_changed(existing_parent);
        let existing_next = ast[L(existing)].next;
        ast[L(self)].parent = Some(existing_parent);
        ast[L(existing)].next = Some(self);
        ast[L(self)].previous = Some(existing);
        if let Some(next) = existing_next {
            ast[L(next)].previous = Some(self);
            ast[L(self)].next = Some(next);
        } else {
            let first = ast[L(existing_parent)].first.unwrap();
            ast[L(first)].previous = Some(self);
        }
    }
    // port: Node#insertBefore
    pub fn insert_before(self, ast: &mut Ast, existing: NodeId) {
        existing.check_attached(ast);
        self.check_detached(ast);
        let existing_parent = ast[L(existing)].parent.unwrap();
        ast.note_children_changed(existing_parent);
        let existing_previous = ast[L(existing)].previous.unwrap();
        ast[L(self)].parent = Some(existing_parent);
        ast[L(self)].next = Some(existing);
        ast[L(existing)].previous = Some(self);
        ast[L(self)].previous = Some(existing_previous);
        if ast[L(existing_previous)].next.is_none() {
            ast[L(existing_parent)].first = Some(self);
        } else {
            ast[L(existing_previous)].next = Some(self);
        }
    }
    // port: Node#addChildrenAfter
    pub fn add_children_after(self, ast: &mut Ast, children: Option<NodeId>, node: Option<NodeId>) {
        let Some(children) = children else {
            return;
        };
        check_argument!(node.is_none_or(|n| ast[L(n)].parent == Some(self)));
        check_not_null!(ast[L(children)].previous, "%s", children.to_string(ast));
        let Some(node) = node else {
            self.add_children_to_front(ast, Some(children));
            return;
        };
        ast.note_children_changed(self);
        let mut child = Some(children);
        while let Some(c) = child {
            check_argument!(ast[L(c)].parent.is_none());
            ast[L(c)].parent = Some(self);
            child = ast[L(c)].next;
        }
        let last_sibling = ast[L(children)].previous.unwrap();
        let node_after = ast[L(node)].next;
        ast[L(last_sibling)].next = node_after;
        if let Some(after) = node_after {
            ast[L(after)].previous = Some(last_sibling);
        } else {
            let first = ast[L(self)].first.unwrap();
            ast[L(first)].previous = Some(last_sibling);
        }
        ast[L(node)].next = Some(children);
        ast[L(children)].previous = Some(node);
    }
    // port: Node#replaceWith
    pub fn replace_with(self, ast: &mut Ast, replacement: NodeId) {
        self.check_attached(ast);
        replacement.check_detached(ast);
        let existing_parent = ast[L(self)].parent.unwrap();
        ast.note_children_changed(existing_parent);
        let existing_next = ast[L(self)].next;
        let existing_previous = ast[L(self)].previous.unwrap();
        replacement.srcref_if_missing(ast, self);
        ast[L(self)].parent = None;
        ast[L(replacement)].parent = Some(existing_parent);
        ast[L(self)].previous = None;
        ast[L(replacement)].previous = Some(existing_previous);
        if ast[L(existing_previous)].next.is_none() {
            ast[L(existing_parent)].first = Some(replacement);
        } else {
            ast[L(existing_previous)].next = Some(replacement);
        }
        if let Some(next) = existing_next {
            ast[L(self)].next = None;
            ast[L(next)].previous = Some(replacement);
            ast[L(replacement)].next = Some(next);
        } else {
            let first = ast[L(existing_parent)].first.unwrap();
            ast[L(first)].previous = Some(replacement);
        }
    }
    // port: Node#detach
    pub fn detach(self, ast: &mut Ast) -> Self {
        self.check_attached(ast);
        let existing_parent = ast[L(self)].parent.unwrap();
        ast.note_children_changed(existing_parent);
        let existing_next = ast[L(self)].next;
        let existing_previous = ast[L(self)].previous.unwrap();
        ast[L(self)].parent = None;
        if let Some(next) = existing_next {
            ast[L(self)].next = None;
            ast[L(next)].previous = Some(existing_previous);
        } else {
            let first = ast[L(existing_parent)].first.unwrap();
            ast[L(first)].previous = Some(existing_previous);
        }
        ast[L(self)].previous = None;
        if ast[L(existing_previous)].next.is_none() {
            ast[L(existing_parent)].first = existing_next;
        } else {
            ast[L(existing_previous)].next = existing_next;
        }
        self
    }
    // port: Node#checkAttached
    fn check_attached(self, ast: &Ast) {
        check_state!(
            ast[L(self)].parent.is_some(),
            "Has no parent: %s",
            self.to_string(ast)
        );
    }
    // port: Node#checkDetached
    fn check_detached(self, ast: &Ast) {
        check_state!(
            ast[L(self)].parent.is_none(),
            "Has parent: %s",
            self.to_string(ast)
        );
        check_state!(
            ast[L(self)].next.is_none(),
            "Has next: %s",
            self.to_string(ast)
        );
        check_state!(
            ast[L(self)].previous.is_none(),
            "Has previous: %s",
            self.to_string(ast)
        );
    }
    // port: Node#removeFirstChild
    pub fn remove_first_child(self, ast: &mut Ast) -> Option<NodeId> {
        let child = ast[L(self)].first;
        if let Some(child) = child {
            child.detach(ast);
        }
        child
    }
    // port: Node#removeChildren
    pub fn remove_children(self, ast: &mut Ast) -> Option<NodeId> {
        ast.note_children_changed(self);
        let children = ast[L(self)].first;
        let mut child = children;
        while let Some(c) = child {
            ast[L(c)].parent = None;
            child = ast[L(c)].next;
        }
        ast[L(self)].first = None;
        children
    }
    // port: Node#detachChildren
    pub fn detach_children(self, ast: &mut Ast) {
        ast.note_children_changed(self);
        let mut child = ast[L(self)].first;
        while let Some(c) = child {
            let next_child = ast[L(c)].next;
            ast[L(c)].parent = None;
            ast[L(c)].next = None;
            ast[L(c)].previous = None;
            child = next_child;
        }
        ast[L(self)].first = None;
    }
    // port: Node#lookupProperty
    pub fn lookup_property(self, ast: &Ast, prop: Prop) -> Option<Arc<PropListItem>> {
        let slot = self.arena_index();
        let mask = ast.prop_masks[slot];
        let bit = 1u64 << (prop as u8);
        if mask & bit == 0 {
            return None;
        }
        if mask & PROP_MASK_SPILLED_INLINE != 0 || INLINE_PROPS_MASK & bit == 0 {
            if let Some(item) = self.lookup_list_item_ref(ast, prop) {
                return Some(Arc::clone(item));
            }
        }
        if prop == Prop::SOURCE_FILE {
            return ast.inline_source_file(slot).map(|f| {
                PropListItem::object(
                    Prop::SOURCE_FILE as u8,
                    ObjectProp::StaticSourceFile(Arc::clone(f)),
                    None,
                )
            });
        }
        let val = self.inline_int_value_unchecked(ast, slot, mask, prop);
        (val != 0).then(|| PropListItem::int(prop as u8, val, None))
    }
    #[inline]
    pub(crate) fn lookup_list_item_ref(self, ast: &Ast, prop: Prop) -> Option<&Arc<PropListItem>> {
        let prop_type = prop as u8;
        let mut x = ast.props[self.arena_index()].as_ref();
        while let Some(item) = x {
            if item.prop_type == prop_type {
                return Some(item);
            }
            x = item.next.as_ref();
        }
        None
    }
    #[inline]
    fn inline_int_value_unchecked(self, ast: &Ast, slot: usize, mask: u64, prop: Prop) -> i32 {
        let bit = 1u64 << (prop as u8);
        if INLINE_BOOL_PROPS_MASK & bit != 0 {
            return i32::from(mask & bit != 0);
        }
        match prop {
            Prop::CONSTANT_VAR_FLAGS => ((mask >> PROP_MASK_CONST_SHIFT) & 3) as i32,
            Prop::CHANGE_TIME => ast.change_times.get(slot).copied().unwrap_or(0),
            Prop::SIDE_EFFECT_FLAGS => {
                i32::from(ast.side_effect_flags.get(slot).copied().unwrap_or(0))
            }
            _ => 0,
        }
    }
    // port: Node#clonePropsFrom
    #[inline]
    pub fn clone_props_from(self, ast: &mut Ast, other: NodeId) -> Self {
        let dst = self.arena_index();
        let src = other.arena_index();
        check_state!(
            ast.props[dst].is_none() && (ast.prop_masks[dst] & PROP_BITS_MASK) == 0,
            "Node has existing properties."
        );
        let src_mask = ast.prop_masks[src];
        ast.snapshot_watches.change(self, snapshot_watch::DOC);
        if ast.tracking_data_changes {
            ast.record_data_change_now(self);
        }
        if src_mask == 0 {
            return self;
        }
        ast.prop_masks[dst] = src_mask;
        ast.source_files[dst] = ast.source_files[src];
        // Rust-only (performance divergence): skip touching `ast.props[src]` and
        // `prop_list_summary` when all present properties are inline-only (95%+ of nodes).
        if src_mask & (!(INLINE_PROPS_MASK | PROP_MASK_CONST_BITS) | PROP_MASK_SPILLED_INLINE) != 0
            && let Some(head) = ast.props[src].clone()
        {
            if ast.preparse && PropRemapper::refers_to_nodes(&head) {
                let slot_u32 = dst as u32;
                if ast.preparse_node_prop_slots.last() != Some(&slot_u32) {
                    ast.preparse_node_prop_slots.push(slot_u32);
                }
            }
            ast.props[dst] = Some(head);
        }
        if src_mask & (1u64 << Prop::CHANGE_TIME as u8) != 0 {
            let ct = ast.change_times.get(src).copied().unwrap_or(0);
            ast.set_inline_change_time(dst, ct);
        }
        if src_mask & (1u64 << Prop::SIDE_EFFECT_FLAGS as u8) != 0 {
            let se = ast.side_effect_flags.get(src).copied().unwrap_or(0);
            ast.set_inline_side_effect_flags(dst, se);
        }
        if src_mask & TRACKED_FLAG_PROPS_MASK != 0 {
            ast.record_flag_change(self);
        }
        self
    }
    /// Rust-only: whether any node of the arena, in the tree or not, has the property `prop`.
    pub fn any_node_has_prop(ast: &Ast, prop: Prop) -> bool {
        let bit = 1u64 << prop as u8;
        // The chunks keep the loop simple enough for vector instructions.
        ast.prop_masks
            .as_slice()
            .chunks(4096)
            .any(|masks| masks.iter().fold(0, |all, mask| all | mask) & bit != 0)
    }

    /// The properties `validate_properties` checks.
    const VALIDATED_MASK: u64 = (1u64 << Prop::IS_PARENTHESIZED as u8)
        | (1u64 << Prop::ARROW_FN as u8)
        | (1u64 << Prop::ASYNC_FN as u8)
        | (1u64 << Prop::SYNTHETIC as u8)
        | (1u64 << Prop::COLOR_FROM_CAST as u8)
        | (1u64 << Prop::START_OF_OPT_CHAIN as u8)
        | (1u64 << Prop::CONSTANT_VAR_FLAGS as u8)
        | (1u64 << Prop::SYNTHESIZED_UNFULFILLED_NAME_DECLARATION as u8)
        | (1u64 << Prop::CLOSURE_UNAWARE_SHADOW as u8)
        | (1u64 << Prop::SCRIPT_JSDOC_TAGS as u8);

    /// Rust-only (performance divergence): whether this is one of the most frequent expressions, a
    /// name, property access, string, `this`, `true`, `false` or `null`, that AstValidator finds
    /// nothing wrong with, apart from the object of the property access: it has the children and
    /// the string that it must have, and no property that has to be validated (the flags of a
    /// constant are valid at a name).
    #[inline]
    pub fn is_plainly_valid(self, ast: &Ast) -> bool {
        const CONSTANT: u64 = 1u64 << Prop::CONSTANT_VAR_FLAGS as u8;
        let index = self.arena_index();
        let link = &ast.links[index];
        let string = ast.strings[index];
        let (valid, valid_props) = match link.token {
            Token::NAME => (
                link.first.is_none() && string.is_some_and(|s| !s.is_empty()),
                CONSTANT,
            ),
            Token::GETPROP => (
                string.is_some_and(|s| !s.is_empty())
                    && link
                        .first
                        .is_some_and(|object| ast[L(object)].next.is_none()),
                0,
            ),
            Token::STRINGLIT => (link.first.is_none() && string.is_some(), 0),
            Token::THIS | Token::TRUE | Token::FALSE | Token::NULL => (link.first.is_none(), 0),
            _ => (false, 0),
        };
        valid && ast.prop_masks[index] & PROP_BITS_MASK & Self::VALIDATED_MASK & !valid_props == 0
    }

    // port: Node#validateProperties
    #[inline]
    pub fn validate_properties(self, ast: &Ast, consumer: impl FnMut(String)) {
        let present = ast.prop_masks[self.arena_index()] & PROP_BITS_MASK;
        // Rust-only (performance divergence): inline only the common empty
        // check. A ROOT must still reject any property, including unvalidated ones.
        let bits = present & Self::VALIDATED_MASK;
        if bits != 0 || (present != 0 && self.is_root(ast)) {
            self.validate_property_bits(ast, bits, consumer);
        }
    }

    fn validate_property_bits(self, ast: &Ast, mut bits: u64, mut consumer: impl FnMut(String)) {
        if self.is_root(ast) {
            consumer("ROOT has properties".into());
        }
        while bits != 0 {
            let prop_type = bits.trailing_zeros() as u8;
            bits &= bits - 1;
            let prop = Prop::VALUES[prop_type as usize];
            match prop {
                Prop::IS_PARENTHESIZED => {
                    if !IR::may_be_expression(ast, self) {
                        consumer("non-expression is parenthesized".into());
                    }
                }
                Prop::ARROW_FN => {
                    if !self.is_function(ast) {
                        consumer("invalid ARROW_FN prop".into());
                    }
                }
                Prop::ASYNC_FN => {
                    if !self.is_function(ast) {
                        consumer("invalid ASYNC_FN prop".into());
                    }
                }
                Prop::SYNTHETIC => {
                    if !self.is_block(ast) {
                        consumer("invalid SYNTHETIC prop".into());
                    }
                }
                Prop::COLOR_FROM_CAST => {
                    if !self.has_color(ast) {
                        consumer("COLOR_FROM_CAST with no Color".into());
                    }
                }
                Prop::START_OF_OPT_CHAIN => {
                    if !(self.is_opt_chain_call(ast)
                        || self.is_opt_chain_get_elem(ast)
                        || self.is_opt_chain_get_prop(ast))
                    {
                        consumer("START_OF_OPT_CHAIN on non-optional Node".into());
                    }
                }
                Prop::CONSTANT_VAR_FLAGS => {
                    if !(self.is_name(ast) || self.is_import_star(ast)) {
                        consumer("invalid CONST_VAR_FLAGS".into());
                    }
                }
                Prop::SYNTHESIZED_UNFULFILLED_NAME_DECLARATION => {
                    if !self.is_var(ast) {
                        consumer(
                            "Expected all synthetic unfulfilled declarations to be `var <name>`"
                                .into(),
                        );
                    }
                }
                Prop::CLOSURE_UNAWARE_SHADOW => {
                    if !matches!(
                        self.lookup_property(ast, prop).unwrap().value,
                        PropValue::Object(ObjectProp::Node(_))
                    ) {
                        consumer("CLOSURE_UNAWARE_SHADOW property must point to a Node".into());
                    }
                }
                Prop::SCRIPT_JSDOC_TAGS => {
                    if !self.is_script(ast) {
                        consumer("SCRIPT_JSDOC_TAGS on non-SCRIPT node".into());
                    } else if !matches!(
                        self.lookup_property(ast, prop).unwrap().value,
                        PropValue::Object(ObjectProp::SeenTags(_))
                    ) {
                        consumer("SCRIPT_JSDOC_TAGS property must be a JSDocInfo.SeenTags".into());
                    }
                }
                _ => {}
            }
        }
    }
    // port: Node#rebuildListWithoutProp
    fn rebuild_list_without_prop(
        item: Option<Arc<PropListItem>>,
        prop: Prop,
    ) -> Option<Arc<PropListItem>> {
        let Some(item) = item else {
            return None;
        };
        if item.prop_type == prop as u8 {
            item.next.clone()
        } else {
            let result = Self::rebuild_list_without_prop(item.next.clone(), prop);
            if arc_option_ptr_eq(&result, &item.next) {
                Some(item)
            } else {
                Some(item.chain(result))
            }
        }
    }
    // port: Node#getProp
    pub fn get_prop(self, ast: &Ast, prop_type: Prop) -> Option<ObjectProp> {
        let slot = self.arena_index();
        let mask = ast.prop_masks[slot];
        let bit = 1u64 << (prop_type as u8);
        if mask & bit == 0 {
            return None;
        }
        if prop_type == Prop::SOURCE_FILE && mask & PROP_MASK_SPILLED_INLINE == 0 {
            return ast
                .inline_source_file(slot)
                .map(|f| ObjectProp::StaticSourceFile(Arc::clone(f)));
        }
        if let Some(item) = self.lookup_list_item_ref(ast, prop_type) {
            return Some(item.get_object_value());
        }
        if prop_type == Prop::SOURCE_FILE
            && let Some(f) = ast.inline_source_file(slot)
        {
            return Some(ObjectProp::StaticSourceFile(Arc::clone(f)));
        }
        // Present inline as an int property -> matches Java's IntPropListItem#getObjectValue.
        panic!("UnsupportedOperationException")
    }
    // port: Node#getBooleanProp
    #[inline]
    pub fn get_boolean_prop(self, ast: &Ast, prop_type: Prop) -> bool {
        self.get_int_prop(ast, prop_type) != 0
    }
    // port: Node#getIntProp
    #[inline]
    pub fn get_int_prop(self, ast: &Ast, prop_type: Prop) -> i32 {
        let slot = self.arena_index();
        let mask = ast.prop_masks[slot];
        let bit = 1u64 << (prop_type as u8);
        if mask & bit == 0 {
            return 0;
        }
        if mask & PROP_MASK_SPILLED_INLINE == 0 {
            if INLINE_BOOL_PROPS_MASK & bit != 0 {
                return 1;
            }
            match prop_type {
                Prop::CONSTANT_VAR_FLAGS => return ((mask >> PROP_MASK_CONST_SHIFT) & 3) as i32,
                Prop::CHANGE_TIME => return ast.change_times.get(slot).copied().unwrap_or(0),
                Prop::SIDE_EFFECT_FLAGS => {
                    return i32::from(ast.side_effect_flags.get(slot).copied().unwrap_or(0));
                }
                Prop::SOURCE_FILE => panic!("UnsupportedOperationException"),
                _ => {}
            }
        }
        if let Some(item) = self.lookup_list_item_ref(ast, prop_type) {
            return item.get_int_value();
        }
        if prop_type == Prop::SOURCE_FILE {
            panic!("UnsupportedOperationException");
        }
        self.inline_int_value_unchecked(ast, slot, mask, prop_type)
    }
    // port: Node#putProp
    pub fn put_prop(self, ast: &mut Ast, prop: Prop, value: Option<ObjectProp>) {
        if prop == Prop::SOURCE_FILE {
            match value {
                None => {
                    self.remove_prop(ast, Prop::SOURCE_FILE);
                    return;
                }
                Some(ObjectProp::StaticSourceFile(file)) => {
                    if let Some(id) = ast.alloc_source_file_id(Arc::clone(&file)) {
                        let slot = self.arena_index();
                        if ast.prop_masks[slot] & PROP_MASK_SPILLED_INLINE != 0
                            && self.lookup_list_item_ref(ast, Prop::SOURCE_FILE).is_some()
                        {
                            let head = ast.take_prop_list(self);
                            ast.set_prop_list_preserving_inline(
                                self,
                                Self::rebuild_list_without_prop(head, Prop::SOURCE_FILE),
                            );
                        }
                        ast.source_files[slot] = id;
                        ast.prop_masks[slot] |= SOURCE_FILE_BIT;
                        return;
                    }
                    self.remove_prop(ast, Prop::SOURCE_FILE);
                    let head = ast.take_prop_list(self);
                    ast.set_prop_list_preserving_inline(
                        self,
                        Some(PropListItem::object(
                            Prop::SOURCE_FILE as u8,
                            ObjectProp::StaticSourceFile(file),
                            head,
                        )),
                    );
                    return;
                }
                Some(other) => {
                    self.remove_prop(ast, Prop::SOURCE_FILE);
                    let head = ast.take_prop_list(self);
                    ast.set_prop_list_preserving_inline(
                        self,
                        Some(PropListItem::object(Prop::SOURCE_FILE as u8, other, head)),
                    );
                    return;
                }
            }
        }
        self.remove_prop(ast, prop);
        if let Some(value) = value {
            if prop == Prop::JSDOC_INFO {
                ast.snapshot_watches.change(self, snapshot_watch::DOC);
                ast.record_flag_change(self);
            } else if ast.data_props_mask() & (1u64 << (prop as u8)) != 0 {
                ast.record_flag_change(self);
            }
            let head = ast.take_prop_list(self);
            ast.set_prop_list_preserving_inline(
                self,
                Some(PropListItem::object(prop as u8, value, head)),
            );
        }
    }
    // port: Node#putBooleanProp
    #[inline]
    pub fn put_boolean_prop(self, ast: &mut Ast, prop_type: Prop, value: bool) {
        self.put_int_prop(ast, prop_type, if value { 1 } else { 0 });
    }
    // port: Node#putIntProp
    pub fn put_int_prop(self, ast: &mut Ast, prop: Prop, value: i32) {
        let slot = self.arena_index();
        let bit = 1u64 << (prop as u8);
        const TRACKED_INT_PROPS: u64 = (1u64 << (Prop::SIDE_EFFECT_FLAGS as u8))
            | (1u64 << (Prop::CONSTANT_VAR_FLAGS as u8))
            | (1u64 << (Prop::IS_CONSTANT_NAME as u8));
        let changed = ast.tracking_changes
            && (TRACKED_INT_PROPS | ast.data_props_mask()) & bit != 0
            && self.get_int_prop(ast, prop) != value;
        // Rust-only (performance divergence): store boolean flags, 2-bit CONSTANT_VAR_FLAGS,
        // CHANGE_TIME, and 8-bit SIDE_EFFECT_FLAGS inline without allocating `Arc<PropListItem>`.
        if INLINE_BOOL_PROPS_MASK & bit != 0 && (value == 0 || value == 1) {
            if ast.prop_masks[slot] & PROP_MASK_SPILLED_INLINE != 0
                && self.lookup_list_item_ref(ast, prop).is_some()
            {
                let head = ast.take_prop_list(self);
                ast.set_prop_list_preserving_inline(
                    self,
                    Self::rebuild_list_without_prop(head, prop),
                );
            }
            if value != 0 {
                ast.prop_masks[slot] |= bit;
            } else {
                ast.prop_masks[slot] &= !bit;
            }
            if changed {
                ast.record_flag_change(self);
            }
            return;
        }
        if prop == Prop::CONSTANT_VAR_FLAGS && (0..=3).contains(&value) {
            if ast.prop_masks[slot] & PROP_MASK_SPILLED_INLINE != 0
                && self.lookup_list_item_ref(ast, prop).is_some()
            {
                let head = ast.take_prop_list(self);
                ast.set_prop_list_preserving_inline(
                    self,
                    Self::rebuild_list_without_prop(head, prop),
                );
            }
            ast.prop_masks[slot] &= !(bit | PROP_MASK_CONST_BITS);
            if value != 0 {
                ast.prop_masks[slot] |= bit | ((value as u64) << PROP_MASK_CONST_SHIFT);
            }
            if changed {
                ast.record_flag_change(self);
            }
            return;
        }
        if prop == Prop::CHANGE_TIME {
            if ast.prop_masks[slot] & PROP_MASK_SPILLED_INLINE != 0
                && self.lookup_list_item_ref(ast, prop).is_some()
            {
                let head = ast.take_prop_list(self);
                ast.set_prop_list_preserving_inline(
                    self,
                    Self::rebuild_list_without_prop(head, prop),
                );
            }
            ast.set_inline_change_time(slot, value);
            if value != 0 {
                ast.prop_masks[slot] |= bit;
            } else {
                ast.prop_masks[slot] &= !bit;
            }
            return;
        }
        if prop == Prop::SIDE_EFFECT_FLAGS && (0..=255).contains(&value) {
            if ast.prop_masks[slot] & PROP_MASK_SPILLED_INLINE != 0
                && self.lookup_list_item_ref(ast, prop).is_some()
            {
                let head = ast.take_prop_list(self);
                ast.set_prop_list_preserving_inline(
                    self,
                    Self::rebuild_list_without_prop(head, prop),
                );
            }
            ast.set_inline_side_effect_flags(slot, value as u8);
            if value != 0 {
                ast.prop_masks[slot] |= bit;
            } else {
                ast.prop_masks[slot] &= !bit;
            }
            if changed {
                ast.record_flag_change(self);
            }
            return;
        }
        self.remove_prop_inner(ast, prop, false);
        if value != 0 {
            let head = ast.take_prop_list(self);
            ast.set_prop_list_preserving_inline(
                self,
                Some(PropListItem::int(prop as u8, value, head)),
            );
        }
        if changed {
            ast.record_flag_change(self);
        }
    }
    // port: Node#removeProp
    pub fn remove_prop(self, ast: &mut Ast, prop: Prop) {
        self.remove_prop_inner(ast, prop, true);
    }
    fn remove_prop_inner(self, ast: &mut Ast, prop: Prop, record_flag: bool) {
        let slot = self.arena_index();
        let bit = 1u64 << (prop as u8);
        let mask = ast.prop_masks[slot];
        if mask & bit == 0 {
            return;
        }
        if prop == Prop::JSDOC_INFO {
            ast.snapshot_watches.change(self, snapshot_watch::DOC);
        }
        if record_flag && (TRACKED_FLAG_PROPS_MASK | ast.data_props_mask()) & bit != 0 {
            ast.record_flag_change(self);
        }
        if INLINE_PROPS_MASK & bit != 0 {
            ast.prop_masks[slot] &= !bit;
            if prop == Prop::CONSTANT_VAR_FLAGS {
                ast.prop_masks[slot] &= !PROP_MASK_CONST_BITS;
            } else if prop == Prop::CHANGE_TIME {
                ast.set_inline_change_time(slot, 0);
            } else if prop == Prop::SIDE_EFFECT_FLAGS {
                ast.set_inline_side_effect_flags(slot, 0);
            } else if prop == Prop::SOURCE_FILE {
                ast.source_files[slot] = 0;
            }
            if mask & PROP_MASK_SPILLED_INLINE == 0
                || self.lookup_list_item_ref(ast, prop).is_none()
            {
                return;
            }
        }
        let head = ast.take_prop_list(self);
        ast.set_prop_list_preserving_inline(self, Self::rebuild_list_without_prop(head, prop));
    }
    // port: Node#nodePropertyToBit
    pub fn node_property_to_bit(prop: NodeProperty) -> i64 {
        1i64.wrapping_shl(prop.get_number() as u32)
    }
    // port: Node#setNodePropertyBit
    pub fn set_node_property_bit(bitset: i64, prop: NodeProperty) -> i64 {
        bitset | Self::node_property_to_bit(prop)
    }
    // port: Node#removeNodePropertyBit
    pub fn remove_node_property_bit(bitset: i64, prop: NodeProperty) -> i64 {
        bitset & !Self::node_property_to_bit(prop)
    }
    // port: Node#hasNodePropertyBitSet
    pub fn has_node_property_bit_set(bitset: i64, prop: NodeProperty) -> bool {
        bitset & Self::node_property_to_bit(prop) != 0
    }
    // port: Node#hasBitSet
    pub fn has_bit_set(bitset: i64, bit: i32) -> bool {
        bitset & 1i64.wrapping_shl(bit as u32) != 0
    }
    // port: Node#serializeProperties
    pub fn serialize_properties(self, ast: &Ast) -> i64 {
        let mut prop_set = 0;
        let mut bits = ast.prop_masks[self.arena_index()] & PROP_BITS_MASK;
        while bits != 0 {
            let p = bits.trailing_zeros() as u8;
            bits &= bits - 1;
            let prop = Prop::VALUES[p as usize];
            match prop {
                Prop::TYPE_BEFORE_CAST => {
                    prop_set = Self::set_node_property_bit(prop_set, NodeProperty::COLOR_FROM_CAST)
                }
                Prop::CONSTANT_VAR_FLAGS => {
                    let int_val = self.get_int_prop(ast, prop);
                    if Self::any_bit_set(int_val, ConstantVarFlags::INFERRED) {
                        prop_set = Self::set_node_property_bit(
                            prop_set,
                            NodeProperty::IS_INFERRED_CONSTANT,
                        );
                    }
                    if Self::any_bit_set(int_val, ConstantVarFlags::DECLARED) {
                        prop_set = Self::set_node_property_bit(
                            prop_set,
                            NodeProperty::IS_DECLARED_CONSTANT,
                        );
                    }
                }
                Prop::SIDE_EFFECT_FLAGS => {
                    prop_set = self
                        .set_node_property_side_effect_flags(prop_set, self.get_int_prop(ast, prop))
                }
                Prop::CLOSURE_UNAWARE_SHADOW => {
                    prop_set =
                        Self::set_node_property_bit(prop_set, NodeProperty::CLOSURE_UNAWARE_SHADOW)
                }
                _ => {
                    let is_int = (INLINE_INT_PROPS_MASK & (1u64 << p) != 0
                        && (ast.prop_masks[self.arena_index()] & PROP_MASK_SPILLED_INLINE == 0
                            || self.lookup_list_item_ref(ast, prop).is_none()))
                        || self
                            .lookup_list_item_ref(ast, prop)
                            .is_some_and(|item| matches!(item.value, PropValue::Int(_)));
                    if is_int {
                        if let Some(node_property) = PropTranslator::serialize(prop) {
                            prop_set = Self::set_node_property_bit(prop_set, node_property);
                        }
                    }
                }
            }
        }
        prop_set
    }
    // port: Node#setNodePropertySideEffectFlags
    fn set_node_property_side_effect_flags(self, mut prop_set: i64, side_effect_flags: i32) -> i64 {
        if Self::any_bit_set(side_effect_flags, SideEffectFlags::MUTATES_GLOBAL_STATE) {
            prop_set = Self::set_node_property_bit(prop_set, NodeProperty::MUTATES_GLOBAL_STATE);
        }
        if Self::any_bit_set(side_effect_flags, SideEffectFlags::MUTATES_THIS) {
            prop_set = Self::set_node_property_bit(prop_set, NodeProperty::MUTATES_THIS);
        }
        if Self::any_bit_set(side_effect_flags, SideEffectFlags::MUTATES_ARGUMENTS) {
            prop_set = Self::set_node_property_bit(prop_set, NodeProperty::MUTATES_ARGUMENTS);
        }
        if Self::any_bit_set(side_effect_flags, SideEffectFlags::THROWS) {
            prop_set = Self::set_node_property_bit(prop_set, NodeProperty::THROWS);
        }
        prop_set
    }
    // port: Node#getPropListDebugString
    pub fn get_prop_list_debug_string(self, ast: &Ast) -> String {
        let mut repr = Vec::new();
        let mut seen = 0u64;
        let mut item = ast.props[self.arena_index()].as_deref();
        while let Some(p) = item {
            seen |= 1u64 << p.prop_type;
            repr.push(format!("{:?}", Prop::VALUES[p.prop_type as usize]));
            item = p.next.as_deref();
        }
        let mut inline_only = (ast.prop_masks[self.arena_index()] & PROP_BITS_MASK) & !seen;
        while inline_only != 0 {
            let p = inline_only.trailing_zeros() as usize;
            inline_only &= inline_only - 1;
            repr.push(format!("{:?}", Prop::VALUES[p]));
        }
        repr.join("->")
    }
    // port: Node#deserializeProperties
    pub fn deserialize_properties(
        self,
        ast: &mut Ast,
        prop_set: i64,
        is_in_closure_unaware_subtree: bool,
    ) {
        if self.is_root(ast) {
            check_state!(
                ast.props[self.arena_index()].is_none()
                    && (ast.prop_masks[self.arena_index()] & PROP_BITS_MASK) == 0,
                "%s",
                self.get_prop_list_debug_string(ast)
            );
        } else {
            check_state!(
                self.validate_prop_list_tail_ordering(ast, is_in_closure_unaware_subtree),
                "Node not ready to receive properties"
            );
        }
        let mut constant_var_flags = 0;
        let mut side_effect_flags = 0;
        for i in 0..63 {
            if !Self::has_bit_set(prop_set, i) {
                continue;
            }
            let node_property = NodeProperty::for_number(i).expect("NullPointerException");
            match node_property {
                NodeProperty::IS_DECLARED_CONSTANT => {
                    constant_var_flags |= ConstantVarFlags::DECLARED
                }
                NodeProperty::IS_INFERRED_CONSTANT => {
                    constant_var_flags |= ConstantVarFlags::INFERRED
                }
                NodeProperty::MUTATES_GLOBAL_STATE => {
                    side_effect_flags |= SideEffectFlags::MUTATES_GLOBAL_STATE
                }
                NodeProperty::MUTATES_THIS => side_effect_flags |= SideEffectFlags::MUTATES_THIS,
                NodeProperty::MUTATES_ARGUMENTS => {
                    side_effect_flags |= SideEffectFlags::MUTATES_ARGUMENTS
                }
                NodeProperty::THROWS => side_effect_flags |= SideEffectFlags::THROWS,
                NodeProperty::CLOSURE_UNAWARE_SHADOW => {}
                // No longer serialized; ignored if present in older TypedAST payloads.
                NodeProperty::NON_INDEXABLE
                | NodeProperty::TRAILING_COMMA
                | NodeProperty::IS_PARENTHESIZED => {}
                _ => {
                    let prop = PropTranslator::deserialize(node_property)
                        .unwrap_or_else(|| panic!("Can not translate {node_property} to AST Prop"));
                    self.put_boolean_prop(ast, prop, true);
                }
            }
        }
        if constant_var_flags != 0 {
            self.put_int_prop(ast, Prop::CONSTANT_VAR_FLAGS, constant_var_flags);
        }
        if side_effect_flags != 0 {
            self.put_int_prop(ast, Prop::SIDE_EFFECT_FLAGS, side_effect_flags);
        }
        if ast.prop_masks[self.arena_index()] & TRACKED_FLAG_PROPS_MASK != 0 {
            ast.record_flag_change(self);
        }
        self.validate_properties(ast, |error_message| {
            panic!(
                "deserialize error: {error_message}: {}",
                self.to_string(ast)
            )
        });
    }
    // port: Node#setDeclaredTypeExpression
    pub fn set_declared_type_expression(self, ast: &mut Ast, type_expression: Option<NodeId>) {
        self.put_prop(
            ast,
            Prop::DECLARED_TYPE_EXPR,
            type_expression.map(ObjectProp::Node),
        );
    }
    // port: Node#getDeclaredTypeExpression
    pub fn get_declared_type_expression(self, ast: &Ast) -> Option<NodeId> {
        self.get_prop(ast, Prop::DECLARED_TYPE_EXPR)
            .map(|v| match v {
                ObjectProp::Node(n) => n,
                _ => panic!("ClassCastException"),
            })
    }
    // port: Node#getReflectedObject
    pub fn get_reflected_object(self, ast: &Ast) -> Option<ObjectProp> {
        self.get_prop(ast, Prop::REFLECTED_OBJECT)
    }
    // port: Node#setReflectedObject
    pub fn set_reflected_object(self, ast: &mut Ast, object: ObjectProp) {
        self.put_prop(ast, Prop::REFLECTED_OBJECT, Some(object));
    }
    // port: Node#getGenericType
    pub fn get_generic_type(self, ast: &Ast) -> Option<NodeId> {
        self.get_prop(ast, Prop::GENERIC_TYPE).map(|v| match v {
            ObjectProp::Node(n) => n,
            _ => panic!("ClassCastException"),
        })
    }
    // port: Node#setGenericType
    pub fn set_generic_type(self, ast: &mut Ast, node: NodeId) {
        self.put_prop(ast, Prop::GENERIC_TYPE, Some(ObjectProp::Node(node)));
    }
    // port: Node#getImplements
    pub fn get_implements(self, ast: &Ast) -> Option<NodeId> {
        self.get_prop(ast, Prop::IMPLEMENTS).map(|v| match v {
            ObjectProp::Node(n) => n,
            _ => panic!("ClassCastException"),
        })
    }
    // port: Node#setImplements
    pub fn set_implements(self, ast: &mut Ast, node: NodeId) {
        self.put_prop(ast, Prop::IMPLEMENTS, Some(ObjectProp::Node(node)));
    }
    // port: Node#getConstructSignature
    pub fn get_construct_signature(self, ast: &Ast) -> bool {
        self.get_boolean_prop(ast, Prop::CONSTRUCT_SIGNATURE)
    }
    // port: Node#setConstructSignature
    pub fn set_construct_signature(self, ast: &mut Ast, value: bool) {
        self.put_boolean_prop(ast, Prop::CONSTRUCT_SIGNATURE, value);
    }
    // port: Node#getAccessModifier
    pub fn get_access_modifier(self, ast: &Ast) -> Option<Visibility> {
        self.get_prop(ast, Prop::ACCESS_MODIFIER).map(|v| match v {
            ObjectProp::Opaque(value) => value
                .as_ref()
                .as_any()
                .downcast_ref::<Visibility>()
                .copied()
                .expect("ClassCastException"),
            _ => panic!("ClassCastException"),
        })
    }
    // port: Node#setAccessModifier
    pub fn set_access_modifier(self, ast: &mut Ast, visibility: Visibility) {
        self.put_prop(
            ast,
            Prop::ACCESS_MODIFIER,
            Some(ObjectProp::Opaque(Arc::new(visibility))),
        );
    }
    // port: Node#getFeatureSet
    pub fn get_feature_set(self, ast: &Ast) -> Option<ObjectProp> {
        self.get_prop(ast, Prop::FEATURE_SET)
    }
    // port: Node#setFeatureSet
    pub fn set_feature_set(self, ast: &mut Ast, feature_set: Option<ObjectProp>) {
        self.put_prop(ast, Prop::FEATURE_SET, feature_set);
    }
    // port: Node#getScriptJsDocTags
    pub fn get_script_jsdoc_tags(self, ast: &Ast) -> Option<SeenTags> {
        check_state!(
            self.is_script(ast),
            "SCRIPT_JSDOC_TAGS can only be read on SCRIPT nodes: %s",
            self.to_string(ast)
        );
        self.get_prop(ast, Prop::SCRIPT_JSDOC_TAGS)
            .map(|v| match v {
                ObjectProp::SeenTags(tags) => tags,
                _ => panic!("ClassCastException"),
            })
    }
    // port: Node#setScriptJsDocTags
    pub fn set_script_jsdoc_tags(self, ast: &mut Ast, tags: SeenTags) {
        check_state!(
            self.is_script(ast),
            "SCRIPT_JSDOC_TAGS can only be set on SCRIPT nodes: %s",
            self.to_string(ast)
        );
        self.put_prop(
            ast,
            Prop::SCRIPT_JSDOC_TAGS,
            Some(ObjectProp::SeenTags(tags)),
        );
    }
    // port: Node#clearScriptJsDocTags
    pub fn clear_script_jsdoc_tags(self, ast: &mut Ast) {
        check_state!(
            self.is_script(ast),
            "SCRIPT_JSDOC_TAGS can only be cleared on SCRIPT nodes: %s",
            self.to_string(ast)
        );
        self.remove_prop(ast, Prop::SCRIPT_JSDOC_TAGS);
    }
    // port: Node#removeDirectEvalProp
    pub fn remove_direct_eval_prop(self, ast: &mut Ast) {
        self.remove_prop(ast, Prop::DIRECT_EVAL);
    }
    /// Clear the three type properties discarded when switching to optimization colors.
    /// Most nodes have none of them.
    pub fn clear_type_declaration_props(self, ast: &mut Ast) {
        const MASK: u64 = (1 << Prop::TYPE_BEFORE_CAST as u8)
            | (1 << Prop::DECLARED_TYPE_EXPR as u8)
            | (1 << Prop::TYPEDEF_TYPE as u8);
        if ast.prop_masks[self.arena_index()] & MASK != 0 {
            self.remove_prop(ast, Prop::TYPE_BEFORE_CAST);
            self.remove_prop(ast, Prop::DECLARED_TYPE_EXPR);
            self.remove_prop(ast, Prop::TYPEDEF_TYPE);
        }
    }

    // port: Node#setJSTypeBeforeCast
    pub fn set_jstype_before_cast(self, ast: &mut Ast, t: Option<TypeId>) {
        self.put_prop(ast, Prop::TYPE_BEFORE_CAST, t.map(ObjectProp::JSType));
    }
    // port: Node#getJSTypeBeforeCast
    pub fn get_jstype_before_cast(self, ast: &Ast) -> Option<TypeId> {
        self.get_prop(ast, Prop::TYPE_BEFORE_CAST).map(|v| match v {
            ObjectProp::JSType(t) => t,
            _ => panic!("ClassCastException"),
        })
    }
    // port: Node#setColorFromTypeCast
    pub fn set_color_from_type_cast(self, ast: &mut Ast) {
        check_state!(self.has_color(ast), "Only use on nodes with colors present");
        self.put_boolean_prop(ast, Prop::COLOR_FROM_CAST, true);
    }
    // port: Node#isColorFromTypeCast
    pub fn is_color_from_type_cast(self, ast: &Ast) -> bool {
        self.get_boolean_prop(ast, Prop::COLOR_FROM_CAST)
    }
    // port: Node#getSortedPropTypes
    fn get_sorted_prop_types(self, ast: &Ast) -> Vec<u8> {
        let mut bits = ast.prop_masks[self.arena_index()] & PROP_BITS_MASK;
        let mut keys = Vec::with_capacity(bits.count_ones() as usize);
        while bits != 0 {
            keys.push(bits.trailing_zeros() as u8);
            bits &= bits - 1;
        }
        keys
    }
    // port: Node#getDouble
    #[inline]
    pub fn get_double(self, ast: &Ast) -> f64 {
        let bits = ast[L(self)].subtree_size_and_kind;
        match NodeKindTag::from_bits(bits) {
            NodeKindTag::InlineNumber => f64::from(bits & NodeKindTag::SUBTREE_SIZE_MASK),
            NodeKindTag::Number => self.get_double_slow(ast),
            _ => panic!("ClassCastException"),
        }
    }
    #[cold]
    #[inline(never)]
    fn get_double_slow(self, ast: &Ast) -> f64 {
        if let Some(OtherNodeKind::Number(number)) = ast.other_kinds.get(&self) {
            return *number;
        }
        panic!("ClassCastException")
    }
    // port: Node#setDouble
    pub fn set_double(self, ast: &mut Ast, x: f64) {
        check_state!(!x.is_nan(), "%s", double_to_string(x));
        check_state!(JSCompDoubles::is_positive(x), "%s", double_to_string(x));
        ast.note_payload_mut(self);
        let tag = ast[L(self)].kind_tag();
        if tag == NodeKindTag::InlineNumber || tag == NodeKindTag::Number {
            if ast[L(self)].first.is_none()
                && let Some(small) = try_inline_number(x)
            {
                if tag == NodeKindTag::Number {
                    ast.other_kinds.remove(&self);
                }
                ast[L(self)].subtree_size_and_kind = NodeLinks::pack_inline_number(small);
            } else {
                if tag == NodeKindTag::InlineNumber {
                    ast[L(self)].subtree_size_and_kind = NodeLinks::pack_kind(NodeKindTag::Number);
                }
                ast.other_kinds.insert(self, OtherNodeKind::Number(x));
            }
        } else {
            panic!("ClassCastException")
        }
        if ast.tracking_data_changes {
            ast.record_data_change_now(self);
        }
    }
    // port: Node#getBigInt
    pub fn get_big_int(self, ast: &Ast) -> Arc<BigInt> {
        if ast[L(self)].kind_tag() == NodeKindTag::BigInt
            && let Some(OtherNodeKind::BigInt(bigint)) = ast.other_kinds.get(&self)
        {
            return bigint.clone();
        }
        panic!("ClassCastException")
    }
    // port: Node#setBigInt
    pub fn set_big_int(self, ast: &mut Ast, number: impl Into<Arc<BigInt>>) {
        let number = number.into();
        check_state!(number.sign() != Sign::Minus, "%s", number);
        ast.note_payload_mut(self);
        if ast[L(self)].kind_tag() == NodeKindTag::BigInt
            && let Some(OtherNodeKind::BigInt(bigint)) = ast.other_kinds.get_mut(&self)
        {
            *bigint = number;
        } else {
            panic!("ClassCastException")
        }
        if ast.tracking_data_changes {
            ast.record_data_change_now(self);
        }
    }
    // port: Node#getString
    #[inline]
    pub fn get_string(self, ast: &Ast) -> JsString {
        self.get_string_ref(ast).clone()
    }
    // port: Node#getString
    /// Rust-only: `get_string` by reference, for readers that need no owned copy (saves the
    /// reference-count traffic of a clone).
    #[inline]
    pub fn get_string_ref(self, ast: &Ast) -> &JsString {
        if let Some(s) = ast.strings[self.arena_index()] {
            return s;
        }
        self.get_string_ref_slow(ast)
    }
    #[cold]
    #[inline(never)]
    fn get_string_ref_slow(self, ast: &Ast) -> &JsString {
        if ast[L(self)].kind_tag() == NodeKindTag::OwnedString
            && let Some(OtherNodeKind::OwnedString(s)) = ast.other_kinds.get(&self)
        {
            return s;
        }
        panic!("ClassCastException")
    }

    /// Returns the StringNode payload when inspecting possibly detached or repurposed nodes.
    #[inline]
    pub fn string_payload(self, ast: &Ast) -> Option<&JsString> {
        if !ast.has_owned_strings {
            return ast.strings[self.arena_index()];
        }
        ast.strings[self.arena_index()].or_else(|| self.owned_string_payload(ast))
    }
    #[cold]
    #[inline(never)]
    fn owned_string_payload(self, ast: &Ast) -> Option<&JsString> {
        if ast[L(self)].kind_tag() == NodeKindTag::OwnedString
            && let Some(OtherNodeKind::OwnedString(s)) = ast.other_kinds.get(&self)
        {
            return Some(s);
        }
        None
    }
    // port: Node#setString
    pub fn set_string(self, ast: &mut Ast, s: impl Into<JsString>) {
        ast.record_scope_change(self);
        Self::store_string(ast, self, RhinoStringPool::add_or_get(s));
    }
    /// Rust-only: stores the string of a string node, the one place that writes it (so that the
    /// presence summary sees it).
    fn store_string(ast: &mut Ast, n: NodeId, s: JsString) {
        if n.is_name(ast) {
            let bit = if n.get_parent(ast).is_some_and(|p| p.is_param_list(ast))
                && !n.has_children(ast)
            {
                snapshot_watch::PARAM_NAME
                    | if s.is_empty() {
                        snapshot_watch::NAME
                    } else {
                        0
                    }
            } else {
                snapshot_watch::NAME
            };
            ast.snapshot_watches.change(n, bit);
        } else {
            ast.snapshot_watches.change(n, snapshot_watch::STRUCTURE);
        }
        let slot = n.arena_index();
        match ast.links[slot].kind_tag() {
            NodeKindTag::String | NodeKindTag::OwnedString => {
                ast.presence.note_string(&s);
                if let Some(static_s) = s.as_static_ref() {
                    if ast.links[slot].kind_tag() == NodeKindTag::OwnedString {
                        ast.other_kinds.remove(&n);
                        ast.links[slot].set_kind_tag(NodeKindTag::String);
                    }
                    ast.strings[slot] = Some(static_s);
                } else {
                    ast.links[slot].set_kind_tag(NodeKindTag::OwnedString);
                    ast.strings[slot] = None;
                    ast.has_owned_strings = true;
                    ast.other_kinds
                        .insert(n, OtherNodeKind::OwnedString(Box::new(s)));
                }
            }
            _ => panic!("ClassCastException"),
        }
    }
    // port: Node#setStringFromStringPool
    pub fn set_string_from_string_pool(
        self,
        ast: &mut Ast,
        pool: &LazyInternedStringList,
        offset: i32,
    ) {
        ast.record_scope_change(self);
        Self::store_string(ast, self, pool.get(offset));
    }
    // port: Node#getRawString
    pub fn get_raw_string(self, ast: &Ast) -> JsString {
        if ast[L(self)].kind_tag() == NodeKindTag::TemplateLiteralSubstring
            && let Some(OtherNodeKind::TemplateLiteralSubstring(strings)) =
                ast.other_kinds.get(&self)
        {
            return strings.raw.clone();
        }
        panic!("ClassCastException")
    }
    // port: Node#getCookedString
    pub fn get_cooked_string(self, ast: &Ast) -> Option<JsString> {
        if ast[L(self)].kind_tag() == NodeKindTag::TemplateLiteralSubstring
            && let Some(OtherNodeKind::TemplateLiteralSubstring(strings)) =
                ast.other_kinds.get(&self)
        {
            return strings.cooked.clone();
        }
        panic!("ClassCastException")
    }
    // port: Node#toString()
    pub fn to_string(self, ast: &Ast) -> String {
        self.to_string_with_options(ast, true, true, true)
    }
    // port: Node#toString(boolean, boolean, boolean)
    pub fn to_string_with_options(
        self,
        ast: &Ast,
        print_source: bool,
        print_annotations: bool,
        print_type: bool,
    ) -> String {
        crate::java_lang::charset::utf8_encoded_text(
            self.to_string_with_options_utf16(ast, print_source, print_annotations, print_type)
                .as_units(),
        )
    }
    // port: Node#toString
    pub fn to_string_utf16(self, ast: &Ast) -> JsString {
        self.to_string_with_options_utf16(ast, true, true, true)
    }
    // port: Node#toString(boolean, boolean, boolean)
    pub fn to_string_with_options_utf16(
        self,
        ast: &Ast,
        print_source: bool,
        print_annotations: bool,
        print_type: bool,
    ) -> JsString {
        self.to_string_with_options_and_types_utf16(
            ast,
            print_source,
            print_annotations,
            print_type,
            &mut no_registry_jstype_printer,
        )
    }
    // port: Node#toString(boolean, boolean, boolean)
    /// `toString(printSource, printAnnotations, printType)` with a registry-aware JSType
    /// printer (see [`JSTypePrinter`]).
    pub fn to_string_with_options_and_types_utf16(
        self,
        ast: &Ast,
        print_source: bool,
        print_annotations: bool,
        print_type: bool,
        type_printer: &mut JSTypePrinter<'_>,
    ) -> JsString {
        let mut sb = crate::java_lang::string_builder::StringBuilder::new();
        self.to_string_into(
            ast,
            &mut sb,
            print_source,
            print_annotations,
            print_type,
            type_printer,
        );
        sb.to_js_string()
    }
    // port: Node#toString(StringBuilder, boolean, boolean, boolean)
    fn to_string_into(
        self,
        ast: &Ast,
        sb: &mut crate::java_lang::string_builder::StringBuilder,
        print_source: bool,
        print_annotations: bool,
        print_type: bool,
        type_printer: &mut JSTypePrinter<'_>,
    ) {
        use fmt::Write;
        write!(sb, "{}", ast[L(self)].token).unwrap();
        if matches!(
            ast[L(self)].kind_tag(),
            NodeKindTag::String | NodeKindTag::OwnedString
        ) {
            sb.write_char(' ').unwrap();
            sb.append(&self.get_string(ast));
        } else if ast[L(self)].token == Token::FUNCTION {
            sb.write_char(' ').unwrap();
            if ast[L(self)]
                .first
                .is_none_or(|f| ast[L(f)].token != Token::NAME)
            {
                sb.write_str("<invalid>").unwrap();
            } else {
                sb.append(&ast[L(self)].first.unwrap().get_string(ast));
            }
        } else if ast[L(self)].token == Token::NUMBER {
            write!(sb, " {}", double_to_string(self.get_double(ast))).unwrap();
        }
        if print_source {
            let lineno = self.get_lineno(ast);
            if lineno != -1 {
                write!(sb, " {lineno}:{} ", self.get_charno(ast)).unwrap();
            }
            if ast[C(self)].length != 0 {
                write!(sb, " [length: {}]", ast[C(self)].length).unwrap();
            }
        }
        if print_annotations {
            for key in self.get_sorted_prop_types(ast) {
                let prop = Prop::VALUES[key as usize];
                if prop == Prop::CLOSURE_UNAWARE_SHADOW {
                    sb.write_str(" [is_shadow_host]").unwrap();
                    continue;
                }
                if prop == Prop::SCRIPT_JSDOC_TAGS {
                    continue;
                }
                let x = self.lookup_property(ast, prop).unwrap();
                write!(sb, " [{}: ", format!("{prop:?}").to_ascii_lowercase()).unwrap();
                sb.append(&x.to_string_with_types_utf16(ast, type_printer));
                sb.write_char(']').unwrap();
            }
            if let Some(id) = ast[C(self)].original_name {
                sb.write_str(" [original_name: ").unwrap();
                sb.append(ast.original_name(id));
                sb.write_char(']').unwrap();
            }
        }
        if print_type && let Some(ty) = ast.node_type(self) {
            match ty {
                NodeTypeRef::Color(color) => write!(sb, " : {color}").unwrap(),
                NodeTypeRef::JSType(t) => {
                    let type_string = type_printer(t);
                    sb.write_str(" : ").unwrap();
                    sb.append(&type_string);
                }
            }
        }
    }
    // port: Node#createJsonPair
    fn create_json_pair(name: &str, value: &JsString) -> JsString {
        JsString::from(format!("\"{name}\":\""))
            .concat(value)
            .concat(&"\"".into())
    }
    // port: Node#createJsonPairRawValue
    fn create_json_pair_raw_value(name: &str, value: &str) -> String {
        format!("\"{name}\":{value}")
    }
    // port: Node#toJson
    fn to_json(
        self,
        ast: &Ast,
        sb: &mut crate::java_lang::string_builder::StringBuilder,
        type_printer: &mut JSTypePrinter<'_>,
    ) -> fmt::Result {
        use fmt::Write;
        sb.write_char('{')?;
        sb.append(&Self::create_json_pair(
            "token",
            &ast[L(self)].token.to_string().into(),
        ));
        if matches!(
            ast[L(self)].kind_tag(),
            NodeKindTag::String | NodeKindTag::OwnedString
        ) {
            sb.write_char(',')?;
            sb.append(&Self::create_json_pair("string", &self.get_string(ast)));
        } else if ast[L(self)].token == Token::FUNCTION {
            sb.write_char(',')?;
            let name = if ast[L(self)]
                .first
                .is_none_or(|f| ast[L(f)].token != Token::NAME)
            {
                "<invalid>".into()
            } else {
                ast[L(self)].first.unwrap().get_string(ast)
            };
            sb.append(&Self::create_json_pair("functionName", &name));
        } else if ast[L(self)].token == Token::NUMBER {
            sb.write_char(',')?;
            sb.append(&Self::create_json_pair(
                "number",
                &double_to_string(self.get_double(ast)).into(),
            ));
        }
        let lineno = self.get_lineno(ast);
        if lineno != -1 {
            sb.write_str(",\"sourceLocation\":{")?;
            sb.write_str(&Self::create_json_pair_raw_value(
                "line",
                &lineno.to_string(),
            ))?;
            sb.write_char(',')?;
            sb.write_str(&Self::create_json_pair_raw_value(
                "col",
                &self.get_charno(ast).to_string(),
            ))?;
            if ast[C(self)].length != 0 {
                sb.write_char(',')?;
                sb.write_str(&Self::create_json_pair_raw_value(
                    "length",
                    &ast[C(self)].length.to_string(),
                ))?;
            }
            sb.write_char('}')?;
        }
        if let Some(id) = ast[C(self)].original_name {
            sb.write_char(',')?;
            sb.append(&Self::create_json_pair(
                "original_name",
                ast.original_name(id),
            ));
        }
        let keys = self.get_sorted_prop_types(ast);
        if !keys.is_empty() {
            sb.write_str(",\"props\":{")?;
            for (i, key) in keys.iter().enumerate() {
                let prop = Prop::VALUES[*key as usize];
                let x = self.lookup_property(ast, prop).unwrap();
                sb.append(&Self::create_json_pair(
                    &format!("{prop:?}").to_ascii_lowercase(),
                    &x.to_string_with_types_utf16(ast, type_printer)
                        .replace(&"\n".into(), &"\\n".into())
                        .replace(&"\"".into(), &"\\\"".into()),
                ));
                if i + 1 < keys.len() {
                    sb.write_char(',')?;
                }
            }
            sb.write_char('}')?;
        }
        if let Some(ty) = ast.node_type(self) {
            match ty {
                NodeTypeRef::Color(color) => {
                    sb.write_char(',')?;
                    sb.append(&Self::create_json_pair(
                        "typeString",
                        &color.to_string().replace('"', "\\\"").into(),
                    ));
                }
                NodeTypeRef::JSType(t) => {
                    let type_string = type_printer(t);
                    sb.write_char(',')?;
                    sb.append(&Self::create_json_pair(
                        "typeString",
                        &type_string.replace(&"\"".into(), &"\\\"".into()),
                    ));
                }
            }
        }
        if ast[L(self)].first.is_some() {
            sb.write_str(",\"children\":[")?;
            let mut child = ast[L(self)].first;
            while let Some(c) = child {
                c.to_json(ast, sb, type_printer)?;
                if ast[L(c)].next.is_some() {
                    sb.write_char(',')?;
                }
                child = ast[L(c)].next;
            }
            sb.write_char(']')?;
        }
        sb.write_char('}')
    }
    // port: Node#toStringTree
    pub fn to_string_tree(self, ast: &Ast) -> String {
        self.to_string_tree_impl(ast)
    }
    // port: Node#toStringTreeImpl
    fn to_string_tree_impl(self, ast: &Ast) -> String {
        crate::java_lang::charset::utf8_encoded_text(self.to_string_tree_utf16(ast).as_units())
    }
    // port: Node#toStringTree
    pub fn to_string_tree_utf16(self, ast: &Ast) -> JsString {
        self.to_string_tree_with_types_utf16(ast, &mut no_registry_jstype_printer)
    }
    // port: Node#toStringTree
    /// `toStringTree` with a registry-aware JSType printer (see [`JSTypePrinter`]).
    pub fn to_string_tree_with_types(
        self,
        ast: &Ast,
        type_printer: &mut JSTypePrinter<'_>,
    ) -> String {
        crate::java_lang::charset::utf8_encoded_text(
            self.to_string_tree_with_types_utf16(ast, type_printer)
                .as_units(),
        )
    }
    // port: Node#toStringTree
    /// `toStringTree` with a registry-aware JSType printer (see [`JSTypePrinter`]).
    pub fn to_string_tree_with_types_utf16(
        self,
        ast: &Ast,
        type_printer: &mut JSTypePrinter<'_>,
    ) -> JsString {
        let mut sb = crate::java_lang::string_builder::StringBuilder::new();
        Self::to_string_tree_helper(ast, self, 0, &mut sb, type_printer)
            .unwrap_or_else(|e| panic!("Should not happen\n{e}"));
        sb.to_js_string()
    }
    // port: Node#appendStringTree
    pub fn append_string_tree(self, ast: &Ast, appendable: &mut impl fmt::Write) -> fmt::Result {
        appendable.write_str(&crate::java_lang::charset::utf8_encoded_text(
            self.to_string_tree_utf16(ast).as_units(),
        ))
    }
    // port: Node#toStringTreeHelper
    fn to_string_tree_helper(
        ast: &Ast,
        n: NodeId,
        level: i32,
        sb: &mut crate::java_lang::string_builder::StringBuilder,
        type_printer: &mut JSTypePrinter<'_>,
    ) -> fmt::Result {
        use fmt::Write;
        for _ in 0..level {
            sb.write_str("    ")?;
        }
        sb.append(&n.to_string_with_options_and_types_utf16(ast, true, true, true, type_printer));
        sb.write_char('\n')?;
        let mut cursor = ast[L(n)].first;
        while let Some(c) = cursor {
            Self::to_string_tree_helper(ast, c, level + 1, sb, type_printer)?;
            cursor = ast[L(c)].next;
        }
        if let Some(shadow) = n.get_closure_unaware_shadow(ast) {
            Self::to_string_tree_helper(ast, shadow, level + 1, sb, type_printer)?;
        }
        Ok(())
    }
    // port: Node#appendJsonTree
    pub fn append_json_tree(self, ast: &Ast, appendable: &mut impl fmt::Write) -> fmt::Result {
        appendable.write_str(&crate::java_lang::charset::utf8_encoded_text(
            self.to_json_tree_utf16(ast).as_units(),
        ))
    }
    // port: Node#appendJsonTree
    pub fn to_json_tree_utf16(self, ast: &Ast) -> JsString {
        self.to_json_tree_with_types_utf16(ast, &mut no_registry_jstype_printer)
    }
    // port: Node#appendJsonTree
    /// `appendJsonTree` with a registry-aware JSType printer (see [`JSTypePrinter`]).
    pub fn to_json_tree_with_types_utf16(
        self,
        ast: &Ast,
        type_printer: &mut JSTypePrinter<'_>,
    ) -> JsString {
        let mut sb = crate::java_lang::string_builder::StringBuilder::new();
        Self::to_json_tree_helper(ast, self, &mut sb, type_printer).unwrap();
        sb.to_js_string()
    }
    // port: Node#toJsonTreeHelper
    fn to_json_tree_helper(
        ast: &Ast,
        n: NodeId,
        sb: &mut crate::java_lang::string_builder::StringBuilder,
        type_printer: &mut JSTypePrinter<'_>,
    ) -> fmt::Result {
        n.to_json(ast, sb, type_printer)
    }
    // port: Node#setStaticSourceFileFrom
    pub fn set_static_source_file_from(self, ast: &mut Ast, other: NodeId) {
        let other_slot = other.arena_index();
        let other_mask = ast.prop_masks[other_slot];
        if other_mask & SOURCE_FILE_BIT == 0 {
            self.remove_prop(ast, Prop::SOURCE_FILE);
            return;
        }
        let other_id = ast.source_files[other_slot];
        if other_id != 0
            && (other_mask & PROP_MASK_SPILLED_INLINE == 0
                || other.lookup_list_item_ref(ast, Prop::SOURCE_FILE).is_none())
        {
            let self_slot = self.arena_index();
            if ast.prop_masks[self_slot] & PROP_MASK_SPILLED_INLINE != 0
                && self.lookup_list_item_ref(ast, Prop::SOURCE_FILE).is_some()
            {
                let head = ast.take_prop_list(self);
                ast.set_prop_list_preserving_inline(
                    self,
                    Self::rebuild_list_without_prop(head, Prop::SOURCE_FILE),
                );
            }
            ast.source_files[self_slot] = other_id;
            ast.prop_masks[self_slot] |= SOURCE_FILE_BIT;
            return;
        }
        let self_slot = self.arena_index();
        if ast.props[other_slot].is_some()
            && ast.props[self_slot]
                .as_ref()
                .is_none_or(|p| p.prop_type == Prop::SOURCE_FILE as u8 && p.next.is_none())
        {
            // Rust-only: the list is walked by reference; only its tail is cloned.
            let mut tail = ast.props[other_slot].as_ref().unwrap();
            while let Some(next) = &tail.next {
                tail = next;
            }
            if tail.prop_type == Prop::SOURCE_FILE as u8 {
                let tail = tail.clone();
                ast.source_files[self_slot] = 0;
                ast.set_prop_list_preserving_inline(self, Some(tail));
                return;
            }
        }
        self.set_static_source_file(ast, other.get_static_source_file(ast));
    }
    // port: Node#setStaticSourceFile
    pub fn set_static_source_file(
        self,
        ast: &mut Ast,
        file: Option<Arc<dyn StaticSourceFile>>,
    ) -> Self {
        self.put_prop(
            ast,
            Prop::SOURCE_FILE,
            file.map(ObjectProp::StaticSourceFile),
        );
        self
    }
    // port: Node#setSourceFileForTesting
    pub fn set_source_file_for_testing(self, ast: &mut Ast, name: impl Into<String>) {
        self.put_prop(
            ast,
            Prop::SOURCE_FILE,
            Some(ObjectProp::StaticSourceFile(Arc::new(
                SimpleSourceFile::new(name, SourceKind::STRONG),
            ))),
        );
    }
    // port: Node#getSourceFileName
    pub fn get_source_file_name(self, ast: &Ast) -> Option<String> {
        self.get_static_source_file_ref(ast)
            .map(|f| f.get_name().into())
    }
    // port: Node#getStaticSourceFile
    pub fn get_static_source_file(self, ast: &Ast) -> Option<Arc<dyn StaticSourceFile>> {
        self.get_static_source_file_ref(ast).cloned()
    }
    /// Rust-only (performance divergence): O(1) check for `get_static_source_file_ref().is_some()`
    /// without touching `source_file_table`.
    #[inline]
    pub fn has_source_file(self, ast: &Ast) -> bool {
        ast.prop_masks[self.arena_index()] & SOURCE_FILE_BIT != 0
    }
    /// Rust-only (performance divergence): inline `Prop::SOURCE_FILE` table index (`> 0`) when the
    /// source file is stored inline and not spilled, else `0`.
    #[inline]
    pub fn inline_source_file_id(self, ast: &Ast) -> u16 {
        let slot = self.arena_index();
        let mask = ast.prop_masks[slot];
        if mask & SOURCE_FILE_BIT != 0 && mask & PROP_MASK_SPILLED_INLINE == 0 {
            ast.source_files[slot]
        } else {
            0
        }
    }
    // port: Node#getStaticSourceFile
    /// Rust-only: `get_static_source_file` by reference (no reference-count traffic).
    #[inline]
    pub fn get_static_source_file_ref(self, ast: &Ast) -> Option<&Arc<dyn StaticSourceFile>> {
        let slot = self.arena_index();
        let mask = ast.prop_masks[slot];
        if mask & SOURCE_FILE_BIT == 0 {
            return None;
        }
        if mask & PROP_MASK_SPILLED_INLINE == 0 {
            return ast.inline_source_file(slot);
        }
        if let Some(item) = self.lookup_list_item_ref(ast, Prop::SOURCE_FILE) {
            return Some(match &item.value {
                PropValue::Object(ObjectProp::StaticSourceFile(f)) => f,
                PropValue::Object(_) => panic!("ClassCastException"),
                PropValue::Int(_) => panic!("UnsupportedOperationException"),
            });
        }
        ast.inline_source_file(slot)
    }
    // port: Node#setInputId
    pub fn set_input_id(self, ast: &mut Ast, input_id: Option<Arc<InputId>>) {
        self.put_prop(ast, Prop::INPUT_ID, input_id.map(ObjectProp::InputId));
    }
    // port: Node#getInputId
    pub fn get_input_id(self, ast: &Ast) -> Option<Arc<InputId>> {
        self.get_prop(ast, Prop::INPUT_ID).map(|v| match v {
            ObjectProp::InputId(i) => i,
            _ => panic!("ClassCastException"),
        })
    }
    // port: Node#getOriginalName
    #[inline]
    pub fn get_original_name(self, ast: &Ast) -> Option<JsString> {
        ast[C(self)]
            .original_name
            .map(|id| ast.original_name(id).clone())
    }
    /// Rust-only (performance divergence): borrow the original name without cloning `JsString`.
    #[inline]
    pub fn get_original_name_ref(self, ast: &Ast) -> Option<&JsString> {
        ast[C(self)].original_name.map(|id| ast.original_name(id))
    }
    /// Rust-only (performance divergence): borrow the original name as a compact key (24-bit pool
    /// ID when interned, `&JsString` otherwise) without touching `INTERNED_CHUNKS`.
    #[inline]
    pub fn get_original_name_key(self, ast: &Ast) -> Option<OriginalNameRef<'_>> {
        ast[C(self)].original_name.map(|id| {
            if id.is_interned() {
                OriginalNameRef::Interned(id.interned_pool_id())
            } else {
                OriginalNameRef::Other(&ast.original_names[id.index()].0)
            }
        })
    }
    /// Rust-only (performance divergence): read `(lineno, charno, original_name_key)` in a single
    /// `Ast::cold` lookup, returning `None` when the node has no source line (`lineno_charno == -1`).
    #[inline]
    pub fn source_pos_and_original_name_key(
        self,
        ast: &Ast,
    ) -> Option<(i32, i32, Option<OriginalNameRef<'_>>)> {
        let cold = &ast.cold[self.arena_index()];
        let lc = cold.lineno_charno;
        if lc == -1 {
            return None;
        }
        let lineno = (lc as u32 >> Self::CHARNO_BITS) as i32;
        let charno = lc & Self::MAX_COLUMN_NUMBER;
        let orig = cold.original_name.map(|id| {
            if id.is_interned() {
                OriginalNameRef::Interned(id.interned_pool_id())
            } else {
                OriginalNameRef::Other(&ast.original_names[id.index()].0)
            }
        });
        Some((lineno, charno, orig))
    }
    // port: Node#setOriginalName
    pub fn set_original_name(self, ast: &mut Ast, s: Option<JsString>) {
        Self::store_original_name(ast, self, s.map(RhinoStringPool::add_or_get));
    }
    /// Rust-only: stores the original name of a node; with `store_string`, the writes of node
    /// strings that the presence summary sees. (`copy_base_node_fields`, `srcref` and `srcref_if_missing`
    /// methods copy the original name of another node of the arena, which it has seen already.)
    fn store_original_name(ast: &mut Ast, n: NodeId, s: Option<JsString>) {
        if let Some(s) = &s {
            ast.presence.note_string(s);
        }
        ast[C(n)].original_name = s.map(|s| ast.original_name_id(OriginalName(s)));
    }
    // port: Node#setOriginalNameFromStringPool
    pub fn set_original_name_from_string_pool(
        self,
        ast: &mut Ast,
        pool: &LazyInternedStringList,
        offset: i32,
    ) {
        Self::store_original_name(ast, self, Some(pool.get(offset)));
    }
    // port: Node#setOriginalNameFromName
    #[inline]
    pub fn set_original_name_from_name(self, ast: &mut Ast, name: NodeId) {
        if ast[L(name)].kind_tag() == NodeKindTag::String
            && let Some(static_s) = ast.strings[name.arena_index()]
            && let Some(pool_id) = static_s.interned_pool_id()
        {
            // `name` already lives in `ast`, so `ast.presence` has already seen `static_s`.
            ast[C(self)].original_name = Some(OriginalNameId::from_interned_pool_id(pool_id));
            return;
        }
        let name = name.get_string(ast);
        Self::store_original_name(ast, self, Some(name));
    }
    // port: Node#isIndexable
    pub fn is_indexable(self, ast: &Ast) -> bool {
        !self.get_boolean_prop(ast, Prop::NON_INDEXABLE)
    }
    // port: Node#makeNonIndexable
    pub fn make_non_indexable(self, ast: &mut Ast) {
        self.put_boolean_prop(ast, Prop::NON_INDEXABLE, true);
    }
    // port: Node#makeNonIndexableRecursive
    pub fn make_non_indexable_recursive(self, ast: &mut Ast) {
        self.make_non_indexable(ast);
        let mut child = ast[L(self)].first;
        while let Some(c) = child {
            c.make_non_indexable_recursive(ast);
            child = ast[L(c)].next;
        }
    }
    // port: Node#isFromExterns
    pub fn is_from_externs(self, ast: &Ast) -> bool {
        self.get_static_source_file_ref(ast)
            .is_some_and(|f| f.is_extern())
    }
    // port: Node#isClosureUnawareCode
    pub fn is_closure_unaware_code(self, ast: &Ast) -> bool {
        self.get_static_source_file_ref(ast)
            .is_some_and(|f| f.is_closure_unaware_code())
    }
    // port: Node#getLength
    #[inline]
    pub fn get_length(self, ast: &Ast) -> i32 {
        ast[C(self)].length
    }
    // port: Node#setLength
    pub fn set_length(self, ast: &mut Ast, length: i32) {
        ast[C(self)].length = length;
    }
    // port: Node#getLineno
    #[inline]
    pub fn get_lineno(self, ast: &Ast) -> i32 {
        if ast[C(self)].lineno_charno == -1 {
            -1
        } else {
            (ast[C(self)].lineno_charno as u32 >> Self::CHARNO_BITS) as i32
        }
    }
    // port: Node#getCharno
    #[inline]
    pub fn get_charno(self, ast: &Ast) -> i32 {
        if ast[C(self)].lineno_charno == -1 {
            -1
        } else {
            ast[C(self)].lineno_charno & Self::MAX_COLUMN_NUMBER
        }
    }
    // port: Node#getLocation
    pub fn get_location(self, ast: &Ast) -> String {
        format!(
            "{}:{}:{}",
            self.get_source_file_name(ast)
                .unwrap_or_else(|| "null".into()),
            self.get_lineno(ast),
            self.get_charno(ast)
        )
    }
    // port: Node#getSourceOffset
    pub fn get_source_offset(self, ast: &Ast) -> i32 {
        let Some(file) = self.get_static_source_file(ast) else {
            return -1;
        };
        let lineno = self.get_lineno(ast);
        if lineno == -1 {
            return -1;
        }
        file.get_line_offset(lineno)
            .wrapping_add(self.get_charno(ast))
    }
    // port: Node#getSourcePosition
    pub fn get_source_position(self, ast: &Ast) -> i32 {
        ast[C(self)].lineno_charno
    }
    // port: Node#setLinenoCharno
    pub fn set_lineno_charno(self, ast: &mut Ast, lineno: i32, mut charno: i32) -> Self {
        if lineno < 0 || charno < 0 {
            ast[C(self)].lineno_charno = -1;
            return self;
        }
        if charno > Self::MAX_COLUMN_NUMBER {
            charno = Self::MAX_COLUMN_NUMBER;
        }
        ast[C(self)].lineno_charno = lineno.wrapping_shl(Self::CHARNO_BITS) | charno;
        self
    }
    // port: Node#children
    pub fn children(self, ast: &Ast) -> SiblingNodeIterator<'_> {
        SiblingNodeIterable::new(ast[L(self)].first).iterator(ast)
    }
    pub fn children_cursor(self, ast: &Ast) -> SiblingNodeCursor {
        SiblingNodeCursor::new(ast[L(self)].first)
    }
    // port: Node#getPropListHeadForTesting
    pub fn get_prop_list_head_for_testing(self, ast: &Ast) -> Option<Arc<PropListItem>> {
        let slot = self.arena_index();
        if ast.props[slot].is_some() {
            return ast.props[slot].clone();
        }
        // Rust-only: synthesize canonical shared PropListItem handles for inline-only nodes in
        // property-sharing unit tests (`NodeTest#testSharedProps1`/`testSharedProps2`).
        let present = ast.prop_masks[slot] & PROP_BITS_MASK;
        if present == 0 {
            return None;
        }
        if present == (1u64 << Prop::SIDE_EFFECT_FLAGS as u8) {
            let val = ast.side_effect_flags.get(slot).copied().unwrap_or(0) as usize;
            if val < 32 {
                static CANONICAL_SIDE_EFFECTS: [std::sync::OnceLock<Arc<PropListItem>>; 32] =
                    [const { std::sync::OnceLock::new() }; 32];
                return Some(Arc::clone(CANONICAL_SIDE_EFFECTS[val].get_or_init(|| {
                    PropListItem::int(Prop::SIDE_EFFECT_FLAGS as u8, val as i32, None)
                })));
            }
        }
        ast.materialize_full_prop_list(self)
    }
    // port: Node#setPropListHead
    pub fn set_prop_list_head(self, ast: &mut Ast, head: Option<Arc<PropListItem>>) {
        let old_mask = ast.prop_masks[self.arena_index()];
        ast.snapshot_watches.change(self, snapshot_watch::DOC);
        ast.set_props_replacing_all(self, head);
        if (old_mask | ast.prop_masks[self.arena_index()]) & TRACKED_FLAG_PROPS_MASK != 0 {
            ast.record_flag_change(self);
        } else if ast.tracking_data_changes {
            ast.record_data_change_now(self);
        }
    }
    // port: Node#getParent
    pub fn get_parent(self, ast: &Ast) -> Option<NodeId> {
        ast[L(self)].parent
    }
    // port: Node#hasParent
    pub fn has_parent(self, ast: &Ast) -> bool {
        ast[L(self)].parent.is_some()
    }
    // port: Node#getGrandparent
    pub fn get_grandparent(self, ast: &Ast) -> Option<NodeId> {
        ast[L(self)].parent.and_then(|p| ast[L(p)].parent)
    }
    // port: Node#getAncestor
    pub fn get_ancestor(self, ast: &Ast, mut level: i32) -> Option<NodeId> {
        check_argument!(level >= 0);
        let mut node = Some(self);
        while node.is_some() && level > 0 {
            level -= 1;
            node = ast[L(node.unwrap())].parent;
        }
        node
    }
    // port: Node#isDescendantOf
    pub fn is_descendant_of(self, ast: &Ast, node: NodeId) -> bool {
        let mut n = Some(self);
        while let Some(c) = n {
            if c == node {
                return true;
            }
            n = ast[L(c)].parent;
        }
        false
    }
    // port: Node#isOnlyChildOf
    pub fn is_only_child_of(self, ast: &Ast, possible_parent: Option<NodeId>) -> bool {
        possible_parent == self.get_parent(ast)
            && self.get_previous(ast).is_none()
            && self.get_next(ast).is_none()
    }
    // port: Node#isFirstChildOf
    pub fn is_first_child_of(self, ast: &Ast, possible_parent: Option<NodeId>) -> bool {
        possible_parent == self.get_parent(ast) && self.get_previous(ast).is_none()
    }
    // port: Node#isSecondChildOf
    pub fn is_second_child_of(self, ast: &Ast, possible_parent: Option<NodeId>) -> bool {
        self.get_previous(ast)
            .is_some_and(|p| p.is_first_child_of(ast, possible_parent))
    }
    // port: Node#getAncestors
    pub fn get_ancestors(self, ast: &Ast) -> AncestorIterable<'_> {
        AncestorIterable::new(ast, self.get_parent(ast))
    }
    pub fn ancestors(self, ast: &Ast) -> AncestorIterable<'_> {
        self.get_ancestors(ast)
    }
    pub fn ancestors_cursor(self, ast: &Ast) -> AncestorCursor {
        AncestorCursor {
            cur: self.get_parent(ast),
        }
    }
    // port: Node#hasOneChild
    pub fn has_one_child(self, ast: &Ast) -> bool {
        ast[L(self)].first.is_some_and(|f| ast[L(f)].next.is_none())
    }
    // port: Node#hasTwoChildren
    pub fn has_two_children(self, ast: &Ast) -> bool {
        ast[L(self)]
            .first
            .is_some_and(|f| ast[L(f)].next.is_some() && ast[L(f)].next == self.get_last_child(ast))
    }
    // port: Node#hasZeroOrOneChild
    pub fn has_zero_or_one_child(self, ast: &Ast) -> bool {
        ast[L(self)].first == self.get_last_child(ast)
    }
    // port: Node#hasMoreThanOneChild
    pub fn has_more_than_one_child(self, ast: &Ast) -> bool {
        ast[L(self)].first.is_some_and(|f| ast[L(f)].next.is_some())
    }
    // port: Node#hasXChildren
    pub fn has_x_children(self, ast: &Ast, x: i32) -> bool {
        let mut c = 0;
        let mut n = ast[L(self)].first;
        while let Some(cur) = n {
            if c > x {
                break;
            }
            c += 1;
            n = ast[L(cur)].next;
        }
        c == x
    }
    // port: Node#getChildCount
    pub fn get_child_count(self, ast: &Ast) -> i32 {
        let mut c = 0;
        let mut n = ast[L(self)].first;
        while let Some(cur) = n {
            c += 1;
            n = ast[L(cur)].next;
        }
        c
    }
    // port: Node#hasChild
    pub fn has_child(self, ast: &Ast, child: NodeId) -> bool {
        let mut n = ast[L(self)].first;
        while let Some(cur) = n {
            if child == cur {
                return true;
            }
            n = ast[L(cur)].next;
        }
        false
    }
    // port: Node#isEquivalentToShallow
    pub fn is_equivalent_to_shallow(self, ast: &Ast, node: NodeId) -> bool {
        self.is_equivalent_to_with_options(
            ast,
            node,
            RecursionMode::SHALLOW,
            TypeComparison::IGNORE,
            JsDocComparison::IGNORE,
            SideEffectComparison::IGNORE,
        )
    }
    // port: Node#isEquivalentWithSideEffectsTo
    pub fn is_equivalent_with_side_effects_to(self, ast: &Ast, node: NodeId) -> bool {
        self.is_equivalent_to_with_options(
            ast,
            node,
            RecursionMode::DEEP,
            TypeComparison::IGNORE,
            JsDocComparison::IGNORE,
            SideEffectComparison::COMPARE,
        )
    }
    // port: Node#isEquivalentWithSideEffectsToShallow
    pub fn is_equivalent_with_side_effects_to_shallow(self, ast: &Ast, node: NodeId) -> bool {
        self.is_equivalent_to_with_options(
            ast,
            node,
            RecursionMode::SHALLOW,
            TypeComparison::IGNORE,
            JsDocComparison::IGNORE,
            SideEffectComparison::COMPARE,
        )
    }
    // port: Node#isEquivalentToTyped
    pub fn is_equivalent_to_typed(self, ast: &Ast, node: NodeId) -> bool {
        self.is_equivalent_to_with_options(
            ast,
            node,
            RecursionMode::DEEP,
            TypeComparison::COMPARE,
            JsDocComparison::COMPARE,
            SideEffectComparison::IGNORE,
        )
    }
    // port: Node#isEquivalentTo(Node)
    pub fn is_equivalent_to(self, ast: &Ast, node: NodeId) -> bool {
        self.is_equivalent_to_with_options(
            ast,
            node,
            RecursionMode::DEEP,
            TypeComparison::IGNORE,
            JsDocComparison::IGNORE,
            SideEffectComparison::IGNORE,
        )
    }
    // port: Node#getSecondToLastPropListItem
    fn get_second_to_last_prop_list_item(self, ast: &Ast) -> Option<Arc<PropListItem>> {
        let mut p = ast.props[self.arena_index()].clone()?;
        p.next.as_ref()?;
        while p.next.as_ref().unwrap().next.is_some() {
            p = p.next.clone().unwrap();
        }
        Some(p)
    }
    // port: Node#getLastPropListItem
    fn get_last_prop_list_item(self, ast: &Ast) -> Option<Arc<PropListItem>> {
        let mut p = ast.props[self.arena_index()].clone()?;
        while let Some(next) = &p.next {
            p = next.clone();
        }
        Some(p)
    }
    // port: Node#validatePropListTailOrdering
    fn validate_prop_list_tail_ordering(
        self,
        ast: &Ast,
        should_node_be_closure_unaware: bool,
    ) -> bool {
        let slot = self.arena_index();
        let mask = ast.prop_masks[slot];
        if mask & SOURCE_FILE_BIT == 0 {
            return false;
        }
        let inline_sf = ast.source_files[slot] != 0
            && (mask & PROP_MASK_SPILLED_INLINE == 0
                || self.lookup_list_item_ref(ast, Prop::SOURCE_FILE).is_none());
        if inline_sf {
            if should_node_be_closure_unaware {
                return self
                    .get_last_prop_list_item(ast)
                    .is_some_and(|p| p.prop_type == Prop::IS_IN_CLOSURE_UNAWARE_SUBTREE as u8);
            }
            return true;
        }
        let mut prev = None;
        let Some(mut curr) = ast.props[slot].clone() else {
            return false;
        };
        while let Some(next) = &curr.next {
            prev = Some(curr.clone());
            curr = next.clone();
        }
        if curr.prop_type != Prop::SOURCE_FILE as u8 {
            return false;
        }
        if should_node_be_closure_unaware
            && prev.is_none_or(|p| p.prop_type != Prop::IS_IN_CLOSURE_UNAWARE_SUBTREE as u8)
        {
            return false;
        }
        true
    }
    // port: Node#validateMemorySensitivePropertyGuarantees
    pub fn validate_memory_sensitive_property_guarantees(
        ast: &Ast,
        node1: NodeId,
        should_node1_be_closure_unaware: bool,
        node2: NodeId,
        should_node2_be_closure_unaware: bool,
    ) -> bool {
        if !node1.validate_prop_list_tail_ordering(ast, should_node1_be_closure_unaware) {
            return false;
        }
        if !node2.validate_prop_list_tail_ordering(ast, should_node2_be_closure_unaware) {
            return false;
        }
        let s1 = node1.arena_index();
        let s2 = node2.arena_index();
        let inline1 = ast.source_files[s1] != 0
            && (ast.prop_masks[s1] & PROP_MASK_SPILLED_INLINE == 0
                || node1.lookup_list_item_ref(ast, Prop::SOURCE_FILE).is_none());
        let inline2 = ast.source_files[s2] != 0
            && (ast.prop_masks[s2] & PROP_MASK_SPILLED_INLINE == 0
                || node2.lookup_list_item_ref(ast, Prop::SOURCE_FILE).is_none());
        let same_sf = match (inline1, inline2) {
            (true, true) => ast.source_files[s1] == ast.source_files[s2],
            (false, false) => arc_option_ptr_eq(
                &node1.get_last_prop_list_item(ast),
                &node2.get_last_prop_list_item(ast),
            ),
            _ => false,
        };
        if !same_sf {
            return false;
        }
        if should_node1_be_closure_unaware && should_node2_be_closure_unaware {
            let cu1 = if inline1 {
                node1.get_last_prop_list_item(ast)
            } else {
                node1.get_second_to_last_prop_list_item(ast)
            };
            let cu2 = if inline2 {
                node2.get_last_prop_list_item(ast)
            } else {
                node2.get_second_to_last_prop_list_item(ast)
            };
            if !arc_option_ptr_eq(&cu1, &cu2) {
                return false;
            }
        }
        true
    }
    // port: Node#isEquivalentTo(Node, boolean, boolean, boolean)
    pub fn is_equivalent_to_with_flags(
        self,
        ast: &Ast,
        node: NodeId,
        compare_type: bool,
        recurse: bool,
        js_doc: bool,
    ) -> bool {
        self.is_equivalent_to_with_side_effect_flags(
            ast,
            node,
            compare_type,
            recurse,
            js_doc,
            false,
        )
    }
    // port: Node#isEquivalentTo(Node, boolean, boolean, boolean, boolean)
    pub fn is_equivalent_to_with_side_effect_flags(
        self,
        ast: &Ast,
        node: NodeId,
        compare_type: bool,
        recurse: bool,
        js_doc: bool,
        side_effect: bool,
    ) -> bool {
        self.is_equivalent_to_with_options(
            ast,
            node,
            if recurse {
                RecursionMode::DEEP
            } else {
                RecursionMode::SHALLOW
            },
            if compare_type {
                TypeComparison::COMPARE
            } else {
                TypeComparison::IGNORE
            },
            if js_doc {
                JsDocComparison::COMPARE
            } else {
                JsDocComparison::IGNORE
            },
            if side_effect {
                SideEffectComparison::COMPARE
            } else {
                SideEffectComparison::IGNORE
            },
        )
    }
    // port: Node#isEquivalentTo(Node, RecursionMode, TypeComparison, JsDocComparison, SideEffectComparison)
    // port: NumberNode#isEquivalentTo
    // port: BigIntNode#isEquivalentTo
    // port: StringNode#isEquivalentTo
    // port: TemplateLiteralSubstringNode#isEquivalentTo
    pub fn is_equivalent_to_with_options(
        self,
        ast: &Ast,
        node: NodeId,
        recursion: RecursionMode,
        type_config: TypeComparison,
        js_doc_config: JsDocComparison,
        side_effect_config: SideEffectComparison,
    ) -> bool {
        self.is_equivalent_to_across_with_options(
            ast,
            ast,
            node,
            recursion,
            type_config,
            js_doc_config,
            side_effect_config,
        )
    }
    // port: Node#isEquivalentTo(Node) (nodes owned by separate compilers)
    pub fn is_equivalent_to_across(self, ast: &Ast, ast_b: &Ast, node: NodeId) -> bool {
        self.is_equivalent_to_across_with_options(
            ast,
            ast_b,
            node,
            RecursionMode::DEEP,
            TypeComparison::IGNORE,
            JsDocComparison::IGNORE,
            SideEffectComparison::IGNORE,
        )
    }
    // port: Node#isEquivalentTo(Node, RecursionMode, TypeComparison, JsDocComparison, SideEffectComparison)
    #[expect(
        clippy::too_many_arguments,
        reason = "Java equivalence flags plus the two owning arenas"
    )]
    pub fn is_equivalent_to_across_with_options(
        self,
        ast: &Ast,
        ast_b: &Ast,
        node: NodeId,
        recursion: RecursionMode,
        type_config: TypeComparison,
        js_doc_config: JsDocComparison,
        side_effect_config: SideEffectComparison,
    ) -> bool {
        if ast[L(self)].token != ast_b[L(node)].token
            || self.get_child_count(ast) != node.get_child_count(ast_b)
            || ast[L(self)].kind_tag().normalized() != ast_b[L(node)].kind_tag().normalized()
        {
            return false;
        }
        if type_config == TypeComparison::COMPARE && ast.node_type(self) != ast_b.node_type(node) {
            return false;
        }
        if js_doc_config == JsDocComparison::COMPARE
            && !JSDocInfo::are_equivalent_across(
                ast,
                ast_b,
                self.get_jsdoc_info(ast).as_deref(),
                node.get_jsdoc_info(ast_b).as_deref(),
            )
        {
            return false;
        }
        let this_dte = self.get_declared_type_expression(ast);
        let that_dte = node.get_declared_type_expression(ast_b);
        if (this_dte.is_none() && that_dte.is_none())
            || (std::ptr::eq(ast, ast_b) && this_dte == that_dte)
        {
        } else if this_dte.is_none() || that_dte.is_none() {
            return false;
        } else if !this_dte.unwrap().is_equivalent_to_across_with_options(
            ast,
            ast_b,
            that_dte.unwrap(),
            recursion,
            type_config,
            js_doc_config,
            side_effect_config,
        ) {
            return false;
        }
        const EQUIVALENCE_PROPS_MASK: u64 = (1u64 << Prop::ARROW_FN as u8)
            | (1u64 << Prop::ASYNC_FN as u8)
            | (1u64 << Prop::GENERATOR_FN as u8)
            | (1u64 << Prop::START_OF_OPT_CHAIN as u8)
            | (1u64 << Prop::STATIC_MEMBER as u8)
            | (1u64 << Prop::YIELD_ALL as u8)
            | (1u64 << Prop::EXPORT_DEFAULT as u8)
            | (1u64 << Prop::EXPORT_ALL_FROM as u8)
            | (1u64 << Prop::INCRDECR as u8)
            | (1u64 << Prop::QUOTED as u8)
            | (1u64 << Prop::FREE_CALL as u8)
            | (1u64 << Prop::DIRECT_EVAL as u8)
            | (1u64 << Prop::COMPUTED_PROP_METHOD as u8)
            | (1u64 << Prop::COMPUTED_PROP_GETTER as u8)
            | (1u64 << Prop::COMPUTED_PROP_SETTER as u8);
        let mut combined = (ast.prop_masks[self.arena_index()]
            | ast_b.prop_masks[node.arena_index()])
            & EQUIVALENCE_PROPS_MASK;
        while combined != 0 {
            let p = combined.trailing_zeros() as usize;
            combined &= combined - 1;
            let prop = Prop::VALUES[p];
            let same = match prop {
                Prop::ARROW_FN => self.is_arrow_function(ast) == node.is_arrow_function(ast_b),
                Prop::ASYNC_FN => self.is_async_function(ast) == node.is_async_function(ast_b),
                Prop::GENERATOR_FN => {
                    self.is_generator_function(ast) == node.is_generator_function(ast_b)
                }
                Prop::START_OF_OPT_CHAIN => {
                    self.is_optional_chain_start(ast) == node.is_optional_chain_start(ast_b)
                }
                Prop::STATIC_MEMBER => self.is_static_member(ast) == node.is_static_member(ast_b),
                Prop::YIELD_ALL => self.is_yield_all(ast) == node.is_yield_all(ast_b),
                Prop::EXPORT_DEFAULT | Prop::EXPORT_ALL_FROM | Prop::INCRDECR | Prop::QUOTED => {
                    self.get_int_prop(ast, prop) == node.get_int_prop(ast_b, prop)
                }
                Prop::FREE_CALL
                | Prop::DIRECT_EVAL
                | Prop::COMPUTED_PROP_METHOD
                | Prop::COMPUTED_PROP_GETTER
                | Prop::COMPUTED_PROP_SETTER => {
                    self.get_boolean_prop(ast, prop) == node.get_boolean_prop(ast_b, prop)
                }
                _ => true,
            };
            if !same {
                return false;
            }
        }
        if side_effect_config == SideEffectComparison::COMPARE {
            if self.get_side_effect_flags(ast) != node.get_side_effect_flags(ast_b) {
                return false;
            }
            if self.is_unused_parameter(ast) != node.is_unused_parameter(ast_b) {
                return false;
            }
        }
        let this_shadow = self.get_closure_unaware_shadow(ast);
        let node_shadow = node.get_closure_unaware_shadow(ast_b);
        if this_shadow.is_some() != node_shadow.is_some() {
            return false;
        }
        if recursion.recurse_shadow_ast() {
            if let (Some(a), Some(b)) = (this_shadow, node_shadow) {
                if !a.is_equivalent_to_across_with_options(
                    ast,
                    ast_b,
                    b,
                    recursion,
                    type_config,
                    js_doc_config,
                    side_effect_config,
                ) {
                    return false;
                }
            }
        }
        if recursion.recurse_children() {
            let mut n = ast[L(self)].first;
            let mut n2 = ast_b[L(node)].first;
            while let Some(cur) = n {
                let cur2 = n2.unwrap();
                if !cur.is_equivalent_to_across_with_options(
                    ast,
                    ast_b,
                    cur2,
                    recursion,
                    type_config,
                    js_doc_config,
                    side_effect_config,
                ) {
                    return false;
                }
                n = ast[L(cur)].next;
                n2 = ast_b[L(cur2)].next;
            }
        }
        match (ast[L(self)].kind_tag(), ast_b[L(node)].kind_tag()) {
            (
                NodeKindTag::Number | NodeKindTag::InlineNumber,
                NodeKindTag::Number | NodeKindTag::InlineNumber,
            ) => self.get_double(ast) == node.get_double(ast_b),
            (NodeKindTag::BigInt, NodeKindTag::BigInt) => {
                self.get_big_int(ast) == node.get_big_int(ast_b)
            }
            (
                NodeKindTag::String | NodeKindTag::OwnedString,
                NodeKindTag::String | NodeKindTag::OwnedString,
            ) => RhinoStringPool::unchecked_equals(
                self.get_string_ref(ast),
                node.get_string_ref(ast_b),
            ),
            (NodeKindTag::TemplateLiteralSubstring, NodeKindTag::TemplateLiteralSubstring) => {
                let (
                    Some(OtherNodeKind::TemplateLiteralSubstring(x)),
                    Some(OtherNodeKind::TemplateLiteralSubstring(y)),
                ) = (ast.other_kinds.get(&self), ast_b.other_kinds.get(&node))
                else {
                    unreachable!()
                };
                let (a, c, b, d) = (&x.raw, &x.cooked, &y.raw, &y.cooked);
                RhinoStringPool::unchecked_equals(a, b)
                    && match (c, d) {
                        (Some(c), Some(d)) => RhinoStringPool::unchecked_equals(c, d),
                        (None, None) => true,
                        _ => false,
                    }
            }
            _ => true,
        }
    }
    // port: Node#getQualifiedName
    pub fn get_qualified_name(self, ast: &Ast) -> Option<JsString> {
        match ast[L(self)].token {
            Token::NAME => {
                let name = self.get_string_ref(ast);
                if name.is_empty() {
                    None
                } else {
                    Some(name.clone())
                }
            }
            Token::GETPROP => {
                // Rust-only (performance divergence): assemble code units in a per-thread buffer
                // while composing `java_hash` incrementally from each component's precomputed key
                // via `POW31`, skipping `JsString::java_hash` over the full joined name.
                thread_local! {
                    static BUFFER: std::cell::RefCell<Vec<u16>> =
                        const { std::cell::RefCell::new(Vec::new()) };
                }
                BUFFER.with_borrow_mut(|buffer| {
                    buffer.clear();
                    let mut hash: Option<u32> = None;
                    if !self.get_qualified_name_for_get_prop(ast, buffer, &mut hash) {
                        return None;
                    }
                    Some(match hash {
                        Some(h) if buffer.len() < crate::js_string::LONG => {
                            debug_assert_eq!(h, JsString::key_of_units(buffer));
                            JsString::from_slice_with_key(h, buffer)
                        }
                        _ => JsString::from_slice(buffer),
                    })
                })
            }
            Token::THIS => {
                static THIS_JS: std::sync::OnceLock<JsString> = std::sync::OnceLock::new();
                Some(THIS_JS.get_or_init(|| JsString::from("this")).clone())
            }
            Token::SUPER => {
                static SUPER_JS: std::sync::OnceLock<JsString> = std::sync::OnceLock::new();
                Some(SUPER_JS.get_or_init(|| JsString::from("super")).clone())
            }
            _ => None,
        }
    }
    // port: Node#getQualifiedNameObject
    pub fn get_qualified_name_object(self, ast: &Ast) -> Option<QualifiedName> {
        if self.is_qualified_name(ast) {
            Some(QualifiedName::from_node(self))
        } else {
            None
        }
    }
    // port: Node#getQualifiedNameForGetProp
    /// Appends the qualified name to `builder` and maintains its exact `java_hash` in `hash`;
    /// false if there is none.
    fn get_qualified_name_for_get_prop(
        self,
        ast: &Ast,
        builder: &mut Vec<u16>,
        hash: &mut Option<u32>,
    ) -> bool {
        const fn pow31_table() -> [u32; 64] {
            let mut t = [1u32; 64];
            let mut i = 1;
            while i < 64 {
                t[i] = t[i - 1].wrapping_mul(31);
                i += 1;
            }
            t
        }
        const POW31: [u32; 64] = pow31_table();
        const THIS_JAVA_HASH: u32 = 3_559_070;
        const SUPER_JAVA_HASH: u32 = 109_801_339;

        let prop_name = self.get_string_ref(ast);
        let first = ast[L(self)].first.unwrap();
        if first.is_get_prop(ast) {
            if !first.get_qualified_name_for_get_prop(ast, builder, hash) {
                return false;
            }
        } else {
            // getQualifiedName on the left side, read in place (no JsString copy).
            let (left, left_hash): (&[u16], Option<u32>) = match ast[L(first)].token {
                Token::NAME => {
                    let name = first.get_string_ref(ast);
                    if name.is_empty() {
                        return false;
                    }
                    let units = name.as_units();
                    let h = (units.len() < crate::js_string::LONG).then(|| name.hash_bits_u32());
                    (units, h)
                }
                Token::THIS => (&[116, 104, 105, 115], Some(THIS_JAVA_HASH)),
                Token::SUPER => (&[115, 117, 112, 101, 114], Some(SUPER_JAVA_HASH)),
                _ => return false,
            };
            builder.extend_from_slice(left);
            *hash = left_hash;
        }
        let prop_units = prop_name.as_units();
        builder.push(b'.' as u16);
        builder.extend_from_slice(prop_units);
        if let Some(h) = *hash {
            if prop_units.len() < POW31.len() && builder.len() < crate::js_string::LONG {
                *hash = Some(
                    h.wrapping_mul(31)
                        .wrapping_add(u32::from(b'.'))
                        .wrapping_mul(POW31[prop_units.len()])
                        .wrapping_add(prop_name.hash_bits_u32()),
                );
            } else {
                *hash = None;
            }
        }
        true
    }
    // port: Node#getOriginalQualifiedName
    pub fn get_original_qualified_name(self, ast: &Ast) -> Option<JsString> {
        if ast[L(self)].token == Token::NAME {
            let name = self
                .get_original_name(ast)
                .unwrap_or_else(|| self.get_string(ast));
            if name.is_empty() { None } else { Some(name) }
        } else if ast[L(self)].token == Token::GETPROP {
            let left = ast[L(self)]
                .first
                .unwrap()
                .get_original_qualified_name(ast)?;
            let right = self
                .get_original_name(ast)
                .unwrap_or_else(|| self.get_string(ast));
            Some(left.concat(&".".into()).concat(&right))
        } else if ast[L(self)].token == Token::THIS {
            Some("this".into())
        } else if ast[L(self)].token == Token::SUPER {
            Some("super".into())
        } else {
            None
        }
    }
    // port: Node#isQualifiedName
    pub fn is_qualified_name(self, ast: &Ast) -> bool {
        match self.get_token(ast) {
            Token::NAME => !self.get_string_ref(ast).is_empty(),
            Token::THIS | Token::SUPER => true,
            Token::GETPROP => ast[L(self)].first.unwrap().is_qualified_name(ast),
            _ => false,
        }
    }
    // port: Node#matchesName(String)
    pub fn matches_name(self, ast: &Ast, name: impl JsStrLike) -> bool {
        if ast[L(self)].token != Token::NAME {
            return false;
        }
        let internal_string = self.get_string_ref(ast);
        // Rust-only (performance divergence): a str name is compared without converting it.
        !internal_string.is_empty() && name.equals_units(internal_string.as_units())
    }
    // port: Node#matchesName(Node)
    pub fn matches_name_node(self, ast: &Ast, n: NodeId) -> bool {
        if ast[L(self)].token != Token::NAME || ast[L(n)].token != Token::NAME {
            return false;
        }
        let internal_string = self.get_string_ref(ast);
        !internal_string.is_empty()
            && RhinoStringPool::unchecked_equals(internal_string, n.get_string_ref(ast))
    }
    // port: Node#matchesQualifiedName(String)
    pub fn matches_qualified_name(self, ast: &Ast, name: impl JsStrLike) -> bool {
        name.with_units(|name| self.matches_qualified_name_to_index(ast, name, name.len()))
    }
    // port: Node#matchesQualifiedName(String, int)
    fn matches_qualified_name_to_index(self, ast: &Ast, qname: &[u16], end_index: usize) -> bool {
        let start = qname[..end_index]
            .iter()
            .rposition(|c| *c == b'.' as u16)
            .map_or(0, |i| i + 1);
        match self.get_token(ast) {
            Token::NAME | Token::IMPORT_STAR => {
                let name = self.get_string_ref(ast);
                start == 0
                    && !name.is_empty()
                    && name.length() == end_index
                    && qname.starts_with(name.as_units())
            }
            Token::THIS => start == 0 && end_index == 4 && qname.starts_with(&[116, 104, 105, 115]),
            Token::SUPER => {
                start == 0 && end_index == 5 && qname.starts_with(&[115, 117, 112, 101, 114])
            }
            Token::GETPROP => {
                let prop = self.get_string_ref(ast);
                start > 1
                    && prop.length() == end_index - start
                    && prop.as_units() == &qname[start..end_index]
                    && ast[L(self)].first.unwrap().matches_qualified_name_to_index(
                        ast,
                        qname,
                        start - 1,
                    )
            }
            _ => false,
        }
    }
    // port: Node#matchesQualifiedName(Node)
    pub fn matches_qualified_name_node(self, ast: &Ast, n: NodeId) -> bool {
        if ast[L(n)].token != ast[L(self)].token {
            return false;
        }
        match ast[L(self)].token {
            Token::NAME => self.matches_name_node(ast, n),
            Token::THIS | Token::SUPER => true,
            Token::GETPROP => {
                RhinoStringPool::unchecked_equals(self.get_string_ref(ast), n.get_string_ref(ast))
                    && ast[L(self)]
                        .first
                        .unwrap()
                        .matches_qualified_name_node(ast, ast[L(n)].first.unwrap())
            }
            _ => false,
        }
    }
    // port: Node#isUnscopedQualifiedName
    pub fn is_unscoped_qualified_name(self, ast: &Ast) -> bool {
        match self.get_token(ast) {
            Token::NAME => !self.get_string_ref(ast).is_empty(),
            Token::GETPROP => ast[L(self)].first.unwrap().is_unscoped_qualified_name(ast),
            _ => false,
        }
    }
    // port: Node#isValidAssignmentTarget
    pub fn is_valid_assignment_target(self, ast: &Ast) -> bool {
        matches!(
            self.get_token(ast),
            Token::NAME
                | Token::GETPROP
                | Token::GETELEM
                | Token::ARRAY_PATTERN
                | Token::OBJECT_PATTERN
        )
    }
    // port: Node#clone
    #[allow(clippy::should_implement_trait)]
    pub fn clone(self, _ast: &Ast) -> ! {
        panic!("Did you mean cloneNode?")
    }
    // port: Node#cloneNode()
    pub fn clone_node(self, ast: &mut Ast) -> NodeId {
        self.clone_node_with_type_exprs(ast, false)
    }
    // port: Node#cloneNode(boolean)
    // port: NumberNode#cloneNode
    // port: BigIntNode#cloneNode
    // port: StringNode#cloneNode
    // port: TemplateLiteralSubstringNode#cloneNode
    pub fn clone_node_with_type_exprs(self, ast: &mut Ast, clone_type_exprs: bool) -> NodeId {
        let links = ast[L(self)];
        let token = links.token;
        let clone = match links.kind_tag() {
            NodeKindTag::Node => ast.new_node(token),
            NodeKindTag::InlineNumber => {
                let n = ast.new_node(Token::NUMBER);
                ast.note_payload_mut(n);
                ast[L(n)].subtree_size_and_kind = links.subtree_size_and_kind;
                if ast.tracking_data_changes {
                    ast.record_data_change_now(n);
                }
                n
            }
            NodeKindTag::Number => {
                let number = self.get_double_slow(ast);
                ast.new_number(number)
            }
            NodeKindTag::BigInt => {
                let bigint = self.get_big_int(ast);
                ast.new_big_int(bigint)
            }
            NodeKindTag::String => {
                let s = ast.strings[self.arena_index()].unwrap();
                let n = ast.new_node(token);
                ast.note_payload_mut(n);
                ast[L(n)].set_kind_tag(NodeKindTag::String);
                ast.strings[n.arena_index()] = Some(s);
                ast.presence.note_string(s);
                n
            }
            NodeKindTag::OwnedString => {
                let str = self.get_string(ast);
                let n = ast.new_string_node(token);
                Self::store_string(ast, n, str);
                n
            }
            NodeKindTag::TemplateLiteralSubstring => {
                let Some(OtherNodeKind::TemplateLiteralSubstring(strings)) =
                    ast.other_kinds.get(&self).cloned()
                else {
                    unreachable!()
                };
                ast.new_template_lit_string(strings.cooked, strings.raw)
            }
        };
        Self::copy_base_node_fields(ast, self, clone, clone_type_exprs);
        clone
    }
    // port: Node#copyBaseNodeFields
    fn copy_base_node_fields(ast: &mut Ast, source: NodeId, dest: NodeId, clone_type_exprs: bool) {
        ast[C(dest)].lineno_charno = ast[C(source)].lineno_charno;
        ast[C(dest)].length = ast[C(source)].length;
        ast.set_node_type(dest, ast.node_type_slot(source));
        ast[C(dest)].original_name = ast[C(source)].original_name;
        let src_slot = source.arena_index();
        let dst_slot = dest.arena_index();
        let src_mask = ast.prop_masks[src_slot];
        ast.props[dst_slot] = ast.props[src_slot].clone();
        ast.prop_masks[dst_slot] = src_mask;
        ast.source_files[dst_slot] = ast.source_files[src_slot];
        if src_mask & (1u64 << Prop::CHANGE_TIME as u8) != 0 {
            let ct = ast.change_times.get(src_slot).copied().unwrap_or(0);
            ast.set_inline_change_time(dst_slot, ct);
        }
        if src_mask & (1u64 << Prop::SIDE_EFFECT_FLAGS as u8) != 0 {
            let se = ast.side_effect_flags.get(src_slot).copied().unwrap_or(0);
            ast.set_inline_side_effect_flags(dst_slot, se);
        }
        if ast.preparse
            && ast.props[dst_slot]
                .as_deref()
                .is_some_and(PropRemapper::refers_to_nodes)
        {
            let slot_u32 = dest.arena_index() as u32;
            if ast.preparse_node_prop_slots.last() != Some(&slot_u32) {
                ast.preparse_node_prop_slots.push(slot_u32);
            }
        }
        if clone_type_exprs {
            if let Some(info) = source.get_jsdoc_info(ast) {
                let cloned = info.clone_with_type_nodes(ast, true);
                dest.set_jsdoc_info(ast, Some(Arc::new(cloned)));
            }
        }
    }
    // port: Node#cloneTree()
    pub fn clone_tree(self, ast: &mut Ast) -> NodeId {
        self.clone_tree_with_type_exprs(ast, false)
    }
    // port: Node#cloneTree(boolean)
    pub fn clone_tree_with_type_exprs(self, ast: &mut Ast, clone_type_exprs: bool) -> NodeId {
        let result = self.clone_node_with_type_exprs(ast, clone_type_exprs);
        let mut first_child = None;
        let mut last_child = None;
        if self.has_children(ast) {
            if ast[L(result)].kind_tag() == NodeKindTag::InlineNumber {
                ast.spill_inline_number(result);
            }
            let mut n2 = self.get_first_child(ast);
            while let Some(n) = n2 {
                let clone = n.clone_tree_with_type_exprs(ast, clone_type_exprs);
                ast[L(clone)].parent = Some(result);
                if first_child.is_none() {
                    first_child = Some(clone);
                    last_child = first_child;
                } else {
                    let last = last_child.unwrap();
                    ast[L(last)].next = Some(clone);
                    ast[L(clone)].previous = Some(last);
                    last_child = Some(clone);
                }
                n2 = ast[L(n)].next;
            }
            ast[L(first_child.unwrap())].previous = last_child;
            ast[L(last_child.unwrap())].next = None;
            ast[L(result)].first = first_child;
        }
        if let Some(shadow) = self.get_closure_unaware_shadow(ast) {
            let cloned = shadow.clone_tree_with_type_exprs(ast, clone_type_exprs);
            result.set_closure_unaware_shadow(ast, Some(cloned));
        }
        result
    }
    // port: Node#srcref
    pub fn srcref(self, ast: &mut Ast, other: NodeId) -> Self {
        self.set_static_source_file_from(ast, other);
        ast[C(self)].original_name = ast[C(other)].original_name;
        ast[C(self)].lineno_charno = ast[C(other)].lineno_charno;
        ast[C(self)].length = ast[C(other)].length;
        self
    }
    // port: Node#srcrefTree
    pub fn srcref_tree(self, ast: &mut Ast, other: NodeId) -> Self {
        self.srcref(ast, other);
        let mut child = ast[L(self)].first;
        while let Some(c) = child {
            c.srcref_tree(ast, other);
            child = ast[L(c)].next;
        }
        self
    }
    // port: Node#srcrefIfMissing
    pub fn srcref_if_missing(self, ast: &mut Ast, other: NodeId) -> Self {
        if self.get_static_source_file_ref(ast).is_none() {
            self.set_static_source_file_from(ast, other);
            ast[C(self)].lineno_charno = ast[C(other)].lineno_charno;
            ast[C(self)].length = ast[C(other)].length;
        }
        if ast[C(self)].original_name.is_none() {
            ast[C(self)].original_name = ast[C(other)].original_name;
        }
        self
    }
    // port: Node#srcrefTreeIfMissing
    pub fn srcref_tree_if_missing(self, ast: &mut Ast, other: NodeId) -> Self {
        self.srcref_if_missing(ast, other);
        let mut child = ast[L(self)].first;
        while let Some(c) = child {
            c.srcref_tree_if_missing(ast, other);
            child = ast[L(c)].next;
        }
        self
    }
    // port: Node#hasJSType
    pub fn has_jstype(self, ast: &Ast) -> bool {
        matches!(ast.node_type_slot(self), Some(NodeType::JSType(_)))
    }
    // port: Node#hasColor
    pub fn has_color(self, ast: &Ast) -> bool {
        matches!(ast.node_type_slot(self), Some(NodeType::Color(_)))
    }
    // port: Node#getJSType
    #[inline]
    pub fn get_jstype(self, ast: &Ast) -> Option<TypeId> {
        match ast.node_type_slot(self) {
            None => None,
            Some(NodeType::JSType(t)) => Some(t),
            Some(NodeType::Color(_)) => self.fail_get_jstype_with_color(ast),
        }
    }
    #[cold]
    #[inline(never)]
    fn fail_get_jstype_with_color(self, ast: &Ast) -> ! {
        check_state!(
            false,
            "Cannot call getJSType() on a node with optimization Color: %s",
            self.to_string_with_options(ast, true, false, false)
        );
        unreachable!()
    }
    // port: Node#getJSTypeRequired
    pub fn get_jstype_required(self, ast: &Ast) -> TypeId {
        check_not_null!(
            self.get_jstype(ast),
            "no jstypeOrColor: %s",
            self.to_string(ast)
        )
    }
    // port: Node#setJSType
    pub fn set_jstype(self, ast: &mut Ast, x: Option<TypeId>) -> Self {
        let cur = ast.node_type_slot(self);
        check_state!(
            matches!(cur, None | Some(NodeType::JSType(_))),
            "%s",
            self.to_string(ast)
        );
        if x.is_some() || cur.is_some() {
            let value = x.map(NodeType::JSType);
            ast.note_node_type_change(self, value);
            ast.set_node_type(self, value);
        }
        self
    }
    // port: Node#getColor
    pub fn get_color(self, ast: &Ast) -> Option<Color> {
        self.get_color_ref(ast).cloned()
    }
    /// Rust-only: `getColor()` without copying the color (performance divergence: a copy is a
    /// reference-count round trip, and most callers only inspect the color).
    #[inline]
    pub fn get_color_ref(self, ast: &Ast) -> Option<&Color> {
        match ast.node_type(self) {
            None => None,
            Some(NodeTypeRef::Color(c)) => Some(c),
            Some(NodeTypeRef::JSType(_)) => {
                check_state!(
                    false,
                    "Cannot call getColor() on a node with JSType: %s",
                    self.to_string_with_options(ast, true, false, false)
                );
                unreachable!()
            }
        }
    }
    /// Rust-only: the slot of this node's color (`Ast::color_slot_of`), equal for all nodes that got
    /// the same color object. `None` when the node has no color.
    #[inline]
    pub fn get_color_slot(self, ast: &Ast) -> Option<u32> {
        match ast.node_type_slot(self) {
            Some(NodeType::Color(slot)) => Some(slot),
            _ => None,
        }
    }
    // port: Node#setColor
    pub fn set_color(self, ast: &mut Ast, x: Option<Color>) -> Self {
        self.set_color_ref(ast, x.as_ref())
    }
    // port: Node#setColor
    /// Rust-only: `setColor` with the color lent (performance divergence): the node keeps the
    /// color's index in the arena's table of colors (see `NodeType`), so that a caller need not
    /// copy the color.
    pub fn set_color_ref(self, ast: &mut Ast, x: Option<&Color>) -> Self {
        check_state!(
            matches!(ast.node_type_slot(self), None | Some(NodeType::Color(_))),
            "%s",
            self.to_string(ast)
        );
        let slot = x.map(|color| NodeType::Color(ast.color_slot(color)));
        ast.note_node_type_change(self, slot);
        ast.set_node_type(self, slot);
        self
    }
    /// Rust-only (performance divergence): `set_color_ref(Some(color))` where `slot` is
    /// `Ast::color_slot_of(color)`, for a caller that colors many nodes with one color.
    pub fn set_color_slot(self, ast: &mut Ast, slot: u32) -> Self {
        check_state!(
            matches!(ast.node_type_slot(self), None | Some(NodeType::Color(_))),
            "%s",
            self.to_string(ast)
        );
        debug_assert!((slot as usize) < ast.colors.len());
        ast.note_node_type_change(self, Some(NodeType::Color(slot)));
        ast.set_node_type(self, Some(NodeType::Color(slot)));
        self
    }
    // port: Node#copyTypeFrom
    pub fn copy_type_from(self, ast: &mut Ast, other: NodeId) -> Self {
        let value = ast.node_type_slot(other);
        ast.note_node_type_change(self, value);
        ast.set_node_type(self, value);
        self
    }
    // port: Node#getJSDocInfo
    pub fn get_jsdoc_info(self, ast: &Ast) -> Option<Arc<JSDocInfo>> {
        self.get_jsdoc_info_ref(ast).cloned()
    }
    // port: Node#getJSDocInfo
    /// Rust-only: `get_jsdoc_info` by reference (no reference-count traffic).
    #[inline]
    pub fn get_jsdoc_info_ref(self, ast: &Ast) -> Option<&Arc<JSDocInfo>> {
        // Rust-only (performance divergence): the presence bit handles the
        // common miss. JSDOC_INFO stays on the short property list, so no
        // separate map or extra Arc is needed for the same object.
        if ast.prop_masks[self.0.get() as usize - 1] & (1u64 << Prop::JSDOC_INFO as u8) == 0 {
            return None;
        }
        match &self.lookup_list_item_ref(ast, Prop::JSDOC_INFO)?.value {
            PropValue::Object(ObjectProp::JSDocInfo(info)) => Some(info),
            PropValue::Object(_) => panic!("ClassCastException"),
            PropValue::Int(_) => panic!("UnsupportedOperationException"),
        }
    }
    // port: Node#setJSDocInfo
    pub fn set_jsdoc_info(self, ast: &mut Ast, info: Option<Arc<JSDocInfo>>) -> Self {
        self.put_prop(ast, Prop::JSDOC_INFO, info.map(ObjectProp::JSDocInfo));
        self
    }
    // port: Node#setChangeTime
    pub fn set_change_time(self, ast: &mut Ast, time: i32) {
        self.put_int_prop(ast, Prop::CHANGE_TIME, time);
    }
    // port: Node#getChangeTime
    pub fn get_change_time(self, ast: &Ast) -> i32 {
        self.get_int_prop(ast, Prop::CHANGE_TIME)
    }
    // port: Node#setDeleted
    pub fn set_deleted(self, ast: &mut Ast, deleted: bool) {
        self.put_boolean_prop(ast, Prop::DELETED, deleted);
    }
    // port: Node#isDeleted
    pub fn is_deleted(self, ast: &Ast) -> bool {
        self.get_boolean_prop(ast, Prop::DELETED)
    }
    // port: Node#setTypedefTypeProp
    pub fn set_typedef_type_prop(self, ast: &mut Ast, t: Option<TypeId>) {
        self.put_prop(ast, Prop::TYPEDEF_TYPE, t.map(ObjectProp::JSType));
    }
    // port: Node#getTypedefTypeProp
    pub fn get_typedef_type_prop(self, ast: &Ast) -> Option<TypeId> {
        self.get_prop(ast, Prop::TYPEDEF_TYPE).map(|v| match v {
            ObjectProp::JSType(t) => t,
            _ => panic!("ClassCastException"),
        })
    }
    // port: Node#setUnusedParameter
    pub fn set_unused_parameter(self, ast: &mut Ast, unused: bool) {
        self.put_boolean_prop(ast, Prop::IS_UNUSED_PARAMETER, unused);
    }
    // port: Node#isUnusedParameter
    pub fn is_unused_parameter(self, ast: &Ast) -> bool {
        self.get_boolean_prop(ast, Prop::IS_UNUSED_PARAMETER)
    }
    // port: Node#setShorthandProperty
    pub fn set_shorthand_property(self, ast: &mut Ast, shorthand: bool) {
        self.put_boolean_prop(ast, Prop::IS_SHORTHAND_PROPERTY, shorthand);
    }
    // port: Node#isShorthandProperty
    pub fn is_shorthand_property(self, ast: &Ast) -> bool {
        self.get_boolean_prop(ast, Prop::IS_SHORTHAND_PROPERTY)
    }
    // port: Node#isOptionalEs6Typed
    pub fn is_optional_es6_typed(self, ast: &Ast) -> bool {
        self.get_boolean_prop(ast, Prop::OPT_ES6_TYPED)
    }
    // port: Node#setIsSyntheticBlock
    pub fn set_is_synthetic_block(self, ast: &mut Ast, val: bool) {
        check_state!(ast[L(self)].token == Token::BLOCK);
        self.put_boolean_prop(ast, Prop::SYNTHETIC, val);
    }
    // port: Node#isSyntheticBlock
    pub fn is_synthetic_block(self, ast: &Ast) -> bool {
        self.get_boolean_prop(ast, Prop::SYNTHETIC)
    }
    // port: Node#setIsSynthesizedUnfulfilledNameDeclaration
    pub fn set_is_synthesized_unfulfilled_name_declaration(self, ast: &mut Ast, val: bool) {
        check_state!(
            ast[L(self)].token == Token::VAR
                && self.has_one_child(ast)
                && self.get_first_child(ast).unwrap().is_name(ast),
            "Expected all synthetic unfulfilled declarations to be `var <name>`, found %s",
            self.to_string(ast)
        );
        self.put_boolean_prop(ast, Prop::SYNTHESIZED_UNFULFILLED_NAME_DECLARATION, val);
    }
    // port: Node#isSynthesizedUnfulfilledNameDeclaration
    pub fn is_synthesized_unfulfilled_name_declaration(self, ast: &Ast) -> bool {
        self.get_boolean_prop(ast, Prop::SYNTHESIZED_UNFULFILLED_NAME_DECLARATION)
    }
    // port: Node#setUseStrict
    pub fn set_use_strict(self, ast: &mut Ast, x: bool) {
        self.put_boolean_prop(ast, Prop::USE_STRICT, x)
    }
    // port: Node#isUseStrict
    pub fn is_use_strict(self, ast: &Ast) -> bool {
        self.get_boolean_prop(ast, Prop::USE_STRICT)
    }
    // port: Node#setIsAddedBlock
    pub fn set_is_added_block(self, ast: &mut Ast, val: bool) {
        self.put_boolean_prop(ast, Prop::ADDED_BLOCK, val)
    }
    // port: Node#isAddedBlock
    pub fn is_added_block(self, ast: &Ast) -> bool {
        self.get_boolean_prop(ast, Prop::ADDED_BLOCK)
    }
    // port: Node#setStaticMember
    pub fn set_static_member(self, ast: &mut Ast, is_static: bool) {
        self.put_boolean_prop(ast, Prop::STATIC_MEMBER, is_static)
    }
    // port: Node#isStaticMember
    pub fn is_static_member(self, ast: &Ast) -> bool {
        self.get_boolean_prop(ast, Prop::STATIC_MEMBER)
    }
    // port: Node#setIsGeneratorFunction
    pub fn set_is_generator_function(self, ast: &mut Ast, is_generator: bool) {
        self.put_boolean_prop(ast, Prop::GENERATOR_FN, is_generator)
    }
    // port: Node#isGeneratorFunction
    pub fn is_generator_function(self, ast: &Ast) -> bool {
        self.get_boolean_prop(ast, Prop::GENERATOR_FN)
    }
    // port: Node#setGeneratorMarker
    pub fn set_generator_marker(self, ast: &mut Ast, is_generator_marker: bool) {
        self.put_boolean_prop(ast, Prop::IS_GENERATOR_MARKER, is_generator_marker)
    }
    // port: Node#isGeneratorMarker
    pub fn is_generator_marker(self, ast: &Ast) -> bool {
        self.get_boolean_prop(ast, Prop::IS_GENERATOR_MARKER)
    }
    // port: Node#setGeneratorSafe
    pub fn set_generator_safe(self, ast: &mut Ast, is_generator_safe: bool) {
        self.put_boolean_prop(ast, Prop::IS_GENERATOR_SAFE, is_generator_safe)
    }
    // port: Node#isGeneratorSafe
    pub fn is_generator_safe(self, ast: &Ast) -> bool {
        self.get_boolean_prop(ast, Prop::IS_GENERATOR_SAFE)
    }
    // port: Node#setIsOptionalChainStart
    pub fn set_is_optional_chain_start(self, ast: &mut Ast, is_optional_chain_start: bool) {
        check_state!(
            !is_optional_chain_start
                || self.is_opt_chain_get_elem(ast)
                || self.is_opt_chain_get_prop(ast)
                || self.is_opt_chain_call(ast),
            "cannot make a non-optional node the start of an optional chain."
        );
        self.put_boolean_prop(ast, Prop::START_OF_OPT_CHAIN, is_optional_chain_start);
    }
    // port: Node#isOptionalChainStart
    pub fn is_optional_chain_start(self, ast: &Ast) -> bool {
        self.get_boolean_prop(ast, Prop::START_OF_OPT_CHAIN)
    }
    // port: Node#setIsArrowFunction
    pub fn set_is_arrow_function(self, ast: &mut Ast, is_arrow: bool) {
        check_state!(self.is_function(ast));
        self.put_boolean_prop(ast, Prop::ARROW_FN, is_arrow)
    }
    // port: Node#isArrowFunction
    pub fn is_arrow_function(self, ast: &Ast) -> bool {
        self.is_function(ast) && self.get_boolean_prop(ast, Prop::ARROW_FN)
    }
    // port: Node#setIsAsyncFunction
    pub fn set_is_async_function(self, ast: &mut Ast, is_async: bool) {
        check_state!(self.is_function(ast));
        self.put_boolean_prop(ast, Prop::ASYNC_FN, is_async)
    }
    // port: Node#isAsyncFunction
    pub fn is_async_function(self, ast: &Ast) -> bool {
        self.is_function(ast) && self.get_boolean_prop(ast, Prop::ASYNC_FN)
    }
    // port: Node#isAsyncGeneratorFunction
    pub fn is_async_generator_function(self, ast: &Ast) -> bool {
        self.is_async_function(ast) && self.is_generator_function(ast)
    }
    // port: Node#setYieldAll
    pub fn set_yield_all(self, ast: &mut Ast, is_generator: bool) {
        self.put_boolean_prop(ast, Prop::YIELD_ALL, is_generator)
    }
    // port: Node#isYieldAll
    pub fn is_yield_all(self, ast: &Ast) -> bool {
        self.get_boolean_prop(ast, Prop::YIELD_ALL)
    }
    // port: Node#setTrailingComma
    pub fn set_trailing_comma(self, ast: &mut Ast, has_trailing_comma: bool) {
        if has_trailing_comma {
            ast.presence.names |= TRAILING_COMMA_BIT;
        }
        self.put_boolean_prop(ast, Prop::TRAILING_COMMA, has_trailing_comma)
    }
    // port: Node#hasTrailingComma
    pub fn has_trailing_comma(self, ast: &Ast) -> bool {
        self.get_boolean_prop(ast, Prop::TRAILING_COMMA)
    }
    // port: Node#setSideEffectFlags(int)
    pub fn set_side_effect_flags(self, ast: &mut Ast, flags: i32) {
        check_state!(
            self.is_call(ast)
                || self.is_opt_chain_call(ast)
                || self.is_new(ast)
                || self.is_tagged_template_lit(ast),
            "Side-effect flags can only be set on invocation nodes; got %s",
            self.to_string(ast)
        );
        self.put_int_prop(
            ast,
            Prop::SIDE_EFFECT_FLAGS,
            !flags & SideEffectFlags::USED_BITS_MASK,
        );
    }
    // port: Node#setSideEffectFlags(SideEffectFlags)
    pub fn set_side_effect_flags_from_flags(self, ast: &mut Ast, flags: &SideEffectFlags) {
        self.set_side_effect_flags(ast, flags.value_of());
    }
    // port: Node#getSideEffectFlags
    pub fn get_side_effect_flags(self, ast: &Ast) -> i32 {
        !self.get_int_prop(ast, Prop::SIDE_EFFECT_FLAGS) & SideEffectFlags::USED_BITS_MASK
    }
    // port: Node#isOnlyModifiesThisCall
    pub fn is_only_modifies_this_call(self, ast: &Ast) -> bool {
        let side_effects_besides_mutates_this =
            self.get_side_effect_flags(ast) & !SideEffectFlags::MUTATES_THIS;
        side_effects_besides_mutates_this == SideEffectFlags::NO_SIDE_EFFECTS
    }
    // port: Node#isOnlyModifiesArgumentsCall
    pub fn is_only_modifies_arguments_call(self, ast: &Ast) -> bool {
        let side_effects_besides_mutates_arguments =
            self.get_side_effect_flags(ast) & !SideEffectFlags::MUTATES_ARGUMENTS;
        side_effects_besides_mutates_arguments == SideEffectFlags::NO_SIDE_EFFECTS
    }
    // port: Node#isNoSideEffectsCall
    pub fn is_no_side_effects_call(self, ast: &Ast) -> bool {
        self.get_side_effect_flags(ast) == SideEffectFlags::NO_SIDE_EFFECTS
    }
    // port: Node#mayMutateArguments
    pub fn may_mutate_arguments(self, ast: &Ast) -> bool {
        Self::all_bits_set(
            self.get_side_effect_flags(ast),
            SideEffectFlags::MUTATES_ARGUMENTS,
        )
    }
    // port: Node#mayMutateGlobalStateOrThrow
    pub fn may_mutate_global_state_or_throw(self, ast: &Ast) -> bool {
        Self::any_bit_set(
            self.get_side_effect_flags(ast),
            SideEffectFlags::MUTATES_GLOBAL_STATE | SideEffectFlags::THROWS,
        )
    }
    // port: Node#allBitsSet
    fn all_bits_set(value: i32, mask: i32) -> bool {
        value & mask == mask
    }
    // port: Node#anyBitSet
    fn any_bit_set(value: i32, mask: i32) -> bool {
        value & mask != 0
    }
    // port: Node#getConstantVarFlags
    fn get_constant_var_flags(self, ast: &Ast) -> i32 {
        self.get_int_prop(ast, Prop::CONSTANT_VAR_FLAGS)
    }
    // port: Node#setConstantVarFlag
    fn set_constant_var_flag(self, ast: &mut Ast, flag: i32, value: bool) {
        let mut flags = self.get_constant_var_flags(ast);
        if value {
            flags |= flag;
        } else {
            flags &= !flag;
        }
        self.put_int_prop(ast, Prop::CONSTANT_VAR_FLAGS, flags);
    }
    // port: Node#isDeclaredConstantVar
    pub fn is_declared_constant_var(self, ast: &Ast) -> bool {
        check_state!(
            self.is_name(ast) || self.is_import_star(ast),
            "Should only be called on name or import * nodes. Found %s",
            self.to_string(ast)
        );
        Self::any_bit_set(self.get_constant_var_flags(ast), ConstantVarFlags::DECLARED)
    }
    // port: Node#setDeclaredConstantVar
    pub fn set_declared_constant_var(self, ast: &mut Ast, value: bool) {
        check_state!(
            self.is_name(ast) || self.is_import_star(ast),
            "Should only be called on name or import * nodes. Found %s",
            self.to_string(ast)
        );
        self.set_constant_var_flag(ast, ConstantVarFlags::DECLARED, value);
    }
    // port: Node#isInferredConstantVar
    pub fn is_inferred_constant_var(self, ast: &Ast) -> bool {
        check_state!(
            self.is_name(ast) || self.is_import_star(ast),
            "Should only be called on name or import * nodes. Found %s",
            self.to_string(ast)
        );
        Self::any_bit_set(self.get_constant_var_flags(ast), ConstantVarFlags::INFERRED)
    }
    // port: Node#setInferredConstantVar
    pub fn set_inferred_constant_var(self, ast: &mut Ast, value: bool) {
        check_state!(
            self.is_name(ast) || self.is_import_star(ast),
            "Should only be called on name or import * nodes. Found %s",
            self.to_string(ast)
        );
        self.set_constant_var_flag(ast, ConstantVarFlags::INFERRED, value);
    }
    // port: Node#isQuotedStringKey
    pub fn is_quoted_string_key(self, ast: &Ast) -> bool {
        matches!(
            ast[L(self)].kind_tag(),
            NodeKindTag::String | NodeKindTag::OwnedString
        ) && self.get_boolean_prop(ast, Prop::QUOTED)
    }
    // port: Node#setQuotedStringKey
    pub fn set_quoted_string_key(self, ast: &mut Ast) {
        check_state!(
            matches!(
                ast[L(self)].kind_tag(),
                NodeKindTag::String | NodeKindTag::OwnedString
            ),
            "%s",
            self.to_string(ast)
        );
        self.put_boolean_prop(ast, Prop::QUOTED, true);
    }
    // port: Node#isPrivateName
    /// Returns true if `name`, the name of a property or class member, is a private name, like
    /// `#x`.
    pub fn is_private_name(name: &JsString) -> bool {
        name.starts_with("#")
    }
    // port: Node#isPrivateIdentifier
    pub fn is_private_identifier(self, ast: &Ast) -> bool {
        // Rust-only (performance divergence): check the O(1) prop_masks bit before reading the
        // string table (Java checks isPrivateName first because Java's getBooleanProp walks a list).
        matches!(
            ast[L(self)].kind_tag(),
            NodeKindTag::String | NodeKindTag::OwnedString
        ) && self.get_boolean_prop(ast, Prop::PRIVATE_IDENTIFIER)
            && Self::is_private_name(self.get_string_ref(ast))
    }
    // port: Node#setPrivateIdentifier
    pub fn set_private_identifier(self, ast: &mut Ast) {
        check_state!(
            matches!(
                ast[L(self)].kind_tag(),
                NodeKindTag::String | NodeKindTag::OwnedString
            ),
            "%s",
            self.to_string(ast)
        );
        check_state!(
            NodeId::is_private_name(self.get_string_ref(ast)),
            "%s",
            self.to_string(ast)
        );
        self.put_boolean_prop(ast, Prop::PRIVATE_IDENTIFIER, true);
    }
    // port: Node#isAdd
    pub fn is_add(self, ast: &Ast) -> bool {
        ast[L(self)].token == Token::ADD
    }
    // port: Node#isSub
    pub fn is_sub(self, ast: &Ast) -> bool {
        ast[L(self)].token == Token::SUB
    }
    // port: Node#isAnd
    pub fn is_and(self, ast: &Ast) -> bool {
        ast[L(self)].token == Token::AND
    }
    // port: Node#isAssignAnd
    pub fn is_assign_and(self, ast: &Ast) -> bool {
        ast[L(self)].token == Token::ASSIGN_AND
    }
    // port: Node#isArrayLit
    pub fn is_array_lit(self, ast: &Ast) -> bool {
        ast[L(self)].token == Token::ARRAYLIT
    }
    // port: Node#isArrayPattern
    pub fn is_array_pattern(self, ast: &Ast) -> bool {
        ast[L(self)].token == Token::ARRAY_PATTERN
    }
    // port: Node#isAssign
    pub fn is_assign(self, ast: &Ast) -> bool {
        ast[L(self)].token == Token::ASSIGN
    }
    // port: Node#isAssignAdd
    pub fn is_assign_add(self, ast: &Ast) -> bool {
        ast[L(self)].token == Token::ASSIGN_ADD
    }
    // port: Node#isNormalBlock
    pub fn is_normal_block(self, ast: &Ast) -> bool {
        self.is_block(ast)
    }
    // port: Node#isBlock
    pub fn is_block(self, ast: &Ast) -> bool {
        ast[L(self)].token == Token::BLOCK
    }
    // port: Node#isRoot
    pub fn is_root(self, ast: &Ast) -> bool {
        ast[L(self)].token == Token::ROOT
    }
    // port: Node#isAwait
    pub fn is_await(self, ast: &Ast) -> bool {
        ast[L(self)].token == Token::AWAIT
    }
    // port: Node#isBigInt
    pub fn is_big_int(self, ast: &Ast) -> bool {
        ast[L(self)].token == Token::BIGINT
    }
    // port: Node#isBitNot
    pub fn is_bit_not(self, ast: &Ast) -> bool {
        ast[L(self)].token == Token::BITNOT
    }
    // port: Node#isBreak
    pub fn is_break(self, ast: &Ast) -> bool {
        ast[L(self)].token == Token::BREAK
    }
    // port: Node#isCall
    pub fn is_call(self, ast: &Ast) -> bool {
        ast[L(self)].token == Token::CALL
    }
    // port: Node#isCase
    pub fn is_case(self, ast: &Ast) -> bool {
        ast[L(self)].token == Token::CASE
    }
    // port: Node#isCast
    pub fn is_cast(self, ast: &Ast) -> bool {
        ast[L(self)].token == Token::CAST
    }
    // port: Node#isCatch
    pub fn is_catch(self, ast: &Ast) -> bool {
        ast[L(self)].token == Token::CATCH
    }
    // port: Node#isClass
    pub fn is_class(self, ast: &Ast) -> bool {
        ast[L(self)].token == Token::CLASS
    }
    // port: Node#isClassMembers
    pub fn is_class_members(self, ast: &Ast) -> bool {
        ast[L(self)].token == Token::CLASS_MEMBERS
    }
    // port: Node#isComma
    pub fn is_comma(self, ast: &Ast) -> bool {
        ast[L(self)].token == Token::COMMA
    }
    // port: Node#isComputedProp
    pub fn is_computed_prop(self, ast: &Ast) -> bool {
        ast[L(self)].token == Token::COMPUTED_PROP
    }
    // port: Node#isContinue
    pub fn is_continue(self, ast: &Ast) -> bool {
        ast[L(self)].token == Token::CONTINUE
    }
    // port: Node#isConst
    pub fn is_const(self, ast: &Ast) -> bool {
        ast[L(self)].token == Token::CONST
    }
    // port: Node#isDebugger
    pub fn is_debugger(self, ast: &Ast) -> bool {
        ast[L(self)].token == Token::DEBUGGER
    }
    // port: Node#isDec
    pub fn is_dec(self, ast: &Ast) -> bool {
        ast[L(self)].token == Token::DEC
    }
    // port: Node#isDefaultCase
    pub fn is_default_case(self, ast: &Ast) -> bool {
        ast[L(self)].token == Token::DEFAULT_CASE
    }
    // port: Node#isDefaultValue
    pub fn is_default_value(self, ast: &Ast) -> bool {
        ast[L(self)].token == Token::DEFAULT_VALUE
    }
    // port: Node#isDelProp
    pub fn is_del_prop(self, ast: &Ast) -> bool {
        ast[L(self)].token == Token::DELPROP
    }
    // port: Node#isDestructuringLhs
    pub fn is_destructuring_lhs(self, ast: &Ast) -> bool {
        ast[L(self)].token == Token::DESTRUCTURING_LHS
    }
    // port: Node#isDestructuringPattern
    pub fn is_destructuring_pattern(self, ast: &Ast) -> bool {
        self.is_object_pattern(ast) || self.is_array_pattern(ast)
    }
    // port: Node#isDo
    pub fn is_do(self, ast: &Ast) -> bool {
        ast[L(self)].token == Token::DO
    }
    // port: Node#isEmpty
    pub fn is_empty(self, ast: &Ast) -> bool {
        ast[L(self)].token == Token::EMPTY
    }
    // port: Node#isExponent
    pub fn is_exponent(self, ast: &Ast) -> bool {
        ast[L(self)].token == Token::EXPONENT
    }
    // port: Node#isAssignExponent
    pub fn is_assign_exponent(self, ast: &Ast) -> bool {
        ast[L(self)].token == Token::ASSIGN_EXPONENT
    }
    // port: Node#isExport
    pub fn is_export(self, ast: &Ast) -> bool {
        ast[L(self)].token == Token::EXPORT
    }
    // port: Node#isExportSpec
    pub fn is_export_spec(self, ast: &Ast) -> bool {
        ast[L(self)].token == Token::EXPORT_SPEC
    }
    // port: Node#isExportSpecs
    pub fn is_export_specs(self, ast: &Ast) -> bool {
        ast[L(self)].token == Token::EXPORT_SPECS
    }
    // port: Node#isExprResult
    pub fn is_expr_result(self, ast: &Ast) -> bool {
        ast[L(self)].token == Token::EXPR_RESULT
    }
    // port: Node#isFalse
    pub fn is_false(self, ast: &Ast) -> bool {
        ast[L(self)].token == Token::FALSE
    }
    // port: Node#isVanillaFor
    pub fn is_vanilla_for(self, ast: &Ast) -> bool {
        ast[L(self)].token == Token::FOR
    }
    // port: Node#isForIn
    pub fn is_for_in(self, ast: &Ast) -> bool {
        ast[L(self)].token == Token::FOR_IN
    }
    // port: Node#isForOf
    pub fn is_for_of(self, ast: &Ast) -> bool {
        ast[L(self)].token == Token::FOR_OF
    }
    // port: Node#isForAwaitOf
    pub fn is_for_await_of(self, ast: &Ast) -> bool {
        ast[L(self)].token == Token::FOR_AWAIT_OF
    }
    // port: Node#isFunction
    pub fn is_function(self, ast: &Ast) -> bool {
        ast[L(self)].token == Token::FUNCTION
    }
    // port: Node#isGetterDef
    pub fn is_getter_def(self, ast: &Ast) -> bool {
        ast[L(self)].token == Token::GETTER_DEF
    }
    // port: Node#isGetElem
    pub fn is_get_elem(self, ast: &Ast) -> bool {
        ast[L(self)].token == Token::GETELEM
    }
    // port: Node#isGetProp
    pub fn is_get_prop(self, ast: &Ast) -> bool {
        ast[L(self)].token == Token::GETPROP
    }
    // port: Node#isHook
    pub fn is_hook(self, ast: &Ast) -> bool {
        ast[L(self)].token == Token::HOOK
    }
    // port: Node#isIf
    pub fn is_if(self, ast: &Ast) -> bool {
        ast[L(self)].token == Token::IF
    }
    // port: Node#isImport
    pub fn is_import(self, ast: &Ast) -> bool {
        ast[L(self)].token == Token::IMPORT
    }
    // port: Node#isImportMeta
    pub fn is_import_meta(self, ast: &Ast) -> bool {
        ast[L(self)].token == Token::IMPORT_META
    }
    // port: Node#isImportStar
    pub fn is_import_star(self, ast: &Ast) -> bool {
        ast[L(self)].token == Token::IMPORT_STAR
    }
    // port: Node#isImportSpec
    pub fn is_import_spec(self, ast: &Ast) -> bool {
        ast[L(self)].token == Token::IMPORT_SPEC
    }
    // port: Node#isImportSpecs
    pub fn is_import_specs(self, ast: &Ast) -> bool {
        ast[L(self)].token == Token::IMPORT_SPECS
    }
    // port: Node#isIn
    pub fn is_in(self, ast: &Ast) -> bool {
        ast[L(self)].token == Token::IN
    }
    // port: Node#isInc
    pub fn is_inc(self, ast: &Ast) -> bool {
        ast[L(self)].token == Token::INC
    }
    // port: Node#isInstanceOf
    pub fn is_instance_of(self, ast: &Ast) -> bool {
        ast[L(self)].token == Token::INSTANCEOF
    }
    // port: Node#isInterface
    pub fn is_interface(self, ast: &Ast) -> bool {
        ast[L(self)].token == Token::INTERFACE
    }
    // port: Node#isInterfaceMembers
    pub fn is_interface_members(self, ast: &Ast) -> bool {
        ast[L(self)].token == Token::INTERFACE_MEMBERS
    }
    // port: Node#isRecordType
    pub fn is_record_type(self, ast: &Ast) -> bool {
        ast[L(self)].token == Token::RECORD_TYPE
    }
    // port: Node#isCallSignature
    pub fn is_call_signature(self, ast: &Ast) -> bool {
        ast[L(self)].token == Token::CALL_SIGNATURE
    }
    // port: Node#isIndexSignature
    pub fn is_index_signature(self, ast: &Ast) -> bool {
        ast[L(self)].token == Token::INDEX_SIGNATURE
    }
    // port: Node#isLabel
    pub fn is_label(self, ast: &Ast) -> bool {
        ast[L(self)].token == Token::LABEL
    }
    // port: Node#isLabelName
    pub fn is_label_name(self, ast: &Ast) -> bool {
        ast[L(self)].token == Token::LABEL_NAME
    }
    // port: Node#isLet
    pub fn is_let(self, ast: &Ast) -> bool {
        ast[L(self)].token == Token::LET
    }
    // port: Node#isMemberFunctionDef
    pub fn is_member_function_def(self, ast: &Ast) -> bool {
        ast[L(self)].token == Token::MEMBER_FUNCTION_DEF
    }
    // port: Node#isMemberVariableDef
    pub fn is_member_variable_def(self, ast: &Ast) -> bool {
        ast[L(self)].token == Token::MEMBER_VARIABLE_DEF
    }
    // port: Node#isMemberFieldDef
    pub fn is_member_field_def(self, ast: &Ast) -> bool {
        ast[L(self)].token == Token::MEMBER_FIELD_DEF
    }
    // port: Node#isComputedFieldDef
    pub fn is_computed_field_def(self, ast: &Ast) -> bool {
        ast[L(self)].token == Token::COMPUTED_FIELD_DEF
    }
    // port: Node#isModuleBody
    pub fn is_module_body(self, ast: &Ast) -> bool {
        ast[L(self)].token == Token::MODULE_BODY
    }
    // port: Node#isName
    pub fn is_name(self, ast: &Ast) -> bool {
        ast[L(self)].token == Token::NAME
    }
    // port: Node#isNE
    pub fn is_ne(self, ast: &Ast) -> bool {
        ast[L(self)].token == Token::NE
    }
    // port: Node#isSHNE
    pub fn is_shne(self, ast: &Ast) -> bool {
        ast[L(self)].token == Token::SHNE
    }
    // port: Node#isEQ
    pub fn is_eq(self, ast: &Ast) -> bool {
        ast[L(self)].token == Token::EQ
    }
    // port: Node#isSHEQ
    pub fn is_sheq(self, ast: &Ast) -> bool {
        ast[L(self)].token == Token::SHEQ
    }
    // port: Node#isNeg
    pub fn is_neg(self, ast: &Ast) -> bool {
        ast[L(self)].token == Token::NEG
    }
    // port: Node#isNew
    pub fn is_new(self, ast: &Ast) -> bool {
        ast[L(self)].token == Token::NEW
    }
    // port: Node#isNot
    pub fn is_not(self, ast: &Ast) -> bool {
        ast[L(self)].token == Token::NOT
    }
    // port: Node#isNull
    pub fn is_null(self, ast: &Ast) -> bool {
        ast[L(self)].token == Token::NULL
    }
    // port: Node#isNullishCoalesce
    pub fn is_nullish_coalesce(self, ast: &Ast) -> bool {
        ast[L(self)].token == Token::COALESCE
    }
    // port: Node#isAssignNullishCoalesce
    pub fn is_assign_nullish_coalesce(self, ast: &Ast) -> bool {
        ast[L(self)].token == Token::ASSIGN_COALESCE
    }
    // port: Node#isNumber
    pub fn is_number(self, ast: &Ast) -> bool {
        ast[L(self)].token == Token::NUMBER
    }
    // port: Node#isObjectLit
    pub fn is_object_lit(self, ast: &Ast) -> bool {
        ast[L(self)].token == Token::OBJECTLIT
    }
    // port: Node#isObjectPattern
    pub fn is_object_pattern(self, ast: &Ast) -> bool {
        ast[L(self)].token == Token::OBJECT_PATTERN
    }
    // port: Node#isOptChainCall
    pub fn is_opt_chain_call(self, ast: &Ast) -> bool {
        ast[L(self)].token == Token::OPTCHAIN_CALL
    }
    // port: Node#isOptChainGetElem
    pub fn is_opt_chain_get_elem(self, ast: &Ast) -> bool {
        ast[L(self)].token == Token::OPTCHAIN_GETELEM
    }
    // port: Node#isOptChainGetProp
    pub fn is_opt_chain_get_prop(self, ast: &Ast) -> bool {
        ast[L(self)].token == Token::OPTCHAIN_GETPROP
    }
    // port: Node#isOr
    pub fn is_or(self, ast: &Ast) -> bool {
        ast[L(self)].token == Token::OR
    }
    // port: Node#isAssignOr
    pub fn is_assign_or(self, ast: &Ast) -> bool {
        ast[L(self)].token == Token::ASSIGN_OR
    }
    // port: Node#isParamList
    pub fn is_param_list(self, ast: &Ast) -> bool {
        ast[L(self)].token == Token::PARAM_LIST
    }
    // port: Node#isPos
    pub fn is_pos(self, ast: &Ast) -> bool {
        ast[L(self)].token == Token::POS
    }
    // port: Node#isRegExp
    pub fn is_reg_exp(self, ast: &Ast) -> bool {
        ast[L(self)].token == Token::REGEXP
    }
    // port: Node#isRest
    pub fn is_rest(self, ast: &Ast) -> bool {
        ast[L(self)].token == Token::ITER_REST || ast[L(self)].token == Token::OBJECT_REST
    }
    // port: Node#isObjectRest
    pub fn is_object_rest(self, ast: &Ast) -> bool {
        ast[L(self)].token == Token::OBJECT_REST
    }
    // port: Node#isReturn
    pub fn is_return(self, ast: &Ast) -> bool {
        ast[L(self)].token == Token::RETURN
    }
    // port: Node#isScript
    pub fn is_script(self, ast: &Ast) -> bool {
        ast[L(self)].token == Token::SCRIPT
    }
    // port: Node#isSetterDef
    pub fn is_setter_def(self, ast: &Ast) -> bool {
        ast[L(self)].token == Token::SETTER_DEF
    }
    // port: Node#isSpread
    pub fn is_spread(self, ast: &Ast) -> bool {
        ast[L(self)].token == Token::ITER_SPREAD || ast[L(self)].token == Token::OBJECT_SPREAD
    }
    // port: Node#isString
    pub fn is_string(self, ast: &Ast) -> bool {
        ast[L(self)].token == Token::STRINGLIT
    }
    // port: Node#isStringKey
    pub fn is_string_key(self, ast: &Ast) -> bool {
        ast[L(self)].token == Token::STRING_KEY
    }
    // port: Node#isStringLit
    pub fn is_string_lit(self, ast: &Ast) -> bool {
        ast[L(self)].token == Token::STRINGLIT
    }
    // port: Node#isSuper
    pub fn is_super(self, ast: &Ast) -> bool {
        ast[L(self)].token == Token::SUPER
    }
    // port: Node#isSwitch
    pub fn is_switch(self, ast: &Ast) -> bool {
        ast[L(self)].token == Token::SWITCH
    }
    // port: Node#isSwitchBody
    pub fn is_switch_body(self, ast: &Ast) -> bool {
        ast[L(self)].token == Token::SWITCH_BODY
    }
    // port: Node#isTaggedTemplateLit
    pub fn is_tagged_template_lit(self, ast: &Ast) -> bool {
        ast[L(self)].token == Token::TAGGED_TEMPLATELIT
    }
    // port: Node#isTemplateLit
    pub fn is_template_lit(self, ast: &Ast) -> bool {
        ast[L(self)].token == Token::TEMPLATELIT
    }
    // port: Node#isTemplateLitString
    pub fn is_template_lit_string(self, ast: &Ast) -> bool {
        ast[L(self)].token == Token::TEMPLATELIT_STRING
    }
    // port: Node#isTemplateLitSub
    pub fn is_template_lit_sub(self, ast: &Ast) -> bool {
        ast[L(self)].token == Token::TEMPLATELIT_SUB
    }
    // port: Node#isThis
    pub fn is_this(self, ast: &Ast) -> bool {
        ast[L(self)].token == Token::THIS
    }
    // port: Node#isThrow
    pub fn is_throw(self, ast: &Ast) -> bool {
        ast[L(self)].token == Token::THROW
    }
    // port: Node#isTrue
    pub fn is_true(self, ast: &Ast) -> bool {
        ast[L(self)].token == Token::TRUE
    }
    // port: Node#isTry
    pub fn is_try(self, ast: &Ast) -> bool {
        ast[L(self)].token == Token::TRY
    }
    // port: Node#isTypeOf
    pub fn is_type_of(self, ast: &Ast) -> bool {
        ast[L(self)].token == Token::TYPEOF
    }
    // port: Node#isVar
    pub fn is_var(self, ast: &Ast) -> bool {
        ast[L(self)].token == Token::VAR
    }
    // port: Node#isVoid
    pub fn is_void(self, ast: &Ast) -> bool {
        ast[L(self)].token == Token::VOID
    }
    // port: Node#isWhile
    pub fn is_while(self, ast: &Ast) -> bool {
        ast[L(self)].token == Token::WHILE
    }
    // port: Node#isWith
    pub fn is_with(self, ast: &Ast) -> bool {
        ast[L(self)].token == Token::WITH
    }
    // port: Node#isYield
    pub fn is_yield(self, ast: &Ast) -> bool {
        ast[L(self)].token == Token::YIELD
    }
    // port: Node#isDeclare
    pub fn is_declare(self, ast: &Ast) -> bool {
        ast[L(self)].token == Token::DECLARE
    }
}
fn arc_option_ptr_eq<T: ?Sized>(a: &Option<Arc<T>>, b: &Option<Arc<T>>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(a), Some(b)) => Arc::ptr_eq(a, b),
        _ => false,
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecursionMode {
    SHALLOW,
    DEEP_NO_SHADOW,
    DEEP,
}
impl RecursionMode {
    // port: RecursionMode#recurseShadowAst
    pub fn recurse_shadow_ast(self) -> bool {
        self == Self::DEEP
    }
    // port: RecursionMode#recurseChildren
    pub fn recurse_children(self) -> bool {
        self == Self::DEEP || self == Self::DEEP_NO_SHADOW
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TypeComparison {
    IGNORE,
    COMPARE,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JsDocComparison {
    IGNORE,
    COMPARE,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SideEffectComparison {
    IGNORE,
    COMPARE,
}
#[derive(Debug)]
pub struct SiblingNodeIterable {
    start: Option<NodeId>,
}
impl SiblingNodeIterable {
    // port: SiblingNodeIterable#SiblingNodeIterable
    fn new(start: Option<NodeId>) -> Self {
        Self { start }
    }
    // port: SiblingNodeIterable#iterator
    pub fn iterator<'a>(&self, ast: &'a Ast) -> SiblingNodeIterator<'a> {
        SiblingNodeIterator::new(ast, self.start)
    }
}
pub struct SiblingNodeIterator<'a> {
    ast: &'a Ast,
    current: Option<NodeId>,
}
impl<'a> SiblingNodeIterator<'a> {
    // port: SiblingNodeIterator#SiblingNodeIterator
    fn new(ast: &'a Ast, start: Option<NodeId>) -> Self {
        Self {
            ast,
            current: start,
        }
    }
    // port: SiblingNodeIterator#hasNext
    pub fn has_next(&self) -> bool {
        self.current.is_some()
    }
    // port: SiblingNodeIterator#remove
    pub fn remove(&mut self) -> ! {
        panic!("UnsupportedOperationException")
    }
}
impl Iterator for SiblingNodeIterator<'_> {
    type Item = NodeId;
    // port: SiblingNodeIterator#next
    fn next(&mut self) -> Option<NodeId> {
        let n = self.current?;
        self.current = n.get_next(self.ast);
        Some(n)
    }
}
pub struct SiblingNodeCursor {
    current: Option<NodeId>,
}
impl SiblingNodeCursor {
    // port: SiblingNodeIterator#SiblingNodeIterator
    fn new(start: Option<NodeId>) -> Self {
        Self { current: start }
    }
    // port: SiblingNodeIterator#hasNext
    pub fn has_next(&self) -> bool {
        self.current.is_some()
    }
    // port: SiblingNodeIterator#next
    pub fn next(&mut self, ast: &Ast) -> Option<NodeId> {
        let n = self.current?;
        self.current = n.get_next(ast);
        Some(n)
    }
    // port: SiblingNodeIterator#remove
    pub fn remove(&mut self) -> ! {
        panic!("UnsupportedOperationException")
    }
}
pub struct AncestorIterable<'a> {
    ast: &'a Ast,
    cur: Option<NodeId>,
}
impl<'a> AncestorIterable<'a> {
    // port: AncestorIterable#AncestorIterable
    fn new(ast: &'a Ast, cur: Option<NodeId>) -> Self {
        Self { ast, cur }
    }
    // port: AncestorIterable#iterator
    pub fn iterator(&mut self) -> &mut Self {
        self
    }
    // port: AncestorIterable#hasNext
    pub fn has_next(&self) -> bool {
        self.cur.is_some()
    }
    // port: AncestorIterable#remove
    pub fn remove(&mut self) -> ! {
        panic!("UnsupportedOperationException")
    }
}
impl Iterator for AncestorIterable<'_> {
    type Item = NodeId;
    // port: AncestorIterable#next
    fn next(&mut self) -> Option<NodeId> {
        let n = self.cur?;
        self.cur = n.get_parent(self.ast);
        Some(n)
    }
}
pub struct AncestorCursor {
    cur: Option<NodeId>,
}
impl AncestorCursor {
    // port: AncestorIterable#hasNext
    pub fn has_next(&self) -> bool {
        self.cur.is_some()
    }
    // port: AncestorIterable#next
    pub fn next(&mut self, ast: &Ast) -> Option<NodeId> {
        let n = self.cur?;
        self.cur = n.get_parent(ast);
        Some(n)
    }
    // port: AncestorIterable#remove
    pub fn remove(&mut self) -> ! {
        panic!("UnsupportedOperationException")
    }
}
#[derive(Debug, Clone, Copy)]
pub struct SideEffectFlags {
    value: i32,
}
impl SideEffectFlags {
    pub const MUTATES_GLOBAL_STATE: i32 = 1;
    pub const MUTATES_THIS: i32 = 2;
    pub const MUTATES_ARGUMENTS: i32 = 4;
    pub const THROWS: i32 = 8;
    pub const USED_BITS_MASK: i32 = (1 << 4) - 1;
    pub const NO_SIDE_EFFECTS: i32 = 0;
    pub const ALL_SIDE_EFFECTS: i32 =
        Self::MUTATES_GLOBAL_STATE | Self::MUTATES_THIS | Self::MUTATES_ARGUMENTS | Self::THROWS;
    // port: SideEffectFlags#SideEffectFlags()
    pub fn new() -> Self {
        Self {
            value: Self::ALL_SIDE_EFFECTS,
        }
    }
    // port: SideEffectFlags#SideEffectFlags(int)
    pub fn with_value(value: i32) -> Self {
        Self { value }
    }
    // port: SideEffectFlags#valueOf
    pub fn value_of(&self) -> i32 {
        self.value
    }
    // port: SideEffectFlags#setAllFlags
    pub fn set_all_flags(&mut self) -> &mut Self {
        self.value = Self::ALL_SIDE_EFFECTS;
        self
    }
    // port: SideEffectFlags#clearAllFlags
    pub fn clear_all_flags(&mut self) -> &mut Self {
        self.value = Self::NO_SIDE_EFFECTS;
        self
    }
    // port: SideEffectFlags#setMutatesGlobalState
    pub fn set_mutates_global_state(&mut self) -> &mut Self {
        self.value |= Self::MUTATES_GLOBAL_STATE | Self::MUTATES_ARGUMENTS | Self::MUTATES_THIS;
        self
    }
    // port: SideEffectFlags#setThrows
    pub fn set_throws(&mut self) -> &mut Self {
        self.value |= Self::THROWS;
        self
    }
    // port: SideEffectFlags#setMutatesThis
    pub fn set_mutates_this(&mut self) -> &mut Self {
        self.value |= Self::MUTATES_THIS;
        self
    }
    // port: SideEffectFlags#setMutatesArguments
    pub fn set_mutates_arguments(&mut self) -> &mut Self {
        self.value |= Self::MUTATES_ARGUMENTS;
        self
    }
}
impl Default for SideEffectFlags {
    fn default() -> Self {
        Self::new()
    }
}
impl fmt::Display for SideEffectFlags {
    // port: SideEffectFlags#toString
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Side effects: ")?;
        if self.value & Self::MUTATES_THIS != 0 {
            f.write_str("this ")?;
        }
        if self.value & Self::MUTATES_GLOBAL_STATE != 0 {
            f.write_str("global ")?;
        }
        if self.value & Self::THROWS != 0 {
            f.write_str("throw ")?;
        }
        if self.value & Self::MUTATES_ARGUMENTS != 0 {
            f.write_str("args ")?;
        }
        Ok(())
    }
}
struct ConstantVarFlags;
impl ConstantVarFlags {
    const DECLARED: i32 = 1;
    const INFERRED: i32 = 2;
    // port: ConstantVarFlags#ConstantVarFlags
    fn new() -> Self {
        Self
    }
}
impl Default for ConstantVarFlags {
    fn default() -> Self {
        Self::new()
    }
}
impl crate::java_lang::JavaHashCode for NodeId {
    // port: Object#hashCode
    // Node's Java identity hash varies per JVM. Use deterministic arena identity.
    fn hash_code(&self) -> i32 {
        self.0.get() as i32
    }
}

#[cfg(test)]
mod arena_storage_tests {
    use super::*;
    use crate::jscomp_colors::standard_colors;

    #[test]
    fn subtree_tokens_follow_changes_to_leaves_and_cached_branches() {
        let mut ast = Ast::new();
        let count =
            |ast: &mut Ast, node| ast.cached_subtree_size_in_mode(node, SubtreeCacheMode::Verify);
        let leaf = ast.new_node(Token::EMPTY);
        let branch = ast.new_node_with_child(Token::BLOCK, leaf);
        let root = ast.new_node_with_child(Token::ROOT, branch);
        assert!(root.subtree_tokens(&ast).may_have_function_or_class());
        assert_eq!(count(&mut ast, root), 3);
        assert!(!root.subtree_tokens(&ast).may_have_function_or_class());
        assert!(!branch.subtree_tokens(&ast).may_have_accessors());

        // set_token changes no links. The old summary must stop excluding the new token
        // immediately, even when the changed node was an uncached leaf.
        leaf.set_token(&mut ast, Token::FUNCTION);
        assert!(root.subtree_tokens(&ast).may_have_function_or_class());
        assert_eq!(count(&mut ast, root), 3);
        assert!(root.subtree_tokens(&ast).may_have_function_or_class());
        assert!(root.subtree_tokens(&ast).may_have_change_scope());
        // Both FUNCTION and CLASS can introduce bindings, but only the
        // function starts a change scope. Scripts start one as well.
        leaf.set_token(&mut ast, Token::CLASS);
        assert_eq!(count(&mut ast, root), 3);
        assert!(root.subtree_tokens(&ast).may_have_function_or_class());
        assert!(!root.subtree_tokens(&ast).may_have_change_scope());
        leaf.set_token(&mut ast, Token::SCRIPT);
        assert!(root.subtree_tokens(&ast).may_have_change_scope());
        assert_eq!(count(&mut ast, root), 3);
        assert!(root.subtree_tokens(&ast).may_have_change_scope());
        assert!(!root.subtree_tokens(&ast).may_have_function_or_class());
        assert!(!root.subtree_tokens(&ast).may_have_assignment());
        branch.set_token(&mut ast, Token::INC);
        assert!(root.subtree_tokens(&ast).may_have_assignment());
        assert_eq!(count(&mut ast, root), 3);
        assert!(root.subtree_tokens(&ast).may_have_assignment());

        leaf.detach(&mut ast);
        assert_eq!(count(&mut ast, root), 2);
        assert!(!root.subtree_tokens(&ast).may_have_function_or_class());
        let copy = branch.clone_tree(&mut ast);
        copy.set_token(&mut ast, Token::OBJECTLIT);
        root.add_child_to_back(&mut ast, copy);
        assert!(root.subtree_tokens(&ast).may_have_accessors());
        assert_eq!(count(&mut ast, root), 3);
        assert!(root.subtree_tokens(&ast).may_have_accessors());
        assert!(!root.subtree_tokens(&ast).may_have_declaration());
        assert!(!root.subtree_tokens(&ast).may_have_call());
        copy.set_token(&mut ast, Token::CALL);
        assert!(root.subtree_tokens(&ast).may_have_call());
        assert_eq!(count(&mut ast, root), 3);
        copy.set_token(&mut ast, Token::OPTCHAIN_CALL);
        assert!(root.subtree_tokens(&ast).may_have_call());
        copy.set_token(&mut ast, Token::NAME);
        assert_eq!(count(&mut ast, root), 3);
        assert!(!root.subtree_tokens(&ast).may_have_call());
    }

    #[test]
    fn subtree_sizes_follow_edits_to_both_trees() {
        let mut ast = Ast::new();
        let first = ast.new_node(Token::EMPTY);
        let last = ast.new_node(Token::EMPTY);
        let left = ast.new_node_with_children2(Token::BLOCK, first, last);
        let right = ast.new_node(Token::BLOCK);
        let root = ast.new_node_with_children2(Token::ROOT, left, right);
        assert_eq!(ast.cached_subtree_size(root), 5);

        let middle = ast.new_node(Token::EMPTY);
        middle.insert_before(&mut ast, last);
        assert_eq!(ast.cached_subtree_size(left), 4);
        assert_eq!(ast.cached_subtree_size(root), 6);
        let copy = left.clone_tree(&mut ast);
        right.add_child_to_back(&mut ast, copy);
        assert_eq!(ast.cached_subtree_size(root), 10);

        let detached = left.remove_children(&mut ast);
        assert_eq!(ast.cached_subtree_size(root), 7);
        right.add_children_to_front(&mut ast, detached);
        assert_eq!(ast.cached_subtree_size(root), 10);
        copy.detach_children(&mut ast);
        assert_eq!(ast.cached_subtree_size(root), 7);

        left.detach(&mut ast);
        let replacement = ast.new_node_with_child(Token::BLOCK, left);
        last.replace_with(&mut ast, replacement);
        assert_eq!(ast.cached_subtree_size(root), 7);
        let extra = ast.new_node(Token::EMPTY);
        extra.insert_after(&mut ast, replacement);
        assert_eq!(ast.cached_subtree_size(root), 8);
        first.detach(&mut ast);
        left.add_child_to_front(&mut ast, first);
        assert_eq!(ast.cached_subtree_size(left), 2);
        assert_eq!(ast.cached_subtree_size(root), 8);
    }

    #[test]
    fn subtree_sizes_stay_exact_across_the_cache_limit() {
        let mut ast = Ast::default();
        let wide = ast.new_node(Token::BLOCK);
        let root = ast.new_node_with_child(Token::BLOCK, wide);
        let limit = i32::from(u16::MAX);
        for _ in 0..limit - 2 {
            let leaf = ast.new_node(Token::EMPTY);
            wide.add_child_to_back(&mut ast, leaf);
        }
        assert_eq!(ast.cached_subtree_size(wide), limit - 1);
        assert_eq!(ast.cached_subtree_size(root), limit);
        let leaf = ast.new_node(Token::EMPTY);
        wide.add_child_to_back(&mut ast, leaf);
        assert_eq!(ast.cached_subtree_size(wide), limit);
        assert_eq!(ast.cached_subtree_size(root), limit + 1);
        let tail = ast.new_node(Token::EMPTY);
        wide.add_child_to_back(&mut ast, tail);
        assert_eq!(ast.cached_subtree_size(root), limit + 2);
        assert_eq!(ast.cached_subtree_size(wide), limit + 1);
        tail.detach(&mut ast);
        leaf.detach(&mut ast);
        assert_eq!(ast.cached_subtree_size(root), limit);
        assert_eq!(ast.cached_subtree_size(wide), limit - 1);
    }

    #[test]
    fn large_subtree_cache_and_parallel_cold_sizing_stay_exact() {
        let mut ast = Ast::new();
        let count =
            |ast: &mut Ast, node| ast.cached_subtree_size_in_mode(node, SubtreeCacheMode::Verify);
        let root = ast.new_node(Token::ROOT);
        let mut scripts = Vec::new();
        let mut empty_blocks = Vec::new();
        for s in 0..6 {
            let script = ast.new_node(Token::SCRIPT);
            let block = ast.new_node(Token::BLOCK);
            script.add_child_to_back(&mut ast, block);
            // 9000 leaves per script (> 8191 sentinel, 6 * ~9003 > 50_000 parallel threshold).
            for _ in 0..9000 {
                let leaf = ast.new_node(Token::EMPTY);
                block.add_child_to_back(&mut ast, leaf);
            }
            if s == 3 {
                block
                    .get_first_child(&ast)
                    .unwrap()
                    .set_token(&mut ast, Token::VAR);
            }
            let empty_leaf_block = ast.new_node(Token::BLOCK);
            script.add_child_to_back(&mut ast, empty_leaf_block);
            root.add_child_to_back(&mut ast, script);
            scripts.push(script);
            empty_blocks.push(empty_leaf_block);
        }
        let expected_per_script = 1 + 1 + 9000 + 1;
        let expected_total = 1 + 6 * expected_per_script;
        // Cold parallel count on ROOT.
        assert_eq!(count(&mut ast, root), expected_total);
        assert!(ast.large_subtree_sizes.contains_key(&root));
        assert!(root.subtree_tokens(&ast).may_have_declaration());
        assert!(!root.subtree_tokens(&ast).may_have_assignment());
        assert!(!scripts[2].subtree_tokens(&ast).may_have_declaration());
        assert!(scripts[3].subtree_tokens(&ast).may_have_declaration());
        for &script in &scripts {
            assert_eq!(count(&mut ast, script), expected_per_script);
            assert!(ast.large_subtree_sizes.contains_key(&script));
        }
        // Mutating a previously-leaf child (empty_leaf_block) must still invalidate script & root!
        let added = ast.new_node(Token::EMPTY);
        empty_blocks[2].add_child_to_back(&mut ast, added);
        assert!(!ast.large_subtree_sizes.contains_key(&root));
        assert!(!ast.large_subtree_sizes.contains_key(&scripts[2]));
        assert!(ast.large_subtree_sizes.contains_key(&scripts[0]));
        assert_eq!(count(&mut ast, root), expected_total + 1);
        assert_eq!(count(&mut ast, scripts[2]), expected_per_script + 1);
        // Shrinking a large subtree below 8191 evicts it from large_subtree_sizes.
        let detached = scripts[0].get_first_child(&ast).unwrap().detach(&mut ast);
        assert!(!ast.large_subtree_sizes.contains_key(&scripts[0]));
        assert_eq!(count(&mut ast, scripts[0]), 2);
        assert_eq!(count(&mut ast, root), expected_total + 1 - (1 + 9000));
        scripts[0].add_child_to_front(&mut ast, detached);
        assert_eq!(count(&mut ast, root), expected_total + 1);
    }

    #[test]
    fn old_snapshot_name_masks_keep_define_diagnostics_enabled() {
        use serde::de::value::{Error, U16Deserializer};

        let old_mask = WatchedName::Goog.bit();
        let names =
            PresenceSummary::deserialize_names(U16Deserializer::<Error>::new(old_mask)).unwrap();
        assert_eq!(
            names,
            old_mask | WatchedName::ClosureDefines.bit() | TRAILING_COMMA_BIT
        );
    }

    #[test]
    fn untyped_nodes_use_no_type_slots_and_names_keep_their_identity() {
        let mut ast = Ast::new();
        let text = JsString::from_units(vec![0xd800, 0x61]);
        let pool = LazyInternedStringList::new(vec![text.clone()]);
        let n = ast.new_string_with_token(Token::NAME, text.clone());
        let expected = n.get_string(&ast);
        n.set_original_name_from_string_pool(&mut ast, &pool, 0);
        let copy = n.clone_node(&mut ast);
        let dest = ast.new_node(Token::EMPTY);
        dest.srcref_if_missing(&mut ast, copy);
        n.set_original_name(&mut ast, None);
        n.copy_type_from(&mut ast, copy);
        dest.set_color(&mut ast, None);
        n.set_jstype(&mut ast, None);
        assert_eq!(ast.types.capacity(), 0);
        assert_eq!(std::mem::size_of::<NodeCold>(), 12);
        assert!(n.get_original_name(&ast).is_none());
        assert!(dest.get_original_name(&ast).unwrap().ptr_eq(&expected));
        assert!(copy.get_original_name(&ast).unwrap().ptr_eq(&expected));
        n.set_original_name(&mut ast, Some(text));
        n.set_original_name_from_name(&mut ast, n);
        assert_eq!(
            ast.original_names.len(),
            usize::from(!expected.is_interned())
        );
    }

    #[test]
    fn appending_a_worker_relocates_names_and_types_across_the_template_bound() {
        let mut dest = Ast::new();
        let first = dest.new_string("other");
        first.set_original_name_from_name(&mut dest, first);
        first.set_color(&mut dest, Some(standard_colors::NUMBER.clone()));

        let mut worker = Ast::new_for_preparse();
        let a = worker.new_string("original");
        a.set_original_name_from_name(&mut worker, a);
        let expected = a.get_string(&worker);
        a.set_jstype(&mut worker, Some(TypeId(23)));
        JSTypeExpression::implicit_template_bound(&mut worker);
        let b = a.clone_node(&mut worker);
        b.set_jstype(&mut worker, None);
        b.set_color(&mut worker, Some(standard_colors::STRING.clone()));
        let untyped = worker.new_node(Token::EMPTY);
        let map = dest.append_preparsed(worker);
        let (a, b, untyped) = (map.map(a), map.map(b), map.map(untyped));
        let expected_table_entries = if expected.is_interned() { 0 } else { 2 };
        assert_eq!(dest.original_names.len(), expected_table_entries);
        assert!(b.get_original_name(&dest).unwrap().ptr_eq(&expected));
        assert!(a.get_original_name(&dest).unwrap().ptr_eq(&expected));
        assert_eq!(a.get_jstype(&dest), Some(TypeId(23)));
        assert!(b.get_color(&dest).unwrap().ptr_eq(&standard_colors::STRING));
        assert!(
            first
                .get_color(&dest)
                .unwrap()
                .ptr_eq(&standard_colors::NUMBER)
        );
        assert!(untyped.get_color(&dest).is_none());
        assert!(untyped.get_jstype(&dest).is_none());
        assert!(
            JSTypeExpression::implicit_template_bound(&mut dest)
                .get_root()
                .get_jstype(&dest)
                .is_none()
        );
        a.copy_type_from(&mut dest, b);
        assert!(a.get_color(&dest).unwrap().ptr_eq(&standard_colors::STRING));
        b.copy_type_from(&mut dest, untyped);
        assert!(b.get_color(&dest).is_none());
    }

    #[test]
    fn snapshots_restore_original_name_sharing_without_merging_distinct_strings() {
        use super::snapshot::AstSnapshot;

        let source: Arc<dyn StaticSourceFile> =
            Arc::new(SimpleSourceFile::new("sample", SourceKind::EXTERN));
        let mut worker = Ast::new_for_preparse();
        let first = worker.new_node(Token::EMPTY);
        let shared = JsString::from_units(vec![0xdfff]);
        NodeId::store_original_name(&mut worker, first, Some(shared));
        let second = first.clone_node(&mut worker);
        let distinct = worker.new_node(Token::EMPTY);
        NodeId::store_original_name(
            &mut worker,
            distinct,
            Some(JsString::from_units(vec![0xdfff])),
        );
        let root = worker.new_node_with_children3(Token::BLOCK, first, second, distinct);
        first.set_jstype(&mut worker, Some(TypeId(1)));
        assert!(AstSnapshot::<String>::capture(&worker, root, &source).is_none());
        first.set_jstype(&mut worker, None);
        let snapshot = AstSnapshot::<String>::capture(&worker, root, &source).unwrap();

        let mut dest = Ast::new();
        let previous = dest.new_string("already present");
        previous.set_original_name_from_name(&mut dest, previous);
        let root = snapshot.append(&mut dest, source);
        let names: Vec<_> = root
            .children(&dest)
            .map(|n| n.get_original_name(&dest).unwrap())
            .collect();
        assert_eq!(names[0].as_units(), &[0xdfff]);
        assert!(names[0].ptr_eq(&names[1]));
        assert_eq!(names[0], names[2]);
        assert!(!names[0].ptr_eq(&names[2]));
        let prev_is_interned = previous.get_original_name(&dest).unwrap().is_interned();
        assert_eq!(
            dest.original_names.len(),
            if prev_is_interned { 2 } else { 3 }
        );
        assert_eq!(dest.types.capacity(), 0);
    }

    #[test]
    fn inline_number_boundaries_transitions_and_spill_on_child_attach() {
        // Exact boundary checks for try_inline_number (0..=8191, positive +0.0 only).
        assert_eq!(try_inline_number(0.0), Some(0));
        assert_eq!(try_inline_number(8191.0), Some(8191));
        assert_eq!(try_inline_number(8192.0), None);
        assert_eq!(try_inline_number(-0.0), None);
        assert_eq!(try_inline_number(-1.0), None);
        assert_eq!(try_inline_number(1.5), None);
        assert_eq!(try_inline_number(f64::NAN), None);
        assert_eq!(try_inline_number(f64::INFINITY), None);

        let mut ast = Ast::new();
        // Valid positive doubles accepted by Rhino's Node::new_number / set_double.
        let n0 = ast.new_number(0.0);
        let n_max = ast.new_number(8191.0);
        let n_over = ast.new_number(8192.0);
        let n_frac = ast.new_number(1.5);
        let n_inf = ast.new_number(f64::INFINITY);

        assert_eq!(
            ast.links[n0.arena_index()].kind_tag(),
            NodeKindTag::InlineNumber
        );
        assert_eq!(
            ast.links[n_max.arena_index()].kind_tag(),
            NodeKindTag::InlineNumber
        );
        assert_eq!(
            ast.links[n_over.arena_index()].kind_tag(),
            NodeKindTag::Number
        );
        assert_eq!(
            ast.links[n_frac.arena_index()].kind_tag(),
            NodeKindTag::Number
        );
        assert_eq!(
            ast.links[n_inf.arena_index()].kind_tag(),
            NodeKindTag::Number
        );

        assert_eq!(n0.get_double(&ast).to_bits(), 0.0_f64.to_bits());
        assert_eq!(n_max.get_double(&ast), 8191.0);
        assert_eq!(n_over.get_double(&ast), 8192.0);
        assert_eq!(n_frac.get_double(&ast), 1.5);
        assert_eq!(n_inf.get_double(&ast), f64::INFINITY);

        // Transitions between inline and spilled via set_double.
        n0.set_double(&mut ast, 42.0);
        assert_eq!(
            ast.links[n0.arena_index()].kind_tag(),
            NodeKindTag::InlineNumber
        );
        assert_eq!(n0.get_double(&ast), 42.0);

        n0.set_double(&mut ast, 9000.5);
        assert_eq!(ast.links[n0.arena_index()].kind_tag(), NodeKindTag::Number);
        assert_eq!(n0.get_double(&ast), 9000.5);

        n_over.set_double(&mut ast, 7.0);
        assert_eq!(
            ast.links[n_over.arena_index()].kind_tag(),
            NodeKindTag::InlineNumber
        );
        assert_eq!(n_over.get_double(&ast), 7.0);
        assert!(!ast.other_kinds.contains_key(&n_over));

        // Attaching a child to an InlineNumber spills it cleanly so subtree_size caching is safe.
        let child = ast.new_node(Token::EMPTY);
        n_max.add_child_to_back(&mut ast, child);
        assert_eq!(
            ast.links[n_max.arena_index()].kind_tag(),
            NodeKindTag::Number
        );
        assert_eq!(n_max.get_double(&ast), 8191.0);
        assert_eq!(ast.cached_subtree_size(n_max), 2);
        // set_double on a node with children must keep it spilled (not overwrite subtree_size).
        n_max.set_double(&mut ast, 5.0);
        assert_eq!(
            ast.links[n_max.arena_index()].kind_tag(),
            NodeKindTag::Number
        );
        assert_eq!(n_max.get_double(&ast), 5.0);
        assert_eq!(ast.cached_subtree_size(n_max), 2);
        // clone_tree of a spilled number with children must also remain spilled.
        let cloned = n_max.clone_tree(&mut ast);
        assert_eq!(
            ast.links[cloned.arena_index()].kind_tag(),
            NodeKindTag::Number
        );
        assert_eq!(cloned.get_double(&ast), 5.0);
        assert_eq!(ast.cached_subtree_size(cloned), 2);
    }
}
