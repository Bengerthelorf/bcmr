---
title: Remote Copy (SSH)
section: guide
order: 5
---

BCMR supports copying files to and from remote hosts using SCP-like syntax over SSH.

## Syntax

### Source stars

Copy and move expand `*` in local or remote source paths. Quote patterns when
calling bcmr directly so your shell passes them through:

```bash
bcmr copy 'mini_m2:/Users/snaix/Downloads/deecamp中期检查*' ~/Downloads/
bcmr copy 'host:~/reports/report*' ./downloads/
```

After evaluating `bcmr init zsh --cmd b`, `bcp` and `bmv` also accept unquoted
stars. Their command-specific `noglob` aliases leave zsh's `NOMATCH` setting
and other commands unchanged. Reload initialization after upgrading.

`*` matches zero or more characters in one path component; it does not cross
`/`. Hidden names require a leading dot, and matching directories still
require `-r`. No matches is an error before copying. An exact existing path
is kept literal, including a filename containing `*`; destinations are always
literal. Only `*` has pattern meaning (`?`, brackets and recursive `**` are
not additional pattern operators). Fan-out resolves one shared source snapshot.

For remaining differences from scp, see [scp compatibility](./scp-compatibility.md).

```bash
# Upload: local → remote
bcmr copy local_file.txt user@host:/remote/path/

# Download: remote → local
bcmr copy user@host:/remote/file.txt ./local/

# Recursive upload
bcmr copy -r local_dir/ user@host:/remote/path/

# Recursive download
bcmr copy -r user@host:/remote/dir/ ./local/
```

## Paths outside the home directory

Ordinary SSH transfers access files using the SSH login user's filesystem
permissions, including absolute paths on mounted disks and symlinks from the
home directory to those disks. No extra copy option or installation setting is
needed. Relative paths (`host:file`, `host:.`, `host:`) still refer to the remote
home directory; `~/` keeps its usual meaning.

The client starts `bcmr serve --root /` for SSH transfers to POSIX hosts and
resolves relative protocol paths against the remote home directory. Update the
computer running `bcmr copy` / `bcp` to receive this behavior; updating only the
remote executable does not change an older client's launch command. Standalone
`bcmr serve` over stdin/stdout defaults to the home directory. The per-process
`--root DIR` option restricts paths and symlinks to `DIR`. Filesystem permissions
continue to apply.

### Local test listener

The hidden `bcmr serve --listen` interface has **no peer authentication**.
It accepts loopback addresses only and requires an existing, dedicated
`--root` directory. Filesystem roots, the home directory and its ancestors
are rejected. Any local process that can reach this socket can read or write
in that directory. Use disposable test data on a trusted machine. Never expose
or forward the socket. The previous `BCMR_UNSAFE_LAN_LISTEN` override is
disabled. For remote transfers use SSH, which can negotiate authenticated
direct TCP without opening this test listener.

## Parallel Transfers

Transfer multiple files concurrently with the `-P` flag:

```bash
# Upload 4 files in parallel
bcmr copy -P 4 file1.bin file2.bin file3.bin file4.bin user@host:/remote/

# Recursive upload with 8 workers
bcmr copy -r -P 8 ./large_dataset/ user@host:/data/

# Download multiple files in parallel
bcmr copy -P 3 user@host:/data/a.bin user@host:/data/b.bin ./local/
```

`-P` and `[scp] parallel_transfers` set a limit of 1–128 (default 4).
Ordinary serve pools reuse connections across files. Single-file uploads use
one data session. A direct download of at least 64 MiB can split the file across
sessions, including with `-V`. The final checksum covers the assembled file.

```sh
bcmr copy --direct=direct -P 4 -V 'host:disk.img' ./disk.img
bcmr copy --direct=ssh -P 1 -V 'host:disk.img' ./disk.img
BCMR_SFTP_REQUESTS=1 bcmr copy --remote-backend=sftp -V 'restricted:disk.img' ./
```

Try each example with an unused destination. An unavailable direct connection
can fall back to serve over SSH. A partial pool can keep its healthy connections.
A cryptographic failure stops the operation. Once payload transfer begins,
BCMR does not replay it on another backend. See [transfer backends](./transfer-backends.md)
for SFTP window tuning and unsupported combinations.

[Inline progress](./progress-display.md) shows the negotiated backend and active
files. A striped download is still one file. Plain output summarizes the whole
command. JSON includes the chosen `backend` and optional `fallback_reasons`.

## Compression

BCMR has **two separate** compression layers. Know the difference:

### SSH-Level (legacy SSH path)

When the remote doesn't have bcmr installed and transfers fall back
to SSH shell streaming, the SSH transport can use zlib. Configure in
`[scp]` of the config file:

