#!/usr/bin/env python3
"""The --debug gate: the benchmark jobs compiled with --debug, by Java and by the Rust CLI, must
give byte-identical results.

  python3 gates/debug_gate.py check [--bin PATH] [--jobs N] [--job REGEX] [--keep]
  python3 gates/debug_gate.py prepare [--jobs N] [--job REGEX] [--force] [--keep]

--debug keeps the generated names readable (pseudo names, the numbered names of renaming), so
it shows numbering differences that the default renaming hides. The jobs are those of
scripts/run_bench.py --variants: every job of bench/projects.json at every level, the flag
variants of scripts/platform_outputs.py and the --json_streams compile of the smoke input (with
its JSON on stdin), each with --debug appended. Every output a job names is written to o/ of a
private working directory that links bench/ and bench-cache/ of this checkout, so both compilers
see the same relative paths (source maps name them) and parallel runs do not collide.

`prepare` runs the reference jar (scripts/paths.py: $CLOSURE_RS_REF, else the registry's default)
once per job and keeps its record: the exit code and the sha256 of stdout, stderr and every
output file. The records are stored per reference under build/debug-gate/<golden tag>/ of the
main checkout, each with the reference's jar sha256 and a digest of the job's argv, stdin and
input files. A record of another jar or of other inputs is stale. `check` first prepares every
missing or stale record (saying why), then runs the binary (default target/release/closure-rs of
this checkout) on every job and compares. It prints which reference it uses and warns while the
registry lists a reference newer than its default (a sync before switch-default:
CLOSURE_RS_REF=<new tag> selects the new one).

The bench inputs come from scripts/fetch_bench.sh; a worktree without bench-cache/ gets a link to
the main checkout's. --keep keeps the working directories (build/debug-gate/out/ of this
checkout). Exit code: 0 = every job identical, 1 = a job differs, 2 = setup error.
"""
from __future__ import annotations

import argparse
import concurrent.futures
import hashlib
import json
import os
import re
import shutil
import subprocess
import sys

CHECKOUT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
sys.path.insert(0, os.path.join(CHECKOUT, "scripts"))
import paths  # noqa: E402  the selected reference and the main checkout

SCHEMA = 1
ROOT = paths.ROOT  # the main checkout: tools/, the reference jars and the shared records
RECORDS = os.path.join(ROOT, "build", "debug-gate", paths.REF.golden_tag)
WORK = os.path.join(CHECKOUT, "build", "debug-gate", "out")
JAVA = os.path.join(ROOT, "tools", "jdk-21", "bin", "java")
CRASH_DIR = os.path.join(CHECKOUT, "build", "jvm-crashes")
# Options whose value is a path the job reads (a --source_map_input value is "file|map").
INPUT_FLAGS = ("--js", "--externs", "--source_map_input")


def child_env() -> dict:
    """Fixed and minimal for both compilers, as for the D2 golden runs."""
    return {"PATH": "/usr/bin:/bin", "HOME": os.environ.get("HOME", "/tmp"), "LANG": "C.UTF-8",
            "LC_ALL": "C.UTF-8", "TZ": "UTC"}


def link_bench_cache() -> None:
    """A worktree reaches the main checkout's bench inputs through a link (as for corpus-cache/)."""
    here, shared = os.path.join(CHECKOUT, "bench-cache"), os.path.join(ROOT, "bench-cache")
    if not os.path.lexists(here) and os.path.isdir(shared) and os.path.realpath(CHECKOUT) != os.path.realpath(ROOT):
        os.symlink(shared, here)
        print(f"debug gate: linked bench-cache -> {shared}", file=sys.stderr)


def load_jobs(pattern: str | None) -> list[dict]:
    """The jobs of scripts/run_bench.py --variants: {name, argv, stdin}."""
    import run_bench  # noqa: E402  (scripts/)
    with open(os.path.join(CHECKOUT, "bench", "projects.json"), encoding="utf-8") as f:
        spec = json.load(f)
    jobs = run_bench.load_jobs(spec)
    jobs += run_bench.variant_jobs(jobs)
    out = []
    for job in jobs:
        name = job["id"].replace("/", "-")
        if pattern and not re.search(pattern, name):
            continue
        argv = run_bench.compiler_args(job, f"o/{name}.js") + ["--debug"]
        out.append({"name": name, "argv": argv, "stdin": job.get("stdin")})
    return out


