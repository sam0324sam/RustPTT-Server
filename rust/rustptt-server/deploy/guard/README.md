# rustptt-guard — RustPTT 雲端 VPS 的看守與重建

跑在 NAS 的 Docker 裡的小工具（純 Python 標準庫）。它每 30 秒檢查一次阿里雲或騰訊雲上的 RustPTT 伺服器 VPS（搶佔式／競價實例）；
連續 2 輪都找不到實例（被回收）就自動重建：開機器、綁原本的 EIP、安裝伺服器、還原身分，再用 Telegram 通知。
映像檔 `ghcr.io/sam0324sam/rustptt-guard`（linux/amd64）由 CI 在 master 推送時建置。

## 1. NAS 上的目錄

```
/vol2/1000/docker/rustptt-guard/
├── compose.yml          # 本目錄的 compose.yml
├── .env                 # 密鑰（chmod 600），欄位見下
├── sites/               # 每個站點一份設定，掛載為唯讀
│   ├── japan.conf
│   ├── japan.authorized_keys   # 選填：額外允許 ssh 登入 VPS 的公鑰
│   └── japan.ota_keys          # CI 部署用公鑰（OTA 上傳用）
└── data/                # 狀態、金鑰、種子、已下載的安裝包（容器以 uid 1000 讀寫）
    └── japan/state-seed.json
```

先建好目錄再設擁有者（uid 1000），否則 bind mount 會被建成 root、容器無法寫入：`mkdir -p sites data && chown -R 1000:1000 sites data`。

`.env` 欄位（值一律放這裡，不要寫進 `sites/`、不要進 git）：

```
ALIBABA_CLOUD_ACCESS_KEY_ID=change-me
ALIBABA_CLOUD_ACCESS_KEY_SECRET=change-me
RUSTPTT_SERVER_PASSWORD=change-me
TELEGRAM_BOT_TOKEN=change-me
TELEGRAM_CHAT_ID=change-me
```

阿里雲金鑰只透過這兩個環境變數交給 `aliyun` CLI，不使用 profile 或設定檔；地區由站點設定的 `region` 決定。
這裡用的是主帳號 AccessKey（使用者的決定）；`.env` 務必 `chmod 600`。

騰訊雲站點（`provider = tencent`，見下節）改用這兩行，阿里雲那兩行可以不填：

```
TENCENTCLOUD_SECRET_ID=change-me
TENCENTCLOUD_SECRET_KEY=change-me
```

兩家的金鑰都只檢查「有沒有填」，不會出現在日誌、通知或錯誤訊息裡。站點用的雲端沒有填金鑰時，該站點每輪都會回報設定錯誤，其他站點不受影響。

## 2. 站點設定 `sites/japan.conf`

```ini
[site]
region = ap-northeast-1
zone = ap-northeast-1a
server_version = <伺服器版本，例如發行頁上的版本號>
# 其餘選項（機型、磁碟、EIP 頻寬、連接埠…）見 sites/example.conf
```

公鑰放在 `sites/japan.authorized_keys` 與 `sites/japan.ota_keys`（一行一把）。

### 騰訊雲站點 `sites/beijing.conf`

```ini
[site]
provider = tencent
region = ap-beijing
zone = ap-beijing-6
server_version = <伺服器版本>
```

`provider = tencent` 時，沒寫的選項用騰訊雲的預設值：

| 選項 | 預設值 | 說明 |
|---|---|---|
| `spot_types` / `payg_types` | `SA5.MEDIUM2 S6.MEDIUM2 SA9.MEDIUM2 S5.MEDIUM2 SA2.MEDIUM2` | 2 核 2G，新 CPU 優先（伺服器降噪要算力），依序嘗試 |
| `image_name_pattern` | `Debian 13.*` | 公用映像名稱；騰訊雲不給映像建立時間，符合的映像依名稱裡的版本號取最新 |
| `disk_category` | `CLOUD_BSSD` | 系統碟類型 |
| `eip_bandwidth_mbps` | `100` | 彈性 IP 頻寬上限，按流量計費 |
| `spot_max_price` | 不寫 | 競價出價；不寫就用該機型的按量價格，只在機房缺貨時被收回 |

騰訊雲的資源一樣打上 `rustptt-site=<站點>` 標籤：VPC、子網、安全組（TCP/UDP 連接埠、TCP 22，出站全開）、彈性 IP、金鑰對（名稱 `rustptt_<站點>`）。
頻寬是上限而不是保證：按流量計費只收實際用量，上限只是擋住失控時的帳單，建議另外在騰訊雲主控台設費用告警。

**北京內網快取（COS）。** 從台灣到大陸機器的線路只有每秒 10–17 KB，15 MB 的伺服器安裝包要傳 20 分鐘以上。
所以騰訊雲站點每次部署都經過一個同地域的私有儲存桶 `rustptt-<站點>-<APPID>`（第一次自動建立，並開啟全球加速）：

