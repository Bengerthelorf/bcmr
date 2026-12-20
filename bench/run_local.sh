#!/usr/bin/env bash
# Usage: run_local.sh [--sweep] [kind] [bcmr_binary]
set -euo pipefail
here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd -P)
mode=local
default_kind=many-small
if [[ ${1:-} == --sweep ]]; then
    shift
    mode=sweep
    default_kind=many-medium
fi
kind=${1:-$default_kind}
BCMR_BENCH_BIN=${2:-${BCMR:-$here/../target/release/bcmr}}
if [[ $# -gt 2 || ! -f "$BCMR_BENCH_BIN" || ! -x "$BCMR_BENCH_BIN" ]]; then
    echo "Usage: $0 [--sweep] [kind] [executable bcmr binary]" >&2
    exit 2
fi
command -v hyperfine >/dev/null || { echo "Install hyperfine for local comparisons" >&2; exit 1; }
umask 077
work=$(mktemp -d "${TMPDIR:-/tmp}/bcmr-bench.XXXXXXXXXX")
BCMR_BENCH_SRC="$work/src"
BCMR_BENCH_DST="$work/dst"
export BCMR_BENCH_BIN BCMR_BENCH_SRC BCMR_BENCH_DST
cleanup() {
    rm -rf -- "$work/src" "$work/dst"
    # Keep only the reports, or remove an empty workspace after an error.
    rmdir -- "$work" 2>/dev/null || true
}
trap cleanup EXIT
"$here/gen_workload.sh" "$BCMR_BENCH_SRC" "$kind"
echo "bcmr=$("$BCMR_BENCH_BIN" --version)"
echo "report_dir=$work"

# Hyperfine invokes a shell. Expand paths only as quoted variables in that
# shell, so spaces or shell metacharacters in a checkout never become code.
prepare='rm -rf -- "$BCMR_BENCH_DST" && mkdir "$BCMR_BENCH_DST"'
copy='"$BCMR_BENCH_BIN" copy --progress=off -r --no-deref'
paths='"$BCMR_BENCH_SRC/." "$BCMR_BENCH_DST/"'
args=()
if [[ $mode == sweep ]]; then
    for jobs in 1 2 4 8 16 32; do
        args+=(--command-name "bcmr -j$jobs" "$copy -j $jobs $paths")
    done
else
    args+=(
        --command-name "bcmr copy -r" "$copy $paths"
        --command-name "cp -R" "cp -R $paths"
        --command-name "rsync -a" 'rsync -a "$BCMR_BENCH_SRC/" "$BCMR_BENCH_DST/"'
        --command-name "tar | tar" 'set -o pipefail; tar -C "$BCMR_BENCH_SRC" -cf - . | tar -C "$BCMR_BENCH_DST" -xf -'
    )
fi
hyperfine --shell=bash --warmup 1 --runs 5 \
    --export-markdown "$work/$mode-$kind.md" \
    --export-json "$work/$mode-$kind.json" \
    --prepare "$prepare" --cleanup 'diff -qr "$BCMR_BENCH_SRC" "$BCMR_BENCH_DST"' \
    "${args[@]}"
cat "$work/$mode-$kind.md"
