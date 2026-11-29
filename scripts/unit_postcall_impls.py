#!/usr/bin/env python3
"""Language-neutral post-call-state equality (FORMAT.md "Post-call state: neutral equality").

  python3 scripts/unit_postcall_impls.py [--check]

Lists every container `impl` that occurs in any record's testFieldsAfter (and in the testFields
entries a descriptor checks through testFieldsAfterAlso) and classifies it as ORDERED or UNORDERED.
--check exits 1 when an impl occurs that the table does not classify, so the neutral equality rule
can never silently meet an unknown container, or when the Rust replay's list of unordered
containers (UNORDERED in crates/testing/src/replay/replay_main.rs) is not this one; the message
names the records that hold an unknown impl and what to edit. The unit-install step of
scripts/upstream_sync.py runs --check. Also offers neutral_equal(a, b) for a non-Java harness to
reuse as the reference implementation of the rule.
"""
import argparse, gzip, json, os, re, sys, collections

# The checkout this script lives in (also a git worktree): the corpus is tracked there.
ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
REC = f"{ROOT}/corpus/unit/records"
# The Rust replay's copy of UNORDERED (crates/testing ReplayMain#compare).
RUST_TABLE = "crates/testing/src/replay/replay_main.rs"

# Iteration order is insertion order, sequence order or sorted order: independent of hash codes.
ORDERED = {
    "java.util.ArrayList", "java.util.ArrayDeque", "java.util.LinkedHashSet", "java.util.LinkedHashMap",
    "java.util.TreeMap", "java.util.TreeSet", "java.util.Collections$EmptyList",
    "com.google.common.collect.ImmutableEnumSet",  # enum ordinal order
    "java.util.Collections$UnmodifiableRandomAccessList",
    "com.google.common.collect.RegularImmutableList", "com.google.common.collect.SingletonImmutableList",
    "com.google.common.collect.RegularImmutableSet", "com.google.common.collect.SingletonImmutableSet",
    "com.google.common.collect.RegularImmutableMap", "com.google.common.collect.RegularImmutableBiMap",
    "com.google.common.collect.SingletonImmutableBiMap",
    "com.google.common.collect.StandardTable$Row", "com.google.common.collect.StandardTable$RowMap",
    "com.google.common.collect.LinkedHashMultimap$ValueSet",
    "com.google.protobuf.LazyStringArrayList", "com.google.protobuf.ProtobufArrayList",
}
# Iteration order depends on Java hash codes (or on which multimap backs the view): compare unordered.
UNORDERED = {
    "java.util.HashMap", "java.util.HashSet",
    "com.google.common.collect.HashBiMap", "com.google.common.collect.HashBiMap$Inverse",
    "com.google.common.collect.AbstractMapBasedMultimap$WrappedSet",
    "com.google.common.collect.AbstractMapBasedMultimap$AsMap",
    # FORMAT.md "Neutral encodings": a Guava Table is {"table": [[row, column, value],
    # ...], "impl": ...}; HashBasedTable iterates rows and columns in hash order.
    "com.google.common.collect.HashBasedTable",
    # Collections.newSetFromMap: iterates in its map's order. The records hold one, the
    # identity-keyed `internedTypes` of JSTypeRegistry's BuiltinTypeInterner (an IdentityHashMap,
    # in identity-hash order), in the registry dumps whose descriptors skip the registry.
    "java.util.Collections$SetFromMap",
}
ORDERED |= {"com.google.common.collect.TreeBasedTable"}  # sorted rows and columns


def canon(v):
    return json.dumps(neutral(v), sort_keys=True, separators=(",", ":"))


