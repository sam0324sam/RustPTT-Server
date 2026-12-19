# rustptt-guard：NAS 上自動建機、部署、監控、重建 VPS — 設計（簡化版）

## 目的
使用者出國期間家裡電腦不開機，VPS 是搶佔式實例，隨時可能被回收或被手動刪除。需要一個跑在台灣 NAS 上的常駐程式：
- 一個指令從無到有建好 VPS 並部署到可用（對講機輸入 IP 即可使用）。
- 發現主機不見，自動在同地區重建、恢復服務；對講機不用做任何事就連回。

先用阿里雲日本（東京，ap-northeast-1）驗收；之後改設定檔換張家口。

## 使用者的決定
- Docker 容器跑在 NAS（`/vol2/1000/docker/rustptt-guard`）；映像由 GitHub CI 推到 GHCR，**NAS 不 build**。
- 先建 20 GB 資料碟（不隨實例釋放）→ EIP 固定 IP → 開實例；實例用金鑰對登入。
- 規格 1C/0.5G 搶佔式（`ecs.t5-lc2m1.nano`），Debian 13。
- 搶佔式沒庫存（A）：先試其他小規格搶佔式，都沒有就開按量付費；之後由使用者手動換回。
- 用**主帳號 AccessKey**（不開 RAM 子帳號），由使用者自己填進 NAS `.env`。
- **一切從簡**（2026-12-19）。真正必要的身分只有 4 樣：伺服器密碼、SuperUser 密碼、伺服器憑證、SSH 主機金鑰。頻道、帳號、定位、日誌、OTA 檔都是小事，重建後遺失可接受。
- 資料碟留著，只放定位紀錄（沿用現有 `install.sh --data-disk`，不改）。
- VPS 上的資料不傳回 NAS。
- Telegram 通知：偵測到不見、重建成功或失敗、改開按量付費、API 認證失敗。

## 做法
身分由 **NAS 保管**，每次建機都推上去：
- **身分種子** `data/<site>/state-seed.json`：伺服器狀態檔格式（憑證、私鑰、SuperUser 雜湊、頻道）。第一次由現有 NAS 測試機的狀態檔複製一份（對講機已信任這張憑證，換伺服器也不會跳提示）。新實例部署時以 `install.sh --state` 匯入。
- **伺服器密碼**：`.env` 的 `RUSTPTT_SERVER_PASSWORD`，部署時以 `--server-password` 傳入。
- **SSH 主機金鑰**：守護程式第一次 `up` 時產生一組 ed25519，存在 `data/<site>/`；建機時放進 cloud-init user-data 的 `ssh_keys`，開機就是固定的主機金鑰，守護程式全程用嚴格驗證連線。（主機私鑰會在實例 metadata 裡；能讀到它的人本來就已掌控帳號或主機，可接受。）
- **登入**：阿里雲金鑰對用守護程式自己的部署金鑰；其他管理用公鑰（例如電腦）由 user-data `ssh_authorized_keys` 加入。
- **OTA**：CI 的公鑰放在 site 設定目錄，部署時以 `--ota-key` 傳入；主機金鑰固定，GitHub 的 `OTA_KNOWN_HOSTS` 不用改。
- **伺服器版本**：site 設定檔的 `server_version`，從 GitHub release 下載安裝包並以資產 digest 驗證；升級就是改設定、執行 `redeploy`。

## 監控（每 60 秒，一個簡單的「對齊」迴圈）
- `paused` → 跳過。
- 查帶標籤 `rustptt-site=<site>` 的實例。API 出錯 → 這輪不動作（認證錯誤發 Telegram，30 分鐘去重）。
- 0 台且連續 2 次 → 建新實例（含規格備援）。
- 實例 `Stopped` → 確認資料碟、EIP 已掛 → 開機。
- 實例 `Running` 但還沒部署過（`deployed_instance_id` 不同）→ 部署（新實例匯入身分種子，帶資料碟但不格式化）→ UDP ping 確認 → Telegram「重建成功」。
- 重建失敗 → Telegram（同一 site 每 30 分鐘最多一則），下一輪再試。
- 過渡狀態（Pending/Starting/Stopping）→ 等。

## 指令
`up SITE`（建資源＋第一次部署）、`watch`（常駐）、`status`、`pause SITE`、`resume SITE`、`redeploy SITE`。

## 非目標 / 反目標
- 非目標：VPS 資料備份回 NAS；跨可用區重建（資料碟綁可用區）；自動拆除資源；網頁介面；e2e 模擬環境（直接用日本實機驗收）。
- 反目標：API 抖動時誤判不見而重複建機；使用者想刪機時又被建回來（所以要 `pause`）；秘密出現在日誌、通知、映像或 Git。

## 測試
- 單元測試（假的 `aliyun` CLI）：建資源只建一次、規格備援到按量付費、API 錯誤不重建、paused 不動作、Stopped 會開機、未部署的實例會部署、通知去重、秘密不外洩。
- 日本實機驗收：`up` → 對講機使用 → 手動刪實例 → 10 分鐘內恢復、對講機自動連回、不跳憑證提示、CI OTA 推送成功 → `pause` 後刪除不重建。

## 相依
- 不需要改伺服器或 `install.sh`。
- 實機驗收前：使用者把 AccessKey、伺服器密碼填進 NAS `.env`；伺服器要有包含目前版本的 GitHub release。