| Value | Behavior |
|-------|----------|
| `"auto"` | Enable compression if >30% of transfer bytes are compressible by extension (default) |
| `"force"` | Always enable SSH compression |
| `"off"` | Never compress |

In `auto` mode, files with known compressed extensions (`.gz`, `.zip`, `.mp4`, `.jpg`, etc.) are counted as incompressible. If the majority of bytes are already compressed, compression is skipped to avoid CPU overhead.

### Wire-Level (serve protocol, `--compress`)

When both sides speak the [serve protocol](#serve-protocol-accelerated-transfers),
per-block LZ4 or Zstd compression is negotiated in the handshake.
Compression ratios and CPU costs vary by data and platform. Use `none` to
disable serve frame compression.

| `--compress` mode | Caps advertised | Negotiated result |
|---|---|---|
| `auto` (default) | LZ4 + Zstd | Zstd-3 if both peers agree, else LZ4, else raw |
| `zstd` | Zstd only | Zstd-3 if server also has it, else raw |
| `lz4` | LZ4 only | LZ4 if server also has it, else raw |
| `none`/`off` | none | raw `Data` frames only |

If a compressed block would exceed 95% of its original size, the sender
uses the raw block. See [wire compression measurements](/ablation/wire-protocol#experiment-12-wire-compression-across-real-hosts).

## Serve Protocol (Accelerated Transfers)

Compatible peers use wire version 2 over persistent SSH sessions or an
explicitly requested encrypted direct data channel. Planning, attribute work
and staged publication can still require SSH commands. If serve is unavailable
or incompatible, eligible operations can fall back to SSH shell streams.

### Installing bcmr on Remote

```bash
# Deploy bcmr to a remote host
bcmr deploy user@host

# Upgrade a system installation (sudo can prompt in an interactive terminal)
bcmr deploy user@host --path /usr/local/bin/bcmr --sudo

# Independent deployment to multiple hosts with shared options
bcmr deploy A100 4090 --path /usr/bin/bcmr --sudo
```

`bcmr deploy` detects each host's OS and architecture. Matching platforms receive the local executable; other platforms download the matching asset from the release with the local version number.

Version checks and post-install verification use the selected installation path (default `~/.local/bin/bcmr`), independently of another installation on PATH. Installed and skipped results show both the selected path/version and the PATH-resolved path/version, with a warning if PATH selects another executable. Use `--path` to upgrade that specific installation.

Hosts run sequentially. A failed host does not stop later hosts; the final summary lists installed, skipped and failed results. Any failure gives a nonzero exit status. Rerunning skips selected installations already at the local version.

`--sudo` uses a native SSH terminal for password authentication when stdin and stderr are terminals. Non-interactive and `--json` runs use `sudo -n` and report missing passwordless permissions. SSH login still uses configured keys in batch mode.

Deployment checks the release archive against the matching SHA-256 manifest
when downloading. It hashes the staged executable before invoking `--version`
as the login user. A missing or mismatched checksum stops installation. The
manifest and archive share the release channel. See [deploy](https://github.com/Bengerthelorf/bcmr/blob/main/commands/deploy.md).

### Verifying remote transfers

```sh
bcmr copy -V local_file.txt user@host:/backup/
bcmr check -V local_file.txt user@host:/backup/
```

`copy -V` checks file content before publishing each destination. With
`bcmr serve`, a verified download compares the local staged file with a
fresh hash of the remote source after receipt. This adds disk reads, not
another full download.

SFTP, mixed-source copies and relays compare the transferred content with
both a fresh source read and the staged destination. A remote source can
therefore cross the network twice. Verification reads are outside the
payload limiter and do not increment `bytes_transferred`. Wait for the
final result, even when the progress bar reaches 100%.

Do not edit source files in place during a transfer. Detected changes stop
publication of the affected file; these checks do not create a snapshot.
A native rename during `move -V` is not a content check. Cancellation does
not roll back files already published.

### Atomic Upload and Overwrite Policy

Serve PUT is no-clobber by default. The overwrite decision is
carried on protocol v2 and enforced again by the server:

```bash
# Fails if report.pdf already exists remotely
bcmr copy report.pdf user@host:/backup/

# Durable atomic replacement (requires negotiated serve CAP_SYNC)
bcmr copy --force --yes --sync report.pdf user@host:/backup/

# Explicit verification before publication
bcmr copy --force --yes --verify report.pdf user@host:/backup/
```

The server receives into a private handle-bound transaction,
validates the declared length and hash, and only then publishes the
file. An interrupted forced replacement retains the old final path.
Pipelined directory uploads keep this property per file.

Legacy SSH uploads also use a private stage, including resumed writes. Uploads with `-p` or `-V`
finalize attributes and verification in a private stage before publication.
Those SSH-assisted final renames cannot provide checked directory fsync:
`--sync` therefore refuses legacy uploads, link-preserving uploads, and uploads
combining `--sync` with `-p` or `-V`, before any destination writes. Ordinary
serve uploads require every connection to negotiate `CAP_SYNC`; a missing
capability fails explicitly. Synced downloads sync local publication on Unix.

Copy follows links by default; `--no-deref` preserves link objects, including
dangling links. Move always preserves link objects. The link-preserving remote
route uses SSH helpers and refuses `--direct direct`; dry-run can still preview
these operations. See [local and remote behavior](./local-remote-semantics.md)
for exclusions, directory attributes, move cleanup and platform boundaries.

Single-file striped PUT is currently disabled in production because
independent connections cannot yet join the same server-owned
transaction. `-P N` still parallelizes files in recursive batches;
it does not trade away crash safety to stripe one upload.

### Content-Addressed Dedup (`CAP_DEDUP`)

The serve protocol includes block-level dedup: uploads ≥ 16 MiB
first exchange BLAKE3 hashes of each 4 MiB block, and the server
only asks for the blocks it doesn't already have in its local
content-addressed store (CAS). The CAS path is governed by
[`BCMR_CAS_DIR` / `BCMR_CAS_CAP_MB`](/guide/configuration#environment-variables).

In 0.7.1, Linux/macOS serve caches are private and scoped to the captured root directory
identity. Different roots cannot reuse each other's blocks, and all served-root
namespaces share one capacity budget, separate from the local CAS. The first
upload after upgrading warms this scoped cache. Other platforms, including FreeBSD and Windows, request all
blocks without caching them. Unavailable or unsafe cache storage disables this
optional acceleration while ordinary transfers continue.

Deduplication applies to eligible transfers when negotiated. The client
streams normally if the manifest would be too large. A bandwidth limit can
also disable this shortcut. A cache hit avoids sending the corresponding
payload, while metadata and integrity traffic remain.

```bash
bcmr copy build/artifact.bin user@host:/deploy/
bcmr copy build/artifact.bin user@host:/deploy/alt-name.bin
```

See the [dedup experiment](/ablation/wire-protocol#experiment-11-content-addressed-dedup-for-repeat-put)
for the protocol trace.

### Fast Mode (`--fast`)

`--fast` requests a server-side GET without the normal content hash. It is
off by default. `-V` takes precedence and suppresses this request. Measure
before enabling it. See [the fast-path experiments](/ablation/wire-protocol#experiment-14-cap-fast-real-numbers).

## How It Works

- Uses your existing SSH configuration (`~/.ssh/config`, keys, etc.)
- Validates SSH connectivity before starting transfers
- **Serve mode**: launches `bcmr serve --root /` on remote via SSH, communicates via binary protocol over stdin/stdout
- **Legacy mode** uses a private ControlMaster socket scoped to this command.
  Set `BCMR_SSH_NO_MULTIPLEX=1` to disable reuse. See [SSH options](./ssh-options.md).

- **Serve pool**: explicitly disables ControlMaster so parallel
  members are independent TCP/cipher streams even when user SSH
  config enables multiplexing
- Probes silent SSH sessions every 15 seconds and closes them after
  20 unanswered probes; slow sessions with continuing traffic remain
  valid
- Synced downloads resolve the deepest existing directory prefix
  once before durable creation. Existing symlinked home or storage
  prefixes work; a broken symlink still fails without creating data
  at an ambiguous destination
- Streams data through SSH with progress tracking
- Supports both upload and download directions

:::callout[Limitations]{kind="warn"}
- Remote-to-remote transfers stream through this client; see [transfer backends](./transfer-backends.md).
- Resume (`-C`) on serve fast path: single-file uploads are supported natively. Recursive directory uploads and downloads with `--resume/--strict/--append` fall back to legacy mode automatically.
- A killed upload in a shared writable destination directory may
  retain an empty private `.bcmr.receive.*` recovery directory.
  BCMR refuses unsafe name-based cleanup in a raceable namespace.
:::

## Path Detection

BCMR detects remote paths by the `[user@]host:path` format. These patterns are recognized as local paths and will not trigger remote mode:

- Absolute paths (`/path/to/file`)
- Relative paths (`./file`, `../file`)
- Home directory (`~/file`)
- Windows drive letters (`C:\file`)

See [local/remote behavior](./local-remote-semantics.md) for destination rules and remaining differences.

See [transfer backends](./transfer-backends.md) for mixed sources, aggregate bandwidth limits and SFTP-only accounts.
