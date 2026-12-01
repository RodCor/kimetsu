#!/usr/bin/env bash
# Three timed reps of q 81507db6 via timed.py. The committed timed.log is the
# as-run output of that sequence (wrapper on eval dbdb3ecc, box paths).
#   graph-lite brain_context: 1.04s, 1.04s, 1.32s
#   flat brain_context:       0.87s, 0.87s, 1.03s
set -euo pipefail
HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
REPO=$(cd "$HERE/../../../.." && pwd)
export PYTHONHASHSEED=${PYTHONHASHSEED:-0}
export OPENBLAS_NUM_THREADS=${OPENBLAS_NUM_THREADS:-1}
export HF_HUB_OFFLINE=${HF_HUB_OFFLINE:-1}
BIN=${BIN:-$REPO/e0s-results/bin/kimetsu}
DATA=${DATA:-$HERE/q.json}
MEMCAP=${MEMCAP:-$REPO/scripts/experiments/e0s/memcap.py}
MODEL_CACHE=${MODEL_CACHE:-$REPO/e0s-results/model-cache}
export FASTEMBED_CACHE_DIR="${FASTEMBED_CACHE_DIR:-$MODEL_CACHE}"
export HF_HOME="${HF_HOME:-$MODEL_CACHE}"
export EVAL="${EVAL:-$HERE/../backend_ab_eval.py}"

for i in 1 2 3; do
  echo "== rep $i"
  nice -n 19 python3 "$MEMCAP" --limit-mib 5120 --interval 2 --log "$HERE/memcap.log" -- \
    python3 "$HERE/timed.py" --bin "$BIN" --dataset "$DATA" --name repro --out "$HERE/rep$i.jsonl"
done
