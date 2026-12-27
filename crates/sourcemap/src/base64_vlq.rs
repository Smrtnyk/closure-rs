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
// Ported from Closure Compiler (https://github.com/google/closure-compiler), commit 9e36fe5:
//   src/com/google/debugging/sourcemap/Base64VLQ.java.

use crate::base64::Base64;
pub trait CharIterator {
    // port: Base64VLQ.CharIterator#hasNext
    fn has_next(&self) -> bool;
    // port: Base64VLQ.CharIterator#next
    fn next(&mut self) -> u16;
}
pub struct Base64VLQ;
impl Base64VLQ {
    const VLQ_BASE_SHIFT: u32 = 5;
    const VLQ_BASE: i32 = 1 << Self::VLQ_BASE_SHIFT;
    const VLQ_BASE_MASK: i32 = Self::VLQ_BASE - 1;
    const VLQ_CONTINUATION_BIT: i32 = Self::VLQ_BASE;

    // port: Base64VLQ#Base64VLQ
    #[allow(dead_code)]
    fn new() -> Self {
        Self
    }

    // port: Base64VLQ#toVLQSigned
    #[inline(always)]
    fn to_vlq_signed(value: i32) -> i32 {
        if value < 0 {
            value.wrapping_neg().wrapping_shl(1).wrapping_add(1)
        } else {
            value.wrapping_shl(1).wrapping_add(0)
        }
    }
    // port: Base64VLQ#fromVLQSigned
    fn from_vlq_signed(value: i32) -> i32 {
        let negate = (value & 1) == 1;
        let value = ((value as u32) >> 1) as i32;
        if !negate {
            return value;
        }
        value.wrapping_neg() | i32::MIN
    }
    // port: Base64VLQ#encode
    pub fn encode(out: &mut dyn std::fmt::Write, value: i32) -> std::fmt::Result {
        Self::encode_to(out, value)
    }

    // A concrete writer lets the mapping generator append digits directly to its buffer.
    pub(crate) fn encode_to(
        out: &mut (impl std::fmt::Write + ?Sized),
        value: i32,
    ) -> std::fmt::Result {
        let mut value = Self::to_vlq_signed(value);
        loop {
            let mut digit = value & Self::VLQ_BASE_MASK;
            value = ((value as u32) >> Self::VLQ_BASE_SHIFT) as i32;
            if value > 0 {
                digit |= Self::VLQ_CONTINUATION_BIT;
            }
            out.write_char(char::from_u32(Base64::to_base64(digit) as u32).unwrap())?;
            if value <= 0 {
                break;
            }
        }
        Ok(())
    }
    /// Rust-only (performance divergence): branch-minimal Base64-VLQ encoder writing directly
    /// into a caller-provided stack buffer (caller guarantees at least 7 bytes at `*pos`),
    /// eliminating per-field `Vec` capacity checks during V3 segment emission.
    #[inline(always)]
    pub(crate) fn encode_into_slice(out: &mut [u8], pos: &mut usize, value: i32) {
        let mut v = Self::to_vlq_signed(value) as u32;
        let p = *pos;
        if v < 32 {
            out[p] = Base64::BASE64_MAP[v as usize];
            *pos = p + 1;
        } else if v < 1024 {
            let slot = &mut out[p..p + 2];
            slot[0] = Base64::BASE64_MAP[((v & 31) | 32) as usize];
            slot[1] = Base64::BASE64_MAP[(v >> 5) as usize];
            *pos = p + 2;
        } else if v < 32_768 {
            let slot = &mut out[p..p + 3];
            slot[0] = Base64::BASE64_MAP[((v & 31) | 32) as usize];
            slot[1] = Base64::BASE64_MAP[(((v >> 5) & 31) | 32) as usize];
            slot[2] = Base64::BASE64_MAP[(v >> 10) as usize];
            *pos = p + 3;
        } else {
            let mut len = p;
            loop {
                let mut digit = (v & 31) as usize;
                v >>= 5;
                if v > 0 {
                    digit |= 32;
                }
                out[len] = Base64::BASE64_MAP[digit];
                len += 1;
                if v == 0 {
                    break;
                }
            }
            *pos = len;
        }
    }
    // Rust-only (performance divergence): fast ASCII byte encoder for `SourceMapGeneratorV3`'s
    // internal `MappingBuffer`, avoiding per-digit UTF-8 conversion and `fmt::Result` overhead.
    #[inline]
    pub(crate) fn encode_to_bytes(out: &mut Vec<u8>, value: i32) {
        let v = Self::to_vlq_signed(value) as u32;
        if v < 32 {
            out.push(Base64::BASE64_MAP[v as usize]);
            return;
        }
        if v < 1024 {
            out.extend_from_slice(&[
                Base64::BASE64_MAP[((v & 31) | 32) as usize],
                Base64::BASE64_MAP[(v >> 5) as usize],
            ]);
            return;
        }
        let mut buf = [0u8; 7];
        let mut len = 0usize;
        Self::encode_into_slice(&mut buf, &mut len, value);
        out.extend_from_slice(&buf[..len]);
    }
    // port: Base64VLQ#decode
    pub fn decode(input: &mut dyn CharIterator) -> i32 {
        Self::decode_from(input)
    }

