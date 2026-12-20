---
title: 設定
section: guide
order: 3
locale: zh-Hant
---

BCMR 從 `~/.config/bcmr/config.toml`（或 `config.yaml`）讀取設定。所有設定均為可選 — 缺省時使用預設值。

BCMR 合併設定後會檢查 `copy.reflink`、`copy.sparse` 和 `scp.compression`。填入無效值時會停止執行，可用 `bcmr doctor` 找出原因。`never` 在前兩項中等同於 `disable`，在 SSH 壓縮設定中等同於 `off`。強制檔案配置要求所有傳輸路徑都在本機。遠端複製時可用 `--reflink=auto` 或 `--sparse=auto` 覆蓋有效的強制設定。

## 完整範例

```toml
update_check = "off"     # "off"（預設，不存取網路）、"quiet" 或 "notify"

[progress]
style = "auto"           # "auto"（預設）、"tui"、"inline"、"plain" 或 "off"

[progress.theme]
bar_gradient = ["#A78AF5", "#CDBDFF"]   # 進度條的十六進位漸變色
bar_complete_char = "━"
bar_incomplete_char = "─"
text_color = "reset"                     # "reset"、顏色名或 "#RRGGBB"
border_color = "#596078"
title_color = "#BBA6FF"

[copy]
reflink = "auto"         # "auto"（預設）、"force" 或 "disable"
sparse = "auto"          # "auto"（預設）、"force" 或 "disable"


[transfer]
fallback_warning = true  # 當 serve 快速路徑失敗、退回到傳統 SSH 時
                         # 在 stderr 印出一行原因（預設開啟）

[scp]
parallel_transfers = 4   # 並行 SSH 傳輸數（預設：4）
compression = "auto"     # "auto"（預設）、"force" 或 "off"
```

## 進度設定

### `progress.style`

| 值 | 說明 |
|----|------|
| `"auto"` | 在終端的命令下方更新 inline，管道中使用 plain（預設） |
| `"tui"` | 相容舊命令的 `inline` 別名，不切換畫面、不接管鍵盤 |
| `"inline"` | 在命令下方動態顯示，按可用空間展開並行明細，結束後收合 |
| `"plain"` | 不使用游標控制、適合日誌的最終摘要 |
| `"off"` | 不顯示進度 |

命令列可用 `--progress=模式` 覆寫；`-q` / `--quiet` 仍是關閉進度的快捷方式。

### `progress.theme`

- **`bar_gradient`** — 十六進位顏色陣列，進度條在顏色間插值。預設：`["#A78AF5", "#CDBDFF"]`。
- **`bar_complete_char`** / **`bar_incomplete_char`** — 已完成和未完成部分的字元。
- **`text_color`** — 顏色名（`"red"`、`"green"` 等）、十六進位（`"#RRGGBB"`）或 `"reset"` 使用終端預設色。
- **`border_color`** / **`title_color`** — 格式同 `text_color`。

當 `COLORFGBG` 指示淺色背景（7、15、231 或 255）時，內建配色會改用較深的強調色。明確設定的主題色優先。

### `progress.layout.box_style`

保留舊設定的解析相容性，不再繪製外框。`border_color` 用於進度軌道和分支，`title_color` 用於活動指示與百分比。非空 `NO_COLOR` 只關閉顏色；靜態日誌請選擇 `plain`。

## 複製設定

### `copy.reflink`

控制寫時複製（reflink）行為。可透過 `--reflink` 參數逐命令覆寫。

| 值 | 說明 |
|----|------|
| `"auto"` | 嘗試 reflink，失敗則回退到常規複製（預設） |
| `"force"` | 要求使用 reflink；不支援時報錯 |
| `"disable"` | 從不嘗試 reflink |

> **注意：** 設定檔中也接受 `"never"` 作為 `"disable"` 的別名。

### `copy.sparse`

控制稀疏檔案偵測。可透過 `--sparse` 參數逐命令覆寫。

| 值 | 說明 |
|----|------|
| `"auto"` | 偵測 ≥ 4KB 的零區塊並建立空洞（預設） |
| `"force"` | 始終寫入稀疏輸出，即使來源檔案非稀疏 |
| `"disable"` | 寫入所有資料，不偵測空洞 |

> **注意：** 設定檔中也接受 `"never"` 作為 `"disable"` 的別名。

## 遠端傳輸設定

### `scp.parallel_transfers`

遠端複製時的並行 SSH 傳輸數。可透過 `-P` 參數覆寫。

| 值 | 說明 |
|----|------|
| `4` | 預設 — 4 個並行 SSH 串流 |
| `1` | 順序傳輸（無並行） |
| `N` | 1–128。本機 `-j` 也使用此範圍。 |

### `scp.compression`

控制遠端傳輸時的 SSH 傳輸層壓縮。

| 值 | 說明 |
|----|------|
| `"auto"` | 智慧模式：可壓縮位元組 >30% 時啟用（預設） |
| `"force"` | 始終啟用 SSH 壓縮（`-o Compression=yes`） |
| `"off"` | 不壓縮 |

`auto` 模式下，已知壓縮格式（`.gz`、`.zip`、`.mp4`、`.jpg` 等）被視為不可壓縮。僅當大部分資料可受益於壓縮時才啟用。

## 更新檢查

控制 BCMR 是否在每次執行命令時於背景檢查新版本。

| 值 | 說明 |
|----|------|
| `"off"` | 完全跳過更新檢查（預設） |
| `"quiet"` | 背景檢查但不輸出任何提示 |
| `"notify"` | 檢查並在 stderr 輸出更新提示 |

