#!/usr/bin/env bash
# An SSH test host is required. Use --help for arguments.
set -eu
exec python3 "$(dirname -- "$0")/network.py" compress "$@"
