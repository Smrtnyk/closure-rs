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

//! Rust-only, not in Java (crates/DESIGN.md, "Performance divergences"): a `NodeTraversal` that
//! enters only the parts of a script where its callback can do something.
//!
//! Several passes traverse every node of a script to act on a few: async functions, `**`, object
//! literals with a spread. Java visits all nodes. A pass that implements [`FocusedCallback`] first
//! marks the paths from the script to the nodes it acts on, which a walk over the tree links finds
//! at a small part of the cost of a traversal; [`Focused`] then keeps the ordinary traversal on
//! the marked nodes. Order, scopes and change scopes are those of the full traversal, and a node
//! made during the traversal counts as marked, so that the callback sees it as in Java.
//! [`traverse_combined`] does the same for the checks that share one traversal, when all of them
//! know where they act (`Callback::mark_paths`).
//!
//! `CLOSURE_RS_FOCUSED_TRAVERSAL=off` traverses everything, `=verify` traverses everything and
//! checks that no callback did anything at an unmarked node.

use crate::{
    AbstractCompiler,
    combined_compiler_pass::CombinedCompilerPass,
    node_traversal::{Callback, NodeTraversal, ScopedCallback},
};
use closure_rhino::{
    node::{Ast, NodeId, TokenSet},
    token::Token,
};
use std::sync::LazyLock;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum FocusMode {
    On,
    Off,
    Verify,
}

static FOCUS_MODE: LazyLock<FocusMode> =
    LazyLock::new(
        || match std::env::var("CLOSURE_RS_FOCUSED_TRAVERSAL").as_deref() {
            Ok("off") => FocusMode::Off,
            Ok("verify") => FocusMode::Verify,
            _ => FocusMode::On,
        },
    );

/// The nodes a focused traversal enters.
#[derive(Default)]
pub struct PathMarks {
    /// A bit for each node by arena index, in words from `first_word` on: the words that a mark
    /// was made in and those between them. The nodes of a script have near indices, so that the
    /// marks for one script of many are small.
    marked: Vec<u64>,
    first_word: usize,
    /// The nodes that existed when the marks were made; later ones count as marked.
    nodes: usize,
}

impl PathMarks {
    /// Every node marked.
    pub(crate) const ALL: Self = Self {
        marked: Vec::new(),
        first_word: 0,
        nodes: 0,
    };

    /// No marks, for the nodes `ast` has now.
    pub(crate) fn new(ast: &Ast) -> Self {
        let mut marks = Self::default();
        marks.restart(ast);
        marks
    }

    /// Removes all marks and starts anew for the nodes `ast` has now.
    pub(crate) fn restart(&mut self, ast: &Ast) {
        self.marked.clear();
        self.nodes = ast.node_count() as usize;
    }

    #[inline]
    pub(crate) fn contains(&self, n: NodeId) -> bool {
        let index = n.arena_index();
        index >= self.nodes
            || self
                .marked
                .get((index / 64).wrapping_sub(self.first_word))
                .is_some_and(|word| word & (1 << (index % 64)) != 0)
    }

    /// Marks `n` alone and returns whether it was marked already. A path that is marked later ends
    /// at `n`.
    #[inline]
    pub(crate) fn mark(&mut self, n: NodeId) -> bool {
        let (word, bit) = (n.arena_index() / 64, 1 << (n.arena_index() % 64));
        if word.wrapping_sub(self.first_word) >= self.marked.len() {
            self.include(word);
        }
        let marked = &mut self.marked[word - self.first_word];
        let was_marked = *marked & bit != 0;
        *marked |= bit;
        was_marked
    }

    /// Makes `marked` cover `word`, and at least half as many words again as it does.
    #[cold]
    fn include(&mut self, word: usize) {
        if self.marked.is_empty() {
            self.first_word = word;
        }
        let slack = self.marked.len() / 2;
        if word < self.first_word {
            let first_word = word.min(self.first_word.saturating_sub(slack));
            let added = self.first_word - first_word;
            self.marked.splice(..0, std::iter::repeat_n(0, added));
            self.first_word = first_word;
        } else {
            let len = (word - self.first_word + 1).max(self.marked.len() + slack);
            self.marked.resize(len, 0);
        }
    }

    /// Whether nothing is marked.
    fn is_empty(&self) -> bool {
        self.marked.is_empty()
    }

    /// Marks `n` and the nodes it is in, up to one that is marked.
    pub fn mark_path(&mut self, ast: &Ast, n: NodeId) {
        let mut next = Some(n);
        while let Some(n) = next {
            // The nodes a marked node is in are marked, or are not asked about.
            if self.mark(n) {
                return;
            }
            next = n.get_parent(ast);
        }
    }

