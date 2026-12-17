# RustPTT-Server：極致省電部署（方案 1）

## 為什麼伺服器要改

RustPTT 用戶端在**行動網路**下改走「TCP 待機」：語音經既有 TCP 連線轉送（UDPTunnel），不再維持 UDP NAT 洞，
所以心跳可以從 **25 秒拉長到 120 秒**，大幅減少 4G 數據機被喚醒的次數（Tail Time）。

標準 Mumble Server 的 `timeout` 預設 **30 秒**（舊 NAS 設定為 75 秒）：超過這個時間沒收到用戶端任何 TCP 訊息就踢人。
120 秒心跳在 75 秒逾時的伺服器上會**每分鐘多被踢一次**，所以伺服器必須先改。

| 項目 | 值 |
|---|---|
| 用戶端行動網路心跳 | 120 秒（Wi-Fi 維持 45 秒、走 UDP） |
| 用戶端判定斷線 | 連續 2 次 Ping 無回應（約 240 秒） |
| **伺服器 `timeout`** | **300 秒**（必須 ≥ 250） |

## 部署步驟（NAS Docker）

1. **先升級伺服器，再更新手機 App。** 反過來的話，新版 App 在舊伺服器（75 秒）上會反覆斷線重連。
2. 在既有的 Mumble Server compose 裡把 `MUMBLE_CONFIG_TIMEOUT` 改成 `300`（或直接使用本目錄的 `docker-compose.yml`）。
   沿用既有的 `./data` 資料夾即可保留頻道、帳號與憑證。
3. `docker compose up -d` 重建容器。
4. 確認生效：

   ```sh
   docker exec rustptt-server grep -i '^timeout' /data/mumble_server_config.ini
   ```

   應顯示 `timeout=300`。

> ⚠️ 若曾經透過 Ice/gRPC 對某個虛擬伺服器單獨設定過 `timeout`，資料庫裡的值會覆蓋 ini（`Server.cpp` 讀取 `getConfigurationTo(..., "timeout", ...)`）。
> 有疑慮時用管理工具把該虛擬伺服器的 `timeout` 清掉或設為 300。

## 原始碼變更

- `src/murmur/Meta.cpp`：`iTimeout` 預設 30 → **300**（自行編譯 `mumble-server` 時即為省電預設值）。
- `auxiliary_files/mumble-server.ini`：說明 RustPTT 預設值與下限。

官方映像檔不需重新編譯，靠 `MUMBLE_CONFIG_TIMEOUT` 即可得到相同行為。

## 取捨

- 手機突然斷網（沒來得及斷線）時，伺服器最多要 **5 分鐘**才會把「殭屍使用者」從頻道清掉（原本 75 秒）。
- 行動網路下語音走 TCP：遇到嚴重掉包時可能比 UDP 多一點延遲抖動，PTT 對講通常感覺不出來。
