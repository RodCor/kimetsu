#!/usr/bin/env bash
# locomo-conv26 graph-lite vs flat A/B. Paths from flags or env; see run_common.sh.
SCRIPT_DIR=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
DATASET_NAME=locomo-conv26
DATASET_FILE=locomo-conv26.json
RUN_LABEL=conv26
# shellcheck source=run_common.sh
source "$SCRIPT_DIR/run_common.sh"
