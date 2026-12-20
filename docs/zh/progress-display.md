---
title: 进度显示
section: guide
order: 4
locale: zh
---

运行 `copy`、`move` 或 `remove` 时，进度直接出现在命令下方，不切换屏幕，也不接管键盘。短任务通常只留结果；长任务逐步展示进度，结束后自动收起。

## 选哪种输出

| 选项 | 行为 |
|---|---|
| `--progress=auto` | 默认。先读取[配置](./configuration.md)中的 `progress.style`，否则在条件允许时使用 inline。 |
| `--progress=inline` | 显式请求在当前终端动态显示，覆盖配置中的样式。 |
| `--progress=tui` | 兼容旧命令，等同于 `inline`，不再进入全屏。 |
| `--progress=plain` | 在日志中保留命令级摘要，无颜色和光标控制。错误写入 stderr。 |
| `--progress=off` | 关闭进度。`-q` 还会关闭逐文件的详细消息。 |
| `--json` | 即使同时使用 `-q` 或 `--progress=off`，stdout 仍输出 [NDJSON 事件](../ablation/json-schema.md)。这是独立开关，不是进度样式。 |

如果启动时 stdout 被重定向、终端不支持动态显示（如 `TERM=dumb` 或 `unknown`），或窗口小于 26 列 × 3 行，实时模式会退回 plain。`NO_COLOR=1` 只去掉颜色；想要完全静态的日志请选 `plain`。`-v` 让逐文件消息留在历史里。预览和必要的确认不属于进度，交互删除也不会用动态刷新遮盖提示。

## 查看后台任务

`bcmr status ID --watch` 使用相同的行内布局，只显示最新进度。暂时收不到新记录时显示 `Waiting for job update`，不沿用旧速度。已结束的任务直接显示结果。Ctrl+C **只退出查看**，不会取消后台任务，可用同一命令重新查看。

对这条命令，`--progress=plain` 或重定向会按行回放文本日志；`--progress=off` 只保留结果。`--json` 始终回放完整事件。

## 怎样读进度

以下示例来自 96 列和 38 列的 tmux 实测。`fixture` 是回环测试端。远端准备或连接较慢时，`Preparing transfer` 或 `Connecting` 只显示耗时，不猜测后端或百分比。

```text
❯ bcmr copy -V --bandwidth-limit=768KiB clip.mov exports/
  ⠙ Copying  ━━━━━━━━━━━━━━━━━━━━───────────────────────────────   40%    787 KiB/s   ETA 00:02
    832 KiB / 2 MiB · 00:01 elapsed · BLAKE3 pending · clip.mov                           Local
```

界面稍后才出现，避免快速复制时闪一下。总量未知时，`Scanning` 显示已找到的条目数。窄窗口会将速度和 ETA 放到单独一行。无法估算时显示横线，不把它当作即将完成。

```text
  ⠹ Copying  ━━━━━━━───────────   43%
    765 KiB/s               ETA 00:02
    896 KiB / 2 MiB             Local
```

```text
❯ bcmr copy -rV -P 4 --direct=direct --bandwidth-limit=2MiB fixture:footage ./archive/
  ⠹ Downloading  ━━━━━━━━━━━━━━━━━━━━━━━━────────────────   61%    2.0 MiB/s          ETA 00:01
  │ 2.3 / 3.8 MiB · 0 / 4 files · BLAKE3 pending                              Direct · 4 active
  ├─ drone/052_valley-flight.mov             ━━━━━━──────   54%    509 KiB/s
  ├─ drone/051_coastline.mov                 ━━━━━━━─────   64%    552 KiB/s
  ├─ camera-b/050_山间清晨.mov               ━━━━━━━─────   61%    495 KiB/s
  └─ camera-a/049_sunrise.mov                ━━━━━━━─────   65%    462 KiB/s
```

第一行是当前传输的总进度，第二行显示逻辑大小、已完成条目和实际使用的后端。请求 Direct 不等于已连上 Direct。后端报告降级时会标明 `fallback`。并行传输最多展开六行明细，窗口较矮时减少行数，实际活动数可能更多。文件名按终端显示宽度截断。如果两行截断后重名，会尽量保留能区分它们的部分，如镜头编号或上级目录名的末尾。控制字符会被转义。大幅缩窗时，终端本身可能把先前的行重新排入滚动历史。

空间不足时，活动文件数会移到速度旁边。摘要优先保留校验结果和实际远端后端，再展示用时和均速。`SSH/serve` 是 `SSH (serve)` 的窄窗简写，与 SSH 命令流不同。

**100% 不等于成功。** `Finalizing` 时可能仍在做校验、发布文件或收尾。`BLAKE3 pending` 表示请求了校验，`Verifying BLAKE3` 表示已报告正在校验。只有最终结果能确认成功。

```text
  ✓ Downloaded 4 files · 3.8 MiB · 2.17s · avg 1.7 MiB/s · Direct · BLAKE3 verified
```

## 摘要与中断

```text
Done: 2.00 MiB in 1.03s | 1 item | avg 1.93 MiB/s | verified | Local
```

仅涉及目录的复制显示 `Prepared`，不声称校验了文件。`Reused` 表示单个文件的全部逻辑字节都来自已有内容。失败时保留原因和能复核的文件状态：

```text
❯ bcmr move -V --append notes.md archive/
  ✗ Error moving 'notes.md': Verification failed for 'archive/notes.md'
    Source kept. Original destination still present.
```

plain 首项是逻辑大小。速度按应用层传输量计算，不计复用的前缀、克隆、重命名和删除，也不是磁盘或网卡的实测速率。`verified` 只针对已校验的普通文件内容，不涵盖元数据或链接目标。原生重命名本身不算内容校验。失败时可能显示 `Stopped`。脚本应同时检查最终 `result` 和退出码；需要内容保证时，单独检查 `verified`。

本地单文件失败时，inline 和 plain 会尽可能说明源和目标的状态；JSON 对应 [`file_state`](../ablation/json-schema.md)。`Source kept` 表示目录项身份和元数据仍匹配，不代表重新校验过文件内容。

覆盖或删除前，输入 `y` 并按回车才确认，直接回车表示拒绝。未按回车就结束输入时，即使已经输入 `y` 也会取消操作。使用 `-i` 时，之前逐项确认并完成的删除不会撤销。

Ctrl+C 请求取消，处理后退出码为 130；Unix 下处理 SIGTERM 后为 143。Unix 前台传输可用 Ctrl+Z 暂停、`fg` 恢复。本地移动会尝试恢复已隔离但尚未删除的源文件。后续步骤失败时，已发布的文件可能保留。SIGKILL 和断电无法执行清理。
