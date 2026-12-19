# rustptt-guard：NAS 上自動建機、部署、監控、重建 VPS — 設計

## 目的
使用者出國期間家裡電腦不開機。VPS 是搶佔式實例，隨時可能被回收（或被人手動刪掉）。需要一個**不靠電腦**、跑在台灣 NAS 上的常駐程式：
- 一個指令把 VPS 從無到有建好、部署到服務可用（對講機輸入 IP 即可全功能使用）。
- 持續監控；發現某地區的主機不見了，自動在同地區重建並恢復服務，IP、憑證、頻道、帳號、定位紀錄都不變。

驗收先用阿里雲日本（東京，ap-northeast-1）；測完改設定檔即可換成張家口。

## 使用者的決定
- 以 Docker 容器跑在 NAS 上（`/vol2/1000/docker/rustptt-guard`）。映像由 GitHub CI 建置推到 GHCR，**NAS 不 build**。
- 先建立 **20 GB 資料碟（不隨實例釋放）**，再建立 **EIP 固定 IP**，最後才開實例。實例用**金鑰對登入**。
- 實例規格 1C / 0.5G 搶佔式（`ecs.t5-lc2m1.nano`），Debian 13。
- **搶佔式沒庫存時（A）**：先試清單上其他小規格搶佔式，都失敗就開**按量付費**同規格，保證服務恢復；之後由使用者手動換回搶佔式。
- 重建後 **SSH 主機金鑰不變**（電腦、CI 的 OTA 推送都不會出現「主機金鑰已變更」）。
- 阿里雲 AccessKey 由使用者自己填進 NAS 的 `.env`；AI 不經手、不顯示。使用者決定（2026-12-19）**不開 RAM 子帳號，用主帳號 AccessKey**；`ram-policy.json` 仍提供，日後想收緊時可用。

## 目標 / 非目標 / 反目標
- **目標**
  - `up <site>`：建好網路、安全組、資料碟、EIP、金鑰對、實例，部署伺服器，確認服務可用。重複執行不會重複建立資源。
  - `watch`（常駐）：每 60 秒檢查；實例不見 → 重建 → 服務恢復，目標 10 分鐘內。
  - 重建後對講機**不用做任何事**就自動連回（同 IP、同憑證、同密碼）。
  - `redeploy <site>`：升級伺服器版本（取代電腦上的 `deploy.sh`）。
  - `status`、`pause <site>` / `resume <site>`。
- **非目標（第一版）**
  - 跨可用區重建（資料碟綁可用區；整個可用區不能用時手動處理，從空狀態重新開始）。
  - 把資料碟內容備份回 NAS。
  - 自動拆除全部資源（旅程結束由使用者在主控台釋放，或之後再加指令）。
- **反目標**
  - 使用者想關機或刪機時，守護程式違背意思又把機器建回來、一直計費。→ 必須有 `pause`，且狀態寫在 NAS 上，容器重啟後仍有效。
  - 重建時把空的狀態蓋掉舊的（憑證換掉 → 對講機全部要重新信任）。
  - AccessKey、伺服器密碼、私鑰出現在日誌、映像、user-data 或 Git 裡。

## 做法比較
1. **NAS 守護程式（採用）**：NAS 用阿里雲 API 建機，SSH 進去跑現有 `install.sh`。沿用已驗證的部署路徑；首次部署和重建走同一套流程。缺點：NAS 斷電或斷網時無法自動恢復（可接受，hub 時代 NAS 就是依賴）。
2. 阿里雲彈性伸縮（ESS）維持 1 台：不靠 NAS，但無法把同一顆資料碟和 EIP 掛回去，要在實例裡再寫一套 API 呼叫，難除錯。不採用。
3. 實例開機時自己從資料碟安裝（user-data）：NAS 不需 SSH，但首次部署和升級還是要另一條路，兩條路徑都要測。不採用（只借用開機早期掛碟這一步，見下）。

## 架構

### 資料碟成為「持久層」
現在系統碟上的東西，重建後會消失。改成全部放在資料碟（掛在 `/srv/rustptt`，ext4，標記檔由 install.sh 建立）：

| 資料碟目錄 | 對應位置 | 內容 |
|---|---|---|
| `locations/` | `/var/lib/rustptt-locations` | 定位紀錄（現有） |
| `state/` | `/var/lib/rustptt-server` | 狀態檔（憑證、SuperUser 雜湊、頻道、帳號）、備份、OTA 檔 |
| `etc/` | `/etc/rustptt-server` | 伺服器設定、env（含密碼） |
| `ssh-host/` | `/etc/ssh/ssh_host_*` | SSH 主機金鑰 |

