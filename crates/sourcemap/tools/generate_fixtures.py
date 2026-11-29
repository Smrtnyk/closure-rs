#!/usr/bin/env python3
"""Writes the expectations of the sourcemap crate's Java fixtures (crates/sourcemap/tests/fixtures/)
from the reference jar.

  python3 crates/sourcemap/tools/generate_fixtures.py [--check] [--work DIR]

Each fixture record is a request plus the reference's `expected` result (README.md,
"Verification"). The requests stay; the script rebuilds them from the records (golden.jsonl: one
`map` request per D2 map, from its header record), runs SourcemapDiffDriver.java (compiled against
the reference jar: scripts/paths.py, $CLOSURE_RS_REF, else the registry's default) with the pinned
JDK, `-Xmx768m` and `-XX:-OmitStackTraceInFastThrow`, and writes the results with the fixtures'
compact encodings ($rangeValues, $repeatValues, $repeatText, $concat). A record keeps the key
order of the committed one where both have the same keys, so an unchanged result is the same
bytes. The script lists the records whose expectation changed; --check writes nothing and exits 1
when one differs. Choosing the sample from the complete reference outputs (corpus-cache/sourcemap/)
is not redone. The step fixtures of scripts/upstream_sync.py runs it.

The work directory (default build/sourcemap-fixtures/<tag>/ of this checkout) holds the compiled
driver, the requests and the driver's raw output.
"""
from __future__ import annotations

import argparse
import json
import os
import subprocess
import sys
from pathlib import Path

TOOLS = Path(__file__).resolve().parent
CRATE = TOOLS.parent
CHECKOUT = CRATE.parents[1]
sys.path.insert(0, str(CHECKOUT / "scripts"))
import paths  # noqa: E402  ROOT is the main checkout (tools/ and the jars live there)

FIXTURES = CRATE / "tests" / "fixtures"
NAMES = ("golden", "generator", "parse", "edge")
JDK = Path(paths.ROOT) / "tools" / "jdk-21" / "bin"
DRIVER = "com.google.debugging.sourcemap.SourcemapDiffDriver"
ENV = {"PATH": "/usr/bin:/bin", "HOME": os.environ.get("HOME", "/tmp"), "LANG": "C.UTF-8",
       "LC_ALL": "C.UTF-8", "TZ": "UTC"}


def compact(v):
    """The fixtures' lossless size encodings of long runs (the replay expands them)."""
    if isinstance(v, dict):
        return {k: compact(x) for k, x in v.items()}
    if isinstance(v, list):
        if len(v) > 100 and isinstance(v[0], int) and all(x == v[0] + i for i, x in enumerate(v)):
            return {"$rangeValues": [v[0], len(v)]}
        if len(v) > 100 and all(x == v[0] for x in v):
            return {"$repeatValues": [len(v), compact(v[0])]}
        return [compact(x) for x in v]
    if isinstance(v, str):
        best = None
        for pattern in ['"s", ', '"n", ']:
            start = v.find(pattern)
            if start < 0:
                continue
            end = start
            while v.startswith(pattern, end):
                end += len(pattern)
            count = (end - start) // len(pattern)
            if count > 100 and (best is None or end - start > best[1] - best[0]):
                best = (start, end, pattern, count)
        if best:
            start, end, pattern, count = best
            return {"$concat": [compact(v[:start]), {"$repeatText": [count, pattern]}, compact(v[end:])]}
    return v


def join_pairs(s: str) -> str:
    """A string built from UTF-16 units one chr() each: join its surrogate pairs."""
    return s.encode("utf-16-le", "surrogatepass").decode("utf-16-le", "surrogatepass")


def expand(v):
    """Undoes the fixture encodings and the driver's $utf16, for a request (plain strings)."""
    if isinstance(v, dict):
        if set(v) == {"$rangeValues"}:
            a, n = v["$rangeValues"]
            return list(range(a, a + n))
        if set(v) == {"$repeatValues"}:
            n, x = v["$repeatValues"]
            return [expand(x) for _ in range(n)]
        if set(v) == {"$repeatText"}:
            n, t = v["$repeatText"]
            return t * n
        if set(v) == {"$concat"}:
            return "".join(expand(x) for x in v["$concat"])
        if set(v) == {"$utf16"}:
            return join_pairs("".join(map(chr, v["$utf16"])))
        return {k: expand(x) for k, x in v.items()}
    if isinstance(v, list):
        return [expand(x) for x in v]
    return v


