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

//! What `java.io.File` makes of the names of output files, and which directories it creates for
//! them.

use std::{borrow::Cow, fs, io::ErrorKind, path::Path};

/// `new File(name).getPath()`: on Unix, slashes that follow another one and those at the end are
/// left out (`o/` names the file `o`). Other systems get the name as it is.
pub fn path_of(name: &str) -> Cow<'_, str> {
    if !cfg!(unix) || !(name.contains("//") || name.len() > 1 && name.ends_with('/')) {
        return Cow::Borrowed(name);
    }
    let mut path = String::with_capacity(name.len());
    for c in name.chars() {
        if c != '/' || !path.ends_with('/') {
            path.push(c);
        }
    }
    if path.len() > 1 && path.ends_with('/') {
        path.pop();
    }
    Cow::Owned(path)
}

/// `new File(path_of(name)).getParent()`.
fn parent_of(path: &str) -> Option<&str> {
    let slash = path.rfind('/')?;
    if slash == 0 {
        return (path.len() > 1).then_some("/");
    }
    Some(&path[..slash])
}

/// `new File(name).getParentFile().mkdirs()`, if there is a parent. No directory is made for a name
/// that is left again with `..`: `n/../o` needs `n`, but only the current directory is looked for.
pub fn make_parent_dirs(name: &str) {
    if cfg!(unix) {
        if let Some(parent) = parent_of(&path_of(name)) {
            make_dirs(parent);
        }
    } else if let Some(parent) = Path::new(name).parent() {
        let _ = fs::create_dir_all(parent);
    }
}

/// `new File(path).mkdirs()`: whether the last directory was made now.
fn make_dirs(path: &str) -> bool {
    if Path::new(path).exists() {
        return false;
    }
    if fs::create_dir(path).is_ok() {
        return true;
    }
    let Some(canonical) = canonical_path(path) else {
        return false;
    };
    parent_of(&canonical).is_some_and(|parent| {
        (make_dirs(parent) || Path::new(parent).exists()) && fs::create_dir(&canonical).is_ok()
    })
}

/// `new File(path).getCanonicalPath()`: links are followed as far as the path exists; in what
/// follows, `..` takes back the name before it. `None` where Java throws.
fn canonical_path(path: &str) -> Option<String> {
    let absolute = if path.starts_with('/') {
        path.to_owned()
    } else {
        format!("{}/{path}", std::env::current_dir().ok()?.to_str()?)
    };
    let mut end = absolute.len();
    let existing = loop {
        if end == 0 {
            break String::new();
        }
        match fs::canonicalize(&absolute[..end]) {
            Ok(existing) => break existing.to_str()?.to_owned(),
            Err(error)
                if matches!(
                    error.kind(),
                    ErrorKind::NotFound | ErrorKind::NotADirectory | ErrorKind::PermissionDenied
                ) =>
            {
                end = absolute[..end].rfind('/')?;
            }
            Err(_) => return None,
        }
    };
    let mut names: Vec<&str> = existing
        .split('/')
        .filter(|name| !name.is_empty())
        .collect();
    for name in absolute[end..].split('/') {
        match name {
            "" | "." => {}
            ".." => {
                names.pop();
            }
            name => names.push(name),
        }
    }
    Some(format!("/{}", names.join("/")))
}

/// Whether `path` is a name for this process's standard output (`/dev/stdout` and the like).
pub fn is_standard_output(path: &str) -> bool {
    let path = Path::new(path);
    if !cfg!(unix) || !(path.starts_with("/dev") || path.starts_with("/proc")) {
        return false;
    }
    let mut path = path.to_owned();
    // `/dev/stdout` leads to `/proc/self/fd/1` on Linux, to `/dev/fd/1` elsewhere.
    for _ in 0..8 {
        let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
            return false;
        };
        let Ok(parent) = fs::canonicalize(parent) else {
            return false;
        };
        if name == "1" {
            return parent == Path::new("/dev/fd")
                || fs::canonicalize("/proc/self/fd").is_ok_and(|own| own == parent);
        }
        let Ok(target) = fs::read_link(parent.join(name)) else {
            return false;
        };
        path = parent.join(target);
    }
    false
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn slashes_are_left_out_as_in_java() {
        for (name, path) in [
            ("", ""),
            ("o", "o"),
            ("o/", "o"),
            ("x//y/", "x/y"),
            ("//x///y//", "/x/y"),
            ("/", "/"),
            ("///", "/"),
            ("./o", "./o"),
            ("n/../o/.", "n/../o/."),
        ] {
            assert_eq!(path_of(name), path, "{name}");
        }
        for (path, parent) in [
            ("o", None),
            ("/o", Some("/")),
            ("/", None),
            ("x/y", Some("x")),
            ("./n/../o", Some("./n/..")),
        ] {
            assert_eq!(parent_of(path), parent, "{path}");
        }
    }

    #[test]
    fn directories_are_made_as_in_java() {
        let dir = std::env::temp_dir().join(format!("java-file-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let root = fs::canonicalize(&dir).unwrap();
        let root = root.to_str().unwrap();
        fs::write(format!("{root}/file"), "").unwrap();
        std::os::unix::fs::symlink("gone", format!("{root}/dead")).unwrap();
        for (name, made, not_made) in [
            ("a/b/c/o", &["a/b/c"][..], &["a/b/c/o"][..]),
            ("n/../o", &[], &["n", "o"]),
            ("n/../m/o", &["m"], &["n"]),
            ("p/./q/o", &["p/q"], &[]),
            ("file/x/o", &["file"], &["file/x"]),
            ("dead/x/o", &[], &["dead", "gone"]),
        ] {
            make_parent_dirs(&format!("{root}/{name}"));
            for path in made {
                assert!(
                    Path::new(&format!("{root}/{path}")).exists(),
                    "{name}: {path}"
                );
            }
            for path in not_made {
                assert!(
                    !Path::new(&format!("{root}/{path}")).exists(),
                    "{name}: {path}"
                );
            }
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn names_of_the_standard_output() {
        assert!(is_standard_output("/dev/stdout"));
        assert!(is_standard_output("/dev/fd/1"));
        for other in [
            "/dev/stderr",
            "/dev/null",
            "/dev/fd/2",
            "stdout",
            "1",
            "/dev/x/1",
        ] {
            assert!(!is_standard_output(other), "{other}");
        }
    }
}
