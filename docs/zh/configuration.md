---
title: 配置
section: guide
order: 3
locale: zh
---

BCMR 从 `~/.config/bcmr/config.toml`（或 `config.yaml`）读取配置。所有设置均为可选 — 缺省时使用默认值。

BCMR 合并配置后会检查 `copy.reflink`、`copy.sparse` 和 `scp.compression`。填入无效值会停止执行，可用 `bcmr doctor` 查找原因。`never` 在前两项中等同于 `disable`，在 SSH 压缩设置中等同于 `off`。强制文件布局要求所有传输路径都在本地。远程复制时可用 `--reflink=auto` 或 `--sparse=auto` 覆盖有效的强制配置。

## 完整示例

```toml
update_check = "off"     # "off"（默认，不访问网络）、"quiet" 或 "notify"

[progress]
style = "auto"           # "auto"（默认）、"tui"、"inline"、"plain" 或 "off"

[progress.theme]
bar_gradient = ["#A78AF5", "#CDBDFF"]   # 进度条的十六进制渐变色
bar_complete_char = "━"
bar_incomplete_char = "─"
text_color = "reset"                     # "reset"、颜色名或 "#RRGGBB"
border_color = "#596078"
title_color = "#BBA6FF"

[copy]
reflink = "auto"         # "auto"（默认）、"force" 或 "disable"
sparse = "auto"          # "auto"（默认）、"force" 或 "disable"


[transfer]
fallback_warning = true  # 当 serve 快速路径失败、回退到传统 SSH 时
                         # 在 stderr 打印一行原因（默认开启）

[scp]
parallel_transfers = 4   # 并行 SSH 传输数（默认：4）
compression = "auto"     # "auto"（默认）、"force" 或 "off"
```

## 进度设置

### `progress.style`

| 值 | 说明 |
|----|------|
| `"auto"` | 在终端的命令下方刷新 inline，管道中使用 plain（默认） |
| `"tui"` | 兼容旧命令的 `inline` 别名，不切屏、不接管键盘 |
| `"inline"` | 在命令下方动态显示，按可用空间展开并行明细，结束后收起 |
| `"plain"` | 不使用光标控制、适合日志的最终摘要 |
| `"off"` | 不显示进度 |

命令行可用 `--progress=模式` 覆盖；`-q` / `--quiet` 仍是关闭进度的快捷方式。

### `progress.theme`

- **`bar_gradient`** — 十六进制颜色数组，进度条在颜色间插值。默认：`["#A78AF5", "#CDBDFF"]`。
- **`bar_complete_char`** / **`bar_incomplete_char`** — 已完成和未完成部分的字符。
- **`text_color`** — 颜色名（`"red"`、`"green"` 等）、十六进制（`"#RRGGBB"`）或 `"reset"` 使用终端默认色。
- **`border_color`** / **`title_color`** — 格式同 `text_color`。

当 `COLORFGBG` 指示浅色背景（7、15、231 或 255）时，内置配色会改用较深的强调色。显式主题配置优先。

### `progress.layout.box_style`

保留旧配置的解析兼容性，不再绘制外框。`border_color` 用于进度轨道和分支，`title_color` 用于活动指示和百分比。非空 `NO_COLOR` 只关闭颜色；静态日志请选择 `plain`。

## 复制设置

### `copy.reflink`

控制写时复制（reflink）行为。可通过 `--reflink` 参数逐命令覆盖。

| 值 | 说明 |
|----|------|
| `"auto"` | 尝试 reflink，失败则回退到常规复制（默认） |
| `"force"` | 要求使用 reflink；不支持时报错 |
| `"disable"` | 从不尝试 reflink |

> **注意：** 配置文件中也接受 `"never"` 作为 `"disable"` 的别名。

### `copy.sparse`

控制稀疏文件检测。可通过 `--sparse` 参数逐命令覆盖。

| 值 | 说明 |
|----|------|
| `"auto"` | 检测 ≥ 4KB 的零块并创建空洞（默认） |
| `"force"` | 始终写入稀疏输出，即使源文件非稀疏 |
| `"disable"` | 写入所有数据，不检测空洞 |

> **注意：** 配置文件中也接受 `"never"` 作为 `"disable"` 的别名。

## 远程传输设置

### `scp.parallel_transfers`

远程复制时的并行 SSH 传输数。可通过 `-P` 参数覆盖。

| 值 | 说明 |
|----|------|
| `4` | 默认 — 4 个并行 SSH 流 |
| `1` | 顺序传输（无并行） |
| `N` | 1–128。本地 `-j` 也使用此范围。 |

### `scp.compression`

控制远程传输时的 SSH 传输层压缩。

| 值 | 说明 |
|----|------|
| `"auto"` | 智能模式：可压缩字节 >30% 时启用（默认） |
| `"force"` | 始终启用 SSH 压缩（`-o Compression=yes`） |
| `"off"` | 不压缩 |

`auto` 模式下，已知压缩格式（`.gz`、`.zip`、`.mp4`、`.jpg` 等）被视为不可压缩。仅当大部分数据可受益于压缩时才启用。

## 更新检查

控制 BCMR 是否在每次运行命令时后台检查新版本。

| 值 | 说明 |
|----|------|
| `"off"` | 完全跳过更新检查（默认） |
| `"quiet"` | 后台检查但不输出任何提示 |
| `"notify"` | 检查并在 stderr 输出更新提示 |

