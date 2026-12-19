# RustPTT-Server Hardening Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Close the crash, denial-of-service, latency, silent-failure and recovery gaps that the two architecture reviews of master `02224ca` found in the pure-Rust server and its VPS deployment.

**Architecture:** Server fixes stay inside the existing single-`World`-lock design: a bounded varint decoder, a seeded replay window, an off-lock async SuperUser check behind a new `guard` module (per-IP failed-auth ban, per-IP pre-auth cap, log rate gate), byte and age budgets on each client's outgoing queue, counters plus a 5-minute status line, and a systemd watchdog fed from `sdnotify`/`watchdog` modules. Deployment fixes all live in `deploy/vps/install.sh` and new systemd units: nftables per-source rate limits, a key-only sshd drop-in, a daily state backup timer and an automatic/manual binary rollback, each covered in `run-vps-sim.sh`.

**Tech Stack:** Rust 2021, tokio, tracing, rustls; std `UnixDatagram` for sd_notify (no new crates); bash, nftables, systemd (Debian 13).

**Spec:** Architecture reviews of master `02224ca`, kept outside the repo: `server-arch-review-code.md` (findings code C1, I1–I4, M1–M11) and `server-arch-review-ops.md` (findings ops C1, I1–I8, M1–M16). The scope rulings below are binding where they differ from the reviews' suggestions. Every finding planned here was re-checked against the code at `02224ca`.

## Scope rulings (decided before planning)

1. **code C1** — `varint::decode` must not recurse per `0xF8`; at most one negation level, iterative, a second `0xF8` is rejected. → Task 1
2. **code I1, ops I7** — SuperUser PBKDF2 off the `world` lock and off the async worker; SuperUser keeps not needing the server password (Mumble semantics; asserted today by `server_password_is_required_except_for_superuser`), so it is rate-limited instead; per-IP failed-auth ban; per-IP cap on pre-auth connections. → Tasks 3, 4
3. **ops I6, I7** — nftables per-source rate limit on new TCP connections to the RustPTT port and to ssh; never touches established sessions. → Task 10
4. **ops I6** — key-only sshd drop-in, only when keys already exist; `--no-ssh-hardening`; `sshd -t` before reload with rollback. → Task 11
5. **code M1, ops I1** — `panic = "abort"`; systemd `Type=notify` + `WatchdogSec=30`; liveness proven by the world lock and a UDP-loop heartbeat. → Task 8
6. **code I2, I3** — per-client control byte cap with disconnect; TCP voice bounded by depth and age, dropped voice never disconnects; writer ends promptly. → Tasks 5, 6
7. **code I4** — info-level resync, path-switch, drop and 5-minute status logging, bounded volume. → Task 7
8. **Replay window** — `crypt.rs:182` seeds the decrypt history with `decrypt_iv[1].wrapping_sub(1)`. → Task 2
9. **code M2, ops M5/M7, ops I3** — fsync'd atomic state write, no rewrite on start when unchanged, daily local backup timer (keep 14). → Tasks 9, 12
10. **ops I2** — `.prev` binary (and unit), automatic rollback when not ready in 20 s, `install.sh --rollback`. → Task 13

### Deferred (out of scope)

- **Map role self-declaration (code M5):** fixing it needs a client-side credential design (per-phone secret or SuperUser-only `SUBSCRIBE`), not a server-only change.
- **`server.rs` split (code M11):** pure refactor; do it after this plan lands so the diffs here stay reviewable.
- **OTA on the voice stream (code M7):** downloads are user-initiated and rare; the bulk-permit design already bounds the queue.
- **Location writer queue bound (code M10):** growth is capped by the ingest rate limits; only matters if the data disk hangs for hours.
- **Other minors not listed:** code M3 (unknown-address UDP trial decrypts), M4 (probe slots per /64), M6 (future-dated fixes), M8 (non-blocking log writer), M9 (log request loss); pre-auth frame size cap, `UDPTunnel` size cap and a global pending cap (bounded by Tasks 4, 6 and 10); `SUBSCRIBE` cooldown (Task 5 replaces the running snapshot instead); ops M1–M16.
- **ops I4, I5 (Android OTA gate and CI supply chain):** live in the Android repo, not this server.
- **External alerting channel (ops I1, third bullet):** needs the user's choice of notification service; the watchdog plus `Restart=always` covers self-healing.
- **Aliyun image / EIP / phone-only recovery and offsite state backup (ops C1, I8, rest of I3):** VPS provisioning step, not repo code.

## Global Constraints

- Build and test the server only through `rust/cargo-linux.sh rustptt-server <cargo args>` (Docker toolchain) on the dev PC, or in CI. Never run native `cargo` on Windows for this crate (only the CI Windows job does). Never build on the NAS.
- Per-task Rust verification (run from the repo root):
  - `rust/cargo-linux.sh rustptt-server test --locked`
  - `rust/cargo-linux.sh rustptt-server test --locked --features denoise`
  - `rust/cargo-linux.sh rustptt-server clippy --all-targets --locked -- -D warnings`
  - `rust/cargo-linux.sh rustptt-server clippy --all-targets --locked --features denoise -- -D warnings`
- Per-task deployment verification (install.sh / systemd tasks): `rust/rustptt-server/deploy/vps/package.sh`, then `rust/rustptt-server/deploy/vps/test/run-vps-sim.sh --server-password ci-test`. Expected: the script exits 0 and prints no `FAIL` line.
- It must keep building and running on Windows (release has a Windows build) and in Docker. Gate Unix-only code with `#[cfg(unix)]` (abstract socket names with `#[cfg(target_os = "linux")]`). sd_notify is a no-op when `NOTIFY_SOCKET` is unset.
- Production target: 1 vCPU / 512 MB Debian 13. Auth, logging, location, OTA and watchdog work must never block voice:
  - no PBKDF2 and no blocking I/O on an async worker or while holding `world`;
  - no std `Mutex` guard held across `.await` (clippy `await_holding_lock` must stay clean).
- No new crates. sd_notify uses `std::os::unix::net::UnixDatagram`.
- No secrets, real names, IPs or other personal info in code, docs or tests. Test passwords are `ci-test`, `su-secret`, `pw`, `bad`.
- Commit messages: `fix(rs-server): ...` or `feat(rs-server): ...`. End each with a blank line and `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`.
- Documentation:
  - root `README.md` is Traditional Chinese, so write additions there in zh-TW;
  - `rust/rustptt-server/deploy/vps/README.md` is English.
- Fixed values (not environment settings):

| Name | Value | Where |
| :--- | :--- | :--- |
| Failed-auth limit / window / ban | 10 failures / 600 s / 300 s per IP key (controller ruling R3: CGNAT) | `Config.auth_fail_limit`, `auth_fail_window`, `auth_ban` |
| Throttle map size | 4096 IP keys, oldest evicted | `guard::AUTH_THROTTLE_MAX_IPS` |
| Pre-auth connections per IP key | 8 (TLS handshake + not yet authenticated or probe) | `Config.max_preauth_per_ip` |
| IP key | IPv4 address; IPv4-mapped IPv6 → IPv4; other IPv6 → its /64 | `guard::ip_key` |
| Concurrent SuperUser PBKDF2 checks | 1 | `server::SU_VERIFY_PERMITS` |
| Control queue byte cap | 2 MiB (`2 * 1024 * 1024`) per client | `server::OUT_QUEUE_MAX_BYTES` |
| TCP voice budget | 25 frames (≈500 ms of 20 ms Opus) or 64 KiB, whichever first | `server::VOICE_QUEUE_MAX_FRAMES`, `VOICE_QUEUE_MAX_BYTES` |
| TCP voice max age | 1 s from enqueue to write | `server::VOICE_MAX_AGE` |
| `TextMessage` target list cap | 256 entries each for `session` and `channel_id` | `server::MAX_TEXT_TARGETS` |
| Writer grace after close | 2 s, then abort | `net::WRITER_GRACE` |
| Per-client log gates | 1 line / 60 s each for path switch and resync, with suppressed count | `server::LOG_GATE_EVERY` |
| Status line | every 300 s while ≥1 user is authenticated | `server::STATUS_INTERVAL` |
| Watchdog | `WatchdogSec=30`; ping every min(10 s, WATCHDOG_USEC/3); world lock budget 2 s; UDP beat every 5 s | unit file, `sdnotify`, `watchdog` |
| Firewall NEW-conn limits per source address | RustPTT TCP 30/minute burst 60; ssh 10/minute burst 20 | `install.sh` nft sets |
| State backups | daily, `/var/lib/rustptt-server/backup/rustptt-server-YYYYMMDD.json`, 0600, newest 14 kept | `rustptt-state-backup.{service,timer}` |
| Rollback readiness window | 20 s (`systemctl is-active` and a UDP ping answer) | `install.sh` |

