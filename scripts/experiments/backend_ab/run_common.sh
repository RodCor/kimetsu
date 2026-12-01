# Shared runner for run_conv26.sh and run_lme.sh. Sourced, not executed.
# Paths come from flags or env; defaults are repo-relative. As-run box
# values are in as-run.env and README.md.
#
# Environment: BIN DATA RESULTS MEMCAP MODEL_CACHE EVAL
#              FASTEMBED_CACHE_DIR HF_HOME HF_HUB_OFFLINE PYTHONHASHSEED
#              OPENBLAS_NUM_THREADS
set -euo pipefail

REPO=$(cd "$SCRIPT_DIR/../../.." && pwd)

usage() {
  cat <<USAGE
Usage: $0 [options]

  --bin PATH          kimetsu binary (env BIN)
  --data PATH         dataset JSON (env DATA)
  --results DIR       output directory (env RESULTS)
  --memcap PATH       memcap.py (env MEMCAP)
  --model-cache DIR   FASTEMBED_CACHE_DIR / HF_HOME (env MODEL_CACHE)
  --eval PATH         backend_ab_eval.py (env EVAL)
  --show-config       print resolved paths and exit
  --self-test         check repo-relative defaults and env overrides
  -h, --help

Defaults (repo-relative):
  BIN          \$REPO/e0s-results/bin/kimetsu
  DATA         \$REPO/e0-data/${DATASET_FILE}
  RESULTS      \$REPO/backend-ab-results
  MEMCAP       \$REPO/scripts/experiments/e0s/memcap.py
  MODEL_CACHE  \$REPO/e0s-results/model-cache
  EVAL         $SCRIPT_DIR/backend_ab_eval.py

The as-run box values that produced the committed results are in as-run.env.
USAGE
}

die() { echo "[$(date '+%Y-%m-%d %H:%M:%S %z')] FAIL: $*" >&2; exit 2; }

parse_args() {
  SHOW_CONFIG=0
  SELF_TEST=0
  while [[ $# -gt 0 ]]; do
    case $1 in
      --bin) BIN=$2; shift 2 ;;
      --data) DATA=$2; shift 2 ;;
      --results) RESULTS=$2; shift 2 ;;
      --memcap) MEMCAP=$2; shift 2 ;;
      --model-cache) MODEL_CACHE=$2; shift 2 ;;
      --eval) EVAL=$2; shift 2 ;;
      --show-config) SHOW_CONFIG=1; shift ;;
      --self-test) SELF_TEST=1; shift ;;
      -h|--help) usage; exit 0 ;;
      *) die "unknown argument: $1" ;;
    esac
  done
}

apply_defaults() {
  BIN=${BIN:-$REPO/e0s-results/bin/kimetsu}
  DATA=${DATA:-$REPO/e0-data/$DATASET_FILE}
  RESULTS=${RESULTS:-$REPO/backend-ab-results}
  MEMCAP=${MEMCAP:-$REPO/scripts/experiments/e0s/memcap.py}
  MODEL_CACHE=${MODEL_CACHE:-$REPO/e0s-results/model-cache}
  EVAL=${EVAL:-$SCRIPT_DIR/backend_ab_eval.py}
}

show_config() {
  printf 'repo=%s\nbin=%s\ndata=%s\nresults=%s\nmemcap=%s\nmodel_cache=%s\neval=%s\ndataset=%s\n' \
    "$REPO" "$BIN" "$DATA" "$RESULTS" "$MEMCAP" "$MODEL_CACHE" "$EVAL" "$DATASET_NAME"
}