- 以 bind mount 掛到原位置，伺服器程式**不用改路徑**。
- **與先前決定 A'（只有 locations 放資料碟、沒碟也能跑）的差異**：state 和 etc 移到資料碟後，資料碟不在就不啟動伺服器，以免用空狀態產生新憑證。系統由守護程式保證「先掛碟再開機」，所以實際不會發生；手動部署沒有資料碟時維持舊行為（全放系統碟）。
- install.sh 新增遷移：資料碟是空的（剛格式化）→ 把現有系統碟上的內容搬進去；資料碟已有內容 → 以資料碟為準，不覆蓋。

### 主機金鑰在 sshd 啟動前還原
- 建立實例時帶 cloud-config 的 `bootcmd`（開機最早期執行，sshd 之前）：等資料碟出現 → 掛上 → 若 `ssh-host/` 有金鑰就複製到 `/etc/ssh/`。
- user-data **不含任何秘密**，只有掛碟和複製指令。
- 守護程式用 NAS 保存的主機公鑰做**嚴格驗證**連線；只有首次建立（資料碟還沒有金鑰）時接受新金鑰並記下。

### 建機順序（每次重建都一樣）
1. CreateInstance（建立後是停止狀態），帶標籤 `rustptt-site=<site>`、金鑰對、安全組、交換機、user-data，不配公網 IP。
2. AttachDisk（同一顆資料碟）。
3. AssociateEipAddress（同一個 EIP）。
4. StartInstance。
5. SSH（嚴格主機金鑰）→ 推安裝包 → `install.sh --data-disk <disk-id>` 加既有參數 → 等 systemd 就緒 → UDP ping。

規格選擇順序（A）：設定檔的搶佔式清單逐一嘗試（`SpotStrategy=SpotAsPriceGo`），全部失敗 → 按量付費第一個規格。每次結果寫日誌。

### 監控狀態機（每個 site，每 60 秒）
- **paused** → 不做任何事。
- **running 且 UDP ping 正常** → 健康。
- **running 但 ping 連續失敗 5 分鐘** → 只寫警告（服務層由 systemd watchdog 處理），不重建。
- **stopped（不是守護程式停的）** → StartInstance。
- **找不到帶標籤的實例（連續 2 次）** → 重建。失敗依 1、2、5、10 分鐘退避重試，持續重試。
- 同時只會有一個重建在跑（檔案鎖）。

### 安裝包
- 從 GitHub release（`rs-server-release.yml` 已產出 VPS 安裝包）下載設定檔指定的版本，用 `SHA256SUMS` 驗證，快取在 NAS。
- 重建時用「上次成功部署的版本」，不會偷偷升版。

### 不備份回 NAS（使用者決定）
- 資料碟上的資料不重要，**不拉回 NAS**。資料碟真的壞掉或可用區整個不能用時，接受從空狀態重新開始（新憑證、重建頻道與帳號）。

### Telegram 通知（使用者決定）
- 以下事件發訊息到使用者的 Telegram bot：
  - 偵測到實例被回收或不見；
  - 重建成功（附 IP、規格、計費方式、耗時）；
  - 重建失敗（附原因；之後每次重試失敗不重複轟炸，最多每 30 分鐘一則）；
  - 改開了**按量付費**；
  - API 認證失敗。
- bot token 與 chat id 放 NAS `.env`（`TELEGRAM_BOT_TOKEN`、`TELEGRAM_CHAT_ID`），由使用者自己填。發送失敗只寫日誌，不影響重建。

### NAS 目錄
```
/vol2/1000/docker/rustptt-guard/
  compose.yml          # image: ghcr.io/sam0324sam/rustptt-guard:<tag>
  .env                 # 0600：ALIBABA_CLOUD_ACCESS_KEY_ID/SECRET、RUSTPTT_SERVER_PASSWORD、TELEGRAM_BOT_TOKEN、TELEGRAM_CHAT_ID（使用者自己填）
  sites/japan.conf     # 地區、可用區、規格清單、映像、版本…（無秘密）
  data/                # 守護程式自己寫：資源 ID、主機公鑰、部署私鑰、安裝包快取、日誌、paused 標記
```
- 部署用 SSH 私鑰在 `data/` 內由守護程式首次啟動時產生，公鑰匯入阿里雲成為實例金鑰對。電腦的公鑰另由 install.sh 加入（設定檔列出）。

### RAM 子帳號權限
提供一份自訂策略（只含 ECS 實例、磁碟、金鑰對、安全組、VPC/交換機、EIP 所需動作），文件附 JSON，使用者在主控台建立子帳號並套用。

### 映像
- `deploy/guard/` 下：Dockerfile（Debian slim + 固定版本並驗證 sha256 的 aliyun CLI + openssh-client + jq + curl）、bash 腳本。
- CI workflow：改到 `deploy/guard/` 時建置並推 `ghcr.io/sam0324sam/rustptt-guard`。

