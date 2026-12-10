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
 *   Google Inc.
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
// Ported from Closure Compiler (https://github.com/google/closure-compiler), commit ab8910a:
//   src/com/google/javascript/rhino/HamtPMap.java, src/com/google/javascript/rhino/PMap.java.

//! Port of Closure's persistent hash array mapped trie.
use crate::{
    check_not_null, check_state,
    java_lang::JavaHashCode,
    pmap::{PMap, Reconciler},
};
use std::{
    collections::VecDeque,
    fmt::{self, Display},
    sync::Arc,
};
const BITS: u32 = 4;
const BITS_SHIFT: u32 = 32 - BITS;
/// Rust-only (performance divergence): `None` represents empty children without allocating an
/// empty `Arc<[...]>` on every leaf node (`Option<Arc<[T]>>` uses the non-null pointer niche, so
/// the size is unchanged).
type Children<K, V> = Option<Arc<[Arc<HamtNode<K, V>>]>>;
type Tree<K, V> = Option<Arc<HamtNode<K, V>>>;
#[derive(Debug)]
struct HamtNode<K, V> {
    key: Option<K>,
    hash: u32,
    value: Option<V>,
    mask: u32,
    children: Children<K, V>,
}
#[derive(Debug, Clone)]
pub struct HamtPMap<K, V> {
    root: Tree<K, V>,
}
impl<K: Clone + PartialEq + JavaHashCode, V: Clone + PartialEq> HamtPMap<K, V> {
    // port: HamtPMap#empty
    pub fn empty() -> Self {
        Self { root: None }
    } // None is the shared generic EMPTY identity.
    pub fn ptr_eq(&self, that: &Self) -> bool {
        same_tree(&self.root, &that.root)
    }
    // port: HamtPMap#isEmpty
    pub fn is_empty(&self) -> bool {
        self.root.is_none()
    }
    // port: HamtPMap#values
    pub fn values(&self) -> impl Iterator<Item = &V> {
        Iter::new(self.root.as_deref()).map(|n| n.value.as_ref().unwrap())
    }
    // port: HamtPMap#keys
    pub fn keys(&self) -> impl Iterator<Item = &K> {
        Iter::new(self.root.as_deref()).map(|n| n.key.as_ref().unwrap())
    }
    // port: HamtPMap#get
    pub fn get(&self, key: &K) -> Option<&V> {
        self.root.as_ref().and_then(|n| n.get(key, hash(key)))
    }
    // port: HamtPMap#plus
    pub fn plus(&self, key: K, value: V) -> Self {
        let hash = hash(&key);
        Self {
            root: Some(match &self.root {
                Some(n) => n.plus(key, hash, value),
                None => HamtNode::new(Some(key), hash, Some(value), 0, empty_children()),
            }),
        }
    }
    /// Rust-only (performance divergence): persistent `plus` taking a borrowed key so an existing
    /// entry update or no-op avoids cloning the key.
    pub fn plus_ref(&self, key: &K, value: V) -> Self {
        let hash = hash(key);
        Self {
            root: Some(match &self.root {
                Some(n) => n.plus_key(key, hash, value),
                None => HamtNode::new(Some(key.clone()), hash, Some(value), 0, empty_children()),
            }),
        }
    }
    /// Rust-only (performance divergence): copy-on-write owned `plus`. Mutates nodes and child
    /// arrays in place via `Arc::get_mut` when uniquely owned (`strong_count == 1`), falling back
    /// to persistent path-copying when shared.
    pub fn into_plus(mut self, key: K, value: V) -> Self {
        self.plus_in_place(key, value);
        self
    }
    /// Copy-on-write in-place `plus`; returns whether the map changed.
    pub fn plus_in_place(&mut self, key: K, value: V) -> bool {
        let hash = hash(&key);
        match &mut self.root {
            Some(root) => HamtNode::plus_key_mut(root, key, hash, value),
            None => {
                self.root = Some(HamtNode::new(
                    Some(key),
                    hash,
                    Some(value),
                    0,
                    empty_children(),
                ));
                true
            }
        }
    }
    /// Copy-on-write in-place `plus` taking a borrowed key (cloning `key` only when inserting a
    /// new entry); returns whether the map changed.
    pub fn plus_ref_in_place(&mut self, key: &K, value: V) -> bool {
        let hash = hash(key);
        match &mut self.root {
            Some(root) => HamtNode::plus_key_mut(root, key, hash, value),
            None => {
                self.root = Some(HamtNode::new(
                    Some(key.clone()),
                    hash,
                    Some(value),
                    0,
                    empty_children(),
                ));
                true
            }
        }
    }
    /// Copy-on-write in-place entry upsert: when the entry's node is uniquely owned, moves its
    /// existing value into `update` without cloning so nested persistent maps stay uniquely owned;
    /// falls back to persistent path-copying when shared. Returns whether the entry changed.
    pub fn upsert_in_place(&mut self, key: K, update: impl FnOnce(Option<V>) -> (V, bool)) -> bool {
        let hash = hash(&key);
        match &mut self.root {
            Some(root) => HamtNode::upsert_mut(root, key, hash, update),
            None => {
                let (value, _) = update(None);
                self.root = Some(HamtNode::new(
                    Some(key),
                    hash,
                    Some(value),
                    0,
                    empty_children(),
                ));
                true
            }
        }
    }
    // port: HamtPMap#minus
    pub fn minus(&self, key: &K) -> Self {
        Self {
            root: self
                .root
                .as_ref()
                .and_then(|n| n.minus(key, hash(key), &mut None)),
        }
    }
    /// Rust-only (performance divergence): copy-on-write owned `minus`. Mutates nodes and child
    /// arrays in place via `Arc::get_mut` when uniquely owned (`strong_count == 1`), falling back
    /// to persistent path-copying when shared.
    pub fn into_minus(mut self, key: &K) -> Self {
        self.minus_in_place(key);
        self
    }
    /// Copy-on-write in-place `minus`; returns whether `key` was present and removed.
    pub fn minus_in_place(&mut self, key: &K) -> bool {
        let Some(root) = &mut self.root else {
            return false;
        };
        match HamtNode::minus_mut(root, key, hash(key)) {
            MinusResult::Unchanged => false,
            MinusResult::Updated => true,
            MinusResult::Removed => {
                self.root = None;
                true
            }
        }
    }
    /// Deep-clones the trie structure without bumping `Arc` reference counts on `self`, using
    /// `clone_value` to deep-clone values (for verification without perturbing `strong_count`).
    pub fn deep_clone_with(&self, clone_value: &mut impl FnMut(&V) -> V) -> Self {
        Self {
            root: self.root.as_ref().map(|n| n.deep_clone_with(clone_value)),
        }
    }
    /// Checks mask/children and min-heap hash invariants across the entire trie.
    pub fn assert_invariants(&self) {
        if let Some(n) = &self.root {
            n.assert_invariants();
        }
    }
    // port: HamtPMap#reconcile
    pub fn reconcile(&self, that: &Self, joiner: &mut impl Reconciler<K, V>) -> Self {
        self.reconcile_nullable(that, |k, a, b| Some(joiner.merge(k, a, b)))
    }
    /// Models Java's nullable callback result so its checkNotNull remains testable.
    // port: HamtPMap#reconcile(PMap, Reconciler)
    pub fn reconcile_nullable(
        &self,
        that: &Self,
        mut joiner: impl FnMut(&K, Option<&V>, Option<&V>) -> Option<V>,
    ) -> Self {
        Self {
            root: HamtNode::reconcile::<false>(
                self.root.clone(),
                that.root.clone(),
                &mut |k, a, b| Some(check_not_null!(joiner(k, a, b))),
            ),
        }
    }
    /// Union of two persistent maps. Calls `merge` for overlapping keys whose values
    /// compare unequal. Equal values and entire one-sided subtrees are retained.
    pub fn union_with(&self, other: &Self, mut merge: impl FnMut(&K, &V, &V) -> V) -> Self {
        Self {
            root: HamtNode::reconcile::<true>(
                self.root.clone(),
                other.root.clone(),
                &mut |key, a, b| {
                    Some(match (a, b) {
                        (Some(left), Some(right)) => merge(key, left, right),
                        (Some(value), None) | (None, Some(value)) => value.clone(),
                        (None, None) => unreachable!(),
                    })
                },
            ),
        }
    }
    // port: HamtPMap#equivalent
    pub fn equivalent(&self, that: &Self, mut equivalence: impl FnMut(&V, &V) -> bool) -> bool {
        HamtNode::equivalent(self.root.as_ref(), that.root.as_ref(), &mut equivalence)
    }
}
impl<K: Clone + PartialEq + JavaHashCode + Display, V: Clone + PartialEq + Display> HamtPMap<K, V> {
    // port: HamtPMap#assertCorrectStructure
    pub fn assert_correct_structure(&self) -> &Self {
        if let Some(n) = &self.root {
            n.assert_correct_structure();
        }
        self
    }
}
impl<K: Clone + PartialEq + JavaHashCode, V: Clone + PartialEq> PMap<K, V> for HamtPMap<K, V> {
    // port: PMap#isEmpty
    fn is_empty(&self) -> bool {
        self.is_empty()
    }
    // port: PMap#values
    fn values<'a>(&'a self) -> impl Iterator<Item = &'a V>
    where
        V: 'a,
    {
        self.values()
    }
    // port: PMap#keys
    fn keys<'a>(&'a self) -> impl Iterator<Item = &'a K>
    where
        K: 'a,
    {
        self.keys()
    }
    // port: PMap#get
    fn get(&self, key: &K) -> Option<&V> {
        self.get(key)
    }
    // port: PMap#plus
    fn plus(&self, key: K, value: V) -> Self {
        self.plus(key, value)
    }
    // port: PMap#minus
    fn minus(&self, key: &K) -> Self {
        self.minus(key)
    }
    // port: PMap#reconcile
    fn reconcile(&self, that: &Self, joiner: &mut impl Reconciler<K, V>) -> Self {
        self.reconcile(that, joiner)
    }
    // port: PMap#equivalent
    fn equivalent(&self, that: &Self, equivalence: impl FnMut(&V, &V) -> bool) -> bool {
        self.equivalent(that, equivalence)
    }
}
fn same_tree<K, V>(a: &Tree<K, V>, b: &Tree<K, V>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(a), Some(b)) => Arc::ptr_eq(a, b),
        _ => false,
    }
}
fn same_tree_ref<K, V>(a: Option<&Arc<HamtNode<K, V>>>, b: Option<&Arc<HamtNode<K, V>>>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(a), Some(b)) => Arc::ptr_eq(a, b),
        _ => false,
    }
}
// port: HamtPMap#emptyChildren
#[inline]
fn empty_children<K, V>() -> Children<K, V> {
    None
}
#[inline]
fn children_slice<K, V>(children: &Children<K, V>) -> &[Arc<HamtNode<K, V>>] {
    children.as_deref().unwrap_or(&[])
}
#[inline]
fn same_children<K, V>(a: &Children<K, V>, b: &Children<K, V>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(a), Some(b)) => Arc::ptr_eq(a, b),
        _ => false,
    }
}
#[inline]
fn children_from_vec<K, V>(v: Vec<Arc<HamtNode<K, V>>>) -> Children<K, V> {
    if v.is_empty() {
        None
    } else {
        Some(Arc::from(v))
    }
}
// port: HamtPMap#hash
fn hash(key: &impl JavaHashCode) -> u32 {
    (key.hash_code() as u32).reverse_bits()
}
// port: HamtPMap#bucket
fn bucket(hash: u32) -> u32 {
    hash >> BITS_SHIFT
}
// port: HamtPMap#shift
fn shift(hash: u32) -> u32 {
    hash << BITS
}
// port: HamtPMap#unshift
fn unshift(hash: u32, bucket: u32) -> u32 {
    (hash >> BITS) | (bucket << BITS_SHIFT)
}
// port: HamtPMap#compareUnsigned
fn compare_unsigned(left: u32, right: u32) -> i32 {
    let diff = (left >> 2) as i32 - (right >> 2) as i32;
    if diff != 0 {
        diff
    } else {
        (left & 3) as i32 - (right & 3) as i32
    }
}
trait KeyArg<K: Clone> {
    fn as_key(&self) -> &K;
    fn into_key(self) -> K;
}
impl<K: Clone> KeyArg<K> for K {
    #[inline]
    fn as_key(&self) -> &K {
        self
    }
    #[inline]
    fn into_key(self) -> K {
        self
    }
}
impl<K: Clone> KeyArg<K> for &K {
    #[inline]
    fn as_key(&self) -> &K {
        self
    }
    #[inline]
    fn into_key(self) -> K {
        (*self).clone()
    }
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum MinusResult {
    Unchanged,
    Updated,
    Removed,
}
impl<K: Clone + PartialEq + JavaHashCode, V: Clone + PartialEq> HamtNode<K, V> {
    // port: HamtPMap#HamtPMap
    fn new(
        key: Option<K>,
        hash: u32,
        value: Option<V>,
        mask: u32,
        children: Children<K, V>,
    ) -> Arc<Self> {
        let n = Arc::new(Self {
            key,
            hash,
            value,
            mask,
            children,
        });
        n.check_invariants();
        n
    }
    // port: HamtPMap#checkInvariants
    fn check_invariants(&self) {
        check_state!(self.mask.count_ones() as usize == children_slice(&self.children).len());
    }
    // port: HamtPMap#get(K, int)
    fn get(&self, key: &K, hash: u32) -> Option<&V> {
        if hash == self.hash && self.key.as_ref() == Some(key) {
            return self.value.as_ref();
        }
        let bucket_mask = 1 << bucket(hash);
        if self.mask & bucket_mask != 0 {
            children_slice(&self.children)[self.index(bucket_mask)].get(key, shift(hash))
        } else {
            None
        }
    }
    // port: HamtPMap#plus(K, int, V)
    fn plus(self: &Arc<Self>, key: K, hash: u32, value: V) -> Arc<Self> {
        self.plus_key(key, hash, value)
    }
    fn plus_key(self: &Arc<Self>, key: impl KeyArg<K>, mut hash: u32, value: V) -> Arc<Self> {
        if hash == self.hash && self.key.as_ref() == Some(key.as_key()) {
            return if self.value.as_ref() == Some(&value) {
                self.clone()
            } else {
                Self::new(
                    self.key.clone(),
                    hash,
                    Some(value),
                    self.mask,
                    self.children.clone(),
                )
            };
        }
        if compare_unsigned(hash, self.hash) < 0 {
            return self.replace_root(key.into_key(), hash, value);
        }
        let bucket_mask = 1 << bucket(hash);
        hash = shift(hash);
        let index = self.index(bucket_mask);
        if self.mask & bucket_mask != 0 {
            let child = &children_slice(&self.children)[index];
            let new_child = child.plus_key(key, hash, value);
            if Arc::ptr_eq(child, &new_child) {
                self.clone()
            } else {
                self.with_children(self.mask, replace_child(&self.children, index, new_child))
            }
        } else {
            let new_child = Self::new(Some(key.into_key()), hash, Some(value), 0, empty_children());
            self.with_children(
                self.mask | bucket_mask,
                insert_child(&self.children, index, new_child),
            )
        }
    }
    /// Copy-on-write `plus`: mutates uniquely-owned nodes and child arrays in place via
    /// `Arc::get_mut`, falling back to persistent path-copying when shared. Returns whether the
    /// subtree changed.
    fn plus_key_mut(slot: &mut Arc<Self>, key: impl KeyArg<K>, mut hash: u32, value: V) -> bool {
        let Some(node) = Arc::get_mut(slot) else {
            let new_node = slot.plus_key(key, hash, value);
            if Arc::ptr_eq(slot, &new_node) {
                return false;
            }
            *slot = new_node;
            return true;
        };
        if hash == node.hash && node.key.as_ref() == Some(key.as_key()) {
            if node.value.as_ref() == Some(&value) {
                return false;
            }
            node.value = Some(value);
            return true;
        }
        if compare_unsigned(hash, node.hash) < 0 {
            node.replace_root_mut(key.into_key(), hash, value);
            return true;
        }
        let bucket_mask = 1 << bucket(hash);
        hash = shift(hash);
        let index = node.index(bucket_mask);
        if node.mask & bucket_mask != 0 {
            if let Some(children) = node.children.as_mut().and_then(Arc::get_mut) {
                Self::plus_key_mut(&mut children[index], key, hash, value)
            } else {
                let child = &children_slice(&node.children)[index];
                let new_child = child.plus_key(key, hash, value);
                if Arc::ptr_eq(child, &new_child) {
                    false
                } else {
                    node.children = replace_child(&node.children, index, new_child);
                    true
                }
            }
        } else {
            let new_child = Self::new(Some(key.into_key()), hash, Some(value), 0, empty_children());
            node.children = insert_child(&node.children, index, new_child);
            node.mask |= bucket_mask;
            node.check_invariants();
            true
        }
    }
    fn replace_root_mut(&mut self, key: K, hash: u32, value: V) {
        let old_key = self.key.take().unwrap();
        let old_hash = self.hash;
        let old_value = self.value.take().unwrap();
        self.key = Some(key);
        self.hash = hash;
        self.value = Some(value);
        let bucket_mask = 1 << bucket(old_hash);
        let leaf_hash = shift(old_hash);
        let index = self.index(bucket_mask);
        if self.mask & bucket_mask != 0 {
            if let Some(children) = self.children.as_mut().and_then(Arc::get_mut) {
                Self::plus_key_mut(&mut children[index], old_key, leaf_hash, old_value);
            } else {
                let new_child =
                    children_slice(&self.children)[index].plus(old_key, leaf_hash, old_value);
                self.children = replace_child(&self.children, index, new_child);
            }
        } else {
            let new_child = Self::new(
                Some(old_key),
                leaf_hash,
                Some(old_value),
                0,
                empty_children(),
            );
            self.children = insert_child(&self.children, index, new_child);
            self.mask |= bucket_mask;
        }
        self.check_invariants();
    }
    /// Persistent upsert: returns `(new_arc, changed)`.
    fn upsert_persistent(
        self: &Arc<Self>,
        key: K,
        mut hash: u32,
        update: impl FnOnce(Option<V>) -> (V, bool),
    ) -> (Arc<Self>, bool) {
        if hash == self.hash && self.key.as_ref() == Some(&key) {
            let (new_val, changed) = update(self.value.clone());
            return if !changed {
                (self.clone(), false)
            } else {
                (
                    Self::new(
                        self.key.clone(),
                        hash,
                        Some(new_val),
                        self.mask,
                        self.children.clone(),
                    ),
                    true,
                )
            };
        }
        if compare_unsigned(hash, self.hash) < 0 {
            let (new_val, _) = update(None);
            return (self.replace_root(key, hash, new_val), true);
        }
        let bucket_mask = 1 << bucket(hash);
        hash = shift(hash);
        let index = self.index(bucket_mask);
        if self.mask & bucket_mask != 0 {
            let child = &children_slice(&self.children)[index];
            let (new_child, changed) = child.upsert_persistent(key, hash, update);
            if !changed {
                (self.clone(), false)
            } else {
                (
                    self.with_children(self.mask, replace_child(&self.children, index, new_child)),
                    true,
                )
            }
        } else {
            let (new_val, _) = update(None);
            let new_child = Self::new(Some(key), hash, Some(new_val), 0, empty_children());
            (
                self.with_children(
                    self.mask | bucket_mask,
                    insert_child(&self.children, index, new_child),
                ),
                true,
            )
        }
    }
    /// Copy-on-write upsert: mutates in place via `Arc::get_mut` when uniquely owned.
    fn upsert_mut(
        slot: &mut Arc<Self>,
        key: K,
        mut hash: u32,
        update: impl FnOnce(Option<V>) -> (V, bool),
    ) -> bool {
        let Some(node) = Arc::get_mut(slot) else {
            let (new_node, changed) = slot.upsert_persistent(key, hash, update);
            if changed {
                *slot = new_node;
            }
            return changed;
        };
        if hash == node.hash && node.key.as_ref() == Some(&key) {
            let old_val = node.value.take();
            let (new_val, changed) = update(old_val);
            node.value = Some(new_val);
            return changed;
        }
        if compare_unsigned(hash, node.hash) < 0 {
            let (new_val, _) = update(None);
            node.replace_root_mut(key, hash, new_val);
            return true;
        }
        let bucket_mask = 1 << bucket(hash);
        hash = shift(hash);
        let index = node.index(bucket_mask);
        if node.mask & bucket_mask != 0 {
            if let Some(children) = node.children.as_mut().and_then(Arc::get_mut) {
                Self::upsert_mut(&mut children[index], key, hash, update)
            } else {
                let child = &children_slice(&node.children)[index];
                let (new_child, changed) = child.upsert_persistent(key, hash, update);
                if changed {
                    node.children = replace_child(&node.children, index, new_child);
                }
                changed
            }
        } else {
            let (new_val, _) = update(None);
            let new_child = Self::new(Some(key), hash, Some(new_val), 0, empty_children());
            node.children = insert_child(&node.children, index, new_child);
            node.mask |= bucket_mask;
            node.check_invariants();
            true
        }
    }
    /// Copy-on-write `minus`: mutates uniquely-owned nodes in place via `Arc::get_mut`, falling
    /// back to persistent `minus` when shared.
    fn minus_mut(slot: &mut Arc<Self>, key: &K, hash: u32) -> MinusResult {
        let Some(node) = Arc::get_mut(slot) else {
            return match slot.minus(key, hash, &mut None) {
                Some(new_node) if Arc::ptr_eq(slot, &new_node) => MinusResult::Unchanged,
                Some(new_node) => {
                    *slot = new_node;
                    MinusResult::Updated
                }
                None => MinusResult::Removed,
            };
        };
        if hash == node.hash && node.key.as_ref() == Some(key) {
            return if Self::delete_root_mut(slot) {
                MinusResult::Updated
            } else {
                MinusResult::Removed
            };
        }
        let bucket_mask = 1 << bucket(hash);
        if node.mask & bucket_mask == 0 {
            return MinusResult::Unchanged;
        }
        let index = node.index(bucket_mask);
        if let Some(children) = node.children.as_mut().and_then(Arc::get_mut) {
            match Self::minus_mut(&mut children[index], key, shift(hash)) {
                MinusResult::Unchanged => MinusResult::Unchanged,
                MinusResult::Updated => MinusResult::Updated,
                MinusResult::Removed => {
                    node.mask &= !bucket_mask;
                    node.children = delete_child(&node.children, index);
                    node.check_invariants();
                    MinusResult::Updated
                }
            }
        } else {
            let child = &children_slice(&node.children)[index];
            match child.minus(key, shift(hash), &mut None) {
                Some(new_child) if Arc::ptr_eq(child, &new_child) => MinusResult::Unchanged,
                None => {
                    node.mask &= !bucket_mask;
                    node.children = delete_child(&node.children, index);
                    node.check_invariants();
                    MinusResult::Updated
                }
                Some(new_child) => {
                    node.children = replace_child(&node.children, index, new_child);
                    node.check_invariants();
                    MinusResult::Updated
                }
            }
        }
    }
    /// Copy-on-write `delete_root`: returns `true` if `slot` still has entries, `false` if empty.
    fn delete_root_mut(slot: &mut Arc<Self>) -> bool {
        let Some(node) = Arc::get_mut(slot) else {
            return match Self::delete_root(slot.mask, &slot.children) {
                Some(new_node) => {
                    *slot = new_node;
                    true
                }
                None => false,
            };
        };
        if node.mask == 0 {
            return false;
        }
        let lowest_bit = node.mask.isolate_lowest_one();
        let bucket_idx = node.mask.trailing_zeros();
        if let Some(children) = node.children.as_mut().and_then(Arc::get_mut) {
            let (promoted_key, promoted_hash, promoted_value, child_alive) = {
                let child0 = &mut children[0];
                let new_hash = unshift(child0.hash, bucket_idx);
                if let Some(c0_mut) = Arc::get_mut(child0) {
                    let k = c0_mut.key.take();
                    let v = c0_mut.value.take();
                    let alive = Self::delete_root_mut(child0);
                    (k, new_hash, v, alive)
                } else {
                    let k = child0.key.clone();
                    let v = child0.value.clone();
                    let alive = match Self::delete_root(child0.mask, &child0.children) {
                        Some(new_c0) => {
                            *child0 = new_c0;
                            true
                        }
                        None => false,
                    };
                    (k, new_hash, v, alive)
                }
            };
            node.key = promoted_key;
            node.hash = promoted_hash;
            node.value = promoted_value;
            if !child_alive {
                node.mask &= !lowest_bit;
                node.children = delete_child(&node.children, 0);
            }
            node.check_invariants();
            true
        } else {
            let replacement = Self::delete_root(node.mask, &node.children);
            match replacement {
                Some(new_node) => {
                    *slot = new_node;
                    true
                }
                None => false,
            }
        }
    }
    fn deep_clone_with(&self, clone_value: &mut impl FnMut(&V) -> V) -> Arc<Self> {
        let children = self.children.as_ref().map(|slice| {
            slice
                .iter()
                .map(|c| c.deep_clone_with(clone_value))
                .collect::<Arc<[_]>>()
        });
        Self::new(
            self.key.clone(),
            self.hash,
            self.value.as_ref().map(clone_value),
            self.mask,
            children,
        )
    }
    fn assert_invariants(&self) {
        self.check_invariants();
        let key = self.key.as_ref().unwrap();
        let h = hash(key);
        for child in children_slice(&self.children) {
            let child_key = child.key.as_ref().unwrap();
            let child_h = hash(child_key);
            assert!(
                compare_unsigned(child_h, h) >= 0,
                "Invalid HAMT: decreasing hash {child_h:#x} beneath {h:#x}"
            );
            child.assert_invariants();
        }
    }
    // port: HamtPMap#replaceRoot
    fn replace_root(&self, key: K, hash: u32, value: V) -> Arc<Self> {
        let bucket_mask = 1 << bucket(self.hash);
        let leaf_hash = shift(self.hash);
        let index = self.index(bucket_mask);
        let new_children = if self.mask & bucket_mask != 0 {
            replace_child(
                &self.children,
                index,
                children_slice(&self.children)[index].plus(
                    self.key.clone().unwrap(),
                    leaf_hash,
                    self.value.clone().unwrap(),
                ),
            )
        } else {
            insert_child(
                &self.children,
                index,
                Self::new(
                    self.key.clone(),
                    leaf_hash,
                    self.value.clone(),
                    0,
                    empty_children(),
                ),
            )
        };
        Self::new(
            Some(key),
            hash,
            Some(value),
            self.mask | bucket_mask,
            new_children,
        )
    }
    // port: HamtPMap#minus(K, int, V[])
    fn minus(self: &Arc<Self>, key: &K, hash: u32, value: &mut Option<V>) -> Tree<K, V> {
        if hash == self.hash && self.key.as_ref() == Some(key) {
            let result = Self::delete_root(self.mask, &self.children);
            *value = self.value.clone();
            return result;
        }
        let bucket_mask = 1 << bucket(hash);
        if self.mask & bucket_mask == 0 {
            return Some(self.clone());
        }
        let index = self.index(bucket_mask);
        let child = &children_slice(&self.children)[index];
        let new_child = child.minus(key, shift(hash), value);
        match new_child {
            Some(new_child) if Arc::ptr_eq(child, &new_child) => Some(self.clone()),
            None => Some(self.with_children(
                self.mask & !bucket_mask,
                delete_child(&self.children, index),
            )),
            Some(new_child) => {
                Some(self.with_children(self.mask, replace_child(&self.children, index, new_child)))
            }
        }
    }
    // port: HamtPMap#reconcile(HamtPMap, HamtPMap, Reconciler)
    fn reconcile<const KEEP_UNMATCHED: bool>(
        t1: Tree<K, V>,
        t2: Tree<K, V>,
        joiner: &mut impl FnMut(&K, Option<&V>, Option<&V>) -> Option<V>,
    ) -> Tree<K, V> {
        if same_tree(&t1, &t2) {
            return t1;
        }
        let (mut t1, mut t2) = match (t1, t2) {
            (None, Some(node)) | (Some(node), None) if KEEP_UNMATCHED => return Some(node),
            (None, Some(t2)) => {
                let value = joiner(t2.key.as_ref().unwrap(), None, t2.value.as_ref());
                let slice = children_slice(&t2.children);
                let children = if slice.is_empty() {
                    None
                } else {
                    Some(
                        slice
                            .iter()
                            .map(|c| {
                                Self::reconcile::<KEEP_UNMATCHED>(None, Some(c.clone()), joiner)
                                    .unwrap()
                            })
                            .collect::<Arc<[_]>>(),
                    )
                };
                return match value {
                    Some(value) => Some(Self::new(
                        t2.key.clone(),
                        t2.hash,
                        Some(value),
                        t2.mask,
                        children,
                    )),
                    None => Self::delete_root(t2.mask, &children),
                };
            }
            (Some(t1), None) => {
                let value = joiner(t1.key.as_ref().unwrap(), t1.value.as_ref(), None);
                let slice = children_slice(&t1.children);
                let children = if slice.is_empty() {
                    None
                } else {
                    Some(
                        slice
                            .iter()
                            .map(|c| {
                                Self::reconcile::<KEEP_UNMATCHED>(Some(c.clone()), None, joiner)
                                    .unwrap()
                            })
                            .collect::<Arc<[_]>>(),
                    )
                };
                return match value {
                    Some(value) => Some(Self::new(
                        t1.key.clone(),
                        t1.hash,
                        Some(value),
                        t1.mask,
                        children,
                    )),
                    None => Self::delete_root(t1.mask, &children),
                };
            }
            (Some(t1), Some(t2)) => (t1, t2),
            _ => unreachable!(),
        };
        let mut same_children_as1 = true;
        let mut same_children_as2 = true;
        let hash_cmp = compare_unsigned(t1.hash, t2.hash);
        let mut key = t1.key.clone();
        let mut hash = t1.hash;
        if hash_cmp < 0 {
            t2 = t2.vacate_root();
            same_children_as2 = false;
        } else if hash_cmp > 0 {
            t1 = t1.vacate_root();
            same_children_as1 = false;
            key = t2.key.clone();
            hash = t2.hash;
        } else if t1.key != t2.key {
            let key = t1.key.as_ref().unwrap();
            // If the left key is absent from a chain of colliding hashes, every right
            // entry belongs below it. A union must retain the last entry in that chain.
            t2 = if KEEP_UNMATCHED && t2.get(key, t1.hash).is_none() {
                t2.vacate_root()
            } else {
                t2.pivot(key, t1.hash)
            };
            same_children_as2 = false;
        }
        let new_value = if t1.value == t2.value {
            t1.value.clone()
        } else {
            joiner(
                t1.key.as_ref().or(t2.key.as_ref()).unwrap(),
                t1.value.as_ref(),
                t2.value.as_ref(),
            )
        };
        let mut new_mask = t1.mask | t2.mask;
        same_children_as1 &= new_mask == t1.mask;
        same_children_as2 &= new_mask == t2.mask;
        let mut new_children = Vec::with_capacity(new_mask.count_ones() as usize);
        let mut mask = new_mask;
        while mask != 0 {
            let child_bit = mask.isolate_lowest_one();
            mask &= !child_bit;
            let child1 = t1.get_child(child_bit);
            let child2 = t2.get_child(child_bit);
            let child = Self::reconcile::<KEEP_UNMATCHED>(child1.cloned(), child2.cloned(), joiner);
            same_children_as1 &= same_tree_ref(child.as_ref(), child1);
            same_children_as2 &= same_tree_ref(child.as_ref(), child2);
            if let Some(child) = child {
                new_children.push(child);
            } else {
                new_mask &= !child_bit;
            }
        }
        if same_children_as1 && t1.value == new_value {
            Some(t1)
        } else if same_children_as2 && t2.value == new_value {
            Some(t2)
        } else if new_value.is_none() {
            Self::delete_root(new_mask, &children_from_vec(new_children))
        } else {
            Some(Self::new(
                key,
                hash,
                new_value,
                new_mask,
                children_from_vec(new_children),
            ))
        }
    }
    // port: HamtPMap#equivalent(HamtPMap, HamtPMap, BiPredicate)
    // Rust-only: the trees are borrowed (Java passes references; no reference counting).
    fn equivalent(
        t1: Option<&Arc<Self>>,
        t2: Option<&Arc<Self>>,
        equivalence: &mut impl FnMut(&V, &V) -> bool,
    ) -> bool {
        if same_tree_ref(t1, t2) {
            return true;
        }
        let (Some(t1), Some(mut t2)) = (t1, t2) else {
            return false;
        };
        let pivoted;
        if t1.hash != t2.hash {
            return false;
        } else if t1.key != t2.key {
            pivoted = t2.pivot(t1.key.as_ref().unwrap(), t1.hash);
            t2 = &pivoted;
            if t2.value.is_none() {
                return false;
            }
        }
        if !equivalence(t1.value.as_ref().unwrap(), t2.value.as_ref().unwrap()) {
            return false;
        }
        let mut mask = t1.mask | t2.mask;
        while mask != 0 {
            let child_bit = mask.isolate_lowest_one();
            mask &= !child_bit;
            if !Self::equivalent(
                t1.get_child(child_bit),
                t2.get_child(child_bit),
                equivalence,
            ) {
                return false;
            }
        }
        true
    }
    // port: HamtPMap#index
    fn index(&self, bit: u32) -> usize {
        (self.mask & (bit - 1)).count_ones() as usize
    }
    // port: HamtPMap#getChild
    // Rust-only: borrows the child (callers clone it where they keep it).
    fn get_child(&self, bit: u32) -> Option<&Arc<Self>> {
        if self.mask & bit != 0 {
            Some(&children_slice(&self.children)[self.index(bit)])
        } else {
            None
        }
    }
    // port: HamtPMap#pivot(K, int)
    fn pivot(self: &Arc<Self>, key: &K, hash: u32) -> Arc<Self> {
        self.pivot_recursive(key, hash, None, &mut None)
    }
    // port: HamtPMap#pivot(K, int, HamtPMap, V[])
    fn pivot_recursive(
        self: &Arc<Self>,
        key: &K,
        hash: u32,
        parent: Option<&Self>,
        result: &mut Option<V>,
    ) -> Arc<Self> {
        let mut new_mask = self.mask;
        let mut new_children = self.children.clone();
        if hash == self.hash && self.key.as_ref() == Some(key) {
            *result = self.value.clone();
        } else {
            let search_bucket = bucket(hash);
            let replacement_bucket = bucket(self.hash);
            if search_bucket == replacement_bucket {
                let bucket_mask = 1 << search_bucket;
                if self.mask & bucket_mask != 0 {
                    let index = self.index(bucket_mask);
                    let child = &children_slice(&new_children)[index];
                    let new_child = child.pivot_recursive(key, shift(hash), Some(self), result);
                    new_children = replace_child(&new_children, index, new_child);
                }
            } else {
                let search_mask = 1 << search_bucket;
                if self.mask & search_mask != 0 {
                    let index = self.index(search_mask);
                    let child = &children_slice(&new_children)[index];
                    let new_child = child.minus(key, shift(hash), result);
                    if let Some(new_child) = new_child {
                        new_children = replace_child(&new_children, index, new_child);
                    } else {
                        new_children = delete_child(&new_children, index);
                        new_mask &= !search_mask;
                    }
                }
                let replacement_mask = 1 << replacement_bucket;
                let index = (new_mask & (replacement_mask - 1)).count_ones() as usize;
                if self.mask & replacement_mask != 0 {
                    let child = &children_slice(&new_children)[index];
                    let new_child = child.plus(
                        self.key.clone().unwrap(),
                        shift(self.hash),
                        self.value.clone().unwrap(),
                    );
                    new_children = replace_child(&new_children, index, new_child);
                } else {
                    new_children = insert_child(
                        &new_children,
                        index,
                        Self::new(
                            self.key.clone(),
                            shift(self.hash),
                            self.value.clone(),
                            0,
                            empty_children(),
                        ),
                    );
                    new_mask |= replacement_mask;
                }
            }
        }
        if let Some(parent) = parent {
            Self::new(
                parent.key.clone(),
                shift(parent.hash),
                parent.value.clone(),
                new_mask,
                new_children,
            )
        } else {
            Self::new(
                Some(key.clone()),
                hash,
                result.clone(),
                new_mask,
                new_children,
            )
        }
    }
    // port: HamtPMap#vacateRoot
    fn vacate_root(&self) -> Arc<Self> {
        let bucket_mask = 1 << bucket(self.hash);
        let index = self.index(bucket_mask);
        if self.mask & bucket_mask != 0 {
            let child = children_slice(&self.children)[index].plus(
                self.key.clone().unwrap(),
                shift(self.hash),
                self.value.clone().unwrap(),
            );
            return Self::new(
                None,
                0,
                None,
                self.mask,
                replace_child(&self.children, index, child),
            );
        }
        let child = Self::new(
            self.key.clone(),
            shift(self.hash),
            self.value.clone(),
            0,
            empty_children(),
        );
        Self::new(
            None,
            0,
            None,
            self.mask | bucket_mask,
            insert_child(&self.children, index, child),
        )
    }
    // port: HamtPMap#withChildren
    fn with_children(self: &Arc<Self>, mask: u32, children: Children<K, V>) -> Arc<Self> {
        if mask == self.mask && same_children(&children, &self.children) {
            self.clone()
        } else {
            Self::new(
                self.key.clone(),
                self.hash,
                self.value.clone(),
                mask,
                children,
            )
        }
    }
    // port: HamtPMap#deleteRoot
    fn delete_root(mask: u32, children: &Children<K, V>) -> Tree<K, V> {
        if mask == 0 {
            return None;
        }
        let child = &children_slice(children)[0];
        let new_hash = unshift(child.hash, mask.trailing_zeros());
        let new_child = Self::delete_root(child.mask, &child.children);
        match new_child {
            None => Some(Self::new(
                child.key.clone(),
                new_hash,
                child.value.clone(),
                mask & !mask.isolate_lowest_one(),
                delete_child(children, 0),
            )),
            Some(new_child) => Some(Self::new(
                child.key.clone(),
                new_hash,
                child.value.clone(),
                mask,
                replace_child(children, 0, new_child),
            )),
        }
    }
}
// Rust-only (performance divergence) in the three functions below: the new array is collected
// in one allocation from the children it keeps, instead of copying all children into a list
// (a reference count for each) and then changing the list; the result is the same array.
// port: HamtPMap#insertChild
fn insert_child<K, V>(
    children: &Children<K, V>,
    index: usize,
    child: Arc<HamtNode<K, V>>,
) -> Children<K, V> {
    let slice = children_slice(children);
    Some(
        slice[..index]
            .iter()
            .cloned()
            .chain(std::iter::once(child))
            .chain(slice[index..].iter().cloned())
            .collect(),
    )
}
// port: HamtPMap#replaceChild
fn replace_child<K, V>(
    children: &Children<K, V>,
    index: usize,
    child: Arc<HamtNode<K, V>>,
) -> Children<K, V> {
    let slice = children_slice(children);
    Some(
        slice[..index]
            .iter()
            .cloned()
            .chain(std::iter::once(child))
            .chain(slice[index + 1..].iter().cloned())
            .collect(),
    )
}
// port: HamtPMap#deleteChild
fn delete_child<K, V>(children: &Children<K, V>, index: usize) -> Children<K, V> {
    let slice = children_slice(children);
    if slice.len() == 1 {
        return empty_children();
    }
    Some(
        slice[..index]
            .iter()
            .chain(&slice[index + 1..])
            .cloned()
            .collect(),
    )
}
struct Iter<'a, K, V> {
    queue: VecDeque<&'a HamtNode<K, V>>,
}
impl<'a, K, V> Iter<'a, K, V> {
    // port: HamtPMap.Iter#Iter
    fn new(map: Option<&'a HamtNode<K, V>>) -> Self {
        let mut queue = VecDeque::new();
        if let Some(map) = map {
            queue.push_back(map);
        }
        Self { queue }
    }
    // port: HamtPMap.Iter#hasNext
    fn has_next(&self) -> bool {
        !self.queue.is_empty()
    }
    // port: HamtPMap.Iter#remove
    #[allow(dead_code)]
    fn remove(&mut self) {
        panic!("UnsupportedOperationException");
    }
}
impl<'a, K, V> Iterator for Iter<'a, K, V> {
    type Item = &'a HamtNode<K, V>;
    // port: HamtPMap.Iter#next
    fn next(&mut self) -> Option<Self::Item> {
        if !self.has_next() {
            return None;
        }
        let top = self.queue.pop_front().unwrap();
        for c in children_slice(&top.children).iter().rev() {
            self.queue.push_back(c);
        }
        Some(top)
    }
}
impl<K: Display, V: Display> HamtNode<K, V> {
    // port: HamtPMap#appendTo
    fn append_to(&self, sb: &mut String) {
        if sb.len() > 1 {
            sb.push_str(", ");
        }
        sb.push_str(&format!(
            "{}: {}",
            self.key.as_ref().unwrap(),
            self.value.as_ref().unwrap()
        ));
        for child in children_slice(&self.children).iter() {
            child.append_to(sb);
        }
    }
}
impl<K: Clone + PartialEq + JavaHashCode + Display, V: Clone + PartialEq + Display> HamtNode<K, V> {
    // port: HamtPMap#assertCorrectStructure
    fn assert_correct_structure(&self) {
        let key = self.key.as_ref().unwrap();
        let hash = hash(key);
        for child in children_slice(&self.children).iter() {
            let child_key = child.key.as_ref().unwrap();
            let child_hash = crate::hamt_pmap::hash(child_key);
            if compare_unsigned(child_hash, hash) < 0 {
                let mut sb = "{".to_string();
                self.append_to(&mut sb);
                sb.push('}');
                panic!(
                    "Invalid map has decreasing hash {child_key}({child_hash:x}) beneath {key}({hash:x}: {sb}"
                );
            }
            child.assert_correct_structure();
        }
    }
}
impl<K: Display, V: Display> Display for HamtPMap<K, V> {
    // port: HamtPMap#toString
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut sb = "{".to_string();
        if let Some(root) = &self.root {
            root.append_to(&mut sb);
        }
        sb.push('}');
        f.write_str(&sb)
    }
}
impl<K, V> PartialEq for HamtPMap<K, V> {
    // port: Object#equals
    // HamtPMap inherits identity equality; clones preserve the root identity.
    fn eq(&self, other: &Self) -> bool {
        same_tree(&self.root, &other.root)
    }
}

