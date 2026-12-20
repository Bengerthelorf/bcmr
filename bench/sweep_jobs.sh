#!/usr/bin/env bash
# Usage: sweep_jobs.sh [kind] [bcmr_binary]
set -eu
exec "$(dirname -- "$0")/run_local.sh" --sweep "$@"