- NAS → 儲存桶：走全球加速，約每秒 700 KB，安裝包約 20 秒，APK 約 10 秒；同一個檔案（依 sha256 命名）只傳一次。
- 儲存桶 → 機器：走騰訊雲內網，約每秒 65 MB，一秒內完成，不收內網流量費。
- 機器上從不放金鑰：它只拿到單一檔案、幾分鐘內有效的預簽名網址，經 ssh 標準輸入傳過去，不進指令列也不進日誌。
- 快取壞了或拿不到時，自動改走原本的 ssh 續傳（慢但會完成），完成後機器再把檔案補進儲存桶。

費用：存儲幾十 MB 每月不到 0.01 元；全球加速上傳每 GB 約 0.5 元起（一次部署不到 0.02 元）；內網下載免費。
旅程結束、釋放資源時，這個儲存桶可以在 COS 主控台一起刪掉。

**阿里雲內網快取（OSS）。** 阿里雲站點用同樣的做法，換成同地域的私有 OSS 儲存桶 `rustptt-<站點>-<帳號 ID>`
（第一次自動建立；帳號要先在主控台開通 OSS，開通免費）。大陸區新開的儲存桶**不准從預設外網網域讀寫檔案**
（`PublicEndpointForbidden`，要綁備案過的自有網域才行，2026-12-20 實測），所以 NAS 只負責建立與檢查儲存桶：
檔案第一次照舊用 ssh 續傳送到機器，再由機器經內網端點 `oss-<地域>-internal.aliyuncs.com` 放進儲存桶；
之後的重建直接從內網拉（實測 7 MB 的 APK 1.3 秒），不收流量費。查詢、列出、刪除儲存桶裡的檔案也都由機器代做
（預簽 URL 經 ssh stdin 傳過去，不上命令列、不進日誌）。簽名用 OSS V4（新帳號不能用 V1）。
OSS 沒開通或拿不到時同樣退回 ssh 續傳。

舊檔不會累積：每次部署、重建或送出新 APK 之後，儲存桶只留「設定的伺服器版本」和「目前的 APK」兩個檔案，其餘刪掉；
NAS 的 `data/<站點>/bundles/` 只留設定的版本；機器上的 `~/rustptt-guard-cache/` 裝完就清掉 APK、只留目前的安裝包。

**APK 跟著家裡的伺服器走（`ota_source`）。** CI 推 APK 到大陸機器一樣要跨境（7 MB 約 7 分鐘），所以讓 CI 只推家裡的伺服器，
大陸站點設定：

```ini
ota_source = root@192.168.31.7
```

並把能登入那台的金鑰放在 `data/<站點>/ota_source/key`、主機金鑰放在 `data/<站點>/ota_source/known_hosts`。
看守每分鐘看一次那台的 `latest.json`（區網，很便宜）；版本變新就複製過來，經儲存桶送到站點的機器，
Telegram 通知「已提供新版 APK …」。版本號比站點現有的舊就不動，送失敗下一分鐘再試。

## 3. 放入身分種子

身分種子是測試機上 `/var/lib/rustptt-server/rustptt-server.json` 的複本（含 TLS 憑證與頻道樹，
讓重建後的伺服器維持同一個身分，手機不用重新信任）。**在 NAS 上**直接複製到位，不要 `cat` 到終端機，也不要經過其他電腦：

```sh
cd /vol2/1000/docker/rustptt-guard
mkdir -p data/japan
( umask 077 && ssh root@<測試機IP> 'cat /var/lib/rustptt-server/rustptt-server.json' > data/japan/state-seed.json )
chmod 600 data/japan/state-seed.json
chown -R 1000:1000 data      # 用 root／sudo 建的檔案，容器（uid 1000）讀寫不到
ls -ln data/japan/state-seed.json   # 應顯示 -rw------- 1000 1000
```

## 3.5 確認能拉取映像

CI 第一次發佈後，先在 NAS 確認拉得到：

```sh
docker pull ghcr.io/sam0324sam/rustptt-guard:latest
```

若出現 `denied`，到 GitHub 的套件設定（Package settings → Change visibility）把套件改成 Public，再重試。

## 4. 指令

所有指令都在 NAS 的 `/vol2/1000/docker/rustptt-guard/` 下執行。

```sh
docker compose pull                                  # 取得最新映像（第一次見下方「確認能拉取映像」）
docker compose run --rm rustptt-guard up japan       # 第一次建置：開機器、綁 EIP、安裝、還原種子
docker compose up -d                                 # 開始看守（每 30 秒一輪）
docker compose logs -f                               # 看日誌
docker compose run --rm rustptt-guard status         # 每個站點一行狀態
docker compose run --rm rustptt-guard redeploy japan # 把 server_version 指定的版本裝到現有機器上
docker compose run --rm rustptt-guard pause japan   # 暫停：看守不再對該站點動作
docker compose run --rm rustptt-guard resume japan  # 恢復看守
```

