"""Paths for the Python scripts, as scripts/paths.sh sets them for the shell scripts:
  ROOT    the main checkout, also when the calling script runs from a git worktree (the shared
          state under build/, reference/ and corpus-cache/ lives only there); $CLOSURE_RS_ROOT
          overrides; without git it is the parent of scripts/.
  WT      a directory for extra git worktrees: $CLOSURE_RS_WT, default closure-rs-wt next to ROOT.
  SSD_WT  optional build disk for worktrees: $CLOSURE_RS_SSD_WT, default '' (none).
and the Java reference (docs/PORTING.md §9): REF, the row of scripts/references.tsv (read from
this checkout) named by $CLOSURE_RS_REF, default its `default` row (paths relative to ROOT), and
the same values as paths.sh exports (paths absolute under ROOT): REF_TAG, REF_COMMIT,
REF_JAR_SHA256 ("-" = not pinned yet), REF_GOLDEN_TAG ("ref-<sha8>" or "-"), REF_SRC,
REF_RECORDING_WS, REF_JAR, ORACLE_JAR.
Scripts outside scripts/ import it with sys.path.insert(0, <repo>/scripts).
newer_than_default() and selection() tell whether a sync is in progress (a registry row newer than
the default) and say which reference a run uses (gates/d2_rust.py and scripts/run_bench.py print
it). `python3 scripts/paths.py` prints the resolved values."""
from __future__ import annotations

import os
import subprocess
import sys
from typing import NamedTuple

_HERE = os.path.dirname(os.path.abspath(__file__))
REGISTRY = os.path.join(_HERE, "references.tsv")


def _main_checkout():
    if os.environ.get("CLOSURE_RS_ROOT"):
        return os.environ["CLOSURE_RS_ROOT"]
    try:
        common = subprocess.run(["git", "-C", _HERE, "rev-parse", "--path-format=absolute", "--git-common-dir"],
                                capture_output=True, text=True, check=True).stdout.strip()
        if os.path.basename(common) == ".git":
            return os.path.dirname(common)
    except (OSError, subprocess.CalledProcessError):
        pass  # not a git checkout
    return os.path.dirname(_HERE)


ROOT = _main_checkout()
WT = os.environ.get("CLOSURE_RS_WT") or os.path.join(os.path.dirname(ROOT), "closure-rs-wt")
SSD_WT = os.environ.get("CLOSURE_RS_SSD_WT", "")


class Reference(NamedTuple):
    """One registry row; the paths are relative to ROOT."""
    tag: str
    commit: str
    jar_sha256: str  # "-" until the jar is built and pinned
    src: str
    recording_ws: str
    jar: str
    oracle_jar: str

    @property
    def golden_tag(self) -> str:
        """The D2 golden store tag, ref-<first 8 hex digits of the jar sha256>, or "-"."""
        return "-" if self.jar_sha256 == "-" else "ref-" + self.jar_sha256[:8]


def load_registry(path: str = REGISTRY) -> tuple[dict, str]:
    """({tag: Reference}, default tag) of a references.tsv."""
    refs, default = {}, ""
    with open(path, encoding="utf-8") as f:
        for line in f:
            if line.startswith("#") or not line.strip():
                continue
            cols = line.rstrip("\n").split("\t")
            if cols[0] == "default":
                default = cols[1]
            elif len(cols) >= 7:
                refs[cols[0]] = Reference(*cols[:7])
    return refs, default


def reference(tag: str | None = None) -> Reference:
    """The registry row of `tag`, default $CLOSURE_RS_REF, else the registry's default."""
    refs, default = load_registry()
    tag = tag or os.environ.get("CLOSURE_RS_REF") or default
    if tag not in refs:
        raise SystemExit(f"scripts/paths.py: unknown reference '{tag}' (CLOSURE_RS_REF; tags in {REGISTRY})")
    return refs[tag]


def newer_than_default(path: str = REGISTRY) -> list[str]:
    """The tags of the registry rows after the default reference's row. A sync adds the new
    reference's row there and moves the default row to it only at the end (switch-default), so a
    non-empty list means a sync is in progress on this checkout."""
    refs, default = load_registry(path)
    tags = list(refs)
    return tags[tags.index(default) + 1:] if default in tags else []


def selection() -> tuple[str, str | None]:
    """(which reference the scripts use and why, a warning or None). The selection never changes on
    its own: $CLOSURE_RS_REF, else the registry's default row, also while a sync is in progress. The
    warning says so when $CLOSURE_RS_REF is unset and the registry lists a newer reference, so a
    sync branch that compares against the old reference by mistake is told how to select the new
    one."""
    env = os.environ.get("CLOSURE_RS_REF")
    why = "CLOSURE_RS_REF" if env else "the default of scripts/references.tsv"
    line = f"reference {REF.tag} ({why})"
    newer = [] if env else newer_than_default()
    warning = None
    if newer:
        warning = (f"scripts/references.tsv also lists {', '.join(newer)}, newer than its default {REF.tag} "
                   f"(a sync before switch-default): this run uses {REF.tag}; set CLOSURE_RS_REF={newer[-1]} "
                   "to use the new reference")
    return line, warning


REF = reference()
REF_TAG = REF.tag
REF_COMMIT = REF.commit
REF_JAR_SHA256 = REF.jar_sha256
REF_GOLDEN_TAG = REF.golden_tag
REF_SRC = os.path.join(ROOT, REF.src)
REF_RECORDING_WS = os.path.join(ROOT, REF.recording_ws)
REF_JAR = os.path.join(ROOT, REF.jar)
ORACLE_JAR = os.path.join(ROOT, REF.oracle_jar)

if __name__ == "__main__":
    import argparse
    argparse.ArgumentParser(description="Prints the paths and the selected reference that scripts/paths.py "
                                        "resolves (see its module docstring); warns on stderr while the registry "
                                        "lists a reference newer than its default.").parse_args()
    for _k in ("ROOT", "REF_TAG", "REF_COMMIT", "REF_JAR_SHA256", "REF_GOLDEN_TAG", "REF_SRC",
               "REF_RECORDING_WS", "REF_JAR", "ORACLE_JAR"):
        print(f"{_k}={globals()[_k]}")
    _warning = selection()[1]
    if _warning:
        print(f"warning: {_warning}", file=sys.stderr)
