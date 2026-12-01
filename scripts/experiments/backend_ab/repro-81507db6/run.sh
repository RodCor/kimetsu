#!/usr/bin/env bash
set -euo pipefail
export PYTHONHASHSEED=0 FASTEMBED_CACHE_DIR=/workspace/fuse/e0s/model-cache HF_HOME=/workspace/fuse/e0s/model-cache OPENBLAS_NUM_THREADS=1 HF_HUB_OFFLINE=1
D=/workspace/fuse/backend-ab/repro-81507db6
date '+start %F %T %z'
nice -n 19 python3 /workspace/fuse/e0s/memcap.py --limit-mib 5120 --interval 2 --log $D/memcap.log -- \
  python3 /workspace/fuse/backend-ab/backend_ab_eval.py --bin /workspace/fuse/e0s/bin/kimetsu-e0s --dataset $D/q.json --name repro --out $D/out.jsonl
date '+end %F %T %z'