## 設定檔位置

BCMR 按以下順序查找設定檔：

1. `~/.config/bcmr/config.toml`
2. `~/.config/bcmr/config.yaml`
3. 平台特定的設定目錄（透過 `directories` crate）：
   - **macOS：** `~/Library/Application Support/com.bcmr.bcmr/`
   - **Windows：** `%APPDATA%\bcmr\bcmr\`
   - **Linux：** `$XDG_CONFIG_HOME/bcmr/`（預設 `~/.config/bcmr/`）
4. 最後載入 `$BCMR_CONFIG` 或 `--config <PATH>` 指定的檔案。

後載入的值覆蓋前面的值；每個目錄先載入 TOML，再載入 YAML。執行 `bcmr doctor` 可查看實際載入的檔案並驗證合併後的設定。設定有誤時仍可查看 help 和執行 doctor。`update_check` 是頂層欄位，須放在所有 `[section]` 標題之前。

## 路徑書籤

冗長且反覆輸入的遠端目標很煩人。`[paths]` 表把簡短的 `@別名` 映射為完整的 `host:path` 字串；bcmr 在啟動時完成替換，下游所有程式路徑看到的都是解析後的目標。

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

**規則：**

- 別名必須符合 `[A-Za-z_][A-Za-z0-9_-]*`，無效名稱在使用時報錯。
- 設定目標的結尾斜線在裸別名形式下原樣保留（`@proj` 原樣回傳目標），在帶後綴形式下做正規化（`@proj/foo` 之間恰好以一個 `/` 連接）。
- 未知的 `@alias` 會報錯並給出基於 Levenshtein 距離的 `did you mean ...?` 建議，同時列出所有已知別名。bcmr 不會靜默回退到字面量檔案查找。
- 要複製名字以 `@` 開頭的字面量檔案，請加 `./` 前綴 — 例如 `bcmr copy ./@weird-filename ./dst/`。

別名可用於所有接受路徑的位置：來源列表、目標、`bcmr check`、`bcmr remove`。

## 按主機預設參數

當傳輸涉及某個特定主機時，自動附加一組固定參數：

```toml
[host."lab"]
default_args = ["-p", "--compress", "zstd", "--reflink", "force"]

[host."nas"]
default_args = ["--direct", "direct"]
```

```sh
bcmr copy -r ./project/ lab:dst/
# 解析為：bcmr copy -p --compress zstd --reflink force ./project/ lab:dst/
```

匹配的主機名取自任意來源或目標參數中 `host:` 的部分（第一個命中者生效）。顯式的 CLI 參數排在注入的預設參數之後，因此使用者輸入的 `--compress none` 會覆寫主機的 `default_args = ["--compress", "zstd"]`。

## 設定方案（Profiles）

透過 `--profile <name>` 或 `BCMR_PROFILE=<name>` 啟用的命名參數包：

```toml
[profile.work]
default_args = ["-p", "-V"]

[profile.home]
default_args = ["-p"]
```

```sh
bcmr --profile work copy ./report.pdf host:dst/
# 解析為：bcmr copy -p -V ./report.pdf host:dst/

BCMR_PROFILE=home bcmr copy ./report.pdf host:dst/
# 解析為：bcmr copy -p ./report.pdf host:dst/
```

**優先順序（左側勝出）：** `顯式使用者參數 > 主機預設 > profile 預設 > 內建預設`。注入順序為 `profile、host、使用者參數`，全部由左至右；clap 後解析的參數覆寫先解析的，因此使用者參數勝出。

未知的 `--profile <name>`（沒有對應的 `[profile.<name>]` 表）是靜默 no-op — 命令其餘部分照常執行。

## 環境變數

| 變數 | 預設值 | 說明 |
|------|--------|------|
| `BCMR_SFTP_REQUESTS` | `32` | SFTP 請求視窗，範圍為 1–128。設為 1 可循序收發。 |
| `BCMR_SSH_NO_MULTIPLEX` | 未設定 | 設為 1 可停用傳統 SSH 控制通訊端重用。沒有安全的私人路徑時會自動停用。 |
| `BCMR_JOBS_DIR` | 平台資料目錄 | 私人工作記錄目錄。在 Unix 上，新目錄權限為 0700，新檔案為 0600。 |
| `BCMR_CAS_DIR` | `$XDG_DATA_HOME/bcmr/cas` | 覆蓋 [遠端去重](/zh-Hant/guide/remote-copy#wire-compression-dedup) 使用的內容定址儲存位置。整合測試也用它指向 tempdir 做隔離。 |
| `BCMR_CAS_CAP_MB` | `1024`（1 GiB） | CAS 的軟上限（位元組數），每次啟用去重的 PUT 前透過 LRU 驅逐來維持。設為 `0` 停用上限，讓倉庫無限增長。值以 MiB 為單位。 |

**未設定 `BCMR_CAS_DIR` 時的 CAS 路徑**：
- Linux：`~/.local/share/bcmr/cas/`
- macOS：`~/Library/Application Support/bcmr/cas/`
- Windows：`%LOCALAPPDATA%\bcmr\cas\`

本機快取按 `<aa>/<bb>/<60 位十六進位>.blk` 儲存。serve 快取依根目錄身分隔離，容量上限與本機快取分開計算。請使用專用目錄，維護前停止相關傳輸。後續支援去重的上傳可重新填入缺少的區塊。
