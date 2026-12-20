---
cmd: bcmr status
group: system
sig: "[job_id] [options]"
desc: inspect explicit --background jobs (scanning / running / done / failed / interrupted)
tags: [stable]
order: 3
related: [bcmr copy, bcmr move, bcmr remove]
flags:
  - { f: "<job_id>", t: str,  d: "—",     x: "specific job id, or omit for list of recent jobs" }
  - { f: "--json",   t: bool, d: "false", x: "structured wrapper for scripts" }
  - { f: "--watch",  t: bool, d: "false", x: "requires job_id; follow its log until the terminal result" }
  - { f: "--progress", t: "auto|tui|inline|plain|off", d: "auto", x: "with --watch, choose inline, line-by-line replay, or result only" }
  - { f: "--rm",     t: bool, d: "false", x: "remove an inactive log or use --all for inactive jobs" }
  - { f: "--all",    t: bool, d: "false", x: "with --rm, target recognized inactive job logs" }
  - { f: "--gc",     t: bool, d: "false", x: "drop job logs older than the 7d retention" }
  - { f: "--config <PATH>", t: path, d: "—", x: "layer this file over discovered configuration" }
example:
  - "764dee358ff4   running       78%"
  - "2c9a1f40d1ea   done         100%"
  - "3f8a5dd0c012   interrupted    —"
---

When `bcmr copy/move/remove` runs with `--background`, the command detaches to a
background process. Add `--json` for a structured submission descriptor containing
the platform-specific log path. `bcmr status` reads those NDJSON logs and
classifies each job:

- `scanning` — walking source tree, no byte moved yet
- `running` — in transfer phase
- `done` — finished with `status:"success"`
- `failed` — finished with `status:"error"` (error preserved in log)
- `interrupted` — pid gone, no terminal event written (crash / SIGKILL / OOM)

The list form of `--json` returns an array, including `[]` when empty. With
one ID it returns a job snapshot. `--watch --json` replays complete events and
exits nonzero for a failed job or a writer that vanished without a result.
The `submitted` event alone only confirms submission.

On a live terminal `bcmr status ID --watch` follows the latest sample in
place. A completed job goes straight to its receipt. `--progress=plain`
and redirected output replay the log as text. `--progress=off` keeps just
the result. `--json` always replays complete events, regardless of style.
An interrupted watch exits 130 for Ctrl+C or 143 for a handled Unix SIGTERM.
It neither cancels the worker nor writes a result on the worker's behalf.

A new job and `--gc` remove recognized inactive logs older than seven days.
Cleanup skips links, unrelated files and logs whose writer may still be alive.
Use `BCMR_JOBS_DIR` to select a private, user-controlled log directory.
Job files can contain path names. Log event reads are limited to 1 MiB per line.

`--all` requires `--rm` and cannot name a job. `--gc` cannot be combined
with `--rm` or `--all`; `--watch` cannot be combined with cleanup flags.
