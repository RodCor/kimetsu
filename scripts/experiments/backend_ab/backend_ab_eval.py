#!/usr/bin/env python3
"""2-arm storage.backend A/B eval (graph-lite vs flat) on fill_to_cap.

Loads scripts/retrieval_eval.py and scripts/retrieval_eval_profiles.py
from this repo (or from KIMETSU_SCRIPTS_DIR).
"""

from __future__ import annotations

import argparse
from collections import Counter
import json
import os
from pathlib import Path
import resource
import shutil
import statistics
import subprocess
import sys
import tempfile
import time

def _default_scripts_dir() -> Path:
    """scripts/ in this repo; this file lives in scripts/experiments/backend_ab/."""
    here = Path(__file__).resolve().parent
    for cand in (here, *here.parents):
        if (cand / "retrieval_eval.py").is_file():
            return cand
    return here.parents[1]


SCRIPTS_DIR = Path(os.environ.get("KIMETSU_SCRIPTS_DIR", str(_default_scripts_dir())))
if str(SCRIPTS_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPTS_DIR))

import retrieval_eval as rs  # noqa: E402
import retrieval_eval_profiles as profiles  # noqa: E402

PROFILE_NAME = "backend-ab"
CONFIG_KEYS = (
    "storage.backend",
    "retrieval.level",
    "embedder.enabled",
    "embedder.model",
    "embedder.reranker",
    "broker.rerank_min_score",
    "broker.fusion",
    "broker.normalization",
    "broker.min_semantic_score",
    "broker.max_capsules",
    "broker.session_dedupe",
    "broker.warm_start",
    "kimetsu.use_user_brain",
)
DIFF_FIELDS = ("labels", "rank", "capsules", "empty", "excluded", "error", "skipped")


def build_profile() -> dict:
    base_profile = profiles.bench_profile(rs.EMBEDDER, rs.RERANKER)
    return {
        "base": dict(base_profile["base"]),
        "mcp": dict(base_profile["mcp"]),
        "arms": [
            (
                "graph_lite_fill_to_cap",
                {
                    "embedder.reranker": f'"{rs.RERANKER}"',
                    "broker.rerank_min_score": "0.0",
                    "storage.backend": '"graph-lite"',
                },
                "control: storage.backend=graph-lite, tinybert, broker.rerank_min_score=0.0",
            ),
            (
                "flat_fill_to_cap",
                {
                    "embedder.reranker": f'"{rs.RERANKER}"',
                    "broker.rerank_min_score": "0.0",
                    "storage.backend": '"flat"',
                },
                "treatment: storage.backend=flat, tinybert, broker.rerank_min_score=0.0",
            ),
        ],
    }


def apply_profile() -> dict:
    chosen = build_profile()
    rs.BASE = dict(chosen["base"])
    rs.BINARY_ARMS = list(chosen["arms"])
    rs.MCP_ARGS = dict(chosen["mcp"])
    return chosen