## Review Focus

1. **Several radios behind one carrier CGNAT address.** A mass reconnect after a cell outage must get through. Neither the firewall (burst 60) nor the pre-auth cap (authenticated sessions free their slot) may stop it. One radio with a stale password bans the shared address for 5 minutes. That is the accepted trade-off, so the ban must be logged once, naming the address, and a successful login must never count toward the ban. Tests: Task 4 `twenty_sequential_logins_from_one_ip_all_succeed` and `successful_logins_do_not_count_toward_the_ban`.
2. **An operator who logs in to ssh with a password from the phone** while root's `authorized_keys` holds only an unused cloud key pair. Hardening would lock them out of new sessions. install.sh must print the fingerprints of the keys that will still work and name `--no-ssh-hardening` before reloading sshd. Test: Task 11 sim check `install output lists the root key fingerprint`.
3. **Rolling back to a binary built before this plan.** That binary never sends `READY=1`, so under the new `Type=notify` unit it never becomes active. Rollback must restore the unit file that was installed with that binary. Test: Task 13 sim check `rollback restores the previous unit file`.
4. **A phone whose map snapshot is larger than the 2 MiB control cap** (many members with full-day tracks), or which sends `SUBSCRIBE` repeatedly. It must get its snapshot and stay connected. Tests: Task 5 `bulk_frames_do_not_count_toward_control_cap` and `repeated_subscribe_keeps_the_phone_connected`.
5. **A server with nobody talking for hours** must keep feeding the watchdog and must not be restarted for being idle. Test: Task 8 `watchdog_check_passes_on_an_idle_server`, and the sim check `no watchdog restart while idle`.

---

### Task 1: Voice varint decode without recursion (code C1)

**Files:**
- Modify: `rust/rustptt-server/src/varint.rs:5-31`
- Test: `rust/rustptt-server/src/varint.rs` (tests module), `rust/rustptt-server/src/voice.rs` (tests module)

**Interfaces:**
- Consumes: nothing.
- Produces: `pub fn decode(buf: &[u8]) -> Option<(u64, usize)>`. The signature is unchanged. A `0xF8` prefix followed by another `0xF8` prefix returns `None`.

- [ ] **Step 1: Write the failing tests**

```rust
// varint.rs tests
#[test]
fn long_negation_prefix_run_is_rejected() {
    assert_eq!(decode(&vec![0xF8u8; 1 << 20]), None);
}
#[test]
fn single_negation_prefix_decodes() {
    let mut b = vec![0xF8];
    encode(5, &mut b);
    assert_eq!(decode(&b), Some((!5u64, 2)));
    assert_eq!(decode(&[0xF8, 0xFC]), Some((0, 2))); // negated short negative form: not a second 0xF8
}
#[test]
fn double_negation_prefix_is_rejected() {
    assert_eq!(decode(&[0xF8, 0xF8, 0x05]), None);
}
// voice.rs tests
#[test]
fn parse_opus_rejects_a_megabyte_of_negation_prefixes() {
    let mut p = vec![0x80u8]; // type Opus, target 0
    p.extend(std::iter::repeat(0xF8).take(1 << 20));
    assert!(parse_opus(&p).is_none());
}
```

- [ ] **Step 2: Run the tests and confirm they fail**

Run: `rust/cargo-linux.sh rustptt-server test --locked --lib -- varint voice`
Expected: the test binary aborts with "has overflowed its stack" (on the 1 MiB inputs), and `double_negation_prefix_is_rejected` fails.

- [ ] **Step 3: Implement**

In `decode`:
- Read the first byte.
- If it is `0xF8`, set a `negate` flag and decode the rest of the buffer with a non-recursive inner function that returns `None` when its first byte is also `0xF8`.
- Apply `!v` and `n + 1` when `negate` is set.

- [ ] **Step 4: Run the tests and confirm they pass**

Run the four commands in Global Constraints.
Expected: all pass, including the existing `roundtrip_boundaries` and `known_encodings`.

- [ ] **Step 5: Commit**

```bash
git add rust/rustptt-server/src/varint.rs rust/rustptt-server/src/voice.rs
git commit -m "fix(rs-server): decode voice varints without recursion; reject nested negation"
```

---

### Task 2: Seed the UDP replay window at key setup (ruling 8)

**Files:**
- Modify: `rust/rustptt-server/src/crypt.rs:175-187`
- Test: `rust/rustptt-server/src/crypt.rs` (tests module)

**Interfaces:**
- Produces: `CryptState::with_keys` (same signature). It fills `history` with `decrypt_iv[1].wrapping_sub(1)`. `set_decrypt_iv` is unchanged.

- [ ] **Step 1: Write the failing test**

```rust
#[test]
fn first_out_of_order_packet_after_key_setup_is_not_a_replay() {
    let key = [7u8; 16];
    let mut dec = [0u8; 16];
    dec[0] = 5; // decrypt_iv[1] == 0, the value an all-zero history would match
    let enc = [9u8; 16];
    let mut server = CryptState::with_keys(key, enc, dec);
    let mut client = CryptState::with_keys(key, dec, enc);
    let p1 = client.encrypt(b"one"); // iv byte 6
    let p2 = client.encrypt(b"two"); // iv byte 7, arrives first
    assert_eq!(server.decrypt(&p2).unwrap(), b"two");
    assert_eq!(server.decrypt(&p1).unwrap(), b"one"); // late, still accepted
    assert!(server.decrypt(&p2).is_err()); // a real replay is still caught
}
```

- [ ] **Step 2: Run the test and confirm it fails**

Run: `rust/cargo-linux.sh rustptt-server test --locked --lib first_out_of_order_packet`
Expected: FAIL on `server.decrypt(&p2).unwrap()` (`Invalid`).

- [ ] **Step 3: Implement.** In `with_keys`, set `history: [decrypt_iv[1].wrapping_sub(1); 256]`.

- [ ] **Step 4: Run the tests and confirm they pass**

Run the four commands in Global Constraints.
Expected: PASS, including `replay_and_late_packets` and `many_packets_cross_iv_wraparound`.

- [ ] **Step 5: Commit**

```bash
git add rust/rustptt-server/src/crypt.rs
git commit -m "fix(rs-server): seed the UDP replay window so the first packet after key setup is never a replay"
```

---

### Task 3: Abuse-limit primitives (`guard` module)

**Files:**
- Create: `rust/rustptt-server/src/guard.rs`
- Modify: `rust/rustptt-server/src/lib.rs` (add `pub mod guard;`), `rust/rustptt-server/src/config.rs:9-67` (four fields + defaults)
- Test: `rust/rustptt-server/src/guard.rs` (tests module)

**Interfaces:**
- Produces:
  - `pub const AUTH_THROTTLE_MAX_IPS: usize = 4096;`
  - `pub fn ip_key(ip: IpAddr) -> IpAddr`
  - `pub struct AuthThrottle`:
    - `pub fn new(limit: u32, window: Duration, ban: Duration, cap: usize) -> Self`
    - `pub fn is_banned(&mut self, key: IpAddr, now: Instant) -> bool`
    - `pub fn record_failure(&mut self, key: IpAddr, now: Instant) -> bool`: true when this failure starts a ban
    - `pub fn len(&self) -> usize`
  - `pub struct PreAuthLimiter`:
    - `pub fn new(per_ip: usize) -> Arc<Self>`
    - `pub fn try_acquire(self: &Arc<Self>, key: IpAddr) -> Option<PreAuthGuard>`
    - `pub fn count(&self, key: IpAddr) -> usize`
  - `pub struct PreAuthGuard`: its `Drop` decrements the count and removes zero entries.
  - `#[derive(Default)] pub struct LogGate`:
    - `pub fn allow(&mut self, now: Instant, every: Duration) -> Option<u32>`: `Some(suppressed_since_last)` when a line may be logged.
  - `Config` fields:
    - `pub auth_fail_limit: u32` (10)
    - `pub auth_fail_window: Duration` (600 s)
    - `pub auth_ban: Duration` (300 s)
    - `pub max_preauth_per_ip: usize` (8)

    These are not read from the environment. `AUTOBAN*` stays in `IGNORED`.

