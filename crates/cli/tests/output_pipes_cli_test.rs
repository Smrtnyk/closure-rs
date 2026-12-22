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

//! Outputs that are named pipes, or links to one file. Java writes the chunks one after another,
//! and it has read what a source map quotes of the sources before the reader of an output can
//! change them.
#![cfg(unix)]

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

fn dir(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Starts `reader`, a shell script, and the compiler with `args`, and waits for both.
fn compile_beside(dir: &Path, reader: &str, args: &[&str]) {
    let reader = Command::new("/bin/sh")
        .args(["-c", reader])
        .current_dir(dir)
        .spawn()
        .unwrap();
    let compiler = Command::new(env!("CARGO_BIN_EXE_closure-rs"))
        .args(["-O", "SIMPLE"])
        .args(args)
        .current_dir(dir)
        .env("CLOSURE_RS_PARALLEL", "force")
        .stdin(Stdio::null())
        .spawn()
        .unwrap();
    let mut running = [compiler, reader];
    let deadline = Instant::now() + Duration::from_secs(60);
    while running
        .iter_mut()
        .any(|child| child.try_wait().unwrap().is_none())
    {
        if Instant::now() > deadline {
            for child in &mut running {
                let _ = child.kill();
            }
            panic!("the compiler or the reader of its output does not end");
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(
        running
            .iter_mut()
            .all(|child: &mut Child| child.wait().unwrap().success())
    );
}

fn mkfifo(dir: &Path, names: &[&str]) {
    let made = Command::new("mkfifo").args(names).current_dir(dir).status();
    assert!(made.unwrap().success());
}

const CHUNKS: [&str; 16] = [
    "--js",
    "a.js",
    "--js",
    "b.js",
    "--js",
    "c.js",
    "--chunk",
    "a:1",
    "--chunk",
    "b:1:a",
    "--chunk",
    "c:1:b",
    "--chunk_output_path_prefix",
    "./o-",
    "--create_source_map",
    "%outname%.map",
];

/// Enough code for a chunk to fill a pipe.
fn write_chunk_inputs(dir: &Path) {
    for name in ["a", "b", "c"] {
        let mut text = String::new();
        for i in 0..4000 {
            writeln!(
                text,
                "window.{name}{i} = function(x) {{ return x * {i}; }};"
            )
            .unwrap();
        }
        std::fs::write(dir.join(format!("{name}.js")), text).unwrap();
    }
}

#[test]
fn chunks_in_pipes_or_in_one_file_are_written_one_after_another() {
    let files = dir("chunk-files");
    write_chunk_inputs(&files);
    compile_beside(&files, "true", &CHUNKS);
    let expected =
        ["o-a.js", "o-b.js", "o-c.js"].map(|name| std::fs::read(files.join(name)).unwrap());

    let pipes = dir("chunk-pipes");
    write_chunk_inputs(&pipes);
    mkfifo(&pipes, &["o-a.js", "o-b.js", "o-c.js"]);
    // The reader of a chunk's pipe waits for its end before it opens the next one.
    compile_beside(
        &pipes,
        "cat o-a.js > all && cat o-b.js >> all && cat o-c.js >> all",
        &CHUNKS,
    );
    assert!(std::fs::read(pipes.join("all")).unwrap() == expected.concat());

    let links = dir("chunk-links");
    write_chunk_inputs(&links);
    for name in ["o-a.js", "o-b.js", "o-c.js"] {
        std::os::unix::fs::symlink("all", links.join(name)).unwrap();
    }
    compile_beside(&links, "true", &CHUNKS);
    assert!(std::fs::read(links.join("all")).unwrap() == expected[2]);
    for dir in [files, pipes, links] {
        let _ = std::fs::remove_dir_all(dir);
    }
}

#[test]
fn a_source_map_quotes_the_source_that_the_reader_of_the_output_replaces() {
    let dir = dir("source-behind-pipe");
    std::fs::write(dir.join("a.js"), "window.a  =  1;\n").unwrap();
    std::fs::write(dir.join("b.js"), "window.b  =  2;\n").unwrap();
    mkfifo(&dir, &["o-a.js", "o-b.js"]);
    // The source of the second chunk is replaced before the compiler can write that chunk.
    compile_beside(
        &dir,
        "cat o-a.js > a && echo '// replaced' > b.js && cat o-b.js > b",
        &[
            "--js",
            "a.js",
            "--js",
            "b.js",
            "--chunk",
            "a:1",
            "--chunk",
            "b:1:a",
            "--chunk_output_path_prefix",
            "./o-",
            "--create_source_map",
            "%outname%.map",
            "--source_map_include_content",
        ],
    );
    let map = std::fs::read_to_string(dir.join("o-b.js.map")).unwrap();
    assert!(
        map.contains(r#""sourcesContent":["window.b  =  2;\n"]"#),
        "{map}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
