#!/usr/bin/env python3
"""Per-arm error/skip counts and chunk timeout retries for a backend-ab run (reads results only)."""
import json, sys
from collections import Counter
from pathlib import Path
out = {}
for p in map(Path, sys.argv[1:]):
    rows = [json.loads(l) for l in p.read_text().splitlines()]
    meta = json.loads(p.with_suffix(".meta.json").read_text())
    err, skip, n = Counter(), Counter(), Counter()
    for r in rows:
        n[r["arm"]] += 1; err[r["arm"]] += bool(r.get("error")); skip[r["arm"]] += bool(r.get("skipped"))
    out[str(p)] = {"rows_per_arm": dict(n), "errors_per_arm": {a: err[a] for a in n},
                   "skipped_per_arm": {a: skip[a] for a in n}, "chunk_retries": meta.get("chunk_retries", []),
                   "exit": meta.get("exit")}
print(json.dumps(out, indent=2, sort_keys=True))
