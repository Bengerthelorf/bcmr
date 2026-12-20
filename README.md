<div align="center">

<img src="img/icon.svg" width="128" height="128" alt="BCMR">

# BCMR

**Better Copy Move Remove — A modern, safe CLI tool for file operations with progress display, resume, and remote copy.**

[![Crates.io](https://img.shields.io/crates/v/bcmr?style=for-the-badge&color=blue)](https://crates.io/crates/bcmr)
&nbsp;
[![Documentation](https://img.shields.io/badge/Documentation-Visit_→-2ea44f?style=for-the-badge)](https://app.snaix.homes/bcmr/)
&nbsp;
[![Homebrew](https://img.shields.io/badge/Homebrew-Available-orange?style=for-the-badge)](https://github.com/Bengerthelorf/bcmr#install)

[中文版](README_zh.md)

<br>

![BCMR downloads four files in parallel below the command, then leaves one BLAKE3-verified result](img/demo.gif)

[Inline progress](https://app.snaix.homes/bcmr/docs/progress-display/) · Direct over loopback, capped at 4 MiB/s for the recording.

<br>

### [📖 Read the Full Documentation →](https://app.snaix.homes/bcmr/)

Installation, shell integration, CLI reference, configuration, and more.

</div>

---

## Choose the guarantees you need

```sh
bcmr copy -rn project backup/             # inspect the selection
bcmr copy -rV project backup/             # verify regular-file contents
bcmr check -rV project backup/            # include files with unchanged mtimes
bcmr copy --json -V report host:archive/  # one final result for the command
```

- **Integrity.** Set `-V` for BLAKE3 readback verification. The default copy
  allows filesystem fast paths. Default recursive `check` can trust matching
  size and mtime. Use `check -rV` when content equality matters.
- **Recovery.** Choose `-C` to reuse validated checkpoints when available or
  `-s` to hash an existing prefix. BCMR may copy again if it lacks proof.
  Local `copy --append` without `-V` or `-s` trusts size alone. Use it only
  for a prefix you independently trust.
- **Publication.** Transfers stage regular files before replacing a destination.
  `--sync` requests durable publication on supported routes. An incompatible
  route fails explicitly. A multi-file copy or move can leave completed files
  after an error. `-f` cannot resolve competing source names.
- **Remote work.** SSH is the default. Compatible peers can use `bcmr serve`
  with optional direct encrypted TCP. The CLI can also stream through the SSH
  shell or use the SFTP subsystem. See [transfer backends](docs/transfer-backends.md).
- **Automation.** `--json` keeps the command in the foreground. Only
  `--background` submits a job. Inspect the final result and exit status,
  including after `bcmr status ID --watch --json`. See the [Agent contract](docs/ablation/json-schema.md)
  and [JSON Schema](docs/ablation/bcmr-events.schema.json).

BCMR deduplication works on whole 4 MiB blocks. For rolling deltas or archive
semantics, check the requirements of the source and destination filesystems.
On local Unix copies, explicit `-p` applies ordinary source permissions and
can broaden a private destination's mode. See [local permissions](docs/local-remote-semantics.md).
Portable `-p` covers permissions and timestamps. Source ACLs, hardlink topology
and arbitrary extended attributes are outside this cross-host guarantee.

[Run the benchmarks on your link](bench/README.md) · [Initial review timings (M4)](bench/results/2026-12-macos-arm64.json) · [Inline comparison (M2)](bench/results/2026-12-macos-m2-inline.json)

## Highlights

- [Inline progress](docs/progress-display.md) stays below your command. Short jobs
  leave only a result. Longer jobs show the backend, rate and ETA, with active
  files when copying in parallel. `tui` is an alias of `inline`. `auto` falls
  back to a plain summary in pipes. `off` hides progress, not confirmations.
  `--json` selects structured events independently.
- `bcmr status ID --watch` follows a background job in the same inline
  display. Ctrl+C stops watching without cancelling the job. Use
  `--progress=plain` to replay the log line by line.
- `-j` controls local file workers (default up to 8). `-P` limits remote
  parallelism (default 4). Both accept 1–128. SFTP uses a separate bounded
  window of 32 requests. `BCMR_SFTP_REQUESTS=1` selects serial I/O.
- Serve peers can negotiate Zstd or LZ4 compression and content-addressed
  deduplication. `--bandwidth-limit` shares a payload budget across workers.
- Dry runs, overwrite prompts, source-relative exclusions and link handling
  use the selected file tree. See [local and remote behavior](docs/local-remote-semantics.md).

## Install

### Homebrew (macOS / Linux)

```bash
brew install Bengerthelorf/tap/bcmr
```

Upgrade an existing Homebrew installation with:

```bash
brew update
brew upgrade Bengerthelorf/tap/bcmr
```

Use Homebrew for upgrades; `bcmr update --check` can still check release availability. The built-in updater preserves Homebrew ownership and directs managed installations back to brew.

### Install script (macOS / Linux)

Run `bash install.sh` from a reviewed checkout. The installer verifies the
download against the selected release's `sha256sums.txt`. The checksum list
comes from the same channel as the artifact and cannot independently
authenticate its publisher.

### Windows and Cargo

With a Rust toolchain installed, use the following command. For a prebuilt
Windows ZIP, compare `Get-FileHash -Algorithm SHA256` with the matching filename
and digest in the release manifest before extraction.

```sh
cargo install bcmr --locked
```

### Pre-built Binaries

Download from [Releases](https://github.com/Bengerthelorf/bcmr/releases/latest) — available for Linux (x86_64/ARM64), macOS (Intel/Apple Silicon), Windows (x86_64/ARM64), and FreeBSD.

### From Source

```bash
git clone https://github.com/Bengerthelorf/bcmr.git
cd bcmr
cargo build --release
```

## Quick Start

```bash
# Copy files
bcmr copy document.txt backup/
bcmr copy -r projects/ backup/

# Move files
bcmr move old_file.txt new_location/
bcmr move -r old_project/ new_location/

# Remove files
bcmr remove -r old_project/
bcmr remove -i file1.txt file2.txt    # interactive

# Dry run — preview without changes
bcmr copy -r -n projects/ backup/

# Resume interrupted copy
bcmr copy -CV large_file.iso /backup/

# Remote copy via SSH
bcmr copy local.txt user@host:/remote/
bcmr copy user@host:/remote/file.txt ./

# Parallel SSH transfers
bcmr copy -P 4 *.bin user@host:/backup/
bcmr copy -P 8 -r project/ user@host:/backup/

# Check differences between source and destination
bcmr check -rV src/ dst/

# JSON output for AI agents / scripts
bcmr copy --json -r src/ dst/         # streaming NDJSON progress
bcmr check --json -rV src/ dst/        # structured diff output
bcmr copy --background --json -r src/ dst/  # detached job descriptor + log
```

### Shell Integration

```bash
# Add to ~/.zshrc or ~/.bashrc:
eval "$(bcmr init zsh --cmd b)"    # creates bcp, bmv, brm

# Or replace native commands:
eval "$(bcmr init zsh --cmd '')"   # creates cp, mv, rm
```

> **Need help?** Check the [Getting Started](https://app.snaix.homes/bcmr/docs/getting-started) guide, or browse the full [Documentation](https://app.snaix.homes/bcmr/).

## Configuration

Create `~/.config/bcmr/config.toml`:

```toml
update_check = "off"     # "off" (default, no network), "quiet", or "notify"

[progress]
style = "auto"          # "auto", "tui", "inline", "plain", or "off"

[progress.theme]
bar_gradient = ["#A78AF5", "#CDBDFF"]
bar_complete_char = "━"
bar_incomplete_char = "─"
border_color = "#596078"

[copy]
reflink = "auto"         # "auto", "force", or "disable" ("never" also works)
sparse = "auto"          # "auto", "force", or "disable" ("never" also works)

[scp]
parallel_transfers = 4   # default number of parallel SSH workers
compression = "auto"     # "auto", "force", or "off"
```

## Contributing

Issues and PRs welcome! See [GitHub Issues](https://github.com/Bengerthelorf/bcmr/issues).

## Prior Art & Acknowledgments

bcmr stands on the shoulders of work that defined what "file
transfer over SSH" should feel like:

- **[mscp](https://github.com/upa/mscp)** (GPL-3.0) — the
  parallel-SSH-connections pattern that lets `bcmr copy
  -P N` scale past scp's single-stream crypto ceiling
  (see [Experiment 19](https://app.snaix.homes/bcmr/internals/wire-protocol)).
  bcmr's implementation is an independent reimplementation of
  the concept in Rust, **not a derivative work** — no code was
  copied, only the architectural idea (open N independent SSH
  sessions, stripe files across them). Copyright protects
  expression, not algorithms (17 USC 102(b) and analogous
  provisions in other jurisdictions), so our Apache-2.0 license
  stands.
- **[HPN-SSH](https://www.psc.edu/hpn-ssh-home/)** — the
  enlarged-window and NONE-cipher patches that showed how
  constrained a stock OpenSSH data path really is. bcmr doesn't
  require HPN patches, but the diagnosis of "SSH single-stream
  crypto is the ceiling" is theirs.
- **`cp` / `mv` / `rm` / `rsync` / `scp`** — the user experience
  we benchmark against and try to earn a place alongside. The
  `docs/ablation` experiments cite specific comparisons where
  we win, lose, or draw.

## License

Apache-2.0 © [Zane Leong](https://github.com/Bengerthelorf)
