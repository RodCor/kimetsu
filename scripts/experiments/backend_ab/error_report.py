#!/usr/bin/env python3
"""Per-arm error/skip counts and chunk timeout retries for a backend-ab run (reads results only)."""
import json, sys, tempfile
from collections import Counter
from pathlib import Path


def report(paths: list[Path]) -> dict:
    out = {}
    for p in paths:
        rows = [json.loads(l) for l in p.read_text().splitlines()]
        meta = json.loads(p.with_suffix(".meta.json").read_text())
        err, skip, n = Counter(), Counter(), Counter()
        for r in rows:
            n[r["arm"]] += 1
            err[r["arm"]] += bool(r.get("error"))
            skip[r["arm"]] += bool(r.get("skipped"))
        out[str(p)] = {
            "rows_per_arm": dict(n),
            "errors_per_arm": {a: err[a] for a in n},
            "skipped_per_arm": {a: skip[a] for a in n},
            "chunk_retries": meta.get("chunk_retries", []),
            "exit": meta.get("exit"),
        }
    return out


def self_test() -> int:
    with tempfile.TemporaryDirectory() as tmp:
        tmp_path = Path(tmp)
        jsonl = tmp_path / "synth.jsonl"
        rows = [
            {"arm": "graph_lite_fill_to_cap", "error": "", "skipped": False},
            {"arm": "graph_lite_fill_to_cap", "error": "timeout", "skipped": False},
            {"arm": "flat_fill_to_cap", "error": "", "skipped": True},
            {"arm": "flat_fill_to_cap", "error": "", "skipped": False},
            {"arm": "vector", "error": "", "skipped": False},
        ]
        jsonl.write_text("".join(json.dumps(r) + "\n" for r in rows))
        retries = [{"chunk": 0, "attempt": 1, "error": "MCP tools/call timed out"}]
        jsonl.with_suffix(".meta.json").write_text(
            json.dumps({"exit": 0, "chunk_retries": retries})
        )
        got = report([jsonl])[str(jsonl)]
        assert got["rows_per_arm"] == {
            "graph_lite_fill_to_cap": 2,
            "flat_fill_to_cap": 2,
            "vector": 1,
        }, got
        assert got["errors_per_arm"] == {
            "graph_lite_fill_to_cap": 1,
            "flat_fill_to_cap": 0,
            "vector": 0,
        }, got
        assert got["skipped_per_arm"] == {
            "graph_lite_fill_to_cap": 0,
            "flat_fill_to_cap": 1,
            "vector": 0,
        }, got
        assert got["chunk_retries"] == retries, got
        assert got["exit"] == 0, got
    print("error_report self-test ok")
    return 0


def main(argv: list[str]) -> int:
    if argv and argv[0] == "--self-test":
        return self_test()
    if not argv:
        print("usage: error_report.py --self-test | FILE.jsonl ...", file=sys.stderr)
        return 2
    print(json.dumps(report([Path(a) for a in argv]), indent=2, sort_keys=True))
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
