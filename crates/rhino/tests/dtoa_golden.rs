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

use closure_rhino::dtoa::d_to_a;
use closure_rhino::java_lang::double_to_string;
#[path = "support/dtoa_records.rs"]
mod dtoa_records;
use dtoa_records::{Outcome, decode, outcome};

#[test]
fn standard_golden() {
    let mut count = 0;
    for line in include_str!("data/standard.tsv").lines() {
        let fields: Vec<_> = line.split('\t').collect();
        assert_eq!(fields.len(), 3);
        let bits = u64::from_str_radix(fields[0], 16).unwrap();
        let d = f64::from_bits(bits);
        let expected = decode(fields[1]).unwrap();
        if !matches!(expected, Outcome::Infeasible(_)) {
            assert_eq!(
                outcome(d_to_a::number_to_string(d)),
                expected,
                "bits={bits:016x}"
            );
        }
        assert_eq!(double_to_string(d), fields[2], "bits={bits:016x}");
        count += 1;
    }
    assert_eq!(count, 8000);
}

#[test]
fn jdk_golden_including_all_subnormal_categories() {
    let mut count = 0;
    for line in include_str!("data/jdk.tsv").lines() {
        let (hex, expected) = line.split_once('\t').unwrap();
        let bits = u64::from_str_radix(hex, 16).unwrap();
        assert_eq!(
            double_to_string(f64::from_bits(bits)),
            expected,
            "bits={bits:016x}"
        );
        count += 1;
    }
    assert_eq!(count, 8000);
}

#[test]
fn fixed_subnormal_formatting() {
    // Subnormals whose upper 32-bit word is zero or shifts to zero in DToA.d2b,
    // verified against v20261208 Java DToA.numberToString.
    for (bits, expected) in [
        (0x000000007fffffffu64, "1.060997895e-314"),
        (0x0000000080000000u64, "1.0609978955e-314"),
        (0x0000000180000000u64, "3.1829936864e-314"),
        (0x0000010480000000u64, "5.527799035465e-312"),
    ] {
        assert_eq!(
            d_to_a::number_to_string(f64::from_bits(bits)).unwrap(),
            expected.encode_utf16().collect::<Vec<_>>(),
            "bits={bits:016x}"
        );
    }
}

// Expected strings obtained from the pinned Java harness (picked.tsv.gz); moved here from the
// removed duplicate dtoa/double_to_decimal.rs when it was replaced by java_lang::double_to_string.
#[test]
fn double_to_string_java_hand_picked_cases() {
    for (bits, expected) in [
        (0x0000000000000000u64, "0.0"),
        (0x8000000000000000u64, "-0.0"),
        (0x7ff8000000000000u64, "NaN"),
        (0x7ff0000000000000u64, "Infinity"),
        (0xfff0000000000000u64, "-Infinity"),
        (0x444b1ae4d6e2ef50u64, "1.0E21"),
        (0x3e7ad7f29abcaf48u64, "1.0E-7"),
        (0x441ac53a7e04bcdau64, "1.2345678901234568E20"),
        (0x0000000000000001u64, "4.9E-324"),
        (0x416312d000000000u64, "1.0E7"),
        (0x3f50624dd2f1a9fcu64, "0.001"),
        (0x3f1a36e2eb1c432du64, "1.0E-4"),
        (0x44c52d02c7e14af6u64, "2.0E23"),
        (0x4340000000000000u64, "9.007199254740992E15"),
        (0x0010000000000000u64, "2.2250738585072014E-308"),
        (0x7fefffffffffffffu64, "1.7976931348623157E308"),
        (0x44b52d02c7e14af6u64, "1.0E23"),
        (0x3fb999999999999au64, "0.1"),
        (0x4004000000000000u64, "2.5"),
    ] {
        assert_eq!(
            double_to_string(f64::from_bits(bits)),
            expected,
            "bits={bits:016x}"
        );
    }
}
