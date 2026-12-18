# RustPTT-Server — RustPTT 對講機專用的 Mumble 伺服器

> **RustPTT-Server** 是 [Mumble](https://github.com/mumble-voip/mumble) 伺服器（`mumble-server`，舊稱 Murmur）的衍生版本，
> 專門搭配 Android 對講機客戶端 **[RustPTT](https://github.com/sam0324sam/RustPTT)** 使用。
> 協定與原版完全相容：一般 Mumble 客戶端照樣能連；RustPTT 連上它則能用到伺服器端 AI 降噪與 4G 省電模式。

最大的差別是**把 AI 降噪從手機搬到伺服器**：每位發話者的語音在伺服器上即時經過
[DPDFNet](https://github.com/ceva-ip/DPDFNet)（Ceva 的串流式神經網路降噪，16 kHz）處理後再轉發，
手機端只保留輕量的防風與限幅處理，因此低階對講機更省電、不發燙，所有收聽者聽到的都是同樣乾淨的聲音。

---

## 與原版 Mumble Server 的差別

| 項目 | 原版 Mumble Server | RustPTT-Server |
| :--- | :--- | :--- |
| **語音處理** | 只轉發，不碰語音內容 | 每位發話者：Opus 解碼（16 kHz）→ **DPDFNet 降噪** → 音量平衡 → 柔性限幅 → Opus 重新編碼（寬頻，32 kbps VBR + FEC）再轉發。Wi-Fi 的 UDP 與 4G 的 TCP 通道（UDPTunnel）都會處理 |
| **即時性保護** | — | 以「處理時間超過音訊長度的累積量」判斷 CPU 是否跟不上；超過 100 ms 時，該段話剩下的部分跳過降噪（仍用同一個 Opus 編碼器，聲音不中斷、不跳動），下一段話自動恢復 |
| **多人同時處理** | — | 依發話者分配到固定的工作執行緒（預設 = CPU 核心數，2–16 個），同一人的封包保證依序處理；每個佇列最多 64 包，過載時優先丟最舊的非結尾包；頻道裡沒人聽時直接略過降噪 |
| **冷啟動** | — | 模型內嵌在執行檔裡，開機載入一次（約 0.1 秒）後由所有發話者共用，並預先建好 4 組發話者狀態，第一位發話者不用等 |
| **封包順序防護** | 照收照轉 | 重複或過期的封包直接丟棄，不送給收聽者；超過 1.5 秒沒收到封包視為新的一段話，重置降噪狀態 |
| **每段話的狀態重置** | — | 每段話結束（收到 Opus 結尾旗標）就把降噪模型的內部狀態還原成初始值，避免上一段話的聲音殘留到下一段（有回歸測試保護） |
| **閒置逾時 `timeout`** | 預設 30 秒 | 預設 **600 秒**：RustPTT 在 4G 下改走 TCP 待機，心跳從 120 秒起依電信自動學習、最長 285 秒（= (600 − 30) / 2），以減少 4G 數據機被喚醒的次數 |
| **心跳探測連線** | 未登入的連線送 Ping 會被忽略，10 秒後因握手逾時斷線 | 帶 `rustptt_probe` 旗標的 Ping 可保持一條**不登入、不進頻道**的探測連線，伺服器回覆並告知自己的 `timeout`；用戶端藉此在不影響主連線的情況下測出電信 NAT 能撐多久。全伺服器最多 64 條、每個 IP 最多 4 條，閒置超過 `timeout` 一樣會被清掉 |
| **4G 待機喚醒** | 收到 UDP Ping 不改變語音通道 | 已驗證的 UDP Ping 會把該使用者的語音通道切回 UDP，讓從 TCP 待機醒來的手機按下 PTT 就能立刻走 UDP |
| **Docker 映像檔** | `mumblevoip/mumble-server` | `ghcr.io/sam0324sam/rustptt-server`：可直接取代官方映像檔（同樣的 `/data` 與 `MUMBLE_CONFIG_*` 環境變數），內建 UDP 健康檢查；提供 `latest`（一般 x86-64，相容無 AVX 的 CPU）與 `avx2` 兩種版本 |

只改了 `mumble-server`；圖形客戶端、Overlay、外掛等其他原版元件都沒有改，也不在映像檔裡。

---

## 降噪架構

```
發話手機 ──Opus──▶ RustPTT-Server ──Opus──▶ 收聽手機
                     │
                     ├─ Opus 解碼（16 kHz；手機照常送收 48 kHz Opus，不必改）
                     ├─ DPDFNet baseline（每 10 ms 一個處理單位，延遲 20 ms）
                     ├─ 音量平衡（只在有人聲時調整，目標約 -18 dBFS，最多放大約 +9 dB）
                     ├─ -1 dBFS 柔性限幅
                     └─ Opus 重新編碼（寬頻、32 kbps VBR、內建 FEC、5% 掉包預估）
```

* 程式碼：Rust 函式庫 [`rust/rustptt-denoise`](rust/rustptt-denoise)（C 介面見 [`include/rustptt_denoise.h`](rust/rustptt-denoise/include/rustptt_denoise.h)），由 `src/murmur/Server.cpp` 的 `DenoiseWorkerPool` 呼叫。
* 編譯時以 CMake 選項 `-DRUSTPTT_SERVER_DENOISE=ON` 開啟；不開就是原版 Mumble 的行為。
* 執行時可用 `RUSTPTT_DENOISE_ENABLED=false` 關閉，伺服器會改回原封不動轉發。

### 為什麼用 DPDFNet baseline

原本用 DeepFilterNet3（48 kHz，衰減上限 30 dB）。拿北海道雪場的三段實錄（風聲、雪板聲、人聲），
以同樣的 Opus 編解碼路徑比較，並用 DNSMOS（微軟的無參考語音品質模型，1–5 分）評分：

| 版本 | OVRL（三段平均） | 單核成本（雲端 AMD EPYC 7763，每 10 ms） |
| :--- | :--- | :--- |
| 原音（只經 Opus） | 1.29 | — |
| DeepFilterNet3 | 1.78 | 約 620 µs（約 6% CPU／每位發話者） |
| DPDFNet-2 48 kHz | 2.14 | 約 5150 µs（約 51%，1 vCPU 的 VPS 跑不動） |
| **DPDFNet baseline（16 kHz）** | **2.32** | 約 900 µs（約 9%） |

DPDFNet baseline 的背景噪音幾乎完全消失，人聲也最完整，CPU 成本仍可接受，因此直接取代 DeepFilterNet3（不提供切換）。
對講機語音只需要 8 kHz 以內的頻寬，16 kHz 取樣不影響清晰度。

* 模型檔 [`rust/rustptt-denoise/models/dpdfnet_baseline.onnx`](rust/rustptt-denoise/models) 編進執行檔，來源版本、SHA-256 與授權見同目錄的 README。
* 以 [tract](https://github.com/sonos/tract) 執行；輸出與官方 onnxruntime 參考實作比對一致（`examples/enhance_raw.rs` 對 `tools/dpdfnet_file.py`）。
* 在 GitHub Actions 單核量測成本：[`.github/workflows/denoise-bench.yml`](.github/workflows/denoise-bench.yml)。

---

## 部署（Docker Compose）

```yaml
services:
  mumble-server:
    image: ghcr.io/sam0324sam/rustptt-server:latest   # CPU 支援 AVX2 可改用 :avx2
    container_name: mumble-server
    restart: unless-stopped
    ports:
      - "64738:64738/tcp"
      - "64738:64738/udp"
    environment:
      - TZ=Asia/Taipei
      - MUMBLE_SUPERUSER_PASSWORD=change-me     # 請改掉，或改放在 .env
      - MUMBLE_CONFIG_TIMEOUT=600               # RustPTT 4G 心跳上限 = (timeout − 30) / 2；需 >= 270
      - RUSTPTT_DENOISE_ENABLED=true
    volumes:
      - ./data:/data
```

更多說明（從官方映像檔切換、4G 省電的取捨）見 [`deploy/rustptt/README.md`](deploy/rustptt/README.md)。

### 環境變數

| 變數 | 預設值 | 說明 |
| :--- | :--- | :--- |
| `RUSTPTT_DENOISE_ENABLED` | `true` | `false` / `0` / `off` 關閉降噪，改回直接轉發 |
| `RUSTPTT_DENOISE_BITRATE` | `32000` | 重新編碼的 Opus 位元率（12000–96000 bps） |
| `RUSTPTT_DENOISE_WORKERS` | CPU 核心數 | 降噪工作執行緒數（1–32） |
| `MUMBLE_CONFIG_*` | — | 與官方映像檔相同：任何 `mumble_server_config.ini` 的設定都能用環境變數指定 |

伺服器 log 每段話結束會印一行 `[rustptt-denoise] utterance: packets=… proc_avg=… debt_max=… bypassed=…`，
可以用來確認 CPU 是否跟得上（`bypassed` 不是 0 代表那段話有部分跳過降噪）。

---

## 自行編譯

推送到 `master` 時，GitHub Actions（[`.github/workflows/docker-build.yml`](.github/workflows/docker-build.yml)）會自動編譯並發布兩種映像檔到 GHCR。本機編譯：

```bash
# Docker 映像檔（需 BuildKit）
docker build -t rustptt-server .
docker build --build-arg RUST_TARGET_CPU=x86-64-v3 -t rustptt-server:avx2 .

# 只跑降噪函式庫的測試（需要 libopus-dev 與 pkg-config）
cargo test --release --manifest-path rust/rustptt-denoise/Cargo.toml
```

不使用 Docker 時，先編出 `librustptt_denoise.so`，再照原版方式編 Mumble，並加上
`-DRUSTPTT_SERVER_DENOISE=ON -DRUSTPTT_DENOISE_LIB=<.so 路徑>`。原版的編譯說明見 [docs/dev/build-instructions](docs/dev/build-instructions/README.md)。

---

## 上游與授權

* 上游專案：[mumble-voip/mumble](https://github.com/mumble-voip/mumble)。原版的使用說明、設定與編譯文件請參考 [Mumble 官網](https://www.mumble.info/documentation/)；問題回報請分清楚是原版還是本衍生版的功能。
* Mumble 原始碼沿用原專案授權，詳見 [LICENSE](LICENSE)。
* 降噪模型：[DPDFNet](https://github.com/ceva-ip/DPDFNet)（Ceva, Inc.，Apache-2.0，授權全文見 [`rust/rustptt-denoise/models/LICENSE-DPDFNet`](rust/rustptt-denoise/models/LICENSE-DPDFNet)），以 [tract](https://github.com/sonos/tract)（MIT / Apache-2.0）執行。