#[cfg(test)]
mod cow_tests {
    use super::*;

    #[derive(Clone, Debug, PartialEq, Eq)]
    struct CollidingKey {
        id: i32,
        hash: i32,
    }
    impl JavaHashCode for CollidingKey {
        fn hash_code(&self) -> i32 {
            self.hash
        }
    }

    #[test]
    fn cow_plus_minus_matches_persistent_and_preserves_shared_snapshots() {
        let mut cow = HamtPMap::<i32, i32>::empty();
        let mut persistent = HamtPMap::<i32, i32>::empty();
        let mut snapshots = Vec::new();

        for i in 0..200 {
            let key = (i * 37) % 97;
            let val = i * 3 + 1;
            if i % 13 == 0 {
                snapshots.push((cow.clone(), persistent.clone()));
            }
            cow = cow.into_plus(key, val);
            persistent = persistent.plus(key, val);
            cow.assert_invariants();
            assert!(cow.equivalent(&persistent, |a, b| a == b));
        }

        // Verify updating existing key in uniquely-owned map reuses the root allocation.
        let root_before = cow.root.as_ref().map(Arc::as_ptr);
        let root_key = cow.root.as_ref().unwrap().key.unwrap();
        cow = cow.into_plus(root_key, 999_999);
        persistent = persistent.plus(root_key, 999_999);
        assert_eq!(cow.root.as_ref().map(Arc::as_ptr), root_before);
        assert!(cow.equivalent(&persistent, |a, b| a == b));

        for i in 0..120 {
            let key = (i * 29) % 97;
            if i % 17 == 0 {
                snapshots.push((cow.clone(), persistent.clone()));
            }
            cow = cow.into_minus(&key);
            persistent = persistent.minus(&key);
            cow.assert_invariants();
            assert!(cow.equivalent(&persistent, |a, b| a == b));
        }

        // Shared snapshots must remain completely unmodified.
        for (snap_cow, snap_pers) in &snapshots {
            snap_cow.assert_invariants();
            assert!(snap_cow.equivalent(snap_pers, |a, b| a == b));
        }
    }