def resolve_configs(binary: str, out_path: Path) -> dict:
    chosen = build_profile()
    log = open(out_path.with_suffix(".log"), "w")
    root = Path(tempfile.mkdtemp(prefix="kimetsu-backend-ab-cfg-"))
    result = {
        "profile": PROFILE_NAME,
        "binary": binary,
        "mcp_args": chosen["mcp"],
        "base_patch": chosen["base"],
        "arms": {},
    }
    try:
        rs.init_workspace(binary, root, log, [])
        result["init_project_toml"] = (root / ".kimetsu" / "project.toml").read_text()
        for arm, patch, knob in chosen["arms"]:
            work = root.parent / f"{root.name}-{arm}"
            shutil.copytree(root, work)
            rs.apply_config(work / ".kimetsu" / "project.toml", patch)
            env = rs.child_env(rs.EMBEDDER)
            cfg = {}
            for key in CONFIG_KEYS:
                completed = subprocess.run(
                    [binary, "config", "get", key],
                    cwd=work,
                    env=env,
                    text=True,
                    capture_output=True,
                    timeout=60,
                )
                cfg[key] = {"value": completed.stdout.strip(), "rc": completed.returncode}
                if completed.returncode:
                    cfg[key]["stderr"] = completed.stderr.strip()[-300:]
            result["arms"][arm] = {
                "knob": knob,
                "patch": patch,
                "env": {
                    key: env.get(key)
                    for key in (
                        "KIMETSU_BRAIN_EMBEDDER",
                        "KIMETSU_INTRA_THREADS",
                        "OMP_NUM_THREADS",
                        "KIMETSU_USER_BRAIN",
                        "KIMETSU_BRAIN_AMBIENT",
                        "FASTEMBED_CACHE_DIR",
                        "HF_HOME",
                    )
                },
                "project_toml": (work / ".kimetsu" / "project.toml").read_text(),
                "config_get": cfg,
                "resolved": {
                    "storage_backend": cfg["storage.backend"]["value"],
                    "retrieval_level": cfg["retrieval.level"]["value"],
                    "embedder_enabled": cfg["embedder.enabled"]["value"],
                    "embedder_model_effective": rs.EMBEDDER,
                    "reranker": cfg["embedder.reranker"]["value"],
                    "rerank_min_score": cfg["broker.rerank_min_score"]["value"],
                    "fusion": cfg["broker.fusion"]["value"],
                    "normalization": cfg["broker.normalization"]["value"],
                    "min_semantic_score": cfg["broker.min_semantic_score"]["value"],
                    "max_capsules_config": cfg["broker.max_capsules"]["value"],
                    "request_floors": profiles.request_floors(
                        chosen["mcp"], cfg, True, rs.EMBEDDER
                    ),
                },
            }
    finally:
        log.close()
        for directory in root.parent.glob(root.name + "*"):
            shutil.rmtree(directory, ignore_errors=True)
    out_path.write_text(json.dumps(result, indent=2, sort_keys=True))
    return result


def load_questions(path: Path, limit: int) -> tuple[list[dict], dict[str, bool]]:
    questions = json.loads(path.read_text())["questions"]
    if limit:
        questions = questions[:limit]
    scored = {q["id"]: bool(q.get("scored", True)) for q in questions}
    return questions, scored


def summarize_rows(rows: list[dict]) -> dict[str, dict]:
    by_arm: dict[str, list[dict]] = {}
    for row in rows:
        by_arm.setdefault(row["arm"], []).append(row)
    out = {}
    for arm, arm_rows in sorted(by_arm.items()):
        scored = [r for r in arm_rows if r.get("scored", True)]
        n_scored = len(scored)
        n_all = len(arm_rows)
        r1 = sum(1 for r in scored if r["rank"] is not None and r["rank"] <= 1) / n_scored if n_scored else 0.0
        r3 = sum(1 for r in scored if r["rank"] is not None and r["rank"] <= 3) / n_scored if n_scored else 0.0
        r8 = sum(1 for r in scored if r["rank"] is not None and r["rank"] <= 8) / n_scored if n_scored else 0.0
        mrr = sum(1.0 / r["rank"] for r in scored if r["rank"] is not None) / n_scored if n_scored else 0.0
        caps = [int(r["capsules"]) for r in arm_rows]
        empty = sum(1 for r in arm_rows if r["empty"])
        hist = {str(k): 0 for k in range(9)}
        for k, v in Counter(caps).items():
            hist[str(k)] = v
        out[arm] = {
            "n_all": n_all,
            "n_scored": n_scored,
            "r1": round(r1, 4),
            "r3": round(r3, 4),
            "r8": round(r8, 4),
            "mrr": round(mrr, 4),
            "empty": empty,
            "empty_rate": round(empty / n_all, 4) if n_all else 0.0,
            "median_capsules": statistics.median(caps) if caps else 0,
            "mean_capsules": round(statistics.mean(caps), 3) if caps else 0.0,
            "capsule_hist_0_8": hist,
        }
    return out


