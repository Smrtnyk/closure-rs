/*
 * Copyright 2026 The closure-rs Authors.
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

//! Rust-only, not in Java (crates/DESIGN.md, "Performance divergences"): the live variables of a
//! function without its control flow graph.
//!
//! Java builds the graph of every function DeadAssignmentsElimination and CoalesceVariableNames
//! look at and iterates over it until nothing changes. In a function made of expression
//! statements, declarations, `if` and loops, unlabeled jumps, `return` and `throw`, the edges of
//! the graph follow from the nesting of the statements: one walk lists what each graph node reads
//! and writes, and a pass over that list from its end, twice over the body of a loop, finds what
//! is live after each node. `throw` and calls have no edge but in a `try`, which is one of the
//! statements this module gives up on. So a `throw` that no edge leads to is no node of the graph,
//! while every other statement is one, reached or not. A `BLOCK`, an `EMPTY`, a `debugger`, a `break` and a
//! `continue` are graph nodes too; they read and write nothing, and what is live before and after
//! them is also live before the node that follows them.

use crate::node_util::NodeUtil;
use closure_rhino::{
    js_string::JsString,
    node::{Ast, NodeId},
    token::Token,
};

/// A bit for each name.
pub(crate) type NameSet = u128;

/// What an analysis takes from the graph nodes of a function.
pub(crate) trait NodeReader {
    type Node: Copy;
    /// Whether the function may have other functions in it.
    const NESTED_FUNCTIONS: bool;

    /// What the graph node of `root` reads and writes; None to give up on the function.
    /// `in_loop_head`: whether it is the first child of a `for`.
    fn read(&mut self, ast: &Ast, root: NodeId, in_loop_head: bool) -> Option<Self::Node>;

    /// What is live before a node, given what is live after it.
    fn live_before(node: Self::Node, after: NameSet) -> NameSet;

    /// Called once for each node with what is live before and after it.
    fn visit(&mut self, ast: &Ast, node: Self::Node, before: NameSet, after: NameSet);
}

/// Has `reader` visit the graph nodes of `function`. None when the reader gives up or the edges
/// may not be those this module knows; the reader has then visited no node.
pub(crate) fn visit_live_variables<R: NodeReader>(
    ast: &Ast,
    function: NodeId,
    reader: &mut R,
) -> Option<()> {
    let body = function.get_last_child(ast)?;
    if !body.is_block(ast) {
        return None;
    }
    let entry = reader.read(ast, function, false)?;
    let mut flow = Flow {
        ast,
        reader,
        steps: Vec::with_capacity(32),
        loops: 0,
        breaks: false,
    };
    flow.statement(body)?;
    let live = flow.live_before(0, flow.steps.len(), 0, Jumps::default(), true);
    flow.before_node(entry, live, true);
    Some(())
}

/// The steps of a function in the order of its statements. The parts of a control structure come
/// before the step for the structure.
#[derive(Clone, Copy)]
enum Step<N> {
    Node(N),
    /// `return` and `throw`.
    Exit(N),
    Break,
    Continue,
    If {
        condition: N,
        then_steps: u32,
        else_steps: u32,
    },
    Loop {
        /// The condition, or what is assigned in each round of a `for`-`in` or `for`-`of`.
        head: N,
        /// Whether there is an edge from the head to what follows the loop.
        ends: bool,
        /// Whether the first round starts with the body, in a `do`.
        body_first: bool,
        body_steps: u32,
        increment_steps: u32,
    },
}

/// What is live at the targets of `break` and `continue`.
#[derive(Clone, Copy, Default)]
struct Jumps {
    after_loop: NameSet,
    next_round: NameSet,
}

struct Flow<'a, R: NodeReader> {
    ast: &'a Ast,
    reader: &'a mut R,
    steps: Vec<Step<R::Node>>,
    /// How many loops the walk is in.
    loops: u32,
    /// Whether the walk found a `break` of the innermost loop.
    breaks: bool,
}

impl<R: NodeReader> Flow<'_, R> {
    /// Lists the steps of a statement. Returns whether an edge leads from it, or from a statement
    /// in it, to the one that follows it; None, here and below, to give up.
    fn statement(&mut self, n: NodeId) -> Option<bool> {
        let ast = self.ast;
        let token = n.get_token(ast);
        let continues = match token {
            Token::BLOCK => {
                if n.is_synthetic_block(ast) {
                    return None;
                }
                // The block has an edge to its first statement.
                let mut continues = true;
                for child in n.children(ast) {
                    if child.is_function(ast) {
                        // Not a node of this function's graph.
                        R::NESTED_FUNCTIONS.then_some(())?;
                    } else if continues || !child.is_throw(ast) {
                        continues = self.statement(child)?;
                    }
                }
                continues
            }
            Token::EMPTY | Token::DEBUGGER => true,
            Token::EXPR_RESULT | Token::VAR | Token::LET | Token::CONST | Token::CLASS => {
                self.node(n, false)?;
                true
            }
            Token::RETURN | Token::THROW => {
                let node = self.reader.read(ast, n, false)?;
                self.steps.push(Step::Exit(node));
                false
            }
            Token::BREAK | Token::CONTINUE => {
                if n.has_children(ast) || self.loops == 0 {
                    return None;
                }
                self.steps.push(if token == Token::BREAK {
                    self.breaks = true;
                    Step::Break
                } else {
                    Step::Continue
                });
                false
            }
            Token::IF => {
                let condition = self.reader.read(ast, n, false)?;
                let then_branch = n.get_second_child(ast)?;
                let start = self.steps.len();
                let then_continues = self.statement(then_branch)?;
                let then_end = self.steps.len();
                let else_continues = match then_branch.get_next(ast) {
                    Some(else_branch) => self.statement(else_branch)?,
                    None => true,
                };
                self.steps.push(Step::If {
                    condition,
                    then_steps: (then_end - start) as u32,
                    else_steps: (self.steps.len() - then_end) as u32,
                });
                then_continues || else_continues
            }
            Token::WHILE => {
                let condition = n.get_first_child(ast)?;
                let ends = !condition.is_true(ast);
                self.loop_steps(n, condition.get_next(ast)?, None, ends, false)?
            }
            Token::DO => {
                let body = n.get_first_child(ast)?;
                let ends = !body.get_next(ast)?.is_true(ast);
                self.loop_steps(n, body, None, ends, true)?
            }
            Token::FOR => {
                let initializer = n.get_first_child(ast)?;
                let condition = initializer.get_next(ast)?;
                let increment = condition.get_next(ast)?;
                let ends = !condition.is_empty(ast) && !condition.is_true(ast);
                self.node(initializer, true)?;
                let body = increment.get_next(ast)?;
                self.loop_steps(n, body, Some(increment), ends, false)?
            }
            Token::FOR_IN | Token::FOR_OF | Token::FOR_AWAIT_OF => {
                let iterated = n.get_second_child(ast)?;
                self.node(iterated, false)?;
                self.loop_steps(n, iterated.get_next(ast)?, None, true, false)?
            }
            _ => return None,
        };
        Some(continues)
    }

    /// Lists a node of its own. As such a function has no place in the order of the graph's nodes,
    /// which Java stops at.
    fn node(&mut self, n: NodeId, in_loop_head: bool) -> Option<()> {
        if n.is_function(self.ast) {
            return None;
        }
        if !n.is_empty(self.ast) {
            let node = self.reader.read(self.ast, n, in_loop_head)?;
            self.steps.push(Step::Node(node));
        }
        Some(())
    }

    /// Lists the steps of the loop `n`, and returns what `statement` does.
    fn loop_steps(
        &mut self,
        n: NodeId,
        body: NodeId,
        increment: Option<NodeId>,
        ends: bool,
        body_first: bool,
    ) -> Option<bool> {
        let head = self.reader.read(self.ast, n, false)?;
        let start = self.steps.len();
        self.loops += 1;
        let outer_breaks = std::mem::replace(&mut self.breaks, false);
        self.statement(body)?;
        let breaks = std::mem::replace(&mut self.breaks, outer_breaks);
        self.loops -= 1;
        let body_end = self.steps.len();
        if let Some(increment) = increment {
            self.node(increment, false)?;
        }
        self.steps.push(Step::Loop {
            head,
            ends,
            body_first,
            body_steps: (body_end - start) as u32,
            increment_steps: (self.steps.len() - body_end) as u32,
        });
        Some(ends || breaks)
    }

    /// What is live before the steps from `start` to `end`, given what is live after them. With
    /// `visit`, has the reader visit the steps.
    fn live_before(
        &mut self,
        start: usize,
        end: usize,
        mut live: NameSet,
        jumps: Jumps,
        visit: bool,
    ) -> NameSet {
        let mut i = end;
        while i > start {
            i -= 1;
            live = match self.steps[i] {
                Step::Node(node) => self.before_node(node, live, visit),
                Step::Exit(node) => self.before_node(node, 0, visit),
                Step::Break => jumps.after_loop,
                Step::Continue => jumps.next_round,
                Step::If {
                    condition,
                    then_steps,
                    else_steps,
                } => {
                    let else_start = i - else_steps as usize;
                    let then_start = else_start - then_steps as usize;
                    let before_else = self.live_before(else_start, i, live, jumps, visit);
                    let before_then = self.live_before(then_start, else_start, live, jumps, visit);
                    i = then_start;
                    self.before_node(condition, before_then | before_else, visit)
                }
                Step::Loop {
                    head,
                    ends,
                    body_first,
                    body_steps,
                    increment_steps,
                } => {
                    let increment_start = i - increment_steps as usize;
                    let body_start = increment_start - body_steps as usize;
                    let at_end = if ends { live } else { 0 };
                    // What is live before the body in the last round, then in the rounds before it.
                    // More rounds find nothing new: each step takes away and adds the same names
                    // in every round.
                    let mut before_body = 0;
                    for round in 0..1 + usize::from(visit) {
                        let visit = round == 1;
                        let before_head = R::live_before(head, at_end | before_body);
                        let next_round =
                            self.live_before(increment_start, i, before_head, jumps, visit);
                        let in_body = Jumps {
                            after_loop: live,
                            next_round,
                        };
                        before_body = self.live_before(
                            body_start,
                            increment_start,
                            next_round,
                            in_body,
                            visit,
                        );
                    }
                    i = body_start;
                    let before_head = self.before_node(head, at_end | before_body, visit);
                    if body_first { before_body } else { before_head }
                }
            };
        }
        live
    }

    #[inline]
    fn before_node(&mut self, node: R::Node, after: NameSet, visit: bool) -> NameSet {
        let before = R::live_before(node, after);
        if visit {
            self.reader.visit(self.ast, node, before, after);
        }
        before
    }
}

/// Whether DeadAssignmentsElimination may find anything to remove in `function`, which has no
/// functions in it. The result is false only when each assignment to a variable of the function
/// is in a graph node after which `LiveVariablesAnalysis` finds the variable live, and none is of
/// the form `a = a`.
pub(crate) fn may_have_dead_assignment(ast: &Ast, function: NodeId) -> bool {
    let mut assignments = Assignments {
        names: Names::new(),
        declared: 0,
        dead: 0,
    };
    visit_live_variables(ast, function, &mut assignments).is_none()
        || assignments.dead & assignments.declared != 0
}

/// The names of a function in the order of their first use, found by their pool ids.
struct Names {
    /// Pool id + 1 and number of a name, by the low bits of the id or the next free place.
    table: [(u32, u32); Self::PLACES],
    count: u32,
}

impl Names {
    const PLACES: usize = 256;

    fn new() -> Self {
        Self {
            table: [(0, 0); Self::PLACES],
            count: 0,
        }
    }

    /// The bit of `name`; None when there are more names than bits and for `arguments`, which
    /// `LiveVariablesAnalysis` never takes for a read of a variable of that name.
    #[inline]
    fn bit(&mut self, name: &JsString) -> Option<NameSet> {
        let key = name.interned_pool_id()? + 1;
        let mut place = key as usize % Self::PLACES;
        loop {
            let (found, number) = self.table[place];
            if found == key {
                return Some(1 << number);
            }
            if found == 0 {
                if self.count == NameSet::BITS || *name == "arguments" {
                    return None;
                }
                self.table[place] = (key, self.count);
                self.count += 1;
                return Some(1 << (self.count - 1));
            }
            place = (place + 1) % Self::PLACES;
        }
    }
}

/// What a graph node reads and writes, as `LiveVariablesAnalysis#computeGenKill` tells it.
#[derive(Clone, Copy, Default)]
struct Accesses {
    /// Names surely in the `gen` set.
    reads: NameSet,
    /// All names in the `kill` set, and maybe others.
    writes: NameSet,
    /// Names of the assignments DeadAssignmentsElimination may remove.
    assigned: NameSet,
}

struct Assignments {
    names: Names,
    /// The names the function declares, and maybe others.
    declared: NameSet,
    /// The names assigned in a graph node after which they are not live.
    dead: NameSet,
}

impl NodeReader for Assignments {
    type Node = Accesses;
    // Nested functions have `gen = 0, kill = 0` in Java's `LiveVariablesAnalysis` and only
    // contribute to `escaped` (which prevents DAE removal, never creates new dead assignments),
    // so skipping their bodies can only conservatively overestimate `dead`.
    const NESTED_FUNCTIONS: bool = true;

    fn read(&mut self, ast: &Ast, root: NodeId, in_loop_head: bool) -> Option<Accesses> {
        let mut accesses = Accesses::default();
        let expression = match root.get_token(ast) {
            Token::FUNCTION => {
                let name = root.get_first_child(ast)?;
                self.declared |= self.names.bit(name.get_string_ref(ast))?;
                for parameter in name.get_next(ast)?.children(ast) {
                    if !parameter.is_name(ast) || parameter.has_children(ast) {
                        return None;
                    }
                    self.declared |= self.names.bit(parameter.get_string_ref(ast))?;
                }
                return Some(accesses);
            }
            // Values in the head of a loop are never removed.
            Token::VAR | Token::LET => {
                self.declaration(ast, root, in_loop_head, &mut accesses)?;
                return Some(accesses);
            }
            Token::CONST => {
                self.declaration(ast, root, true, &mut accesses)?;
                return Some(accesses);
            }
            Token::FOR_IN | Token::FOR_OF | Token::FOR_AWAIT_OF => {
                let mut target = root.get_first_child(ast)?;
                if NodeUtil::is_name_declaration(ast, Some(target)) {
                    target = target.get_first_child(ast)?;
                }
                if !target.is_name(ast) || target.has_children(ast) {
                    return None;
                }
                accesses.writes = self.names.bit(target.get_string_ref(ast))?;
                self.declared |= accesses.writes;
                return Some(accesses);
            }
            Token::RETURN | Token::THROW => root.get_first_child(ast),
            Token::EXPR_RESULT | Token::IF | Token::WHILE => Some(root.get_first_child(ast)?),
            Token::DO => Some(root.get_last_child(ast)?),
            Token::FOR => Some(root.get_second_child(ast)?),
            _ => Some(root),
        };
        if let Some(expression) = expression {
            self.expression(ast, expression, &mut accesses)?;
        }
        Some(accesses)
    }

    #[inline]
    fn live_before(node: Accesses, after: NameSet) -> NameSet {
        (after & !node.writes) | node.reads
    }

    #[inline]
    fn visit(&mut self, _ast: &Ast, node: Accesses, _before: NameSet, after: NameSet) {
        self.dead |= node.assigned & !after;
    }
}

impl Assignments {
    /// A `var`, `let` or `const`; `keeps_values` when its values are never removed.
    fn declaration(
        &mut self,
        ast: &Ast,
        n: NodeId,
        keeps_values: bool,
        accesses: &mut Accesses,
    ) -> Option<()> {
        for name in n.children(ast) {
            if !name.is_name(ast) {
                self.expression(ast, name, accesses)?;
                continue;
            }
            let bit = self.names.bit(name.get_string_ref(ast))?;
            self.declared |= bit;
            accesses.writes |= bit;
            if let Some(value) = name.get_first_child(ast) {
                self.expression(ast, value, accesses)?;
                if !keeps_values {
                    accesses.assigned |= bit;
                }
            }
        }
        Some(())
    }

    fn expression(&mut self, ast: &Ast, n: NodeId, accesses: &mut Accesses) -> Option<()> {
        let token = n.get_token(ast);
        match token {
            Token::NUMBER
            | Token::STRINGLIT
            | Token::THIS
            | Token::TRUE
            | Token::FALSE
            | Token::NULL
            | Token::EMPTY
            | Token::REGEXP
            | Token::TEMPLATELIT_STRING
            | Token::BIGINT
            | Token::BREAK
            | Token::CONTINUE
            | Token::DEBUGGER => return Some(()),
            Token::GETPROP | Token::OPTCHAIN_GETPROP => {
                if let Some(c) = n.get_first_child(ast) {
                    return self.expression(ast, c, accesses);
                }
                return Some(());
            }
            Token::NAME => {
                let name = self.names.bit(n.get_string_ref(ast))?;
                if NodeUtil::is_lhs_by_destructuring(ast, n) {
                    self.declared |= name;
                    accesses.writes |= name;
                } else {
                    accesses.reads |= name;
                }
                return Some(());
            }
            Token::FUNCTION => return Some(()),
            Token::CLASS | Token::ASSIGN_OR | Token::ASSIGN_AND | Token::ASSIGN_COALESCE => {
                return None;
            }
            Token::INC | Token::DEC => {
                let operand = n.get_first_child(ast)?;
                if operand.is_name(ast)
                    && let Some(parent) = n.get_parent(ast)
                {
                    let removable = parent.is_expr_result(ast)
                        || (parent.is_comma(ast) && Some(n) != parent.get_last_child(ast))
                        || (parent.is_vanilla_for(ast)
                            && NodeUtil::get_condition_expression(ast, parent) != Some(n));
                    if removable {
                        accesses.assigned |= self.names.bit(operand.get_string_ref(ast))?;
                    }
                }
            }
            _ if NodeUtil::is_assignment_op(ast, n) => {
                let target = n.get_first_child(ast)?;
                if target.is_name(ast) {
                    let value = target.get_next(ast)?;
                    let target_name = target.get_string_ref(ast);
                    if value.is_name(ast) && value.get_string_ref(ast) == target_name {
                        return None;
                    }
                    let name = self.names.bit(target_name)?;
                    accesses.writes |= name;
                    accesses.assigned |= name;
                    if token != Token::ASSIGN {
                        accesses.reads |= name;
                    }
                    return self.expression(ast, value, accesses);
                }
            }
            _ => {}
        }
        let mut child = n.get_first_child(ast);
        while let Some(c) = child {
            self.expression(ast, c, accesses)?;
            child = c.get_next(ast);
        }
        Some(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        compiler::Compiler,
        control_flow_analysis::ControlFlowAnalysis,
        function_vars::FunctionVars,
        graph::{adjacency_graph::AdjacencyGraph, di_graph::DiGraphNode, graph_node::GraphNode},
        live_variables_analysis::{NodeGenKill, PreparedLiveness},
    };

    struct Recorder<'a> {
        gen_kill: NodeGenKill<'a>,
        visited: Vec<(NodeId, NameSet, NameSet)>,
    }

    impl NodeReader for Recorder<'_> {
        type Node = (NodeId, NameSet, NameSet);
        const NESTED_FUNCTIONS: bool = true;

        fn read(&mut self, ast: &Ast, root: NodeId, _in_loop_head: bool) -> Option<Self::Node> {
            let (r#gen, kill) = self.gen_kill.of(ast, root)?;
            Some((root, r#gen, kill))
        }

        fn live_before((_, r#gen, kill): Self::Node, after: NameSet) -> NameSet {
            (after & !kill) | r#gen
        }

        fn visit(&mut self, _ast: &Ast, node: Self::Node, before: NameSet, after: NameSet) {
            self.visited.push((node.0, before, after));
        }
    }

    /// Compares the live variables of a function with this body with those of its graph. Returns
    /// whether this module knows them.
    fn agrees_with_graph(body: &str) -> bool {
        let mut compiler = Compiler::new();
        let script = compiler.parse_test_code(format!("function f(a, b, c) {{ {body} }}"));
        let function = script.get_first_child(&compiler).unwrap();
        let vars = FunctionVars::collect(&compiler, function).unwrap();
        let escaped = vars.escaped(compiler.get_coding_convention());
        let mut recorder = Recorder {
            gen_kill: NodeGenKill::new(&compiler, function, &vars, &escaped, false).unwrap(),
            visited: Vec::new(),
        };
        if visit_live_variables(&compiler, function, &mut recorder).is_none() {
            assert!(recorder.visited.is_empty(), "{body}");
            return false;
        }
        let cfg =
            ControlFlowAnalysis::compute_cfg_readonly(&compiler, false, function, false, true);
        let liveness = PreparedLiveness::run_for_function_vars(
            &compiler, function, &vars, &escaped, cfg, false,
        )
        .unwrap();
        let mut visited = 0;
        for id in 0..liveness.cfg().get_node_count() {
            let node = DiGraphNode(id);
            let Some(n) = *node.get_value(liveness.cfg()) else {
                continue;
            };
            let sets = (liveness.in_bits_u128(node), liveness.out_bits_u128(node));
            let mut found = recorder.visited.iter().filter(|(root, ..)| *root == n);
            if let Some(&(_, before, after)) = found.next() {
                assert_eq!((before, after), sets, "{body}: {}", n.to_string(&compiler));
                assert!(found.next().is_none(), "{body}");
                visited += 1;
            } else {
                assert!(
                    matches!(
                        n.get_token(&compiler),
                        Token::BLOCK
                            | Token::EMPTY
                            | Token::DEBUGGER
                            | Token::BREAK
                            | Token::CONTINUE
                    ),
                    "{body}: {}",
                    n.to_string(&compiler)
                );
            }
        }
        assert_eq!(visited, recorder.visited.len(), "{body}");
        true
    }

    #[test]
    fn live_variables_are_those_of_the_graph() {
        for body in [
            "",
            "var x = a; b(x); x = c; return x",
            "if (a) { b = 1 } else if (c) { a = b; return a } else throw b; c = a; return b + c",
            "if (a) return b; a = c; debugger; ; return a; c(a); a = b;",
            "for (var i = 0, n = a.length; i < n; i++) { if (b) continue; if (c) break; b = i }",
            "var x; while (a()) { b(x); while (x) { x = c; if (a) break; c = x } x = 1 } return c",
            "var x = 1; do { b(x); if (c) continue; x = a; } while (x < b); return a + x",
            "do { a = b; if (a) break; b = c } while (true); return c",
            "for (;;) { if (a()) { b = 1; break } c = b; } return b + c",
            "for (; true; a++) { for (;;) { if (b) break; if (c) return a } b = a }",
            "while (true) { a = b; b = c }",
            "if (0) { a = 1 } while (0) { b = 1 } return a + b",
            "for (var k in a) { for (const v of b) { c = k; if (v) break } k = c } return c",
            "for (a.x of b) { c(a) } for ([a, b] of c) { b(a) }",
            "var {x, y: [z = a]} = b; [a, b = x] = [z, c]; return a && (b = 1) && b",
            "function g() { return a } var h = () => b; a = h; return c",
            "a ||= b; b &&= c; return a?.[b = c] ?? b",
            "{ let x = a; { let y = x; b(y) } c = x } return c",
            // Only a `throw` with an edge to it is a node of the graph.
            "for (;;) { if (a()) return 1 } throw b + c",
            "while (true) { while (a()) break } function g() {} throw b; throw c",
            "for (;;) { if (a()) break } throw b + c",
            "do { if (a) continue; c() } while (true); throw b",
            "return a; throw b",
            "return a; { throw b }",
            "return a; if (b) throw c; else throw a",
            "if (a) { return b } else { throw c } throw a; b(c); throw c",
            "if (a) { return b } else { function g() {} } throw c",
            "while (a) { if (b) { break } else { continue } throw c } throw b",
        ] {
            assert!(agrees_with_graph(body), "{body}");
        }
    }

    #[test]
    fn functions_that_need_their_graph() {
        for body in [
            "try { a = 1 } catch (e) { b(e) } finally { c() } return a",
            "switch (a) { case 1: b = 1; break; default: c = 1 } return b",
            "l: for (;;) { for (;;) { a = b; break l } }",
            "for (var x in () => a) { b(x) }",
            "for (function() {}; a; b()) {}",
        ] {
            assert!(!agrees_with_graph(body), "{body}");
        }
    }

    /// Whether a function with this body may have a dead assignment.
    fn may_have(body: &str) -> bool {
        let mut compiler = Compiler::new();
        let script = compiler.parse_test_code(format!("function f(a, b, c) {{ {body} }}"));
        let function = script.get_first_child(&compiler).unwrap();
        may_have_dead_assignment(&compiler, function)
    }

    #[test]
    fn assignments_to_live_variables() {
        for body in [
            "",
            "a = 1; return a",
            "var x = 1; x += b; return x",
            "if (a) { b = 1 } else { c = 1 } return b + c",
            "var i = 0, n = a; for (; i < n; i++) b(i);",
            "for (var i = 0; i < 3; i++) { if (a) continue; if (b) break; c(i) }",
            // Live in the next round only.
            "var x; while (a()) { b(x); x = 1 }",
            "var x; while (a()) { while (b()) { c(x); } x = 1 }",
            "var x = 1; for (;b();) { if (a) { x = 2; break } } return x",
            "for (var k in a) { b = k } return b",
            "var x = 1; do { b(x); x = 2 } while (c()); return a",
            "do { a = 1 } while (a)",
            "while (true) { a = 1; b(a) }",
            "for (;;) { a = 1; if (b) break } return a",
            "var x = 1; for (var k of x) { b(k) }",
            // Not a variable of the function.
            "g = 1",
            "a.b = 1; a[b] = 2; a.b++",
            "const x = 1;",
        ] {
            assert!(!may_have(body), "{body}");
        }
    }

    #[test]
    fn assignments_that_may_be_dead() {
        for body in [
            "a = 1",
            "var x = 1; return b",
            "a = 1; a = 2; return a",
            "a = a; return a",
            "a++",
            "if (b) { a = 1; return } return a",
            "if (b) { a = 1; throw b } return a",
            "while (b()) { a = 1 }",
            // Written before it is read in the next round.
            "while (b()) { a = c(); c(a); a = 2 }",
            "while (b()) { if (c) { a = 1; break } b(a) }",
            "for (; b(); a = 1) { a = 2; b(a) }",
            // Live after the loop, which only a `break` leaves.
            "while (true) { b(); a = 1; if (b) { a = 2; break } } return a",
            "for (;;) { a = 1 } return a",
        ] {
            assert!(may_have(body), "{body}");
        }
    }

    #[test]
    fn gives_up_on_other_statements() {
        for body in [
            "try { a = 1 } catch (e) {} return a",
            "switch (b) { case 1: a = 1 } return a",
            "l: { a = 1; if (b) break l; } return a",
            "a = 1; return function() { return a }",
            "a = 1; class C {} return a",
            "a ||= 1; return a",
            "var arguments = 1; return arguments",
        ] {
            assert!(may_have(body), "{body}");
        }
    }

    #[test]
    fn gives_up_on_many_names() {
        let names = |count: usize| {
            (0..count).map(|i| format!("b(v{i});")).collect::<String>() + "a = 1; return a"
        };
        assert!(!may_have(&names(100)));
        assert!(may_have(&names(130)));
    }
}