- [ ] **Step 1: Write the failing tests**

```rust
#[test] fn ban_starts_on_tenth_failure_within_window() {
    let (ip, t0) = ("192.0.2.1".parse().unwrap(), Instant::now());
    let mut t = AuthThrottle::new(10, Duration::from_secs(600), Duration::from_secs(300), 4096);
    for i in 0..4 { assert!(!t.record_failure(ip, t0 + Duration::from_secs(i))); }
    assert!(!t.is_banned(ip, t0 + Duration::from_secs(5)));
    assert!(t.record_failure(ip, t0 + Duration::from_secs(5)));
    assert!(t.is_banned(ip, t0 + Duration::from_secs(6)));
    assert!(!t.is_banned(ip, t0 + Duration::from_secs(5 + 601)));
}
#[test] fn failures_outside_the_window_do_not_accumulate() { /* 4 at t0, 1 at t0+601 s: not banned */ }
#[test] fn throttle_map_is_bounded_and_evicts_the_oldest() {
    // 4097 distinct IPs, one failure each at increasing times: len() == 4096; the first IP's
    // count restarted, so 4 further failures for it do not ban it.
}
#[test] fn ip_key_groups_ipv6_by_slash64_and_unmaps_ipv4() {
    assert_eq!(ip_key("2001:db8::1".parse().unwrap()), ip_key("2001:db8::ffff".parse().unwrap()));
    assert_ne!(ip_key("2001:db8::1".parse().unwrap()), ip_key("2001:db8:0:1::1".parse().unwrap()));
    assert_eq!(ip_key("::ffff:192.0.2.1".parse().unwrap()), "192.0.2.1".parse::<IpAddr>().unwrap());
}
#[test] fn preauth_limiter_caps_per_ip_and_releases_on_drop() {
    // 8 guards for A succeed, the 9th is None, B still succeeds; dropping one A guard lets one
    // more in; after all guards drop, count(A) == 0.
}
#[test] fn log_gate_allows_one_per_interval_and_counts_suppressed() {
    let (mut g, t0, every) = (LogGate::default(), Instant::now(), Duration::from_secs(60));
    assert_eq!(g.allow(t0, every), Some(0));
    for s in 1..=3 { assert_eq!(g.allow(t0 + Duration::from_secs(s), every), None); }
    assert_eq!(g.allow(t0 + Duration::from_secs(61), every), Some(3));
}
```

- [ ] **Step 2: Run the tests and confirm they fail**

Run: `rust/cargo-linux.sh rustptt-server test --locked --lib guard`
Expected: compile error (module `guard` not found).

- [ ] **Step 3: Implement `guard.rs` and the `Config` fields**

`AuthThrottle` keeps one entry per key: `{ first_failure, failures, banned_until, last_seen }`.
- A failure more than `window` after `first_failure` restarts the count.
- When an insert would exceed `cap`, first drop entries whose ban and window have both expired. If the map is still full, drop the entry with the oldest `last_seen`.

- [ ] **Step 4: Run the tests and confirm they pass**

Run the four commands in Global Constraints.
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add rust/rustptt-server/src/guard.rs rust/rustptt-server/src/lib.rs rust/rustptt-server/src/config.rs
git commit -m "feat(rs-server): failed-auth throttle, per-IP pre-auth limiter and log gate"
```

---

### Task 4: Authentication off the world lock, with ban and pre-auth cap (code I1, ops I7)

**Files:**
- Modify:
  - `rust/rustptt-server/src/server.rs:302-307` (`Flow`)
  - `rust/rustptt-server/src/server.rs:418-429` (`register`)
  - `rust/rustptt-server/src/server.rs:480-506` (`handle`)
  - `rust/rustptt-server/src/server.rs:508-526` (`probe_ping`)
  - `rust/rustptt-server/src/server.rs:539-655` (`authenticate`)
  - `rust/rustptt-server/src/net.rs:89-101` (accept loop)
  - `rust/rustptt-server/src/net.rs:157-231` (`connection`)
  - `rust/rustptt-server/src/state.rs:52` (make `constant_time_eq` `pub(crate)`)
  - `README.md` (difference table row and 〈設定〉: autoban replaced by the fixed throttle)
- Test:
  - `rust/rustptt-server/tests/e2e.rs`
  - `rust/rustptt-server/tests/common/mod.rs` (add `pub async fn try_connect_tls(addr: SocketAddr, id: &Identity) -> Option<TestClient>`)

**Interfaces:**
- Consumes: `guard::{ip_key, AuthThrottle, PreAuthLimiter, PreAuthGuard, LogGate, AUTH_THROTTLE_MAX_IPS}` and the `Config` auth fields (Task 3).
- Produces:
  - `Flow::Authenticate(Box<mp::Authenticate>)`: `handle` returns this for a pending connection's `Authenticate`; `connection` awaits it inside its `select!` with `client.cancel` and `shutdown`.
  - `pub async fn authenticate(self: &Arc<Self>, client: &Arc<Client>, m: mp::Authenticate) -> Flow`
  - `pub fn register(&self, peer: SocketAddr, cert_hash: String, tx: mpsc::Sender<Out>, preauth: Option<PreAuthGuard>) -> Arc<Client>`
  - `Client::release_preauth(&self)`, called when the phase leaves `Pending` (authenticated, or accepted as a probe).
  - `Server` fields:
    - `pub(crate) preauth: Arc<PreAuthLimiter>`
    - `auth_throttle: Mutex<AuthThrottle>` (never held together with `world`)
    - `su_verify: Arc<Semaphore>` with `SU_VERIFY_PERMITS = 1`
  - `banned_reason(cfg)` → 「登入失敗次數過多，請 N 分鐘後再試」 with N = `auth_ban` rounded up to whole minutes (default 5), sent as `RejectType::None`.

- [ ] **Step 1: Write the failing tests** (tests/e2e.rs; servers use `test_config` plus the overrides shown)

```rust
#[tokio::test] async fn ten_wrong_passwords_ban_the_ip_even_for_the_right_one() {
    // cfg.server_password = Some("pw"): ten logins with "bad" → Reject WrongServerPw;
    // eleventh with "pw" → Reject type None, reason == BANNED_REASON text.
}
#[tokio::test] async fn wrong_superuser_passwords_count_toward_the_ban() {
    // ten SuperUser logins with "bad" → WrongUserPw; eleventh with SU_PASSWORD → Reject None.
}
#[tokio::test] async fn ban_expires_after_auth_ban() {
    // cfg.auth_ban = 1 s: ten failures, sleep 1200 ms, login with "pw" → Ok.
}
#[tokio::test] async fn successful_logins_do_not_count_toward_the_ban() {
    // 10 successful logins, 4 failures, then a correct login → Ok.
}
#[tokio::test] async fn twenty_sequential_logins_from_one_ip_all_succeed() {
    // 20 clients from 127.0.0.1 connect and log in one after another and all stay connected (pre-auth slots are released).
}
#[tokio::test] async fn ninth_pending_connection_from_one_ip_is_refused() {
    // hold 8 raw TcpStreams (no TLS); try_connect_tls → None; drop one, wait 100 ms;
    // try_connect_tls → Some and login Ok.
}
#[tokio::test] async fn superuser_login_works_while_others_are_connected() {
    // two logged-in users, then SuperUser with SU_PASSWORD and no server password → Ok, and
    // both users receive its UserState (regression for the off-lock finish step).
}
```

- [ ] **Step 2: Run the tests and confirm they fail**

Run: `rust/cargo-linux.sh rustptt-server test --locked --test e2e`
Expected:
- `ten_wrong_passwords_ban_the_ip_even_for_the_right_one`, `wrong_superuser_passwords_count_toward_the_ban` and `ninth_pending_connection_from_one_ip_is_refused` fail (no ban, no pre-auth cap; `try_connect_tls` must be added first).
- The other new tests already pass; they guard against regressions.
- Existing tests pass.

- [ ] **Step 3: Implement**

`authenticate` order:
1. `valid_name`.
2. If `auth_throttle.is_banned(ip_key(peer))`, send `Reject{None, BANNED_REASON}` and return `Close("auth throttled")`. Log at debug.
3. SuperUser path:
   - clone the stored `PasswordHash` under a short `world` lock;
   - acquire a `su_verify` permit;
   - run `tokio::task::spawn_blocking(move || hash.verify(&pw))`.

   Otherwise compare the server password with `constant_time_eq`.
4. On failure: call `record_failure`. When it returns true, log once at warn: `ip`, failures, ban seconds, "auth: too many failed logins; refusing this address". Then send the existing reject.
5. On success: run the existing body from "Same name already connected" onward under `world`. First check that `w.conns` still holds this exact client (`Arc::ptr_eq`); return `Close("removed")` if not. Then call `client.release_preauth()`.

Accept loop:
- call `preauth.try_acquire(ip_key(peer.ip()))` before spawning `connection`;
- on `None`, drop the stream and warn through a server-wide `LogGate` (60 s) with the suppressed count;
- `connection` passes the guard to `register`.

- [ ] **Step 4: Run the tests and confirm they pass**

Run the four commands in Global Constraints.
Expected: PASS, including the existing `server_password_is_required_except_for_superuser`, `probe_limit_per_ip` and `newer_login_with_same_name_kicks_the_older_one`, and clippy clean (`await_holding_lock`).

- [ ] **Step 5: Update README.md.** Change the 〈與原版 Mumble Server 的差別〉 table and 〈設定〉. They should say that 10 failed logins per IP in 10 min block that IP for 5 min, that at most 8 unauthenticated connections are allowed per IP, and that SuperUser still needs no server password.

- [ ] **Step 6: Commit**

```bash
git add rust/rustptt-server/src rust/rustptt-server/tests README.md
git commit -m "fix(rs-server): verify SuperUser off the world lock; ban IPs after failed logins; cap pre-auth connections per IP"
```

---

### Task 5: Control-queue byte cap, snapshot on the bulk path, prompt writer teardown (code I2)

**Files:**
- Modify:
  - `rust/rustptt-server/src/server.rs:35-142` (`Out`, `Client`, `OutQueue`)
  - `rust/rustptt-server/src/server.rs:431-434` (`unregister`)
  - `rust/rustptt-server/src/server.rs:1019-1047` (`text_message`)
  - `rust/rustptt-server/src/server.rs:1243-1251` (snapshot send)
  - `rust/rustptt-server/src/net.rs:177-237` (writer)
- Test:
  - `rust/rustptt-server/src/server.rs` (tests module)
  - `rust/rustptt-server/src/net.rs` (new tests module)
  - `rust/rustptt-server/tests/location.rs`

**Interfaces:**
- Produces:
  - `pub const OUT_QUEUE_MAX_BYTES: usize = 2 * 1024 * 1024;`
  - `pub const MAX_TEXT_TARGETS: usize = 256;`
  - `pub struct OutQueue`:
    - `pub fn ctrl_bytes(&self) -> usize`
    - `pub(crate) fn dequeued(&self, out: &Out)`: the writer calls this for every received item.
  - `Client::queue(&self) -> Arc<OutQueue>`
  - `Client::set_snapshot_task(&self, h: tokio::task::AbortHandle)`: aborts the previous snapshot task. `unregister` aborts it as well.
  - `pub(crate) fn spawn_writer<W: AsyncWrite + Unpin + Send + 'static>(wr: W, rx: mpsc::Receiver<Out>, queue: Arc<OutQueue>) -> JoinHandle<()>` in `net.rs`
  - `pub(crate) async fn finish_writer(writer: JoinHandle<()>, grace: Duration) -> bool` in `net.rs`: true if the writer ended by itself, false if it was aborted.
  - `pub(crate) const WRITER_GRACE: Duration = Duration::from_secs(2);`

