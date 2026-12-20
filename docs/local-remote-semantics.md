---
title: Local and Remote Behavior
section: guide
order: 10
---

These rules apply to the current source tree.

## Destination paths

These rules apply to local copy, uploads and downloads, including the legacy
SSH fallback:

| Destination | Result |
|---|---|
| Existing directory | Keep the source basename inside it. |
| Missing path ending in `/` | Create the directory and keep the source basename. |
| Bare missing path, one source | Use that path as the new file or directory name. |
| Multiple sources | Require an existing directory or an explicit trailing `/`. |
| Full file path with missing ancestors | Create the parent directories. |
| Existing regular file followed by `/` | Fail without changing it. |
| Dry-run | Compute the same paths without creating directories or removing sources. |

```bash
bcmr copy report.pdf new/test/                  # new/test/report.pdf
bcmr copy report.pdf 'host:~/new/test/'          # ~/new/test/report.pdf
bcmr copy 'host:report.pdf' new/test/            # new/test/report.pdf
bcmr copy -r project renamed                    # renamed/<project contents>
bcmr copy -r project new/                       # new/project/<contents>
```

Source trailing slashes do not implicitly request an rsync-style contents-only
copy. Use `src/.` to copy just the contents. Source stars resolve once,
before destination planning. Different files mapped to one target are refused
even with `-f`. Disjoint contents from separate `dir/.` sources can be merged.

## Name collisions

Multiple inputs must have distinct output names, including with `-f`. On macOS,
BCMR queries case sensitivity on the destination volume and compares canonical
Unicode spellings. Windows uses a conservative case-insensitive comparison.
Linux checks common FAT, SMB and case-folding directory flags. The checks use
the nearest existing directory and cannot model every file server, nested
mount or concurrent change. BCMR preserves the original spelling for writes.

SSH and SFTP do not report the target's name comparison rules portably.
When an option permits replacement or resume, BCMR rejects ambiguous mappings
such as `REPORT` and `report` in the same target, even on a case-sensitive
remote. Use separate directories or choose distinct names. A move to multiple
targets checks the local copies again before source cleanup. Other processes
must keep the selected paths and their parents stable until the command exits.

## Local publication and permissions

When staging a local file or link, `-f` permits replacement of an observed
entry. BCMR rechecks the destination before publishing. If the name was
absent when staging began, a newly created entry wins. Keep the destination
and its parents stable through completion. A metadata check followed by
rename cannot rule out every concurrent writer.

For regular files copied locally on Unix, the initial mode is limited by
source permissions, any existing regular destination and the creation mask.
This also applies to macOS clones. Explicit `-p` applies the source's ordinary
permission bits and timestamps to the retained file. It may therefore widen
a restrictive target's mode. Copied regular files do not gain setuid or
setgid bits. Native renames keep the original object.

## Unified behavior

- `-p` finalizes root, nested and empty directory permissions and times after content, deepest first.
- Exclusions match source spellings and source-relative paths, prune ancestor subtrees, and apply to totals, preview, directory creation, payloads and move cleanup. On Windows, local paths also match patterns written with `/` separators. On Unix, a backslash remains a literal filename character.
- Copy follows file and directory links by default; `--no-deref` preserves links locally and in both remote directions, including dangling links. When following links, dangling targets and cycles fail explicitly; excluded links are not followed. Serve root confinement applies to followed descendants.
- Move preserves link identity and never removes link targets, even when the source spelling ends in directory separators. Existing directory targets merge with the same leaf overwrite rules. Native no-replace rename protects concurrent local targets.
- Forced overwrite requires the same approval locally and remotely. Use `-f -y` for unattended replacement. Declining cancels move cleanup; dry-run never requests overwrite approval.
- Fresh legacy SSH uploads and downloads stage content before publication. Size, verification and attributes complete before replacing the final file. Serve `-p`/`-V` uploads also finalize a private stage first.
- Remote and fan-out moves support exclusions. Cleanup removes only the captured selected entries, retains excluded/new content, checks source identity and metadata, and reports a retained recovery object if an unsafe restoration cannot be completed.

## Intentional boundaries

- A same-filesystem rename can be atomic. A cross-filesystem or cross-host tree move is copy plus cleanup, not one transaction. Completed target files can remain on failure, and cleanup can fail after earlier entries were removed.
- For copy-based moves, BCMR checks each local delivery and re-reads the quarantined source before unlinking. It compares regular-file content and symlink targets even on filesystems that reuse timestamps. This adds read traffic. An opened file can still change after the last check. Use stable inputs or snapshots when writers are active.
- Resume and append can seed a private stage from an existing file. Leave room for the staged result. Failed preparation preserves the old destination. Publication or durability failure can still leave a new file visible. Local `copy --append` alone trusts length. `-V` verifies the result, including retained bytes. A local `move --append` into an existing regular file uses staged verification even when `-f` was supplied. Ordinary same-volume moves can use native rename and make no hash claim.
- Local recursive checks match native path bytes. A Unix path containing invalid UTF-8 includes an extra `path_bytes_hex` field in JSON differences. Explicit operands and remote names require UTF-8.

- Portable `-p` covers ordinary permission bits and timestamps within platform/backend precision. POSIX shell timestamp tools have second precision. Source ownership, special bits and arbitrary ACL/xattr replication are not cross-platform promises. Existing destination security metadata is preserved where supported; unsafe publication fails closed.
- The portable copy phase does not reproduce source hardlink topology; native rename retains it. This requires an archive-style feature rather than changing ordinary copy semantics.
- Remote inventory/download names and preserved link-target strings require UTF-8. Selected unrepresentable remote entries fail explicitly, while excluded entries are pruned before name validation. Raw byte-name portability is not promised by the existing upload path interfaces.
- Windows names and symlink privileges cannot represent every Unix source. Unsafe native components are rejected rather than silently renamed.
- An explicit serve `--root` remains an access boundary for followed links. Unix file reads/writes, metadata and directory creation use a retained root directory handle; Linux/macOS/FreeBSD LIST uses that same capability. Other platforms retain path-based checks and do not promise immunity to hostile concurrent ancestor replacement.
- Link-preserving remote operations use SSH auxiliary operations and exact-path ordinary payloads for compatibility. Their throughput and durability capabilities differ from serve.

Unsupported `--sync` combinations refuse before writes; see the remote-copy guide. SSH CLI, relay and SFTP capabilities and their protocol limits are documented in [transfer backends](./transfer-backends.md).

SFTP move cleanup uses content hashes and exposed metadata rather than inode/ctime; SFTP replacement and namespace durability have explicit limits. See [transfer backends](./transfer-backends.md).