def requests(records: list[dict]) -> list[dict]:
    out = []
    for r in records:
        if r["kind"] == "golden":
            if r["part"] == "header":
                out.append({"kind": "map", "id": r["id"], "input": expand(r["input"])})
            continue
        out.append(expand({k: v for k, v in r.items() if k != "expected"}))
    return out


def identity(r: dict) -> tuple:
    """Which record of a fixture a result record stands for."""
    return tuple(json.dumps(r.get(k)) for k in ("kind", "part", "id", "start", "source", "original"))


def reorder(new, old):
    """new with the key order of old wherever both objects have the same keys."""
    if isinstance(new, dict) and isinstance(old, dict):
        if set(new) == set(old):
            return {k: reorder(new[k], old[k]) for k in old}
        return {k: reorder(new[k], old[k]) if k in old else new[k] for k in new}
    if isinstance(new, list) and isinstance(old, list) and len(new) == len(old):
        return [reorder(a, b) for a, b in zip(new, old)]
    return new


def dump(r) -> str:
    return json.dumps(r, ensure_ascii=True, separators=(",", ":"))


def run_driver(classes: Path, jar: str, req: Path, out: Path) -> list[str]:
    crash = req.parent / "jvm-crashes"
    crash.mkdir(exist_ok=True)
    subprocess.run([str(JDK / "java"), "-Xmx768m", "-XX:-OmitStackTraceInFastThrow",
                    f"-XX:ErrorFile={crash}/hs_err_pid%p.log", f"-XX:ReplayDataFile={crash}/replay_pid%p.log",
                    "-cp", f"{classes}:{jar}", DRIVER, str(req), str(out)],
                   check=True, stdout=subprocess.DEVNULL, env=ENV)
    return out.read_text(encoding="utf-8", errors="surrogatepass").splitlines()


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--check", action="store_true", help="write nothing; exit 1 when a fixture differs")
    ap.add_argument("--work", type=Path, help="work directory (default build/sourcemap-fixtures/<tag>/)")
    a = ap.parse_args()
    jar = paths.REF_JAR
    if not (os.path.isfile(jar) and (JDK / "javac").exists()):
        print(f"generate_fixtures.py: the reference jar or the JDK is missing: {jar} {JDK}", file=sys.stderr)
        return 2
    work = (a.work or CHECKOUT / "build" / "sourcemap-fixtures" / paths.REF_TAG).resolve()
    classes = work / "classes"
    classes.mkdir(parents=True, exist_ok=True)
    subprocess.run([str(JDK / "javac"), "-nowarn", "-encoding", "UTF-8", "-proc:none", "-cp", jar, "-d", str(classes),
                    str(TOOLS / "SourcemapDiffDriver.java")], check=True, env=ENV, stderr=subprocess.DEVNULL)
    changed_files = 0
    for name in NAMES:
        path = FIXTURES / f"{name}.jsonl"
        text = path.read_text(encoding="utf-8")
        old = [json.loads(line) for line in text.splitlines()]
        req = work / f"{name}.ndjson"
        req.write_text("".join(json.dumps(r, ensure_ascii=True) + "\n" for r in requests(old)), encoding="utf-8")
        result = [json.loads(line) for line in run_driver(classes, jar, req, work / f"{name}.out.jsonl")]
        by_identity = {identity(r): r for r in old}
        new = [reorder(compact(r), by_identity.get(identity(r))) for r in result]
        new_text = "".join(dump(r) + "\n" for r in new)
        if new_text == text:
            print(f"{name}.jsonl: {len(old)} records, current")
            continue
        changed_files += 1
        olds = {identity(r): dump(r) for r in old}
        news = {identity(r): dump(r) for r in new}
        changed = [k for k in news if k in olds and news[k] != olds[k]]
        added, removed = [k for k in news if k not in olds], [k for k in olds if k not in news]
        label = lambda k: "/".join(json.loads(x) if isinstance(json.loads(x), str) else str(json.loads(x))  # noqa: E731
                                   for x in k if json.loads(x) is not None)
        print(f"{name}.jsonl: {'differs' if a.check else 'updated'}: {len(changed)} of {len(old)} records changed"
              + (f", {len(added)} added" if added else "") + (f", {len(removed)} removed" if removed else "")
              + (f" ({', '.join(label(k) for k in changed[:12])}{', ...' if len(changed) > 12 else ''})" if changed else ""))
        if not a.check:
            path.write_text(new_text, encoding="utf-8")
    print(f"sourcemap fixtures against {paths.REF_TAG}: "
          + (f"{changed_files} of {len(NAMES)} files {'differ' if a.check else 'changed'}" if changed_files else "all current"))
    return 1 if a.check and changed_files else 0


if __name__ == "__main__":
    sys.exit(main())