- [ ] **Step 1: Write the failing tests**

```rust
// server.rs tests (helper client(cap) already exists)
#[tokio::test] async fn control_backlog_over_cap_disconnects() {
    let (c, _rx) = client(1024);
    let mib = Bytes::from(vec![0u8; 1024 * 1024]);
    c.send(mib.clone()); c.send(mib.clone());
    assert!(!c.cancel.is_cancelled()); // exactly 2 MiB is allowed
    c.send(mib);
    assert!(c.cancel.is_cancelled());
}
#[tokio::test] async fn bulk_frames_do_not_count_toward_control_cap() {
    // two 1.5 MiB send_wait frames queued, then c.send(small): not cancelled, ctrl_bytes() == small.len()
}
#[tokio::test] async fn writer_releases_control_budget_as_it_writes() {
    // spawn_writer over tokio::io::duplex; send two 1 MiB frames; read 2 MiB from the peer;
    // then ctrl_bytes() == 0 and a third 1 MiB send does not cancel.
}
// net.rs tests
#[tokio::test] async fn writer_is_aborted_after_grace_when_peer_stops_reading() {
    // duplex(1024) whose peer never reads; queue a 64 KiB frame and Out::Close;
    // finish_writer(h, 200 ms) == false; afterwards the peer's read returns EOF.
}
// tests/location.rs
#[tokio::test] async fn repeated_subscribe_keeps_the_phone_connected() {
    // phone sends 50 SUBSCRIBE without reading, then alive(&mut phone) is true and the last
    // snapshot arrives.
}
// tests/e2e.rs
#[tokio::test] async fn text_message_with_too_many_targets_is_ignored() {
    // session list of 257 ids including B's session: B gets no TextMessage (expect_none 500 ms).
}
```

- [ ] **Step 2: Run the tests and confirm they fail**

Run: `rust/cargo-linux.sh rustptt-server test --locked`
Expected:
- Compile errors for `OutQueue`, `spawn_writer` and `finish_writer`.
- After stubbing, `control_backlog_over_cap_disconnects` and `text_message_with_too_many_targets_is_ignored` fail.
- `repeated_subscribe_keeps_the_phone_connected` may already pass; it guards the new snapshot path.

- [ ] **Step 3: Implement**

- `Client::send`:
  - add the frame length to `ctrl_bytes` before `try_send` and subtract it again if `try_send` fails (the writer may dequeue before an add-after-send);
  - if the new total exceeds `OUT_QUEUE_MAX_BYTES`, subtract it, warn `session, queued_bytes, "outgoing control backlog over 2 MiB, disconnecting"`, and cancel.
- Bulk frames are not counted.
- `text_message`: ignore messages whose `session` or `channel_id` list is longer than `MAX_TEXT_TARGETS` (debug log), before building any set.
- `SUBSCRIBE`: spawn one task per client that sends the chunks with `send_wait`, and register it with `set_snapshot_task`.
- `connection`: replace the 2 s `timeout(writer)` with `finish_writer(writer, WRITER_GRACE)`.

- [ ] **Step 4: Run the tests and confirm they pass**

Run the four commands in Global Constraints.
Expected: PASS, including all existing `tests/location.rs` snapshot tests and the bulk-permit tests.

- [ ] **Step 5: Commit**

```bash
git add rust/rustptt-server/src rust/rustptt-server/tests
git commit -m "fix(rs-server): cap each client's queued control bytes, send map snapshots on the bulk path, abort stuck writers"
```

---

### Task 6: Latency budget for TCP-tunnelled voice (code I3)

**Files:**
- Modify:
  - `rust/rustptt-server/src/server.rs:42-47` (`Out`)
  - `rust/rustptt-server/src/server.rs:126-129` (`send_voice`)
  - `OutQueue` (Task 5)
  - `rust/rustptt-server/src/net.rs`: the `spawn_writer` voice arm
- Test: `rust/rustptt-server/src/server.rs` and `rust/rustptt-server/src/net.rs` (tests modules)

**Interfaces:**
- Consumes: `OutQueue`, `spawn_writer` (Task 5).
- Produces:
  - `Out::Voice(Bytes, Instant)`: the enqueue time.
  - `pub fn send_voice(&self, frame: Bytes) -> bool`: true if the frame was queued.
  - `pub const VOICE_QUEUE_MAX_FRAMES: usize = 25;`
  - `pub const VOICE_QUEUE_MAX_BYTES: usize = 64 * 1024;`
  - `pub const VOICE_MAX_AGE: Duration = Duration::from_secs(1);`
  - `OutQueue::voice_dropped(&self) -> u64`: a monotonic total, counting both enqueue drops and drops in the writer.

- [ ] **Step 1: Write the failing tests**

