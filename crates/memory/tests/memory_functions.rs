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

//! The memory functions that a program linked with this crate uses give what byte loops give: for
//! every short length, for lengths around the limits of `memory.c`, at every alignment, and for
//! overlapping blocks at every distance that matters. On targets other than x86-64 Linux with musl
//! these are the functions of the system.
//!
//! The slice methods used here call them with a length unknown at compile time: `copy_from_slice`
//! `memcpy`, `copy_within` `memmove`, `fill` `memset`, `cmp` `memcmp`, and `==` `bcmp`.

use closure_memory as _;
use std::{cmp::Ordering, hint::black_box};

/// The longest short length: longer ones go through a loop.
const SHORT: usize = 130;

fn lengths() -> impl Iterator<Item = usize> {
    let around = |n: usize| n - 17..n + 18;
    (0..=2 * SHORT)
        .chain(around(512))
        .chain(around(2048))
        .chain(around(4096))
        .chain([5000, 8191, 8192, 10_007])
}

/// Bytes without a pattern.
fn bytes(count: usize, seed: u32) -> Vec<u8> {
    let mut state = seed;
    (0..count)
        .map(|_| {
            state = state.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            (state >> 16) as u8
        })
        .collect()
}

/// Copies byte by byte, in a way that no compiler makes a call of.
fn copy_bytes(memory: &mut [u8], from: usize, to: usize, n: usize) {
    let source: Vec<u8> = (from..from + n).map(|i| black_box(memory[i])).collect();
    for (i, byte) in source.into_iter().enumerate() {
        memory[to + i] = black_box(byte);
    }
}

fn assert_same(found: &[u8], expected: &[u8], what: impl Fn() -> String) {
    let same = |(a, b): (&u8, &u8)| black_box(*a) == black_box(*b);
    assert!(found.iter().zip(expected).all(same), "{}", what());
}

#[test]
fn copies() {
    for n in lengths() {
        for from in 0..17 {
            for to in [0, 1, 3, 7, 8, 13, 15, 16, 31, 33, 63] {
                let source = bytes(from + n, 1);
                let mut found = bytes(to + n + 40, 2);
                let mut expected = found.clone();
                found[to..to + n].copy_from_slice(&source[from..]);
                for i in 0..n {
                    expected[to + i] = black_box(source[from + i]);
                }
                assert_same(&found, &expected, || format!("{n} from {from} to {to}"));
            }
        }
    }
}

#[test]
fn copies_overlapping_blocks() {
    for n in lengths() {
        let distances = (0..=SHORT + 20).chain([255, 256, 1000, n.saturating_sub(1), n, n + 1]);
        for distance in distances {
            for start in [32, 37, 47] {
                for up in [false, true] {
                    let (from, to) = if up {
                        (start, start + distance)
                    } else {
                        (start + distance, start)
                    };
                    let mut found = bytes(from.max(to) + n + 40, 3);
                    let mut expected = found.clone();
                    found.copy_within(from..from + n, to);
                    copy_bytes(&mut expected, from, to, n);
                    assert_same(&found, &expected, || format!("{n} from {from} to {to}"));
                }
            }
        }
    }
}

#[test]
fn fills() {
    for n in lengths() {
        for to in 0..33 {
            for value in [0, 1, 0x7f, 0x80, 0xff] {
                let mut found = bytes(to + n + 40, 4);
                let mut expected = found.clone();
                found[to..to + n].fill(black_box(value));
                for byte in &mut expected[to..to + n] {
                    *byte = black_box(value);
                }
                assert_same(&found, &expected, || format!("{n} at {to}"));
            }
        }
    }
}

#[test]
fn compares() {
    let order = |a: &[u8], b: &[u8]| {
        let differs = |(a, b): (&u8, &u8)| black_box(*a) != black_box(*b);
        let mut pairs = a.iter().zip(b);
        pairs
            .find(|&(a, b)| differs((a, b)))
            .map_or(Ordering::Equal, |(a, b)| a.cmp(b))
    };
    for n in lengths() {
        for (left_at, right_at) in [(0, 0), (0, 1), (5, 0), (7, 9), (15, 16)] {
            let content = bytes(n, 5);
            let place = |at: usize| [bytes(at, 6), content.clone(), bytes(20, 7)].concat();
            let left = place(left_at);
            let left = &left[left_at..left_at + n];
            let mut right = place(right_at);
            let step = if n > 2 * SHORT { 61 } else { 1 };
            // Equal, one byte that differs, and another one behind it that differs the other way.
            for at in (0..n).step_by(step).map(Some).chain([None]) {
                for change in [1, 0x80, 0xff] {
                    let saved = right.clone();
                    if let Some(at) = at {
                        right[right_at + at] = right[right_at + at].wrapping_add(change);
                        right[right_at + n - 1] ^= 0x55;
                    }
                    let right_part = &right[right_at..right_at + n];
                    let expected = order(left, right_part);
                    let what = || format!("{n} at {left_at} and {right_at}, {at:?} + {change}");
                    assert_eq!(left.cmp(right_part), expected, "{}", what());
                    assert_eq!(right_part.cmp(left), expected.reverse(), "{}", what());
                    assert_eq!(left == right_part, expected.is_eq(), "{}", what());
                    right = saved;
                }
            }
        }
    }
}
