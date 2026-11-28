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
// Ported from closure-rs' own Java oracle tooling: crates/sourcemap/tools/SourcemapDiffDriver.java.

mod diff_support;
// port: SourcemapDiffDriver#main (deterministic regression snapshots)
#[test]
fn java_differential_fixtures() {
    std::panic::set_hook(Box::new(|_| {}));
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    for name in [
        "golden.jsonl",
        "generator.jsonl",
        "parse.jsonl",
        "edge.jsonl",
    ] {
        let (matched, total) = diff_support::replay_file(&root.join(name), true);
        assert_eq!(matched, total, "{name}");
    }
}
