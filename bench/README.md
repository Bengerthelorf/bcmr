# Transfer benchmarks

Build each version with `cargo build --release --locked`. Run the commands below
from the project root with Python 3.9 or newer and Bash. Pass an absolute binary
path when benchmarking a checkout in a different directory.

## Compare two builds without an SSH account

```sh
python3 bench/compare_transfer.py /path/to/before target/release/bcmr \
  --rounds 5 --cases dense dense-verify sparse small check startup \
  move-tree move-tree-force direct direct-verify download upload
```

Each case runs a warm-up for each variant, rotates the order and writes one
JSON object with individual times and medians. Output byte comparisons occur
after the timer stops. Direct TCP uses loopback and a local bootstrap shim.
The SFTP fixture uses a local OpenSSH `sftp-server` and delays each response
by `--delay-ms` (default 8). Unavailable SFTP cases are reported on stderr.
These timings exclude SSH login and physical network behavior.
The sparse fixture writes 1 MiB of data every 32 MiB. Use
`--sparse-stride-mib 8` to reproduce the original pattern. Compare
`allocated_bytes` with `logical_bytes` before interpreting the results:
some filesystems fill short gaps on close.

The two move cases time same-volume directory renames with and without
`-fy`. Both require JSON byte accounting, verify the directory identity and
every file against a separate tree, then move the fixture back for the next run.

The [initial M4 sample](results/2026-12-macos-arm64.json) compares against
the base commit. The [M2 inline sample](results/2026-12-macos-m2-inline.json)
compares the transferred review binary **after** those first changes against
the inline build, both on the same M2. They are not interchangeable baselines.
Both reports include workload sizes, binary hashes and raw measurements.
Cache and storage conditions can change these numbers substantially.

To repeat the M2 workload with two saved builds:

```sh
python3 bench/compare_transfer.py /path/to/pre-inline /path/to/inline \
  --files 1600 --rounds 7 --local-mib 128 --sparse-stride-mib 32 \
  --cases move-tree move-tree-force startup small check dense dense-verify \
  sparse direct direct-verify download upload
```

`single` and `serial` are controls using the second binary, not the first.
Compare Direct with `-P 1` before choosing higher concurrency on a new link.

## Measure terminal traffic

On POSIX, pass two trusted binaries. The first can be a build with the
previous full-screen TUI. The second should be the inline build.

```sh
python3 bench/compare_terminal.py /path/to/before /path/to/inline --columns 96
python3 bench/compare_terminal.py /path/to/before /path/to/inline --columns 38
```

The benchmark opens a private 20-row PTY per command. Both binaries receive
`--progress=tui`; the candidate also runs plain, JSON and off. Four workers
copy four 512 KiB files with `-V`, cloning disabled and a shared 1 MiB/s cap.
The script checks terminal restoration and compares files outside the timer.
It rotates the order and reports five samples per mode after a warm-up.

`pty_bytes` counts bytes read from the PTY. `csi` counts escape sequences
starting with ESC and `[`, including style changes. Neither is network traffic.
`cpu_secs` counts child CPU time for the whole command, not the terminal
emulator. Elapsed time includes launching and draining the PTY. This is a
display comparison, not a throughput benchmark.

## Exercise a real link

Only run these commands against an explicit, trusted test account with
noninteractive SSH access. The account needs a POSIX shell, a writable
`/tmp` and a SHA-256 utility. Uploads can populate its normal block cache
and trigger normal server eviction. Use an isolated account for cache tests.

```sh
python3 bench/network.py download test-host --mib 512 --workers 1 2 4 8 --rounds 3
bench/run_fast.sh test-host --mib 256
bench/run_remote.sh test-host mixed --mib 64
bench/dedup_demo.sh test-host --mib 64
```

Download requests verified, uncompressed direct TCP. Compare each row's
`backend` and `fallback_reasons` before attributing gains to parallelism.
The fast GET comparison intentionally omits `-V` during timing. Each command
checks the local and remote file contents independently with SHA-256 outside
the timed section. Output includes logical MiB/s. Measure NIC counters
separately for on-wire throughput. Compression tests generate fresh bytes
for each sample to avoid cache hits, while the dedup demo repeats a payload.

Each invocation creates a fresh private directory and checks its ownership
marker before cleanup. Cleanup targets only the known benchmark filenames.
If interrupted, check any reported path before removing leftover files.

## Local filesystem and cache

```sh
bench/run_local.sh codebase-like
bench/sweep_jobs.sh codebase-like
bench/cas_lru.sh --caps 16 32 64 128 256 --rounds 3
```

The first two commands use Hyperfine and retain Markdown and JSON reports
in the printed private directory. Other workloads are `many-small`,
`many-medium` and `single-large`. The largest uses 2 GiB for the source plus
space for a copy. `gen_workload.sh` only accepts a new output directory.

The cache sweep starts local `bcmr serve` processes through a test shim
and supplies a different private `BCMR_CAS_DIR` for each capacity. It uses
no external SSH service and never purges the user's cache. Server eviction
occurs before a PUT. A completed upload may leave the observed cache larger
than the eviction threshold.