    /// Marks `n`, the nodes it is in and its direct children.
    pub fn mark_children(&mut self, ast: &Ast, n: NodeId) {
        self.mark_path(ast, n);
        let mut child = n.get_first_child(ast);
        while let Some(c) = child {
            self.mark(c);
            child = c.get_next(ast);
        }
    }

    /// Marks `n`, the nodes it is in and everything below it.
    pub fn mark_subtree(&mut self, ast: &Ast, n: NodeId) {
        static ALL: TokenSet = TokenSet::ALL;
        self.mark_path(ast, n);
        n.skim_subtree(ast, &ALL, |n, _| {
            self.mark(n);
            true
        });
    }

    /// Marks `n`, the nodes it is in and everything below it but what is in a function below it.
    pub fn mark_subtree_without_functions(&mut self, ast: &Ast, n: NodeId) {
        static ALL: TokenSet = TokenSet::ALL;
        self.mark_path(ast, n);
        n.skim_subtree(ast, &ALL, |c, token| {
            self.mark(c);
            c == n || token != Token::FUNCTION
        });
    }
}

/// A callback that does nothing at most nodes of a script and can say at which.
pub(crate) trait FocusedCallback: Callback {
    /// Marks the nodes of `script` for which `shouldTraverse`, `visit` or a scope hook does
    /// anything, or can fail, and with them (as the methods of [`PathMarks`] do) the nodes they
    /// are in. Where the result of a call depends on state that an unmarked node would change,
    /// `skipped` must make that change.
    fn mark_script(&mut self, ast: &Ast, script: NodeId, marks: &mut PathMarks);

    /// The traversal passes over the unmarked `n` and everything below it.
    #[inline]
    fn skipped(&mut self, _t: &mut NodeTraversal<'_>, _n: NodeId) {}

    /// For `=verify`: a number that changes with what the callback finds out and keeps itself or
    /// tells the current input.
    fn results(&self, _t: &mut NodeTraversal<'_>) -> usize {
        0
    }
}

/// For `skipped`: does to the unique id supplier what `count` calls of `getUniqueId` for the current
/// input do.
pub(crate) fn skip_unique_ids(t: &mut NodeTraversal<'_>, count: i32) {
    if count != 0 {
        let input = t
            .get_input()
            .cloned()
            .expect("java.lang.NullPointerException");
        t.get_compiler()
            .get_unique_id_supplier()
            .skip_unique_ids(&input, count);
    }
}

/// Runs a [`FocusedCallback`] on the marked nodes of each script the traversal enters. Outside a
/// script it calls the callback for every node.
pub(crate) struct Focused<'a, C: FocusedCallback> {
    callback: &'a mut C,
    marks: PathMarks,
    /// Whether `marks` applies to the nodes the traversal is at.
    has_marks: bool,
    /// Whether every script gets marks of its own.
    marks_scripts: bool,
    mode: FocusMode,
}

impl<'a, C: FocusedCallback> Focused<'a, C> {
    pub(crate) fn new(callback: &'a mut C) -> Self {
        Self::with_mode(callback, *FOCUS_MODE)
    }

    fn with_mode(callback: &'a mut C, mode: FocusMode) -> Self {
        Self {
            callback,
            marks: PathMarks::default(),
            has_marks: false,
            marks_scripts: mode != FocusMode::Off,
            mode,
        }
    }

    #[cold]
    #[inline(never)]
    fn enter_script(&mut self, t: &NodeTraversal<'_>, script: NodeId) {
        self.marks.restart(t);
        // The callback always sees the script, and is not asked about what the script is in.
        self.marks.mark(script);
        self.callback.mark_script(t, script, &mut self.marks);
        self.has_marks = true;
    }

    /// What a callback at an unmarked node must leave alone.
    fn observed_state(compiler: &AbstractCompiler) -> (u32, i32, i32, i32) {
        (
            compiler.ast.node_count(),
            compiler.change_tracker.get_change_stamp(),
            compiler.get_error_count(),
            compiler.get_warning_count(),
        )
    }

