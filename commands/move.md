---
cmd: bcmr move
group: core
sig: <sources>... <destination>
desc: move files; same-device uses rename, cross-device falls back to copy+delete
tags: [stable, core]
order: 2
related: [bcmr copy, bcmr remove]
flags:
  - { f: "-r, --recursive",     t: bool,                 d: "false",      x: "recursively move directories" }
  - { f: "-p, --preserve",      t: bool,                 d: "false",      x: "preserve attributes" }
  - { f: "-f, --force",         t: bool,                 d: "false",      x: "overwrite existing files" }
  - { f: "-y, --yes",           t: bool,                 d: "false",      x: "skip overwrite confirmation prompt" }
  - { f: "-v, --verbose",       t: bool,                 d: "false",      x: "explain what is being done" }
  - { f: "-e, --exclude",       t: "regex...",           d: "—",          x: "exclude paths matching regex" }
  - { f: "-n, --dry-run",       t: bool,                 d: "false",      x: "preview without making changes" }
  - { f: "--to <DEST>",         t: "path...",            d: "—",          x: "fan-out target (repeatable); sources removed only if every target succeeds" }
  - { f: "--no-deref",          t: bool,                 d: "false",      x: "accepted for consistency; moves always preserve symbolic links" }
  - { f: "-V, --verify",        t: bool,                 d: "false",      x: "verify the copy phase; same-device renames do not need a copy phase" }
  - { f: "-C, --resume",        t: bool,                 d: "false",      x: "resume interrupted move (cross-device only)" }
  - { f: "-s, --strict",        t: bool,                 d: "false",      x: "strict hash-verified resume" }
  - { f: "-a, --append",        t: bool,                 d: "false",      x: "verify existing data before allowing source cleanup" }
  - { f: "--sync",              t: bool,                 d: "false",      x: "require durable publication where supported" }
  - { f: "-j, --jobs <N>",      t: int,                  d: "min(CPU,8)", x: "local fallback file workers, 1–128" }
  - { f: "--bandwidth-limit <RATE>", t: str,                 d: "unlimited", x: "share one payload limit across workers and targets, e.g. 10MiB/s" }
  - { f: "--remote-backend",    t: "auto|ssh|sftp",         d: "auto",      x: "choose the SSH command or SFTP subsystem backend" }
  - { f: "--compress",          t: "auto|zstd|lz4|none", d: "auto",       x: "wire compression for remote moves" }
  - { f: "--fast",              t: bool,                 d: "false",      x: "request a fast remote GET on supported routes, -V takes precedence" }
  - { f: "--direct",            t: "ssh|direct",         d: "ssh",        x: "link-preserving remote moves require SSH" }
  - { f: "--progress",          t: "auto|tui|inline|plain|off", d: "auto",  x: "choose the progress display" }
  - { f: "-q, --quiet",         t: bool,                 d: "false",      x: "suppress progress UI; errors only" }
  - { f: "--json",              t: bool,                 d: "false",      x: "emit NDJSON events and a terminal result; remain in foreground" }
  - { f: "-b, --background",    t: bool,                 d: "false",      x: "submit a background job; query with bcmr status" }
  - { f: "--config <PATH>",     t: path,                 d: "—",          x: "layer this file over discovered configuration" }
  - { f: "--profile <NAME>",    t: str,                  d: "—",          x: "apply named argument defaults; overrides BCMR_PROFILE" }
example:
  - "move ./notes ~/archive ……  rename(2)"
  - "complete · 1 path moved"
---

A same-filesystem move can use a native rename. A rename moves no payload
bytes and does not claim a BLAKE3 readback. Copy-based moves can verify data
with `-V`. On an existing regular file, `move --append` checks retained bytes
even with `-f` and without `-V`. A mismatch preserves both files. Before
unlinking a copied local source, bcmr also re-reads the quarantined file and
checks each delivery. Account for these reads on slower media. A move that
mixes verified copies with native renames omits the aggregate `verified` field.

Use `-r` for directories. Specify a named source. Root paths, dot operands
and bare remote home shorthands are refused. Source collisions are rejected
even with `-f`. Remote moves preserve links and do not support explicit direct
TCP on the link-preserving route.

`--json` reports a target event for each completed `--to` attempt. The final
result includes cleanup. Delivery to every target can succeed and cleanup can
still fail. Local copy-based moves record the entries they publish and
recheck them before removing the sources. Unix checks include device, inode
and change time for files. An external writer can still race the last check.
Keep both trees stable until the final result. See
[name collisions](../docs/local-remote-semantics.md#name-collisions).
Add `--background` to submit work and follow it with `status`.

## Source stars

Source paths support `*` locally and remotely. For example:

```bash
bcmr move 'host:reports/report*' ./downloads/
```

Quote patterns for direct bcmr calls. Initialized zsh copy/move wrappers accept
unquoted stars through command-specific `noglob` aliases. Stars do not cross
`/`, hidden names require a leading dot, and directories still require `-r`.
No matches is an error before writes; exact existing paths and destinations
remain literal. Only `*` is expanded. Fan-out resolves matches once, and move
removes only that resolved source set after every target succeeds.


## Destination paths

Existing directories and paths ending in `/` are parent directories, including
missing ones: `bcmr move report.pdf new/parent/` creates `new/parent/report.pdf`.
A single bare missing destination names the new file or directory. Multiple
sources require an existing directory or an explicit trailing `/`.
Dry-run uses the same mapping without creating directories.

Local, remote and fan-out moves preserve excluded paths. Cleanup removes only
the source entries captured before copying, after all required copies succeed.
New or changed entries are retained; a detected source change returns an error.
Moves preserve symbolic links themselves and never remove their targets.
Existing destination directories merge according to the same leaf overwrite
rules as copy. A cross-host or cross-filesystem move is not a whole-tree transaction.
