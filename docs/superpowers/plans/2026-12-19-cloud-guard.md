# rustptt-guard 實作計畫（簡化版）

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal：** NAS 上的 Docker 守護程式：一個指令在阿里雲建好 RustPTT VPS；實例不見時自動在同可用區重建，IP、憑證、密碼、SSH 主機金鑰不變。

**Architecture：** Python 標準庫寫的單一程式，呼叫 `aliyun` CLI 與 `ssh`/`scp`。身分（狀態種子、主機金鑰、部署金鑰）存在 NAS 的 `data/`，每次建機時推上去；伺服器端沿用現有 `install.sh`，不改。監控是每 60 秒一次的對齊迴圈。

**Tech Stack：** Python 3（Debian 13 內建，只用標準庫）、`unittest`；`aliyun` CLI；OpenSSH；cloud-init；Docker、GitHub Actions、GHCR。

**Spec：** `docs/superpowers/specs/2026-12-19-cloud-guard-design.md`（簡化版，已核准）。

## Global Constraints

- **一切從簡**：只做 spec 列出的東西；不要加備份、e2e 模擬環境、網頁、額外指令。
- **NAS 不 build**；映像只由 GitHub Actions 推到 `ghcr.io/sam0324sam/rustptt-guard`。不改 `rust/rustptt-server` 底下任何檔案。
- **秘密只來自環境變數**：`ALIBABA_CLOUD_ACCESS_KEY_ID`、`ALIBABA_CLOUD_ACCESS_KEY_SECRET`、`RUSTPTT_SERVER_PASSWORD`、`TELEGRAM_BOT_TOKEN`、`TELEGRAM_CHAT_ID`。它們與 `data/` 裡的私鑰、`state-seed.json` 內容，不得出現在日誌、例外訊息、Telegram 訊息、映像或 Git；`repr()` 遮蔽。
- **標籤**：守護程式建立的每個資源帶 `rustptt-site=<site>`；找資源一律依標籤。
- **搶佔式**：`SpotStrategy=SpotAsPriceGo`、`SpotInterruptionBehavior=Terminate`；依 `spot_types` 順序，全無庫存再依 `payg_types` 開 `SpotStrategy=NoSpot`。
- **資料碟**：20 GB，CreateDisk 獨立建立，掛上後 `DeleteWithInstance=false`。只有 `up` 在本次新建的碟上傳 `--format-new-disk`。
- **監控**：每 60 秒；API 錯誤不動作；0 台連續 2 次才建；Pending/Starting/Stopping 等待；Stopped → 開機；Running 且 `instance_id != deployed_instance_id` → 部署；paused → 跳過。
- **Telegram**：不見、重建成功（IP、規格、spot/payg、耗時）、重建失敗、改開按量付費、認證錯誤；同一 key 30 分鐘去重；發送失敗只寫日誌。
- **安全組**：RustPTT 埠（預設 64738）TCP+UDP、22/TCP，來源 `0.0.0.0/0`。
- **SSH**：主機金鑰由守護程式產生並經 user-data `ssh_keys` 放入；連線一律 `StrictHostKeyChecking=yes` 加守護程式自己的 known_hosts。
- **路徑**：設定 `/config/sites/<site>.conf`（同目錄可放 `<site>.authorized_keys`、`<site>.ota_keys`）；資料 `/data/<site>/`（`state.json`、`state-seed.json`、`host_ed25519_key`、`deploy_ed25519_key`、`known_hosts`、bundle 快取）；`/data/paused/<site>` 存在即 paused。
- **Commit**：`feat(guard)`/`fix(guard)`/`test(guard)`/`ci(guard)`；訊息結尾 `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`；不 commit `.superpowers/`。
- **測試指令**：`docker run --rm -v "<repo>/rust/rustptt-server/deploy/guard:/g" -w /g debian:trixie-slim sh -c "apt-get -qq update >/dev/null && apt-get -qq install -y python3 openssh-client >/dev/null && python3 -m unittest discover -s tests -v"` 全過。

## Review Focus

1. **API 抖動**：DescribeInstances 逾時、限流、認證失敗時絕不建新機。→ Task 3 `test_api_errors_never_create`
2. **守護程式中途重啟**：實例已建但未掛碟／未綁 EIP／未部署時重啟，下一輪接著做完，不多建一台。→ Task 3 `test_resume_after_restart`
3. **舊實例還佔著資料碟或 EIP**：先解綁再綁到新實例。→ Task 2 `test_stale_bindings_released`
4. **pause 時正在建**：每個步驟之間檢查 paused，停在步驟邊界。→ Task 3 `test_pause_between_steps`
5. **秘密外洩**：AccessKey、密碼、私鑰、種子不出現在任何輸出。→ Task 1 `test_call_never_leaks_key`、Task 2 `test_password_not_logged`