def neutral(v):
    """Projection used by the neutral equality: drops `impl`, sorts unordered containers."""
    if isinstance(v, list):
        return [neutral(x) for x in v]
    if not isinstance(v, dict):
        return v
    impl = v.get("impl")
    if "list" in v:
        return {"list": [neutral(x) for x in v["list"]]}
    if "set" in v:
        items = [neutral(x) for x in v["set"]]
        if impl in UNORDERED:
            items = sorted(items, key=lambda x: json.dumps(x, sort_keys=True))
        return {"set": items}
    if "map" in v:
        ents = [[neutral(k), neutral(x)] for k, x in v["map"]]
        if impl in UNORDERED:
            ents = sorted(ents, key=lambda e: json.dumps(e[0], sort_keys=True))
        return {"map": ents}
    if "table" in v:
        cells = [[neutral(r), neutral(c), neutral(x)] for r, c, x in v["table"]]
        if impl in UNORDERED:
            cells = sorted(cells, key=lambda e: json.dumps(e[:2], sort_keys=True))
        return {"table": cells}
    return {k: neutral(x) for k, x in v.items()}


def neutral_equal(a, b):
    return canon(a) == canon(b)


def rust_unordered():
    """The impls of the Rust replay's UNORDERED list, or None when the list is not found."""
    with open(os.path.join(ROOT, RUST_TABLE), encoding="utf-8") as f:
        m = re.search(r"const UNORDERED: &\[&str\] = &\[(.*?)\];", f.read(), re.S)
    return set(re.findall(r'"([^"]+)"', m.group(1))) if m else None


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--check", action="store_true",
                    help="exit 1 when an impl is not classified or the Rust replay's table differs")
    a = ap.parse_args()
    seen = collections.Counter()
    where = collections.defaultdict(list)  # impl -> first places: (record file, line, field path)

    def walk(v, stem, line, path):
        if isinstance(v, dict):
            if "impl" in v:
                seen[v["impl"]] += 1
                if len(where[v["impl"]]) < 3:
                    where[v["impl"]].append((stem, line, path))
            for k, x in v.items():
                walk(x, stem, line, f"{path}.{k}")
        elif isinstance(v, list):
            for i, x in enumerate(v):
                walk(x, stem, line, f"{path}[{i}]")

    for fn in sorted(os.listdir(REC)):
        stem = fn.split(".")[0]
        with gzip.open(os.path.join(REC, fn), "rt", encoding="utf-8") as fh:
            for n, line in enumerate(fh):
                r = json.loads(line)
                if r.get("testFieldsAfter"):
                    walk(r["testFieldsAfter"], stem, n, "testFieldsAfter")
                    walk(r.get("testFields"), stem, n, "testFields")
    unknown = sorted(k for k in seen if k not in ORDERED and k not in UNORDERED)
    for k, n in seen.most_common():
        print(f"{n:8d} {'ORDERED' if k in ORDERED else 'UNORDERED' if k in UNORDERED else 'UNKNOWN'} {k}")
    print("unknown impls:", unknown)
    if not a.check:
        return 0
    problems = []
    for k in unknown:
        places = "; ".join(f"corpus/unit/records/{s}.jsonl.gz line {n}: {p}" for s, n, p in where[k])
        problems.append(f"unclassified container impl {k} ({seen[k]} occurrences, first in {places})")
    rust = rust_unordered()
    if rust is None:
        problems.append(f"{RUST_TABLE}: no `const UNORDERED: &[&str]` list found")
    elif rust != UNORDERED:
        for k in sorted(UNORDERED - rust):
            problems.append(f"{RUST_TABLE}: UNORDERED lacks {k}, which this script's UNORDERED has")
        for k in sorted(rust - UNORDERED):
            problems.append(f"{RUST_TABLE}: UNORDERED has {k}, which this script's UNORDERED lacks")
    if problems:
        print("\n".join(problems), file=sys.stderr)
        print("To fix: look up how the Java class iterates. Add it to ORDERED in scripts/unit_postcall_impls.py "
              "when its order is insertion, sequence, sorted or enum order; add it to UNORDERED when the order "
              "depends on hash codes (or on another container's order that does), and then also to the "
              f"UNORDERED list of {RUST_TABLE} (the Rust replay's neutral equality) and to rule 3 of "
              "corpus/unit/FORMAT.md \"Post-call state: neutral equality\". Say in a comment which field holds "
              "it. Then run the check again (a sync: scripts/upstream_sync.py <tag> --from unit-install).",
              file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