```rust
#[tokio::test] async fn voice_beyond_frame_budget_is_dropped_without_disconnect() {
    let (c, mut rx) = client(1024);
    for _ in 0..30 { c.send_voice(Bytes::from_static(&[0u8; 100])); }
    let mut n = 0; while let Ok(Out::Voice(..)) = rx.try_recv() { n += 1; }
    assert_eq!((n, c.queue().voice_dropped(), c.cancel.is_cancelled()), (25, 5, false));
}
#[tokio::test] async fn voice_beyond_byte_budget_is_dropped() {
    // three 30 KiB voice frames: two queued, third dropped (64 KiB budget)
}
#[tokio::test] async fn queued_voice_never_causes_a_control_disconnect() {
    // client(26): 40 send_voice, then send(control): not cancelled, control frame is in rx
}
// net.rs
#[tokio::test] async fn writer_skips_voice_older_than_one_second() {
    // Out::Voice(f, now - 2 s) then a control frame: the peer reads only the control bytes;
    // voice_dropped() == 1
}
```

- [ ] **Step 2: Run the tests and confirm they fail**

Run: `rust/cargo-linux.sh rustptt-server test --locked --lib -- voice_ queued_voice writer_skips`
Expected: compile error (`Out::Voice`), then assertion failures.

- [ ] **Step 3: Implement**

- `send_voice` reserves one frame and its bytes against the voice budget, then calls `try_send(Out::Voice(frame, Instant::now()))`.
- If the budget is exhausted or the queue is full, release the reservation, increment `voice_dropped` and return false. Never cancel.
- The writer releases the budget for each `Out::Voice` it receives and skips it (counting a drop) when `queued_at.elapsed() > VOICE_MAX_AGE`.
- `deliver_voice` and the denoise workers keep calling `send_voice`.

- [ ] **Step 4: Run the tests and confirm they pass**

Run the four commands in Global Constraints.
Expected: PASS, including `voice_over_tcp_tunnel_reaches_channel_members_only`, `udp_voice_and_switching_back_to_tcp` and the `tests/denoise.rs` tests.

- [ ] **Step 5: Commit**

```bash
git add rust/rustptt-server/src
git commit -m "fix(rs-server): bound TCP voice to 25 frames / 64 KiB / 1 s and never disconnect for voice"
```

---

### Task 7: Voice-path observability and 5-minute status line (code I4)

**Files:**
- Modify:
  - `rust/rustptt-server/src/server.rs`: `Client` counters and gates; lines 682, 685-699, 1113-1117, 1126 and 1151-1152; `unregister` disconnect line
  - `rust/rustptt-server/src/net.rs:134-155` (`sweep_loop`)
  - `rust/rustptt-server/src/denoise.rs:54-185` (counters)
  - `rust/rustptt-denoise/src/lib.rs:564-577`
  - `README.md` (〈Linux（systemd）〉: what the status line shows)
- Test:
  - `rust/rustptt-server/src/server.rs` (tests module)
  - `rust/rustptt-server/tests/e2e.rs`
  - `rust/rustptt-server/tests/denoise.rs`

**Interfaces:**
- Consumes: `guard::LogGate` (Task 3), `OutQueue::voice_dropped` (Task 6).
- Produces:
  - `pub const STATUS_INTERVAL: Duration = Duration::from_secs(300);`
  - `pub const LOG_GATE_EVERY: Duration = Duration::from_secs(60);`
  - `Client::set_udp_active(&self, on: bool) -> bool`: true on a change. It increments `path_switches` and logs `info!(session, peer, path = "udp"|"tcp", suppressed, "voice path switched")` through the per-client path gate.
  - `Client::note_resync(&self, by_server: bool)`: increments `resyncs` and logs `info!(session, by = "server"|"client", suppressed, "crypt resync")` through the per-client resync gate.
  - `OutQueue::voice_dropped_delta(&self) -> u64`: drops since the previous call.
  - `pub fn status_lines(&self) -> Vec<String>` on `Server`: empty when nobody is authenticated.
    - First line, exactly: `status: users={u} udp={n} tcp={n} voice_dropped={d} resyncs={r} path_switches={p} denoise_processed={a} denoise_bypassed={b} denoise_overload_dropped={o}`. Every counter is a delta over the interval, and the denoise counters are 0 when denoise is off.
    - Then one line per user with a non-zero drop delta: `voice drops: name={name} session={s} dropped={d}`.
  - `pub struct DenoiseCounts { pub processed: u64, pub bypassed: u64, pub passthrough: u64, pub overload_dropped: u64 }`
  - `DenoisePool::take_counts(&self) -> DenoiseCounts`
  - rustptt-denoise: `Speaker::bypassing(&self) -> bool`
  - The disconnect info line gains `voice_dropped`, `resyncs` and `path_switches` fields.

- [ ] **Step 1: Write the failing tests**

```rust
// server.rs
#[test] fn set_udp_active_reports_only_transitions() {
    // false→true → true; true→true → false; true→false → true; path_switches == 2
}
// tests/e2e.rs
#[tokio::test] async fn status_lines_report_users_paths_and_drops() {
    // A and B logged in, both on TCP; A tunnels one voice packet to B;
    // lines[0] starts with "status: users=2 udp=0 tcp=2 voice_dropped=0";
    // B sends CryptSetup{client_nonce: 16 bytes}; next status_lines()[0] contains "resyncs=1".
}
#[tokio::test] async fn status_lines_empty_when_nobody_is_connected() { /* fresh server → empty */ }
// tests/denoise.rs
#[tokio::test] async fn status_line_counts_denoised_packets() {
    // listener + speaker, 20 noise frames → status_lines()[0] has denoise_processed=N with N >= 1
}
```

- [ ] **Step 2: Run the tests and confirm they fail**

Run: `rust/cargo-linux.sh rustptt-server test --locked --features denoise -- status_ set_udp_active`
Expected: compile errors (`status_lines`, `set_udp_active`).

- [ ] **Step 3: Implement**

- Replace each `udp_active.store` with `set_udp_active`.
- Call `note_resync(true)` where `NeedResync` is handled, and `note_resync(false)` where `set_decrypt_iv` succeeds.
- Raise "UDP address learned" to info.
- Denoise:
  - the shard overload drop increments `overload_dropped` (its log line stays debug);
  - `Outcome::Encoded` increments `processed`, plus `bypassed` when `speaker.bypassing()`;
  - `Outcome::Passthrough` increments `passthrough`.
- `sweep_loop` logs each of `status_lines()` at info when `ticks > 0 && ticks % 300 == 0`.
- `status_lines` copies what it needs under a short `world` lock and formats the lines after releasing it.

- [ ] **Step 4: Run the tests and confirm they pass**

Run the four commands in Global Constraints.
Expected: PASS.

- [ ] **Step 5: Update README.md.** In 〈Linux（systemd）〉, add one paragraph on the `status:` line and on the path-switch and resync lines, and how to filter them: `journalctl -u rustptt-server | grep status:`.

- [ ] **Step 6: Commit**

```bash
git add rust/rustptt-server/src rust/rustptt-server/tests rust/rustptt-denoise/src/lib.rs README.md
git commit -m "feat(rs-server): log voice path switches, resyncs and drops, plus a 5-minute status line"
```

---

### Task 8: Crash and hang recovery: panic=abort, sd_notify, watchdog (code M1, ops I1)

**Files:**
- Create: `rust/rustptt-server/src/sdnotify.rs`, `rust/rustptt-server/src/watchdog.rs`
- Modify:
  - `rust/rustptt-server/Cargo.toml:58-62` (add `panic = "abort"`)
  - `rust/rustptt-server/src/lib.rs` (`pub mod sdnotify; pub mod watchdog;`)
  - `rust/rustptt-server/src/server.rs:322-351` (`pub udp_beat: AtomicU64` on `Server`)
  - `rust/rustptt-server/src/net.rs:75-81` (listening line gains `panic = %PANIC_STRATEGY`)
  - `rust/rustptt-server/src/net.rs:120-132` (5 s beat arm in `udp_loop`)
  - `rust/rustptt-server/src/main.rs:23-30`
  - `rust/rustptt-server/deploy/vps/rustptt-server.service`
  - `rust/rustptt-server/deploy/vps/test/run-vps-sim.sh`
  - `README.md` (〈Linux（systemd）〉: watchdog, abort-and-restart)
  - `rust/rustptt-server/deploy/vps/README.md` ("What gets installed")
- Test: `sdnotify.rs` and `watchdog.rs` (tests modules), `rust/rustptt-server/tests/e2e.rs`

