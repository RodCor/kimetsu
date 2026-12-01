#!/usr/bin/env bash
# lme-oracle graph-lite vs flat A/B. Paths from flags or env; see run_common.sh.
SCRIPT_DIR=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
DATASET_NAME=lme-oracle
DATASET_FILE=lme-oracle.json
RUN_LABEL=lme
# shellcheck source=run_common.sh
source "$SCRIPT_DIR/run_common.sh"
