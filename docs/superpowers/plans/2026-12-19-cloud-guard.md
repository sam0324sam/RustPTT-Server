# rustptt-guard 實作計畫

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal：** NAS 上的 Docker 守護程式：一個指令在阿里雲從無到有建好 RustPTT VPS；實例被回收或刪除時，自動在同可用區重建並恢復服務，IP、憑證、帳號、頻道、定位、SSH 主機金鑰都不變。

**Architecture：** 兩部分。（1）`install.sh` 讓 20 GB 資料碟成為持久層：狀態、設定、OTA、定位、SSH 身分全部放資料碟，新系統碟裝上同一顆碟即恢復原身分。（2）`rustptt-guard`（Python 標準庫，呼叫 `aliyun` CLI）負責建資源、建機、SSH 跑 `install.sh`、每 60 秒監控、重建、Telegram 通知；映像由 CI 推到 GHCR，NAS 只拉。

**Tech Stack：** bash、systemd、cloud-init（Debian 13）；Python 3（Debian 13 內建版本，**只用標準庫**）、`unittest`；`aliyun` CLI；Docker、GitHub Actions、GHCR。

**Spec：** `docs/superpowers/specs/2026-12-19-cloud-guard-design.md`（已核准）。

## Global Constraints

- **NAS 不 build**：映像只由 GitHub Actions 建置並推到 `ghcr.io/sam0324sam/rustptt-guard`。伺服器 crate 只能用 `rust/cargo-linux.sh rustptt-server …` 建置，Windows 上不跑原生 cargo。
- **秘密只來自環境變數**：`ALIBABA_CLOUD_ACCESS_KEY_ID`、`ALIBABA_CLOUD_ACCESS_KEY_SECRET`、`RUSTPTT_SERVER_PASSWORD`、`TELEGRAM_BOT_TOKEN`、`TELEGRAM_CHAT_ID`（NAS `.env`，0600，使用者自己填）。任何日誌、例外訊息、Telegram 訊息、user-data、映像、Git 都不得出現它們；`repr()` 必須遮蔽。伺服器密碼經 SSH stdin 傳，不放 argv。
- **資源標籤**：所有守護程式建立的資源帶標籤 `rustptt-site=<site>`。重新找回資源一律依標籤，不只信 NAS 紀錄。
- **搶佔式**：`SpotStrategy=SpotAsPriceGo`、`SpotInterruptionBehavior=Terminate`。規格依設定檔 `spot_types` 順序嘗試，全部無庫存 → 依 `payg_types` 順序開按量付費（`SpotStrategy=NoSpot`）。
- **資料碟**：20 GB，用 CreateDisk 獨立建立，掛上後設 `DeleteWithInstance=false`；開自動快照策略。**只有 `up` 在本次剛建立的空碟上才帶 `--format-new-disk`；重建永不格式化。**
- **監控規則**（每 site，每 60 秒）：
  - 只有 DescribeInstances **成功**且該標籤 **0 台**、**連續 2 次**才算不見 → 重建。
  - API 任何錯誤 → 不動作；認證錯誤 → Telegram 嚴重通知（30 分鐘去重）。
  - `Stopped` → StartInstance；連續 3 次失敗 → 刪除該實例、走重建。
  - `Pending`/`Starting`/`Stopping` → 等待。
  - Running 但 UDP ping 連續失敗 5 分鐘 → 只發警告，不重建。
  - 重建失敗依 60、120、300、600 秒退避，之後每 600 秒重試，不停止。
  - `paused` → 什麼都不做（狀態存 NAS，容器重啟後仍有效）；每個重建步驟之間檢查 paused。
- **Telegram 事件**：偵測到不見、重建成功（IP、規格、計費方式、耗時）、重建失敗（同一 site 每 30 分鐘最多一則）、改開按量付費、API 認證失敗。發送失敗只寫日誌。
- **安全組**：RustPTT 埠（預設 64738）TCP+UDP 與 22/TCP 都對 `0.0.0.0/0` 開放。
- **SSH 主機金鑰**：守護程式用 NAS 保存的主機公鑰嚴格驗證。例外：守護程式**自己在 15 分鐘內建立**的實例，主機金鑰不符時接受、寫警告，並在 `install.sh` 還原資料碟上的主機金鑰後重新嚴格驗證。
- **持久層路徑**：資料碟掛在 `/srv/rustptt`；以 bind mount 對應：`state/`→`/var/lib/rustptt-server`、`etc/`→`/etc/rustptt-server`、`ota/`→`/var/lib/rustptt-ota`、`locations/`→`/var/lib/rustptt-locations`；`ssh/host/`、`ssh/root_authorized_keys`、`ssh/ota_authorized_keys` 由 install.sh 同步。資料碟根目錄保留既有標記檔 `.rustptt-locations`，另加 `.rustptt-layout`（內容 `2`）。
- **Commit**：`install.sh`/`deploy.sh` 相關用 `feat(rs-server)`/`fix(rs-server)`；守護程式用 `feat(guard)`/`fix(guard)`。每個 commit 訊息結尾：`Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`。不 commit `.superpowers/`。
- **部署驗證（install.sh 任務）**：`rust/rustptt-server/deploy/vps/package.sh` 後跑 `rust/rustptt-server/deploy/vps/test/run-vps-sim.sh --server-password ci-test`，RC=0、無 `FAIL`。
- **守護程式單元測試**：`python3 -m unittest discover -s rust/rustptt-server/deploy/guard/tests -v` 全過（在電腦上用 `docker run --rm -v …:/src python:3-slim …` 或 WSL 執行皆可；CI 用 Debian 13 的 python3）。