**Interfaces:**
- Produces:
  - `pub const PANIC_STRATEGY: &str`, either `"abort"` or `"unwind"` from `cfg!(panic = "abort")`, in `net.rs`
  - `Server.udp_beat: AtomicU64`: incremented by `udp_loop` on a 5 s interval (the first tick fires at once)
  - sdnotify:
    - `pub fn notify(state: &str) -> std::io::Result<bool>`: `Ok(false)` when `NOTIFY_SOCKET` is unset or the target is not Unix
    - `pub(crate) fn notify_with(socket: Option<std::ffi::OsString>, state: &str) -> std::io::Result<bool>`
    - `#[cfg(unix)] pub fn notify_to(socket: &str, state: &str) -> std::io::Result<()>`: a leading `@` means an abstract name (Linux)
    - `pub fn watchdog_interval() -> Option<Duration>`
    - `pub(crate) fn interval_from(usec: Option<&str>, pid: Option<&str>, my_pid: u32) -> Option<Duration>`: min(10 s, usec/3); `None` when unset, unparsable or the PID does not match
  - watchdog:
    - `pub const WORLD_LOCK_BUDGET: Duration = Duration::from_secs(2);`
    - `pub async fn check_once(server: &Arc<Server>, prev_beat: u64) -> (bool, u64)`
    - `pub async fn run(server: Arc<Server>, every: Duration, shutdown: CancellationToken)`
  - Unit: `Type=notify`, `NotifyAccess=main`, `WatchdogSec=30`, `TimeoutStartSec=30`, `TimeoutAbortSec=10`. `Restart=always` and `RestartSec=2` stay.

- [ ] **Step 1: Write the failing tests**

```rust
// sdnotify.rs
#[test] fn interval_is_a_third_capped_at_ten_seconds() {
    assert_eq!(interval_from(Some("30000000"), None, 1), Some(Duration::from_secs(10)));
    assert_eq!(interval_from(Some("15000000"), None, 1), Some(Duration::from_secs(5)));
    assert_eq!(interval_from(Some("30000000"), Some("2"), 1), None);
    assert_eq!(interval_from(None, None, 1), None);
}
#[test] fn notify_without_socket_is_a_noop() { assert!(!notify_with(None, "READY=1").unwrap()); }
#[cfg(unix)] #[test] fn notify_to_delivers_to_a_path_socket() {
    // UnixDatagram bound in a tempdir; notify_to(path, "READY=1"); recv == b"READY=1"
}
#[cfg(target_os = "linux")] #[test] fn notify_to_handles_abstract_names() {
    // bind abstract "rustptt-test-<pid>" via SocketAddrExt::from_abstract_name;
    // notify_to("@rustptt-test-<pid>", "WATCHDOG=1") is received
}
// tests/e2e.rs
#[tokio::test] async fn watchdog_check_passes_on_an_idle_server() {
    // start, sleep 100 ms, check_once(&server, 0) == (true, beat) with beat >= 1
}
#[tokio::test] async fn watchdog_check_fails_when_udp_loop_has_not_beaten() {
    // check_once(&server, server.udp_beat.load(..)) returns false
}
#[tokio::test] async fn watchdog_check_fails_while_world_lock_is_held() {
    // std::thread holds server.world.lock() for 4 s; check_once(&server, 0) returns false
    // in < 3 s; after release, check_once(&server, 0) returns true
}
```

- [ ] **Step 2: Run the tests and confirm they fail**

Run: `rust/cargo-linux.sh rustptt-server test --locked -- sdnotify watchdog_`
Expected: compile errors (modules missing).

- [ ] **Step 3: Implement**

- `check_once` is healthy when both of these hold:
  - `tokio::time::timeout(WORLD_LOCK_BUDGET, spawn_blocking(lock world, drop))` completes;
  - `udp_beat` differs from `prev_beat`.

  If the check times out, leave the blocked thread alone; the missing ping is the signal.
- `run` sends `WATCHDOG=1` only when healthy. Otherwise it warns once per failed check with which part failed.
- `main`:
  - after `start` succeeds, call `notify("READY=1")`;
  - if `watchdog_interval()` is `Some`, spawn `watchdog::run`;
  - call `notify("STOPPING=1")` before shutdown.
- Notify errors are logged at warn and never fatal.

- [ ] **Step 4: Run the tests and confirm they pass**

Run the four commands in Global Constraints. Also run `rust/cargo-linux.sh rustptt-server build --release --locked --features denoise`.
Expected: PASS and a successful release build.

- [ ] **Step 5: Add the sim checks to run-vps-sim.sh** (main checks block, plus a new `### watchdog` section before the data disk scenarios)

```bash
check "unit is Type=notify with 30 s watchdog" "[ \$(systemctl show -p Type --value rustptt-server) = notify ] && [ \$(systemctl show -p WatchdogUSec --value rustptt-server) = 30s ]"
check "release binary aborts on panic"   "journalctl -u rustptt-server -o cat | grep listening | tail -n1 | grep -q 'panic=abort'"
# ### watchdog: record NRestarts, sleep 40, check "no watchdog restart while idle" (unchanged, still active);
# then kill -STOP the main PID and check "hung server is restarted by the watchdog":
#   within 60 s NRestarts increased, service active, udp_ping answers.
```

- [ ] **Step 6: Run the sim**

Run the deployment verification from Global Constraints.
Expected: exit 0 and no `FAIL`.

- [ ] **Step 7: Update the docs**

- README.md 〈Linux（systemd）〉:
  - a panic now ends the process and systemd restarts it within 2 s;
  - a hung server is killed after 30 s without a watchdog ping;
  - trade-off: a panic in a denoise worker now restarts the whole server (≈2 s voice gap for everyone) instead of leaving that worker's speakers silent.
- deploy/vps/README.md: list the new unit properties.

- [ ] **Step 8: Commit**

```bash
git add rust/rustptt-server
git add README.md
git commit -m "feat(rs-server): abort on panic and feed a systemd watchdog from a world-lock and UDP-loop liveness check"
```

---

### Task 9: Durable state file, no rewrite on unchanged start (code M2, ops M5, M7)

**Files:**
- Modify: `rust/rustptt-server/src/state.rs:114-122`, `rust/rustptt-server/src/server.rs:355-359`
- Test: `rust/rustptt-server/src/state.rs` (tests module), `rust/rustptt-server/tests/e2e.rs`

**Interfaces:**
- Produces:
  - `pub fn set_superuser_password(state: &mut State, password: &str) -> bool` in `state.rs`: false, with nothing changed, when the stored hash already verifies `password`; otherwise stores a new hash and returns true.
  - `Store::save` keeps its signature. It now syncs the temp file, renames it, and on Unix syncs the directory.

- [ ] **Step 1: Write the failing tests**

```rust
#[test] fn unchanged_superuser_password_is_not_rehashed() {
    let mut s = State::new_default().unwrap();
    assert!(set_superuser_password(&mut s, "a"));
    let before = s.superuser.clone();
    assert!(!set_superuser_password(&mut s, "a"));
    assert_eq!(s.superuser, before);
    assert!(set_superuser_password(&mut s, "b"));
}
#[test] fn save_leaves_no_temp_file_and_reloads() { /* save twice; no *.json.tmp in dir; reload equal */ }
// tests/e2e.rs
#[tokio::test] async fn restart_with_same_superuser_password_keeps_state_file_bytes() {
    // start, shut down, read file bytes; start again with the same cfg; bytes identical
}
```

- [ ] **Step 2: Run the tests and confirm they fail**

Run: `rust/cargo-linux.sh rustptt-server test --locked -- superuser_password restart_with_same save_leaves`
Expected: compile error, then `restart_with_same_superuser_password_keeps_state_file_bytes` fails (a new salt every start).

- [ ] **Step 3: Implement**

- `Server::new` calls `set_superuser_password` and saves only when it returns true. It logs "SuperUser password set from MUMBLE_SUPERUSER_PASSWORD" or "SuperUser password unchanged".
- `save` writes the temp file through a `File`, calls `sync_all`, renames it, and on `#[cfg(unix)]` opens the directory and calls `sync_all`.

- [ ] **Step 4: Run the tests and confirm they pass**

Run the four commands in Global Constraints.
Expected: PASS, including `superuser_manages_channels_and_users_and_state_persists`.

- [ ] **Step 5: Commit**

```bash
git add rust/rustptt-server/src rust/rustptt-server/tests
git commit -m "fix(rs-server): fsync state writes and skip rewriting state when the SuperUser password is unchanged"
```

