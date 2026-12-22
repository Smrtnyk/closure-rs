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

//! Rust-only (performance divergence, crates/DESIGN.md): a limit on the address space leaves no
//! room for the stacks of helper threads. The run then goes on without them and gives the same
//! output. (What happens when some threads cannot be started: `closure_rhino::helper_threads`.)
#![cfg(target_os = "linux")]

use std::fmt::Write as _;
use std::path::Path;
use std::process::{Command, Output, Stdio};

fn run(dir: &Path, limit_kib: &str) -> Output {
    Command::new("/bin/sh")
        .args(["-c", "ulimit -v \"$0\" && exec \"$@\"", limit_kib])
        .arg(env!("CARGO_BIN_EXE_closure-rs"))
        .args(["-O", "ADVANCED", "--create_source_map", "out.map"])
        .args(["--source_map_include_content", "--js_output_file", "out.js"])
        .args((0..FILES).flat_map(|i| ["--js".to_owned(), format!("m{i}.js")]))
        .current_dir(dir)
        .env("CLOSURE_RS_PARALLEL", "force")
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

const FILES: usize = 6;

#[test]
fn a_limited_address_space_does_not_end_the_compilation() {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("limited-memory-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    // More than 200 KB together: the size from which the inputs are parsed on helper threads.
    for i in 0..FILES {
        let mut text = format!("import {{f0 as next}} from './m{}.js';\n", (i + 1) % FILES);
        for j in 0..400 {
            writeln!(
                text,
                "export function f{j}(a, b) {{ var c = a + b * {j}; return c ? c : next(a, b); }}\n\
                 window['b{i}_{j}'] = f{j};"
            )
            .unwrap();
        }
        std::fs::write(dir.join(format!("m{i}.js")), text).unwrap();
    }
    let outputs = || ["out.js", "out.map"].map(|name| std::fs::read(dir.join(name)).unwrap());
    let free = run(&dir, "unlimited");
    assert!(free.status.success(), "{free:?}");
    let expected = outputs();
    // The last two leave little beside the memory that the allocator reserves first (1 GiB): no room
    // for the usual stack of the compiler thread, or for any.
    for limit in ["700000", "900000", "1105920", "1126400"] {
        let limited = run(&dir, limit);
        assert_eq!(limited.status.code(), free.status.code(), "{limited:?}");
        assert_eq!(limited.stderr, free.stderr);
        assert!(outputs() == expected, "the output differs with {limit} KiB");
    }
    let _ = std::fs::remove_dir_all(&dir);
}