def diff_runs(run1_path: Path, run2_path: Path) -> dict:
    r1 = {(r["dataset"], r["id"], r["arm"]): r for r in map(json.loads, run1_path.read_text().splitlines())}
    r2 = {(r["dataset"], r["id"], r["arm"]): r for r in map(json.loads, run2_path.read_text().splitlines())}
    per_arm: dict[str, dict[str, int]] = {}
    for key in sorted(set(r1) | set(r2)):
        arm = key[2]
        bucket = per_arm.setdefault(arm, {"total": 0, "changed": 0, "only_run1": 0, "only_run2": 0})
        bucket["total"] += 1
        if key not in r2:
            bucket["only_run1"] += 1
            bucket["changed"] += 1
            continue
        if key not in r1:
            bucket["only_run2"] += 1
            bucket["changed"] += 1
            continue
        if any(r1[key].get(f) != r2[key].get(f) for f in DIFF_FIELDS):
            bucket["changed"] += 1
    total_changed = sum(v["changed"] for v in per_arm.values())
    return {
        "run1": str(run1_path),
        "run2": str(run2_path),
        "compared_fields": list(DIFF_FIELDS),
        "total_changed": total_changed,
        "deterministic": total_changed == 0,
        "per_arm": per_arm,
    }


def _summary_without_paths(report: dict) -> dict:
    out = json.loads(json.dumps(report))
    if "determinism" in out:
        out["determinism"] = {
            k: v for k, v in out["determinism"].items() if k not in {"run1", "run2"}
        }
    return out


def check_committed_summaries() -> None:
    """Regenerate committed summaries; they must match aside from box paths."""
    here = Path(__file__).resolve().parent
    cases = (
        ("conv26-summary.json", "run1/locomo-conv26.jsonl", "run2/locomo-conv26.jsonl"),
        ("lme-summary.json", "run1/lme-oracle.jsonl", "run2/lme-oracle.jsonl"),
    )
    for name, rel1, rel2 in cases:
        committed = here / "results" / name
        run1, run2 = here / "results" / rel1, here / "results" / rel2
        if not committed.is_file() or not run1.is_file() or not run2.is_file():
            continue
        r1_rows = [json.loads(line) for line in run1.read_text().splitlines()]
        r2_rows = [json.loads(line) for line in run2.read_text().splitlines()]
        report = {
            "scorer": "scripts/retrieval_eval.py (retrieval-only, not an official judge)",
            "run1": summarize_rows(r1_rows),
            "run2": summarize_rows(r2_rows),
            "determinism": diff_runs(run1, run2),
        }
        expected = json.loads(committed.read_text())
        got = _summary_without_paths(report)
        want = _summary_without_paths(expected)
        assert got == want, f"{name} --summarize-pair regen disagrees (ignoring path fields)"


def self_test() -> int:
    chosen = build_profile()
    arms = dict((a, p) for a, p, _ in chosen["arms"])
    assert set(arms) == {"graph_lite_fill_to_cap", "flat_fill_to_cap"}
    diff = {
        k
        for k in arms["graph_lite_fill_to_cap"].keys() | arms["flat_fill_to_cap"].keys()
        if arms["graph_lite_fill_to_cap"].get(k) != arms["flat_fill_to_cap"].get(k)
    }
    assert diff == {"storage.backend"}, f"expected 1-variable diff, got {diff}"
    assert arms["graph_lite_fill_to_cap"]["storage.backend"] == '"graph-lite"'
    assert arms["flat_fill_to_cap"]["storage.backend"] == '"flat"'
    assert arms["flat_fill_to_cap"]["broker.rerank_min_score"] == "0.0"
    check_committed_summaries()
    print("backend_ab_eval self-test ok")
    return 0


CHUNK_ATTEMPTS = 3


def evaluate_chunk(binary: str, questions: list[dict], tmp: Path, start: int, retries: list[dict]) -> int:
    """Run one chunk; on an MCP timeout rerun the whole chunk from scratch.

    A timeout never skips a question: the chunk is redone in full, every retry is
    logged and recorded in meta, and the run fails after CHUNK_ATTEMPTS.
    """
    for attempt in range(1, CHUNK_ATTEMPTS + 1):
        wall0, mono0 = time.time(), time.monotonic()
        try:
            return rs.evaluate(binary, questions, tmp)
        except TimeoutError as exc:
            event = {
                "chunk": start,
                "attempt": attempt,
                "error": str(exc),
                "at": time.strftime("%Y-%m-%d %H:%M:%S %z"),
                "wall_s": round(time.time() - wall0, 1),
                "monotonic_s": round(time.monotonic() - mono0, 1),
            }
            retries.append(event)
            print(f"CHUNK TIMEOUT {json.dumps(event)}", file=sys.stderr, flush=True)
            tmp.unlink(missing_ok=True)
            if attempt == CHUNK_ATTEMPTS:
                raise
    raise AssertionError("unreachable")