## 配置文件位置

BCMR 按以下顺序查找配置文件：

1. `~/.config/bcmr/config.toml`
2. `~/.config/bcmr/config.yaml`
3. 平台特定的配置目录（通过 `directories` crate）：
   - **macOS：** `~/Library/Application Support/com.bcmr.bcmr/`
   - **Windows：** `%APPDATA%\bcmr\bcmr\`
   - **Linux：** `$XDG_CONFIG_HOME/bcmr/`（默认 `~/.config/bcmr/`）
4. 最后加载 `$BCMR_CONFIG` 或 `--config <PATH>` 指定的文件。

后加载的值覆盖前面的值；每个目录先加载 TOML，再加载 YAML。运行 `bcmr doctor` 可查看实际加载的文件并验证合并后的配置。配置有误时仍可查看 help 和运行 doctor。`update_check` 是顶层字段，须放在所有 `[section]` 标题之前。

## 路径书签

冗长且反复输入的远程目标很烦人。`[paths]` 表把简短的 `@别名` 映射为完整的 `host:path` 字符串；bcmr 在启动时完成替换，下游所有代码路径看到的都是解析后的目标。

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

**规则：**

- 别名必须匹配 `[A-Za-z_][A-Za-z0-9_-]*`，非法名称在使用时报错。
- 配置目标的末尾斜杠在裸别名形式下原样保留（`@proj` 原样返回目标），在带后缀形式下做归一化（`@proj/foo` 之间恰好以一个 `/` 连接）。
- 未知的 `@alias` 会报错并给出基于 Levenshtein 距离的 `did you mean ...?` 建议，同时列出所有已知别名。bcmr 不会静默回退到字面量文件查找。
- 要复制名字以 `@` 开头的字面量文件，请加 `./` 前缀 — 例如 `bcmr copy ./@weird-filename ./dst/`。

别名可用于所有接受路径的位置：源列表、目标、`bcmr check`、`bcmr remove`。

## 按主机默认参数

当传输涉及某个特定主机时，自动附加一组固定参数：

```toml
[host."lab"]
default_args = ["-p", "--compress", "zstd", "--reflink", "force"]

[host."nas"]
default_args = ["--direct", "direct"]
```

```sh
bcmr copy -r ./project/ lab:dst/
# 解析为：bcmr copy -p --compress zstd --reflink force ./project/ lab:dst/
```

匹配的主机名取自任意源或目标参数中 `host:` 的部分（第一个命中者生效）。显式的 CLI 参数排在注入的默认参数之后，因此用户输入的 `--compress none` 会覆盖主机的 `default_args = ["--compress", "zstd"]`。

## 配置方案（Profiles）

通过 `--profile <name>` 或 `BCMR_PROFILE=<name>` 激活的命名参数包：

```toml
[profile.work]
default_args = ["-p", "-V"]

[profile.home]
default_args = ["-p"]
```

```sh
bcmr --profile work copy ./report.pdf host:dst/
# 解析为：bcmr copy -p -V ./report.pdf host:dst/

BCMR_PROFILE=home bcmr copy ./report.pdf host:dst/
# 解析为：bcmr copy -p ./report.pdf host:dst/
```

**优先级（左侧胜出）：** `显式用户参数 > 主机默认 > profile 默认 > 内置默认`。解析前会移除被覆盖的默认参数；同一选项的短参数与长参数具有相同优先级。允许重复的选项会保留用户显式提供的各个值。

未知的 `--profile <name>`（没有对应的 `[profile.<name>]` 表）会在操作开始前报错。

## 环境变量

| 变量 | 默认值 | 说明 |
|------|--------|------|
| `BCMR_SFTP_REQUESTS` | `32` | SFTP 请求窗口，范围为 1–128。设为 1 可串行收发。 |
| `BCMR_SSH_NO_MULTIPLEX` | 未设置 | 设为 1 可禁用传统 SSH 控制套接字复用。没有安全的私有路径时会自动禁用。 |
| `BCMR_JOBS_DIR` | 平台数据目录 | 私有任务日志目录。在 Unix 上，新目录权限为 0700，新文件为 0600。 |
| `BCMR_CAS_DIR` | `$XDG_DATA_HOME/bcmr/cas` | 覆盖 [远程去重](/zh/guide/remote-copy#wire-compression-dedup) 使用的内容寻址存储位置。集成测试也使用它指向 tempdir 做隔离。 |
| `BCMR_CAS_CAP_MB` | `1024`（1 GiB） | CAS 的软上限（字节数），每次开启去重的 PUT 前通过 LRU 驱逐来维持。设为 `0` 禁用上限，让仓库无限增长。值以 MiB 为单位。 |

**未设置 `BCMR_CAS_DIR` 时的 CAS 路径**：
- Linux：`~/.local/share/bcmr/cas/`
- macOS：`~/Library/Application Support/bcmr/cas/`
- Windows：`%LOCALAPPDATA%\bcmr\cas\`

本地缓存按 `<aa>/<bb>/<60 位十六进制>.blk` 保存。serve 缓存按根目录身份隔离，使用独立于本地缓存的容量限额。请使用专用目录，维护前停止相关传输。后续支持去重的上传可重新填充缺失的块。
