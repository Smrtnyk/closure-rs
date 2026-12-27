/*
 * Copyright 2010 The Closure Compiler Authors.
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
//   src/com/google/javascript/jscomp/PeepholeMinimizeConditions.java.

//! Port of `PeepholeMinimizeConditions.java`.
//!
//! A peephole optimization that minimizes conditional expressions according to De Morgan's laws.
//! Also rewrites conditional statements as expressions by replacing them with HOOKs and
//! short-circuit binary operators.
//!
//! Based on PeepholeSubstituteAlternateSyntax

use crate::{
    abstract_compiler::AbstractCompiler,
    abstract_peephole_optimization::{
        AbstractPeepholeOptimization, AbstractPeepholeOptimizationFields, PeepholeOp,
    },
    control_flow_analysis::ControlFlowAnalysis,
    minimized_condition::{MeasuredNode, MinimizationStyle, MinimizedCondition},
    node_util::NodeUtil,
};
use closure_rhino::{
    check_argument, check_not_null, check_state,
    ir::IR,
    jscomp_base::Tri,
    node::{Ast, NodeId},
    token::Token,
};
use std::sync::LazyLock;

/// Rust-only (performance divergence): `CLOSURE_RS_MIN_COND_FAST=off` disables the zero-allocation
/// stack cost check before `MinimizedCondition::from_condition_node`; `=verify` runs both and
/// asserts they agree on every fast-path skip.
#[derive(Clone, Copy, PartialEq, Eq)]
enum MinCondFastMode {
    Off,
    On,
    Verify,
}

static MIN_COND_FAST_MODE: LazyLock<MinCondFastMode> =
    LazyLock::new(
        || match std::env::var("CLOSURE_RS_MIN_COND_FAST").as_deref() {
            Ok("off") => MinCondFastMode::Off,
            Ok("verify") => MinCondFastMode::Verify,
            _ => MinCondFastMode::On,
        },
    );

/// The mode for this compilation. Java reports a change for some conditions that it puts back as
/// they were, so the ordinary path runs when the change times are printed.
#[inline]
fn min_cond_fast_mode(compiler: &AbstractCompiler) -> MinCondFastMode {
    let mode = *MIN_COND_FAST_MODE;
    if mode != MinCondFastMode::Off && compiler.get_change_tracker_ref().change_times_are_shown() {
        return MinCondFastMode::Off;
    }
    mode
}

/// Rust-only (performance divergence): O(1) lookup table mirroring `NodeUtil::precedence` so
/// `CostNode` and prescreening avoid cross-module jump-table calls on every condition node.
/// Entries with `-1` fall back to `NodeUtil::precedence` (preserving its exact panic behavior).
const PRECEDENCE_TABLE: [i8; 256] = {
    let mut table = [-1i8; 256];
    table[Token::COMMA as usize] = 0;
    table[Token::ASSIGN_BITOR as usize] = 1;
    table[Token::ASSIGN_BITXOR as usize] = 1;
    table[Token::ASSIGN_BITAND as usize] = 1;
    table[Token::ASSIGN_LSH as usize] = 1;
    table[Token::ASSIGN_RSH as usize] = 1;
    table[Token::ASSIGN_URSH as usize] = 1;
    table[Token::ASSIGN_ADD as usize] = 1;
    table[Token::ASSIGN_SUB as usize] = 1;
    table[Token::ASSIGN_MUL as usize] = 1;
    table[Token::ASSIGN_EXPONENT as usize] = 1;
    table[Token::ASSIGN_DIV as usize] = 1;
    table[Token::ASSIGN_MOD as usize] = 1;
    table[Token::ASSIGN_OR as usize] = 1;
    table[Token::ASSIGN_AND as usize] = 1;
    table[Token::ASSIGN_COALESCE as usize] = 1;
    table[Token::ASSIGN as usize] = 1;
    table[Token::YIELD as usize] = 2;
    table[Token::HOOK as usize] = 3;
    table[Token::OR as usize] = 4;
    table[Token::AND as usize] = 5;
    table[Token::COALESCE as usize] = 6;
    table[Token::BITOR as usize] = 7;
    table[Token::BITXOR as usize] = 8;
    table[Token::BITAND as usize] = 9;
    table[Token::EQ as usize] = 10;
    table[Token::NE as usize] = 10;
    table[Token::SHEQ as usize] = 10;
    table[Token::SHNE as usize] = 10;
    table[Token::LT as usize] = 11;
    table[Token::GT as usize] = 11;
    table[Token::LE as usize] = 11;
    table[Token::GE as usize] = 11;
    table[Token::INSTANCEOF as usize] = 11;
    table[Token::IN as usize] = 11;
    table[Token::LSH as usize] = 12;
    table[Token::RSH as usize] = 12;
    table[Token::URSH as usize] = 12;
    table[Token::SUB as usize] = 13;
    table[Token::ADD as usize] = 13;
    table[Token::MUL as usize] = 14;
    table[Token::MOD as usize] = 14;
    table[Token::DIV as usize] = 14;
    table[Token::EXPONENT as usize] = 15;
    table[Token::AWAIT as usize] = 16;
    table[Token::NEW as usize] = 16;
    table[Token::DELPROP as usize] = 16;
    table[Token::TYPEOF as usize] = 16;
    table[Token::VOID as usize] = 16;
    table[Token::NOT as usize] = 16;
    table[Token::BITNOT as usize] = 16;
    table[Token::POS as usize] = 16;
    table[Token::NEG as usize] = 16;
    table[Token::INC as usize] = 17;
    table[Token::DEC as usize] = 17;
    table[Token::CALL as usize] = 18;
    table[Token::GETELEM as usize] = 18;
    table[Token::GETPROP as usize] = 18;
    table[Token::OPTCHAIN_CALL as usize] = 18;
    table[Token::OPTCHAIN_GETELEM as usize] = 18;
    table[Token::OPTCHAIN_GETPROP as usize] = 18;
    table[Token::NEW_TARGET as usize] = 18;
    table[Token::IMPORT_META as usize] = 18;
    table[Token::ARRAYLIT as usize] = 18;
    table[Token::ARRAY_PATTERN as usize] = 18;
    table[Token::DEFAULT_VALUE as usize] = 18;
    table[Token::DESTRUCTURING_LHS as usize] = 18;
    table[Token::EMPTY as usize] = 18;
    table[Token::FALSE as usize] = 18;
    table[Token::FUNCTION as usize] = 18;
    table[Token::CLASS as usize] = 18;
    table[Token::INTERFACE as usize] = 18;
    table[Token::NAME as usize] = 18;
    table[Token::NULL as usize] = 18;
    table[Token::NUMBER as usize] = 18;
    table[Token::BIGINT as usize] = 18;
    table[Token::OBJECTLIT as usize] = 18;
    table[Token::OBJECT_PATTERN as usize] = 18;
    table[Token::REGEXP as usize] = 18;
    table[Token::ITER_REST as usize] = 18;
    table[Token::OBJECT_REST as usize] = 18;
    table[Token::ITER_SPREAD as usize] = 18;
    table[Token::OBJECT_SPREAD as usize] = 18;
    table[Token::STRINGLIT as usize] = 18;
    table[Token::STRING_KEY as usize] = 18;
    table[Token::MEMBER_VARIABLE_DEF as usize] = 18;
    table[Token::INDEX_SIGNATURE as usize] = 18;
    table[Token::CALL_SIGNATURE as usize] = 18;
    table[Token::THIS as usize] = 18;
    table[Token::SUPER as usize] = 18;
    table[Token::TRUE as usize] = 18;
    table[Token::TAGGED_TEMPLATELIT as usize] = 18;
    table[Token::TEMPLATELIT as usize] = 18;
    table[Token::DYNAMIC_IMPORT as usize] = 18;
    table[Token::UNION_TYPE as usize] = 18;
    table[Token::FUNCTION_TYPE as usize] = 19;
    table[Token::ARRAY_TYPE as usize] = 20;
    table[Token::PARAMETERIZED_TYPE as usize] = 20;
    table[Token::STRING_TYPE as usize] = 21;
    table[Token::NUMBER_TYPE as usize] = 21;
    table[Token::BOOLEAN_TYPE as usize] = 21;
    table[Token::ANY_TYPE as usize] = 21;
    table[Token::RECORD_TYPE as usize] = 21;
    table[Token::NULLABLE_TYPE as usize] = 21;
    table[Token::NAMED_TYPE as usize] = 21;
    table[Token::UNDEFINED_TYPE as usize] = 21;
    table[Token::VOID_TYPE as usize] = 21;
    table[Token::GENERIC_TYPE as usize] = 21;
    table[Token::CAST as usize] = 22;
    table
};

#[inline]
pub(crate) fn has_valid_precedence(token: Token) -> bool {
    PRECEDENCE_TABLE[token as usize] >= 0
}

#[inline]
pub(crate) fn fast_precedence(token: Token) -> i32 {
    let p = PRECEDENCE_TABLE[token as usize];
    if p >= 0 {
        i32::from(p)
    } else {
        NodeUtil::precedence(token)
    }
}

/// Rust-only (performance divergence): allocation-free mirror of `MinimizedCondition`'s
/// `MeasuredNode` cost computation, used to reject already-minimal conditions on the stack before
/// constructing heap-allocated `Rc<[MeasuredNode]>` trees.
#[derive(Clone, Copy)]
struct CostNode {
    token: Token,
    len: i32,
    changed: bool,
    /// Inner child token/length when `token == Token::NOT` (for `without_not`).
    unnot_token: Token,
    unnot_len: i32,
}

impl CostNode {
    #[inline]
    fn for_node(ast: &Ast, n: NodeId) -> Self {
        Self {
            token: n.get_token(ast),
            len: 0,
            changed: false,
            unnot_token: Token::EMPTY,
            unnot_len: 0,
        }
    }

    #[inline]
    fn add_not(self) -> Self {
        let extra = if fast_precedence(self.token) < fast_precedence(Token::NOT) {
            2
        } else {
            0
        };
        Self {
            token: Token::NOT,
            len: self.len.wrapping_add(1 + extra),
            changed: true,
            unnot_token: self.token,
            unnot_len: self.len,
        }
    }

    #[inline]
    fn negate(self) -> Option<Self> {
        let updated = match self.token {
            Token::EQ => Token::NE,
            Token::NE => Token::EQ,
            Token::SHEQ => Token::SHNE,
            Token::SHNE => Token::SHEQ,
            Token::NOT => {
                // If stripping `NOT` exposes another `NOT` (rare `!!x`), fall back to the full
                // `MinimizedCondition` tree builder rather than tracking arbitrary nesting.
                if self.unnot_token == Token::EMPTY || self.unnot_token == Token::NOT {
                    return None;
                }
                return Some(Self {
                    token: self.unnot_token,
                    len: self.unnot_len,
                    changed: true,
                    unnot_token: Token::EMPTY,
                    unnot_len: 0,
                });
            }
            _ => return Some(self.add_not()),
        };
        Some(Self {
            token: updated,
            len: self.len,
            changed: true,
            unnot_token: Token::EMPTY,
            unnot_len: 0,
        })
    }

    #[inline]
    fn add_node_1(parent_tok: Token, child: Self) -> Self {
        let mut cost = child.len;
        if parent_tok == Token::NOT {
            cost = cost.wrapping_add(1);
        }
        if fast_precedence(child.token) < fast_precedence(parent_tok) {
            cost = cost.wrapping_add(2);
        }
        Self {
            token: parent_tok,
            len: cost,
            changed: child.changed,
            unnot_token: child.token,
            unnot_len: child.len,
        }
    }

    #[inline]
    fn add_node_2(parent_tok: Token, left: Self, right: Self) -> Self {
        let p_prec = fast_precedence(parent_tok);
        let mut cost = left.len.wrapping_add(right.len);
        if fast_precedence(left.token) < p_prec {
            cost = cost.wrapping_add(2);
        }
        if fast_precedence(right.token) < p_prec {
            cost = cost.wrapping_add(2);
        }
        Self {
            token: parent_tok,
            len: cost,
            changed: left.changed || right.changed,
            unnot_token: Token::EMPTY,
            unnot_len: 0,
        }
    }

    #[inline]
    fn add_node_3(parent_tok: Token, a: Self, b: Self, c: Self) -> Self {
        let p_prec = fast_precedence(parent_tok);
        let mut cost = a.len.wrapping_add(b.len).wrapping_add(c.len);
        if fast_precedence(a.token) < p_prec {
            cost = cost.wrapping_add(2);
        }
        if fast_precedence(b.token) < p_prec {
            cost = cost.wrapping_add(2);
        }
        if fast_precedence(c.token) < p_prec {
            cost = cost.wrapping_add(2);
        }
        Self {
            token: parent_tok,
            len: cost,
            changed: a.changed || b.changed || c.changed,
            unnot_token: Token::EMPTY,
            unnot_len: 0,
        }
    }

    #[inline]
    fn pick_best(a: Self, b: Self) -> Self {
        if a.len == b.len {
            if b.changed { a } else { b }
        } else if a.len < b.len {
            a
        } else {
            b
        }
    }
}

/// Computes `(positive, negative)` costs matching `MinimizedCondition::compute_minimized_condition`
/// without heap allocation, or returns `None` when a nested double-`NOT` requires the full builder.
fn compute_condition_cost(ast: &Ast, n: NodeId) -> Option<(CostNode, CostNode)> {
    let token = n.get_token(ast);
    match token {
        Token::NOT => {
            let first = n.get_first_child(ast).unwrap();
            let (sub_pos, sub_neg) = compute_condition_cost(ast, first)?;
            let positive = CostNode::pick_best(CostNode::add_node_1(Token::NOT, sub_pos), sub_neg);
            let mut negative = CostNode::pick_best(sub_neg.negate()?, sub_pos);
            negative.changed = true;
            Some((positive, negative))
        }
        Token::AND | Token::OR => {
            let comp = if token == Token::AND {
                Token::OR
            } else {
                Token::AND
            };
            let first = n.get_first_child(ast).unwrap();
            let last = n.get_last_child(ast).unwrap();
            let (l_pos, l_neg) = compute_condition_cost(ast, first)?;
            let (r_pos, r_neg) = compute_condition_cost(ast, last)?;
            let positive = CostNode::pick_best(
                CostNode::add_node_2(token, l_pos, r_pos),
                CostNode::add_node_2(comp, l_neg, r_neg).negate()?,
            );
            let mut comp_neg = CostNode::add_node_2(comp, l_neg, r_neg);
            comp_neg.changed = true;
            let mut negative = CostNode::pick_best(
                CostNode::add_node_2(token, l_pos, r_pos).negate()?,
                comp_neg,
            );
            negative.changed = true;
            Some((positive, negative))
        }
        Token::HOOK => {
            let cond = n.get_first_child(ast).unwrap();
            let then_node = cond.get_next(ast).unwrap();
            let else_node = then_node.get_next(ast).unwrap();
            let (t_pos, t_neg) = compute_condition_cost(ast, then_node)?;
            let (e_pos, e_neg) = compute_condition_cost(ast, else_node)?;
            let c_leaf = CostNode::for_node(ast, cond);
            let positive = CostNode::add_node_3(Token::HOOK, c_leaf, t_pos, e_pos);
            let mut negative = CostNode::add_node_3(Token::HOOK, c_leaf, t_neg, e_neg);
            negative.changed = true;
            Some((positive, negative))
        }
        Token::COMMA => {
            let lhs = n.get_first_child(ast).unwrap();
            let rhs = lhs.get_next(ast).unwrap();
            let (r_pos, r_neg) = compute_condition_cost(ast, rhs)?;
            let l_leaf = CostNode::for_node(ast, lhs);
            let positive = CostNode::add_node_2(Token::COMMA, l_leaf, r_pos);
            let mut negative = CostNode::add_node_2(Token::COMMA, l_leaf, r_neg);
            negative.changed = true;
            Some((positive, negative))
        }
        _ => {
            let pos = CostNode::for_node(ast, n);
            let mut neg = pos.negate()?;
            neg.changed = true;
            Some((pos, neg))
        }
    }
}

/// Rust-only (performance divergence): pure `&Ast` check guaranteeing `MinimizedCondition` leaves
/// `n` unchanged (and, when `!allow_leading_not`, also non-`NOT` under `ALLOW_LEADING_NOT`).
/// Caller must ensure every leaf reached by `compute_condition_cost` has valid precedence.
#[inline]
pub(crate) fn is_clean_minimized_condition(ast: &Ast, n: NodeId, allow_leading_not: bool) -> bool {
    if !is_minimizable_condition_root(n.get_token(ast)) {
        return true;
    }
    compute_condition_cost(ast, n).is_some_and(|(pos, neg)| {
        !pos.changed && (allow_leading_not || (pos.token != Token::NOT && pos.len <= neg.len))
    })
}

#[inline]
fn is_minimizable_condition_root(token: Token) -> bool {
    matches!(
        token,
        Token::NOT | Token::AND | Token::OR | Token::HOOK | Token::COMMA
    )
}

/// Rust-only (performance divergence): returns `true` iff `n` is guaranteed to return
/// `Tri::UNKNOWN` from `get_side_effect_free_boolean_value` (either `get_boolean_value == UNKNOWN`
/// or `may_have_side_effects == true`).
#[inline]
fn expr_has_no_pure_boolean_value(ast: &Ast, n: NodeId) -> bool {
    match n.get_token(ast) {
        Token::CALL
        | Token::GETPROP
        | Token::GETELEM
        | Token::OPTCHAIN_CALL
        | Token::OPTCHAIN_GETPROP
        | Token::OPTCHAIN_GETELEM
        | Token::THIS
        | Token::ADD
        | Token::SUB
        | Token::MUL
        | Token::DIV
        | Token::MOD
        | Token::EXPONENT
        | Token::BITAND
        | Token::BITOR
        | Token::BITXOR
        | Token::LSH
        | Token::RSH
        | Token::URSH
        | Token::EQ
        | Token::NE
        | Token::SHEQ
        | Token::SHNE
        | Token::LT
        | Token::LE
        | Token::GT
        | Token::GE
        | Token::IN
        | Token::INSTANCEOF
        | Token::INC
        | Token::DEC
        | Token::DELPROP
        | Token::TYPEOF
        | Token::AWAIT
        | Token::YIELD
        | Token::DYNAMIC_IMPORT
        | Token::ASSIGN_ADD
        | Token::ASSIGN_SUB
        | Token::ASSIGN_MUL
        | Token::ASSIGN_DIV
        | Token::ASSIGN_MOD
        | Token::ASSIGN_EXPONENT
        | Token::ASSIGN_BITAND
        | Token::ASSIGN_BITOR
        | Token::ASSIGN_BITXOR
        | Token::ASSIGN_LSH
        | Token::ASSIGN_RSH
        | Token::ASSIGN_URSH => true,
        Token::NAME => {
            let s = n.get_string_ref(ast);
            match s.as_units().len() {
                3 => *s != "NaN",
                8 => *s != "Infinity",
                9 => *s != "undefined",
                _ => true,
            }
        }
        Token::ASSIGN => n.get_first_child(ast).is_some_and(|lhs| {
            lhs.is_name(ast)
                || (lhs.is_get_prop(ast)
                    && lhs
                        .get_first_child(ast)
                        .is_some_and(|recv| recv.is_this(ast)))
        }),
        _ => false,
    }
}

/// Java's `private static final int AND_PRECEDENCE = NodeUtil.precedence(Token.AND)`.
#[inline]
fn and_precedence() -> i32 {
    fast_precedence(Token::AND)
}

#[derive(Default)]
pub struct PeepholeMinimizeConditions {
    fields: AbstractPeepholeOptimizationFields,
    late: bool,
}

impl PeepholeMinimizeConditions {
    /// `late` When late is false, this mean we are currently running before most of the other
    /// optimizations. In this case we would avoid optimizations that would make the code harder
    /// to analyze (such as using string splitting, merging statements with commas, etc). When
    /// late is true, we would do anything to minimize for size.
    // port: PeepholeMinimizeConditions#PeepholeMinimizeConditions
    pub fn new(late: bool) -> Self {
        Self {
            fields: AbstractPeepholeOptimizationFields::new(),
            late,
        }
    }

    #[inline]
    pub(crate) fn is_late(&self) -> bool {
        self.late
    }

    // port: PeepholeMinimizeConditions#tryJoinForCondition
    fn try_join_for_condition(&self, compiler: &mut AbstractCompiler, n: NodeId) {
        if !self.late {
            return;
        }

        let block = n.get_last_child(compiler).unwrap();
        let maybe_if = block.get_first_child(compiler);
        if let Some(maybe_if) = maybe_if
            && maybe_if.is_if(compiler)
        {
            let then_block = maybe_if.get_second_child(compiler).unwrap();
            let maybe_break = then_block.get_first_child(compiler);
            if let Some(maybe_break) = maybe_break
                && maybe_break.is_break(compiler)
                && !maybe_break.has_children(compiler)
            {
                // Preserve the IF ELSE expression is there is one.
                if maybe_if.has_x_children(compiler, 3) {
                    let last = maybe_if.get_last_child(compiler).unwrap().detach(compiler);
                    maybe_if.replace_with(compiler, last);
                } else {
                    NodeUtil::redeclare_vars_inside_branch(compiler, then_block);
                    block.remove_first_child(compiler);
                }

                let if_condition = maybe_if.remove_first_child(compiler).unwrap();
                let fixed_if_condition =
                    IR::not(compiler, if_condition).srcref(compiler, if_condition);

                // OK, join the IF expression with the FOR expression
                let for_condition = NodeUtil::get_condition_expression(compiler, n).unwrap();
                if for_condition.is_empty(compiler) {
                    for_condition.replace_with(compiler, fixed_if_condition);
                    self.report_change_to_enclosing_scope(compiler, fixed_if_condition);
                } else {
                    let replacement = compiler.new_node(Token::AND);
                    for_condition.replace_with(compiler, replacement);
                    replacement.add_child_to_back(compiler, for_condition);
                    replacement.add_child_to_back(compiler, fixed_if_condition);
                    self.report_change_to_enclosing_scope(compiler, replacement);
                }
            }
        }
    }

    /// Use "return x?1:2;" in place of "if(x)return 1;return 2;"
    // port: PeepholeMinimizeConditions#tryReplaceIf
    fn try_replace_if(&self, compiler: &mut AbstractCompiler, n: NodeId) -> NodeId {
        let mut child = n.get_first_child(compiler);
        while let Some(c) = child {
            let next = c.get_next(compiler);
            if c.is_if(compiler) {
                let cond = c.get_first_child(compiler).unwrap();
                let then_branch = cond.get_next(compiler).unwrap();
                let else_branch = then_branch.get_next(compiler);

                if let Some(else_branch) = else_branch {
                    if Self::statement_must_exit_parent(compiler, then_branch) {
                        else_branch.detach(compiler);
                        else_branch.insert_after(compiler, c);
                        self.report_change_to_enclosing_scope(compiler, n);
                    }
                } else if let Some(next_node) = next {
                    let next_tok = next_node.get_token(compiler);
                    if next_tok == Token::IF && Self::is_return_block(compiler, then_branch) {
                        let next_cond = next_node.get_first_child(compiler).unwrap();
                        let next_then = next_cond.get_next(compiler).unwrap();
                        let next_else = next_then.get_next(compiler);
                        if self.are_nodes_equal_for_inlining(compiler, then_branch, next_then) {
                            // Transform
                            //   if (x) return 1; if (y) return 1;
                            // to
                            //   if (x||y) return 1;
                            c.detach(compiler);
                            c.detach_children(compiler);
                            let new_cond = compiler.new_node_with_child(Token::OR, cond);
                            next_cond.replace_with(compiler, new_cond);
                            new_cond.add_child_to_back(compiler, next_cond);
                            self.report_change_to_enclosing_scope(compiler, new_cond);
                        } else if let Some(next_else) = next_else
                            && self.are_nodes_equal_for_inlining(compiler, then_branch, next_else)
                        {
                            // Transform
                            //   if (x) return 1; if (y) foo() else return 1;
                            // to
                            //   if (!x&&y) foo() else return 1;
                            c.detach(compiler);
                            c.detach_children(compiler);
                            let not_cond = IR::not(compiler, cond).srcref(compiler, cond);
                            let new_cond = compiler.new_node_with_child(Token::AND, not_cond);
                            next_cond.replace_with(compiler, new_cond);
                            new_cond.add_child_to_back(compiler, next_cond);
                            self.report_change_to_enclosing_scope(compiler, new_cond);
                        }
                    } else if next_tok == Token::RETURN
                        && Self::is_return_expression(compiler, next_node)
                        && Self::is_return_block(compiler, then_branch)
                    {
                        let then_expr;
                        // if(x)return; return 1 -> return x?void 0:1
                        if Self::is_return_express_block(compiler, then_branch) {
                            then_expr = Self::get_block_return_expression(compiler, then_branch);
                            then_expr.detach(compiler);
                        } else {
                            then_expr = NodeUtil::new_undefined_node(compiler, Some(c));
                        }

                        let else_expr = next_node.get_first_child(compiler).unwrap();

                        cond.detach(compiler);
                        else_expr.detach(compiler);

                        let hook =
                            IR::hook(compiler, cond, then_expr, else_expr).srcref(compiler, c);
                        let return_node = IR::return_node_with_expression(compiler, hook);
                        c.replace_with(compiler, return_node);
                        next_node.detach(compiler);
                        self.report_change_to_enclosing_scope(compiler, n);
                        // everything else in the block is dead code.
                        break;
                    }
                }
            }
            child = next;
        }
        n
    }

    // port: PeepholeMinimizeConditions#statementMustExitParent
    fn statement_must_exit_parent(ast: &Ast, n: NodeId) -> bool {
        match n.get_token(ast) {
            Token::THROW | Token::RETURN => true,
            Token::BLOCK => {
                if n.has_children(ast) {
                    let child = n.get_last_child(ast).unwrap();
                    return Self::statement_must_exit_parent(ast, child);
                }
                false
            }
            // TODO(johnlenz): handle TRY/FINALLY
            _ => false,
        }
    }

    /// Replace duplicate exits in control structures. If the node following the exit node
    /// expression has the same effect as exit node, the node can be replaced or removed. For
    /// example: "while (a) {return f()} return f();" ==> "while (a) {break} return f();"
    /// "while (a) {throw 'ow'} throw 'ow';" ==> "while (a) {break} throw 'ow';"
    ///
    /// `n` An follow control exit expression (a THROW or RETURN node). Returns the replacement
    /// for n, or the original if no change was made.
    // port: PeepholeMinimizeConditions#tryReplaceExitWithBreak
    fn try_replace_exit_with_break(&self, compiler: &mut AbstractCompiler, n: NodeId) -> NodeId {
        let result = n.get_first_child(compiler);

        // Find the enclosing control structure, if any, that a "break" would exit
        // from.
        let mut break_target = n;
        while !ControlFlowAnalysis::is_break_target(
            compiler,
            break_target,
            None, /* no label */
        ) {
            if break_target.is_function(compiler) || break_target.is_script(compiler) {
                // No break target.
                return n;
            }
            break_target = break_target.get_parent(compiler).unwrap();
        }

        let mut follow = ControlFlowAnalysis::compute_follow_node(compiler, break_target);

        // Skip pass all the finally blocks because both the break and return will
        // also trigger all the finally blocks. However, the order of execution is
        // slightly changed. Consider:
        //
        // return a() -> finally { b() } -> return a()
        //
        // which would call a() first. However, changing the first return to a
        // break will result in calling b().

        let prefinally_follows = follow;
        follow = Self::skip_finally_nodes(compiler, follow);

        if follow.is_none() && (n.is_throw(compiler) || result.is_some()) {
            // Can't complete remove a throw here or a return with a result.
            return n;
        }
        if let Some(f) = follow
            && f.get_token(compiler) != n.get_token(compiler)
        {
            return n;
        }

        let inner_follow = ControlFlowAnalysis::compute_follow_node(compiler, n);
        if prefinally_follows != follow
            || inner_follow != Self::skip_finally_nodes(compiler, inner_follow)
        {
            // There were finally clauses
            if !self.is_pure(compiler, result) {
                // Can't defer the exit
                return n;
            }
        }

        if Self::exits_finally_block(compiler, break_target, follow) {
            // Breaking to breakTarget and falling through to follow would exit an enclosing
            // finally block normally instead of overriding any pending completion from try or
            // catch.
            return n;
        }

        // When follow is null, this mean the follow of a break target is the
        // end of a function. This means a break is same as return.
        if follow.is_none() || self.are_matching_exits(compiler, n, follow.unwrap()) {
            let replacement = IR::break_node(compiler);
            n.replace_with(compiler, replacement);
            self.report_change_to_enclosing_scope(compiler, replacement);
            return replacement;
        }

        n
    }

    /// Remove duplicate exits. If the node following the exit node expression has the same
    /// effect as exit node, the node can be removed. For example: "if (a) {return f()} return
    /// f();" ==> "if (a) {} return f();" "if (a) {throw 'ow'} throw 'ow';" ==> "if (a) {} throw
    /// 'ow';"
    ///
    /// `n` An follow control exit expression (a THROW or RETURN node). Returns the replacement
    /// for n, or the original if no change was made.
    // port: PeepholeMinimizeConditions#tryRemoveRedundantExit
    fn try_remove_redundant_exit(
        &self,
        compiler: &mut AbstractCompiler,
        n: NodeId,
    ) -> Option<NodeId> {
        let exit_expr = n.get_first_child(compiler);

        let mut follow = ControlFlowAnalysis::compute_follow_node(compiler, n);

        // Skip pass all the finally blocks because both the fall through and return
        // will also trigger all the finally blocks.
        let prefinally_follows = follow;
        follow = Self::skip_finally_nodes(compiler, follow);

        if follow.is_none() && (n.is_throw(compiler) || exit_expr.is_some()) {
            // Can't complete remove a throw here or a return with a result.
            return Some(n);
        }
        if let Some(f) = follow
            && f.get_token(compiler) != n.get_token(compiler)
        {
            return Some(n);
        }

        if prefinally_follows != follow {
            // There were finally clauses
            if !self.is_pure(compiler, exit_expr) {
                // Can't replace the return
                return Some(n);
            }
        }

        if Self::exits_finally_block(compiler, n, follow) {
            // Falling through to follow would exit an enclosing finally block normally instead of
            // overriding any pending completion from try or catch.
            return Some(n);
        }

        // When follow is null, this mean the follow of a break target is the
        // end of a function. This means a break is same as return.
        if follow.is_none() || self.are_matching_exits(compiler, n, follow.unwrap()) {
            self.report_change_to_enclosing_scope(compiler, n);
            n.detach(compiler);
            return None;
        }

        Some(n)
    }

    /// Returns whether normal control-flow transfer from `start_node` to `follow` exits an
    /// enclosing `finally` block.
    ///
    /// In ECMA-262 `TryStatement` evaluation, normal completion of a `finally` block resumes any
    /// pending abrupt completion (`return`, `throw`, `break`, or `continue`) from the `try` or
    /// `catch` block, whereas an abrupt exit from `finally` overrides that pending completion.
    // port: PeepholeMinimizeConditions#exitsFinallyBlock
    fn exits_finally_block(
        compiler: &AbstractCompiler,
        start_node: NodeId,
        follow: Option<NodeId>,
    ) -> bool {
        let mut cur = start_node;
        while !cur.is_function(compiler) && !cur.is_script(compiler) {
            let parent = cur.get_parent(compiler).unwrap();
            if NodeUtil::is_try_finally_node(compiler, parent, cur)
                && (follow.is_none()
                    || follow == Some(cur)
                    || !follow.unwrap().is_descendant_of(compiler, cur))
            {
                return true;
            }
            cur = parent;
        }
        false
    }

    /// Returns whether the expression does not produces and can not be affected by side-effects.
    // port: PeepholeMinimizeConditions#isPure
    pub fn is_pure(&self, compiler: &mut AbstractCompiler, n: Option<NodeId>) -> bool {
        match n {
            None => true,
            Some(n) => {
                !NodeUtil::can_be_side_effected(compiler, n)
                    && !self.may_have_side_effects(compiler, n)
            }
        }
    }

    /// Returns n or the node following any following finally nodes.
    // port: PeepholeMinimizeConditions#skipFinallyNodes
    pub fn skip_finally_nodes(
        compiler: &AbstractCompiler,
        mut n: Option<NodeId>,
    ) -> Option<NodeId> {
        while let Some(node) = n
            && NodeUtil::is_try_finally_node(compiler, node.get_parent(compiler).unwrap(), node)
        {
            n = ControlFlowAnalysis::compute_follow_node(compiler, node);
        }
        n
    }

    /// Check whether one exit can be replaced with another. Verify: 1) They are identical
    /// expressions 2) If an exception is possible that the statements, the original and the
    /// potential replacement are in the same exception handler.
    // port: PeepholeMinimizeConditions#areMatchingExits
    pub fn are_matching_exits(
        &self,
        compiler: &AbstractCompiler,
        node_this: NodeId,
        node_that: NodeId,
    ) -> bool {
        if !self.is_ast_normalized(compiler)
            && (node_this.is_throw(compiler) || node_this.is_return(compiler))
            && node_this.has_children(compiler)
        {
            // if the ast isn't normalized "return a" or "throw a" may not mean the same thing in
            // different blocks.
            return false;
        }
        node_this.is_equivalent_to(compiler, node_that)
            && (!Self::is_exception_possible(compiler, node_this)
                || Self::get_exception_handler(compiler, node_this)
                    == Self::get_exception_handler(compiler, node_that))
    }

    // port: PeepholeMinimizeConditions#isExceptionPossible
    pub fn is_exception_possible(ast: &Ast, n: NodeId) -> bool {
        // TODO(johnlenz): maybe use ControlFlowAnalysis.mayThrowException?
        check_state!(n.is_return(ast) || n.is_throw(ast), "%s", n.to_string(ast));
        n.is_throw(ast)
            || (n.has_children(ast)
                && !NodeUtil::is_literal_value(ast, n.get_last_child(ast).unwrap(), true))
    }

    // port: PeepholeMinimizeConditions#getExceptionHandler
    pub fn get_exception_handler(compiler: &AbstractCompiler, n: NodeId) -> Option<NodeId> {
        ControlFlowAnalysis::get_exception_handler(compiler, n)
    }

    /// Try to minimize NOT nodes such as !(x==y).
    ///
    /// Returns the replacement for n or the original if no change was made
    // port: PeepholeMinimizeConditions#tryMinimizeNot
    fn try_minimize_not(&self, compiler: &mut AbstractCompiler, n: NodeId) -> NodeId {
        check_argument!(n.is_not(compiler));
        let parent = n.get_parent(compiler).unwrap();

        let not_child = n.get_first_child(compiler).unwrap();
        // negative operator of the current one : == -> != for instance.
        let complement_operator = match not_child.get_token(compiler) {
            Token::EQ => Token::NE,
            Token::NE => Token::EQ,
            Token::SHEQ => Token::SHNE,
            Token::SHNE => Token::SHEQ,
            Token::NOT => {
                // !!(a < b) -> a < b (when the inner expression already produces a boolean)
                if NodeUtil::is_boolean_result(
                    compiler,
                    not_child.get_first_child(compiler).unwrap(),
                ) {
                    let expr = not_child.remove_first_child(compiler).unwrap();
                    n.replace_with(compiler, expr);
                    self.report_change_to_enclosing_scope(compiler, parent);
                    return expr;
                }
                return n;
            }
            // GT, GE, LT, LE are not handled in this because !(x<NaN) != x>=NaN.
            _ => {
                return n;
            }
        };
        let new_operator = n.remove_first_child(compiler).unwrap();
        new_operator.set_token(compiler, complement_operator);
        n.replace_with(compiler, new_operator);
        self.report_change_to_enclosing_scope(compiler, parent);
        new_operator
    }

    /// Try to remove leading NOTs from EXPR_RESULTS.
    ///
    /// Returns the replacement for n or the original if no replacement was necessary.
    // port: PeepholeMinimizeConditions#tryMinimizeExprResult
    fn try_minimize_expr_result(&self, compiler: &mut AbstractCompiler, n: NodeId) -> NodeId {
        let original_expr = n.get_first_child(compiler).unwrap();
        let mode = min_cond_fast_mode(compiler);
        if mode != MinCondFastMode::Off {
            let token = original_expr.get_token(compiler);
            let unchanged = if !is_minimizable_condition_root(token) {
                true
            } else if let Some((pos, neg)) = compute_condition_cost(compiler, original_expr) {
                !pos.changed && pos.token != Token::NOT && pos.len <= neg.len
            } else {
                false
            };
            if unchanged {
                if mode == MinCondFastMode::Verify {
                    let min_cond = MinimizedCondition::from_condition_node(compiler, original_expr);
                    let m_node =
                        min_cond.get_minimized(compiler, MinimizationStyle::ALLOW_LEADING_NOT);
                    assert!(
                        !m_node.is_not(compiler) && !m_node.will_change(original_expr),
                        "CLOSURE_RS_MIN_COND_FAST=verify: EXPR_RESULT mismatch on {}",
                        original_expr.to_string_tree(compiler)
                    );
                }
                return n;
            }
        }
        let min_cond = MinimizedCondition::from_condition_node(compiler, original_expr);
        let m_node = min_cond.get_minimized(compiler, MinimizationStyle::ALLOW_LEADING_NOT);
        if m_node.is_not(compiler) {
            // Remove the leading NOT in the EXPR_RESULT.
            let without_not = m_node.without_not(compiler);
            self.replace_node(compiler, original_expr, &without_not);
        } else {
            self.replace_node(compiler, original_expr, &m_node);
        }
        n
    }

    /// Try flipping HOOKs that have negated conditions.
    ///
    /// Returns the replacement for n or the original if no replacement was necessary.
    // port: PeepholeMinimizeConditions#tryMinimizeHook
    fn try_minimize_hook(&self, compiler: &mut AbstractCompiler, n: NodeId) -> NodeId {
        let original_cond = n.get_first_child(compiler).unwrap();
        let then_branch = original_cond.get_next(compiler).unwrap();
        let else_branch = then_branch.get_next(compiler).unwrap();

        // Fold boolean-literal HOOKs:
        //   x ? true : false -> x   (if x is already a boolean result)
        //   x ? true : false -> !!x (otherwise)
        //   x ? false : true -> !x
        // Note: identical branches (e.g. x ? true : true -> true or (x, true)) are handled
        // generally for any equal subtrees (x ? a : a) in PeepholeRemoveDeadCode.tryFoldHook.
        if NodeUtil::is_boolean_result(compiler, then_branch)
            && NodeUtil::is_boolean_result(compiler, else_branch)
        {
            let then_val = self.get_side_effect_free_boolean_value(compiler, then_branch);
            let else_val = self.get_side_effect_free_boolean_value(compiler, else_branch);
            let mut replacement: Option<NodeId> = None;
            if then_val == Tri::TRUE && else_val == Tri::FALSE {
                // x ? true : false -> x (if boolean) or !!x
                let cond = original_cond.detach(compiler);
                replacement = Some(if NodeUtil::is_boolean_result(compiler, cond) {
                    cond
                } else {
                    let inner = IR::not(compiler, cond).srcref(compiler, n);
                    IR::not(compiler, inner).srcref(compiler, n)
                });
            } else if then_val == Tri::FALSE && else_val == Tri::TRUE {
                // x ? false : true -> !x
                let cond = original_cond.detach(compiler);
                replacement = Some(IR::not(compiler, cond).srcref(compiler, n));
            }
            if let Some(replacement) = replacement {
                // Replace `x ? true : false` or `x ? false : true` with `replacement` (`x`, `!!x`,
                // or `!x`)
                n.replace_with(compiler, replacement);
                self.report_change_to_enclosing_scope(compiler, replacement);
                self.mark_functions_deleted(compiler, n);
                return if replacement.is_not(compiler) {
                    self.try_minimize_not(compiler, replacement)
                } else {
                    replacement
                };
            }
        }

        let mode = min_cond_fast_mode(compiler);
        if mode != MinCondFastMode::Off {
            let token = original_cond.get_token(compiler);
            let unchanged = if !is_minimizable_condition_root(token) {
                true
            } else if let Some((pos, neg)) = compute_condition_cost(compiler, original_cond) {
                !pos.changed && pos.token != Token::NOT && pos.len <= neg.len
            } else {
                false
            };
            if unchanged {
                if mode == MinCondFastMode::Verify {
                    let min_cond = MinimizedCondition::from_condition_node(compiler, original_cond);
                    let m_node =
                        min_cond.get_minimized(compiler, MinimizationStyle::ALLOW_LEADING_NOT);
                    assert!(
                        !m_node.is_not(compiler) && !m_node.will_change(original_cond),
                        "CLOSURE_RS_MIN_COND_FAST=verify: HOOK mismatch on {}",
                        original_cond.to_string_tree(compiler)
                    );
                }
                return n;
            }
        }

        let min_cond = MinimizedCondition::from_condition_node(compiler, original_cond);
        let m_node = min_cond.get_minimized(compiler, MinimizationStyle::ALLOW_LEADING_NOT);
        if m_node.is_not(compiler) {
            // Swap the HOOK
            let without_not = m_node.without_not(compiler);
            self.replace_node(compiler, original_cond, &without_not);
            then_branch.detach(compiler);
            n.add_child_to_back(compiler, then_branch);
            self.report_change_to_enclosing_scope(compiler, n);
        } else {
            self.replace_node(compiler, original_cond, &m_node);
        }
        n
    }

    /// Try turning IF nodes into smaller HOOKs
    ///
    /// Returns the replacement for n or the original if no replacement was necessary.
    // port: PeepholeMinimizeConditions#tryMinimizeIf
    fn try_minimize_if(&self, compiler: &mut AbstractCompiler, n: NodeId) -> NodeId {
        let parent = n.get_parent(compiler).unwrap();

        let original_cond = n.get_first_child(compiler).unwrap();

        // If the condition is a literal, we'll let other
        // optimizations try to remove useless code.
        if NodeUtil::is_literal_value(compiler, original_cond, true) {
            return n;
        }

        let then_branch = original_cond.get_next(compiler).unwrap();
        let else_branch = then_branch.get_next(compiler);

        let mode = min_cond_fast_mode(compiler);
        let cond_tok = original_cond.get_token(compiler);
        let minimizable_root = is_minimizable_condition_root(cond_tok);
        let mut computed_cost: Option<Option<(CostNode, CostNode)>> = None;
        let mut then_foldable_cache: Option<bool> = None;
        if mode != MinCondFastMode::Off {
            let simple_not_leaf = cond_tok == Token::NOT
                && original_cond
                    .get_first_child(compiler)
                    .is_some_and(|inner| {
                        let it = inner.get_token(compiler);
                        !is_minimizable_condition_root(it)
                            && !matches!(it, Token::EQ | Token::NE | Token::SHEQ | Token::SHNE)
                    });
            if else_branch.is_none() {
                let then_foldable = Self::is_foldable_express_block(compiler, then_branch);
                then_foldable_cache = Some(then_foldable);
                if !then_foldable {
                    let has_inner_if = NodeUtil::is_statement_block(compiler, then_branch)
                        && then_branch.has_one_child(compiler)
                        && then_branch
                            .get_first_child(compiler)
                            .is_some_and(|c| c.is_if(compiler) && c.has_two_children(compiler));
                    if !has_inner_if {
                        let cond_unchanged = if !minimizable_root || simple_not_leaf {
                            true
                        } else {
                            let cost = compute_condition_cost(compiler, original_cond);
                            computed_cost = Some(cost);
                            cost.is_some_and(|(pos, _)| !pos.changed)
                        };
                        if cond_unchanged {
                            if mode == MinCondFastMode::Verify {
                                let real = MinimizedCondition::from_condition_node(
                                    compiler,
                                    original_cond,
                                );
                                let u = real
                                    .get_minimized(compiler, MinimizationStyle::PREFER_UNNEGATED);
                                assert!(
                                    !u.will_change(original_cond),
                                    "CLOSURE_RS_MIN_COND_FAST=verify: IF no-fold mismatch on {}",
                                    original_cond.to_string_tree(compiler)
                                );
                            }
                            return n;
                        }
                    }
                } else if !minimizable_root || {
                    let cost = compute_condition_cost(compiler, original_cond);
                    computed_cost = Some(cost);
                    cost.is_some_and(|(pos, neg)| {
                        !pos.changed && pos.token != Token::NOT && pos.len <= neg.len
                    })
                } {
                    // Rust-only (performance divergence): fast-path `if (x) foo(); -> x && foo();`
                    // for already-minimal non-`NOT` conditions without constructing `MinimizedCondition`.
                    let expr = Self::get_block_expression(compiler, then_branch);
                    if !self.late && Self::is_property_assignment_in_expression(compiler, expr) {
                        return n;
                    }
                    if Self::is_lower_precedence(compiler, original_cond, and_precedence())
                        && Self::is_lower_precedence(
                            compiler,
                            expr.get_first_child(compiler).unwrap(),
                            and_precedence(),
                        )
                    {
                        return n;
                    }
                    original_cond.detach(compiler);
                    let expr_first = expr.remove_first_child(compiler).unwrap();
                    let and = IR::and(compiler, original_cond, expr_first).srcref(compiler, n);
                    let new_expr = NodeUtil::new_expr(compiler, and);
                    n.replace_with(compiler, new_expr);
                    self.report_change_to_enclosing_scope(compiler, parent);
                    return new_expr;
                } else if simple_not_leaf {
                    // Rust-only (performance divergence): fast-path `if (!x) foo(); -> x || foo();`
                    // for non-complementable leaves without heap-allocating `MinimizedCondition`.
                    let expr = Self::get_block_expression(compiler, then_branch);
                    if !self.late && Self::is_property_assignment_in_expression(compiler, expr) {
                        if mode == MinCondFastMode::Verify {
                            let real =
                                MinimizedCondition::from_condition_node(compiler, original_cond);
                            let u =
                                real.get_minimized(compiler, MinimizationStyle::PREFER_UNNEGATED);
                            assert!(!u.will_change(original_cond));
                        }
                        return n;
                    }
                    let inner = original_cond.remove_first_child(compiler).unwrap();
                    original_cond.replace_with(compiler, inner);
                    inner.detach(compiler);
                    let expr_first = expr.remove_first_child(compiler).unwrap();
                    let or = IR::or(compiler, inner, expr_first).srcref(compiler, n);
                    let new_expr = NodeUtil::new_expr(compiler, or);
                    n.replace_with(compiler, new_expr);
                    self.report_change_to_enclosing_scope(compiler, parent);
                    return new_expr;
                }
            } else if simple_not_leaf && let Some(eb) = else_branch {
                self.try_remove_repeated_statements(compiler, n);
                if !Self::consumes_dangling_else(compiler, eb) {
                    let inner = original_cond.remove_first_child(compiler).unwrap();
                    original_cond.replace_with(compiler, inner);
                    then_branch.detach(compiler);
                    n.add_child_to_back(compiler, then_branch);
                    self.report_change_to_enclosing_scope(compiler, n);
                    return n;
                }
            }
        }

        // Rust-only (performance divergence): any non-`NOT`/`AND`/`OR`/`HOOK`/`COMMA` leaf
        // condition (e.g. `x`, `a == b`, `a < b`, `foo()`) always minimizes to `original_cond`
        // unchanged under both `PREFER_UNNEGATED` and `ALLOW_LEADING_NOT`, avoiding heap
        // allocation in `MinimizedCondition::from_condition_node`.
        let use_unoptimized = mode != MinCondFastMode::Off
            && (!minimizable_root || {
                let cost = computed_cost
                    .unwrap_or_else(|| compute_condition_cost(compiler, original_cond));
                cost.is_some_and(|(pos, neg)| {
                    !pos.changed
                        && ((pos.token != Token::NOT && pos.len <= neg.len)
                            || (else_branch.is_none()
                                && !then_foldable_cache.unwrap_or_else(|| {
                                    Self::is_foldable_express_block(compiler, then_branch)
                                })))
                })
            });
        let min_cond = if use_unoptimized {
            if mode == MinCondFastMode::Verify {
                let real = MinimizedCondition::from_condition_node(compiler, original_cond);
                let u = real.get_minimized(compiler, MinimizationStyle::PREFER_UNNEGATED);
                assert!(
                    !u.will_change(original_cond),
                    "CLOSURE_RS_MIN_COND_FAST=verify: IF unnegated mismatch on {}",
                    original_cond.to_string_tree(compiler)
                );
                if else_branch.is_some()
                    || then_foldable_cache
                        .unwrap_or_else(|| Self::is_foldable_express_block(compiler, then_branch))
                {
                    let s = real.get_minimized(compiler, MinimizationStyle::ALLOW_LEADING_NOT);
                    assert!(
                        !s.is_not(compiler) && !s.will_change(original_cond),
                        "CLOSURE_RS_MIN_COND_FAST=verify: IF short mismatch on {}",
                        original_cond.to_string_tree(compiler)
                    );
                }
            }
            MinimizedCondition::unoptimized(compiler, original_cond)
        } else {
            MinimizedCondition::from_condition_node(compiler, original_cond)
        };

        // Compute two minimized representations. The first representation counts
        // a leading NOT node, and the second ignores a leading NOT node.
        // If we can fold the if statement into a HOOK or boolean operation,
        // then the NOT node does not matter, and we prefer the second condition.
        // If we cannot fold the if statement, then we prefer the first condition.
        let unnegated_cond = min_cond.get_minimized(compiler, MinimizationStyle::PREFER_UNNEGATED);
        let short_cond = min_cond.get_minimized(compiler, MinimizationStyle::ALLOW_LEADING_NOT);

        let Some(else_branch) = else_branch else {
            if then_foldable_cache
                .unwrap_or_else(|| Self::is_foldable_express_block(compiler, then_branch))
            {
                let expr = then_branch.get_first_child(compiler).unwrap();
                if !self.late && Self::is_property_assignment_in_expression(compiler, expr) {
                    // Keep opportunities for CollapseProperties such as
                    // a.longIdentifier || a.longIdentifier = ... -> var a = ...;
                    // until CollapseProperties has been run.
                    self.replace_node(compiler, original_cond, &unnegated_cond);
                    return n;
                }

                if short_cond.is_not(compiler) {
                    // if(!x)bar(); -> x||bar();
                    let without_not = short_cond.without_not(compiler);
                    let replacement_cond = self
                        .replace_node(compiler, original_cond, &without_not)
                        .detach(compiler);
                    let expr_first = expr.remove_first_child(compiler).unwrap();
                    let or = IR::or(compiler, replacement_cond, expr_first).srcref(compiler, n);
                    let new_expr = NodeUtil::new_expr(compiler, or);
                    n.replace_with(compiler, new_expr);
                    self.report_change_to_enclosing_scope(compiler, parent);

                    return new_expr;
                }
                // True, but removed for performance reasons.
                // Preconditions.checkState(shortCond.isEquivalentTo(unnegatedCond));

                // if(x)foo(); -> x&&foo();
                if short_cond.is_lower_precedence_than(compiler, and_precedence())
                    && Self::is_lower_precedence(
                        compiler,
                        expr.get_first_child(compiler).unwrap(),
                        and_precedence(),
                    )
                {
                    // One additional set of parentheses is worth the change even if
                    // there is no immediate code size win. However, two extra pair of
                    // {}, we would have to think twice. (unless we know for sure the
                    // we can further optimize its parent.
                    self.replace_node(compiler, original_cond, &short_cond);
                    return n;
                }

                let replacement_cond = self
                    .replace_node(compiler, original_cond, &short_cond)
                    .detach(compiler);
                let expr_first = expr.remove_first_child(compiler).unwrap();
                let and = IR::and(compiler, replacement_cond, expr_first).srcref(compiler, n);
                let new_expr = NodeUtil::new_expr(compiler, and);
                n.replace_with(compiler, new_expr);
                self.report_change_to_enclosing_scope(compiler, parent);

                return new_expr;
            } else {
                // Try to combine two IF-ELSE
                if NodeUtil::is_statement_block(compiler, then_branch)
                    && then_branch.has_one_child(compiler)
                {
                    let inner_if = then_branch.get_first_child(compiler).unwrap();

                    if inner_if.is_if(compiler) {
                        let inner_cond = inner_if.get_first_child(compiler).unwrap();
                        let inner_then_branch = inner_cond.get_next(compiler).unwrap();
                        let inner_else_branch = inner_then_branch.get_next(compiler);

                        if inner_else_branch.is_none()
                            && !(unnegated_cond
                                .is_lower_precedence_than(compiler, and_precedence())
                                && Self::is_lower_precedence(
                                    compiler,
                                    inner_cond,
                                    and_precedence(),
                                ))
                        {
                            let replacement_cond = self
                                .replace_node(compiler, original_cond, &unnegated_cond)
                                .detach(compiler);
                            n.detach_children(compiler);
                            let inner_cond = inner_cond.detach(compiler);
                            let and = IR::and(compiler, replacement_cond, inner_cond)
                                .srcref(compiler, original_cond);
                            n.add_child_to_back(compiler, and);
                            let inner_then_branch = inner_then_branch.detach(compiler);
                            n.add_child_to_back(compiler, inner_then_branch);
                            self.report_change_to_enclosing_scope(compiler, n);
                            // Not worth trying to fold the current IF-ELSE into && because
                            // the inner IF-ELSE wasn't able to be folded into && anyways.
                            return n;
                        }
                    }
                }
            }
            self.replace_node(compiler, original_cond, &unnegated_cond);
            return n;
        };

        // TODO(dcc) This modifies the siblings of n, which is undesirable for a
        // peephole optimization. This should probably get moved to another pass.
        self.try_remove_repeated_statements(compiler, n);

        // if(!x)foo();else bar(); -> if(x)bar();else foo();
        // An additional set of curly braces isn't worth it.
        if short_cond.is_not(compiler) && !Self::consumes_dangling_else(compiler, else_branch) {
            let without_not = short_cond.without_not(compiler);
            self.replace_node(compiler, original_cond, &without_not);
            then_branch.detach(compiler);
            n.add_child_to_back(compiler, then_branch);
            self.report_change_to_enclosing_scope(compiler, n);
            return n;
        }

        // if(x)return 1;else return 2; -> return x?1:2;
        if Self::is_return_express_block(compiler, then_branch)
            && Self::is_return_express_block(compiler, else_branch)
        {
            let then_expr = Self::get_block_return_expression(compiler, then_branch);
            let else_expr = Self::get_block_return_expression(compiler, else_branch);

            let replacement_cond = self
                .replace_node(compiler, original_cond, &short_cond)
                .detach(compiler);
            then_expr.detach(compiler);
            else_expr.detach(compiler);

            // note - we ignore any cases with "return;", technically this
            // can be converted to "return undefined;" or some variant, but
            // that does not help code size.
            let hook =
                IR::hook(compiler, replacement_cond, then_expr, else_expr).srcref(compiler, n);
            let return_node = IR::return_node_with_expression(compiler, hook);
            n.replace_with(compiler, return_node);
            self.report_change_to_enclosing_scope(compiler, return_node);
            return return_node;
        }

        let then_branch_is_expression_block =
            Self::is_foldable_express_block(compiler, then_branch);
        let else_branch_is_expression_block =
            Self::is_foldable_express_block(compiler, else_branch);

        if then_branch_is_expression_block && else_branch_is_expression_block {
            let then_op = then_branch
                .get_first_child(compiler)
                .unwrap()
                .get_first_child(compiler)
                .unwrap();
            let else_op = else_branch
                .get_first_child(compiler)
                .unwrap()
                .get_first_child(compiler)
                .unwrap();
            if then_op.get_token(compiler) == else_op.get_token(compiler) {
                // if(x)a=1;else a=2; -> a=x?1:2;
                if NodeUtil::is_assignment_op(compiler, then_op) {
                    let lhs = then_op.get_first_child(compiler).unwrap();
                    let else_lhs = else_op.get_first_child(compiler).unwrap();
                    if self.are_nodes_equal_for_inlining(compiler, lhs, else_lhs)
                        // if LHS has side effects, don't proceed [since the optimization
                        // evaluates LHS before cond]
                        // NOTE - there are some circumstances where we can
                        // proceed even if there are side effects...
                        && !self.may_effect_mutable_state(compiler, lhs)
                        && (!self.may_have_side_effects(compiler, original_cond)
                            || (then_op.is_assign(compiler)
                                && then_op.get_first_child(compiler).unwrap().is_name(compiler)))
                    {
                        let replacement_cond = self
                            .replace_node(compiler, original_cond, &short_cond)
                            .detach(compiler);
                        let assign_name = then_op.remove_first_child(compiler).unwrap();
                        let then_expr = then_op.remove_first_child(compiler).unwrap();
                        let else_expr = else_op.get_last_child(compiler).unwrap();
                        else_expr.detach(compiler);

                        let hook_node = IR::hook(compiler, replacement_cond, then_expr, else_expr)
                            .srcref(compiler, n);
                        let then_op_token = then_op.get_token(compiler);
                        let assign = compiler
                            .new_node_with_children2(then_op_token, assign_name, hook_node)
                            .srcref(compiler, then_op);
                        let expr = NodeUtil::new_expr(compiler, assign);
                        n.replace_with(compiler, expr);
                        self.report_change_to_enclosing_scope(compiler, parent);

                        return expr;
                    }
                }
            }
            // if(x)foo();else bar(); -> x?foo():bar()
            let replacement_cond = self
                .replace_node(compiler, original_cond, &short_cond)
                .detach(compiler);
            then_op.detach(compiler);
            else_op.detach(compiler);
            let hook = IR::hook(compiler, replacement_cond, then_op, else_op).srcref(compiler, n);
            let expr = IR::expr_result(compiler, hook);
            n.replace_with(compiler, expr);
            self.report_change_to_enclosing_scope(compiler, parent);
            return expr;
        }

        let then_branch_is_var = Self::is_var_block(compiler, then_branch);
        let else_branch_is_var = Self::is_var_block(compiler, else_branch);

        // if(x)var y=1;else y=2  ->  var y=x?1:2
        if then_branch_is_var
            && else_branch_is_expression_block
            && Self::get_block_expression(compiler, else_branch)
                .get_first_child(compiler)
                .unwrap()
                .is_assign(compiler)
        {
            let var = Self::get_block_var(compiler, then_branch);
            let else_assign = Self::get_block_expression(compiler, else_branch)
                .get_first_child(compiler)
                .unwrap();

            let name1 = var.get_first_child(compiler).unwrap();
            let maybe_name2 = else_assign.get_first_child(compiler).unwrap();

            if name1.has_children(compiler)
                && maybe_name2.is_name(compiler)
                && name1.get_string(compiler) == maybe_name2.get_string(compiler)
            {
                check_state!(name1.has_one_child(compiler));
                let then_expr = name1.remove_first_child(compiler).unwrap();
                let else_expr = else_assign
                    .get_last_child(compiler)
                    .unwrap()
                    .detach(compiler);
                let replacement_cond = self
                    .replace_node(compiler, original_cond, &short_cond)
                    .detach(compiler);
                let hook_node =
                    IR::hook(compiler, replacement_cond, then_expr, else_expr).srcref(compiler, n);
                var.detach(compiler);
                name1.add_child_to_back(compiler, hook_node);
                n.replace_with(compiler, var);
                self.report_change_to_enclosing_scope(compiler, parent);
                return var;
            }

            // if(x)y=1;else var y=2  ->  var y=x?1:2
        } else if else_branch_is_var
            && then_branch_is_expression_block
            && Self::get_block_expression(compiler, then_branch)
                .get_first_child(compiler)
                .unwrap()
                .is_assign(compiler)
        {
            let var = Self::get_block_var(compiler, else_branch);
            let then_assign = Self::get_block_expression(compiler, then_branch)
                .get_first_child(compiler)
                .unwrap();

            let maybe_name1 = then_assign.get_first_child(compiler).unwrap();
            let name2 = var.get_first_child(compiler).unwrap();

            if name2.has_children(compiler)
                && maybe_name1.is_name(compiler)
                && maybe_name1.get_string(compiler) == name2.get_string(compiler)
            {
                let then_expr = then_assign
                    .get_last_child(compiler)
                    .unwrap()
                    .detach(compiler);
                check_state!(name2.has_one_child(compiler));
                let else_expr = name2.remove_first_child(compiler).unwrap();
                let replacement_cond = self
                    .replace_node(compiler, original_cond, &short_cond)
                    .detach(compiler);
                let hook_node =
                    IR::hook(compiler, replacement_cond, then_expr, else_expr).srcref(compiler, n);
                var.detach(compiler);
                name2.add_child_to_back(compiler, hook_node);
                n.replace_with(compiler, var);
                self.report_change_to_enclosing_scope(compiler, parent);

                return var;
            }
        }

        self.replace_node(compiler, original_cond, &unnegated_cond);
        n
    }

    /// Try to remove duplicate statements from IF blocks. For example:
    ///
    /// ```text
    /// if (a) {
    ///   x = 1;
    ///   return true;
    /// } else {
    ///   x = 2;
    ///   return true;
    /// }
    /// ```
    ///
    /// becomes:
    ///
    /// ```text
    /// if (a) {
    ///   x = 1;
    /// } else {
    ///   x = 2;
    /// }
    /// return true;
    /// ```
    ///
    /// `n` The IF node to examine.
    // port: PeepholeMinimizeConditions#tryRemoveRepeatedStatements
    fn try_remove_repeated_statements(&self, compiler: &mut AbstractCompiler, n: NodeId) {
        // Only run this if variable names are guaranteed to be unique. Otherwise bad things can
        // happen: see PeepholeMinimizeConditionsTest#testDontRemoveDuplicateStatementsWithoutNormalization
        if !self.is_ast_normalized(compiler) {
            return;
        }
        check_state!(n.is_if(compiler), "%s", n.to_string(compiler));

        let parent = n.get_parent(compiler).unwrap();
        if !NodeUtil::is_statement_block(compiler, parent) {
            // If the immediate parent is something like a label, we
            // can't move the statement, so bail.
            return;
        }

        let cond = n.get_first_child(compiler).unwrap();
        let true_branch = cond.get_next(compiler);
        let false_branch = true_branch.and_then(|t| t.get_next(compiler));
        check_not_null!(true_branch);
        check_not_null!(false_branch);
        let true_branch = true_branch.unwrap();
        let false_branch = false_branch.unwrap();

        loop {
            let last_true = true_branch.get_last_child(compiler);
            let last_false = false_branch.get_last_child(compiler);
            let (Some(last_true), Some(last_false)) = (last_true, last_false) else {
                break;
            };
            if !self.are_nodes_equal_for_inlining(compiler, last_true, last_false) {
                break;
            }
            last_true.detach(compiler);
            last_false.detach(compiler);
            last_true.insert_after(compiler, n);
            self.report_change_to_enclosing_scope(compiler, parent);
        }
    }

    /// Returns whether the node is a block with a single statement that is an expression.
    // port: PeepholeMinimizeConditions#isFoldableExpressBlock
    #[allow(clippy::if_same_then_else)] // Java's two `return false` branches
    fn is_foldable_express_block(ast: &Ast, n: NodeId) -> bool {
        if n.is_block(ast) && n.has_one_child(ast) {
            let maybe_expr = n.get_first_child(ast).unwrap();
            if maybe_expr.is_expr_result(ast) {
                // IE has a bug where event handlers behave differently when
                // their return value is used vs. when their return value is in
                // an EXPR_RESULT. It's pretty freaking weird. See:
                // http://blickly.github.io/closure-compiler-issues/#291
                // We try to detect this case, and not fold EXPR_RESULTs
                // into other expressions.
                // e.g.:
                // if (e.onchange) {
                //    e.onchange({
                //        _extendedByPrototype: Prototype.emptyFunction,
                //        target: e
                //    });
                //  }
                let expr_child = maybe_expr.get_first_child(ast).unwrap();
                if expr_child.is_call(ast) || expr_child.is_opt_chain_call(ast) {
                    let called_fn = maybe_expr.get_first_first_child(ast).unwrap();

                    // We only have to worry about methods with an implicit 'this'
                    // param, or this doesn't happen.
                    if called_fn.is_get_elem(ast) || called_fn.is_opt_chain_get_elem(ast) {
                        return false;
                    } else if (called_fn.is_get_prop(ast) || called_fn.is_opt_chain_get_prop(ast))
                        && called_fn.get_string_ref(ast).starts_with("on")
                    {
                        return false;
                    }
                }

                return true;
            }
            return false;
        }

        false
    }

    /// Returns the expression node.
    // port: PeepholeMinimizeConditions#getBlockExpression
    fn get_block_expression(ast: &Ast, n: NodeId) -> NodeId {
        check_state!(Self::is_foldable_express_block(ast, n));
        n.get_first_child(ast).unwrap()
    }

    /// Returns whether the node is a block with a single statement that is an return with or
    /// without an expression.
    // port: PeepholeMinimizeConditions#isReturnBlock
    fn is_return_block(ast: &Ast, n: NodeId) -> bool {
        if n.is_block(ast) && n.has_one_child(ast) {
            let first = n.get_first_child(ast).unwrap();
            return first.is_return(ast);
        }

        false
    }

    /// Returns whether the node is a block with a single statement that is an return.
    // port: PeepholeMinimizeConditions#isReturnExpressBlock
    fn is_return_express_block(ast: &Ast, n: NodeId) -> bool {
        if n.is_block(ast) && n.has_one_child(ast) {
            let first = n.get_first_child(ast).unwrap();
            if first.is_return(ast) {
                return first.has_one_child(ast);
            }
        }

        false
    }

    /// Returns whether the node is a single return statement.
    // port: PeepholeMinimizeConditions#isReturnExpression
    fn is_return_expression(ast: &Ast, n: NodeId) -> bool {
        if n.is_return(ast) {
            return n.has_one_child(ast);
        }
        false
    }

    /// Returns the expression that is part of the return.
    // port: PeepholeMinimizeConditions#getBlockReturnExpression
    fn get_block_return_expression(ast: &Ast, n: NodeId) -> NodeId {
        check_state!(Self::is_return_express_block(ast, n));
        n.get_first_first_child(ast).unwrap()
    }

    /// Returns whether the node is a block with a single statement that is a VAR declaration of
    /// a single variable.
    // port: PeepholeMinimizeConditions#isVarBlock
    fn is_var_block(ast: &Ast, n: NodeId) -> bool {
        if n.is_block(ast) && n.has_one_child(ast) {
            let first = n.get_first_child(ast).unwrap();
            if first.is_var(ast) {
                return first.has_one_child(ast);
            }
        }

        false
    }

    /// Returns the var node.
    // port: PeepholeMinimizeConditions#getBlockVar
    fn get_block_var(ast: &Ast, n: NodeId) -> NodeId {
        check_state!(Self::is_var_block(ast, n));
        n.get_first_child(ast).unwrap()
    }

    /// Does a statement consume a 'dangling else'? A statement consumes a 'dangling else' if an
    /// 'else' token following the statement would be considered by the parser to be part of the
    /// statement.
    // port: PeepholeMinimizeConditions#consumesDanglingElse
    pub(crate) fn consumes_dangling_else(ast: &Ast, mut n: NodeId) -> bool {
        loop {
            match n.get_token(ast) {
                Token::IF => {
                    if n.get_child_count(ast) < 3 {
                        return true;
                    }
                    // This IF node has no else clause.
                    n = n.get_last_child(ast).unwrap();
                    continue;
                }
                Token::BLOCK => {
                    if !n.has_one_child(ast) {
                        return false;
                    }
                    // This BLOCK has no curly braces.
                    n = n.get_last_child(ast).unwrap();
                    continue;
                }
                Token::WITH | Token::WHILE | Token::FOR | Token::FOR_IN => {
                    n = n.get_last_child(ast).unwrap();
                    continue;
                }
                _ => {
                    return false;
                }
            }
        }
    }

    /// Whether the node type has lower precedence than "precedence"
    // port: PeepholeMinimizeConditions#isLowerPrecedence
    pub fn is_lower_precedence(ast: &Ast, n: NodeId, precedence: i32) -> bool {
        fast_precedence(n.get_token(ast)) < precedence
    }

    /// Does the expression contain a property assignment?
    // port: PeepholeMinimizeConditions#isPropertyAssignmentInExpression
    pub(crate) fn is_property_assignment_in_expression(ast: &Ast, n: NodeId) -> bool {
        // Rust-only (performance divergence): direct recursive scan matching
        // `NodeUtil::has(n, is_get_prop && parent.is_assign, MATCH_NOT_FUNCTION)` without closure
        // dispatch overhead.
        fn walk(ast: &Ast, node: NodeId, parent_is_assign: bool) -> bool {
            let tok = node.get_token(ast);
            if tok == Token::GETPROP && parent_is_assign {
                return true;
            }
            if tok == Token::FUNCTION {
                return false;
            }
            let is_assign = tok == Token::ASSIGN;
            let mut c = node.get_first_child(ast);
            while let Some(child) = c {
                if walk(ast, child, is_assign) {
                    return true;
                }
                c = child.get_next(ast);
            }
            false
        }
        walk(ast, n, n.get_parent(ast).is_some_and(|p| p.is_assign(ast)))
    }

    /// Try to minimize condition expression, as there are additional assumptions that can be
    /// made when it is known that the final result is a boolean.
    ///
    /// Returns the replacement for n, or the original if no change was made.
    // port: PeepholeMinimizeConditions#tryMinimizeCondition
    fn try_minimize_condition(&self, compiler: &mut AbstractCompiler, n: NodeId) -> NodeId {
        let n = self.perform_condition_substitutions(compiler, n);
        let mode = min_cond_fast_mode(compiler);
        if mode != MinCondFastMode::Off {
            let token = n.get_token(compiler);
            let unchanged = if !is_minimizable_condition_root(token) {
                true
            } else if let Some((pos, _neg)) = compute_condition_cost(compiler, n) {
                !pos.changed
            } else {
                false
            };
            if unchanged {
                if mode == MinCondFastMode::Verify {
                    let min_cond = MinimizedCondition::from_condition_node(compiler, n);
                    let minimized =
                        min_cond.get_minimized(compiler, MinimizationStyle::PREFER_UNNEGATED);
                    assert!(
                        !minimized.will_change(n),
                        "CLOSURE_RS_MIN_COND_FAST=verify: condition mismatch on {}",
                        n.to_string_tree(compiler)
                    );
                }
                return n;
            }
        }
        let min_cond = MinimizedCondition::from_condition_node(compiler, n);
        let minimized = min_cond.get_minimized(compiler, MinimizationStyle::PREFER_UNNEGATED);
        self.replace_node(compiler, n, &minimized)
    }

    // port: PeepholeMinimizeConditions#replaceNode
    fn replace_node(
        &self,
        compiler: &mut AbstractCompiler,
        original: NodeId,
        measured_node_replacement: &MeasuredNode,
    ) -> NodeId {
        if measured_node_replacement.will_change(original) {
            let replacement = measured_node_replacement.apply_to(compiler, original);
            self.report_change_to_enclosing_scope(compiler, replacement);
            return replacement;
        }
        original
    }

    /// Try to minimize the given condition by applying local substitutions.
    ///
    /// The following types of transformations are performed:
    /// ```text
    ///   x || true        --> true
    ///   x && true        --> x
    ///   x ? false : true --> !x
    ///   x ? true : y     --> x || y
    ///   x ? x : y        --> x || y
    /// ```
    ///
    /// Returns the replacement for n, or the original if no change was made
    // port: PeepholeMinimizeConditions#performConditionSubstitutions
    fn perform_condition_substitutions(
        &self,
        compiler: &mut AbstractCompiler,
        n: NodeId,
    ) -> NodeId {
        let parent = n.get_parent(compiler);

        match n.get_token(compiler) {
            Token::OR | Token::AND => {
                let mut left = n.get_first_child(compiler).unwrap();
                let mut right = n.get_last_child(compiler).unwrap();

                // Because the expression is in a boolean context minimize
                // the children, this can't be done in the general case.
                left = self.perform_condition_substitutions(compiler, left);
                right = self.perform_condition_substitutions(compiler, right);

                // Remove useless conditionals
                // Handle the following cases:
                //   x || false --> x
                //   x && true --> x
                // This works regardless of whether x has side effects.
                //
                // If x does not have side effects:
                //   x || true  --> true
                //   x && false  --> false
                //
                // If x may have side effects:
                //   x || true  --> x,true
                //   x && false  --> x,false
                //
                // In the last two cases, code size may increase slightly (adding
                // some parens because the comma operator has a low precedence) but
                // the new AST is easier for other passes to handle.
                let right_val = if expr_has_no_pure_boolean_value(compiler, right) {
                    Tri::UNKNOWN
                } else {
                    self.get_side_effect_free_boolean_value(compiler, right)
                };
                if right_val != Tri::UNKNOWN {
                    let r#type = n.get_token(compiler);

                    let rval = right_val.to_boolean(true);

                    // (x || FALSE) => x
                    // (x && TRUE) => x
                    let replacement: Option<NodeId> =
                        if (r#type == Token::OR && !rval) || (r#type == Token::AND && rval) {
                            Some(left)
                        } else if !self.may_have_side_effects(compiler, left) {
                            Some(right)
                        } else {
                            // expr_with_sideeffects || true  =>  expr_with_sideeffects, true
                            // expr_with_sideeffects && false  =>  expr_with_sideeffects, false
                            n.detach_children(compiler);
                            Some(IR::comma(compiler, left, right))
                        };

                    if let Some(replacement) = replacement {
                        n.detach_children(compiler);
                        n.replace_with(compiler, replacement);
                        self.report_change_to_enclosing_scope(compiler, parent.unwrap());
                        return replacement;
                    }
                }
                n
            }
            Token::HOOK => {
                let condition = n.get_first_child(compiler).unwrap();
                let mut true_node = n.get_second_child(compiler).unwrap();
                let mut false_node = n.get_last_child(compiler).unwrap();

                // Because the expression is in a boolean context minimize
                // the result children, this can't be done in the general case.
                // The condition is handled in the general case in #optimizeSubtree
                true_node = self.perform_condition_substitutions(compiler, true_node);
                false_node = self.perform_condition_substitutions(compiler, false_node);

                // Handle five cases:
                //   x ? true : false --> x
                //   x ? false : true --> !x
                //   x ? true : y     --> x || y
                //   x ? y : false    --> x && y

                //   Only when x is NAME, hence x does not have side effects
                //   x ? x : y        --> x || y
                let mut replacement: Option<NodeId> = None;
                let true_node_val = if expr_has_no_pure_boolean_value(compiler, true_node) {
                    Tri::UNKNOWN
                } else {
                    self.get_side_effect_free_boolean_value(compiler, true_node)
                };
                let false_node_val = if expr_has_no_pure_boolean_value(compiler, false_node) {
                    Tri::UNKNOWN
                } else {
                    self.get_side_effect_free_boolean_value(compiler, false_node)
                };
                if true_node_val == Tri::TRUE && false_node_val == Tri::FALSE {
                    // Remove useless conditionals, keep the condition
                    condition.detach(compiler);
                    replacement = Some(condition);
                } else if true_node_val == Tri::FALSE && false_node_val == Tri::TRUE {
                    // Remove useless conditionals, keep the condition
                    condition.detach(compiler);
                    replacement = Some(IR::not(compiler, condition));
                } else if true_node_val == Tri::TRUE {
                    // Remove useless true case.
                    n.detach_children(compiler);
                    replacement = Some(IR::or(compiler, condition, false_node));
                } else if false_node_val == Tri::FALSE {
                    // Remove useless false case
                    n.detach_children(compiler);
                    replacement = Some(IR::and(compiler, condition, true_node));
                } else if !self.may_have_side_effects(compiler, condition)
                    && !self.may_have_side_effects(compiler, true_node)
                    && condition.is_equivalent_to(compiler, true_node)
                {
                    // Remove redundant condition
                    n.detach_children(compiler);
                    replacement = Some(IR::or(compiler, true_node, false_node));
                }

                let mut n = n;
                if let Some(replacement) = replacement {
                    n.replace_with(compiler, replacement);
                    self.report_change_to_enclosing_scope(compiler, replacement);
                    n = replacement;
                }

                n
            }
            _ => {
                // Rust-only (performance divergence): skip boolean/side-effect queries for tokens
                // that never yield a pure boolean value (e.g. `a = 1`, `foo()`, `this.x`).
                if expr_has_no_pure_boolean_value(compiler, n) {
                    return n;
                }
                // while(true) --> while(1)
                let n_val = self.get_side_effect_free_boolean_value(compiler, n);
                if n_val != Tri::UNKNOWN {
                    let result = n_val.to_boolean(true);
                    let equivalent_result = if result { 1 } else { 0 };
                    return self.maybe_replace_child_with_number(compiler, n, equivalent_result);
                }
                // We can't do anything else currently.
                n
            }
        }
    }

    /// Replaces a node with a number node if the new number node is not equivalent to the current
    /// node.
    ///
    /// Returns the replacement for n if it was replaced, otherwise returns n.
    // port: PeepholeMinimizeConditions#maybeReplaceChildWithNumber
    fn maybe_replace_child_with_number(
        &self,
        compiler: &mut AbstractCompiler,
        n: NodeId,
        num: i32,
    ) -> NodeId {
        let new_node = IR::number(compiler, f64::from(num));
        if !new_node.is_equivalent_to(compiler, n) {
            n.replace_with(compiler, new_node);
            self.report_change_to_enclosing_scope(compiler, new_node);
            self.mark_functions_deleted(compiler, n);

            return new_node;
        }

        n
    }
    #[inline]
    pub(crate) fn optimize_subtree_with_token(
        &mut self,
        compiler: &mut AbstractCompiler,
        node: NodeId,
        token: Token,
    ) -> Option<NodeId> {
        match token {
            Token::THROW | Token::RETURN => {
                if !self.is_ast_normalized(compiler)
                    && (token == Token::THROW || node.has_children(compiler))
                {
                    return Some(node);
                }
                if let Some(parent) = node.get_parent(compiler)
                    && parent.is_block(compiler)
                    && parent
                        .get_parent(compiler)
                        .is_some_and(|gp| gp.is_function(compiler))
                {
                    if node.get_next(compiler).is_none()
                        && (token == Token::THROW || node.has_children(compiler))
                    {
                        return Some(node);
                    }
                    return self.try_remove_redundant_exit(compiler, node);
                }
                let result = self.try_remove_redundant_exit(compiler, node);
                if result != Some(node) {
                    return result;
                }
                Some(self.try_replace_exit_with_break(compiler, node))
            }
            Token::NOT => {
                let first = node.get_first_child(compiler).unwrap();
                self.try_minimize_condition(compiler, first);
                Some(self.try_minimize_not(compiler, node))
            }
            Token::IF => {
                let first = node.get_first_child(compiler).unwrap();
                if !expr_has_no_pure_boolean_value(compiler, first) {
                    self.perform_condition_substitutions(compiler, first);
                }
                Some(self.try_minimize_if(compiler, node))
            }
            Token::EXPR_RESULT => {
                let first = node.get_first_child(compiler).unwrap();
                if !expr_has_no_pure_boolean_value(compiler, first) {
                    self.perform_condition_substitutions(compiler, first);
                }
                Some(self.try_minimize_expr_result(compiler, node))
            }
            Token::HOOK => {
                let first = node.get_first_child(compiler).unwrap();
                if !expr_has_no_pure_boolean_value(compiler, first) {
                    self.perform_condition_substitutions(compiler, first);
                }
                Some(self.try_minimize_hook(compiler, node))
            }
            Token::WHILE | Token::DO => {
                let cond = NodeUtil::get_condition_expression(compiler, node).unwrap();
                self.try_minimize_condition(compiler, cond);
                Some(node)
            }
            Token::FOR => {
                self.try_join_for_condition(compiler, node);
                let cond = NodeUtil::get_condition_expression(compiler, node).unwrap();
                self.try_minimize_condition(compiler, cond);
                Some(node)
            }
            Token::BLOCK => Some(self.try_replace_if(compiler, node)),
            _ => Some(node),
        }
    }
}

