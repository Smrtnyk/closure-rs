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

//! Rust-only, not in Java (crates/DESIGN.md, "Performance divergences"): tells whether a run leaves
//! the files of its sources alone. Java reads what a source map quotes of the sources before it
//! writes any output; `Compiler::set_sources_stay_unchanged` allows reading it afterwards.

use closure_jscomp::source_file::SourceFile;
use std::{fs, path::Path, sync::Arc};

/// Whether each of `sources` gives the same text however often it is read, as long as this run
/// writes no other files than `outputs` and its standard streams: all are regular files, or in
/// memory, and none of them is written, whatever name it has as an output. Empty names stand for no
/// output. False if in doubt.
pub(crate) fn stay_unchanged(sources: &[Arc<SourceFile>], outputs: &[String]) -> bool {
    let mut written = Vec::new();
    for output in outputs.iter().filter(|output| !output.is_empty()) {
        let path = Path::new(output);
        if let Some(identity) = identity(path) {
            written.push(identity);
        } else if path
            .components()
            .any(|c| c == std::path::Component::ParentDir)
        {
            // It may lead to a source once the directories before the `..` are made.
            return false;
        }
        // Any other file that is not there yet is no source.
    }
    let Some(streams) = standard_streams() else {
        return false;
    };
    written.extend(streams);
    sources.iter().all(|source| {
        source.can_be_read_again()
            && source.file_read().is_none_or(|path| {
                identity(path).is_some_and(|identity| !written.contains(&identity))
            })
    })
}

/// The identity of the file that `path` leads to, `None` if there is none.
fn identity(path: &Path) -> Option<Identity> {
    fs::metadata(path)
        .ok()
        .map(|metadata| of_metadata(&metadata))
}

/// What all names of a file, links included, have in common.
#[cfg(unix)]
type Identity = (u64, u64);
#[cfg(unix)]
fn of_metadata(metadata: &fs::Metadata) -> Identity {
    use std::os::unix::fs::MetadataExt;
    (metadata.dev(), metadata.ino())
}
/// Where files have no number that is known here, different files may share this too: that only
/// means more doubt.
#[cfg(not(unix))]
type Identity = (
    u64,
    Option<std::time::SystemTime>,
    Option<std::time::SystemTime>,
);
#[cfg(not(unix))]
fn of_metadata(metadata: &fs::Metadata) -> Identity {
    (
        metadata.len(),
        metadata.modified().ok(),
        metadata.created().ok(),
    )
}

/// The files behind the standard output and error streams, `None` if they cannot be known.
fn standard_streams() -> Option<Vec<Identity>> {
    let (out, err) = (std::io::stdout(), std::io::stderr());
    #[cfg(unix)]
    let streams = {
        use std::os::fd::AsFd;
        [
            out.as_fd().try_clone_to_owned().ok()?,
            err.as_fd().try_clone_to_owned().ok()?,
        ]
    };
    #[cfg(windows)]
    let streams = {
        use std::os::windows::io::AsHandle;
        [
            out.as_handle().try_clone_to_owned().ok()?,
            err.as_handle().try_clone_to_owned().ok()?,
        ]
    };
    // A stream without metadata is no file (a console).
    let metadata = streams.map(|stream| fs::File::from(stream).metadata().ok());
    Some(metadata.iter().flatten().map(of_metadata).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_output_that_is_a_source_is_recognized_under_every_name() {
        let dir = std::env::temp_dir().join(format!("closure-rs-unchanged-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("sub")).unwrap();
        let path = |name: &str| dir.join(name).to_string_lossy().into_owned();
        for name in ["a.js", "b.js", "other.js"] {
            fs::write(path(name), "var a;").unwrap();
        }
        let sources: Vec<_> = ["a.js", "b.js"]
            .map(|name| Arc::new(SourceFile::from_file(&path(name))))
            .into();
        let spares = |outputs: &[&str]| {
            let outputs: Vec<String> = outputs.iter().map(|name| path(name)).collect();
            stay_unchanged(&sources, &outputs)
        };
        assert!(stay_unchanged(&sources, &[String::new()]));
        assert!(spares(&["out.js", "out.js.map", "new/out.js"]));
        #[cfg(unix)]
        assert!(spares(&["other.js"]));
        assert!(!spares(&["out.js", "b.js"]));
        assert!(!spares(&["./sub/../a.js"]));
        // There is no directory `new` yet.
        assert!(!spares(&["new/../a.js"]));
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(path("a.js"), path("link.js")).unwrap();
            std::os::unix::fs::symlink(&dir, path("dir")).unwrap();
            assert!(!spares(&["link.js"]));
            assert!(!spares(&["dir/b.js"]));
            assert!(spares(&["dir/out.js"]));
            let linked = [Arc::new(SourceFile::from_file(&path("link.js")))];
            assert!(!stay_unchanged(&linked, &[path("a.js")]));
            assert!(stay_unchanged(&linked, &[path("b.js")]));
        }
        fs::hard_link(path("b.js"), path("hard.js")).unwrap();
        assert!(!spares(&["hard.js"]));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_source_that_is_no_regular_file_may_change() {
        let in_memory = Arc::new(SourceFile::from_code("a.js", "var a;"));
        assert!(stay_unchanged(
            std::slice::from_ref(&in_memory),
            &["a.js".into()]
        ));
        for name in ["/dev/stdin", "/dev/null", "no-such-file.js"] {
            let sources = [in_memory.clone(), Arc::new(SourceFile::from_file(name))];
            assert!(!stay_unchanged(&sources, &[]), "{name}");
        }
    }
}
