#!/usr/bin/env bash
# Untimed single-question repro for lme-oracle q 81507db6.
# The as-run box command (2026-11-30 15:51:30 ART) was:
#   export PYTHONHASHSEED=0 FASTEMBED_CACHE_DIR=/workspace/fuse/e0s/model-cache \
#     HF_HOME=/workspace/fuse/e0s/model-cache OPENBLAS_NUM_THREADS=1 HF_HUB_OFFLINE=1
#   D=/workspace/fuse/backend-ab/repro-81507db6
#   nice -n 19 python3 /workspace/fuse/e0s/memcap.py --limit-mib 5120 --interval 2 \
#     --log $D/memcap.log -- \
#     python3 /workspace/fuse/backend-ab/backend_ab_eval.py \
#       --bin /workspace/fuse/e0s/bin/kimetsu-e0s --dataset $D/q.json \
#       --name repro --out $D/out.jsonl
# That pass is recorded in run.log (not committed; wall 10.1 s).
set -euo pipefail
HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
REPO=$(cd "$HERE/../../../.." && pwd)
export PYTHONHASHSEED=${PYTHONHASHSEED:-0}
export OPENBLAS_NUM_THREADS=${OPENBLAS_NUM_THREADS:-1}
export HF_HUB_OFFLINE=${HF_HUB_OFFLINE:-1}
BIN=${BIN:-$REPO/e0s-results/bin/kimetsu}
DATA=${DATA:-$HERE/q.json}
OUT=${OUT:-$HERE/out.jsonl}
MEMCAP=${MEMCAP:-$REPO/scripts/experiments/e0s/memcap.py}
EVAL=${EVAL:-$HERE/../backend_ab_eval.py}
MODEL_CACHE=${MODEL_CACHE:-$REPO/e0s-results/model-cache}
export FASTEMBED_CACHE_DIR="${FASTEMBED_CACHE_DIR:-$MODEL_CACHE}"
export HF_HOME="${HF_HOME:-$MODEL_CACHE}"

date '+start %F %T %z'
nice -n 19 python3 "$MEMCAP" --limit-mib 5120 --interval 2 --log "$HERE/memcap.log" -- \
  python3 "$EVAL" --bin "$BIN" --dataset "$DATA" --name repro --out "$OUT"
date '+end %F %T %z'