def sha256_bytes(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def input_digest(job: dict) -> str:
    """sha256 over the argv, the stdin and the contents of every input file the argv names."""
    h = hashlib.sha256(json.dumps(job["argv"]).encode())
    h.update(job["stdin"] or b"")
    for arg in job["argv"]:
        flag, _, value = arg.partition("=")
        if flag not in INPUT_FLAGS:
            continue
        for path in value.split("|"):
            with open(os.path.join(CHECKOUT, path), "rb") as f:
                h.update(path.encode() + b"\0" + hashlib.sha256(f.read()).digest())
    return h.hexdigest()


def run(cmd: list[str], job: dict, tag: str, keep: bool) -> dict:
    """Runs one compile in a fresh working directory and returns its record."""
    wd = os.path.join(WORK, tag, job["name"])
    shutil.rmtree(wd, ignore_errors=True)
    os.makedirs(os.path.join(wd, "o"))
    for link in ("bench", "bench-cache"):
        os.symlink(os.path.realpath(os.path.join(CHECKOUT, link)), os.path.join(wd, link))
    p = subprocess.run(cmd + job["argv"], cwd=wd, env=child_env(), capture_output=True,
                       input=job["stdin"], stdin=None if job["stdin"] is not None else subprocess.DEVNULL)
    files = {}
    out = os.path.join(wd, "o")
    for dp, _dirs, fs in os.walk(out):
        for fn in sorted(fs):
            with open(os.path.join(dp, fn), "rb") as f:
                files[os.path.relpath(os.path.join(dp, fn), out)] = sha256_bytes(f.read())
    if not keep:
        shutil.rmtree(wd, ignore_errors=True)
    return {"rc": p.returncode, "stdout": sha256_bytes(p.stdout), "stderr": sha256_bytes(p.stderr),
            "files": dict(sorted(files.items()))}


def record_path(job: dict) -> str:
    return os.path.join(RECORDS, job["name"] + ".json")


def stale_reason(job: dict, digests: dict) -> str | None:
    """Why the job's Java record cannot be used (None: it can)."""
    try:
        with open(record_path(job), encoding="utf-8") as f:
            rec = json.load(f)
    except FileNotFoundError:
        return "no record"
    except (OSError, ValueError):
        return "unreadable record"
    if rec.get("schema") != SCHEMA:
        return "older record format"
    if rec.get("jar_sha256") != paths.REF.jar_sha256:
        return f"made with another jar ({rec.get('reference')}, sha256 {str(rec.get('jar_sha256'))[:8]})"
    if rec.get("inputs") != digests[job["name"]]:
        return "the job's argv, stdin or input files changed"
    return None


def prepare(jobs: list[dict], n: int, force: bool, keep: bool) -> int:
    """Makes the Java record of every job whose record is missing or stale; returns the count."""
    jar = os.path.join(ROOT, paths.REF.jar)
    if paths.REF.jar_sha256 == "-":
        raise SystemExit(f"debug gate: the jar of {paths.REF.tag} is not pinned in scripts/references.tsv")
    if not (os.access(JAVA, os.X_OK) and os.path.isfile(jar)):
        print(f"debug gate: Java or the jar is missing: {JAVA} {jar}", file=sys.stderr)
        raise SystemExit(2)
    digests = {j["name"]: input_digest(j) for j in jobs}
    reasons = {j["name"]: "--force" if force else stale_reason(j, digests) for j in jobs}
    todo = [j for j in jobs if reasons[j["name"]]]
    if not todo:
        return 0
    why = sorted({r for r in reasons.values() if r})
    print(f"debug gate: preparing {len(todo)} of {len(jobs)} Java records ({'; '.join(why)})", flush=True)
    with open(jar, "rb") as f:
        if sha256_bytes(f.read()) != paths.REF.jar_sha256:
            raise SystemExit(f"debug gate: {jar} does not have the sha256 the registry pins")
    os.makedirs(RECORDS, exist_ok=True)
    os.makedirs(CRASH_DIR, exist_ok=True)
    cmd = [JAVA, f"-XX:ErrorFile={CRASH_DIR}/hs_err_pid%p.log", f"-XX:ReplayDataFile={CRASH_DIR}/replay_pid%p.log",
           "-jar", jar]

    def one(job):
        rec = run(cmd, job, "java", keep)
        doc = {"schema": SCHEMA, "reference": paths.REF.tag, "jar_sha256": paths.REF.jar_sha256,
               "inputs": digests[job["name"]], **rec}
        tmp = record_path(job) + ".tmp"
        with open(tmp, "w", encoding="utf-8") as f:
            json.dump(doc, f, indent=1)
            f.write("\n")
        os.replace(tmp, record_path(job))
        return job["name"], rec

    with concurrent.futures.ThreadPoolExecutor(n) as ex:
        for name, rec in ex.map(one, todo):
            print(f"java {name}: exit {rec['rc']}, {len(rec['files'])} output file(s)", flush=True)
    return len(todo)


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = ap.add_subparsers(dest="cmd", required=True)
    for name, text in (("check", "compare a binary with the Java records (preparing the missing or stale ones first)"),
                       ("prepare", "make the Java records that are missing or stale")):
        p = sub.add_parser(name, help=text)
        p.add_argument("--jobs", type=int, default=4, help="parallel compiles (default 4)")
        p.add_argument("--job", metavar="REGEX", help="only the jobs whose name (project-job-LEVEL) matches")
        p.add_argument("--keep", action="store_true", help="keep the working directories")
        if name == "check":
            target = os.environ.get("CARGO_TARGET_DIR") or os.path.join(CHECKOUT, "target")
            p.add_argument("--bin", default=os.path.join(target, "release", "closure-rs"),
                           help="the Rust CLI (default target/release/closure-rs)")
        else:
            p.add_argument("--force", action="store_true", help="make every selected record again")
    a = ap.parse_args()
    line, warning = paths.selection()
    print(f"debug gate: {line}, Java records in {RECORDS}", file=sys.stderr)
    if warning:
        print(f"debug gate: warning: {warning}", file=sys.stderr)
    link_bench_cache()
    try:
        jobs = load_jobs(a.job)
    except SystemExit as e:  # run_bench: an input is missing
        print(f"debug gate: {e}", file=sys.stderr)
        return 2
    if not jobs:
        print("debug gate: no job selected", file=sys.stderr)
        return 2
    if a.cmd == "prepare":
        made = prepare(jobs, a.jobs, a.force, a.keep)
        print(f"debug gate: {len(jobs)} Java records of {paths.REF.tag} ready ({made} made)")
        return 0
    binary = os.path.abspath(a.bin)
    if not os.access(binary, os.X_OK):
        print(f"debug gate: no binary at {binary} (cargo build --release --bin closure-rs)", file=sys.stderr)
        return 2
    prepare(jobs, a.jobs, False, a.keep)
    tag = f"rust-{os.getpid()}"

    def one(job):
        with open(record_path(job), encoding="utf-8") as f:
            java = json.load(f)
        return job["name"], run([binary], job, tag, a.keep), java

    bad = 0
    with concurrent.futures.ThreadPoolExecutor(a.jobs) as ex:
        for name, r, j in ex.map(one, jobs):
            what = [k for k in ("rc", "stdout", "stderr") if r[k] != j[k]]
            what += [f for f in sorted(set(r["files"]) | set(j["files"])) if r["files"].get(f) != j["files"].get(f)]
            if what:
                bad += 1
                print(f"MISMATCH {name}: {', '.join(what)}" + (f" (exit {j['rc']} -> {r['rc']})" if "rc" in what else ""),
                      flush=True)
    if not a.keep:
        shutil.rmtree(os.path.join(WORK, tag), ignore_errors=True)
    print(f"debug gate: {len(jobs) - bad}/{len(jobs)} identical to Java ({paths.REF.tag})")
    if warning:
        print(f"debug gate: warning: {warning}", file=sys.stderr)
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(main())