    #[test]
    fn cow_handles_hash_collisions() {
        let mut cow = HamtPMap::<CollidingKey, i32>::empty();
        let mut persistent = HamtPMap::<CollidingKey, i32>::empty();
        let hashes = [0, 1, -1, 0x1234_5678, 0x1234_5679];
        for i in 0..60 {
            let k = CollidingKey {
                id: i % 15,
                hash: hashes[(i as usize) % hashes.len()],
            };
            let v = i * 10;
            let snap = if i % 7 == 0 {
                Some((cow.clone(), persistent.clone()))
            } else {
                None
            };
            cow = cow.into_plus(k.clone(), v);
            persistent = persistent.plus(k, v);
            cow.assert_invariants();
            assert!(cow.equivalent(&persistent, |a, b| a == b));
            if let Some((sc, sp)) = snap {
                assert!(sc.equivalent(&sp, |a, b| a == b));
            }
        }
        for i in 0..30 {
            let k = CollidingKey {
                id: i % 15,
                hash: hashes[(i as usize) % hashes.len()],
            };
            cow = cow.into_minus(&k);
            persistent = persistent.minus(&k);
            cow.assert_invariants();
            assert!(cow.equivalent(&persistent, |a, b| a == b));
        }
    }

    #[test]
    fn cow_upsert_mutates_nested_map_in_place() {
        let mut outer = HamtPMap::<i32, HamtPMap<i32, i32>>::empty();
        outer.upsert_in_place(1, |slots| {
            let mut inner = slots.unwrap_or_else(HamtPMap::empty);
            let changed = inner.plus_in_place(10, 100);
            (inner, changed)
        });
        let outer_root_ptr = outer.root.as_ref().map(Arc::as_ptr);
        let inner_root_ptr = outer.get(&1).unwrap().root.as_ref().map(Arc::as_ptr);

        // Updating existing inner key via upsert_in_place should reuse BOTH outer and inner roots!
        let changed = outer.upsert_in_place(1, |slots| {
            let mut inner = slots.unwrap_or_else(HamtPMap::empty);
            let changed = inner.plus_ref_in_place(&10, 200);
            (inner, changed)
        });
        assert!(changed);
        assert_eq!(outer.root.as_ref().map(Arc::as_ptr), outer_root_ptr);
        assert_eq!(
            outer.get(&1).unwrap().root.as_ref().map(Arc::as_ptr),
            inner_root_ptr
        );
        assert_eq!(outer.get(&1).unwrap().get(&10), Some(&200));

        // Cloning outer forces COW path-copying without modifying the snapshot.
        let snap = outer.clone();
        outer.upsert_in_place(1, |slots| {
            let mut inner = slots.unwrap_or_else(HamtPMap::empty);
            let changed = inner.plus_ref_in_place(&10, 300);
            (inner, changed)
        });
        assert_eq!(snap.get(&1).unwrap().get(&10), Some(&200));
        assert_eq!(outer.get(&1).unwrap().get(&10), Some(&300));
    }
}
