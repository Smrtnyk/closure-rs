/*
 * Copyright 2026 The Closure Compiler Authors.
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
// Ported from Closure Compiler (https://github.com/google/closure-compiler), commit 256ac6a:
//   test/com/google/javascript/jscomp/ijs/IjsManifestTest.java.

use closure_jscomp::ijs::ijs_manifest::IjsManifest;
use std::io::Cursor;

fn parse_manifest(content: &str) -> IjsManifest {
    IjsManifest::parse(Cursor::new(content.as_bytes())).unwrap()
}

// port: IjsManifestTest#testFromFile_parsesManifestAndIgnoresHeadersAndBlankLines
#[test]
fn test_from_file_parses_manifest_and_ignores_headers_and_blank_lines() {
    let dir = std::env::temp_dir().join(format!(
        "closure_rs_ijs_manifest_test_{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let manifest_path = dir.join("manifest.pmf");
    std::fs::write(
        &manifest_path,
        concat!(
            "{externs}\n",
            "ext.js\n",
            "\n",
            "[weak]\n",
            "weak.js\n",
            "\n",
            "<main>\n",
            "pkg/used.js\n",
        ),
    )
    .unwrap();

    let manifest = IjsManifest::from_file(&manifest_path).unwrap();
    let _ = std::fs::remove_dir_all(&dir);

    assert!(manifest.allows_ijs_path("ext.js.i.js"));
    assert!(manifest.allows_ijs_path("weak.js.i.js"));
    assert!(manifest.allows_ijs_path("pkg/used.js.i.js"));
    assert!(!manifest.allows_ijs_path("pkg/unused.js.i.js"));
    assert!(!manifest.allows_ijs_path("{externs}.i.js"));
    assert!(!manifest.allows_ijs_path("[weak].i.js"));
    assert!(!manifest.allows_ijs_path("<main>.i.js"));
}

// port: IjsManifestTest#testAllowsIjsPath_preservesNonIjsFilenamesForDownstreamValidation
#[test]
fn test_allows_ijs_path_preserves_non_ijs_filenames_for_downstream_validation() {
    let manifest = parse_manifest("<main>\npkg/used.js\n");

    assert!(manifest.allows_ijs_path("pkg/not_ijs.js"));
    assert!(manifest.allows_ijs_path("unlisted_no_extension"));
}

// port: IjsManifestTest#testAllowsIjsPath_normalizesIjsOutDirectory
#[test]
fn test_allows_ijs_path_normalizes_ijs_out_directory() {
    let manifest = parse_manifest(concat!(
        "<main>\n",
        "dir/root_tree.js\n",
        "pkg_a/dir/tree.js\n",
        "pkg_a/outer_ijs_out/inner/file.js\n",
    ));

    assert!(manifest.allows_ijs_path("dir_ijs_out/root_tree.js.i.js"));
    assert!(manifest.allows_ijs_path("pkg_a/dir_ijs_out/tree.js.i.js"));
    assert!(manifest.allows_ijs_path("pkg_a/outer_ijs_out/inner_ijs_out/file.js.i.js"));
    assert!(!manifest.allows_ijs_path("pkg_a/dir_ijs_out/unlisted.js.i.js"));
}

// port: IjsManifestTest#testAllowsIjsPath_matchesConcatenatedDirectories
#[test]
fn test_allows_ijs_path_matches_concatenated_directories() {
    let manifest = parse_manifest(concat!(
        "<main>\n",
        "root_gen/file.js\n",
        "pkg_a/concat_dir/nested/generated.js\n",
    ));

    assert!(manifest.allows_ijs_path("root_gen.i.js"));
    assert!(manifest.allows_ijs_path("pkg_a/concat_dir.i.js"));
    assert!(manifest.allows_ijs_path("pkg_a/concat_dir/nested.i.js"));
    assert!(!manifest.allows_ijs_path("pkg_a/other_dir.i.js"));
}

// port: IjsManifestTest#testAllowsIjsPath_matchesCrossPackageSubpathsWithoutCollidingOnBasenames
#[test]
fn test_allows_ijs_path_matches_cross_package_subpaths_without_colliding_on_basenames() {
    let manifest = parse_manifest(concat!(
        "<main>\n",
        "top_level.js\n",
        "pkg_b/cross.js\n",
        "pkg_c/sub/gen_dir/nested.js\n",
    ));

    assert!(manifest.allows_ijs_path("pkg_a/pkg_b/cross.js.i.js"));
    assert!(manifest.allows_ijs_path("outer/pkg_a/pkg_b/cross.js.i.js"));
    assert!(manifest.allows_ijs_path("pkg_a/pkg_c/sub/gen_dir.i.js"));
    assert!(manifest.allows_ijs_path("pkg_a/pkg_c/sub_ijs_out/gen_dir/nested.js.i.js"));
    // Single-segment stripping should not match bare root-level filenames.
    assert!(!manifest.allows_ijs_path("pkg_a/top_level.js.i.js"));
    assert!(!manifest.allows_ijs_path("pkg_a/pkg_b/other.js.i.js"));
}

// port: IjsManifestTest#testAllowsIjsPath_preservesTruncatedFilenamesAndDirectories
#[test]
fn test_allows_ijs_path_preserves_truncated_filenames_and_directories() {
    let manifest = parse_manifest("<main>\npkg_a/used.js\n");

    assert!(manifest.allows_ijs_path("transpiled_filename_too_long_1234.js.i.js"));
    assert!(manifest.allows_ijs_path("pkg_a/transpiled_filename_too_long_1234.js.i.js"));
    assert!(
        manifest.allows_ijs_path("pkg_a/transpiled_filename_too_long_5678_ijs_out/nested.js.i.js")
    );
    assert!(!manifest.allows_ijs_path("pkg_a/not_transpiled_filename_too_long_1234.js.i.js"));
}

// port: IjsManifestTest#testParse_emptyAndHeaderOnlyManifestsRejectAllIjsInputs
#[test]
fn test_parse_empty_and_header_only_manifests_reject_all_ijs_inputs() {
    let empty_manifest = parse_manifest("");

    assert!(!empty_manifest.allows_ijs_path("ext.js.i.js"));
    assert!(!empty_manifest.allows_ijs_path("pkg/used.js.i.js"));

    let header_only_manifest = parse_manifest(concat!("{externs}\n", "\n", "[weak]\n", "<main>\n"));

    assert!(!header_only_manifest.allows_ijs_path("ext.js.i.js"));
    assert!(!header_only_manifest.allows_ijs_path("pkg/used.js.i.js"));
    assert!(!header_only_manifest.allows_ijs_path("{externs}.i.js"));
    assert!(!header_only_manifest.allows_ijs_path("[weak].i.js"));
    assert!(!header_only_manifest.allows_ijs_path("<main>.i.js"));
}

// port: IjsManifestTest#testAllowsIjsPath_isolatesSameBasenameAcrossMultiSegmentPackages
#[test]
fn test_allows_ijs_path_isolates_same_basename_across_multi_segment_packages() {
    let manifest = parse_manifest("<main>\npkg_a/foo.js\n");

    assert!(manifest.allows_ijs_path("pkg_a/foo.js.i.js"));
    assert!(manifest.allows_ijs_path("pkg_x/pkg_a/foo.js.i.js"));
    assert!(!manifest.allows_ijs_path("pkg_b/foo.js.i.js"));
    assert!(!manifest.allows_ijs_path("pkg_a/sub/foo.js.i.js"));
}

// port: IjsManifestTest#testAllowsIjsPath_collectsSharedMultiLevelAncestorDirectories
#[test]
fn test_allows_ijs_path_collects_shared_multi_level_ancestor_directories() {
    let manifest = parse_manifest(concat!("<main>\n", "a/b/c/one.js\n", "a/b/c/two.js\n"));

    assert!(manifest.allows_ijs_path("a.i.js"));
    assert!(manifest.allows_ijs_path("a/b.i.js"));
    assert!(manifest.allows_ijs_path("a/b/c.i.js"));
    assert!(manifest.allows_ijs_path("a/b/c/one.js.i.js"));
    assert!(manifest.allows_ijs_path("a/b/c/two.js.i.js"));
    assert!(!manifest.allows_ijs_path("a/other.i.js"));
    assert!(!manifest.allows_ijs_path("a/b/other.i.js"));
    assert!(!manifest.allows_ijs_path("a/b/c/other.js.i.js"));
}

// port: IjsManifestTest#testAllowsIjsPath_rejectsDegeneratePathBoundaries
#[test]
fn test_allows_ijs_path_rejects_degenerate_path_boundaries() {
    let manifest = parse_manifest("<main>\npkg/foo/nested.js\n");

    assert!(!manifest.allows_ijs_path(".i.js"));
    assert!(!manifest.allows_ijs_path("pkg/.i.js"));
    assert!(!manifest.allows_ijs_path("pkg/foo_ijs_out.i.js"));
}