## Review Focus

1. **API 抖動不得誤判不見**：DescribeInstances 逾時、限流、認證失敗時，絕不重建、絕不重複建第二台。→ Task 5 `test_api_errors_never_rebuild`
2. **過渡狀態**：舊實例在 `Pending`/`Starting`/`Stopping`，或已刪除但資料碟/EIP 還沒解綁時，不能卡死也不能重複建；先等、再解綁、再建。→ Task 4 `test_stale_bindings_are_released_first`、Task 5 `test_transitional_states_wait`
3. **守護程式中途重啟**：建到一半（實例已建立但未掛碟/未綁 EIP/未部署）容器被重啟，下一輪要能接續完成，不另建一台。→ Task 5 `test_resume_half_built_instance`
4. **資料碟裡的 UID 與新系統不同**：新系統 `useradd --system` 給的 uid 可能和舊的不同，服務仍要能讀寫資料碟。→ Task 1 sim 檢查 "rebuild with different uids"
5. **使用者刪機前忘了 pause**：`pause` 必須在重建流程進行中也生效（下一個步驟邊界停下，不再建新資源）。→ Task 5 `test_pause_stops_rebuild_between_steps`

---

### Task 1：資料碟持久層（layout 2）

**Files：**
- Modify：`rust/rustptt-server/deploy/vps/install.sh`、`rust/rustptt-server/deploy/vps/rustptt-server-datadisk.conf`、`rust/rustptt-server/deploy/vps/rustptt-state-backup.service`（若需要 `RequiresMountsFor`）
- Modify：`rust/rustptt-server/deploy/vps/test/run-vps-sim.sh`、`rust/rustptt-server/deploy/vps/README.md`、`README.md`

**Interfaces：**
- Produces：
  - `install.sh --data-disk ID_OR_DEV`：資料碟改掛 `/srv/rustptt`（fstab 以 UUID，`nofail`），四個 bind mount 依 Global Constraints；service drop-in 改為 `RequiresMountsFor=/var/lib/rustptt-server /etc/rustptt-server /var/lib/rustptt-ota /var/lib/rustptt-locations`。
  - **layout 1 遷移**：資料碟有 `.rustptt-locations` 但沒有 `.rustptt-layout` → 把根目錄下除標記檔與 `lost+found` 外的全部項目搬進 `locations/`，寫 `.rustptt-layout`=`2`。
  - **系統碟 → 資料碟**：資料碟的 `state/`、`etc/`、`ota/` 為空時，把系統碟上現有內容搬進去（第一次啟用資料碟）。
  - **資料碟 → 新系統**：資料碟已有 `etc/rustptt-server.env` 時以資料碟為準，不覆蓋，也不需要 `--server-password`。
  - 每次掛載後：`state/`、`locations/` 遞迴 chown 給本機 `rustptt`，`ota/` 給 `rustptt-ota`（擁有者已正確時略過）。
  - 成功就緒後寫 `/etc/rustptt-server/VERSION`（bundle 的 VERSION 內容）；`.prev` 機制同時保存 `VERSION.prev`，`--rollback` 一起交換。
  - 沒有 `--data-disk` 且之前也沒有設定資料碟時，行為與現在完全相同（全在系統碟）。

- [ ] **Step 1：寫失敗的 sim 檢查。** 在現有 data disk 情境之後新增 `### rebuild` 情境：
  1. 記錄目前的 TLS 憑證指紋、`rustptt-server.json` 的 SuperUser 雜湊與頻道清單、`locations/` 檔案數。
  2. **模擬新系統碟**：停用並移除 `rustptt-*` units、umount 所有相關掛載、移除 fstab 相關行、`rm -rf /etc/rustptt-server /var/lib/rustptt-server /var/lib/rustptt-ota /var/lib/rustptt-locations /srv/rustptt /usr/local/bin/rustptt-server*`、`userdel rustptt rustptt-ota`，再先建一個佔用原 uid 的使用者，讓新的 `rustptt` 拿到不同 uid。
  3. 以 `--data-disk $loop`（**不帶** `--server-password`、不帶 `--format-new-disk`）重新部署。
  - check "rebuild keeps identity"：憑證指紋、SuperUser 雜湊、頻道清單、locations 檔案數都相同；服務 active；`udp_ping` 通。
  - check "rebuild with different uids"：`stat -c %U /var/lib/rustptt-server/rustptt-server.json` 為 `rustptt`，且新 uid ≠ 舊 uid。
  - check "layout 1 disk migrated"：用 layout 1 的碟（只有標記檔和定位檔）部署後，定位檔在 `/srv/rustptt/locations/`，`.rustptt-layout` 內容為 `2`。
  - check "version recorded"：`/etc/rustptt-server/VERSION` 等於 bundle 的 VERSION。
