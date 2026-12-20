---
title: JSON and NDJSON for Agents
section: internals
order: 8
---

`--json` writes UTF-8 to stdout. Read one complete line at a time, parse by field
name and allow additional fields. Validate each value with the
[JSON Schema for v1](https://raw.githubusercontent.com/Bengerthelorf/bcmr/v0.8.0/docs/ablation/bcmr-events.schema.json) (Draft 2020-12). It describes this
source tree. Older installed versions and old job logs can omit `schema_version`.

Use a pipe for stdout, with stderr separate. Read through each LF byte and
decode the complete record. A PTY may insert carriage returns during output
processing. Do not treat a bare carriage return as another record boundary.
Line breaks within a path are JSON-escaped, so parsing recovers the name.

## Choose the right completion signal

| Command | Output | Success condition |
|---|---|---|
| `copy`, `move`, `remove` | Zero or more `progress`, `plan` or `target` records, then one `result` | Exit 0 and final `status: "success"` |
| Same commands with `--background` | A `submitted` record with `command`, `job_id`, `pid` and `log` | Submission only. Read the job result with `status ID --watch --json` |
| `check` | One object with `command: "check"` | `status: "success"` means comparison completed. Require `in_sync: true` for equality |
| `status` | An array, including `[]` when empty | Each job has its own `state` |
| `status ID` | One job object with `job_id`, `state` and `latest` | Require `state: "done"` for job success |
| `doctor` | `ok`, `bcmr_version`, `local` and `hosts` | Exit 0 and `ok: true` |
| `ls`, `stat`, `du`, `hash` | One object with `command`, `path` and command-specific fields | Exit 0 |
| `deploy` | A `result` with counts and one entry per host in `targets` | Exit 0 and `failed: 0` |
| `update --check`, `update` | One `result` with version information | Exit 0 and `status: "success"` |

Errors before dispatch, such as an invalid option or an unknown profile, can
produce a generic `result` with `operation: "bcmr"` and no `command`. Handle it
before assuming the success shape. Shell integration, completions and the binary
serve protocol reject `--json`. Help and version output remain text.

### Foreground example

```sh
printf 'bcmr\n' >input
bcmr copy --json -V --reflink=disable input out
```

An example final record, with timing specific to the run, follows.

```json
{"schema_version":1,"type":"result","command":"copy","operation":"Copying","status":"success","dry_run":false,"backend":"local","bytes_done":5,"bytes_total":5,"bytes_transferred":5,"items_done":1,"items_total":1,"duration_secs":0.002,"avg_speed_bps":2500,"verification_requested":true,"verified":true}
```

Consumers can stream without collecting a whole directory's events in RAM.

```python
import json
import subprocess

with subprocess.Popen(
    ["bcmr", "--json", "copy", "-rV", "src", "backup/"],
    stdout=subprocess.PIPE, text=True, encoding="utf-8",
) as proc:
    result = None
    for line in proc.stdout:
        record = json.loads(line)
        if result is not None:
            raise RuntimeError("Unexpected record after the terminal result")
        if record.get("type") == "result":
            result = record
    code = proc.wait()
if code or result is None or result["status"] != "success":
    raise RuntimeError((code, result))
```

If your workflow requires a verified regular-file copy, also require
`result.get("verified") is True`. An incomplete stream, killed process, broken
pipe or missing result has an unknown outcome. Inspect existing destinations
before retrying a mutation. Never pass decoded paths or diagnostics to a shell.

## Path identity

In local recursive previews and check differences, a Unix filename can contain
bytes that are invalid UTF-8. In that case `path` or `destination` contains a
display string and a corresponding `path_bytes_hex` or `destination_bytes_hex`
field contains the original bytes encoded in lowercase hexadecimal. Use those
bytes for comparisons. Two display strings can be identical even when the
filenames differ. Progress `file` is only a label. Explicit CLI operands and
remote transfer names must still be valid UTF-8.

## Progress and byte accounting

- `phase` can be `scanning`, `running` or `finalizing`. During scanning the total
  may grow. Progress is sampled about every 200 ms, plus a changed final
  snapshot. A short operation can skip intermediate phases entirely.
- `command` is stable. `operation` and `file` are display labels. The current
  file can change with each worker update. `file_size` and `file_progress` are
  in bytes. A zero size during selection can mean unknown. `files_found` is a
  scan counter. `items_total` may be absent while selection is incomplete.
- Where file-level reporting is available, `active_count` is the number of
  active file slots, not the configured concurrency or the number of TCP
  connections. Both worker fields can be absent before slots are allocated.
  `active_files` contains at most eight samples, even when `active_count`
  is higher. An empty list can be omitted. Each sample has a
  reusable `slot`, a display-only `file`, `file_size`, `file_progress`,
  `bytes_skipped` and `speed_bps`. An optional `verifying` flag denotes
  observed verification in that slot. Never sum these snapshots to derive
  cumulative totals or infer that a file was published.
- Progress `verification` is optional. `pending` means the verification
  result is outstanding; `verifying` means a check is being observed.
  Missing samples or a change of phase do not prove verification.
- Progress can report `backend` and `fallback: true` for the current
  destination. The final result carries the aggregate `fallback_reasons`.
- `percent` is bounded to 0–100. Reaching 100 still leaves possible hash,
  metadata, publication or move-cleanup errors. Use the final result.
- `bytes_done` counts logical work, including skipped ranges, clones and
  renames. On progress records `bytes_total` is the known phase total. On
  results it mirrors logical work completed. After partial failure a larger
  known estimate appears separately as `bytes_planned`. Bytes processed do
  not establish which files were published.
- `bytes_transferred` is application payload, excluding `bytes_skipped`,
  `bytes_reflinked`, `bytes_renamed` and deletion. It excludes transport headers,
  retries outside bcmr and verification reads. It does not measure physical disk
  writes or compressed network traffic. Sparse zero ranges still contribute
  their logical length. `speed_bps` and `avg_speed_bps` use bytes
  per second. `eta_secs` is omitted when unavailable.
- Copy results may report `directories_prepared` separately from leaf
  `items_done`. This counts explicit directory entries in completed phases,
  including existing directories, not newly created directories or implicit
  parents. An empty tree can have directory work and zero transferred files.
- `verification_requested` records `-V`. `verified: true` is emitted only on
  successful verified data phases. A preview, a native rename or an empty
  selection cannot by itself establish a content check. Metadata and symlink
  targets are outside the regular-file content claim.
- After a failed or cancelled local copy or move of a single regular file,
  `file_state` may report `source` and `destination`. For example:
  `{"source":"matches_initial","destination":"absent"}`. Each value is a
  separate observation at exit. `matches_initial` means the directory entry
  matched its initial identity and metadata, not a content hash. `absent`
  means the path was not found. `unconfirmed` includes replacements and
  inconclusive checks. A missing field carries no assurance. Do not infer that
  a retry or an overwrite is safe from these observations.
- Remote removal counts acknowledged `remote_operands`, including already
  absent operands accepted by `-f`. `bytes_complete: false` means the byte
  totals cover local work only. The remote command does not report every
  descendant of a recursively removed directory.

## Plans, targets and fallback

`--dry-run` emits `type: "plan"` with `action`, `kind`, `path` and, where
applicable, `destination`. A move may include a separate `remove_source` step.
`items_planned` counts emitted actions. When known, `file_size` contributes
to the result's `bytes_planned` for each selected destination. A separate
`remove_source` does not count those bytes again. A preview transfers zero
payload bytes and reserves no destination names.

With repeated `--to`, `target_index` on progress and plan records identifies
the zero-based destination. Progress can include `targets_total`.
Per-target counters can restart. A `target` record
carries `index`, `destination`, `targets_total` and `status`. The final `result`
adds `targets_attempted` and `targets_failed` and covers the whole command,
including source cleanup. Earlier publications can remain after a later failure.
On aggregate failure, the final error category comes from the first failed
target. A handled interrupt instead ends the command with `cancelled`, while
previous `target` events retain their own errors. If the interrupted target
has no completion event, inspect its destination before retrying.

`backend` can be `local`, `serve` (SSH), `direct`, `ssh` (shell), `sftp` or
`mixed`. It can be absent before backend selection. `fallback_reasons` can
include `direct_unavailable`, `reduced_parallelism`, `serve_unavailable`,
`serve_operation_unsupported` or `exec_unavailable`. The last value records
automatic SFTP selection after a successful subsystem handshake. An explicit
`--remote-backend=sftp` does not count as a fallback. Capability discovery
precedes the transfer. A failed publication is never replayed automatically.

A move that copies regular files across filesystems can report `verified: true`
when `-V` succeeds. If any input used native rename, the result omits `verified`.
This includes renames of empty files. A completed local move may read back
both source and destination to protect cleanup even without `-V`. Those checks
do not set `verification_requested` or add payload bytes.

## Comparison

```json
{"command":"check","schema_version":1,"comparison":"checksum","status":"success","in_sync":false,"added":[{"path":"input","size":5,"src_size":5,"is_dir":false}],"summary":{"hashed_files":0,"metadata_matches":0,"size_only_matches":0,"added":1,"modified":0,"missing":0,"total_bytes":5}}
```

`added` means source only. `missing` means destination only. `modified` reports
type or content differences and metadata differences selected by the mode.
Empty arrays are omitted. `summary.total_bytes` adds source file sizes in
`added` and `modified`. It is an estimate before reuse or compression.

| `comparison` | Equal-size regular files |
|---|---|
| `auto` | Hash explicit file pairs and recursive pairs with different or unknown mtimes |
| `checksum` (`-V`) | Hash every equal-size pair |
| `metadata` (`--no-hash`) | Compare available timestamps. If absent, compare size alone |

`hashed_files` counts pairs hashed, including mismatches. `metadata_matches` and
`size_only_matches` identify matches made without reading the file payload.
An inaccessible source, listing or hash is an error. An absent destination is a difference.

## Jobs and failures

A new job log starts with `submitted`. Use the returned `log` path or `status`.
States are `scanning`, `running`, `done`, `failed` and `interrupted`.
`status ID --watch --json` replays the log and exits nonzero after a failed
result. If the writer disappears without a result, the watcher can end with
`{"schema_version":1,"command":"status","type":"watch","status":"writer_dead","pid":1234}`.
A watcher follows its original open log and processes only LF-terminated
records. A final fragment is not a result, even if it parses as JSON.
Stopping the watcher does not cancel the job. Ctrl+C exits 130 and a handled
Unix SIGTERM exits 143, without synthesizing a worker result. Reattach to
read the job's actual outcome. Progress styling never filters JSON events.

`status --gc` and `status --rm --all` return a `removed` count. Single-job
`--rm` returns `removed: true` on success. Cleanup skips unrecognized files,
links, live writers and uncertain process states. Background event reads are
limited to 1 MiB per line. Logs can contain paths and hostnames.

`status: "error"` includes `error` and `error_kind`. Treat the latter as a hint.
Categories include `invalid_input`, `source_not_found`, `source_changed`, `already_exists`,
`permission_denied`, `authentication_failed`, `host_key_verification_failed`,
`confirmation_required`,
`verification_failed`, `cryptographic_error`, `destination_changed`, `cancelled`,
`is_directory`, `deployment_failed` and `io_error`. Allow other categories.

Local identity checks, verified source readback and move cleanup can report
`source_changed`. A short SSH stream or a peer closing the connection early
can instead report `io_error`. A content mismatch with no reliable evidence
about which side changed is a verification failure. These checks do not
freeze a file against concurrent writes. Check the surviving paths before
retrying a failed move.

In JSON mode a runtime error generally exits 2. A completed `check` with
differences or a failed `doctor` report exits 1. Invalid explicit config or
profile selection can exit 64. For `copy`, `move` and `remove`, handled
interruptions exit 130 for Ctrl+C and 143 for Unix SIGTERM. The final
`result` carries `status: "error"` and `error_kind: "cancelled"`. The job
list classifies a cancelled worker as `interrupted`. Check surviving paths
before retrying since completed destinations can remain.

Check process status as well as stdout. Missing, malformed or multiple final
records cannot establish success. SIGKILL and a broken output stream can
prevent a final record. JSON output grants no overwrite or removal approval.
Use `-fy` only for a specifically authorized replacement.