---

### Task 10: Firewall per-source rate limits for RustPTT and ssh (ops I6, I7)

**Files:**
- Modify:
  - `rust/rustptt-server/deploy/vps/install.sh:356-379`
  - `rust/rustptt-server/deploy/vps/test/run-vps-sim.sh` (new last scenario)
  - `README.md` (〈Linux（systemd）〉 firewall sentence)
  - `rust/rustptt-server/deploy/vps/README.md`

**Interfaces:**
- Produces:
  - four dynamic sets in `table inet rustptt`: `rl_ssh4`, `rl_ssh6`, `rl_ptt4`, `rl_ptt6`. Each has `size 65535`, `flags dynamic,timeout` and `timeout 5m`;
  - rules placed after `ct state established,related accept`. The shape (exact for the implementer; ports from the existing variables):

```
tcp dport { $ssh_ports } ct state new update @rl_ssh4 { ip saddr limit rate over 10/minute burst 20 packets } counter drop comment "ssh: new connections per source"
tcp dport { $ssh_ports } ct state new update @rl_ssh6 { ip6 saddr limit rate over 10/minute burst 20 packets } counter drop
tcp dport { $ssh_ports } accept comment "ssh"
tcp dport $port ct state new update @rl_ptt4 { ip saddr limit rate over 30/minute burst 60 packets } counter drop comment "RustPTT: new connections per source"
tcp dport $port ct state new update @rl_ptt6 { ip6 saddr limit rate over 30/minute burst 60 packets } counter drop
tcp dport $port accept comment "RustPTT control (TLS)"
```

  UDP stays unlimited.

- [ ] **Step 1: Write the failing sim checks.** Add them to the main checks block, plus a final scenario `### firewall: ssh flood` placed after every ssh-based step:

```bash
check "ssh new-connection limit"      "nft list chain inet rustptt input | grep -q 'limit rate over 10/minute burst 20 packets'"
check "RustPTT new-connection limit"  "nft list chain inet rustptt input | grep -q 'limit rate over 30/minute burst 60 packets'"
# final scenario (on the PC):
#   ssh host 'sleep 25; echo alive' >"$key_dir/alive" &    # established before the flood
#   40 x: timeout 3 bash -c 'exec 3<>/dev/tcp/127.0.0.1/2222' (in parallel), wait for the background ssh
# then via `docker exec` only (ssh is rate limited now):
#   check "established ssh survives a connection flood"  [ "$(cat $key_dir/alive)" = alive ]
#   check "flood hit the ssh limit"     the ssh drop rule's counter shows packets > 0
#   check "voice unaffected by the flood"  udp_ping
```

- [ ] **Step 2: Run the sim and confirm the new checks fail**

Run the deployment verification from Global Constraints.
Expected: `FAIL ssh new-connection limit`, `FAIL RustPTT new-connection limit` and `FAIL flood hit the ssh limit`.

- [ ] **Step 3: Implement in install.sh**

- Write the ruleset to `$ETC/firewall.nft.new` and validate it with `nft -c -f`.
- If validation fails (a kernel without dynamic sets), write the ruleset without the rate-limit lines, print `warning: nftables rate limits unsupported; installing the plain firewall`, and continue.
- Move the result to `$ETC/firewall.nft`.

- [ ] **Step 4: Run the sim and confirm it passes**

Run the deployment verification from Global Constraints.
Expected: exit 0, no `FAIL`. All earlier ssh-based scenarios still pass with the 10/minute ssh limit in place.

- [ ] **Step 5: Update the docs**

- Both READMEs: describe the per-source limits.
- README.md: note that already-open ssh sessions are never limited.
- deploy/vps/README.md: one line telling a locked-out operator to wait 1–2 minutes.

- [ ] **Step 6: Commit**

```bash
git add rust/rustptt-server/deploy/vps README.md
git commit -m "feat(rs-server): rate-limit new TCP connections per source to RustPTT and ssh"
```

---

### Task 11: Key-only sshd drop-in (ops I6)

**Files:**
- Modify:
  - `rust/rustptt-server/deploy/vps/install.sh` (option parsing, help text lines 7-26, a new step after the firewall)
  - `rust/rustptt-server/deploy/vps/test/run-vps-sim.sh`
  - `README.md` (option table and paragraph)
  - `rust/rustptt-server/deploy/vps/README.md`

**Interfaces:**
- Produces:
  - `--no-ssh-hardening`: do not add the drop-in, and remove `/etc/ssh/sshd_config.d/10-rustptt.conf` if an earlier run installed it, then reload.
  - The drop-in `/etc/ssh/sshd_config.d/10-rustptt.conf` (0644) holds exactly:

```
# Installed by RustPTT install.sh (remove this file or re-run with --no-ssh-hardening to undo)
PasswordAuthentication no
KbdInteractiveAuthentication no
PermitRootLogin prohibit-password
```

- [ ] **Step 1: Write the failing sim checks**

- Capture the fresh-install output with `| tee "$key_dir/install1.log"`.
- Checks:

```bash
check "sshd key-only drop-in"   "test -f /etc/ssh/sshd_config.d/10-rustptt.conf && sshd -T | grep -qx 'passwordauthentication no' && sshd -T | grep -qx 'kbdinteractiveauthentication no' && sshd -T | grep -Eqx 'permitrootlogin (prohibit-password|without-password)'"
```

- On the PC: check "install output lists the root key fingerprint" (`grep` the fingerprint from `ssh-keygen -lf "$key_dir/id.pub"` in `install1.log`).
- New scenario `### ssh hardening: skipped without keys, opt-out removes`, run through `docker exec` against the newest `/root/rustptt-server-vps-*/` bundle:
  1. Move `/root/.ssh/authorized_keys` aside, remove the drop-in, and run `./install.sh --server-password ci-test`.
  2. Check "no drop-in without keys": the drop-in is absent and the output contains `WARNING` and `--no-ssh-hardening`.
  3. Restore the keys and re-run with the keys present: the drop-in is back.
  4. Re-run with `--no-ssh-hardening`. Check "opt-out removes the drop-in" and that ssh still works.

- [ ] **Step 2: Run the sim and confirm the new checks fail**

Run the deployment verification from Global Constraints.
Expected: `FAIL sshd key-only drop-in` and the other new checks fail.

- [ ] **Step 3: Implement in install.sh**

1. Keys are present when `/root/.ssh/authorized_keys` has a non-comment, non-blank line. If `SUDO_USER` is set and is not root, that user's `~/.ssh/authorized_keys` also counts.
2. Without keys: print a multi-line `WARNING:` naming the file to fill and `--no-ssh-hardening`, and change nothing.
3. Check that `sshd_config` has `Include /etc/ssh/sshd_config.d/*.conf`. If not, warn and skip.
4. With keys:
   - keep a copy of any existing drop-in;
   - write the new drop-in and run `sshd -t`;
   - if `sshd -t` fails, restore the copy (or remove the file), warn, and continue;
   - if it passes, print `ssh-keygen -lf` for each authorized key ("these keys can still log in"), then run `systemctl reload ssh || systemctl reload sshd`;
   - if both reloads fail, warn that the change applies at the next sshd start.
5. Afterwards compare `sshd -T` with the three values. If another file overrides them, warn and name it (`grep -l` in `sshd_config.d`).

- [ ] **Step 4: Run the sim and confirm it passes**

Run the deployment verification from Global Constraints.
Expected: exit 0, no `FAIL`. Every later ssh step still works with key auth.

- [ ] **Step 5: Update the docs**

- README.md: add an option table row for `--no-ssh-hardening` and one paragraph: make sure the phone's key is in root's `authorized_keys` before installing.
- deploy/vps/README.md: replace the "key-only is only documented" text with what install.sh now enforces.

- [ ] **Step 6: Commit**

```bash
git add rust/rustptt-server/deploy/vps README.md
git commit -m "feat(rs-server): install a key-only sshd drop-in when root already has keys"
```

---

### Task 12: Daily local state backup (ops I3)

**Files:**
- Create:
  - `rust/rustptt-server/deploy/vps/rustptt-state-backup` (sh script, 0755 → `/usr/local/bin/rustptt-state-backup`)
  - `rust/rustptt-server/deploy/vps/rustptt-state-backup.service`
  - `rust/rustptt-server/deploy/vps/rustptt-state-backup.timer`
