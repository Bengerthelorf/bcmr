---
title: Transfer Backends
section: guide
order: 12
---

bcmr supports temporary connections, mixed sources, client-mediated
relay and subsystem-only SFTP accounts.

```bash
bcmr copy --ssh-port 2222 --ssh-identity ~/.ssh/temp file 'host:~/new/'
bcmr copy --bandwidth-limit 10MiB/s -P 4 'host:large' ./
bcmr copy local.txt 'A100:remote.txt' ./Downloads/
bcmr copy -r -V 'A100:results' '4090:~/archive/'
bcmr move --remote-backend=sftp -p 'restricted:report' ./Downloads/
bcmr copy 'scp://user@[::1]:2222/tmp/report%20one' ./
```

`--remote-backend=auto` probes remote execution once per connection identity and
uses SFTP when exec is unavailable and a real subsystem handshake succeeds.
`ssh` explicitly selects serve/shell; `sftp` connects only to the subsystem.
Authentication/network errors remain distinct. Global SSH options apply before
patterns, completion, deployment diagnostics and background execution.

Remote transfers never require the [standalone local test listener](./remote-copy.md#local-test-listener).
That interface has no peer authentication and accepts only loopback clients
with an explicit, restricted root.

## Throughput and fallback

| Workload | Start with | Constrained alternative |
|---|---|---|
| Many files | `-P 4` on a compatible serve peer | `-P 1` for a host with a low session limit |
| Large verified download | `--direct=direct -P 4 -V` if the peer is reachable | `--direct=ssh -V` through a jump host or firewall |
| SFTP-only account | `--remote-backend=sftp` | `BCMR_SFTP_REQUESTS=1` for serial subsystem I/O |
| Shared link | `--bandwidth-limit=10MiB/s` | Lower the aggregate budget without disabling verification |

`-P` is a ceiling of 1–128, default 4. A single upload uses one data session.
A direct download of at least 64 MiB can use separate ranges, with roughly
16 MiB per stream and at most `-P` connections. The client verifies a staged
`-V` download before publishing. No single upload is striped across writers.

The client can use fewer successfully opened sessions. When direct setup is
unavailable, the ordinary route can try serve over SSH, then shell transfer
on a compatible operation. A cryptographic failure is fatal. Once payload
work begins, errors are returned without replay on another backend.
`--json` records `backend` and any `fallback_reasons`. Automatic selection of
SFTP records `exec_unavailable`. Host-key failures stop discovery and new
serve connections, even when some pool members authenticated successfully.
Noninteractive login failures also stop selection. An interactive SSH session
can still use a password when an optional batch-only serve probe cannot.
Legacy SSH can share one private control socket within a command. A later
invocation authenticates again. If a safe socket path is unavailable, BCMR
opens individual connections. Use `BCMR_SSH_NO_MULTIPLEX=1` to disable reuse.

An SFTP window defaults to 32 requests of up to 32 KiB each, or 1 MiB of
payload per full window. Set `BCMR_SFTP_REQUESTS` to 1–128. A short middle read
switches subsequent reads to one request at a time. The client correlates
out-of-order replies by ID. It drains ordinary status errors and discards
connections after invalid framing, transport loss or cancellation. Selected
metadata probes are batched. `-P` does not change this subsystem window.

SSH control responses are capped at 1 MiB, shell directory listings at 64 MiB
per command, and serve LIST responses at 16 MiB per frame. A truncated or
oversized reply is an error. Narrow the requested subtree when needed.

## Bandwidth accounting

The aggregate limiter counts delivered uncompressed application payload bytes
per second. `10KiB` is 10 × 1024 B/s; `10kB` is 10 × 1000 B/s. A bare positive
integer means B/s; an optional `/s` is accepted. Protocol/SSH overhead, metadata,
verification reads and validated resume-prefix reuse are excluded. All workers
and fan-out targets share a budget; same-filesystem move rename transfers no
payload. Capping disables automatic reflink/zero-copy/CAS shortcuts; forced
reflink with a cap is rejected.

Mixed/SFTP/relay plans validate all selections before destination writes and use
bounded buffers rather than a local whole-file intermediate. The composite
backend currently streams its selected leaves sequentially; `-P` continues to
control workers on the existing ordinary SSH/serve paths. Failed/canceled
transfers preserve move sources; selected source cleanup runs after all fan-out
targets succeed. A tree operation can leave completed destination files on failure.

SFTP supports inventory, `~/`, `*`, metadata, links, hashes and data I/O without
remote shell tools. Fresh regular files publish with negotiated OpenSSH
`hardlink@openssh.com`, avoiding the server's potentially racy v3 rename fallback.
Links publish with atomic SYMLINK creation. A server lacking that hardlink
extension cannot provide bcmr's no-clobber regular-file publication and is refused.
The [OpenSSH protocol extensions](https://github.com/openssh/openssh-portable/blob/master/PROTOCOL)
describe the extension.

SFTP v3 cannot read/copy an existing entry's ACL/xattrs or conditionally exchange
its identity. Existing SFTP destination entries therefore cannot be force
replaced; choose a new path or use the SSH backend when exec is permitted.
Matching existing local/SSH resume prefixes can seed a staged result; SFTP
replacement remains subject to that security boundary. An already identical SFTP
file can be hash-validated and skipped with resume without replacement. Source metadata is
captured before move hashing. SFTP timestamps have one-second precision and
`~other-user` needs an absolute path. SFTP move guards use canonical parents,
content hashes and exposed metadata; the protocol has no inode/ctime identity,
so identical replacements and writes after the final check are not detectable.

Composite SSH/SFTP uploads reject `--sync` before writes: file fsync alone cannot
prove durable directory publication. Local Unix destinations retain strict
fsync support. Direct AES TCP and bcmr zstd/lz4 framing are unavailable on this
composite backend and explicit requests fail before transfer. OpenSSH compression
can be configured in the selected SSH config file. Ordinary serve keeps its
existing compression/direct transport support.

Copy and move sources with colliding destination leaf names are refused even with `-f`.
For delivered remote/composite leaves, cleanup quarantines the source and checks
that every recorded destination still holds the delivered file or link before
unlinking. A changed destination or an alias of the quarantined source cancels
cleanup. Interrupt monitoring covers copying and cleanup; JSON reports move
success only after cleanup finishes. These guards do not replace filesystem snapshots.

SFTP stages use canonical parents, private ownership markers and anchored payload
checks. Observed namespace changes retain recovery data and report its location.
Final `-p` file metadata uses a validated retained handle after guarded staging
cleanup; a new destination is briefly visible with private staging permissions.
Without `-p`, SFTP regular files retain private mode 0600. Exact replacements of
all protocol-visible guards and writes after the last check remain undetectable.
Forced reflink and sparse-always strategies are refused on composite streams.

Remote/composite `move -p` requires owner-readable final files and searchable
final directories so cleanup can verify the published namespace. Modes lacking
owner read (files) or owner search (directories) are refused before writes;
`copy -p` still supports restrictive final modes. Source ACLs do not transfer
through portable `-p`, so an ACL-readable source can otherwise become impossible
to validate at the destination.
