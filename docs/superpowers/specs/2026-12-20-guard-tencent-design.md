# rustptt-guard：騰訊雲版本

## 為什麼要做

阿里雲帳號的審核一直沒有通過，騰訊雲帳號已經審核好了。先假設阿里雲最後過不了，讓同一套 NAS 看守工具也能在騰訊雲北京開機器、
監控、被回收時自動重建。其他行為都照舊。

## 已經決定的事（使用者，2026-12-20）

- 用騰訊雲**競價實例**，北京地區。北京最低規格是 2 核 2G。
- 頻寬用 **100 Mbps**，按流量計費（阿里雲站點維持 5 Mbps）。
- 其他照舊：固定公網 IP、重建後 IP 不變、補回 APK、Telegram 通知、標籤找回資源。

## 做法

考慮過的方法：

1. **同一個 guard，加 `provider = tencent`（採用）。** 看守、建置、部署、OTA 補回這些流程全部共用，只換掉跟雲端溝通的那層。
2. 複製一份騰訊雲專用的 guard。缺點是兩套邏輯會各自漂移，修一個 bug 要修兩次。
3. 用 Terraform 之類的工具。缺點是要多一個相依套件和狀態檔，也跟現有的「自己對帳」做法不合。

### 設定

- 站點設定新增 `provider`，預設是 `aliyun`。設成 `tencent` 時，套用騰訊雲預設值，設定檔裡寫的值優先：
  - 機型：一串 2C2G 機型，依序嘗試。
  - 映像名稱樣式：`Debian 13.*`。不能用 `Debian*13*`，因為實測 `Debian 9.13 64bit` 也會符合；騰訊雲的 `CreatedTime` 是 null，所以依名稱裡的版本號取最新。
  - 系統碟類型：`CLOUD_BSSD`。
  - 頻寬：`eip_bandwidth_mbps = 100`。
- 競價出價可以用 `spot_max_price` 指定。沒寫的話，用 InquiryPriceRunInstances 查該機型的按量價格當上限：只在缺貨時被收回，不會因為出價被蓋過而收回。
- 金鑰放在 NAS 的 `.env`：`TENCENTCLOUD_SECRET_ID`、`TENCENTCLOUD_SECRET_KEY`。
  - `load_secrets` 不再強制要求阿里雲金鑰，改由各家的雲端 client 在第一次呼叫時檢查自己的金鑰。

### 騰訊雲 client（`tencent.py`）

- 只用 Python 標準庫：TC3-HMAC-SHA256 簽名，用 urllib 送 JSON POST 到 `{service}.tencentcloudapi.com`。
- 錯誤分類沿用 `cloud.py` 的錯誤類別：

  | 騰訊雲錯誤 | 對應類別 |
  |---|---|
  | `AuthFailure*`、`UnauthorizedOperation*` | AuthError |
  | `RequestLimitExceeded*` | Throttled |
  | `InternalError*`、HTTP 錯誤、逾時、非 JSON 回應 | Transient |
  | `ResourceInsufficient*`、`ResourcesSoldOut*` | NoStock |
  | `*.NotFound`、`*NotFound` | NotFound |

- 錯誤訊息裡如果出現 SecretId／SecretKey，一律遮掉。

### 騰訊雲資源（`provision_tencent.py`）

所有資源都打上標籤 `rustptt-site=<站點名>`。

- **VPC 與子網**：172.16.0.0/16，用標籤找；子網照可用區建。
- **安全組**：用 ModifySecurityGroupPolicies 一次寫入完整規則，所以重複執行也安全。
  - 入站：TCP/UDP 連接埠、TCP 22。
  - 出站：全部允許。空的安全組可能連出站都擋，裝伺服器時要用 apt。
- **彈性 IP**：AllocateAddresses，`TRAFFIC_POSTPAID_BY_HOUR`，頻寬 `eip_bandwidth_mbps`。
- **金鑰對**：ImportPublicKey，用 RSA 部署金鑰。名稱只用英數和底線，長度上限 25 字。
- **映像**：公用 Debian 映像，取符合樣式中最新的一個，記在狀態檔裡，之後重建都用同一個（跟阿里雲版一樣）。
- **開機器**：RunInstances。
  - 參數：SPOTPAID 或 POSTPAID_BY_HOUR、可用區、VPC／子網／安全組、系統碟。
  - 實例本身不配公網 IP（頻寬 0），對外改用彈性 IP。
  - UserData 用 base64，內容跟阿里雲版同一份 cloud-config。
  - 也帶上 ClientToken 和標籤。
  - 先依序試每個競價機型，都開不成再依序試按量機型。只有「這個機型開不了」類的錯誤會換下一個，其他錯誤直接停下來，跟阿里雲版一樣。
- **綁 IP、開機**：彈性 IP 綁到別台就先解綁，再綁到這台；機器是停止狀態就開機。
- **列出實例**：用標籤 DescribeInstances，轉成跟阿里雲相同的形狀（`InstanceId`、`Status` 為 Running/Stopped/…、`CreationTime`、`InstanceType`、`SpotStrategy`）。
  - 狀態為 `SHUTDOWN`、`TERMINATING`、`LAUNCH_FAILED` 的實例視為不存在，交給重建流程。
  - 這樣 `pick`／`adopt`／watch 的判斷都能共用。

### 共用程式的改動

- 新增 `providers.py`：依站點設定回傳 provision 模組、雲端 client，以及錯誤通知裡用的雲端名稱（阿里雲／騰訊雲）。
- `watch.py`、`cli.py` 改成透過它呼叫，不再直接打阿里雲的 DescribeInstances。

## 不做的事

- 不支援多個可用區自動輪替。
- 不加 Terraform。
- 不改伺服器本身與部署腳本。

## 怎麼驗證

1. 單元測試：
   - 簽名：結構，以及一組固定輸入的固定輸出。
   - 錯誤分類，以及金鑰遮蔽。
   - 用 in-process 假騰訊雲跑：建置、重複執行不重建、競價沒庫存改開按量、被收回後重建、狀態檔遺失後用標籤找回、`up` 的完整流程。
2. 實機：使用者把金鑰填進 `.env` 並同意後，在北京 `up`。
   - 確認對講機連得上。
   - 使用者在主控台刪掉實例，確認約 10 分鐘內重建、IP 不變、APK 補回。
   - 這一步會產生費用，開機前要先取得使用者同意。