def main() -> int:
    parser = argparse.ArgumentParser(description="Run 2-arm storage.backend A/B eval")
    parser.add_argument("--self-test", action="store_true")
    parser.add_argument("--summarize-pair", nargs=2, type=Path, metavar=("RUN1", "RUN2"))
    parser.add_argument("--bin")
    parser.add_argument("--dataset", type=Path)
    parser.add_argument("--name")
    parser.add_argument("--out", type=Path)
    parser.add_argument("--config-only", action="store_true")
    parser.add_argument("--limit", type=int, default=0)
    parser.add_argument("--chunk", type=int, default=0,
                        help="evaluate N questions per chunk, persist each chunk, skip finished chunks (resumable)")
    args = parser.parse_args()

    if args.self_test:
        return self_test()

    if args.summarize_pair:
        r1_path, r2_path = args.summarize_pair
        r1_rows = [json.loads(line) for line in r1_path.read_text().splitlines()]
        r2_rows = [json.loads(line) for line in r2_path.read_text().splitlines()]
        report = {
            "scorer": "scripts/retrieval_eval.py (retrieval-only, not an official judge)",
            "run1": summarize_rows(r1_rows),
            "run2": summarize_rows(r2_rows),
            "determinism": diff_runs(r1_path, r2_path),
        }
        print(json.dumps(report, indent=2, sort_keys=True))
        return 0

    for flag, val in (("--bin", args.bin), ("--dataset", args.dataset), ("--name", args.name), ("--out", args.out)):
        if val is None:
            parser.error(f"required: {flag}")

    apply_profile()
    questions, scored = load_questions(args.dataset, args.limit)
    binary = str(Path(args.bin).resolve())
    args.out.parent.mkdir(parents=True, exist_ok=True)
    resolve_configs(binary, args.out.parent / f"resolved-config-{args.name}.json")
    if args.config_only:
        return 0

    started = time.time()
    payload = [{k: v for k, v in q.items() if k != "scored"} for q in questions]
    if args.chunk:
        chunk_dir = args.out.parent / f"{args.out.stem}.chunks"
        chunk_dir.mkdir(exist_ok=True)
        rc = 0
        rows = []
        retries: list[dict] = []
        for start in range(0, len(payload), args.chunk):
            part = chunk_dir / f"{start:05d}.jsonl"
            if not part.exists():
                tmp = part.with_suffix(".tmp")
                crc = evaluate_chunk(binary, payload[start:start + args.chunk], tmp, start, retries)
                rc = rc or crc
                tmp.replace(part)
            else:
                print(f"chunk {start} already done, skipping", flush=True)
            rows.extend(json.loads(line) for line in part.read_text().splitlines())
    else:
        rc = rs.evaluate(binary, payload, args.out)
        rows = [json.loads(line) for line in args.out.read_text().splitlines()]
    with args.out.open("w") as handle:
        for row in rows:
            row["dataset"] = args.name
            row["scored"] = scored[row["id"]]
            handle.write(json.dumps(row, sort_keys=True) + "\n")

    scored_rows = [r for r in rows if r["scored"]]
    meta = {
        "dataset": args.name,
        "questions": len(questions),
        "rows": len(rows),
        "rows_scored": len(scored_rows),
        "scorer": "scripts/retrieval_eval.py (retrieval-only, not an official judge)",
        "exit": rc,
        "wall_s": round(time.time() - started, 1),
        "peak_child_rss_mib_rusage": round(resource.getrusage(resource.RUSAGE_CHILDREN).ru_maxrss / 1024, 1),
        "peak_self_rss_mib": round(resource.getrusage(resource.RUSAGE_SELF).ru_maxrss / 1024, 1),
        "profile": PROFILE_NAME,
        "seed": None,
        "seed_note": "no component takes a seed; PYTHONHASHSEED pinned by runner",
        "chunk_retries": retries if args.chunk else [],
    }
    args.out.with_suffix(".meta.json").write_text(json.dumps(meta, indent=2))
    print(json.dumps(meta))
    return rc


if __name__ == "__main__":
    sys.exit(main())