- [ ] **Step 2：跑部署驗證，確認上述檢查 FAIL。**
- [ ] **Step 3：實作。**
- [ ] **Step 4：跑部署驗證：RC=0、無 FAIL（含既有全部檢查）。**
- [ ] **Step 5：文件。** VPS README「Location data disk」改為「Data disk（persistent）」：放了什麼、layout 1 自動遷移、沒有資料碟時服務不啟動（state 在碟上）、重建流程。根 README 對應段落同步。
- [ ] **Step 6：Commit** `feat(rs-server): keep state, settings, OTA and locations on the data disk so a new instance takes over the same identity`

---

### Task 2：SSH 身分上資料碟、密碼走 stdin、開機早期還原主機金鑰

**Files：**
- Create：`rust/rustptt-server/deploy/vps/rustptt-bootcmd.sh`
- Modify：`rust/rustptt-server/deploy/vps/install.sh`、`rust/rustptt-server/deploy/vps/deploy.sh`、`rust/rustptt-server/deploy/vps/package.sh`（bundle 加入 `rustptt-bootcmd.sh`）、`rust/rustptt-server/deploy/vps/test/run-vps-sim.sh`、兩份 README

**Interfaces：**
- Consumes：Task 1 的 `/srv/rustptt` 佈局。
- Produces：
  - `install.sh --server-password-stdin`：從 stdin 讀一行當伺服器密碼（與 `--server-password` 互斥）。`deploy.sh --server-password-stdin` 把本機 stdin 轉給遠端。
  - `install.sh --authorized-keys FILE`：把 FILE 內的公鑰加入 root 登入名單（去重）。
  - install.sh 在有資料碟時：
    - 主機金鑰：資料碟 `ssh/host/` 有金鑰且與 `/etc/ssh/ssh_host_*` 不同 → 安裝碟上的（0600/0644）並 `systemctl reload ssh`；碟上沒有 → 把系統的複製上去。
    - root `authorized_keys`：系統與 `ssh/root_authorized_keys` 取聯集，寫回兩邊。
    - OTA：`ssh/ota_authorized_keys` 存在而系統沒有 OTA 帳號 → 依它建立 OTA 帳號（等同帶 `--ota-key`）；`--ota-key` 新增的鑰也寫回碟上。
  - `rustptt-bootcmd.sh`（POSIX sh，root 執行，**不含任何秘密**）：找 `/dev/disk/by-label/rustptt-loc`（最多等 30 秒），唯讀掛到暫存目錄；若有 `ssh/host/ssh_host_*` 就複製到 `/etc/ssh/`（權限同 sshd 預設）；若有 `etc/VERSION` 就複製到 `/run/rustptt-disk-version`（0644，不含秘密）；卸載；任何失敗都只寫 `logger` 並 exit 0。守護程式把它包進 cloud-config 的 `bootcmd`，並設 `ssh_deletekeys: false`。

- [ ] **Step 1：寫失敗的 sim 檢查**（接在 Task 1 的 rebuild 情境內）：
  - check "host key survives rebuild"：重建前後 `ssh-keyscan -t ed25519` 指紋相同。
  - check "bootcmd restores host keys"：模擬新系統碟後（主機金鑰已重新產生），執行 bundle 內的 `rustptt-bootcmd.sh`，`/etc/ssh/ssh_host_ed25519_key.pub` 與重建前相同，`/run/rustptt-disk-version` 等於重建前的 `/etc/rustptt-server/VERSION`，且資料碟執行後已卸載。
  - check "ota key survives rebuild"：重建後用 sim 的 CI 金鑰以 `rustptt-ota` 帳號推一次 OTA 成功。
  - check "admin key survives rebuild"：用 `--authorized-keys` 加入的第二把金鑰，重建後仍能登入 root。
  - check "password not in argv or log"：以 `--server-password-stdin` 部署時，安裝期間 `ps -eo args` 不含該密碼，`/var/log/rustptt-install.log` 不含該密碼。
