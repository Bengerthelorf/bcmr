---
title: Configuration
section: guide
order: 3
---

BCMR reads configuration from `~/.config/bcmr/config.toml` (or `config.yaml`). All settings are optional — defaults are used when a key is absent.

BCMR validates `copy.reflink`, `copy.sparse` and `scp.compression` after merging the configuration files. Unknown values stop the operation. `never` remains an alias for `disable` on file layouts and `off` for SSH compression. Use `bcmr doctor` to find the incorrect setting. A forced layout requires local paths for every transfer. Override a valid default with `--reflink=auto` or `--sparse=auto` when copying remotely.

## Full Example

```toml
update_check = "off"     # "off" (default, no network), "quiet", or "notify"

[progress]
style = "auto"           # "auto" (default), "tui", "inline", "plain", or "off"

[progress.theme]
bar_gradient = ["#A78AF5", "#CDBDFF"]   # Hex color stops for the progress bar
bar_complete_char = "━"
bar_incomplete_char = "─"
text_color = "reset"                     # "reset", named color, or "#RRGGBB"
border_color = "#596078"
title_color = "#BBA6FF"

[copy]
reflink = "auto"         # "auto" (default), "force", or "disable"
sparse = "auto"          # "auto" (default), "force", or "disable"


[scp]
parallel_transfers = 4   # concurrent SSH transfers (default: 4)
compression = "auto"     # "auto" (default), "force", or "off"

[transfer]
fallback_warning = true  # warn on stderr when serve fast path fails
                         # and we fall back to legacy SSH (default: true)
```

## Progress Settings

### `progress.style`

| Value | Description |
|-------|-------------|
| `"auto"` | Inline below the command on a capable terminal; plain in pipes (default) |
| `"tui"` | Compatibility spelling for `inline`; no separate screen or keyboard mode |
| `"inline"` | Live, responsive progress below the command; collapses to one result |
| `"plain"` | Log-safe final summary without cursor control |
| `"off"` | No progress output |

The command-line override is `--progress=MODE`; `-q` / `--quiet` remains a shortcut for suppressing progress.

### `progress.theme`

- **`bar_gradient`** — Array of hex colors. The progress bar interpolates between them. Default: `["#A78AF5", "#CDBDFF"]`.
- **`bar_complete_char`** / **`bar_incomplete_char`** — Characters for filled and empty portions.
- **`text_color`** — Named color (`"red"`, `"green"`, etc.), hex (`"#RRGGBB"`), or `"reset"` for terminal default.
- **`border_color`** / **`title_color`** — Same format as `text_color`.

When `COLORFGBG` reports a light background (7, 15, 231 or 255), the built-in
palette uses darker accents. Explicit theme settings take precedence.

### `progress.layout.box_style`

Accepted for compatibility. Inline progress has no box. `border_color` now colors the track and branches; `title_color` colors the activity indicator and percentage. A nonempty `NO_COLOR` disables color, not motion. Set `plain` for a static log.

## Copy Settings

### `copy.reflink`

Controls copy-on-write (reflink) behavior. Can be overridden per-command with `--reflink`.

| Value | Description |
|-------|-------------|
| `"auto"` | Try reflink, fall back to regular copy (default) |
| `"force"` | Require reflink; fail if unsupported |
| `"disable"` | Never attempt reflink |

> **Note:** The config file also accepts `"never"` as an alias for `"disable"`.

### `copy.sparse`

Controls sparse file detection. Can be overridden per-command with `--sparse`.

| Value | Description |
|-------|-------------|
| `"auto"` | Detect zero blocks ≥ 4KB and create holes (default) |
| `"force"` | Always write sparse output, even for non-sparse sources |
| `"disable"` | Write all data, no hole detection |

> **Note:** The config file also accepts `"never"` as an alias for `"disable"`.

## Remote transfer settings

### `scp.parallel_transfers`

Number of concurrent SSH file transfers for remote copy. Can be overridden per-command with `-P`.

| Value | Description |
|-------|-------------|
| `4` | Default — 4 parallel SSH streams |
| `1` | Sequential transfer (no parallelism) |
| `N` | 1–128. The same range applies to local `-j`. |

### `scp.compression`

Controls SSH transport compression for remote transfers.

| Value | Description |
|-------|-------------|
| `"auto"` | Smart: enable if >30% of bytes are compressible by extension (default) |
| `"force"` | Always enable SSH compression (`-o Compression=yes`) |
| `"off"` | Never compress |

In `auto` mode, known compressed extensions (`.gz`, `.zip`, `.mp4`, `.jpg`, etc.) are treated as incompressible. Compression is enabled only when a significant portion of the data would benefit.

## Update Check

Controls whether BCMR checks for new versions in the background when running any command.

| Value | Description |
|-------|-------------|
| `"off"` | Skip update check entirely (default) |
| `"quiet"` | Check in the background but print nothing |
| `"notify"` | Check and print update notification to stderr |

## Config File Locations

BCMR checks these paths in order:

1. `~/.config/bcmr/config.toml`
2. `~/.config/bcmr/config.yaml`
3. Platform-specific config directory (via `directories` crate):
   - **macOS:** `~/Library/Application Support/com.bcmr.bcmr/`
   - **Windows:** `%APPDATA%\bcmr\bcmr\`
   - **Linux:** `$XDG_CONFIG_HOME/bcmr/` (defaults to `~/.config/bcmr/`)
4. `$BCMR_CONFIG`, or the file selected by `--config <PATH>`, is loaded last.

Later files override earlier values; each directory loads TOML before YAML. Run `bcmr doctor` to see active files and validate the merged configuration. Help and doctor remain available when configuration is invalid. `update_check` is a top-level key, before any `[section]` header.

## Path Bookmarks

Long, repeated remote destinations get tedious. The `[paths]` table maps short `@aliases` to full `host:path` strings; bcmr substitutes them at startup so every downstream code path sees the resolved destination.

```toml
[paths]
proj   = "lab:/data/projects/myrepo/"
backup = "nas:/backups/"
logs   = "archive:/var/log/myapp/"
```

```sh
bcmr copy -r ./project/  @proj           # → lab:/data/projects/myrepo/
bcmr copy db.gz       @proj/backups/  # → lab:/data/projects/myrepo/backups/
bcmr copy report.pdf  @backup/today/  # → nas:/backups/today/
```

**Rules:**

- Alias names must match `[A-Za-z_][A-Za-z0-9_-]*`. Invalid names error at use.
- The trailing slash on the configured target is preserved for the bare-alias form (`@proj` returns the target verbatim) and normalised for the suffixed form (`@proj/foo` joins with exactly one `/` between).
- An unknown `@alias` errors with a `did you mean ...?` suggestion (Levenshtein-based) and lists all known aliases. Bcmr does not silently fall through to a literal-file lookup.
- To copy a literal file whose name starts with `@`, prefix with `./` — e.g. `bcmr copy ./@weird-filename ./dst/`.

Aliases work in every position that accepts a path: source list, destination, `bcmr check`, `bcmr remove`.

## Per-Host Default Flags

Apply a fixed set of flags whenever a transfer involves a particular host:

```toml
[host."lab"]
default_args = ["-p", "--compress", "zstd", "--reflink", "force"]

[host."nas"]
default_args = ["--direct", "direct"]
```

```sh
bcmr copy -r ./project/ lab:dst/
# resolves to: bcmr copy -p --compress zstd --reflink force ./project/ lab:dst/
```

The host name matched is whatever appears in the `host:` portion of any source or destination argument (first one found wins). Explicit CLI flags appear after the injected defaults, so a user-typed `--compress none` overrides a host's `default_args = ["--compress", "zstd"]`.

## Profiles

Named bundles activated by `--profile <name>` or `BCMR_PROFILE=<name>`:

```toml
[profile.work]
default_args = ["-p", "-V"]

[profile.home]
default_args = ["-p"]
```

```sh
bcmr --profile work copy ./report.pdf host:dst/
# resolves to: bcmr copy -p -V ./report.pdf host:dst/

BCMR_PROFILE=home bcmr copy ./report.pdf host:dst/
# resolves to: bcmr copy -p ./report.pdf host:dst/
```

**Precedence (left wins):** `explicit user flags > host defaults > profile defaults > built-in defaults`. Overridden defaults are removed before parsing; short and long spellings of an option have the same priority. Repeated explicit values remain intact for repeatable options.

An unknown `--profile <name>` (no matching `[profile.<name>]` table) is an error before the operation starts.

## Environment Variables

| Variable | Default | Description |
|----------|---------|-------------|
| `BCMR_SFTP_REQUESTS` | `32` | SFTP request window, 1–128. Use 1 for serial I/O. |
| `BCMR_SSH_NO_MULTIPLEX` | unset | Set to 1 to disable legacy SSH control socket reuse. Reuse is also disabled when no safe private path is available. |
| `BCMR_JOBS_DIR` | platform data directory | Private job log directory. New Unix directories use 0700 and files use 0600. |
| `BCMR_CAS_DIR` | `$XDG_DATA_HOME/bcmr/cas` | Override the content-addressed store location used by the [remote dedup](/guide/remote-copy#wire-compression-dedup) path. Also honoured by the integration tests — they point it at a tempdir for isolation. |
| `BCMR_CAS_CAP_MB` | `1024` (1 GiB) | Soft byte cap on the CAS, enforced by LRU eviction before each dedup-enabled PUT. Set to `0` to disable the cap and let the store grow unbounded. Values are whole MiB. |

**CAS paths by platform** (when `BCMR_CAS_DIR` is unset):
- Linux: `~/.local/share/bcmr/cas/`
- macOS: `~/Library/Application Support/bcmr/cas/`
- Windows: `%LOCALAPPDATA%\bcmr\cas\`

The local cache uses `<aa>/<bb>/<60 hex digits>.blk`. Serve caches are
isolated by root identity with a separate capacity budget. Use a dedicated
cache directory and stop active transfers before maintenance. Cache misses
are filled by a later dedup-enabled upload.