self_test() {
  local script=$1
  # Unset overrides so defaults are the ones a bare checkout would get.
  local got
  got=$(env -u BIN -u DATA -u RESULTS -u MEMCAP -u MODEL_CACHE -u EVAL \
    bash "$script" --show-config)
  echo "$got" | grep -qx "bin=$REPO/e0s-results/bin/kimetsu" || die "default BIN wrong: $got"
  echo "$got" | grep -qx "data=$REPO/e0-data/$DATASET_FILE" || die "default DATA wrong: $got"
  echo "$got" | grep -qx "results=$REPO/backend-ab-results" || die "default RESULTS wrong: $got"
  echo "$got" | grep -qx "memcap=$REPO/scripts/experiments/e0s/memcap.py" || die "default MEMCAP wrong: $got"
  echo "$got" | grep -qx "model_cache=$REPO/e0s-results/model-cache" || die "default MODEL_CACHE wrong: $got"
  echo "$got" | grep -qx "eval=$SCRIPT_DIR/backend_ab_eval.py" || die "default EVAL wrong: $got"
  got=$(BIN=/tmp/bin-env DATA=/tmp/data-env RESULTS=/tmp/out-env \
    MEMCAP=/tmp/memcap-env MODEL_CACHE=/tmp/cache-env EVAL=/tmp/eval-env \
    bash "$script" --show-config)
  echo "$got" | grep -qx "bin=/tmp/bin-env" || die "BIN override failed: $got"
  echo "$got" | grep -qx "data=/tmp/data-env" || die "DATA override failed: $got"
  echo "$got" | grep -qx "results=/tmp/out-env" || die "RESULTS override failed: $got"
  echo "$got" | grep -qx "memcap=/tmp/memcap-env" || die "MEMCAP override failed: $got"
  echo "$got" | grep -qx "model_cache=/tmp/cache-env" || die "MODEL_CACHE override failed: $got"
  echo "$got" | grep -qx "eval=/tmp/eval-env" || die "EVAL override failed: $got"
  got=$(env -u BIN -u DATA -u RESULTS -u MEMCAP -u MODEL_CACHE -u EVAL \
    bash "$script" --bin /tmp/bin-flag --data /tmp/data-flag \
      --results /tmp/out-flag --memcap /tmp/memcap-flag \
      --model-cache /tmp/cache-flag --eval /tmp/eval-flag --show-config)
  echo "$got" | grep -qx "bin=/tmp/bin-flag" || die "flag override failed: $got"
  echo "$got" | grep -qx "results=/tmp/out-flag" || die "flag RESULTS failed: $got"
  echo "backend_ab $DATASET_NAME runner self-test ok"
}

run_eval() {
  export PYTHONHASHSEED=${PYTHONHASHSEED:-0}
  export OPENBLAS_NUM_THREADS=${OPENBLAS_NUM_THREADS:-1}
  export HF_HUB_OFFLINE=${HF_HUB_OFFLINE:-1}
  export FASTEMBED_CACHE_DIR="${FASTEMBED_CACHE_DIR:-$MODEL_CACHE}"
  export HF_HOME="${HF_HOME:-$MODEL_CACHE}"

  [[ -x $BIN || -f $BIN ]] || die "missing binary $BIN (pass --bin or set BIN; see README.md to build 262f17de)"
  [[ -f $DATA ]] || die "missing data $DATA (pass --data or set DATA; see scripts/prepare_e0_data.py)"
  [[ -f $EVAL ]] || die "missing eval $EVAL"
  [[ -f $MEMCAP ]] || die "missing memcap $MEMCAP"

  mkdir -p "$RESULTS/run1" "$RESULTS/run2"

  echo "[$(date -u '+%Y-%m-%d %H:%M:%S UTC')] backend-ab $RUN_LABEL start pid=$$ nice=$(nice)"
  echo "  binary: $BIN sha256=$(sha256sum "$BIN" | awk '{print $1}')"
  echo "  data:   $DATA sha256=$(sha256sum "$DATA" | awk '{print $1}')"
  echo "  eval:   $EVAL sha256=$(sha256sum "$EVAL" | awk '{print $1}')"
  echo "  memcap: $MEMCAP (5 GiB, nice 19)"

  local pass
  for pass in run1 run2; do
    echo "[$(date '+%Y-%m-%d %H:%M:%S %z')] $pass/$DATASET_NAME start (MemAvailable $(awk '/MemAvailable/{printf "%d MiB", $2/1024}' /proc/meminfo))"
    nice -n 19 python3 "$MEMCAP" --limit-mib 5120 --interval 2 --log "$RESULTS/$pass/memcap-$RUN_LABEL.log" -- \
      python3 "$EVAL" \
        --bin "$BIN" \
        --dataset "$DATA" \
        --name "$DATASET_NAME" \
        --out "$RESULTS/$pass/$DATASET_NAME.jsonl" --chunk 10
    echo "[$(date '+%Y-%m-%d %H:%M:%S %z')] $pass/$DATASET_NAME done"
  done

  python3 "$EVAL" --summarize-pair \
    "$RESULTS/run1/$DATASET_NAME.jsonl" \
    "$RESULTS/run2/$DATASET_NAME.jsonl" \
    | tee "$RESULTS/${RUN_LABEL}-summary.json"
  echo "[$(date '+%Y-%m-%d %H:%M:%S %z')] backend-ab $RUN_LABEL complete"
}

parse_args "$@"
apply_defaults
if [[ $SELF_TEST -eq 1 ]]; then
  self_test "$0"
  exit 0
fi
if [[ $SHOW_CONFIG -eq 1 ]]; then
  show_config
  exit 0
fi
run_eval
