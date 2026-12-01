#!/usr/bin/env bash
set -euo pipefail

export PYTHONHASHSEED=0
# match the e0s eval env: local model cache (no per-question HF download), single-threaded BLAS
export FASTEMBED_CACHE_DIR=/workspace/fuse/e0s/model-cache HF_HOME=/workspace/fuse/e0s/model-cache OPENBLAS_NUM_THREADS=1 HF_HUB_OFFLINE=1
BIN="/workspace/fuse/e0s/bin/kimetsu-e0s"
MEMCAP="/workspace/fuse/e0s/memcap.py"
DATA="/workspace/fuse/e0/data/lme-oracle.json"
EVAL="/workspace/fuse/backend-ab/backend_ab_eval.py"
RES="/workspace/fuse/backend-ab/results"

mkdir -p "$RES/run1" "$RES/run2"

echo "[$(date -u '+%Y-%m-%d %H:%M:%S UTC')] backend-ab lme start pid=$$ nice=$(nice)"
echo "  binary: $BIN sha256=$(sha256sum "$BIN" | awk '{print $1}')"
echo "  data:   $DATA sha256=$(sha256sum "$DATA" | awk '{print $1}')"
echo "  eval:   $EVAL sha256=$(sha256sum "$EVAL" | awk '{print $1}')"
echo "  memcap: $MEMCAP (5 GiB, nice 19)"

for pass in run1 run2; do
  echo "[$(date '+%Y-%m-%d %H:%M:%S %z')] $pass/lme-oracle start (MemAvailable $(awk '/MemAvailable/{printf "%d MiB", $2/1024}' /proc/meminfo))"
  nice -n 19 python3 "$MEMCAP" --limit-mib 5120 --interval 2 --log "$RES/$pass/memcap-lme.log" -- \
    python3 "$EVAL" \
      --bin "$BIN" \
      --dataset "$DATA" \
      --name lme-oracle \
      --out "$RES/$pass/lme-oracle.jsonl" --chunk 10
  echo "[$(date '+%Y-%m-%d %H:%M:%S %z')] $pass/lme-oracle done"
done

python3 "$EVAL" --summarize-pair \
  "$RES/run1/lme-oracle.jsonl" \
  "$RES/run2/lme-oracle.jsonl" \
  | tee "$RES/lme-summary.json"
echo "[$(date '+%Y-%m-%d %H:%M:%S %z')] backend-ab lme complete"