---

### Task 1：設定、雲端呼叫、狀態、通知

**Files：** Create `rust/rustptt-server/deploy/guard/rustptt_guard/{__init__,config,cloud,store,notify}.py`、`rust/rustptt-server/deploy/guard/tests/{fake_aliyun,test_config,test_cloud,test_store,test_notify}.py`、`rust/rustptt-server/deploy/guard/sites/example.conf`

**Interfaces（Produces）：**
- `config.SiteConfig`（dataclass）：`name, region, zone, spot_types: list[str], payg_types: list[str], image_id: str | None, image_name_pattern="debian_13_*x64*", disk_size_gb=20, disk_category="cloud_essd", eip_bandwidth_mbps=5, port=64738, ssh_user="root", server_version: str, arch="x86_64", authorized_keys: list[str], ota_keys: list[str]`。預設 `spot_types="ecs.t5-lc2m1.nano ecs.t6-c4m1.large ecs.t5-lc1m1.small"`、`payg_types="ecs.t5-lc2m1.nano ecs.t5-lc1m1.small"`。
- `config.load_site(config_dir: Path, name: str) -> SiteConfig`（INI `[site]`；清單以空白分隔；`authorized_keys`／`ota_keys` 讀同目錄的 `<name>.authorized_keys`／`<name>.ota_keys`，不存在則空）；缺欄位丟 `ConfigError`。
- `config.Secrets`（dataclass，`__repr__` 全遮蔽）、`config.load_secrets(env) -> Secrets`（缺 AccessKey 丟 `ConfigError`）。
- `cloud.CloudError(code, message)`，子類 `AuthError`、`Throttled`、`Transient`、`NoStock`、`NotFound`；`cloud.classify(returncode, stdout, stderr) -> CloudError | None`：
  - `InvalidAccessKeyId*`、`SignatureDoesNotMatch`、`Forbidden*`、`NoPermission*` → AuthError
  - `Throttling*`、`ServiceUnavailable` → Throttled
  - 連線錯誤、逾時、非 JSON → Transient
  - code 含 `NoStock`，或為 `Zone.NotOnSale`、`InvalidInstanceType.ValueNotSupported`、`InvalidResourceType.NotSupported` → NoStock
  - 結尾 `.NotFound` → NotFound
- `cloud.Aliyun(region, env, runner=subprocess.run, binary="aliyun").call(product, action, **params) -> dict`（自動帶 `--RegionId`，逾時 60 秒）。
- `store.SiteState`（dataclass）：`vpc_id, vswitch_id, sg_id, disk_id, eip_id, eip_ip, instance_id, instance_type, billing, deployed_instance_id, missing_streak: int`；`store.load(data_dir, name)`、`store.save(data_dir, name, st)`（暫存檔＋rename，0600）；`store.is_paused(data_dir, name) -> bool`、`store.set_paused(data_dir, name, paused: bool)`。
- `notify.Notifier(token, chat_id, state_dir, clock=time.time, post=<urllib>, api_base="https://api.telegram.org").send(key, text, dedupe_s=1800) -> bool`。
- `tests/fake_aliyun.py`：可當 `aliyun` 執行的假 CLI；資源存在 `FAKE_ALIYUN_STATE` 指向的 JSON；`FAKE_ALIYUN_FAULTS`（JSON）可讓指定 action 回指定錯誤 code，或讓指定規格無庫存。

- [ ] **Step 1：寫失敗的測試**：`test_load_site_defaults`、`test_missing_field_raises`、`test_secrets_repr_redacts`、`test_classify_table`（每類一例，成功 JSON 回 None）、`test_call_never_leaks_key`、`test_store_roundtrip_mode_0600`、`test_pause_flag`、`test_notify_dedupes_30min`（1799 秒不送、1801 秒送）、`test_notify_failure_is_quiet`、`test_fake_fault_injection`。
- [ ] **Step 2：跑測試指令，確認 FAIL。**
- [ ] **Step 3：實作。**
- [ ] **Step 4：跑測試指令，全過。**
- [ ] **Step 5：Commit** `feat(guard): config, Aliyun CLI wrapper with error classes, state and Telegram notifier`

---

### Task 2：建資源、建機、部署（`up`）

**Files：** Create `rust/rustptt-server/deploy/guard/rustptt_guard/{provision,deploy}.py`、`rust/rustptt-server/deploy/guard/tests/{test_provision,test_deploy}.py`

