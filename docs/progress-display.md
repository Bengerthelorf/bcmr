---
title: Progress Display
section: guide
order: 4
---

For `copy`, `move` and `remove`, BCMR draws below the command you typed.
It never switches to another screen or takes over your keyboard. Short jobs
usually leave only the result. Longer jobs show the work in progress and
collapse when the command finishes.

## Choose an output mode

| Option | When to use it |
|---|---|
| `--progress=auto` | Default. Use `progress.style` from [configuration](./configuration.md), otherwise inline where possible. |
| `--progress=inline` | Request live progress on the current terminal, regardless of the configured style. |
| `--progress=tui` | Compatibility spelling for `inline`. No full-screen mode. |
| `--progress=plain` | Keep a final summary in the log, without color or cursor movement. Diagnostics go to stderr. |
| `--progress=off` | Suppress progress. `-q` also suppresses verbose file messages. |
| `--json` | Emit [NDJSON events](./ablation/json-schema.md) on stdout, even with `-q` or `--progress=off`. This is a separate switch, not a progress style. |

Live modes start in plain mode if stdout is redirected, the terminal is
unsuitable (`TERM=dumb` or `unknown`), or the window is smaller than 26 × 3.
`NO_COLOR=1` disables color, not motion. Use `plain` for a static log.
`-v` keeps per-file messages in scrollback. Previews and required confirmations
are not progress; interactive removal does not compete with a live display.

## Follow a background job

`bcmr status ID --watch` uses the same inline layout. It shows the latest
sample, not a replay of old progress frames. If updates stop, it shows
`Waiting for job update` rather than an old speed. A finished job goes
straight to the result. Ctrl+C stops **only the watcher**, not the job.

For this command, `--progress=plain` or a pipe replays the log as text;
`--progress=off` keeps the final result. `--json` replays all complete events.

## Read the live display

BCMR v0.8.0 in tmux, recorded with a bandwidth cap so you can follow each step.
On slower connections, `Preparing transfer` or `Connecting` shows elapsed time
without guessing a backend or percentage.

[![A single local copy at 96 columns: two progress rows show the speed, ETA, and pending BLAKE3 check.](./images/inline-single.png)](./images/inline-single.png)

A short delay avoids flashing a bar for a fast copy. `Scanning` counts entries
before the total is known. A narrow window moves speed and ETA onto their own
row. An unavailable estimate is a dash, not a promise of immediate completion.

[![At 38 columns the speed and ETA move below the progress bar. The byte count and Local stay visible.](./images/inline-compact.png)](./images/inline-compact.png)

[![Four parallel downloads at 96 columns, with a shared progress bar, individual file speeds and Direct as the active backend.](./images/inline-parallel.png)](./images/inline-parallel.png)

[Watch the recording](./images/demo.gif) · `fixture` is a loopback peer, limited to 4 MiB/s for this example.

<details>
<summary>Commands used in the recording</summary>

```sh
bcmr copy -V --bandwidth-limit=2MiB clip.mov exports/
bcmr copy -rV -P 4 --direct=direct --bandwidth-limit=4MiB fixture:footage ./archive/
```

</details>

The top bar covers the current transfer. The second row shows logical bytes,
completed items and the backend actually used. A direct request is not proof
of a direct connection. A fallback is identified when reported by the transport.
For concurrent files, at most six rows are shown, fewer in a short window.
The active count can be higher. Names are shortened by terminal cell width.
When two visible labels would match, BCMR tries to keep the part that differs,
such as a shot number or the end of the parent directory name. Control
characters are escaped. Resizing can cause the terminal itself to reflow
older lines in scrollback.

When space is tight, the active count can move next to the rate. The final
line prioritizes the verification outcome and remote route over timing.
`SSH/serve` is the compact form of `SSH (serve)`, distinct from the SSH shell.

**100% is not success.** `Finalizing` can include verification, publication or
other work. `BLAKE3 pending` means a check was requested; `Verifying BLAKE3`
indicates a reported check in progress. Only the command result can confirm it.

```text
  ✓ Downloaded 4 files · 24 MiB · 8.02s · avg 3.0 MiB/s · Direct · BLAKE3 verified
```

## Results and interruptions

```text
Done: 2.00 MiB in 1.03s | 1 item | avg 1.93 MiB/s | verified | Local
```

A directory-only copy reports `Prepared`, not verified file content. `Reused`
means an existing file supplied all the logical bytes. A failure keeps the
reason and any file state that can be checked:

```text
❯ bcmr move -V --append notes.md archive/
  ✗ Error moving 'notes.md': Verification failed for 'archive/notes.md'
    Source kept. Original destination still present.
```

The plain summary uses logical size. Rates use application payload per second,
excluding reused prefixes, clones, renames and deletions. They do not measure
disk or wire traffic. `verified` concerns checked regular-file content, not
metadata or link targets. A native rename alone is not a content check.
A failed command can print `Stopped`. For scripts, require a successful final
`result` and a zero exit code. Check `verified` separately when required.

For a single local file, inline and plain errors can include the source and
destination state. JSON exposes these observations as [`file_state`](ablation/json-schema.md).
`Source kept` refers to the original entry and its metadata, not a fresh hash.

At an overwrite or removal prompt, type `y` and press Enter to confirm.
Enter alone declines. End-of-input cancels the operation, even after a
partial answer. It does not undo earlier removals confirmed with `-i`.

Ctrl+C requests cancellation (exit 130). A handled Unix SIGTERM exits 143.
On Unix, Ctrl+Z suspends a foreground transfer and `fg` resumes it. A local
move attempts to restore a source isolated for removal. Completed files may
remain after a later failure. The renderer reports surviving paths only when
it can check them. Neither SIGKILL nor a power loss can run cleanup.