注意：

- `watch` 只負責「重建」；必須先成功 `up` 過一次（記錄了已部署的實例），否則回報 `not-set-up` 而不動作。
- 站點所用雲端的金鑰沒有設定時，該站點的指令會以 1 結束（`status` 會把它列為設定錯誤）。
- `up` 缺少 `data/japan/state-seed.json` 會直接停下來；站點已 `pause` 時 `up` 也會拒絕執行（先 `resume`）。
- 對已在運作的站點再跑一次 `up`，會重新匯入身分種子並重啟伺服器：之後新增的頻道、註冊會遺失。
- `up`、`redeploy` 與看守不會同時處理同一個站點：看守正在處理時，指令會等它這一輪結束（最多 10 分鐘，逾時以 1 結束）。
  看守剛建好新實例、還沒部署完時，`redeploy` 會拒絕執行，等看守部署完再試。
- 第一次 `up` 會把當時符合 `image_name_pattern` 的映像記在 `data/japan/state.json`，之後每次重建都用同一個映像
  （該映像下架時才重新查一次）。
- 容器有 healthcheck：`data/heartbeat` 3 分鐘內沒更新就是 unhealthy（啟動後 5 分鐘內不算，因為第一輪可能卡在長時間部署）。單輪超過 3 分鐘（重建或 `redeploy`）也可能短暫顯示 unhealthy，不影響運作，也不會觸發重啟。
- 雲端 API 暫時出錯、被限流時，那一輪不做任何動作（只有「明確回報沒有實例」才算實例不見）。
- OTA 的 APK 會自動備份：伺服器正常時，看守每 10 分鐘看一次 VPS 上的 `latest.json`，版本變了就把 APK 存到 `data/japan/ota/`（核對 sha256）。重建或 `up` 裝完伺服器後，若 VPS 上還沒有 APK，就把這份放回去，通知會寫「APK 已補回 …」。已經有 APK 的伺服器（例如 CI 剛推過）不會被覆蓋。

## 5. 旅程結束：先 `pause` 再釋放資源

到阿里雲／騰訊雲主控台釋放（刪除）實例、EIP 之前，**先**執行：

```sh
docker compose run --rm rustptt-guard pause japan
```

否則看守會把刪掉的實例當成被回收，連續 2 次看不到（約 30–40 秒）就自動重建一台。暫停後，看守完全不會動該站點。
只有 `resume` 會解除暫停；`up` 不會（站點暫停時 `up` 直接拒絕）。要再次使用時：

- 只暫停、資源沒刪：`resume japan` 即可。
- 資源已釋放：先 `resume japan`，再 `up japan`。

## 6. 按量付費之後換回搶佔式

重建時看守會先依 `spot_types` 依序嘗試搶佔式（某個機型沒庫存或在該可用區不能開，就換下一個），全部失敗才改開按量付費
（`payg_types`），並發 Telegram 通知；按量付費也全部失敗就發「重建失敗」，下一輪再試。
`disk_category` 可以依序寫好幾種系統碟（例如 `cloud_essd_entry cloud_efficiency`）：機型不收某種系統碟就換下一種再試，全部不收才換下一個機型。經濟型 `ecs.e-*` 只收 ESSD（`cloud_essd_entry` 最便宜），t5／t6 只收 `cloud_efficiency`。騰訊雲站點只用第一種。
按量付費實例開著時，看守視為正常（`ok`），**不會**自己換回搶佔式。要手動換回：

1. `docker compose run --rm rustptt-guard pause japan`
2. 到主控台刪除按量付費的實例（EIP 保留）
3. `docker compose run --rm rustptt-guard resume japan`

恢復後看守連續 2 輪（約 2 分鐘）看不到實例，就會重新建立，並再次從搶佔式機型開始嘗試。
期間伺服器是離線的，請在離峰時做。

## 7. 疑難排解

- `docker compose logs -f` 看每輪的結果；Telegram 會通知「找不到實例」「重建成功」「重建失敗」「認證錯誤」「改開按量付費」。
- `<EIP>` 是 `status` 顯示的位址；手機端的伺服器位址不需要改，因為重建會綁回同一個 EIP。
- 完整設計見 [`docs/superpowers/specs/2026-12-19-cloud-guard-design.md`](../../../../docs/superpowers/specs/2026-12-19-cloud-guard-design.md)，
  騰訊雲版本見 [`docs/superpowers/specs/2026-12-20-guard-tencent-design.md`](../../../../docs/superpowers/specs/2026-12-20-guard-tencent-design.md)。