**Interfaces：**
- Consumes：Task 1 全部。
- Produces：
  - `provision.ensure_base(cloud, cfg, st) -> bool`：VPC、交換機（`cfg.zone`）、安全組與規則、資料碟、EIP，依標籤沿用既有；回傳「資料碟是本次新建」。
  - `provision.ensure_keys(data_dir, name) -> Keys`：產生（若不存在）`host_ed25519_key`、`deploy_ed25519_key`（0600），回傳兩組公鑰字串與私鑰路徑，並寫好 `known_hosts`（`<eip_ip> <host 公鑰>`，EIP 確定後）。
  - `provision.user_data(keys, cfg) -> str`：`#cloud-config`，含 `ssh_keys`（主機 ed25519 私鑰／公鑰）、`ssh_deletekeys: true`、`ssh_genkeytypes: []`、`ssh_authorized_keys`（部署公鑰＋`cfg.authorized_keys`）。
  - `provision.create_instance(cloud, cfg, st, user_data) -> None`：CreateInstance（停止狀態，帶標籤、金鑰對 `rustptt-guard-<site>`（以部署公鑰 ImportKeyPair）、映像（`image_id` 或依 pattern 取最新系統映像））；依 Global Constraints 備援；寫入 `st.instance_id/instance_type/billing`。
  - `provision.attach_and_start(cloud, st) -> None`：資料碟／EIP 綁在其他實例 → 先解綁；AttachDisk（`DeleteWithInstance=false`）、AssociateEipAddress、StartInstance，等到 Running（上限 5 分鐘）。
  - `deploy.fetch_bundle(version, arch, cache_dir, http_get=<urllib>) -> Path`：GitHub release `server-v{version}` 的資產 `rustptt-server-{version}-linux-{arch}.tar.gz`，以資產 `digest`（`sha256:`）驗證。
  - `deploy.install(cfg, st, data_dir, bundle, password, *, format_new_disk: bool, import_seed: bool, run=subprocess.run) -> None`：等 SSH 可連（上限 5 分鐘，嚴格主機金鑰）→ scp bundle（與 seed、OTA 公鑰）→ 遠端 `install.sh --data-disk <disk_id> [--format-new-disk] [--state <seed>] [--ota-key <file>] --server-password <pw>` → 刪除遠端暫存的 seed。
  - `deploy.udp_ping(host, port, timeout=2.0) -> bool`：Mumble UDP ping（送 4 個 0 + 8 bytes 識別值，收到 24 bytes 且識別值相符）。
  - CLI `up SITE`：ensure_keys → ensure_base → 無實例則 create_instance → attach_and_start → fetch_bundle → install（`format_new_disk=本次新建`、`import_seed=True`）→ udp_ping → `st.deployed_instance_id = st.instance_id` → Telegram「建置完成」。`state-seed.json` 不存在時停下並說明要先放種子。

- [ ] **Step 1：寫失敗的測試**（provision 用 fake_aliyun；deploy 用假的 `run` 記錄指令）：`test_up_creates_each_resource_once`（跑兩次）、`test_spot_fallback_then_payg`、`test_disk_not_deleted_with_instance`、`test_stale_bindings_released`、`test_format_only_new_disk`、`test_user_data_has_fixed_host_key`、`test_bundle_digest_mismatch_rejected`、`test_strict_host_key_checking`（ssh／scp 參數含 `StrictHostKeyChecking=yes` 與守護程式的 known_hosts）、`test_password_not_logged`（日誌與例外不含密碼）、`test_up_requires_seed`。
- [ ] **Step 2：跑測試指令，確認 FAIL。**
- [ ] **Step 3：實作。**
- [ ] **Step 4：跑測試指令，全過。**
- [ ] **Step 5：Commit** `feat(guard): provision disk, EIP and spot instance with fallback, deploy with a fixed host key`

---

### Task 3：監控迴圈與指令

**Files：** Create `rust/rustptt-server/deploy/guard/rustptt_guard/{watch,cli}.py`、`rust/rustptt-server/deploy/guard/rustptt-guard`（`exec python3 -m rustptt_guard.cli "$@"`）、`rust/rustptt-server/deploy/guard/tests/{test_watch,test_cli}.py`

