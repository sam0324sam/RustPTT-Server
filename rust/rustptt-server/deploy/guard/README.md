# rustptt-guard — RustPTT 雲端 VPS 的看守與重建

跑在 NAS 的 Docker 裡的小工具（純 Python 標準庫）。它每 60 秒檢查一次阿里雲上的 RustPTT 伺服器 VPS（搶佔式實例）；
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
建議用只有 ECS／VPC（EIP）權限的 RAM 子帳號金鑰。

## 2. 站點設定 `sites/japan.conf`

```ini
[site]
region = ap-northeast-1
zone = ap-northeast-1a
server_version = <伺服器版本，例如發行頁上的版本號>
# 其餘選項（機型、磁碟、EIP 頻寬、連接埠…）見 sites/example.conf
```

公鑰放在 `sites/japan.authorized_keys` 與 `sites/japan.ota_keys`（一行一把）。

## 3. 放入身分種子

身分種子是測試機上 `/var/lib/rustptt-server/rustptt-server.json` 的複本（含 TLS 憑證與頻道樹，
讓重建後的伺服器維持同一個身分，手機不用重新信任）。**在 NAS 上**直接複製到位，不要 `cat` 到終端機，也不要經過其他電腦：

```sh
cd /vol2/1000/docker/rustptt-guard
mkdir -p data/japan
( umask 077 && ssh root@<測試機IP> 'cat /var/lib/rustptt-server/rustptt-server.json' > data/japan/state-seed.json )
chmod 600 data/japan/state-seed.json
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
docker compose up -d                                 # 開始看守（每 60 秒一輪）
docker compose logs -f                               # 看日誌
docker compose run --rm rustptt-guard status         # 每個站點一行狀態
docker compose run --rm rustptt-guard redeploy japan # 把 server_version 指定的版本裝到現有機器上
docker compose run --rm rustptt-guard pause japan   # 暫停：看守不再對該站點動作
docker compose run --rm rustptt-guard resume japan  # 恢復看守
```

注意：

- `watch` 只負責「重建」；必須先成功 `up` 過一次（記錄了已部署的實例），否則回報 `not-set-up` 而不動作。
- 沒有在環境變數設定阿里雲金鑰時，`status` 也會以 1 結束（和其他指令一樣需要 `.env`）。
- `up` 缺少 `data/japan/state-seed.json` 會直接停下來。
- 容器有 healthcheck：`data/heartbeat` 3 分鐘內沒更新就是 unhealthy（啟動後 5 分鐘內不算，因為第一輪可能卡在長時間部署）。單輪超過 3 分鐘（重建或 `redeploy`）也可能短暫顯示 unhealthy，不影響運作，也不會觸發重啟。
- 阿里雲 API 暫時出錯、被限流時，那一輪不做任何動作（只有「明確回報沒有實例」才算實例不見）。

## 5. 旅程結束：先 `pause` 再釋放資源

到阿里雲主控台釋放（刪除）實例、EIP 之前，**先**執行：

```sh
docker compose run --rm rustptt-guard pause japan
```

否則看守會把刪掉的實例當成被回收，2 輪後自動重建一台。暫停後，看守完全不會動該站點。
要再次使用時 `resume`（或重新 `up`）。

## 6. 按量付費之後換回搶佔式

重建時看守會先依 `spot_types` 依序嘗試搶佔式，全部無庫存才改開按量付費（`payg_types`），並發 Telegram 通知。
按量付費實例開著時，看守視為正常（`ok`），**不會**自己換回搶佔式。要手動換回：

1. `docker compose run --rm rustptt-guard pause japan`
2. 到阿里雲主控台刪除按量付費的實例（EIP 保留）
3. `docker compose run --rm rustptt-guard resume japan`

恢復後看守連續 2 輪（約 2 分鐘）看不到實例，就會重新建立，並再次從搶佔式機型開始嘗試。
期間伺服器是離線的，請在離峰時做。

## 7. 疑難排解

- `docker compose logs -f` 看每輪的結果；Telegram 會通知「找不到實例」「重建成功」「重建失敗」「認證錯誤」「改開按量付費」。
- `<EIP>` 是 `status` 顯示的位址；手機端的伺服器位址不需要改，因為重建會綁回同一個 EIP。
- 完整設計見 [`docs/superpowers/specs/2026-12-19-cloud-guard-design.md`](../../../../docs/superpowers/specs/2026-12-19-cloud-guard-design.md)。
