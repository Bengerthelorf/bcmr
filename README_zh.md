<div align="center">

<img src="img/icon.svg" width="128" height="128" alt="BCMR">

# BCMR

**更好的复制、移动、删除 — 现代化、安全的文件操作 CLI 工具，支持进度显示、断点续传和远程复制。**

[![Crates.io](https://img.shields.io/crates/v/bcmr?style=for-the-badge&color=blue)](https://crates.io/crates/bcmr)
&nbsp;
[![Documentation](https://img.shields.io/badge/文档-查看_→-2ea44f?style=for-the-badge)](https://app.snaix.homes/bcmr/zh/)
&nbsp;
[![Homebrew](https://img.shields.io/badge/Homebrew-可用-orange?style=for-the-badge)](#安装)

[English](README.md)

<br>

![BCMR 在命令下方并行下载四个文件，完成后收起进度并保留一行 BLAKE3 校验结果](img/demo.gif)

[行内进度](https://app.snaix.homes/bcmr/zh/docs/progress-display/) · 本机回环 Direct 传输，录制时限速 4 MiB/s。

<br>

### [📖 阅读完整文档 →](https://app.snaix.homes/bcmr/zh/)

安装、Shell 集成、CLI 参考、配置等。

</div>

---

## 先选择需要的保证

```sh
bcmr copy -rn project backup/             # 先看会处理哪些路径
bcmr copy -rV project backup/             # 复制并校验普通文件内容
bcmr check -rV project backup/            # 同大小、同时间戳也核对内容
bcmr copy --json -V report host:archive/  # 最后一条结果代表整条命令
```

- **内容校验**。`-V` 要求 BLAKE3 回读校验。默认复制允许文件系统加速。递归 `check` 默认可按大小和修改时间跳过读取，严格比对请用 `check -rV`。
- **恢复传输**。`-C` 复用可验证的检查点，`-s` 对已有前缀做哈希比对。证据不足时可能重新复制。本地 `copy --append` 单独使用只信任长度，前缀来源不确定时请加 `-V` 或改用 `-s`。
- **发布与持久化**。普通文件先暂存，准备成功后再发布。`--sync` 请求持久化，不支持的组合会明确失败。多文件任务失败时，已完成的文件可能保留。多个来源争用同一目标时，`-f` 也不能消除冲突。
- **远程复制**。默认通过 SSH 传输，兼容的对端可使用 `bcmr serve` 和可选的加密直连。也可通过 SSH 命令流或 SFTP 子系统传输。详见[传输后端](docs/zh/transfer-backends.md)。
- **自动化**。`--json` 默认在前台运行。只有 `--background` 才提交后台任务。请结合最终结果和进程退出码判断成败，后台任务可用 `bcmr status ID --watch --json` 跟踪。详见 [Agent 输出约定](docs/ablation/json-schema.md)和 [JSON Schema](docs/ablation/bcmr-events.schema.json)。

BCMR 支持按 4 MiB 整块去重。若需要滚动差分或完整归档，应先确认两边的文件系统能力。Unix 本地复制普通文件时，默认限制新文件权限。显式 `-p` 会恢复源文件普通权限，可能使原本私有的目标变得可读。详见[本地发布与权限](docs/zh/local-remote-semantics.md)。跨主机 `-p` 覆盖普通权限位与时间戳，不能保证复制来源 ACL、硬链接关系和任意扩展属性。

[查看本次可靠性复核、实测性能与限制](docs/zh/review-2026-12.md) · [复现基准和测量实际网络](bench/README.md)

## 亮点

- [行内进度](docs/zh/progress-display.md)保留命令和历史。短任务只留结果，长任务显示实际后端、速度、ETA 和并行明细。`tui` 是 `inline` 的兼容别名；`auto` 在管道中退回 `plain`。`off` 关闭进度，不跳过操作确认。`--json` 独立输出结构化事件。
- `bcmr status ID --watch` 用相同的行内布局查看后台任务。Ctrl+C 只退出查看，不取消任务。加 `--progress=plain` 可以按行回放日志。
- `-j` 限制本地文件并行数，默认上限为 8。`-P` 限制远程并行数，默认 4。两者都允许 1–128。SFTP 独立使用 32 个在途请求，设置 `BCMR_SFTP_REQUESTS=1` 可退回串行。
- serve 可协商 Zstd 或 LZ4 压缩及内容去重。`--bandwidth-limit` 让多个工作线程共享传输限额。
- 预览、覆盖确认、来源排除和符号链接处理使用相同的路径选择规则。详见[本地与远程行为](docs/zh/local-remote-semantics.md)。

## 安装

### Homebrew (macOS / Linux)

```bash
brew install Bengerthelorf/tap/bcmr
```

升级已有的 Homebrew 安装：

```bash
brew update
brew upgrade Bengerthelorf/tap/bcmr
```

通过 Homebrew 安装时，请使用 brew 升级；仍可用 `bcmr update --check` 查询新版本。内置自更新会识别 Homebrew 安装并给出正确的升级命令。

### 安装脚本（macOS / Linux）

在已审阅的仓库检出目录中运行 `bash install.sh`。脚本对照所选发行版的 `sha256sums.txt` 核对下载内容。清单和文件来自同一发布渠道，清单无法独立证明发布者身份。

### Windows 和 Cargo

已安装 Rust 工具链时可用下列命令。手动下载 Windows ZIP 时，请在解压前用 `Get-FileHash -Algorithm SHA256` 与同版本清单中对应的文件名和摘要核对。

```sh
cargo install bcmr --locked
```

### 预编译二进制

从 [Releases](https://github.com/Bengerthelorf/bcmr/releases/latest) 下载 — 支持 Linux (x86_64/ARM64)、macOS (Intel/Apple Silicon)、Windows (x86_64/ARM64) 和 FreeBSD。

### 从源码构建

```bash
git clone https://github.com/Bengerthelorf/bcmr.git
cd bcmr
cargo build --release
```

## 快速上手

```bash
# 复制文件
bcmr copy document.txt backup/
bcmr copy -r projects/ backup/

# 移动文件
bcmr move old_file.txt new_location/
bcmr move -r old_project/ new_location/

# 删除文件
bcmr remove -r old_project/
bcmr remove -i file1.txt file2.txt    # 交互式

# 干运行 — 预览但不执行
bcmr copy -r -n projects/ backup/

# 断点续传
bcmr copy -CV large_file.iso /backup/

# SSH 远程复制
bcmr copy local.txt user@host:/remote/
bcmr copy user@host:/remote/file.txt ./

# 并行 SSH 传输
bcmr copy -P 4 *.bin user@host:/backup/
bcmr copy -P 8 -r project/ user@host:/backup/

# 对比源与目标差异
bcmr check -rV src/ dst/

# JSON 输出（适用于 AI Agent / 脚本）
bcmr copy --json -r src/ dst/         # NDJSON 流式进度
bcmr check --json -rV src/ dst/        # 结构化差异输出
bcmr copy --background --json -r src/ dst/  # 后台任务描述与日志
```

### Shell 集成

```bash
# 添加到 ~/.zshrc 或 ~/.bashrc:
eval "$(bcmr init zsh --cmd b)"    # 创建 bcp, bmv, brm

# 或替换原生命令:
eval "$(bcmr init zsh --cmd '')"   # 创建 cp, mv, rm
```

> **需要帮助？** 查看 [快速开始](https://app.snaix.homes/bcmr/zh/guide/getting-started) 指南，或浏览完整 [文档](https://app.snaix.homes/bcmr/zh/)。

## 配置

创建 `~/.config/bcmr/config.toml`：

```toml
update_check = "off"     # "off"（默认，不访问网络）、"quiet" 或 "notify"

[progress]
style = "auto"          # "auto"、"tui"、"inline"、"plain" 或 "off"

[progress.theme]
bar_gradient = ["#A78AF5", "#CDBDFF"]
bar_complete_char = "━"
bar_incomplete_char = "─"
border_color = "#596078"

[copy]
reflink = "auto"         # "auto"、"force" 或 "disable"（兼容 "never"）
sparse = "auto"          # "auto"、"force" 或 "disable"（兼容 "never"）

[scp]
parallel_transfers = 4   # 默认并行 SSH 传输数
compression = "auto"     # "auto"、"force" 或 "off"
```

## 贡献

欢迎提交 Issue 和 PR！请访问 [GitHub Issues](https://github.com/Bengerthelorf/bcmr/issues)。

## 技术借鉴与致谢

bcmr 站在这些项目的肩膀上 — 它们定义了"SSH 上的文件传输"该有的样子：

- **[mscp](https://github.com/upa/mscp)**（GPL-3.0）— 并行 SSH 连接
  的思路，使得 `bcmr copy -P N` 能够突破 scp 的单流加密
  天花板（详见[实验 19](https://app.snaix.homes/bcmr/zh/ablation/wire-protocol)）。
  bcmr 的实现是这一概念在 Rust 中的**独立重写**，**不是衍生作品** —
  没有复制任何代码，只借鉴了架构思路（开 N 条独立 SSH 会话、把文件
  分散到各连接上）。版权法保护"表达"而非"算法/思想"（17 USC 102(b)
  和其他司法辖区的类似条款），所以我们的 Apache-2.0 许可证不受影响。
- **[HPN-SSH](https://www.psc.edu/hpn-ssh-home/)** — 扩大接收窗口和
  NONE cipher 补丁，最早指出了标准 OpenSSH 数据通路的单核加密瓶颈。
  bcmr 不依赖 HPN 补丁，但"SSH 单流加密是天花板"这个诊断来自他们。
- **`cp` / `mv` / `rm` / `rsync` / `scp`** — 我们 benchmark 的对标
  对象，也是我们想追上并赢过的 UX 标准。`docs/ablation` 的实验章节
  列出了我们在哪些场景下赢、哪些场景下输、哪些场景下打平。

## 许可证

Apache-2.0 © [Zane Leong](https://github.com/Bengerthelorf)