    /// `=verify`: calls the callback at an unmarked node, where it must not do anything.
    #[cold]
    #[inline(never)]
    fn checked<R>(
        &mut self,
        t: &mut NodeTraversal<'_>,
        n: NodeId,
        call: impl FnOnce(&mut C, &mut NodeTraversal<'_>) -> R,
    ) -> R {
        let before = Self::observed_state(t.get_compiler());
        let token = n.get_token(t);
        let results = self.callback.results(t);
        let result = call(self.callback, t);
        assert!(
            before == Self::observed_state(t.get_compiler())
                && token == n.get_token(t)
                && results == self.callback.results(t),
            "CLOSURE_RS_FOCUSED_TRAVERSAL: unmarked node acted on: {}",
            n.to_string(t)
        );
        result
    }

    #[inline]
    fn is_marked(&self, n: NodeId) -> bool {
        !self.has_marks || self.marks.contains(n)
    }
}

impl<C: FocusedCallback> Callback for Focused<'_, C> {
    #[inline]
    fn should_traverse(
        &mut self,
        t: &mut NodeTraversal<'_>,
        n: NodeId,
        parent: Option<NodeId>,
    ) -> bool {
        if self.marks_scripts && n.get_token(t) == Token::SCRIPT {
            let enter = self.callback.should_traverse(t, n, parent);
            if enter {
                self.enter_script(t, n);
            }
            return enter;
        }
        if self.is_marked(n) {
            return self.callback.should_traverse(t, n, parent);
        }
        if self.mode == FocusMode::Verify {
            return self.checked(t, n, |callback, t| callback.should_traverse(t, n, parent));
        }
        self.callback.skipped(t, n);
        false
    }

    #[inline]
    fn visit(&mut self, t: &mut NodeTraversal<'_>, n: NodeId, parent: Option<NodeId>) {
        if self.mode == FocusMode::Verify && !self.is_marked(n) {
            self.checked(t, n, |callback, t| callback.visit(t, n, parent));
        } else {
            self.callback.visit(t, n, parent);
        }
        if self.marks_scripts && n.get_token(t) == Token::SCRIPT {
            self.has_marks = false;
        }
    }

    fn as_scoped_callback(&mut self) -> Option<&mut dyn ScopedCallback> {
        self.callback.as_scoped_callback()
    }
}

impl FocusedCallback for CombinedCompilerPass<'_> {
    fn mark_script(&mut self, _ast: &Ast, _script: NodeId, _marks: &mut PathMarks) {
        unreachable!("traverse_combined marks the paths of all scripts");
    }
}

/// `new CombinedCompilerPass(compiler, callbacks).process(externs, root)`, which only traverses
/// `root`: when every callback can mark where it acts (`Callback::mark_paths`), the traversal
/// enters nothing else, and there is none when nothing is marked.
pub(crate) fn traverse_combined(
    compiler: &mut AbstractCompiler,
    root: NodeId,
    callbacks: &mut [Box<dyn Callback>],
) {
    let mode = *FOCUS_MODE;
    let mut marks = PathMarks::new(compiler);
    let marked = mode != FocusMode::Off
        && callbacks
            .iter_mut()
            .all(|callback| callback.mark_paths(compiler, root, &mut marks));
    let mut pass = CombinedCompilerPass::new(
        compiler,
        callbacks
            .iter_mut()
            .map(|callback| callback.as_mut() as &mut dyn Callback)
            .collect(),
    );
    if !marked {
        pass.process(compiler, None, root);
    } else if mode == FocusMode::Verify || !marks.is_empty() {
        marks.mark_path(compiler, root);
        let mut focused = Focused {
            callback: &mut pass,
            marks,
            has_marks: true,
            marks_scripts: false,
            mode,
        };
        NodeTraversal::traverse(compiler, root, &mut focused);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use closure_rhino::ir::IR;

    #[test]
    fn marks_grow_both_ways_and_paths_end_at_marks() {
        let mut ast = Ast::new();
        let names: Vec<NodeId> = (0..1000)
            .map(|n| IR::name(&mut ast, format!("a{n}").as_str()))
            .collect();
        let blocks: Vec<NodeId> = names
            .iter()
            .map(|&name| {
                let statement = IR::expr_result(&mut ast, name);
                IR::block_with_child(&mut ast, statement)
            })
            .collect();
        let root = IR::block_with_children(&mut ast, &blocks);

        let mut marks = PathMarks::new(&ast);
        assert!(marks.is_empty() && !marks.contains(root));
        // From the middle of the arena to both ends.
        for i in [500, 501, 499, 900, 0, 999] {
            marks.mark_path(&ast, names[i]);
        }
        let marked: Vec<usize> = (0..1000).filter(|&i| marks.contains(names[i])).collect();
        assert_eq!(marked, [0, 499, 500, 501, 900, 999]);
        let marked: Vec<usize> = (0..1000).filter(|&i| marks.contains(blocks[i])).collect();
        assert_eq!(marked, [0, 499, 500, 501, 900, 999]);
        assert!(marks.contains(root));

        marks.restart(&ast);
        assert!(marks.is_empty() && !marks.contains(names[500]));
        marks.mark(blocks[7]);
        marks.mark_path(&ast, names[7]);
        assert!(marks.contains(names[7]) && !marks.contains(root) && !marks.contains(names[8]));

        // Made after the marks.
        let new = IR::name(&mut ast, "new");
        assert!(marks.contains(new) && PathMarks::ALL.contains(root));
    }
}
