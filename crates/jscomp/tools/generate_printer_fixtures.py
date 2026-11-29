#!/usr/bin/env python3
"""Writes the CodePrinter fixtures (crates/jscomp/tests/data/printer/*.json.gz) from the reference.

  python3 crates/jscomp/tools/generate_printer_fixtures.py [--check] [--work DIR]

Each fixture holds the code it was made from, the oracle's AST dump of it and Java's CodePrinter
output in every configuration (tests/data/printer/README.md). The script rebuilds each fixture's
request from the fixture itself (its name and code) and the options of the probes below, runs
PrinterGolden.java (compiled against the reference jar and its oracle jar: scripts/paths.py,
$CLOSURE_RS_REF, else the registry's default) with the pinned JDK, -Xmx2g and -Xss64m, and
compares the gzip bytes it writes with the committed ones. It lists the fixtures that changed
and, per configuration, which outputs did; --check writes nothing and exits 1 when one differs.
The step fixtures of scripts/upstream_sync.py runs it.

The work directory (default build/printer-fixtures/<tag>/ of this checkout) holds the compiled
helper, the requests and the fixtures it wrote.
"""
from __future__ import annotations

import argparse
import gzip
import json
import os
import shutil
import subprocess
import sys
from pathlib import Path

TOOLS = Path(__file__).resolve().parent
CRATE = TOOLS.parent
CHECKOUT = CRATE.parents[1]
sys.path.insert(0, str(CHECKOUT / "scripts"))
import paths  # noqa: E402  ROOT is the main checkout (tools/ and the jars live there)

FIXTURES = CRATE / "tests" / "data" / "printer"
JDK = Path(paths.ROOT) / "tools" / "jdk-21" / "bin"
HELPER = "com.google.javascript.jscomp.PrinterGolden"
ENV = {"PATH": "/usr/bin:/bin", "HOME": os.environ.get("HOME", "/tmp"), "LANG": "C.UTF-8",
       "LC_ALL": "C.UTF-8", "TZ": "UTC"}
# The request options of the probes that need more than their code (PrinterGolden.java reads
# them); every other fixture is its code printed as parsed.
OPTIONS = {
    "probe-custom-generator.js.json.gz": {"custom_factory": True},
    "probe-lone-original-names.js.json.gz": {"lone_original_name": True},
    "probe-manual-characters.js.json.gz": {"manual_printer": "characters"},
    "probe-manual-numbers.js.json.gz": {"manual_printer": "numbers"},
    "probe-manual-other.js.json.gz": {"manual_printer": "other"},
    "probe-manual-typed-ast.js.json.gz": {"manual_typed": True},
    "probe-manual-undefined.js.json.gz": {"manual_printer": "undefined"},
    "probe-original-names.js.json.gz": {"original_names": True},
    "probe-root-ast.js.json.gz": {"wrap_root": True},
    "probe-source-numbers.js.json.gz": {"source_numbers": True},
    "probe-source-stub.js.json.gz": {"source_stub": True, "consumer_edges": True},
}


def text(v) -> str:
    """A dumped string: plain, or {"$utf16": [units]} when it holds a lone surrogate."""
    if isinstance(v, dict):
        return "".join(map(chr, v["$utf16"])).encode("utf-16-le", "surrogatepass").decode("utf-16-le", "surrogatepass")
    return v


