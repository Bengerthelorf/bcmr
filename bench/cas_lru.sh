#!/usr/bin/env bash
# Usage: cas_lru.sh [bcmr_binary] [--caps 16 32 64 128 256] [--rounds 3]
# Launch an isolated local server for each cache size. No SSH host is used.
set -eu
exec python3 "$(dirname -- "$0")/compare_transfer.py" --cache-sweep "$@"