- [ ] **Step 2：跑部署驗證，確認 FAIL。**
- [ ] **Step 3：實作。**
- [ ] **Step 4：跑部署驗證：RC=0、無 FAIL。**
- [ ] **Step 5：文件**（兩份 README：新選項、主機金鑰為何不變、bootcmd 用途）。
- [ ] **Step 6：Commit** `feat(rs-server): keep the ssh identity on the data disk and read the server password from stdin`

---

### Task 3：守護程式核心（設定、雲端呼叫、狀態、通知）

**Files：**
- Create：`rust/rustptt-server/deploy/guard/rustptt_guard/{__init__,config,cloud,store,notify}.py`
- Create：`rust/rustptt-server/deploy/guard/tests/{test_config,test_cloud,test_store,test_notify}.py`、`rust/rustptt-server/deploy/guard/tests/fake_aliyun.py`
- Create：`rust/rustptt-server/deploy/guard/site.conf.example`

**Interfaces：**
- Produces：
  - `config.SiteConfig`（dataclass）：`name, region, zone, vpc_cidr="172.31.0.0/16", vswitch_cidr="172.31.1.0/24", spot_types: list[str], payg_types: list[str], image_id: str | None, image_name_pattern="debian_13_*x64*", disk_size_gb=20, disk_category="cloud_essd", eip_bandwidth_mbps=5, port=64738, ssh_user="root", server_version: str, admin_keys_file: str | None, arch="x86_64"`（`admin_keys_file` 為相對於 site 設定檔目錄的公鑰檔，內容是電腦等管理端的公鑰）。
  - `config.load_site(path: Path) -> SiteConfig`：INI，section `[site]`，清單以空白分隔；缺必要欄位 → `ConfigError`。預設 `spot_types = ecs.t5-lc2m1.nano ecs.t6-c4m1.large ecs.t5-lc1m1.small`、`payg_types = ecs.t5-lc2m1.nano ecs.t5-lc1m1.small`。
  - `config.Secrets`（dataclass，`__repr__` 全部遮蔽）、`config.load_secrets(env: Mapping[str, str]) -> Secrets`（缺 AccessKey → `ConfigError`；Telegram、密碼可缺）。
  - `cloud.CloudError(code: str, message: str)` 與子類 `AuthError`、`Throttled`、`Transient`、`NoStock`、`NotFound`。
  - `cloud.classify(returncode: int, stdout: str, stderr: str) -> CloudError | None`：
    - `InvalidAccessKeyId*`、`SignatureDoesNotMatch`、`Forbidden*`、`NoPermission*` → `AuthError`
    - `Throttling*`、`ServiceUnavailable` → `Throttled`
    - 連線錯誤、逾時、非 JSON 輸出 → `Transient`
    - code 含 `NoStock`，或為 `Zone.NotOnSale`、`InvalidInstanceType.ValueNotSupported`、`InvalidResourceType.NotSupported` → `NoStock`
    - `*.NotFound`、`InvalidInstanceId.NotFound` → `NotFound`
  - `cloud.Aliyun(region: str, env: Mapping[str, str], runner=subprocess.run, binary="aliyun")`；`.call(product: str, action: str, **params) -> dict`（`--RegionId` 自動帶入，逾時 60 秒，錯誤訊息中不得含 AccessKey）。
  - `store.SiteState`（dataclass）：`name, vpc_id, vswitch_id, sg_id, disk_id, eip_id, eip_ip, keypair_name, known_hosts: list[str], instance_id, instance_created_at: float | None, instance_type, billing, last_bundle_version, last_bundle_sha256, paused: bool`；`store.load(data_dir, name) -> SiteState`、`store.save(data_dir, state)`（暫存檔 + fsync + rename，0600）。
  - `notify.Notifier(token: str | None, chat_id: str | None, state_dir: Path, clock=time.time, post=<urllib POST>, api_base: str = os.environ.get("RUSTPTT_GUARD_TG_API", "https://api.telegram.org"))`；`.send(key: str, text: str, dedupe_s: int = 1800) -> bool`：同 key 在 `dedupe_s` 內只送一次；未設定或送失敗回傳 False 並寫日誌（日誌不含 token）。
  - `tests/fake_aliyun.py`：可當 `aliyun` 執行檔使用的假 CLI，資源狀態存在 `FAKE_ALIYUN_STATE` 指向的 JSON；支援本計畫用到的所有 action；`FAKE_ALIYUN_FAULTS` 可注入：某 action 回傳指定錯誤 code、某規格無庫存、某 action 延遲。

