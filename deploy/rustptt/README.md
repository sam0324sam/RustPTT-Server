# RustPTT-Server：NAS 部署與 4G 省電設定

本目錄的 [`docker-compose.yml`](docker-compose.yml) 使用 `ghcr.io/sam0324sam/rustptt-server` 映像檔（含伺服器端 DPDFNet 降噪，見[專案 README](../../README.md)），
可直接取代官方的 `mumblevoip/mumble-server`：沿用既有的 `./data` 資料夾即可保留頻道、帳號與憑證。

## 為什麼伺服器要改

RustPTT 用戶端在**行動網路**下改走「TCP 待機」：語音經既有 TCP 連線轉送（UDPTunnel），不再維持 UDP NAT 洞，
所以心跳可以從 **25 秒拉長到 120 秒起跳**，再依電信自動學習拉長（見下方〈自動學習心跳〉），大幅減少 4G 數據機被喚醒的次數（Tail Time）。

標準 Mumble Server 的 `timeout` 預設 **30 秒**（舊 NAS 設定為 75 秒）：超過這個時間沒收到用戶端任何 TCP 訊息就踢人。
120 秒心跳在 75 秒逾時的伺服器上會**每分鐘多被踢一次**，所以伺服器必須先改。

| 項目 | 值 |
|---|---|
| 用戶端行動網路心跳 | 120 秒起，自動學習最長 (`timeout` − 30) / 2 = **285 秒**（Wi-Fi 維持 45 秒、走 UDP） |
| 用戶端判定斷線 | 連續 2 次 Ping 無回應 |
| **伺服器 `timeout`** | **600 秒**（必須 ≥ 270） |

## 自動學習心跳

各家電信（以及出國漫遊時）的 NAT 閒置逾時不同，固定心跳不是太耗電就是會被斷線。RustPTT 用「雙連線探測」自動找出每家電信能撐多久：

1. 主連線維持已知安全的心跳；另外開一條**探測連線**連到同一個伺服器埠，只送帶 `rustptt_probe` 旗標的 Ping，不登入、不進頻道。
2. 探測連線閒置 120、150、180……秒後送 Ping，同時主連線也送一次 Ping 當對照：探測有回應 = 成功；探測沒回應但主連線有 = NAT 已過期（失敗）；兩邊都沒回應 = 網路本身有問題，這次不算。
3. 主連線心跳 = 最長成功的閒置時間再扣安全邊際，且不超過 (`timeout` − 30) / 2，確保連續漏 2 次 Ping 也不會被伺服器踢掉。探測最長只試到 `timeout` − 30。
4. 結果依電信代碼記住（漫遊另外記），失敗的值 3 天後重試；主連線若在已學到的心跳下斷線兩次就重新學習。

伺服器回覆探測時會一起告知自己的 `timeout`，所以 `timeout` 越大，用戶端能學到的心跳越長。原版 Mumble Server 不認得探測，用戶端會自動停用學習、維持 120 秒。

## 部署步驟（NAS Docker）

1. **先升級伺服器，再更新手機 App。** 反過來的話，新版 App 在舊伺服器（75 秒）上會反覆斷線重連。
2. 在既有的 Mumble Server compose 裡把 `image` 換成 `ghcr.io/sam0324sam/rustptt-server:latest`（CPU 支援 AVX2 可用 `:avx2`），
   並把 `MUMBLE_CONFIG_TIMEOUT` 改成 `600`；或直接使用本目錄的 `docker-compose.yml`。
3. `docker compose pull && docker compose up -d` 重建容器。
4. 確認生效：

   ```sh
   docker exec rustptt-server grep -i '^timeout' /data/mumble_server_config.ini
   ```

   應顯示 `timeout=600`。容器 log 應出現 `[rustptt-denoise] Initialized DPDFNet baseline` 與 `model warmup OK`。

> ⚠️ 若曾經透過 Ice/gRPC 對某個虛擬伺服器單獨設定過 `timeout`，資料庫裡的值會覆蓋 ini（`Server.cpp` 讀取 `getConfigurationTo(..., "timeout", ...)`）。
> 有疑慮時用管理工具把該虛擬伺服器的 `timeout` 清掉或設為 600。

## 原始碼變更

- `src/murmur/Meta.cpp`：`iTimeout` 預設 30 → **600**（自行編譯 `mumble-server` 時即為省電預設值）。
- `src/murmur/Messages.cpp`、`Server.cpp/.h`、`src/Mumble.proto`：心跳探測連線（Ping 新增 `rustptt_probe`、`rustptt_timeout_s` 欄位）。
- `auxiliary_files/mumble-server.ini`：說明 RustPTT 預設值與下限。

若仍使用官方映像檔，也能靠 `MUMBLE_CONFIG_TIMEOUT=600` 得到相同的逾時行為，但沒有伺服器端降噪與心跳探測：RustPTT 收到的會是未降噪的聲音，4G 心跳固定 120 秒。

## 取捨

- 手機突然斷網（沒來得及斷線）時，伺服器最多要 **10 分鐘**才會把「殭屍使用者」從頻道清掉（原本 75 秒）。
- 學習期間每支手機多一條閒置的探測 TCP 連線（約 30 分鐘，學完即關閉）。
- 行動網路下語音走 TCP：遇到嚴重掉包時可能比 UDP 多一點延遲抖動，PTT 對講通常感覺不出來。

## APK 更新與日誌（OTA / logs）

OTA 推送與遠端日誌由 Rust 伺服器負責，這個 Docker（C++ murmur）部署不支援。

- NAS 的暫存測試環境已改為一台 Debian VM（用同一份 `install.sh` 安裝），設定方式見 `rust/rustptt-server/deploy/vps/README.md` 的「NAS staging VM」。
- 若 Rust 伺服器仍以容器執行，只能掛載一個 ota 目錄並設定 `RUSTPTT_OTA_DIR` 指向它；容器沒有 SSH 推送（檔案要自行放進該目錄，格式見 vps README）。
- 容器內要日誌：`docker exec rustptt-rs rustptt-server request-log <名稱>`。