def changes(old: dict, new: dict) -> list[str]:
    """What differs between two fixtures: top-level keys, and per configuration its fields."""
    out = []
    for top in sorted(set(old) | set(new)):
        if old.get(top) == new.get(top):
            continue
        if top != "outputs":
            out.append(top)
            continue
        a, b = old.get(top) or {}, new.get(top) or {}
        for config in [c for c in b if c in a] + [c for c in b if c not in a] + [c for c in a if c not in b]:
            x, y = a.get(config) or {}, b.get(config) or {}
            if x != y:
                out.append(f"{config}." + ",".join(sorted(f for f in set(x) | set(y) if x.get(f) != y.get(f))))
    return out


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--check", action="store_true", help="write nothing; exit 1 when a fixture differs")
    ap.add_argument("--work", type=Path, help="work directory (default build/printer-fixtures/<tag>/)")
    a = ap.parse_args()
    jar, oracle = paths.REF_JAR, paths.ORACLE_JAR
    if not (os.path.isfile(jar) and os.path.isfile(oracle) and (JDK / "javac").exists()):
        print(f"generate_printer_fixtures.py: the reference jar, its oracle jar or the JDK is missing: {jar} {oracle} {JDK}",
              file=sys.stderr)
        return 2
    work = (a.work or CHECKOUT / "build" / "printer-fixtures" / paths.REF_TAG).resolve()
    classes, out = work / "classes", work / "out"
    shutil.rmtree(out, ignore_errors=True)
    classes.mkdir(parents=True, exist_ok=True)
    out.mkdir(parents=True)
    cp = f"{oracle}:{jar}"
    subprocess.run([str(JDK / "javac"), "-nowarn", "-encoding", "UTF-8", "-proc:none", "-cp", cp, "-d", str(classes),
                    str(TOOLS / "PrinterGolden.java")], check=True, env=ENV, stderr=subprocess.DEVNULL)
    fixtures = sorted(p.name for p in FIXTURES.glob("*.json.gz"))
    unknown = sorted(set(OPTIONS) - set(fixtures))
    if unknown:
        print(f"generate_printer_fixtures.py: OPTIONS names fixtures that do not exist: {', '.join(unknown)}", file=sys.stderr)
        return 2
    committed = {}
    with open(work / "requests.jsonl", "w", encoding="utf-8") as f:
        for name in fixtures:
            data = (FIXTURES / name).read_bytes()
            fx = json.loads(gzip.decompress(data))
            committed[name] = (data, fx)
            req = {"name": text(fx["name"]), "content": text(fx["code"]), **OPTIONS.get(name, {}),
                   "destination": str(out / name)}
            f.write(json.dumps(req, ensure_ascii=True) + "\n")
    crash = work / "jvm-crashes"
    crash.mkdir(exist_ok=True)
    p = subprocess.run([str(JDK / "java"), "-Xmx2g", "-Xss64m", f"-XX:ErrorFile={crash}/hs_err_pid%p.log",
                        f"-XX:ReplayDataFile={crash}/replay_pid%p.log", "-cp", f"{classes}:{cp}", HELPER,
                        str(work / "requests.jsonl")], cwd=work, env=ENV, capture_output=True, text=True)
    if p.returncode:
        print(f"generate_printer_fixtures.py: PrinterGolden exited {p.returncode}:\n{p.stderr[-3000:]}", file=sys.stderr)
        return 2
    missing = [name for name in fixtures if not (out / name).exists()]
    if missing:
        print(f"generate_printer_fixtures.py: no output for {', '.join(missing)} (parse errors?):\n{p.stderr[-3000:]}",
              file=sys.stderr)
        return 2
    changed, configs = [], {}
    for name in fixtures:
        data = (out / name).read_bytes()
        old_bytes, old = committed[name]
        if data == old_bytes:
            continue
        new = json.loads(gzip.decompress(data))
        what = changes(old, new) or ["gzip bytes only"]
        changed.append(name)
        for w in what:
            configs[w] = configs.get(w, 0) + 1
        if not a.check:
            (FIXTURES / name).write_bytes(data)
    verb = "differ" if a.check else "changed"
    print(f"{len(fixtures)} printer fixtures against {paths.REF_TAG}: "
          + (f"{len(changed)} {verb}" if changed else "all current"))
    if changed:
        print("  fixtures: " + ", ".join(n.removesuffix(".json.gz") for n in changed))
        print("  what changed (fixtures): " + ", ".join(f"{k} ({v})" for k, v in sorted(configs.items(), key=lambda kv: -kv[1])))
    return 1 if a.check and changed else 0


if __name__ == "__main__":
    sys.exit(main())