- [ ] **Step 1：寫失敗的測試**：
  - `test_load_site_defaults_and_lists`、`test_missing_field_raises`
  - `test_secrets_repr_redacts`：`repr(load_secrets(env))` 不含任何秘密值
  - `test_classify_table`：上面每個分類各一例，另加「成功 JSON → None」
  - `test_call_never_leaks_key`：runner 回傳失敗時，例外字串不含 AccessKey 值
  - `test_store_roundtrip_and_mode`：存讀一致，檔案權限 0600
  - `test_notify_dedupes_30min`：同 key 1799 秒內第二次不送、1801 秒後送
  - `test_notify_failure_is_quiet`：post 丟例外 → 回傳 False，不往外丟
  - `test_fake_aliyun_fault_injection`：注入 `OperationDenied.NoStock` 後 CreateInstance 回該錯誤
- [ ] **Step 2：跑單元測試，確認 FAIL。**
- [ ] **Step 3：實作。**
- [ ] **Step 4：跑單元測試，全過。**
- [ ] **Step 5：Commit** `feat(guard): config, Aliyun CLI wrapper with error classes, state store and Telegram notifier`

---

### Task 4：建資源、建機、部署（`up`）

**Files：**
- Create：`rust/rustptt-server/deploy/guard/rustptt_guard/{provision,bundle,remote,userdata}.py`
- Create：`rust/rustptt-server/deploy/guard/tests/{test_provision,test_bundle,test_remote,test_userdata}.py`

**Interfaces：**
- Consumes：Task 3 全部；Task 2 的 `install.sh --server-password-stdin`、`--authorized-keys`、`--data-disk`、`--format-new-disk`、bundle 內 `rustptt-bootcmd.sh`。
- Produces：
  - `provision.ensure_network(cloud, cfg, st) -> None`：VPC、交換機（`cfg.zone`）、安全組與規則；已存在（依標籤）就沿用。
  - `provision.ensure_disk(cloud, cfg, st) -> bool`：回傳「本次新建」；建立時套自動快照策略。
  - `provision.ensure_eip(cloud, cfg, st) -> None`、`provision.ensure_keypair(cloud, cfg, st, public_key: str) -> None`（金鑰對名稱 `rustptt-guard-<site>`）。
  - `provision.find_instances(cloud, cfg) -> list[dict]`（依標籤；每筆含 `InstanceId`、`Status`、`InstanceType`、`SpotStrategy`、`CreationTime`）。
  - `provision.resolve_image(cloud, cfg) -> str`：`cfg.image_id` 有值就用；否則 DescribeImages（`ImageOwnerAlias=system`）依 `cfg.image_name_pattern` 取最新一個。
  - `provision.create_instance(cloud, cfg, st, user_data: str) -> tuple[str, str, str]`：回傳 `(instance_id, instance_type, billing)`，`billing` 為 `spot` 或 `payg`；以 CreateInstance 建立（停止狀態），依 Global Constraints 的順序備援；全部失敗丟最後一個 `CloudError`。
  - `provision.attach_and_start(cloud, st, instance_id: str) -> None`：資料碟或 EIP 綁在別的實例上 → 先解綁（並等待解綁完成）；AttachDisk、設 `DeleteWithInstance=false`、AssociateEipAddress、StartInstance，等到 `Running`（上限 5 分鐘）。
  - `bundle.fetch(version: str, arch: str, cache_dir: Path, http_get=<urllib>) -> Path`（環境變數 `RUSTPTT_GUARD_BUNDLE_OVERRIDE` 指向本機 bundle 時直接用它，僅供 Task 7 測試）：從 `https://api.github.com/repos/sam0324sam/RustPTT-Server/releases/tags/server-v{version}` 取資產 `rustptt-server-{version}-linux-{arch}.tar.gz`，以資產的 `digest`（`sha256:…`）驗證後放入快取；快取已有且雜湊相符就不重下。
  - `userdata.render(bootcmd_script: str) -> str`：cloud-config（`#cloud-config` 開頭），`ssh_deletekeys: false`，`bootcmd` 內嵌腳本；回傳前斷言不含任何 `Secrets` 欄位值。
  - `remote.ensure_deploy_key(data_dir: Path) -> tuple[Path, str]`：`data/ssh/id_ed25519` 不存在就產生（0600），回傳私鑰路徑與公鑰字串；此公鑰匯入為實例金鑰對。
  - `remote.disk_version(cfg, st, ssh_key: Path, run=subprocess.run) -> str | None`：讀遠端 `/run/rustptt-disk-version`。
  - `remote.deploy(cfg, st, bundle: Path, *, password: str | None, format_new_disk: bool, fresh: bool, ssh_key: Path, run=subprocess.run) -> None`：scp bundle → 遠端解壓、`sha256sum -c` → `install.sh --data-disk <disk_id> --authorized-keys <admin keys> [--format-new-disk] [--server-password-stdin]`；密碼只經 stdin。主機金鑰策略依 Global Constraints（`fresh=True` 時允許一次不符並更新 `st.known_hosts`，部署完成後重新嚴格驗證一次）。
  - `remote.udp_ping(host: str, port: int, timeout: float = 2.0) -> bool`：與 install.sh 相同的 Mumble UDP ping（送 12 bytes：4 個 0 + 8 bytes 識別值；收到 24 bytes 且識別值相符為真）。
  - `cli up SITE`：依序 ensure_network → ensure_disk → ensure_eip → ensure_keypair → 尚無實例則 create_instance → attach_and_start → bundle.fetch(cfg.server_version) → remote.deploy（`format_new_disk=本次新建的碟`、`password=Secrets.server_password`）→ udp_ping 通過 → 寫 state（含 `last_bundle_*`）→ Telegram「建置完成」。重複執行不重複建立資源。