impl AbstractPeepholeOptimization for PeepholeMinimizeConditions {
    fn take_peephole_op(&mut self) -> Option<PeepholeOp> {
        Some(PeepholeOp::MinimizeConditions(std::mem::take(self)))
    }
    fn fields(&self) -> &AbstractPeepholeOptimizationFields {
        &self.fields
    }

    fn fields_mut(&mut self) -> &mut AbstractPeepholeOptimizationFields {
        &mut self.fields
    }

    fn may_add_features(&self) -> bool {
        false
    }

    fn get_class_name(&self) -> &'static str {
        "com.google.javascript.jscomp.PeepholeMinimizeConditions"
    }

    // Rust-only (performance divergence): audited for `PeepholeFixpoint`. RETURN and THROW
    // compare with the node that follows them in control flow and look for enclosing break
    // targets, finally blocks and exception handlers: listed. IF reads whether its parent is a
    // statement block (`try_remove_repeated_statements`); every other token reads its subtree and
    // its parent only to report a change.
    fn fixpoint_context_tokens(&self) -> Option<&'static [Token]> {
        Some(&[Token::RETURN, Token::THROW])
    }

    crate::abstract_peephole_optimization::token_rules! {
        // port: PeepholeMinimizeConditions#optimizeSubtree
        /// Tries to apply our various peephole minimizations on the passed in node.
        fn optimize_subtree(&mut self, compiler, node) {
            Token::THROW | Token::RETURN => {
                // Rust-only (performance divergence): when the AST is not normalized,
                // `are_matching_exits` always returns `false` for `throw` and value-bearing
                // `return`, and `follow == None` also bails early on them, so both
                // `try_remove_redundant_exit` and `try_replace_exit_with_break` are no-ops.
                if !self.is_ast_normalized(compiler)
                    && (node.is_throw(compiler) || node.has_children(compiler))
                {
                    return Some(node);
                }
                // Rust-only (performance divergence): a `return expr;` or `throw expr;` at the end
                // of a function body has `follow == None` and no enclosing break target, so both
                // `try_remove_redundant_exit` and `try_replace_exit_with_break` are no-ops.
                if let Some(parent) = node.get_parent(compiler)
                    && parent.is_block(compiler)
                    && parent
                        .get_parent(compiler)
                        .is_some_and(|gp| gp.is_function(compiler))
                {
                    if node.get_next(compiler).is_none()
                        && (node.is_throw(compiler) || node.has_children(compiler))
                    {
                        return Some(node);
                    }
                    return self.try_remove_redundant_exit(compiler, node);
                }
                let result = self.try_remove_redundant_exit(compiler, node);
                if result != Some(node) {
                    return result;
                }
                Some(self.try_replace_exit_with_break(compiler, node))
                // TODO(johnlenz): Maybe remove redundant BREAK and CONTINUE. Overlaps
                // with MinimizeExitPoints.
            },
            Token::NOT => {
                let first = node.get_first_child(compiler).unwrap();
                self.try_minimize_condition(compiler, first);
                Some(self.try_minimize_not(compiler, node))
            },
            Token::IF => {
                let first = node.get_first_child(compiler).unwrap();
                self.perform_condition_substitutions(compiler, first);
                Some(self.try_minimize_if(compiler, node))
            },
            Token::EXPR_RESULT => {
                let first = node.get_first_child(compiler).unwrap();
                self.perform_condition_substitutions(compiler, first);
                Some(self.try_minimize_expr_result(compiler, node))
            },
            Token::HOOK => {
                let first = node.get_first_child(compiler).unwrap();
                self.perform_condition_substitutions(compiler, first);
                Some(self.try_minimize_hook(compiler, node))
            },
            Token::WHILE | Token::DO => {
                let cond = NodeUtil::get_condition_expression(compiler, node).unwrap();
                self.try_minimize_condition(compiler, cond);
                Some(node)
            },
            Token::FOR => {
                self.try_join_for_condition(compiler, node);
                let cond = NodeUtil::get_condition_expression(compiler, node).unwrap();
                self.try_minimize_condition(compiler, cond);
                Some(node)
            },
            Token::BLOCK => Some(self.try_replace_if(compiler, node)),
        }
    }
}