## 測試
- **離線測試（CI 與電腦）**：假的 `aliyun` 指令（用 JSON 檔模擬雲端資源），加上現有的 Debian 13 systemd 容器模擬 VPS。涵蓋：首次 `up`、刪除實例 → 重建、搶佔式全失敗 → 按量付費、`pause` 不重建、stopped → start、主機金鑰不變、狀態檔不被覆蓋。
- **真機驗收（日本）**
  1. NAS 上執行 `up japan`，一路到服務可用。
  2. 兩台對講機輸入 EIP，通話、定位、OTA、要日誌都正常。
  3. 使用者在主控台手動刪除實例。
  4. 守護程式 10 分鐘內重建完成；對講機自動連回，憑證沒變（不跳信任提示），頻道與帳號都在，定位歷史還在。
  5. 電腦 `ssh` 不出現主機金鑰警告；CI OTA 推送成功。
  6. `pause japan` 後刪除實例，守護程式不重建。

## 補充規則（審查後定案；標「AI 決定」者為設計者判斷，使用者可推翻）

- **版本以資料碟為準**（AI 決定）：install.sh 每次成功安裝後把版本寫到資料碟 `etc/deployed-version`。重建時安裝這個版本；NAS 紀錄只是備援。CI 的 OTA 推的是 **APK**，不會改伺服器版本。伺服器版本只會經由 `redeploy`（或電腦上的 `deploy.sh`）改變。
- **搶佔回收行為**（AI 決定）：`SpotInterruptionBehavior=Terminate`，被回收就是釋放。
  - 資料碟用 CreateDisk 獨立建立，掛載時明確設 `DeleteWithInstance=false`；EIP 是獨立資源，實例釋放後留在帳號裡，只是解除綁定。
  - 重建前，若資料碟或 EIP 仍綁在某台非執行中的舊實例上，先解除綁定。
  - stopped 的實例先嘗試 StartInstance；連續 3 次失敗才釋放它、走重建流程（含規格備援）。
- **API 錯誤絕不等於「實例不見」**（硬規則）：只有 DescribeInstances **成功**回傳「該標籤 0 台」才算不見。認證失敗、限流、網路錯誤一律不動作，寫錯誤日誌；認證失敗額外標成嚴重錯誤。
- **資料碟格式化**（硬規則）：只有 `up` 在**這次自己剛建立**的空碟上才帶 `--format-new-disk`；重建永不格式化。資料碟沒有標記檔但有資料 → 停下、報錯，不動它。資料碟開啟阿里雲自動快照（沿用先前決定）。
- **install.sh 改造屬於本專案**（第一個任務），在 hardening 合併後進行：
  - 資料碟多掛載點以 bind mount 實作，資料碟用 `Requires=`（state 在碟上時沒碟就不啟動）。
  - OTA 帳號的 `authorized_keys` 也放資料碟（`etc/ota-authorized_keys`），重建後 CI 推 OTA 不用重設。
  - 伺服器密碼經 SSH 的 stdin 傳入，不放 argv；資料碟已有 env 時重建不需要密碼。
  - 電腦的公鑰列在 site 設定檔，由 install.sh 加入 root 的 `authorized_keys`（也存資料碟）。
- **安全組**（AI 決定）：RustPTT 埠 TCP+UDP 對所有來源開放；**22 也對所有來源開放**。
  - 理由：CI 的 OTA 推送從 GitHub 的動態 IP 連進來（NAS 是固定 IP，但 GitHub 不是）。
  - 保護靠：只允許金鑰登入（建機就用金鑰對，密碼登入關閉）＋ nftables 每來源限速（hardening Task 10）。
- **NAS `data/` 遺失時**（AI 決定）：資源一律用標籤重新找回（不只信任 NAS 紀錄）。主機公鑰遺失時，以「接受新金鑰」連線並寫警告。部署私鑰遺失時，產生新的並匯入；舊實例無法登入，由使用者決定要不要重建。
- **張家口**（AI 決定）：帳號是國際站，CLI 用國際站端點。跨境 SSH 不穩時延長逾時、重試；ping 失敗本來就不會觸發重建。正式上線前另做一次張家口驗收。
- **按量付費備援的費用**：`status` 顯示每台的計費方式，並發 Telegram 通知。

## 留給實作者決定
- 腳本內部結構、日誌格式、狀態檔格式。
- Debian 13 映像 ID 的查詢方式（依名稱在該地區查最新的官方映像，或寫死在設定檔）。
- RAM 策略的精確動作清單（以實際 API 呼叫為準，越少越好）。

## 相依與順序
- 在 server hardening 計畫（Task 8、12、13）完成合併之後動工：會改到同一個 install.sh。
- 真機驗收需要使用者：建立 RAM 子帳號並把 key 填進 NAS `.env`。