- [ ] **Step 1：寫失敗的測試**（provision 用 `fake_aliyun.py`，remote 用假的 `run` 記錄指令）：
  - `test_up_creates_everything_once`：跑兩次 `up`，fake 狀態裡每種資源各 1 個，第二次不新建
  - `test_spot_fallback_then_payg`：前兩個 spot 規格注入 NoStock、第三個也 NoStock → 開 `payg_types[0]`，回傳 `billing == "payg"`
  - `test_disk_never_deleted_with_instance`：attach 後 fake 狀態裡 `DeleteWithInstance` 為 false
  - `test_stale_bindings_are_released_first`：資料碟與 EIP 還綁在一台 `Stopped` 的舊實例上 → 先解綁再綁新實例
  - `test_format_only_new_disk`：沿用既有碟時，遠端指令不含 `--format-new-disk`
  - `test_password_only_on_stdin`：remote 執行的 argv 不含密碼，stdin 含密碼
  - `test_bundle_digest_mismatch_rejected`：digest 不符 → 例外、快取不留檔
  - `test_userdata_has_no_secrets_and_keeps_hostkeys`：內容含 `ssh_deletekeys: false`、bootcmd，且不含任何秘密值
  - `test_deploy_key_created_once`：第二次呼叫 `ensure_deploy_key` 回傳同一把鑰，私鑰權限 0600
  - `test_fresh_host_key_window`：`fresh=False` 且主機金鑰不符 → 拒絕；`fresh=True` → 接受並更新 `known_hosts`
- [ ] **Step 2：跑單元測試，確認 FAIL。**
- [ ] **Step 3：實作。**
- [ ] **Step 4：跑單元測試，全過。**
- [ ] **Step 5：Commit** `feat(guard): provision network, disk, EIP and instance with spot fallback, deploy over ssh`

---

### Task 5：監控、重建、`pause`/`resume`/`status`/`redeploy`

**Files：**
- Create：`rust/rustptt-server/deploy/guard/rustptt_guard/{watch,cli}.py`、`rust/rustptt-server/deploy/guard/rustptt-guard`（入口腳本：`python3 -m rustptt_guard.cli "$@"`）
- Create：`rust/rustptt-server/deploy/guard/tests/{test_watch,test_cli}.py`

**Interfaces：**
- Consumes：Task 3、4 全部。
- Produces：
  - `watch.Observation`（dataclass）：`error: CloudError | None, instances: list[dict], ping_ok: bool | None`。
  - `watch.Memory`（dataclass）：`missing_streak: int, start_failures: int, ping_fail_since: float | None, rebuild_failures: int, next_rebuild_at: float`。
  - `watch.Action`（Enum）：`NONE, WAIT, WARN_PING, START, DELETE_AND_REBUILD, REBUILD, REPORT_API_ERROR`。
  - `watch.decide(obs: Observation, mem: Memory, st: SiteState, now: float) -> Action`：純函式，完整實作 Global Constraints 的監控規則（paused 優先回 NONE）。
  - `watch.rebuild(cloud, cfg, st, secrets, notifier, *, clock) -> None`：create_instance → attach_and_start → `remote.disk_version` → deploy（`fresh=True`，`password=None`）→ udp_ping。版本：資料碟版本可解析且有對應 release 就用它；否則用 `st.last_bundle_version` 的快取 bundle，並發 Telegram 警告版本不一致。每步之間重新 `store.load` 檢查 `paused`，若已 paused 則停止。成功／失敗／改開按量付費依 Global Constraints 發 Telegram。
  - 接續規則：開始重建前若依標籤找到守護程式先前建立、但未完成的實例（`Stopped` 且未掛本 site 的資料碟，或 `Running` 但 UDP ping 不通且建立時間在 15 分鐘內），沿用該實例繼續 attach/deploy，不另建。
  - `watch.run(sites, data_dir, *, interval=60, clock, sleep) -> None`：逐 site 觀察 → decide → 執行；單一 site 例外不影響其他 site；全域檔案鎖 `data/guard.lock` 防止兩個 watch 同時跑；每輪結束寫 `data/heartbeat`（時間戳）。
  - CLI：`rustptt-guard up SITE`、`rustptt-guard watch`、`rustptt-guard redeploy SITE [--version V]`（fetch → deploy，`fresh=False`，成功才更新 `last_bundle_*`）、`rustptt-guard status`（每 site 一行：狀態、IP、規格、`spot|payg`、版本、paused）、`rustptt-guard pause SITE`、`rustptt-guard resume SITE`、`rustptt-guard tg-test`。site 設定在 `/config/sites/<site>.conf`，資料在 `/data`。

