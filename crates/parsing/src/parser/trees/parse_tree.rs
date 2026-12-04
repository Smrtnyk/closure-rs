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
// Ported from Closure Compiler (https://github.com/google/closure-compiler), commit 89e9466:
//   src/com/google/javascript/jscomp/parsing/parser/trees/ParseTree.java.

use super::*;
use crate::parser::{
    identifier_token::IdentifierToken, literal_token::LiteralToken,
    string_literal_token::StringLiteralToken,
};
use closure_rhino::jscomp_parsing_parser::util::source_position::SourceFileId;
use std::num::NonZeroU32;

// Rust-only (performance divergence): store every ParseTree node, child list, comma position
// list, identifier payload, and token in a flat per-parse arena (`ParseTreeArena`) indexed by
// 4-byte `Copy` handles (`TreeId` / `TokenId` / `IdentId`), eliminating all `Rc<ParseTree>`,
// `Box<XTree>`, per-node `Vec<Tree>`, and recursive tree-drop traffic.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TreeId(NonZeroU32);

pub type Tree = TreeId;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TokenId(NonZeroU32);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct IdentId(NonZeroU32);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TreeList {
    start: u32,
    len: u32,
}
impl TreeList {
    pub const EMPTY: Self = Self { start: 0, len: 0 };
    #[inline]
    pub fn len(self) -> usize {
        self.len as usize
    }
    #[inline]
    pub fn is_empty(self) -> bool {
        self.len == 0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OptTreeList {
    start: u32,
    /// `u32::MAX` encodes `None` so `OptTreeList` stays 8 bytes (`Copy`).
    len: u32,
}
impl OptTreeList {
    pub const NONE: Self = Self {
        start: 0,
        len: u32::MAX,
    };
    #[inline]
    pub fn from_option(opt: Option<TreeList>) -> Self {
        match opt {
            None => Self::NONE,
            Some(list) => {
                debug_assert_ne!(list.len, u32::MAX);
                Self {
                    start: list.start,
                    len: list.len,
                }
            }
        }
    }
    #[inline]
    pub fn as_list(self) -> Option<TreeList> {
        if self.len == u32::MAX {
            None
        } else {
            Some(TreeList {
                start: self.start,
                len: self.len,
            })
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PosList {
    start: u32,
    len: u32,
}
impl PosList {
    pub const EMPTY: Self = Self { start: 0, len: 0 };
    #[inline]
    pub fn len(self) -> usize {
        self.len as usize
    }
    #[inline]
    pub fn is_empty(self) -> bool {
        self.len == 0
    }
}

/// Rust-only (performance divergence): 24-byte `SourceRange` omitting the per-file `SourceFileId`
/// stored once on `ParseTreeArena`.
#[derive(Clone, Copy, Debug)]
pub struct CompactRange {
    pub start_offset: i32,
    pub start_line: i32,
    pub start_column: i32,
    pub end_offset: i32,
    pub end_line: i32,
    pub end_column: i32,
}
impl CompactRange {
    #[inline]
    pub fn from_source_range(range: SourceRange) -> Self {
        Self {
            start_offset: range.start.offset,
            start_line: range.start.line,
            start_column: range.start.column,
            end_offset: range.end.offset,
            end_line: range.end.line,
            end_column: range.end.column,
        }
    }
    #[inline]
    pub fn start_position(self, source: Option<SourceFileId>) -> SourcePosition {
        SourcePosition::new(
            source,
            self.start_offset,
            self.start_line,
            self.start_column,
        )
    }
    #[inline]
    pub fn end_position(self, source: Option<SourceFileId>) -> SourcePosition {
        SourcePosition::new(source, self.end_offset, self.end_line, self.end_column)
    }
    #[inline]
    pub fn to_source_range(self, source: Option<SourceFileId>) -> SourceRange {
        SourceRange::new(self.start_position(source), self.end_position(source))
    }
}

#[derive(Debug)]
pub struct ParseTreeArena {
    source_file_id: Option<SourceFileId>,
    trees: Vec<ParseTree>,
    lists: Vec<TreeId>,
    positions: Vec<SourcePosition>,
    identifiers: Vec<IdentifierToken>,
    tokens: Vec<Token>,
}

impl ParseTreeArena {
    pub fn with_estimated_capacity(
        source_file_id: Option<SourceFileId>,
        source_len: usize,
    ) -> Self {
        // Rust-only (performance divergence): only pre-reserve for larger files (>= 16 KiB) with
        // ratios tuned to real JS inputs so small modules never bloat parallel-parse RSS while
        // large files avoid repeated doubling copies.
        let (trees_cap, lists_cap, idents_cap) = if source_len >= 16384 {
            (source_len / 8, source_len / 32, source_len / 20)
        } else {
            (0, 0, 0)
        };
        Self {
            source_file_id,
            trees: Vec::with_capacity(trees_cap),
            lists: Vec::with_capacity(lists_cap),
            positions: Vec::new(),
            identifiers: Vec::with_capacity(idents_cap),
            tokens: Vec::new(),
        }
    }

    #[inline]
    pub fn alloc(&mut self, location: SourceRange, data: ParseTreeData) -> TreeId {
        self.trees.push(ParseTree {
            location: CompactRange::from_source_range(location),
            data,
        });
        TreeId(
            NonZeroU32::new(u32::try_from(self.trees.len()).expect("ParseTreeArena overflow"))
                .unwrap(),
        )
    }

    #[inline]
    pub fn alloc_list(&mut self, items: &[TreeId]) -> TreeList {
        if items.is_empty() {
            return TreeList::EMPTY;
        }
        let start = u32::try_from(self.lists.len()).expect("ParseTreeArena list overflow");
        let len = u32::try_from(items.len()).expect("ParseTreeArena list overflow");
        self.lists.extend_from_slice(items);
        TreeList { start, len }
    }

    #[inline]
    pub fn alloc_single_tree_list(&mut self, item: TreeId) -> TreeList {
        let start = u32::try_from(self.lists.len()).expect("ParseTreeArena list overflow");
        self.lists.push(item);
        TreeList { start, len: 1 }
    }

    #[inline]
    pub fn alloc_positions(&mut self, items: &[SourcePosition]) -> PosList {
        if items.is_empty() {
            return PosList::EMPTY;
        }
        let start = u32::try_from(self.positions.len()).expect("ParseTreeArena pos overflow");
        let len = u32::try_from(items.len()).expect("ParseTreeArena pos overflow");
        self.positions.extend_from_slice(items);
        PosList { start, len }
    }

    #[inline]
    pub fn alloc_token(&mut self, token: Token) -> TokenId {
        self.tokens.push(token);
        TokenId(
            NonZeroU32::new(
                u32::try_from(self.tokens.len()).expect("ParseTreeArena token overflow"),
            )
            .unwrap(),
        )
    }

    #[inline]
    pub fn alloc_opt_token(&mut self, token: Option<Token>) -> Option<TokenId> {
        token.map(|t| self.alloc_token(t))
    }

    #[inline]
    pub fn alloc_ident(&mut self, token: Token) -> IdentId {
        self.identifiers.push(token.into_identifier());
        IdentId(
            NonZeroU32::new(
                u32::try_from(self.identifiers.len()).expect("ParseTreeArena ident overflow"),
            )
            .unwrap(),
        )
    }

    #[inline]
    pub fn alloc_opt_ident(&mut self, token: Option<Token>) -> Option<IdentId> {
        token.map(|t| self.alloc_ident(t))
    }

    #[inline]
    pub fn get(&self, id: TreeId) -> &ParseTree {
        &self.trees[(id.0.get() - 1) as usize]
    }

    #[inline]
    pub fn type_of(&self, id: TreeId) -> ParseTreeType {
        self.get(id).type_()
    }

    #[inline]
    pub fn start(&self, id: TreeId) -> SourcePosition {
        self.get(id).location.start_position(self.source_file_id)
    }

    #[inline]
    pub fn end(&self, id: TreeId) -> SourcePosition {
        self.get(id).location.end_position(self.source_file_id)
    }

    #[inline]
    pub fn location(&self, id: TreeId) -> SourceRange {
        self.get(id).location.to_source_range(self.source_file_id)
    }

    #[inline]
    pub fn tree_list(&self, list: TreeList) -> &[TreeId] {
        let start = list.start as usize;
        &self.lists[start..start + list.len as usize]
    }

    #[inline]
    pub fn opt_tree_list(&self, list: OptTreeList) -> Option<&[TreeId]> {
        list.as_list().map(|l| self.tree_list(l))
    }

    #[inline]
    pub fn pos_list(&self, list: PosList) -> &[SourcePosition] {
        let start = list.start as usize;
        &self.positions[start..start + list.len as usize]
    }

    #[inline]
    pub fn token(&self, id: TokenId) -> &Token {
        &self.tokens[(id.0.get() - 1) as usize]
    }

    #[inline]
    pub fn opt_token(&self, id: Option<TokenId>) -> Option<&Token> {
        id.map(|id| self.token(id))
    }

    #[inline]
    pub fn ident(&self, id: IdentId) -> &IdentifierToken {
        &self.identifiers[(id.0.get() - 1) as usize]
    }

    #[inline]
    pub fn opt_ident(&self, id: Option<IdentId>) -> Option<&IdentifierToken> {
        id.map(|id| self.ident(id))
    }

    /// Reconstructs a `Token` from a `LiteralExpressionTree` (used by `parse_object_pattern_field`
    /// when a literal key is parsed via `parse_literal_expression`).
    pub fn literal_token(&self, id: TreeId) -> Token {
        let tree = self.get(id);
        let lit = tree.as_literal_expression();
        let location = tree.location.to_source_range(self.source_file_id);
        match lit.literal_type {
            TokenType::STRING => {
                StringLiteralToken::new_source_backed(location, lit.has_unescaped_unicode_sep)
            }
            TokenType::NUMBER | TokenType::BIGINT | TokenType::REGULAR_EXPRESSION => {
                LiteralToken::new_source_backed(
                    lit.literal_type,
                    location,
                    lit.has_numeric_separator,
                )
            }
            other => Token::new(other, location),
        }
    }

    // port: ParseTree#isPattern
    pub fn is_pattern(&self, mut id: TreeId) -> bool {
        while let ParseTreeData::ParenExpressionTree(p) = self.get(id).data {
            id = p.expression;
        }
        matches!(
            self.type_of(id),
            ParseTreeType::ARRAY_PATTERN | ParseTreeType::OBJECT_PATTERN
        )
    }

    // Is valid assignment target for non-vanilla assignment operators like `+=`, `-+`, `**=`, etc
    // port: ParseTree#isValidNonVanillaAssignmentTarget
    pub fn is_valid_non_vanilla_assignment_target(&self, mut id: TreeId) -> bool {
        while let ParseTreeData::ParenExpressionTree(p) = self.get(id).data {
            id = p.expression;
        }
        matches!(
            self.type_of(id),
            ParseTreeType::IDENTIFIER_EXPRESSION
                | ParseTreeType::MEMBER_EXPRESSION
                | ParseTreeType::MEMBER_LOOKUP_EXPRESSION
                | ParseTreeType::DEFAULT_PARAMETER
        )
    }

    // Is valid assignment target for any assignment operator like `=`, `+=`, `-+`, `**=`, etc
    // port: ParseTree#isValidAssignmentTarget
    pub fn is_valid_assignment_target(&self, mut id: TreeId) -> bool {
        while let ParseTreeData::ParenExpressionTree(p) = self.get(id).data {
            id = p.expression;
        }
        matches!(
            self.type_of(id),
            ParseTreeType::IDENTIFIER_EXPRESSION
                | ParseTreeType::MEMBER_EXPRESSION
                | ParseTreeType::MEMBER_LOOKUP_EXPRESSION
                | ParseTreeType::ARRAY_PATTERN
                | ParseTreeType::OBJECT_PATTERN
                | ParseTreeType::DEFAULT_PARAMETER
        )
    }

    // port: ParseTree#isRestParameter
    #[inline]
    pub fn is_rest_parameter(&self, id: TreeId) -> bool {
        self.type_of(id) == ParseTreeType::ITER_REST
    }
}

// Rust-only (performance divergence): every variant is `Copy`, <= 20 bytes, and stored inline
// inside `ParseTreeArena::trees` with zero `Box` or `Rc` allocations and no `Drop` impl.
#[derive(Clone, Copy, Debug)]
pub enum ParseTreeData {
    ArgumentListTree(ArgumentListTree),
    ArrayLiteralExpressionTree(ArrayLiteralExpressionTree),
    ArrayPatternTree(ArrayPatternTree),
    AwaitExpressionTree(AwaitExpressionTree),
    BinaryOperatorTree(BinaryOperatorTree),
    BlockTree(BlockTree),
    BreakStatementTree(BreakStatementTree),
    CallExpressionTree(CallExpressionTree),
    CaseClauseTree(CaseClauseTree),
    CatchTree(CatchTree),
    ClassDeclarationTree(ClassDeclarationTree),
    CommaExpressionTree(CommaExpressionTree),
    ComputedPropertyDefinitionTree(ComputedPropertyDefinitionTree),
    ComputedPropertyFieldTree(ComputedPropertyFieldTree),
    ComputedPropertyGetterTree(ComputedPropertyGetterTree),
    ComputedPropertyMethodTree(ComputedPropertyMethodTree),
    ComputedPropertySetterTree(ComputedPropertySetterTree),
    ConditionalExpressionTree(ConditionalExpressionTree),
    ContinueStatementTree(ContinueStatementTree),
    DebuggerStatementTree(DebuggerStatementTree),
    DefaultClauseTree(DefaultClauseTree),
    DefaultParameterTree(DefaultParameterTree),
    DoWhileStatementTree(DoWhileStatementTree),
    DynamicImportTree(DynamicImportTree),
    EmptyStatementTree(EmptyStatementTree),
    ExportDeclarationTree(ExportDeclarationTree),
    ExportSpecifierTree(ExportSpecifierTree),
    ExpressionStatementTree(ExpressionStatementTree),
    FieldDeclarationTree(FieldDeclarationTree),
    FinallyTree(FinallyTree),
    ForAwaitOfStatementTree(ForAwaitOfStatementTree),
    ForInStatementTree(ForInStatementTree),
    ForOfStatementTree(ForOfStatementTree),
    ForStatementTree(ForStatementTree),
    FormalParameterListTree(FormalParameterListTree),
    GetAccessorTree(GetAccessorTree),
    IdentifierExpressionTree(IdentifierExpressionTree),
    IfStatementTree(IfStatementTree),
    ImportDeclarationTree(ImportDeclarationTree),
    ImportMetaExpressionTree(ImportMetaExpressionTree),
    ImportSpecifierTree(ImportSpecifierTree),
    IterRestTree(IterRestTree),
    IterSpreadTree(IterSpreadTree),
    LabelledStatementTree(LabelledStatementTree),
    LiteralExpressionTree(LiteralExpressionTree),
    MemberExpressionTree(MemberExpressionTree),
    MemberLookupExpressionTree(MemberLookupExpressionTree),
    MissingPrimaryExpressionTree(MissingPrimaryExpressionTree),
    NewExpressionTree(NewExpressionTree),
    NewTargetExpressionTree(NewTargetExpressionTree),
    NullTree(NullTree),
    ObjectLiteralExpressionTree(ObjectLiteralExpressionTree),
    ObjectPatternTree(ObjectPatternTree),
    ObjectRestTree(ObjectRestTree),
    ObjectSpreadTree(ObjectSpreadTree),
    OptChainCallExpressionTree(OptChainCallExpressionTree),
    OptionalMemberExpressionTree(OptionalMemberExpressionTree),
    OptionalMemberLookupExpressionTree(OptionalMemberLookupExpressionTree),
    ParenExpressionTree(ParenExpressionTree),
    ProgramTree(ProgramTree),
    PropertyNameAssignmentTree(PropertyNameAssignmentTree),
    ReturnStatementTree(ReturnStatementTree),
    SetAccessorTree(SetAccessorTree),
    SuperExpressionTree(SuperExpressionTree),
    SwitchStatementTree(SwitchStatementTree),
    TemplateLiteralExpressionTree(TemplateLiteralExpressionTree),
    TemplateLiteralPortionTree(TemplateLiteralPortionTree),
    TemplateSubstitutionTree(TemplateSubstitutionTree),
    ThisExpressionTree(ThisExpressionTree),
    ThrowStatementTree(ThrowStatementTree),
    TryStatementTree(TryStatementTree),
    UnaryExpressionTree(UnaryExpressionTree),
    UpdateExpressionTree(UpdateExpressionTree),
    VariableDeclarationListTree(VariableDeclarationListTree),
    VariableDeclarationTree(VariableDeclarationTree),
    VariableStatementTree(VariableStatementTree),
    WhileStatementTree(WhileStatementTree),
    WithStatementTree(WithStatementTree),
    YieldExpressionTree(YieldExpressionTree),
    FunctionDeclarationTree(FunctionDeclarationTree),
}

// An abstract syntax tree for JavaScript parse trees.
// Immutable.
// A plain old data structure. Should include data members and simple accessors only.
//
// Derived classes should have a 'Tree' suffix. Each concrete derived class should have a
// ParseTreeType whose name matches the derived class name.
//
// A parse tree derived from source should have a non-null location. A parse tree that is
// synthesized by the compiler may have a null location.
//
// When adding a new subclass of ParseTree you must also do the following:
//   - add a new entry to ParseTreeType
//   - add ParseTree.asXTree()
#[derive(Clone, Copy, Debug)]
pub struct ParseTree {
    pub location: CompactRange,
    pub data: ParseTreeData,
}
const _: () = assert!(std::mem::size_of::<ParseTree>() == 48);
const _: () = assert!(!std::mem::needs_drop::<ParseTree>());

impl ParseTree {
    #[inline]
    pub fn type_(&self) -> ParseTreeType {
        match self.data {
            ParseTreeData::ArgumentListTree(_) => ParseTreeType::ARGUMENT_LIST,
            ParseTreeData::ArrayLiteralExpressionTree(_) => ParseTreeType::ARRAY_LITERAL_EXPRESSION,
            ParseTreeData::ArrayPatternTree(_) => ParseTreeType::ARRAY_PATTERN,
            ParseTreeData::AwaitExpressionTree(_) => ParseTreeType::AWAIT_EXPRESSION,
            ParseTreeData::BinaryOperatorTree(_) => ParseTreeType::BINARY_OPERATOR,
            ParseTreeData::BlockTree(_) => ParseTreeType::BLOCK,
            ParseTreeData::BreakStatementTree(_) => ParseTreeType::BREAK_STATEMENT,
            ParseTreeData::CallExpressionTree(_) => ParseTreeType::CALL_EXPRESSION,
            ParseTreeData::CaseClauseTree(_) => ParseTreeType::CASE_CLAUSE,
            ParseTreeData::CatchTree(_) => ParseTreeType::CATCH,
            ParseTreeData::ClassDeclarationTree(_) => ParseTreeType::CLASS_DECLARATION,
            ParseTreeData::CommaExpressionTree(_) => ParseTreeType::COMMA_EXPRESSION,
            ParseTreeData::ComputedPropertyDefinitionTree(_) => {
                ParseTreeType::COMPUTED_PROPERTY_DEFINITION
            }
            ParseTreeData::ComputedPropertyFieldTree(_) => ParseTreeType::COMPUTED_PROPERTY_FIELD,
            ParseTreeData::ComputedPropertyGetterTree(_) => ParseTreeType::COMPUTED_PROPERTY_GETTER,
            ParseTreeData::ComputedPropertyMethodTree(_) => ParseTreeType::COMPUTED_PROPERTY_METHOD,
            ParseTreeData::ComputedPropertySetterTree(_) => ParseTreeType::COMPUTED_PROPERTY_SETTER,
            ParseTreeData::ConditionalExpressionTree(_) => ParseTreeType::CONDITIONAL_EXPRESSION,
            ParseTreeData::ContinueStatementTree(_) => ParseTreeType::CONTINUE_STATEMENT,
            ParseTreeData::DebuggerStatementTree(_) => ParseTreeType::DEBUGGER_STATEMENT,
            ParseTreeData::DefaultClauseTree(_) => ParseTreeType::DEFAULT_CLAUSE,
            ParseTreeData::DefaultParameterTree(_) => ParseTreeType::DEFAULT_PARAMETER,
            ParseTreeData::DoWhileStatementTree(_) => ParseTreeType::DO_WHILE_STATEMENT,
            ParseTreeData::DynamicImportTree(_) => ParseTreeType::DYNAMIC_IMPORT_EXPRESSION,
            ParseTreeData::EmptyStatementTree(_) => ParseTreeType::EMPTY_STATEMENT,
            ParseTreeData::ExportDeclarationTree(_) => ParseTreeType::EXPORT_DECLARATION,
            ParseTreeData::ExportSpecifierTree(_) => ParseTreeType::EXPORT_SPECIFIER,
            ParseTreeData::ExpressionStatementTree(_) => ParseTreeType::EXPRESSION_STATEMENT,
            ParseTreeData::FieldDeclarationTree(_) => ParseTreeType::FIELD_DECLARATION,
            ParseTreeData::FinallyTree(_) => ParseTreeType::FINALLY,
            ParseTreeData::ForAwaitOfStatementTree(_) => ParseTreeType::FOR_AWAIT_OF_STATEMENT,
            ParseTreeData::ForInStatementTree(_) => ParseTreeType::FOR_IN_STATEMENT,
            ParseTreeData::ForOfStatementTree(_) => ParseTreeType::FOR_OF_STATEMENT,
            ParseTreeData::ForStatementTree(_) => ParseTreeType::FOR_STATEMENT,
            ParseTreeData::FormalParameterListTree(_) => ParseTreeType::FORMAL_PARAMETER_LIST,
            ParseTreeData::GetAccessorTree(_) => ParseTreeType::GET_ACCESSOR,
            ParseTreeData::IdentifierExpressionTree(_) => ParseTreeType::IDENTIFIER_EXPRESSION,
            ParseTreeData::IfStatementTree(_) => ParseTreeType::IF_STATEMENT,
            ParseTreeData::ImportDeclarationTree(_) => ParseTreeType::IMPORT_DECLARATION,
            ParseTreeData::ImportMetaExpressionTree(_) => ParseTreeType::IMPORT_META_EXPRESSION,
            ParseTreeData::ImportSpecifierTree(_) => ParseTreeType::IMPORT_SPECIFIER,
            ParseTreeData::IterRestTree(_) => ParseTreeType::ITER_REST,
            ParseTreeData::IterSpreadTree(_) => ParseTreeType::ITER_SPREAD,
            ParseTreeData::LabelledStatementTree(_) => ParseTreeType::LABELLED_STATEMENT,
            ParseTreeData::LiteralExpressionTree(_) => ParseTreeType::LITERAL_EXPRESSION,
            ParseTreeData::MemberExpressionTree(_) => ParseTreeType::MEMBER_EXPRESSION,
            ParseTreeData::MemberLookupExpressionTree(_) => ParseTreeType::MEMBER_LOOKUP_EXPRESSION,
            ParseTreeData::MissingPrimaryExpressionTree(_) => {
                ParseTreeType::MISSING_PRIMARY_EXPRESSION
            }
            ParseTreeData::NewExpressionTree(_) => ParseTreeType::NEW_EXPRESSION,
            ParseTreeData::NewTargetExpressionTree(_) => ParseTreeType::NEW_TARGET_EXPRESSION,
            ParseTreeData::NullTree(_) => ParseTreeType::NULL,
            ParseTreeData::ObjectLiteralExpressionTree(_) => {
                ParseTreeType::OBJECT_LITERAL_EXPRESSION
            }
            ParseTreeData::ObjectPatternTree(_) => ParseTreeType::OBJECT_PATTERN,
            ParseTreeData::ObjectRestTree(_) => ParseTreeType::OBJECT_REST,
            ParseTreeData::ObjectSpreadTree(_) => ParseTreeType::OBJECT_SPREAD,
            ParseTreeData::OptChainCallExpressionTree(_) => {
                ParseTreeType::OPT_CHAIN_CALL_EXPRESSION
            }
            ParseTreeData::OptionalMemberExpressionTree(_) => {
                ParseTreeType::OPT_CHAIN_MEMBER_EXPRESSION
            }
            ParseTreeData::OptionalMemberLookupExpressionTree(_) => {
                ParseTreeType::OPT_CHAIN_MEMBER_LOOKUP_EXPRESSION
            }
            ParseTreeData::ParenExpressionTree(_) => ParseTreeType::PAREN_EXPRESSION,
            ParseTreeData::ProgramTree(_) => ParseTreeType::PROGRAM,
            ParseTreeData::PropertyNameAssignmentTree(_) => ParseTreeType::PROPERTY_NAME_ASSIGNMENT,
            ParseTreeData::ReturnStatementTree(_) => ParseTreeType::RETURN_STATEMENT,
            ParseTreeData::SetAccessorTree(_) => ParseTreeType::SET_ACCESSOR,
            ParseTreeData::SuperExpressionTree(_) => ParseTreeType::SUPER_EXPRESSION,
            ParseTreeData::SwitchStatementTree(_) => ParseTreeType::SWITCH_STATEMENT,
            ParseTreeData::TemplateLiteralExpressionTree(_) => {
                ParseTreeType::TEMPLATE_LITERAL_EXPRESSION
            }
            ParseTreeData::TemplateLiteralPortionTree(_) => ParseTreeType::TEMPLATE_LITERAL_PORTION,
            ParseTreeData::TemplateSubstitutionTree(_) => ParseTreeType::TEMPLATE_SUBSTITUTION,
            ParseTreeData::ThisExpressionTree(_) => ParseTreeType::THIS_EXPRESSION,
            ParseTreeData::ThrowStatementTree(_) => ParseTreeType::THROW_STATEMENT,
            ParseTreeData::TryStatementTree(_) => ParseTreeType::TRY_STATEMENT,
            ParseTreeData::UnaryExpressionTree(_) => ParseTreeType::UNARY_EXPRESSION,
            ParseTreeData::UpdateExpressionTree(_) => ParseTreeType::UPDATE_EXPRESSION,
            ParseTreeData::VariableDeclarationListTree(_) => {
                ParseTreeType::VARIABLE_DECLARATION_LIST
            }
            ParseTreeData::VariableDeclarationTree(_) => ParseTreeType::VARIABLE_DECLARATION,
            ParseTreeData::VariableStatementTree(_) => ParseTreeType::VARIABLE_STATEMENT,
            ParseTreeData::WhileStatementTree(_) => ParseTreeType::WHILE_STATEMENT,
            ParseTreeData::WithStatementTree(_) => ParseTreeType::WITH_STATEMENT,
            ParseTreeData::YieldExpressionTree(_) => ParseTreeType::YIELD_EXPRESSION,
            ParseTreeData::FunctionDeclarationTree(_) => ParseTreeType::FUNCTION_DECLARATION,
        }
    }
    pub fn as_argument_list(&self) -> &ArgumentListTree {
        match &self.data {
            ParseTreeData::ArgumentListTree(value) => value,
            _ => panic!("ClassCastException: ArgumentListTree"),
        }
    }
    // port: ParseTree#asArrayLiteralExpression
    pub fn as_array_literal_expression(&self) -> &ArrayLiteralExpressionTree {
        match &self.data {
            ParseTreeData::ArrayLiteralExpressionTree(value) => value,
            _ => panic!("ClassCastException: ArrayLiteralExpressionTree"),
        }
    }
    // port: ParseTree#asArrayPattern
    pub fn as_array_pattern(&self) -> &ArrayPatternTree {
        match &self.data {
            ParseTreeData::ArrayPatternTree(value) => value,
            _ => panic!("ClassCastException: ArrayPatternTree"),
        }
    }
    // port: ParseTree#asBinaryOperator
    pub fn as_binary_operator(&self) -> &BinaryOperatorTree {
        match &self.data {
            ParseTreeData::BinaryOperatorTree(value) => value,
            _ => panic!("ClassCastException: BinaryOperatorTree"),
        }
    }
    // port: ParseTree#asBlock
    pub fn as_block(&self) -> &BlockTree {
        match &self.data {
            ParseTreeData::BlockTree(value) => value,
            _ => panic!("ClassCastException: BlockTree"),
        }
    }
    // port: ParseTree#asBreakStatement
    pub fn as_break_statement(&self) -> &BreakStatementTree {
        match &self.data {
            ParseTreeData::BreakStatementTree(value) => value,
            _ => panic!("ClassCastException: BreakStatementTree"),
        }
    }
    // port: ParseTree#asCallExpression
    pub fn as_call_expression(&self) -> &CallExpressionTree {
        match &self.data {
            ParseTreeData::CallExpressionTree(value) => value,
            _ => panic!("ClassCastException: CallExpressionTree"),
        }
    }
    // port: ParseTree#asOptChainCallExpression
    pub fn as_opt_chain_call_expression(&self) -> &OptChainCallExpressionTree {
        match &self.data {
            ParseTreeData::OptChainCallExpressionTree(value) => value,
            _ => panic!("ClassCastException: OptChainCallExpressionTree"),
        }
    }
    // port: ParseTree#asCaseClause
    pub fn as_case_clause(&self) -> &CaseClauseTree {
        match &self.data {
            ParseTreeData::CaseClauseTree(value) => value,
            _ => panic!("ClassCastException: CaseClauseTree"),
        }
    }
    // port: ParseTree#asCatch
    pub fn as_catch(&self) -> &CatchTree {
        match &self.data {
            ParseTreeData::CatchTree(value) => value,
            _ => panic!("ClassCastException: CatchTree"),
        }
    }
    // port: ParseTree#asClassDeclaration
    pub fn as_class_declaration(&self) -> &ClassDeclarationTree {
        match &self.data {
            ParseTreeData::ClassDeclarationTree(value) => value,
            _ => panic!("ClassCastException: ClassDeclarationTree"),
        }
    }
    // port: ParseTree#asCommaExpression
    pub fn as_comma_expression(&self) -> &CommaExpressionTree {
        match &self.data {
            ParseTreeData::CommaExpressionTree(value) => value,
            _ => panic!("ClassCastException: CommaExpressionTree"),
        }
    }
    // port: ParseTree#asComputedPropertyDefinition
    pub fn as_computed_property_definition(&self) -> &ComputedPropertyDefinitionTree {
        match &self.data {
            ParseTreeData::ComputedPropertyDefinitionTree(value) => value,
            _ => panic!("ClassCastException: ComputedPropertyDefinitionTree"),
        }
    }
    // port: ParseTree#asComputedPropertyField
    pub fn as_computed_property_field(&self) -> &ComputedPropertyFieldTree {
        match &self.data {
            ParseTreeData::ComputedPropertyFieldTree(value) => value,
            _ => panic!("ClassCastException: ComputedPropertyFieldTree"),
        }
    }
    // port: ParseTree#asComputedPropertyGetter
    pub fn as_computed_property_getter(&self) -> &ComputedPropertyGetterTree {
        match &self.data {
            ParseTreeData::ComputedPropertyGetterTree(value) => value,
            _ => panic!("ClassCastException: ComputedPropertyGetterTree"),
        }
    }
    // port: ParseTree#asComputedPropertyMethod
    pub fn as_computed_property_method(&self) -> &ComputedPropertyMethodTree {
        match &self.data {
            ParseTreeData::ComputedPropertyMethodTree(value) => value,
            _ => panic!("ClassCastException: ComputedPropertyMethodTree"),
        }
    }
    // port: ParseTree#asComputedPropertySetter
    pub fn as_computed_property_setter(&self) -> &ComputedPropertySetterTree {
        match &self.data {
            ParseTreeData::ComputedPropertySetterTree(value) => value,
            _ => panic!("ClassCastException: ComputedPropertySetterTree"),
        }
    }
    // port: ParseTree#asConditionalExpression
    pub fn as_conditional_expression(&self) -> &ConditionalExpressionTree {
        match &self.data {
            ParseTreeData::ConditionalExpressionTree(value) => value,
            _ => panic!("ClassCastException: ConditionalExpressionTree"),
        }
    }
    // port: ParseTree#asContinueStatement
    pub fn as_continue_statement(&self) -> &ContinueStatementTree {
        match &self.data {
            ParseTreeData::ContinueStatementTree(value) => value,
            _ => panic!("ClassCastException: ContinueStatementTree"),
        }
    }
    // port: ParseTree#asDebuggerStatement
    pub fn as_debugger_statement(&self) -> &DebuggerStatementTree {
        match &self.data {
            ParseTreeData::DebuggerStatementTree(value) => value,
            _ => panic!("ClassCastException: DebuggerStatementTree"),
        }
    }
    // port: ParseTree#asDefaultClause
    pub fn as_default_clause(&self) -> &DefaultClauseTree {
        match &self.data {
            ParseTreeData::DefaultClauseTree(value) => value,
            _ => panic!("ClassCastException: DefaultClauseTree"),
        }
    }
    // port: ParseTree#asDefaultParameter
    pub fn as_default_parameter(&self) -> &DefaultParameterTree {
        match &self.data {
            ParseTreeData::DefaultParameterTree(value) => value,
            _ => panic!("ClassCastException: DefaultParameterTree"),
        }
    }
    // port: ParseTree#asDoWhileStatement
    pub fn as_do_while_statement(&self) -> &DoWhileStatementTree {
        match &self.data {
            ParseTreeData::DoWhileStatementTree(value) => value,
            _ => panic!("ClassCastException: DoWhileStatementTree"),
        }
    }
    // port: ParseTree#asEmptyStatement
    pub fn as_empty_statement(&self) -> &EmptyStatementTree {
        match &self.data {
            ParseTreeData::EmptyStatementTree(value) => value,
            _ => panic!("ClassCastException: EmptyStatementTree"),
        }
    }
    // port: ParseTree#asExportDeclaration
    pub fn as_export_declaration(&self) -> &ExportDeclarationTree {
        match &self.data {
            ParseTreeData::ExportDeclarationTree(value) => value,
            _ => panic!("ClassCastException: ExportDeclarationTree"),
        }
    }
    // port: ParseTree#asExportSpecifier
    pub fn as_export_specifier(&self) -> &ExportSpecifierTree {
        match &self.data {
            ParseTreeData::ExportSpecifierTree(value) => value,
            _ => panic!("ClassCastException: ExportSpecifierTree"),
        }
    }
    // port: ParseTree#asExpressionStatement
    pub fn as_expression_statement(&self) -> &ExpressionStatementTree {
        match &self.data {
            ParseTreeData::ExpressionStatementTree(value) => value,
            _ => panic!("ClassCastException: ExpressionStatementTree"),
        }
    }
    // port: ParseTree#asFinally
    pub fn as_finally(&self) -> &FinallyTree {
        match &self.data {
            ParseTreeData::FinallyTree(value) => value,
            _ => panic!("ClassCastException: FinallyTree"),
        }
    }
    // port: ParseTree#asForOfStatement
    pub fn as_for_of_statement(&self) -> &ForOfStatementTree {
        match &self.data {
            ParseTreeData::ForOfStatementTree(value) => value,
            _ => panic!("ClassCastException: ForOfStatementTree"),
        }
    }
    // port: ParseTree#asForInStatement
    pub fn as_for_in_statement(&self) -> &ForInStatementTree {
        match &self.data {
            ParseTreeData::ForInStatementTree(value) => value,
            _ => panic!("ClassCastException: ForInStatementTree"),
        }
    }
    // port: ParseTree#asFormalParameterList
    pub fn as_formal_parameter_list(&self) -> &FormalParameterListTree {
        match &self.data {
            ParseTreeData::FormalParameterListTree(value) => value,
            _ => panic!("ClassCastException: FormalParameterListTree"),
        }
    }
    // port: ParseTree#asForStatement
    pub fn as_for_statement(&self) -> &ForStatementTree {
        match &self.data {
            ParseTreeData::ForStatementTree(value) => value,
            _ => panic!("ClassCastException: ForStatementTree"),
        }
    }
    // port: ParseTree#asFunctionDeclaration
    pub fn as_function_declaration(&self) -> &FunctionDeclarationTree {
        match &self.data {
            ParseTreeData::FunctionDeclarationTree(value) => value,
            _ => panic!("ClassCastException: FunctionDeclarationTree"),
        }
    }
    // port: ParseTree#asGetAccessor
    pub fn as_get_accessor(&self) -> &GetAccessorTree {
        match &self.data {
            ParseTreeData::GetAccessorTree(value) => value,
            _ => panic!("ClassCastException: GetAccessorTree"),
        }
    }
    // port: ParseTree#asIdentifierExpression
    pub fn as_identifier_expression(&self) -> &IdentifierExpressionTree {
        match &self.data {
            ParseTreeData::IdentifierExpressionTree(value) => value,
            _ => panic!("ClassCastException: IdentifierExpressionTree"),
        }
    }
    // port: ParseTree#asIfStatement
    pub fn as_if_statement(&self) -> &IfStatementTree {
        match &self.data {
            ParseTreeData::IfStatementTree(value) => value,
            _ => panic!("ClassCastException: IfStatementTree"),
        }
    }
    // port: ParseTree#asImportDeclaration
    pub fn as_import_declaration(&self) -> &ImportDeclarationTree {
        match &self.data {
            ParseTreeData::ImportDeclarationTree(value) => value,
            _ => panic!("ClassCastException: ImportDeclarationTree"),
        }
    }
    // port: ParseTree#asImportSpecifier
    pub fn as_import_specifier(&self) -> &ImportSpecifierTree {
        match &self.data {
            ParseTreeData::ImportSpecifierTree(value) => value,
            _ => panic!("ClassCastException: ImportSpecifierTree"),
        }
    }
    // port: ParseTree#asDynamicImportExpression
    pub fn as_dynamic_import_expression(&self) -> &DynamicImportTree {
        match &self.data {
            ParseTreeData::DynamicImportTree(value) => value,
            _ => panic!("ClassCastException: DynamicImportTree"),
        }
    }
    // port: ParseTree#asImportMetaExpression
    pub fn as_import_meta_expression(&self) -> &ImportMetaExpressionTree {
        match &self.data {
            ParseTreeData::ImportMetaExpressionTree(value) => value,
            _ => panic!("ClassCastException: ImportMetaExpressionTree"),
        }
    }
    // port: ParseTree#asLabelledStatement
    pub fn as_labelled_statement(&self) -> &LabelledStatementTree {
        match &self.data {
            ParseTreeData::LabelledStatementTree(value) => value,
            _ => panic!("ClassCastException: LabelledStatementTree"),
        }
    }
    // port: ParseTree#asLiteralExpression
    pub fn as_literal_expression(&self) -> &LiteralExpressionTree {
        match &self.data {
            ParseTreeData::LiteralExpressionTree(value) => value,
            _ => panic!("ClassCastException: LiteralExpressionTree"),
        }
    }
    // port: ParseTree#asMemberExpression
    pub fn as_member_expression(&self) -> &MemberExpressionTree {
        match &self.data {
            ParseTreeData::MemberExpressionTree(value) => value,
            _ => panic!("ClassCastException: MemberExpressionTree"),
        }
    }
    // port: ParseTree#asOptionalMemberExpression
    pub fn as_optional_member_expression(&self) -> &OptionalMemberExpressionTree {
        match &self.data {
            ParseTreeData::OptionalMemberExpressionTree(value) => value,
            _ => panic!("ClassCastException: OptionalMemberExpressionTree"),
        }
    }
    // port: ParseTree#asMemberLookupExpression
    pub fn as_member_lookup_expression(&self) -> &MemberLookupExpressionTree {
        match &self.data {
            ParseTreeData::MemberLookupExpressionTree(value) => value,
            _ => panic!("ClassCastException: MemberLookupExpressionTree"),
        }
    }
    // port: ParseTree#asOptionalMemberLookupExpression
    pub fn as_optional_member_lookup_expression(&self) -> &OptionalMemberLookupExpressionTree {
        match &self.data {
            ParseTreeData::OptionalMemberLookupExpressionTree(value) => value,
            _ => panic!("ClassCastException: OptionalMemberLookupExpressionTree"),
        }
    }
    // port: ParseTree#asMissingPrimaryExpression
    pub fn as_missing_primary_expression(&self) -> &MissingPrimaryExpressionTree {
        match &self.data {
            ParseTreeData::MissingPrimaryExpressionTree(value) => value,
            _ => panic!("ClassCastException: MissingPrimaryExpressionTree"),
        }
    }
    // port: ParseTree#asNewExpression
    pub fn as_new_expression(&self) -> &NewExpressionTree {
        match &self.data {
            ParseTreeData::NewExpressionTree(value) => value,
            _ => panic!("ClassCastException: NewExpressionTree"),
        }
    }
    // port: ParseTree#asNull
    pub fn as_null(&self) -> &NullTree {
        match &self.data {
            ParseTreeData::NullTree(value) => value,
            _ => panic!("ClassCastException: NullTree"),
        }
    }
    // port: ParseTree#asObjectLiteralExpression
    pub fn as_object_literal_expression(&self) -> &ObjectLiteralExpressionTree {
        match &self.data {
            ParseTreeData::ObjectLiteralExpressionTree(value) => value,
            _ => panic!("ClassCastException: ObjectLiteralExpressionTree"),
        }
    }
    // port: ParseTree#asObjectPattern
    pub fn as_object_pattern(&self) -> &ObjectPatternTree {
        match &self.data {
            ParseTreeData::ObjectPatternTree(value) => value,
            _ => panic!("ClassCastException: ObjectPatternTree"),
        }
    }
    // port: ParseTree#asParenExpression
    pub fn as_paren_expression(&self) -> &ParenExpressionTree {
        match &self.data {
            ParseTreeData::ParenExpressionTree(value) => value,
            _ => panic!("ClassCastException: ParenExpressionTree"),
        }
    }
    // port: ParseTree#asProgram
    pub fn as_program(&self) -> &ProgramTree {
        match &self.data {
            ParseTreeData::ProgramTree(value) => value,
            _ => panic!("ClassCastException: ProgramTree"),
        }
    }
    // port: ParseTree#asPropertyNameAssignment
    pub fn as_property_name_assignment(&self) -> &PropertyNameAssignmentTree {
        match &self.data {
            ParseTreeData::PropertyNameAssignmentTree(value) => value,
            _ => panic!("ClassCastException: PropertyNameAssignmentTree"),
        }
    }
    // port: ParseTree#asIterRest
    pub fn as_iter_rest(&self) -> &IterRestTree {
        match &self.data {
            ParseTreeData::IterRestTree(value) => value,
            _ => panic!("ClassCastException: IterRestTree"),
        }
    }
    // port: ParseTree#asObjectRest
    pub fn as_object_rest(&self) -> &ObjectRestTree {
        match &self.data {
            ParseTreeData::ObjectRestTree(value) => value,
            _ => panic!("ClassCastException: ObjectRestTree"),
        }
    }
    // port: ParseTree#asReturnStatement
    pub fn as_return_statement(&self) -> &ReturnStatementTree {
        match &self.data {
            ParseTreeData::ReturnStatementTree(value) => value,
            _ => panic!("ClassCastException: ReturnStatementTree"),
        }
    }
    // port: ParseTree#asSetAccessor
    pub fn as_set_accessor(&self) -> &SetAccessorTree {
        match &self.data {
            ParseTreeData::SetAccessorTree(value) => value,
            _ => panic!("ClassCastException: SetAccessorTree"),
        }
    }
    // port: ParseTree#asIterSpread
    pub fn as_iter_spread(&self) -> &IterSpreadTree {
        match &self.data {
            ParseTreeData::IterSpreadTree(value) => value,
            _ => panic!("ClassCastException: IterSpreadTree"),
        }
    }
    // port: ParseTree#asObjectSpread
    pub fn as_object_spread(&self) -> &ObjectSpreadTree {
        match &self.data {
            ParseTreeData::ObjectSpreadTree(value) => value,
            _ => panic!("ClassCastException: ObjectSpreadTree"),
        }
    }
    // port: ParseTree#asSuperExpression
    pub fn as_super_expression(&self) -> &SuperExpressionTree {
        match &self.data {
            ParseTreeData::SuperExpressionTree(value) => value,
            _ => panic!("ClassCastException: SuperExpressionTree"),
        }
    }
    // port: ParseTree#asSwitchStatement
    pub fn as_switch_statement(&self) -> &SwitchStatementTree {
        match &self.data {
            ParseTreeData::SwitchStatementTree(value) => value,
            _ => panic!("ClassCastException: SwitchStatementTree"),
        }
    }
    // port: ParseTree#asTemplateLiteralExpression
    pub fn as_template_literal_expression(&self) -> &TemplateLiteralExpressionTree {
        match &self.data {
            ParseTreeData::TemplateLiteralExpressionTree(value) => value,
            _ => panic!("ClassCastException: TemplateLiteralExpressionTree"),
        }
    }
    // port: ParseTree#asTemplateLiteralPortion
    pub fn as_template_literal_portion(&self) -> &TemplateLiteralPortionTree {
        match &self.data {
            ParseTreeData::TemplateLiteralPortionTree(value) => value,
            _ => panic!("ClassCastException: TemplateLiteralPortionTree"),
        }
    }
    // port: ParseTree#asTemplateSubstitution
    pub fn as_template_substitution(&self) -> &TemplateSubstitutionTree {
        match &self.data {
            ParseTreeData::TemplateSubstitutionTree(value) => value,
            _ => panic!("ClassCastException: TemplateSubstitutionTree"),
        }
    }
    // port: ParseTree#asThisExpression
    pub fn as_this_expression(&self) -> &ThisExpressionTree {
        match &self.data {
            ParseTreeData::ThisExpressionTree(value) => value,
            _ => panic!("ClassCastException: ThisExpressionTree"),
        }
    }
    // port: ParseTree#asThrowStatement
    pub fn as_throw_statement(&self) -> &ThrowStatementTree {
        match &self.data {
            ParseTreeData::ThrowStatementTree(value) => value,
            _ => panic!("ClassCastException: ThrowStatementTree"),
        }
    }
    // port: ParseTree#asTryStatement
    pub fn as_try_statement(&self) -> &TryStatementTree {
        match &self.data {
            ParseTreeData::TryStatementTree(value) => value,
            _ => panic!("ClassCastException: TryStatementTree"),
        }
    }
    // port: ParseTree#asUnaryExpression
    pub fn as_unary_expression(&self) -> &UnaryExpressionTree {
        match &self.data {
            ParseTreeData::UnaryExpressionTree(value) => value,
            _ => panic!("ClassCastException: UnaryExpressionTree"),
        }
    }
    // port: ParseTree#asVariableDeclarationList
    pub fn as_variable_declaration_list(&self) -> &VariableDeclarationListTree {
        match &self.data {
            ParseTreeData::VariableDeclarationListTree(value) => value,
            _ => panic!("ClassCastException: VariableDeclarationListTree"),
        }
    }
    // port: ParseTree#asVariableDeclaration
    pub fn as_variable_declaration(&self) -> &VariableDeclarationTree {
        match &self.data {
            ParseTreeData::VariableDeclarationTree(value) => value,
            _ => panic!("ClassCastException: VariableDeclarationTree"),
        }
    }
    // port: ParseTree#asVariableStatement
    pub fn as_variable_statement(&self) -> &VariableStatementTree {
        match &self.data {
            ParseTreeData::VariableStatementTree(value) => value,
            _ => panic!("ClassCastException: VariableStatementTree"),
        }
    }
    // port: ParseTree#asWhileStatement
    pub fn as_while_statement(&self) -> &WhileStatementTree {
        match &self.data {
            ParseTreeData::WhileStatementTree(value) => value,
            _ => panic!("ClassCastException: WhileStatementTree"),
        }
    }
    // port: ParseTree#asWithStatement
    pub fn as_with_statement(&self) -> &WithStatementTree {
        match &self.data {
            ParseTreeData::WithStatementTree(value) => value,
            _ => panic!("ClassCastException: WithStatementTree"),
        }
    }
    // port: ParseTree#asYieldStatement
    pub fn as_yield_statement(&self) -> &YieldExpressionTree {
        match &self.data {
            ParseTreeData::YieldExpressionTree(value) => value,
            _ => panic!("ClassCastException: YieldExpressionTree"),
        }
    }
    // port: ParseTree#asAwaitExpression
    pub fn as_await_expression(&self) -> &AwaitExpressionTree {
        match &self.data {
            ParseTreeData::AwaitExpressionTree(value) => value,
            _ => panic!("ClassCastException: AwaitExpressionTree"),
        }
    }
    // port: ParseTree#asNewTargetExpression
    pub fn as_new_target_expression(&self) -> &NewTargetExpressionTree {
        match &self.data {
            ParseTreeData::NewTargetExpressionTree(value) => value,
            _ => panic!("ClassCastException: NewTargetExpressionTree"),
        }
    }
    // port: ParseTree#asUpdateExpression
    pub fn as_update_expression(&self) -> &UpdateExpressionTree {
        match &self.data {
            ParseTreeData::UpdateExpressionTree(value) => value,
            _ => panic!("ClassCastException: UpdateExpressionTree"),
        }
    }
    // port: ParseTree#asForAwaitOfStatement
    pub fn as_for_await_of_statement(&self) -> &ForAwaitOfStatementTree {
        match &self.data {
            ParseTreeData::ForAwaitOfStatementTree(value) => value,
            _ => panic!("ClassCastException: ForAwaitOfStatementTree"),
        }
    }
    // port: ParseTree#asFieldDeclaration
    pub fn as_field_declaration(&self) -> &FieldDeclarationTree {
        match &self.data {
            ParseTreeData::FieldDeclarationTree(value) => value,
            _ => panic!("ClassCastException: FieldDeclarationTree"),
        }
    }
}

impl std::fmt::Display for ParseTree {
    // port: ParseTree#toString
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:?}@{:?}", self.type_(), self.location)
    }
}
