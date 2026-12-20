---
cmd: bcmr check
group: core
sig: <sources>... <destination>
desc: compare source and destination using size, mtime, and blake3
tags: [stable]
order: 4
related: [bcmr copy]
flags:
  - { f: "-r, --recursive",     t: bool,       d: "false", x: "recursively compare directories" }
  - { f: "-e, --exclude",       t: "regex...", d: "—",     x: "exclude paths matching regex" }
  - { f: "-V, --checksum",      t: bool,       d: "false", x: "hash all equal-size pairs, including unchanged timestamps (alias --verify)" }
  - { f: "--no-hash",           t: bool,       d: "false", x: "skip content hashing; flag size-matched, mtime-drifted files as modified" }
  - { f: "--json",              t: bool,       d: "false", x: "emit a structured comparison report" }
  - { f: "--config <PATH>",     t: path,       d: "—",     x: "layer this file over discovered configuration" }
  - { f: "--profile <NAME>",    t: str,        d: "—",     x: "apply named argument defaults; overrides BCMR_PROFILE" }
example:
  - "$ bcmr check -rV project backup/"
  - "BLAKE3 compared 2 file pair(s)."
  - "In sync."
---

Use `-r` for directories. `-V` (`--checksum` or `--verify`) checks regular-file
contents independently of timestamps. Different sizes and types are immediate
differences.

```sh
bcmr copy -r ./src ./backup/
bcmr check --json -rV ./src ./backup/
bcmr copy -r ./src ./renamed
bcmr check --json -rV ./src/. ./renamed/
```

The first copy creates `backup/src` under the parent. The second assumes
`renamed` is a fresh bare path and uses it as the new root. The explicit
`src/.` compares the root contents directly. Multiple sources require an
existing destination directory. Exclusions use the source spelling for both
sides and prune excluded subtrees before following links.

| Mode | Equal-size regular files |
|---|---|
| Default | Hash explicit pairs. Inside directories, hash if mtimes differ or are unavailable |
| `-V` | Hash every pair with BLAKE3 |
| `--no-hash` | Use size and available mtimes only. Unknown times allow a size-only match |

`-V` and `--no-hash` conflict. Remote timestamps can have only second
precision. Count the evidence used via `summary.hashed_files`,
`summary.metadata_matches` and `summary.size_only_matches`.

With `--json` a comparison returns one report. Exit 0 means in sync, 1 means
differences, and 2 means a JSON runtime failure or invalid arguments. Invalid
explicit configuration or profile selection can exit 64. A human-mode runtime
error can also exit 1. An inaccessible file or listing fails the comparison.

Nonempty `added` (source only), `modified` and `missing` (destination only)
arrays carry differences. A completed report can have `status: "success"`
and `in_sync: false`. See the [Agent reference](../docs/ablation/json-schema.md).