    // Rust-only (performance divergence): the consumer reads its concrete UTF-16 iterator
    // directly. The Java-compatible entry point above also accepts other iterators.
    pub(crate) fn decode_from(input: &mut (impl CharIterator + ?Sized)) -> i32 {
        let mut result = 0i32;
        let mut shift = 0u32;
        loop {
            let c = input.next();
            let mut digit = Base64::from_base64(c);
            let continuation = (digit & Self::VLQ_CONTINUATION_BIT) != 0;
            digit &= Self::VLQ_BASE_MASK;
            result = result.wrapping_add(digit.wrapping_shl(shift));
            shift = shift.wrapping_add(Self::VLQ_BASE_SHIFT);
            if !continuation {
                break;
            }
        }
        Self::from_vlq_signed(result)
    }

    /// Rust-only (performance divergence): `decode` reading the UTF-16 units of a string from
    /// index `*pos`, as `SourceMapConsumerV3.StringCharIterator` would (with its exception past
    /// the end), and leaving `*pos` after the value.
    #[inline]
    pub(crate) fn decode_units(units: &[u16], pos: &mut usize) -> i32 {
        let mut result = 0i32;
        let mut shift = 0u32;
        let mut i = *pos;
        loop {
            let Some(&c) = units.get(i) else {
                panic!(
                    "java.lang.StringIndexOutOfBoundsException: Index {i} out of bounds for length {}",
                    units.len()
                );
            };
            i += 1;
            let mut digit = Base64::from_base64(c);
            let continuation = (digit & Self::VLQ_CONTINUATION_BIT) != 0;
            digit &= Self::VLQ_BASE_MASK;
            result = result.wrapping_add(digit.wrapping_shl(shift));
            shift = shift.wrapping_add(Self::VLQ_BASE_SHIFT);
            if !continuation {
                break;
            }
        }
        *pos = i;
        Self::from_vlq_signed(result)
    }

    /// Rust-only (performance divergence): `decode` reading UTF-8/ASCII bytes directly from
    /// `*pos`. Returns `Err(())` on out-of-bounds or invalid Base64 bytes so the caller falls
    /// back to the exact Java UTF-16 path (preserving any Java exceptions).
    #[inline(always)]
    pub(crate) fn decode_bytes(bytes: &[u8], pos: &mut usize) -> Result<i32, ()> {
        let mut i = *pos;
        let &b0 = bytes.get(i).ok_or(())?;
        let d0 = Base64::from_base64_byte(b0);
        if d0 < 0 {
            return Err(());
        }
        i += 1;
        if (d0 & Self::VLQ_CONTINUATION_BIT) == 0 {
            *pos = i;
            return Ok(Self::from_vlq_signed(d0));
        }
        let mut result = d0 & Self::VLQ_BASE_MASK;
        let mut shift = Self::VLQ_BASE_SHIFT;
        loop {
            let &b = bytes.get(i).ok_or(())?;
            let mut digit = Base64::from_base64_byte(b);
            if digit < 0 || shift >= 35 {
                return Err(());
            }
            i += 1;
            let continuation = (digit & Self::VLQ_CONTINUATION_BIT) != 0;
            digit &= Self::VLQ_BASE_MASK;
            result = result.wrapping_add(digit.wrapping_shl(shift));
            shift = shift.wrapping_add(Self::VLQ_BASE_SHIFT);
            if !continuation {
                break;
            }
        }
        *pos = i;
        Ok(Self::from_vlq_signed(result))
    }
}
