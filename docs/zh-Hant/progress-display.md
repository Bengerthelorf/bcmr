---
title: 進度顯示
section: guide
order: 4
locale: zh-Hant
---

執行 `copy`、`move` 或 `remove` 時，進度直接顯示在指令下方，不切換畫面，也不接管鍵盤。短作業通常只留下結果；長作業則逐步顯示進度，結束後自動收合。

## 選擇輸出模式

| 選項 | 行為 |
|---|---|
| `--progress=auto` | 預設。先讀取[設定](./configuration.md)中的 `progress.style`，否則在環境允許時使用 inline。 |
| `--progress=inline` | 明確要求在目前的終端機動態顯示，覆寫設定中的樣式。 |
| `--progress=tui` | 相容舊指令，等同於 `inline`，不再進入全螢幕。 |
| `--progress=plain` | 在記錄中保留整個指令的摘要，不使用顏色或游標控制。錯誤寫入 stderr。 |
| `--progress=off` | 關閉進度。`-q` 也會隱藏逐檔詳細訊息。 |
| `--json` | 即使同時使用 `-q` 或 `--progress=off`，stdout 仍輸出 [NDJSON 事件](../ablation/json-schema.md)。這是獨立選項，不是進度樣式。 |

若啟動時 stdout 已重新導向、終端機不支援動態顯示（例如 `TERM=dumb` 或 `unknown`），或視窗小於 26 欄 × 3 列，即時模式會切回 plain。`NO_COLOR=1` 只移除顏色；需要靜態記錄時請選 `plain`。`-v` 會保留逐檔訊息。預覽與必要的確認並非進度，互動刪除也不會以動態更新遮蓋提示。

## 查看背景工作

`bcmr status ID --watch` 使用相同的行內版面，只顯示最新進度。暫時沒有新記錄時顯示 `Waiting for job update`，不沿用舊速度。已結束的工作直接顯示結果。Ctrl+C **只停止查看**，不會取消背景工作，可用相同指令重新查看。

此指令使用 `--progress=plain` 或重新導向時，會逐行重播文字記錄；`--progress=off` 只保留結果。`--json` 一律重播完整事件。

## 判讀進度

以下範例來自 96 欄和 38 欄的 tmux 實測。`fixture` 是迴路測試端。遠端準備或連線較慢時，`Preparing transfer` 或 `Connecting` 只顯示耗時，不猜測後端或百分比。

```text
❯ bcmr copy -V --bandwidth-limit=768KiB clip.mov exports/
  ⠙ Copying  ━━━━━━━━━━━━━━━━━━━━───────────────────────────────   40%    787 KiB/s   ETA 00:02
    832 KiB / 2 MiB · 00:01 elapsed · BLAKE3 pending · clip.mov                           Local
```

介面稍後才出現，避免快速複製時閃爍。總量未知時，`Scanning` 顯示已找到的項目數。窄視窗會將速度與 ETA 放在另一列。無法估計時以橫線表示，不代表即將完成。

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

第一列是目前傳輸的總進度，第二列顯示邏輯大小、已完成項目和實際使用的後端。要求 Direct 不代表已連上 Direct。後端回報降級時會標明 `fallback`。平行傳輸最多展開六列明細，視窗較矮時減少列數，實際作業數可能更多。檔名依終端機顯示寬度截短。若兩列截短後同名，會盡量保留可區分兩者的部分，例如鏡頭編號或上層目錄名稱的末尾。控制字元會跳脫。大幅縮小視窗時，終端機本身可能將先前的列重新排入捲動記錄。

空間不足時，處理中的檔案數會移到速度旁邊。摘要優先保留驗證結果和實際遠端後端，再顯示耗時與平均速度。`SSH/serve` 是 `SSH (serve)` 的窄視窗簡寫，與 SSH 命令串流不同。

**100% 不等於成功。** `Finalizing` 時可能仍在驗證、發布檔案或收尾。`BLAKE3 pending` 表示已要求驗證，`Verifying BLAKE3` 表示已回報正在驗證。只有最終結果能確認成功。

```text
  ✓ Downloaded 4 files · 3.8 MiB · 2.17s · avg 1.7 MiB/s · Direct · BLAKE3 verified
```

## 摘要與中斷

```text
Done: 2.00 MiB in 1.03s | 1 item | avg 1.93 MiB/s | verified | Local
```

僅涉及目錄的複製顯示 `Prepared`，不宣稱校驗了檔案。`Reused` 表示單一檔案的所有邏輯位元組都來自已有內容。失敗時保留原因和能複核的檔案狀態：

```text
❯ bcmr move -V --append notes.md archive/
  ✗ Error moving 'notes.md': Verification failed for 'archive/notes.md'
    Source kept. Original destination still present.
```

plain 第一項是邏輯大小。速度依應用層傳輸量計算，不含重用的前綴、複製時共用的區塊、重新命名和刪除，也不是磁碟或網路介面的實測速率。`verified` 只適用於已驗證的一般檔案內容，不涵蓋中繼資料或連結目標。原生重新命名本身不算內容驗證。失敗時可能顯示 `Stopped`。指令碼應同時檢查最終 `result` 與結束碼；需要內容保證時，另行檢查 `verified`。

本機單檔失敗時，inline 與 plain 會盡可能說明來源與目的地的狀態；JSON 則提供 [`file_state`](../ablation/json-schema.md)。`Source kept` 表示目錄項目的身分與中繼資料仍相符，不代表重新驗證過檔案內容。

覆寫或刪除前，輸入 `y` 並按 Enter 才會確認，直接按 Enter 表示拒絕。未按 Enter 就結束輸入時，即使已輸入 `y` 也會取消操作。使用 `-i` 時，先前逐項確認並完成的刪除不會復原。

Ctrl+C 要求取消，處理後結束碼為 130；Unix 處理 SIGTERM 後為 143。Unix 前景傳輸可用 Ctrl+Z 暫停、`fg` 恢復。本機移動會嘗試還原已隔離但尚未刪除的來源檔案。後續步驟失敗時，已發布的檔案可能保留。SIGKILL 和斷電會阻止正常清理。
