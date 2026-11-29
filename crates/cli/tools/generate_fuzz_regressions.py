#!/usr/bin/env python3
"""Capture the Java reference bytes for the CLI regression cases of differential-fuzzing fixes.

  python3 crates/cli/tools/generate_fuzz_regressions.py [--check] [name ...]   (default: every case)

Each case is a directory tests/data/fuzz_regressions/<name>/ holding `case.json`
({"argv": [...], "origin": "..."}, optionally "stdin": "<input file>") and the input files the
argv names (relative paths). This script runs the reference jar (scripts/paths.py:
$CLOSURE_RS_REF, else the registry's default) on it in the golden environment
(oracle/PROTOCOL.md: env -i PATH HOME LANG=C.UTF-8 LC_ALL=C.UTF-8 TZ=UTC, cwd = a scratch copy of
the case, stdin the bytes of the "stdin" file or empty) and writes expected/stdout,
expected/stderr, expected/files/<every file the run created> and the exit code and output list
into case.json. crates/cli/tests/fuzz_regression_test.rs replays the binary the same way and
compares byte for byte. The script lists the cases whose expected bytes changed; --check writes
nothing and exits 1 when one differs. The step fixtures of scripts/upstream_sync.py runs it.
"""
import argparse
import json
import os
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[3] / 'scripts'))
import paths  # noqa: E402  scripts/paths.py: ROOT is the main checkout (jar and JDK live there)

ROOT = Path(paths.ROOT)
JAVA = ROOT / 'tools/jdk-21/bin/java'
JAR = Path(paths.REF_JAR)
CASES = Path(__file__).resolve().parents[1] / 'tests/data/fuzz_regressions'
ENV = {'PATH': '/usr/bin:/bin', 'HOME': os.environ.get('HOME', '/tmp'), 'LANG': 'C.UTF-8',
       'LC_ALL': 'C.UTF-8', 'TZ': 'UTC'}


def inputs(case: Path):
    return sorted(p for p in case.rglob('*') if p.is_file() and p.name != 'case.json'
                  and 'expected' not in p.relative_to(case).parts)


def tree(d: Path) -> dict:
    """{relative path: bytes} of the files under d."""
    return {p.relative_to(d).as_posix(): p.read_bytes() for p in sorted(d.rglob('*')) if p.is_file()} \
        if d.is_dir() else {}


def capture(case: Path, check: bool) -> list:
    """Runs the case through the jar; writes expected/ and case.json unless check. Returns what
    differs from the committed expectation (empty when nothing does)."""
    meta = json.loads((case / 'case.json').read_text())
    with tempfile.TemporaryDirectory() as tmp:
        tmp = Path(tmp)
        before = set()
        for p in inputs(case):
            dst = tmp / p.relative_to(case)
            dst.parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(p, dst)
            before.add(dst.relative_to(tmp).as_posix())
        stdin = (case / meta['stdin']).read_bytes() if 'stdin' in meta else b''
        r = subprocess.run([str(JAVA), '-Xmx2g', '-jar', str(JAR), *meta['argv']], input=stdin,
                           capture_output=True, cwd=tmp, env=ENV, timeout=300)
        expected = {'stdout': r.stdout, 'stderr': r.stderr}
        made = []
        for p in sorted(tmp.rglob('*')):
            rel = p.relative_to(tmp).as_posix()
            if p.is_file() and rel not in before:
                expected['files/' + rel] = p.read_bytes()
                made.append(rel)
    new_meta = dict(meta, exit_code=r.returncode, outputs=made)
    exp = case / 'expected'
    old = tree(exp)
    changed = [k for k in sorted(set(old) | set(expected)) if old.get(k) != expected.get(k)]
    if new_meta != meta:
        changed.append('case.json')
    if changed and not check:
        shutil.rmtree(exp, ignore_errors=True)
        for k, data in expected.items():
            (exp / k).parent.mkdir(parents=True, exist_ok=True)
            (exp / k).write_bytes(data)
        (exp / 'files').mkdir(parents=True, exist_ok=True)
        (case / 'case.json').write_text(json.dumps(new_meta, indent=1) + '\n')
    return changed


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument('names', nargs='*', help='the cases to capture (default: every case)')
    ap.add_argument('--check', action='store_true', help='write nothing; exit 1 when a case differs')
    a = ap.parse_args()
    if not (JAVA.exists() and JAR.exists()):
        print(f'generate_fuzz_regressions.py: Java or the jar is missing: {JAVA} {JAR}', file=sys.stderr)
        return 2
    names = a.names or sorted(p.name for p in CASES.iterdir() if (p / 'case.json').exists())
    changed = {}
    for n in names:
        diff = capture(CASES / n, a.check)
        if diff:
            changed[n] = diff
            print(f'{n}: {"differs" if a.check else "updated"}: {", ".join(diff)}')
    print(f'{len(names)} fuzz regression cases against {paths.REF_TAG}: '
          + (f'{len(changed)} {"differ" if a.check else "changed"}' if changed else 'all current'))
    return 1 if a.check and changed else 0


if __name__ == '__main__':
    sys.exit(main())
