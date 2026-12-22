# Java reference build

| Item | Value |
|---|---|
| Reference | google/closure-compiler release `v20261216` @ `9e36fe5ef8694f7c950084153bdb2b38abc4cc84` = npm `google-closure-compiler@20261216.0.0` (registry tag `v20261216` in `scripts/references.tsv`, the default; fetched with `scripts/fetch_reference.sh` into `reference/closure-compiler-v20261216`) |
| Bazel | 8.0.0 (from the reference's `.bazelversion`), via bazelisk v1.29.0 (`tools/bin/bazelisk`) |
| JDK | Temurin jdk-21.0.12.1+1 (`tools/jdk-21`); Bazel builds with its hermetic remote JDK |
| Tools | `scripts/setup_tools.sh` installs bazelisk, the JDK and `tools/env.sh` under `tools/`, pinned by version and sha256 ("Toolchain" below) |
| Uberjar | `build/reference-v20261216/closure-compiler.jar`, sha256 `632834a42b364c1b10318958120ef63e5a8af12e74ec693c46c22f38031ca8dc` |
| Oracle | `build/oracle-v20261216/oracle.jar` |
| Bazel output_base | `~/.cache/bazel/_bazel_<user>/<hash>` (Bazel's default for the reference workspace; one per checkout) |

Every reference stays installed alongside the newer ones (docs/PORTING.md §9):

| Registry tag | Upstream | Checkout (under the main checkout) | Uberjar sha256 | Oracle |
|---|---|---|---|---|
| `v20261216` (default) | release `v20261216`, `9e36fe5ef8694f7c950084153bdb2b38abc4cc84`, npm `20261216.0.0` | `reference/closure-compiler-v20261216` | `build/reference-v20261216/closure-compiler.jar`, `632834a42b364c1b10318958120ef63e5a8af12e74ec693c46c22f38031ca8dc` | `build/oracle-v20261216/oracle.jar` |
| `v20261214` | release `v20261214`, `256ac6ac716a7c66d12fef3824e082a70c586504`, npm `20261214.0.0` | `reference/closure-compiler-v20261214` | `build/reference-v20261214/closure-compiler.jar`, `fd54261eb09ec4828ce4fff854da50f0a3bef45eb219c1b9f205a86c46ec7c32` | `build/oracle-v20261214/oracle.jar` |
| `v20261208` | release `v20261208`, `ab8910a1643ac88c196a9f63e5a3ee0974eff610`, npm `20261208.0.0` | `reference/closure-compiler-v20261208` | `build/reference-v20261208/closure-compiler.jar`, `2e586bbf4ff3e6b5e4ea8967ef56ba7ffb92f7252332448969aa9e038bad8a35` | `build/oracle-v20261208/oracle.jar` |
| `v20261201` | release `v20261201`, `89e9466d93386dd30793ecafb547fef221d09b0e`, npm `20261201.0.0` | `reference/closure-compiler-v20261201` | `build/reference-v20261201/closure-compiler.jar`, `241c57c4f51e525073e75e0d88b4c4181410d8a9ecf84206eb67953aa6e1091f` | `build/oracle-v20261201/oracle.jar` |
| `v20261130` | release `v20261130`, `6915e903bdde4aa2144d1f549abcc633e22bdf85`, npm `20261130.0.0` | `reference/closure-compiler-v20261130` | `build/reference-v20261130/closure-compiler.jar`, `63bfd32dee7b1717ce7489a559bdd6c1b644c8920e2e9426b91fa16ab9d19600` | `build/oracle-v20261130/oracle.jar` |
| `v20261123` | release `v20261123`, `382240f87d10355ae3ec22cb80f458c74271a067`, npm `20261123.0.0` | `reference/closure-compiler-v20261123` | `build/reference-v20261123/closure-compiler.jar`, `96fff677cbdb8c332c73bcf0fa105d1b7a5f51c97ceb08b6c358f682021cb875` | `build/oracle-v20261123/oracle.jar` |
| `v20261117` | release `v20261117`, `143e31c0385a93c8de8bb81c9ada8db16c453b0a`, npm `20261117.0.0` | `reference/closure-compiler-v20261117` | `build/reference-v20261117/closure-compiler.jar`, `0081162b6ac72e46e5ede7e3fbf8a8877c1880d40660095d17b698a6d34aece6` | `build/oracle-v20261117/oracle.jar` |
| `v20261116` | release `v20261116`, `030d049b25f74de12e2ed8e6ad8f3e6cbe8c7bee`, npm `20261116.0.0` | `reference/closure-compiler-v20261116` | `build/reference-v20261116/closure-compiler.jar`, `d779dc05617049b4401e4c2e405b605ebb3e4f318eb2ad8546ee11b00c8f685d` | `build/oracle-v20261116/oracle.jar` |
| `v20261109` | release `v20261109`, `ddfede731e001beb7555d5a796e073bb09a01104`, npm `20261109.0.0` | `reference/closure-compiler-v20261109` | `build/reference-v20261109/closure-compiler.jar`, `1591d9ba389d14d77e74d1598138fdc7d8adf442c8feec0d6185e7634c57a1e9` | `build/oracle-v20261109/oracle.jar` |
| `v20261108` | release `v20261108`, `51d8099391498ee0fd730c24bff9d983ccc4aac8`, npm `20261108.0.0` | `reference/closure-compiler-v20261108` | `build/reference-v20261108/closure-compiler.jar`, `e1da98c721331a10e89442575b0c244ef353f9b8a0fccdc647036cd7607bdfcb` | `build/oracle-v20261108/oracle.jar` |
| `v20261102` | release `v20261102`, `977e2cfbb93843d87325fbf94e67cc761773684c`, npm `20261102.0.0` | `reference/closure-compiler-v20261102` | `build/reference-v20261102/closure-compiler.jar`, `ddef697f34c244983d738939a339b0cc7a9ce328f23f92f9833e1d6dee5f7c37` | `build/oracle-v20261102/oracle.jar` |
| `v20261028` | release `v20261028`, `8ac03b6088d6346346ef0bdbb7487c6fc2f48c4c`, npm `20261028.0.0` | `reference/closure-compiler-v20261028` | `build/reference-v20261028/closure-compiler.jar`, `9e1b1cf85372c97c16e428c468b687fbaea75faac64f187373495d09eb68f81c` | `build/oracle-v20261028/oracle.jar` |
| `v20261025` | release `v20261025`, `b2f69b38e313f50d369fffda8d6a6d5e3e78165f`, npm `20261025.0.0` | `reference/closure-compiler-v20261025` | `build/reference-v20261025/closure-compiler.jar`, `f2332204e0c0e68e5ab58db87e4c25318b5f08e6d44db66e962eb64c09ea5639` | `build/oracle-v20261025/oracle.jar` |
| `v20261020` | release `v20261020`, `e751d6f885cc014007201476ff29af561c0c8bb9`, npm `20261020.0.0` | `reference/closure-compiler-v20261020` | `build/reference-v20261020/closure-compiler.jar`, `f1cacf42d8ff15569a2941f8a0dabb1b9289fbaf316aa1e44ea47bb53e906890` | `build/oracle-v20261020/oracle.jar` |
| `v20261019` | release `v20261019`, `ff925ed57e106c646deae710ba9405eebb4b943a`, npm `20261019.0.0` | `reference/closure-compiler-v20261019` | `build/reference-v20261019/closure-compiler.jar`, `a07f2403ddd5a5811219725e9e1ab82ecd1104da1b89cacfb7542cae82f507f2` | `build/oracle-v20261019/oracle.jar` |
| `v20261018` | release `v20261018`, `9954c6da7e4bc03ef0458bc5f0ae01ac12bdba17`, npm `20261018.0.0` | `reference/closure-compiler-v20261018` | `build/reference-v20261018/closure-compiler.jar`, `5b6ef89b9f7ddc6af05ba8dc8126acd2988eca2cef23207bc5631f6dc323ef06` | `build/oracle-v20261018/oracle.jar` |
| `v20261015` | release `v20261015`, `3aeb67d9ac328013d2ee6bf9552f13fd1a7de529`, npm `20261015.0.0` | `reference/closure-compiler-v20261015` | `build/reference-v20261015/closure-compiler.jar`, `3a86b1b907ea0281a779a7836af5de0f44dc908ec1ac03fe6f6d55c3b9871eba` | `build/oracle-v20261015/oracle.jar` |
| `v20261011` | release `v20261011`, `1b3821824da923efc81b39249b7030bec3c4ae48`, npm `20261011.0.0` | `reference/closure-compiler-v20261011` | `build/reference-v20261011/closure-compiler.jar`, `1e15ffeb5e4396a8a8217b591d2c1185b5006f77bd47ab2ffb7f8de263ca5a37` | `build/oracle-v20261011/oracle.jar` |
| `v20261007` | release `v20261007`, `21768cdbfa949bcce3f80d4285feb66475c4758c`, npm `20261007.0.0` | `reference/closure-compiler-v20261007` | `build/reference-v20261007/closure-compiler.jar`, `7792e7a3c1b1459ec5c80d8a3ce617eab2eb3a0f0aa078a292e91a42abc65ca2` | `build/oracle-v20261007/oracle.jar` |
| `v20261006` | release `v20261006`, `48f4107ca2aac52149546ccc42894522fcfdb17d`, npm `20261006.0.0` | `reference/closure-compiler-v20261006` | `build/reference-v20261006/closure-compiler.jar`, `cfa8886f9bcb9c05d29006dab5cd7012221a7ab2337d14c6fbd8d685b31f2264` | `build/oracle-v20261006/oracle.jar` |
| `bb8c8e7` | release `v20261005`, `bb8c8e7cb8d0b14b27ff5e969d186bb97017eb06`, npm `20261005.0.0` | `reference/closure-compiler` (kept: the closure-self D2 cases read their inputs from it) | `build/reference/closure-compiler.jar`, `4ef5a893f30378aad76e53efc20353e06830289a4d835be0a12cd34bab2af821` | `build/oracle/oracle.jar` |

Each checkout has its own untracked `MODULE.bazel.lock`, copied from the previous reference's
checkout when `MODULE.bazel` is unchanged. The uberjars are unstamped:
their `build-data.properties` holds `build.time=Thu Jan 01 00\:00\:00 1970 (0)` and
`build.timestamp.as.int=0`, and a rebuild after `bazelisk clean` gives the same sha256. They are
installed read-only (mode 0555) next to a `closure-compiler.jar.sha256`.

The jar's bytes also depend on the host's zlib: the classes compiled in the build are deflated by
the JDK Bazel builds with, whose `libzip.so` loads the system `libz.so.1` (the jars taken from
Maven are copied unchanged). The pinned jars were built on a host whose `libz.so.1` is zlib-ng
2.3.3 in zlib-compatible mode as Fedora's `zlib-ng-compat` package builds it
(`-DZLIB_COMPAT=ON -DWITH_NEW_STRATEGIES=OFF -DWITH_CRC32_CHORBA=OFF`). With classic zlib, or
zlib-ng's default strategies, the build gives a jar with the same entries, byte for byte, but
other compressed bytes and so another sha256. `.github/workflows/java-comparison.yml` therefore
builds zlib-ng 2.3.3 with those options and installs it ahead of the system zlib before it
builds the jar.

## Toolchain

The reference build needs a JDK, Bazel and protoc, none of which the project expects on the host,
and nothing is installed system-wide. `scripts/setup_tools.sh` installs bazelisk and a Temurin
JDK 21 (the reference's `java_language_version=21`) under `tools/`, which is gitignored, each
pinned by version and sha256; `. tools/env.sh` puts them on `PATH` and sets
`BAZELISK_HOME=tools/bazelisk-home`. Bazel itself comes from the reference's `.bazelversion`,
builds protoc from source and keeps its default output root (`~/.cache/bazel`). The whole-suite test target is
`//:compiler_tests`, the `gen_java_tests` test_suite, which is narrower than `//:all`.

## Commands

Every reference has its own checkout and jar paths in `scripts/references.tsv`, next to the
others (docs/PORTING.md §9); `scripts/paths.sh` resolves them for `$CLOSURE_RS_REF` (default: the
registry's default). A jar is built into its own `build/reference-<tag>/` directory, never over
another reference's jar:

```bash
. scripts/paths.sh            # CLOSURE_RS_REF=<tag> selects another reference
. tools/env.sh
scripts/fetch_reference.sh    # $REF_SRC at $REF_COMMIT
cd "$REF_SRC"
bazelisk build --local_resources=memory=HOST_RAM*0.3 --local_resources=cpu=HOST_CPUS*0.75 //:compiler_uberjar_deploy.jar
[ -e "$REF_JAR" ] || { mkdir -p "$(dirname "$REF_JAR")" && cp bazel-bin/compiler_uberjar_deploy.jar "$REF_JAR" \
  && chmod 0555 "$REF_JAR" && (cd "$(dirname "$REF_JAR")" && sha256sum closure-compiler.jar > closure-compiler.jar.sha256); }
sha256sum "$REF_JAR"          # a new reference: record it as jar_sha256 in scripts/references.tsv
# One test class:
bazelisk test //:test/com/google/javascript/jscomp/PeepholeFoldConstantsTest
# Whole Java suite (432 test targets):
bazelisk test //:compiler_tests
```

An uberjar build from a cold Bazel cache takes in the order of 15 minutes, most of it spent
compiling protoc from source.

## Oracle

- **Build:** `oracle/build.sh` compiles `oracle/src` with JDK 21 (`--release 21`), using
  the reference jar `$REF_JAR` (`build/reference-v20261216/closure-compiler.jar` for the default)
  as the only classpath entry, into `$ORACLE_JAR` (`build/oracle-v20261216/oracle.jar`). It checks the reference
  jar's sha256 against the registry first, and refuses a reference whose sha256 is not pinned.
- **Run:** `java -cp build/oracle-v20261216/oracle.jar:build/reference-v20261216/closure-compiler.jar closurers.oracle.Main compile|request|server`
  (another reference: `$ORACLE_JAR:$REF_JAR`). The oracle uses the jar `CommandLineRunner` was
  loaded from as its reference jar (`-Doracle.reference_jar=PATH` overrides).
  The protocol, the seam caveats and the identity checks are in `oracle/PROTOCOL.md`, the
  parse_dump schema in `oracle/PARSE_DUMP.md`.
- **Smoke test:** `oracle/test/smoke.sh`.