**Interfaces：**
- Consumes：Task 1、2 全部。
- Produces：
  - `watch.step(cloud, cfg, st, secrets, notifier, data_dir, *, clock) -> str`：執行一輪對齊（Global Constraints 的監控規則），回傳這輪做了什麼（`skip-paused`、`api-error`、`wait`、`missing-1`、`created`、`started`、`deployed`、`ok`、`failed`）。部署成功時 Telegram 發「重建成功」；每個雲端步驟之後重讀 paused，若已 paused 則停止並回傳 `skip-paused`。重建部署用 `format_new_disk=False`、`import_seed=True`。
  - `watch.run(config_dir, data_dir, *, interval=60, clock, sleep)`：所有 site 逐一 `step`；單一 site 的例外只記錄並發 Telegram，不影響其他 site；每輪寫 `data/heartbeat`。
  - CLI：`up SITE`、`watch`、`status`（每 site 一行：paused、實例狀態、EIP、規格、spot/payg、版本）、`pause SITE`、`resume SITE`、`redeploy SITE`（fetch → install，`import_seed=False`）。

- [ ] **Step 1：寫失敗的測試**：`test_missing_twice_creates`（第 1 次 `missing-1`，第 2 次 `created`）、`test_api_errors_never_create`（AuthError／Throttled／Transient 各 10 次都不建；AuthError 送一則通知）、`test_transitional_states_wait`、`test_stopped_is_started`、`test_new_instance_is_deployed_once`、`test_resume_after_restart`（fake 裡已有本 site 的 Stopped 實例且未掛碟 → 掛碟、開機、部署，實例總數仍 1）、`test_pause_between_steps`、`test_payg_fallback_notifies`、`test_status_line`。
- [ ] **Step 2：跑測試指令，確認 FAIL。**
- [ ] **Step 3：實作。**
- [ ] **Step 4：跑測試指令，全過。**
- [ ] **Step 5：Commit** `feat(guard): watch loop that rebuilds a missing instance, and the guard CLI`

---

### Task 4：映像、CI、NAS 說明

**Files：** Create `rust/rustptt-server/deploy/guard/{Dockerfile,compose.yml,README.md}`、`.github/workflows/guard.yml`；Modify `README.md`（一行指向 guard README）

**Interfaces：**
- Consumes：Task 3 的 CLI。
- Produces：
  - 映像：`debian:trixie-slim` + `python3` + `openssh-client` + `ca-certificates` + 固定版本的 `aliyun` CLI（Dockerfile 內寫死 sha256 驗證）；`ENTRYPOINT ["rustptt-guard"]`、`CMD ["watch"]`；`HEALTHCHECK`：`data/heartbeat` 3 分鐘內更新過。
  - `compose.yml`：`image: ghcr.io/sam0324sam/rustptt-guard:latest`、`env_file: .env`、`./sites:/config/sites:ro`、`./data:/data`、`restart: unless-stopped`、json-file 日誌 `max-size: 10m`、`max-file: 3`。
  - README（中文）：NAS 目錄與 `.env` 欄位；放身分種子（從測試機複製狀態檔的指令）；`sites/japan.conf` 範例；各指令；旅程結束先 `pause` 再到主控台釋放資源；按量付費後怎麼換回搶佔式。
  - `guard.yml`：路徑 `rust/rustptt-server/deploy/guard/**` 的 PR／push 跑單元測試；master push 再建置並推 `:latest` 與 `:<sha7>`。action 以 commit SHA 釘選。
- [ ] **Step 1：在電腦上 `docker build` 一次，`docker run --rm <image> status`（空設定目錄）可正常結束；建完刪除本機映像。**
- [ ] **Step 2：寫 compose、README、workflow。**
- [ ] **Step 3：Commit** `feat(guard): container image, CI publish to GHCR and NAS guide`

---

### Task 5（控制者執行，需要使用者）：日本實機驗收

前置：本計畫合併、CI 推出映像；伺服器版本號提升並打 `server-v<版本>` tag 產生 release；使用者已把 AccessKey 與伺服器密碼填入 NAS `.env`。

- [ ] NAS 建 `sites/japan.conf`（`region=ap-northeast-1`）、`sites/japan.ota_keys`（CI 公鑰）；從測試機複製狀態檔為 `data/japan/state-seed.json`（0600，不經過電腦、不顯示內容）。
- [ ] `docker compose run --rm rustptt-guard up japan` → 服務可用、Telegram 收到通知。
- [ ] 兩台對講機改連 EIP：不跳憑證提示；通話、定位、要日誌正常；GitHub `OTA_TARGETS`／`OTA_KNOWN_HOSTS` 加上新主機後 CI 推 OTA 成功。
- [ ] `docker compose up -d`；使用者手動刪除實例 → 10 分鐘內恢復、對講機自動連回、CI OTA 仍成功、Telegram 收到「不見」與「重建成功」。
- [ ] `pause japan` 後刪除 → 不重建。結果寫入記憶。