- Modify:
  - `rust/rustptt-server/deploy/vps/package.sh:56-61` (bundle the three files)
  - `rust/rustptt-server/deploy/vps/install.sh` (install and enable the timer)
  - `rust/rustptt-server/deploy/vps/test/run-vps-sim.sh`
  - `README.md`, `rust/rustptt-server/deploy/vps/README.md`

**Interfaces:**
- Produces:
  - The script copies `/var/lib/rustptt-server/rustptt-server.json` to `backup/.tmp` and then renames it to `backup/rustptt-server-$(date +%Y%m%d).json`. It creates `backup/` with mode 0700 and keeps the newest 14 `rustptt-server-*.json` by name.
  - The service: `Type=oneshot`, `User=rustptt`, `Group=rustptt`, `UMask=0077`, `ProtectSystem=strict`, `ReadWritePaths=/var/lib/rustptt-server`, `NoNewPrivileges=yes`.
  - The timer: `OnCalendar=daily`, `Persistent=true`, `RandomizedDelaySec=30min`, `WantedBy=timers.target`.

- [ ] **Step 1: Write the failing sim checks**

```bash
check "backup timer enabled"   "systemctl is-enabled --quiet rustptt-state-backup.timer && systemctl is-active --quiet rustptt-state-backup.timer"
# then: systemctl start rustptt-state-backup.service
check "backup written 0600"    "f=/var/lib/rustptt-server/backup/rustptt-server-\$(date +%Y%m%d).json; [ \$(stat -c %a:%U \$f) = 600:rustptt ] && cmp -s \$f /var/lib/rustptt-server/rustptt-server.json"
# then: create 16 older files rustptt-server-2026010{1..9}.json/2026011{0..6}.json, start the service again
check "keeps newest 14"        "[ \$(ls /var/lib/rustptt-server/backup/rustptt-server-*.json | wc -l) -eq 14 ] && [ -f /var/lib/rustptt-server/backup/rustptt-server-\$(date +%Y%m%d).json ]"
```

- [ ] **Step 2: Run the sim and confirm the checks fail**

Run the deployment verification from Global Constraints.
Expected: the three checks above FAIL.

- [ ] **Step 3: Implement.** Add the script and units, add them to `package.sh`, and have install.sh install them next to the server unit and run `systemctl enable --now rustptt-state-backup.timer`.

- [ ] **Step 4: Run the sim and confirm it passes**

Run the deployment verification from Global Constraints.
Expected: exit 0, no `FAIL`.

- [ ] **Step 5: Update the docs.**

- In both READMEs, say where the backups are and how to restore one: stop the service, copy a backup over the state file with mode 0600 and owner rustptt, then start the service.
- Say that these backups are on the system disk and do not protect against losing the instance; offsite copies are a separate step.

- [ ] **Step 6: Commit**

```bash
git add rust/rustptt-server/deploy/vps README.md
git commit -m "feat(rs-server): daily state backup timer keeping 14 copies"
```

---

### Task 13: Upgrade rollback, automatic and manual (ops I2)

**Files:**
- Modify:
  - `rust/rustptt-server/deploy/vps/install.sh`:
    - options and help (lines 7-26, 58-71);
    - binary and unit install (lines 469-480);
    - the readiness wait, which replaces lines 482-494
  - `rust/rustptt-server/deploy/vps/test/run-vps-sim.sh`
  - `README.md`, `rust/rustptt-server/deploy/vps/README.md` ("On the VPS": the one-line phone rollback)

**Interfaces:**
- Consumes: `Type=notify` readiness (Task 8). `systemctl is-active` only reports active after `READY=1`.
- Produces:
  - `/usr/local/bin/rustptt-server.prev` and `/etc/rustptt-server/rustptt-server.service.prev`. Both are refreshed only when the bundle's binary differs from the installed one (`cmp -s`), so re-running the same bundle keeps the real previous version.
  - `wait_ready SECONDS` (bash function): succeeds when the service is active and answers the UDP ping (the existing probe) within the time.
  - Automatic rollback. When all three of these hold:
    - this run replaced the binary;
    - `.prev` exists;
    - `wait_ready 20` fails,

    restore the binary and unit from `.prev`, `daemon-reload`, restart, run `wait_ready 20` again, print the journal tail and `error: upgrade failed; rolled back to the previous version`, and exit 1. If no `.prev` exists, die as today.
  - `install.sh --rollback`: must be the only option.
    - Swap the current and `.prev` binary and unit, `daemon-reload`, restart, then `wait_ready 20`.
    - Exit 0 when ready, 1 when not.
    - Touch nothing else (env, firewall, state).

- [ ] **Step 1: Write the failing sim scenario** `### rollback`. It runs through `remote` and uses the newest `/root/rustptt-server-vps-*/` bundle `B`. Place it before the firewall flood scenario.

1. Make `B2`, a copy of `B` with two changes:
   - its `rustptt-server` has one byte appended (`printf x >>`; still runnable);
   - its `rustptt-server.service` has the line `# b2` appended.

   Regenerate its `SHA256SUMS` with `sha256sum rustptt-server rustptt-ota-receive`, then run `B2/install.sh --server-password ci-test`.
   - check "prev kept on upgrade": `cmp .prev B/rustptt-server` and `cmp /etc/rustptt-server/rustptt-server.service.prev B/rustptt-server.service`
2. Run `install.sh --rollback`.
   - check "manual rollback restores previous": `cmp /usr/local/bin/rustptt-server B/rustptt-server`, `cmp .prev B2/rustptt-server`, service active, `udp_ping`
   - check "rollback restores the previous unit file": `cmp /etc/systemd/system/rustptt-server.service B/rustptt-server.service`, and `grep -q '# b2' /etc/rustptt-server/rustptt-server.service.prev`
3. Make `Bbad`, a copy of `B` with `rustptt-server` replaced by `/bin/false` and regenerated `SHA256SUMS`. Run `Bbad/install.sh --server-password ci-test` and capture its exit code `rc`.
   - check "failed upgrade exits non-zero and rolls back": `[ $rc -ne 0 ]`, `cmp /usr/local/bin/rustptt-server B/rustptt-server`, service active, `udp_ping`
4. Re-run `B/install.sh`, the same bundle twice.
   - check "same bundle does not overwrite .prev": `.prev` unchanged across the two runs

- [ ] **Step 2: Run the sim and confirm the scenario fails**

Run the deployment verification from Global Constraints.
Expected: `FAIL prev kept on upgrade` and the following rollback checks fail (no `.prev`, no `--rollback`).

- [ ] **Step 3: Implement in install.sh**

- Start the service with `systemctl restart --no-block rustptt-server.service`, then run `wait_ready 20`. The unit's `TimeoutStartSec=30` would otherwise block `restart` for longer.
- Parse `--rollback` before any other work.
- Keep `on_exit` behaviour for the stopped-service case.

- [ ] **Step 4: Run the sim and confirm it passes**

Run the deployment verification from Global Constraints.
Expected: exit 0, no `FAIL`. The earlier fresh-install and upgrade checks still pass.

- [ ] **Step 5: Update the docs.**
  - deploy/vps/README.md "On the VPS": the phone one-liner `/root/<bundle>/install.sh --rollback` (any bundle directory works; the script only swaps files).
  - deploy/vps/README.md: an older binary reads newer state because `State` has no `deny_unknown_fields`.
  - README.md upgrade paragraph: mention automatic rollback.

- [ ] **Step 6: Commit**

```bash
git add rust/rustptt-server/deploy/vps README.md
git commit -m "feat(rs-server): keep the previous binary and unit, roll back automatically when an upgrade is not ready in 20 s"
```

---

## Self-review notes

- **Coverage:** every ruling maps to a task (see the arrows in Scope rulings). The I2 target-list cap and the replaceable snapshot task are in Task 5, because the 2 MiB cap would otherwise turn those two inputs into disconnects of innocent clients.
- **Ordering:** Task 3 comes before 4 and 7 (`LogGate`); 5 before 6 (`OutQueue`, `spawn_writer`); 6 before 7 (`voice_dropped`); 8 before 13 (`Type=notify` readiness). The firewall flood scenario (Task 10) must remain the last sim scenario; Task 13 inserts `### rollback` before it.
- **Signature changes that ripple:**
  - `Server::register` gains `preauth` (Task 4; only `net.rs` calls it);
  - `Client::send_voice` returns `bool` (Task 6);
  - `Flow` gains `Authenticate` (Task 4; `net.rs` handles it).
