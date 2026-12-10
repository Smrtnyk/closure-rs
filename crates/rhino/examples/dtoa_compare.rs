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

//! zcat standard.tsv.gz | cargo run --release -p closure-rhino --example dtoa_compare -- standard
//! Other kind: jdk.
use closure_rhino::dtoa::d_to_a;
use closure_rhino::java_lang::double_to_string;
use std::io::{self, BufRead};
#[path = "../tests/support/dtoa_records.rs"]
mod dtoa_records;
use dtoa_records::{Outcome, decode, outcome};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let kind = std::env::args().nth(1).ok_or("expected standard or jdk")?;
    if !["standard", "jdk"].contains(&kind.as_str()) {
        return Err("expected standard or jdk".into());
    }
    let (mut cases, mut doubles, mut infeasible, mut infeasible_doubles) = (0u64, 0u64, 0u64, 0u64);
    let mut exceptions = 0u64;
    let mut mismatches = [0u64; 2];
    let mut printed = 0;
    for line in io::stdin().lock().lines() {
        let line = line?;
        let fields: Vec<_> = line.split('\t').collect();
        let bits = u64::from_str_radix(fields[0], 16)?;
        let v = f64::from_bits(bits);
        cases += 1;
        let mut failed = false;
        let mut actual_description = String::new();
        if kind == "jdk" {
            if fields.len() != 2 {
                return Err("expected two jdk columns".into());
            }
            doubles += 1;
            let actual = double_to_string(v);
            failed = actual != fields[1];
            actual_description = actual;
        } else {
            if fields.len() != 3 {
                return Err("expected three standard columns".into());
            }
            let jdk = double_to_string(v);
            if jdk != fields[2] {
                mismatches[1] += 1;
                if printed < 20 {
                    eprintln!(
                        "case={cases} bits={bits:016x} double_to_string: expected={:?} actual={jdk:?}",
                        fields[2]
                    );
                    printed += 1;
                }
            }
            doubles += 1;
            let expected = decode(fields[1])?;
            if matches!(expected, Outcome::Infeasible(_)) {
                infeasible += 1;
                infeasible_doubles += 1;
            } else {
                if matches!(expected, Outcome::Exception { .. }) {
                    exceptions += 1;
                }
                let actual = outcome(d_to_a::number_to_string(v));
                failed |= actual != expected;
                if failed {
                    actual_description = format!("{actual:?}");
                }
            }
        }
        if failed {
            mismatches[0] += 1;
            if printed < 20 {
                eprintln!(
                    "case={cases} bits={bits:016x}: input={line:?} actual={actual_description}"
                );
                printed += 1;
            }
        }
    }
    if kind == "standard" {
        println!(
            "standard: doubles={doubles} cases={cases} number_to_string_mismatches={} double_to_string_mismatches={} exceptions={exceptions} infeasible={infeasible} infeasible_doubles={infeasible_doubles}",
            mismatches[0], mismatches[1]
        );
    } else {
        println!(
            "{kind}: doubles={doubles} cases={cases} mismatches={} exceptions={exceptions} infeasible={infeasible} infeasible_doubles={infeasible_doubles}",
            mismatches[0]
        );
    }
    if mismatches.iter().any(|&n| n != 0) {
        std::process::exit(1);
    }
    Ok(())
}
