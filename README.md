# RustPTT-Server — RustPTT 對講機的語音伺服器

**RustPTT-Server** 是 Android 對講機 App **[RustPTT](https://github.com/sam0324sam/RustPTT)** 的伺服器。
在一台小雲端主機（1 核心、512 MB 就夠）上跑一個執行檔，你的對講機和手機就能在同一個頻道按鍵通話。
伺服器會先把每個人的聲音降噪、音量拉平再轉給其他人，也負責對講機的定位、APK 更新與日誌收集。

> 📥 下載：[Releases](https://github.com/sam0324sam/RustPTT-Server/releases)（Linux、Windows、Docker）

---

## 解決什麼問題

| 痛點 | RustPTT-Server 的做法 |
| :--- | :--- |
| 風大、雪地、車上**聽不清楚** | 伺服器用 AI 模型（DPDFNet）濾掉風聲與雜音，再把音量拉平，所有人聽到的都是同一份乾淨的聲音。對講機不用自己跑模型，不發燙也不耗電 |
| 商用 PoC 對講機**要月費、被平台綁住** | 自己架：一個執行檔，不需要資料庫。最小規格的搶佔式雲端主機每小時約 0.002 美元（2026-12 阿里雲張家口實測，價格會浮動） |
| 便宜的搶佔式主機**會被回收** | 放在 NAS 上的看守程式 [rustptt-guard](rust/rustptt-server/deploy/guard/README.md) 發現主機不見就自動重建，綁回原本的 IP、還原同一個伺服器身分。實測從主機被刪到伺服器恢復約 1.5–2 分鐘，對講機自己連回來，不用改任何設定。被回收前雲端會先預告，伺服器在最後 15 秒主動斷開所有對講機，讓待機中的對講機也立刻開始重連，不會有人晚好幾分鐘才發現 |
| 4G 待機**很耗電** | 閒置逾時預設 900 秒，並提供「探測連線」讓對講機自己測出電信能撐多久的心跳（最長可拉到 435 秒），4G 數據機少被喚醒 |
| 出國、到**中國大陸**用當地 SIM | 可以架在阿里雲、騰訊雲的大陸區域。連不到 GitHub 時有離線安裝包；看守程式會用雲端內網快取，重建時不必走跨境網路 |
| **管理**要開電腦很麻煩 | 用手機的 RustPTT App 以管理員登入，就能新增／刪除頻道、把人移到別的頻道、在地圖上看所有人的位置、要某台對講機上傳日誌 |

## 適合誰、什麼情況

**適合**

* 幾個人到幾十人的小團隊：滑雪、登山、露營、自駕車隊、活動工作人員、社區巡守、家人朋友出遊。
* 用 RustPTT 對講機（例如 Anysecu G393）或裝了 RustPTT 的 Android 手機的人。
* 想自己掌握資料的人：定位、日誌都只存在你自己的主機上。

**不適合**

* 需要像電話一樣多人同時說話（全雙工）：RustPTT 是一次一個人說話的對講機。
* 需要帳號註冊、權限群組、通話錄音存證的大型組織。
* 其他語音 App：這個伺服器只為 RustPTT 設計，也只用 RustPTT 測試。

## 三步開始

1. 準備一台 Linux 主機（1 vCPU／512 MB 以上，雲端 VPS 或家裡的電腦都可以），開放 **TCP 與 UDP 64738**。
2. 從 [Releases](https://github.com/sam0324sam/RustPTT-Server/releases) 下載安裝包，執行 `./install.sh --server-password <你的密碼>`（見〈[安裝](#安裝)〉；也可以用 Windows 或 Docker）。
3. 在對講機或手機的 RustPTT 新增伺服器：填主機位址、埠 64738、你的名字與伺服器密碼，就能通話。

要用手機管理：啟動時設定 `MUMBLE_SUPERUSER_PASSWORD`，手機以使用者名稱 `SuperUser` 和這個密碼登入。
管理員帳號只放在管理者自己的手機上，不要設定到隊員的對講機。

想用搶佔式主機省錢、被回收後自動重建：見 [`deploy/guard/README.md`](rust/rustptt-server/deploy/guard/README.md)。

## 功能一覽

* **AI 降噪**：每位發話者分開處理，延遲約 20 ms；CPU 跟不上時自動改為不降噪，聲音不會中斷。
* **像商用對講機一樣簡單**：不用註冊帳號，只要名字和伺服器密碼；同名的新登入會踢掉舊連線，被踢的一方不會一直重連。
* **4G 省電**：900 秒閒置逾時、探測連線、對講機待機走 TCP，一說話就自動切回 UDP。
* **定位**：對講機把定位點附在心跳裡上傳；手機打開地圖時即時收到所有人的位置，也能一鍵要大家立刻回報。
* **APK 更新（OTA）**：透過同一條連線發送新版 App，可續傳、會驗證 sha256；CI 可以自動推送新版到伺服器。
* **遠端日誌**：對講機當機或手動回報時上傳日誌；管理者也可以遠端要求某台上傳。
* **自動恢復**：程式當掉或卡死會在幾秒內自己重新啟動；每天自動備份伺服器身分與頻道。
* **安全**：TLS 加密控制通道、加密語音、登入失敗自動封鎖 IP、Linux 安裝附防火牆。

---

## 運作細節

以下是給要部署、除錯或改程式的人看的細節。

程式碼在 [`rust/rustptt-server`](rust/rustptt-server)（降噪函式庫在 [`rust/rustptt-denoise`](rust/rustptt-denoise)）。
它以純 Rust 重寫，衍生自 [Mumble](https://github.com/mumble-voip/mumble)，只實作 RustPTT 用到的部分：TLS 控制通道、OCB2 加密 UDP 語音、UDP 不通時改走 TCP。
儲存庫其餘部分是上游 Mumble 的 C++ 原始碼與早期的 C++ 衍生版（`src/murmur`、`deploy/rustptt`），只留作參考，不再部署；
協定定義 [`src/Mumble.proto`](src/Mumble.proto) 仍由 Rust 伺服器編譯時使用。

### 和原版 Mumble Server 的差別

| 項目 | 原版 Mumble Server（`mumble-server`／Murmur） | RustPTT-Server |
| :--- | :--- | :--- |
| 實作 | C++／Qt，需 Qt、Protobuf、資料庫等函式庫 | 純 Rust（tokio），單一執行檔；Linux 發行版為 musl 靜態連結，不需任何執行期函式庫 |
| 資源目標 | 一般伺服器 | 1 vCPU / 512 MB VPS（以此規格測試）；用 mimalloc，定位與日誌的磁碟 I/O 不在語音執行緒上做 |
| 協定版本 | 1.5（含新版 protobuf UDP 格式） | 對外宣告 **1.2.5**：TLS 1.2/1.3 控制通道＋舊版 UDP 語音（OCB2-AES128），UDP 不通時走 TCP（UDPTunnel）。只支援 **Opus** |
| 資料儲存 | SQLite／MySQL／PostgreSQL | **沒有資料庫**：一個 JSON 檔 `rustptt-server.json`（TLS 憑證、SuperUser 密碼雜湊、頻道樹） |
| 使用者帳號 | 可註冊，以用戶端憑證辨識 | **不能註冊**，使用者只有名稱。**同名的新登入會踢掉舊連線**（像商用 PoC 對講機），被踢的一方收到原因，不會一直重連 |
| 權限 | ACL、群組 | **沒有 ACL**：所有人可進任何頻道、說話、傳文字；只有 `SuperUser` 能建立／刪除頻道、移動別人 |
| 管理方式 | 桌面版用戶端、ICE／gRPC、設定檔 | 用手機（RustPTT App）以 `SuperUser` 登入管理；沒有 ICE／gRPC 或其他管理介面 |
| 語音處理 | 只轉發 | 每位發話者經 **DPDFNet 降噪**後重新編碼再轉發（見〈伺服器端降噪〉） |
| 閒置逾時 `timeout` | 預設 30 秒 | 預設 **900 秒**（最小 30）；未登入的連線 10 秒後斷線 |
| 登入失敗封鎖 | `autoban*` 可調（預設 120 秒內 10 次失敗封鎖 300 秒） | **固定不可調**：同一 IP 在 10 分鐘內登入失敗 10 次（伺服器密碼或 SuperUser 密碼錯誤），封鎖該 IP 5 分鐘（連正確密碼也拒絕）；成功登入不計入。同一 IP 最多 8 條未登入的連線。SuperUser 仍不需要伺服器密碼 |
| 探測連線 | 未登入連線的 Ping 被忽略 | 帶 `rustptt_probe` 的 Ping 可保持一條**不登入**的探測連線，回覆中附上伺服器的 `timeout` |
| 4G 待機喚醒 | — | 收到任何驗證過的 UDP 封包就把該使用者的下行語音切回 UDP；改送 TCP 語音則切回 TCP |
| 定位 | — | 定位點與裝置狀態跟著心跳 Ping 上傳；手機開地圖時訂閱即時更新 |
| APK 更新 | — | 透過同一條 Mumble 連線發送 APK，可續傳、sha256 驗證；Linux 安裝可讓 CI 用受限 SSH 推送新版 |
| 日誌 | — | 對講機可上傳日誌，管理者可遠端要求某台上傳 |
| 設定 | `mumble-server.ini`，Docker 版用 `MUMBLE_CONFIG_*` | **只用環境變數**，沿用 `MUMBLE_CONFIG_*` 名稱的子集（見〈設定〉） |

### RustPTT 協定擴充

都加在 [`src/Mumble.proto`](src/Mumble.proto)：

| 位置 | 欄位／訊息 | 用途 |
| :--- | :--- | :--- |
| `Authenticate` 欄位 100 | `rustptt_role` | 1 = 對講機、2 = 手機（0 = 未指定，定位／OTA／日誌不開放） |
| `Ping` 欄位 100、101 | `rustptt_probe`、`rustptt_timeout_s` | 探測連線；伺服器回覆附上 `timeout` 秒數 |
| `Ping` 欄位 102–104 | `rustptt_fixes`、`rustptt_health`、`rustptt_fix_ack` | 心跳帶定位點與裝置狀態；回覆帶已收下的最大序號 |
| TCP 訊息類型 100 | `RustpttLocation` | `SUBSCRIBE`／`UNSUBSCRIBE`／`LOCATE_NOW`（手機）、`SNAPSHOT`／`UPDATE`／`REPORT_NOW`（伺服器） |
| TCP 訊息類型 101 | `RustpttOta` | `CHECK`／`GET` → `INFO`／`DATA`／`ERROR` |
| TCP 訊息類型 102 | `RustpttLog` | `UPLOAD`／`ACK`、伺服器發出的 `REQUEST` |

### 探測連線與 900 秒逾時

RustPTT 在行動網路下改走 TCP 待機，並依電信自動學習心跳間隔，以減少 4G 數據機被喚醒的次數。
它另開一條只送 `rustptt_probe` Ping 的探測連線，測出電信 NAT 能讓閒置連線撐多久，而不影響主連線。
伺服器回覆時告知自己的 `timeout`，用戶端據此決定心跳上限，所以 `timeout` 要夠大（RustPTT 需要 ≥ 270 秒；預設 900，心跳上限 (900 − 30) ÷ 2 = 435 秒）。
探測連線全伺服器最多 64 條、每個 IP 最多 4 條，閒置超過 `timeout` 一樣會被清掉。
代價是：手機突然斷網時，伺服器最多要 `timeout`（15 分鐘）才會把它移出頻道。

### 定位（經由心跳）

* 對講機與手機（角色 1、2）把定位點（`seq`、時間、緯經度、誤差、高度、來源）與裝置狀態（電量、充電、RTT、重連次數、心跳間隔等）放在心跳 `Ping` 裡；
  伺服器回覆 `rustptt_fix_ack`，用戶端據此清掉已送出的點。一般心跳（沒帶定位）不會碰到定位資料。
* 限制：每次心跳最多處理 50 點；每人每 10 分鐘最多收 300 點；每人每天保留 2,000 點；最多 200 人；
  比伺服器時鐘快 10 分鐘以上或超過 7 天的點不收。
* 手機（角色 2）開地圖時送 `SUBSCRIBE`（可帶 `since_ms` 只取較新的點），伺服器分批回 `SNAPSHOT`（每批 ≤ 256 KiB），
  之後有新位置就推 `UPDATE`（每人每秒最多一次，期間的更新會合併）。使用者上線／離線也會推送。
* `LOCATE_NOW`：手機要求所有在線的對講機與手機立刻定位回報，伺服器發 `REPORT_NOW` 給它們。全伺服器 **60 秒冷卻**，冷卻內的要求直接忽略。
* 存檔：定位目錄下的 `YYYY-MM-DD.jsonl`（以定位點的 UTC+8 日期分檔）與每人最後狀態 `latest.json`（最多每 5 秒寫一次），保留 14 天。
  所有檔案 I/O 在獨立執行緒上做，失敗只記 log，不影響語音。
* **標記檔 `.rustptt-locations`**：只有目錄裡有這個檔案時才寫入。沒設定 `RUSTPTT_LOCATION_DIR` 時用 `<資料目錄>/locations`，伺服器自己建立標記檔；
  有設定（例如另一顆雲端硬碟）時，伺服器**絕不**自己建立標記檔，找不到就改為只存記憶體（最多 20,000 行），每 30 秒再檢查，硬碟掛回後自動接手並補寫。

### APK 更新（OTA）

* 伺服器只讀取 OTA 目錄裡的 `latest.apk` 與 `latest.json`（`version_code`、`version_name`、`sha256`、`size`），
  確認 APK 的大小與 sha256 都符合後才提供；不符或只有其中一個檔案時不提供並警告。每 30 秒檢查一次檔案是否變動。
* 對講機與手機（角色 1、2）送 `CHECK` 得到 `INFO`；送 `GET`（帶 sha256 與 offset）後伺服器從 offset 一路送 `DATA` 到檔尾，每則 256 KiB。
  斷線後用同一個 sha256 與已收到的位元組數再 `GET` 即可**續傳**；版本已換掉時回 `ERROR changed`。
* Linux 安裝可選擇建立受限 SSH 帳號，讓 CI 推送新 APK（見〈更新 APK〉）。

### 遠端日誌

* 對講機與手機上傳的日誌存成 `<資料目錄>/logs/<名稱>/<日期>/<時分秒>-<原因>.log.gz`（UTC+8）。
* 限制：單則 ≤ 900 KiB；每人每小時 12 則、全伺服器每小時 120 則；保留 14 天；總量上限 500 MB，超過從最舊的刪。
* 管理者執行 `rustptt-server request-log <名稱>` 留下請求，對方在線時伺服器發 `REQUEST` 要它上傳；請求保留 24 小時。

---

## 伺服器端降噪

```
發話手機 ──Opus──▶ RustPTT-Server ──Opus──▶ 收聽手機
                     ├─ Opus 解碼（16 kHz）
                     ├─ DPDFNet baseline（每 10 ms 一個處理單位，演算法延遲 20 ms）
                     ├─ 音量平衡（只在有人聲時調整，目標約 -18 dBFS）＋柔性限幅
                     └─ Opus 重新編碼（16 kHz、預設 32 kbps VBR、內建 FEC、5% 掉包預估）
```

* UDP 與 TCP（UDPTunnel）的語音都會處理；頻道裡沒人在聽時跳過降噪。
* 依發話者分到固定的工作執行緒（預設 = CPU 核心數，限 2–16），同一人的封包依序處理；每個佇列最多 64 包，滿了丟最舊的非結尾包。
* 處理時間累積落後超過 100 ms 時，該段話剩下的部分改為不降噪（仍用同一個編碼器，聲音不中斷），下一段話恢復。
* 重複或過期的封包丟棄；每段話結束或間隔超過 1.5 秒就重置模型狀態。
* 模型 `dpdfnet_baseline.onnx` 編進執行檔，以 [tract](https://github.com/sonos/tract) 執行，啟動時載入一次（約 0.1 秒）。
* 每段話結束會印一行 `[rustptt-denoise] utterance: packets=… proc_avg=… debt_max=… bypassed=…`；`bypassed` 不是 0 代表 CPU 跟不上。

為什麼選 DPDFNet baseline（16 kHz）：以雪場實錄（風聲、雪板聲、人聲）經同樣的 Opus 路徑比較，用 DNSMOS 評分（1–5 分），
單核成本量測於雲端 AMD EPYC 7763（每 10 ms）：

| 版本 | OVRL（三段平均） | 單核成本 |
| :--- | :--- | :--- |
| 原音（只經 Opus） | 1.29 | — |
| DeepFilterNet3 | 1.78 | 約 620 µs |
| DPDFNet-2 48 kHz | 2.14 | 約 5150 µs（1 vCPU 跑不動） |
| **DPDFNet baseline 16 kHz** | **2.32** | 約 900 µs |

對講機語音只需要 8 kHz 以內的頻寬，16 kHz 取樣不影響清晰度。成本依 CPU 而異，部署到新機器後請先看 log 的 `proc_avg` 與 `bypassed`。

---

## 安裝

到 [Releases](https://github.com/sam0324sam/RustPTT-Server/releases)（標籤 `server-v<版本>`）下載：

| 檔案 | 用途 |
| :--- | :--- |
| `rustptt-server-<ver>-linux-x86_64.tar.gz` | Linux x86-64，靜態執行檔＋`install.sh`（systemd） |
| `rustptt-server-<ver>-linux-aarch64.tar.gz` | Linux ARM64，同上 |
| `rustptt-server-<ver>-windows-x86_64.zip` | Windows：`rustptt-server.exe`＋`start.bat` |
| `rustptt-server-<ver>-docker-amd64.tar.gz` | Docker 映像檔（`docker load` 用，給連不到 ghcr.io 的環境） |
| `SHA256SUMS` | 以上檔案的 sha256 |

不論哪種方式，都要開放 **TCP 與 UDP 64738**（雲端主機還要在安全群組開放）。

### Linux（systemd）

在 Debian 13 上測試（其他 systemd 發行版未測）。以 root 執行：

```bash
sha256sum -c --ignore-missing SHA256SUMS
tar -xzf rustptt-server-<ver>-linux-x86_64.tar.gz
cd rustptt-server-<ver>-linux-x86_64        # 解開後含 rustptt-server 的資料夾
./install.sh --server-password change-me
```

`install.sh` 會：安裝 `/usr/local/bin/rustptt-server`；建立系統帳號 `rustptt` 與強化過的 `rustptt-server.service`；
寫入設定檔 `/etc/rustptt-server/rustptt-server.env`（0600）；狀態放在 `/var/lib/rustptt-server`；
沒有 swap 時建立 1 GB swap 檔；journald 上限 200 MB；並安裝 nftables 防火牆 `rustptt-firewall.service`
（**入站只放行 ssh 與伺服器埠**；對每個來源位址限制新建 TCP 連線：RustPTT 每分鐘 30 條（突發 60）、ssh 每分鐘 10 條（突發 20），UDP 語音不限；已建立的 ssh 連線不受限制；機器上有其他服務時加 `--no-firewall`）。

常用選項（`./install.sh --help` 看全部）：

| 選項 | 說明 |
| :--- | :--- |
| `--server-password PW` | 用戶端加入所需的密碼 |
| `--port N` | TCP／UDP 埠（預設 64738，只在第一次安裝有效） |
| `--state FILE` | 匯入另一台伺服器的 `rustptt-server.json`（保留同一張憑證、SuperUser 密碼與頻道） |
| `--swap-mb N` | swap 大小（預設 1024，0 = 不建立） |
| `--data-disk ID_OR_DEV` | 定位歷史放另一顆硬碟（阿里雲磁碟 ID 或 `/dev` 路徑），掛在 `/var/lib/rustptt-locations` |
| `--format-new-disk` | 允許格式化 `--data-disk`（只限完全空白的硬碟） |
| `--ota-key FILE` | 建立 CI 推送 APK 用的受限 SSH 帳號（見〈更新 APK〉） |
| `--rollback` | 退回上次升級前的版本（必須單獨使用，見下方） |

再執行一次 `install.sh` 就是升級：執行檔與 unit 檔會更新並重新啟動，設定檔、狀態、硬碟與 OTA 設定都保留。
新版執行檔與已安裝的不同時，舊的執行檔與 unit 檔會先留成 `.prev`；新版若 20 秒內沒有啟動並回應 UDP ping，`install.sh` 會自動換回舊版、重新啟動，並以結束碼 1 回報升級失敗。
要手動退回上一版（例如用手機 ssh），在 VPS 上任一個 bundle 目錄執行 `./install.sh --rollback`：它只對調目前版本與 `.prev`，設定檔、防火牆與狀態都不動；再執行一次就換回來。

VPS 請在阿里雲建立 ECS 時選擇「金鑰對」登入（ssh 密碼登入因此保持關閉）。`install.sh` 不會修改 sshd 設定，只在 `sshd -T` 顯示密碼登入開啟時印出 `WARNING`。

```bash
systemctl status rustptt-server
journalctl -u rustptt-server -f        # 即時 log（含降噪統計）
nano /etc/rustptt-server/rustptt-server.env && systemctl restart rustptt-server
```

伺服器每 300 秒在 log 印一行 `status:`，除了 `users`／`udp`／`tcp` 是當下人數，其餘都是這 300 秒內的增量；沒有人登入時不印：

```bash
journalctl -u rustptt-server | grep status:                                  # 每 300 秒的狀態行
journalctl -u rustptt-server | grep -E 'voice path switched|crypt resync'    # 語音路徑切換、加密重新同步
journalctl -u rustptt-server | grep 'UDP address learned'                    # 學到新的 UDP 位址
```

範例：

```
status: users=2 udp=1 tcp=1 voice_dropped=0 resyncs=0 path_switches=2 denoise_processed=1480 denoise_bypassed=0 denoise_overload_dropped=0
```

* `users`：已登入人數；`udp`／`tcp`：目前語音走 UDP 或 TCP 通道的人數。
* `voice_dropped`：因佇列滿、語音額度用盡或封包過舊而丟掉的語音封包數（對已斷線連線送出的不算）。有人掉包時，下面會多一行 `voice drops: name=… session=… dropped=…` 指出是誰。
* `resyncs`：加密序號重新同步次數；`path_switches`：語音在 UDP 與 TCP 之間切換的次數。兩者持續偏高通常代表該用戶的網路不穩。
* `denoise_processed`／`denoise_bypassed`／`denoise_overload_dropped`：降噪處理的封包數、因 CPU 來不及而略過模型的封包數、分片佇列過載而丟棄的封包數；未啟用降噪時為 0。`denoise_bypassed` 是近似值，語句開頭重置的那一包可能漏算。`bypassed` 或 `overload_dropped` 持續不為 0 代表主機算力不足。

單一連線的語音路徑切換與加密重新同步各自每 60 秒最多記一行（附被省略的次數），斷線的那行 log 會帶上該連線的 `voice_dropped`、`resyncs`、`path_switches` 總數。

當機與卡死會自動恢復：

* 發行版執行檔遇到 panic 會直接結束行程（啟動時的 `listening` 那行會印 `panic=abort`），systemd 在 2 秒內重新啟動它。
* 伺服器以 `Type=notify` 啟動，並餵 systemd 看門狗（`WatchdogSec=30`）：每 10 秒確認 world 鎖能在 2 秒內取得、UDP 迴圈仍在運轉，兩者都正常才送出 ping。30 秒沒有 ping 就視為卡死，systemd 先送 SIGABRT（10 秒後 SIGKILL）再重新啟動。沒人說話的閒置伺服器照樣會送 ping，不會被重啟。
* 取捨：降噪工作執行緒 panic 時，以前只有走那條執行緒的人會沒聲音，現在整台伺服器重新啟動，所有人約斷音 2 秒後自動重連。
* `journalctl -u rustptt-server | grep -i watchdog` 可看到看門狗逾時與「withholding the systemd ping」警告。

從開發機打包並部署到 VPS（`package.sh`、`deploy.sh`）、資料碟、NAS 測試 VM 等細節見
[`rust/rustptt-server/deploy/vps/README.md`](rust/rustptt-server/deploy/vps/README.md)。

搶佔式 VPS 被回收時由 NAS 上的看守自動重建，見 [`rust/rustptt-server/deploy/guard/README.md`](rust/rustptt-server/deploy/guard/README.md)。

### Windows

Windows 10／11 與 Windows Server（x64）。執行檔已靜態連結 C 執行階段，不必另裝 Visual C++ 可轉散發套件；降噪一樣內建。

1. 把 `rustptt-server-<ver>-windows-x86_64.zip` 解壓到固定位置，例如 `C:\RustPTT-Server\`。
2. 用記事本打開 `start.bat`，填入伺服器密碼（`MUMBLE_CONFIG_SERVERPASSWORD`）與 SuperUser 密碼（`MUMBLE_SUPERUSER_PASSWORD`），存檔後雙擊執行；
   視窗出現 `listening` 就是好了。資料預設放在 `start.bat` 旁邊的 `data` 資料夾（升級時保留它）。
   SuperUser 密碼設定一次、啟動過後就可以清空，伺服器只保存雜湊。
3. 防火牆開放 TCP 與 UDP 64738（系統管理員 PowerShell；在路由器後面也要轉發這兩個埠）：

   ```powershell
   New-NetFirewallRule -DisplayName "RustPTT-Server TCP" -Direction Inbound -Protocol TCP -LocalPort 64738 -Action Allow
   New-NetFirewallRule -DisplayName "RustPTT-Server UDP" -Direction Inbound -Protocol UDP -LocalPort 64738 -Action Allow
   ```

4. 開機自動啟動：`rustptt-server.exe` 是主控台程式、不是 Windows 服務，改用工作排程器以 SYSTEM 身分執行
   `start.bat /log`（輸出寫到 `data\server.log`，不開視窗）。完整指令見 zip 裡的 `README-windows.txt`。
5. 升級：停止伺服器，換掉 `rustptt-server.exe`，再啟動；`data` 資料夾與 `start.bat` 的設定都保留。

發行版遇到 panic 會直接結束整個行程（與 Linux 相同），Windows 沒有 systemd 幫忙重啟，所以由 `start.bat` 負責：
伺服器以錯誤碼結束時，它會記一行 `rustptt-server exited with code N ... restarting in 5 s`（視窗或 `data\server.log`），
5 秒後重新啟動，對講機約斷音數秒後自動重連。按 Ctrl+C 正常停止時不會重啟。

Windows 版沒有 CI 推送 APK 的 SSH 接收程式，APK 要自己放進 OTA 目錄（見〈更新 APK〉）。

### Docker

映像檔 `ghcr.io/sam0324sam/rustptt-server-rs:latest`（linux/amd64、linux/arm64），以 uid 10000 執行，資料在 `/data`：

```yaml
services:
  rustptt-server:
    image: ghcr.io/sam0324sam/rustptt-server-rs:latest
    container_name: rustptt-server
    restart: unless-stopped
    ports:
      - "64738:64738/tcp"
      - "64738:64738/udp"
    environment:
      - TZ=Asia/Taipei
      - MUMBLE_CONFIG_SERVERPASSWORD=change-me
      - MUMBLE_SUPERUSER_PASSWORD=change-me     # 或改放在 .env
      - MUMBLE_CONFIG_TIMEOUT=900
      - RUSTPTT_DENOISE_ENABLED=true
    volumes:
      - ./data:/data                            # 需讓 uid 10000 可寫：sudo chown 10000 ./data
```

映像檔內建 UDP 健康檢查（需 `MUMBLE_CONFIG_ALLOWPING` 保持開啟）。

**連不到 ghcr.io 時（例如中國大陸）**：從 Releases 下載 `rustptt-server-<ver>-docker-amd64.tar.gz`，複製到主機後載入：

```bash
docker load -i rustptt-server-<ver>-docker-amd64.tar.gz
# 載入後的標籤是 ghcr.io/sam0324sam/rustptt-server-rs:<ver>，compose 的 image 改成這個
docker compose up -d
```

從官方 `mumble-server` 映像檔換過來時請注意：舊的資料庫（頻道、註冊使用者）不會被讀取，伺服器會在 `/data` 產生新的憑證與 `rustptt-server.json`。

---

## 設定

所有設定都是環境變數（Linux 安裝寫在 `/etc/rustptt-server/rustptt-server.env`）。`MUMBLE_CONFIG_` 後面的名稱不分大小寫、底線會被忽略
（`MUMBLE_CONFIG_SERVER_PASSWORD` 等同 `MUMBLE_CONFIG_SERVERPASSWORD`）。

| 變數 | 預設值 | 說明 |
| :--- | :--- | :--- |
| `MUMBLE_CONFIG_PORT` | `64738` | TCP 與 UDP 使用同一個埠 |
| `MUMBLE_CONFIG_HOST` | `0.0.0.0` | 綁定的位址（單一位址） |
| `MUMBLE_CONFIG_TIMEOUT` | `900` | 閒置逾時（秒），至少 30；RustPTT 需要 ≥ 270 |
| `MUMBLE_CONFIG_USERS` | `100` | 同時在線上限 |
| `MUMBLE_CONFIG_BANDWIDTH` | `558000` | 每人頻寬（bit/s），只告知用戶端，伺服器不強制 |
| `MUMBLE_CONFIG_WELCOMETEXT` | 空 | 歡迎訊息 |
| `MUMBLE_CONFIG_SERVERPASSWORD` | 空（不需密碼） | 加入伺服器的密碼（SuperUser 不用這個） |
| `MUMBLE_CONFIG_ALLOWPING` | 開啟 | 回應伺服器清單的 UDP Ping；設定時只有 `1`／`true`／`yes` 算開啟 |
| `MUMBLE_SUPERUSER_PASSWORD` | — | 設定後**每次啟動**都重設 SuperUser 密碼（以 PBKDF2-SHA384 雜湊存檔）；從沒設定過則無法以 SuperUser 登入 |
| `RUSTPTT_DATA_DIR` | `/data` | 資料目錄（Docker 映像檔為 `/data`，Linux 安裝為 `/var/lib/rustptt-server`） |
| `RUSTPTT_LOCATION_DIR` | `<資料目錄>/locations` | 定位歷史目錄；有設定時必須已有 `.rustptt-locations` 標記檔才會寫入 |
| `RUSTPTT_OTA_DIR` | `<資料目錄>/ota` | APK 更新目錄（伺服器只讀） |
| `RUSTPTT_DENOISE_ENABLED` | `true` | `false`／`0`／`off`／`no` 關閉降噪，改為原封不動轉發 |
| `RUSTPTT_DENOISE_BITRATE` | `32000` | 降噪後重新編碼的位元率（12000–96000） |
| `RUSTPTT_DENOISE_WORKERS` | `0` | 降噪執行緒數；0 = CPU 核心數（限 2–16），最多 32 |
| `RUSTPTT_SPOT_NOTICE_URL` | 不設 | 搶佔式回收預告的中繼資料網址；設了就每 5 秒讀一次，回收前 15 秒斷開所有連線並停止接受新連線（Linux 安裝程式在阿里雲、騰訊雲上自動設定） |
| `RUSTPTT_LOG` | `info` | log 層級（`tracing` 的 filter 語法，例如 `debug`） |

**會被忽略**（啟動時記一行 log，不會報錯）：`AUTOBANATTEMPTS`、`AUTOBANTIMEFRAME`、`AUTOBANTIME`（改由下方固定的登入失敗封鎖取代）、`REMEMBERCHANNEL`、`BONJOUR`、
`LISTENERSPERCHANNEL`、`LISTENERSPERUSER`、`DATABASE`、`ICE`、`REGISTERNAME`、`REGISTERPASSWORD`、`REGISTERURL`、`REGISTERHOSTNAME`、
`MESSAGELIMIT`、`MESSAGEBURST`、`OPUSTHRESHOLD`、`CERTREQUIRED`、`SENDVERSION`、`SUGGESTVERSION`、`SUGGESTPOSITIONAL`、
`SUGGESTPUSHTOTALK`、`LOGDAYS`、`DEFAULTCHANNEL`、`USERNAME`、`CHANNELNAME`。其他不認得的 `MUMBLE_CONFIG_*` 會記一行警告。

固定不可調：登入前 10 秒逾時、探測連線上限（64／每 IP 4）、
登入失敗封鎖（同一 IP 10 分鐘內失敗 10 次即封鎖 5 分鐘，成功登入不計入；SuperUser 仍不需要伺服器密碼）、
每 IP 最多 8 條未登入的連線（TLS 交握中或尚未登入；登入成功或成為探測連線後就不佔名額）、`LOCATE_NOW` 60 秒冷卻、日誌與定位的各項上限。

### 資料目錄

| 路徑 | 內容 |
| :--- | :--- |
| `rustptt-server.json` | TLS 憑證與私鑰、SuperUser 密碼雜湊、頻道樹（每次變更時原子寫入）。**換主機時帶著它**，用戶端才會看到同一個伺服器身分 |
| `locations/` | `.rustptt-locations`、`YYYY-MM-DD.jsonl`、`latest.json`（設定 `RUSTPTT_LOCATION_DIR` 時改到該目錄） |
| `ota/` | `latest.apk`、`latest.json`（設定 `RUSTPTT_OTA_DIR` 時改到該目錄） |
| `logs/<名稱>/<日期>/` | 上傳的日誌 `*.log.gz` |
| `requests/` | 等待送出的遠端日誌請求 |

### 狀態備份（VPS）

`install.sh` 會裝一個每日 systemd timer（`rustptt-state-backup.timer`），把 `rustptt-server.json` 複製到 `/var/lib/rustptt-server/backup/rustptt-server-YYYYMMDD.json`（0600），只保留最新 14 份。還原：先 `systemctl stop rustptt-server`，用 `install -m 0600 -o rustptt -g rustptt <備份檔> /var/lib/rustptt-server/rustptt-server.json` 覆蓋狀態檔，再 `systemctl start rustptt-server`。

備份和狀態檔在同一顆系統碟，只能防狀態檔損毀或誤刪，不能防整台主機遺失；異地備份需另外處理。

### 更新 APK

把新版放進 OTA 目錄，**先放 `latest.apk`，再放 `latest.json`**：

```json
{"version_code": 1234567, "version_name": "1.2.3", "sha256": "<APK 的 sha256，小寫 hex>", "size": 12345678}
```

伺服器 30 秒內會驗證並在 log 印出 `ota: offering <version_name> (<size> bytes)`；對講機與手機下次檢查時就會下載。

Linux 安裝可讓 CI 自動推送：`./install.sh --ota-key ota_key.pub` 會建立鎖住密碼的帳號 `rustptt-ota`，
其 `authorized_keys` 以 `restrict,command=…` 限定只能執行 `rustptt-ota-receive`。它從 stdin 收一個只含 `latest.apk` 與 `latest.json` 的 tar（≤ 128 MiB），
在暫存目錄驗證大小與 sha256 後才換上；任何錯誤都保留舊檔。OTA 目錄改為 `/var/lib/rustptt-ota`。手動推送：

```bash
tar -cf - latest.apk latest.json | ssh -i ota_key rustptt-ota@<伺服器> update     # 成功印出 ok <version_name> <sha256>
```

CI 需要的 secrets（`OTA_SSH_KEY`、`OTA_TARGETS`、`OTA_KNOWN_HOSTS`）見 [`deploy/vps/README.md`](rust/rustptt-server/deploy/vps/README.md)。
使用這個帳號前，請先把 sshd 設成只接受金鑰登入。

### 收日誌

```bash
# Linux 安裝（需要和伺服器相同的環境變數）
sudo sh -c 'set -a; . /etc/rustptt-server/rustptt-server.env; exec /usr/local/bin/rustptt-server request-log <名稱>'
sudo ls -lR /var/lib/rustptt-server/logs/<名稱>
sudo zcat /var/lib/rustptt-server/logs/<名稱>/<日期>/*.log.gz | less

# Docker
docker exec rustptt-server rustptt-server request-log <名稱>
```

Windows 則在設好相同 `RUSTPTT_DATA_DIR` 的命令提示字元執行 `rustptt-server.exe request-log <名稱>`。
請求在對方上線前保留 24 小時；日誌檔名稱一律用小寫。

---

## 從原始碼編譯

需要 Rust stable；降噪功能需要 libopus（Debian：`libopus-dev`）。`build.rs` 會用 protox 編譯 `src/Mumble.proto`，不需要 `protoc`，
但必須在完整的儲存庫裡編譯。

```bash
cd rust/rustptt-server
cargo build --release --features denoise     # 不加 --features denoise 則沒有降噪，只轉發語音
cargo test --features denoise
```

Linux 靜態執行檔（musl，靜態連結 libopus）在 Docker 容器裡編譯，產物都放在固定的 Docker volume，不寫進工作目錄：

```bash
rust/cargo-linux.sh rustptt-server build --release --locked --features denoise --target x86_64-unknown-linux-musl
rust/rustptt-server/deploy/vps/package.sh     # 打包成 VPS 安裝包（rust/dist/）
```

Docker 映像檔（在儲存庫根目錄執行）：

```bash
docker build -f rust/rustptt-server/Dockerfile -t rustptt-server-rs .
```

推送到 `master` 時，GitHub Actions（[`.github/workflows/rs-server.yml`](.github/workflows/rs-server.yml)）會跑測試、建 VPS 安裝包並發布映像檔到 GHCR。

---

## 授權

* RustPTT-Server（`rust/rustptt-server`）衍生自 [Mumble](https://github.com/mumble-voip/mumble)，採 **BSD-3-Clause**，見 [LICENSE](LICENSE)。
  儲存庫中的 Mumble C++ 原始碼沿用原專案授權。
* 降噪模型：[DPDFNet](https://github.com/ceva-ip/DPDFNet)（Ceva, Inc.，Apache-2.0），來源版本、SHA-256 與授權見
  [`rust/rustptt-denoise/models/README.md`](rust/rustptt-denoise/models/README.md) 與 [`LICENSE-DPDFNet`](rust/rustptt-denoise/models/LICENSE-DPDFNet)；
  以 [tract](https://github.com/sonos/tract)（MIT／Apache-2.0）執行。
* 問題回報請註明是 RustPTT-Server，而不是原版 Mumble。