- [ ] **Step 1：寫失敗的測試**：
  - `test_decide_table`：逐列驗證——0 台 1 次 → NONE；0 台 2 次 → REBUILD；Stopped → START；第 3 次 start 失敗 → DELETE_AND_REBUILD；ping 失敗 299 秒 → NONE、301 秒 → WARN_PING；paused → NONE
  - `test_api_errors_never_rebuild`：`AuthError`／`Throttled`／`Transient` 各連續 10 次 → 從不回傳 REBUILD；AuthError 回 REPORT_API_ERROR
  - `test_transitional_states_wait`：`Pending`、`Starting`、`Stopping` → WAIT
  - `test_rebuild_backoff`：失敗後下次嘗試時間依序 +60、+120、+300、+600、+600 秒
  - `test_resume_half_built_instance`：fake 裡有一台本 site 標籤、Stopped、未掛碟的實例 → rebuild 沿用它，fake 實例總數仍為 1
  - `test_pause_stops_rebuild_between_steps`：在 create_instance 之後把 state 設為 paused → 不執行 attach／deploy
  - `test_rebuild_notifications`：成功送一則含 IP 與計費方式的訊息；payg 備援額外送一則；連續失敗 30 分鐘內只送一則
  - `test_status_shows_billing`：status 輸出含 `payg`／`spot`
  - `test_rebuild_prefers_disk_version`：disk_version 為 0.2.1 且 release 存在、`last_bundle_version` 為 0.2.0 → 部署 0.2.1；disk_version 無法解析 → 部署 0.2.0 並送版本警告
- [ ] **Step 2：跑單元測試，確認 FAIL。**
- [ ] **Step 3：實作。**
- [ ] **Step 4：跑單元測試，全過。**
- [ ] **Step 5：Commit** `feat(guard): watch loop that rebuilds a missing instance, pause/resume/status/redeploy`

---

### Task 6：映像、CI、NAS 部署文件

**Files：**
- Create：`rust/rustptt-server/deploy/guard/Dockerfile`、`rust/rustptt-server/deploy/guard/compose.yml.example`、`rust/rustptt-server/deploy/guard/ram-policy.json`、`rust/rustptt-server/deploy/guard/README.md`
- Create：`.github/workflows/guard.yml`
- Modify：`README.md`（加一段指向 guard README）

**Interfaces：**
- Consumes：Task 5 的 CLI；Task 2 的 `rustptt-bootcmd.sh`（建置時複製進映像 `/opt/rustptt-guard/rustptt-bootcmd.sh`）。
- Produces：
  - 映像 `ghcr.io/sam0324sam/rustptt-guard:latest` 與 `:<git sha 前 7 碼>`：`debian:trixie-slim` + `python3` + `openssh-client` + `ca-certificates` + 固定版本的 `aliyun` CLI（下載後以寫死在 Dockerfile 的 sha256 驗證）；非 root 使用者執行；`ENTRYPOINT ["rustptt-guard"]`、預設 `CMD ["watch"]`；`HEALTHCHECK` 檢查 `data/heartbeat` 在 3 分鐘內更新過（`watch` 每輪寫入）。
  - `compose.yml.example`：服務 `rustptt-guard`，`env_file: .env`，掛載 `./sites:/config/sites:ro`、`./data:/data`，`restart: unless-stopped`，日誌輪替（json-file，`max-size: 10m`、`max-file: 3`）。
  - `ram-policy.json`：只含實際呼叫到的 ECS、VPC（含 EIP）動作，資源範圍限本帳號。
  - guard README（中文）：NAS 上的目錄與 `.env` 欄位、AccessKey（使用者決定用主帳號 AccessKey；`ram-policy.json` 留作日後改用子帳號時的選項）、Telegram（含用 `tg-test` 驗證）、各指令、旅程結束前先 `pause` 再到主控台釋放資源、搶佔式改按量付費後如何手動換回。
  - `guard.yml`：PR 與 push 時（路徑 `rust/rustptt-server/deploy/guard/**`、`rust/rustptt-server/deploy/vps/rustptt-bootcmd.sh`）跑單元測試；master push 才建置並推 GHCR。所有 action 以 commit SHA 釘選。

- [ ] **Step 1：加入 CI 的單元測試 job，先確認在本機以 `act` 以外的方式（`docker run debian:trixie-slim` + 掛載原始碼跑 unittest）能通過。**
- [ ] **Step 2：寫 Dockerfile，於電腦上 `docker build` 一次並執行 `docker run --rm <image> --help`、`docker run --rm <image> status`（空設定目錄）確認可啟動；建完刪除本機映像。**
- [ ] **Step 3：寫 compose 範例、RAM 策略、README。**
- [ ] **Step 4：Commit** `feat(guard): container image, CI publish to GHCR and NAS setup guide`

---

### Task 7：端到端模擬（假阿里雲 + 真的 Debian 13 systemd 容器）

**Files：**
- Create：`rust/rustptt-server/deploy/guard/test/run-guard-sim.sh`、`rust/rustptt-server/deploy/guard/test/fake_aliyun_docker.py`
- Modify：`.github/workflows/guard.yml`（加入此 e2e job，於 PR／push 執行）

**Interfaces：**
- Consumes：Task 1–6 全部；`rust/rustptt-server/deploy/vps/test/vps-sim.Dockerfile`（`rustptt-vps-sim:local`）；`package.sh` 產生的 bundle。
- Produces：
  - `fake_aliyun_docker.py`：`fake_aliyun.py` 的延伸。CreateInstance／StartInstance／DeleteInstance 對應到 `rustptt-vps-sim:local` 容器的建立、啟動、刪除；實例固定使用自訂 Docker 網路上的同一 IP（模擬 EIP）；資料碟是一個存在 Docker volume 裡的映像檔，StartInstance 時在新容器內 `losetup` 並建立 `/dev/disk/by-id/virtio-<id>` 與 `/dev/disk/by-label/rustptt-loc` 連結，再以 root 執行 user-data 的 bootcmd 腳本、`systemctl restart ssh`，模擬 cloud-init。
  - bundle 來源：測試以環境變數讓 `bundle.fetch` 改讀本機 `package.sh` 產生的檔案（僅測試使用的覆寫，正式路徑不變）。
  - `run-guard-sim.sh`：建置 guard 映像，用假 `aliyun`（bind mount 覆蓋）和 Docker socket 執行；腳本結束時清掉所有它建立的容器、網路、volume、loop 裝置。

- [ ] **Step 1：寫情境與檢查**（先跑一次確認在功能未接好前 FAIL，再接好）：
  1. `up sim` → check "up brings service":UDP ping 通、`status` 顯示 running。
  2. 記下憑證指紋與 SSH 主機金鑰指紋；`docker rm -f` 實例容器（模擬手動刪除）。
  3. 啟動 `watch`（interval 調成 5 秒）→ check "rebuild after delete"：120 秒內 UDP ping 恢復，憑證指紋與主機金鑰指紋都相同，guard 以嚴格主機金鑰驗證連線成功（日誌無 fresh-window 警告）。
  4. 注入全部 spot 規格 NoStock，再刪一次 → check "payg fallback"：重建成功且 `status` 顯示 `payg`，Telegram 假端點收到備援訊息（Telegram API base URL 可由環境變數指向測試用 HTTP 伺服器）。
  5. `pause sim` 後刪除 → check "paused does not rebuild"：60 秒內沒有新容器。
  6. 注入 DescribeInstances 回傳 `InvalidAccessKeyId.NotFound` → check "auth error never rebuilds"：沒有新容器，假端點收到認證錯誤訊息。
- [ ] **Step 2：執行 `run-guard-sim.sh`：RC=0、無 FAIL。**
- [ ] **Step 3：Commit** `test(guard): end-to-end rebuild simulation against systemd containers`

---

### Task 8（控制者執行，需要使用者）：日本實機驗收

不派實作代理。前置：本計畫已合併、映像已推上 GHCR、使用者已把 AccessKey 填入 NAS `.env`、伺服器已打 release tag（guard 需要 release bundle）。

- [ ] NAS 建立 `/vol2/1000/docker/rustptt-guard/{compose.yml,sites/japan.conf,data/}`（`region=ap-northeast-1`），`docker compose pull`。
- [ ] `docker compose run --rm rustptt-guard up japan` → 服務可用，Telegram 收到建置完成。
- [ ] 兩台對講機改連 EIP：通話、定位、OTA（CI 推送，`OTA_TARGETS` 與 `OTA_KNOWN_HOSTS` 更新為 EIP 與主機金鑰）、要日誌都正常。
- [ ] `docker compose up -d` 啟動 watch；使用者在主控台手動刪除實例 → 10 分鐘內恢復；對講機自動連回、不跳憑證提示；電腦 ssh 無主機金鑰警告；CI OTA 推送成功；Telegram 收到「不見」與「重建成功」。
- [ ] `pause japan` 後刪除實例 → 不重建；最後 `resume` 或由使用者決定釋放資源。
- [ ] 結果寫入 `abroad-deployment` 記憶；張家口上線前另做一次同樣驗收（實名通過後）。
