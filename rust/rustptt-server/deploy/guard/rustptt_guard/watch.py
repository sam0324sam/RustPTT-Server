"""The watch loop: every round, compare the cloud with what should be there and fix the difference."""
import logging
import subprocess
import time
from pathlib import Path

from . import config, deploy, ota_mirror, providers, store
from .cloud import AuthError, CloudError, Throttled, Transient, cloud_env
from .notify import Notifier

log = logging.getLogger("rustptt_guard")


def step(cloud, cfg, st, secrets, notifier, data_dir, *, clock=time.time, sleep=time.sleep,
         run=subprocess.run, http_get=deploy.http_get, ping=deploy.udp_ping) -> str:
    """One round for one site. Returns what it did: skip-paused, not-set-up, busy, api-error, wait, missing-1,
    created, started, deployed, ok or failed."""
    name = cfg.name

    def paused():
        return store.is_paused(data_dir, name)

    def save():
        store.save(data_dir, name, st)

    def api_error(e):
        log.warning("%s: cloud API error, taking no action: %s", name, e)
        if isinstance(e, AuthError):
            notifier.send(f"auth-{name}", f"RustPTT {name} {providers.label(cfg)}認證錯誤: {e.code}")
        return "api-error"

    if paused():
        return "skip-paused"
    if not st.deployed_instance_id:  # `up` owns the first build (and lost state): the watch only rebuilds
        return "not-set-up"
    with store.site_lock(data_dir, name) as held:
        if not held:  # `up` or `redeploy` is working on this site: leave it to them this round
            return "busy"
        store.reload(data_dir, name, st)  # what they wrote is the truth now
        if not st.deployed_instance_id:
            return "not-set-up"
        return _reconcile(cloud, cfg, st, notifier, data_dir, clock, sleep, run, http_get, ping, secrets,
                          paused, save, api_error)


def _reconcile(cloud, cfg, st, notifier, data_dir, clock, sleep, run, http_get, ping, secrets, paused, save,
               api_error):
    name = cfg.name
    provision = providers.module(cfg)
    try:
        items = provision.list_instances(cloud, cfg)
    except CloudError as e:  # whatever went wrong, a failed look is not proof that the instance is gone
        return api_error(e)
    try:
        if not items:
            st.missing_streak += 1
            save()
            if st.missing_streak < 2:
                notifier.send(f"missing-{name}", f"RustPTT {name} 的 VPS 不見了，再確認一次")
                return "missing-1"
            return _create(cloud, cfg, st, notifier, data_dir, clock, sleep, paused, save)
        inst = provision.pick(items, st)
        st.missing_streak, st.create_nonce = 0, ""
        provision.adopt(st, inst)
        save()
        if len(items) > 1:
            extra = ", ".join(i["InstanceId"] for i in items if i is not inst)
            notifier.send(f"dup-{name}", f"RustPTT {name} 有多台帶標籤的實例，使用 {inst['InstanceId']}，"
                          f"多出來的請手動處理: {extra}")
        status = inst.get("Status")
        if status not in ("Running", "Stopped"):  # Pending, Starting, Stopping...: let it settle
            return "wait"
        if status == "Running" and st.instance_id == st.deployed_instance_id:
            if cfg.ota_source:
                cache = []  # made at most once, and only when there is an APK to send

                def get_cache():
                    if not cache:
                        cache.append(providers.cache(cfg, cloud))
                    return cache[0]
                if ota_mirror.follow_quietly(cfg, st, data_dir, run=run, clock=clock, cache=get_cache) == "updated":
                    notifier.send(f"apk-{name}-{ota_mirror.describe(data_dir, name)}",
                                  f"RustPTT {name} 已提供新版 APK {ota_mirror.describe(data_dir, name)}，"
                                  f"對講機可按「立即檢查更新」", dedupe_s=0)
                    deploy.prune_cache(get_cache(), cfg, data_dir, st, run)
            ota_mirror.mirror_quietly(cfg, st, data_dir, run=run, clock=clock)
            return "ok"
        if not st.eip_id or not st.eip_ip:  # state lost: the tags find everything again
            provision.ensure_base(cloud, cfg, st, sleep=sleep)
            save()
            if paused():
                return "skip-paused"
        provision.bind_and_start(cloud, st, sleep=sleep)  # idempotent: binds the EIP if needed, starts if stopped
        if paused():
            return "skip-paused"
        if st.instance_id == st.deployed_instance_id:  # restarted, and the server on it is already installed
            return "started"
        return _deploy(cloud, cfg, st, secrets, notifier, data_dir, clock, sleep, run, http_get, ping, save)
    except (AuthError, Throttled, Transient) as e:
        return api_error(e)
    except Exception as e:  # NoStock, DeployError, TimeoutError...: say so, and try again next round
        log.warning("%s: step failed: %s: %s", name, type(e).__name__, e)
        notifier.send(f"failed-{name}", f"RustPTT {name} 重建失敗: {type(e).__name__}: {str(e)[:200]}")
        return "failed"


def _create(cloud, cfg, st, notifier, data_dir, clock, sleep, paused, save):
    provision = providers.module(cfg)
    keys = provision.ensure_keys(data_dir, cfg.name)
    st.rebuild_started = st.rebuild_started or clock()
    provision.ensure_base(cloud, cfg, st, sleep=sleep)
    save()
    if paused():
        return "skip-paused"
    provision.ensure_keypair(cloud, cfg, keys)
    if paused():
        return "skip-paused"
    # whatever happens to this call (timeout, crash), the next attempt must be re-earned by two fresh empty
    # answers, and a repeated call carries the same ClientToken so the service returns the instance it made
    st.missing_streak = 0
    notifier.send(f"rebuild-start-{cfg.name}", f"RustPTT {cfg.name} 重建 1/3：確定不見了，開新機器中（固定 IP {st.eip_ip} 不變）")
    provision.create_with_token(cloud, cfg, st, keys, save)
    if st.billing == "payg":
        notifier.send(f"payg-{cfg.name}", f"RustPTT {cfg.name} 搶佔式都開不成（無庫存或不支援），改開按量付費 {st.instance_type}")
    notifier.send(f"rebuild-created-{st.instance_id}", f"RustPTT {cfg.name} 重建 2/3：機器已開 {st.instance_id}，"
                  f"{st.instance_type}（{st.billing}），接著綁 IP、安裝伺服器", dedupe_s=0)
    return "created"


def _deploy(cloud, cfg, st, secrets, notifier, data_dir, clock, sleep, run, http_get, ping, save):
    provision = providers.module(cfg)
    site = Path(data_dir) / cfg.name
    provision.write_known_hosts(provision.ensure_keys(data_dir, cfg.name), st.eip_ip)
    bundle = deploy.fetch_bundle(cfg.server_version, cfg.arch, site / "bundles", http_get=http_get)
    cache = providers.cache(cfg, cloud)
    deploy.install(cfg, st, data_dir, bundle, secrets.server_password, import_seed=True, run=run, sleep=sleep,
                   cache=cache)
    if not deploy.wait_ping(ping, st.eip_ip, cfg.port, sleep):
        raise deploy.DeployError(f"installed, but no UDP ping answer from {st.eip_ip}:{cfg.port}")
    st.deployed_instance_id = st.instance_id
    took = f", 耗時 {int(clock() - st.rebuild_started)} 秒" if st.rebuild_started else ""
    st.rebuild_started = 0.0
    save()
    apk = ota_mirror.restore_quietly(cfg, st, data_dir, run=run, cache=cache)
    deploy.prune_cache(cache, cfg, data_dir, st, run)
    notifier.send(f"rebuilt-{cfg.name}", f"RustPTT {cfg.name} 重建 3/3 重建成功 ✅\n"
                  f"對講機連線位址：{st.eip_ip}:{cfg.port}\n{st.instance_type} ({st.billing}){took}"
                  + (f"\nAPK 已補回 {apk}" if apk else ""), dedupe_s=0)
    return "deployed"


INTERVAL = 30  # seconds between rounds: how long a dead server can go unnoticed
FAST_INTERVAL = 10  # ...and while a rebuild is under way (confirming a miss, a new machine booting)
FAST = ("missing-1", "created", "wait")


def run(config_dir, data_dir, *, interval=INTERVAL, fast_interval=FAST_INTERVAL, clock=time.time, sleep=time.sleep,
        env=None, notifier=None, cloud_factory=None, step_fn=step):
    """Loop forever over every site in config_dir. One site failing never stops the others. A round that
    left a rebuild half way comes back after fast_interval: the whole outage should stay within minutes."""
    secrets = config.load_secrets(env if env is not None else {})
    if not secrets.server_password:
        raise config.ConfigError("RUSTPTT_SERVER_PASSWORD is not set")
    notifier = notifier or Notifier(secrets.telegram_token, secrets.telegram_chat_id, data_dir)
    while True:
        hurry = False
        for conf in sorted(Path(config_dir).glob("*.conf")):
            name = conf.stem
            try:
                cfg = config.load_site(config_dir, name)
                st = store.load(data_dir, name)
                cloud = (cloud_factory(cfg.region, cloud_env(env)) if cloud_factory
                         else providers.client(cfg, cloud_env(env)))
                hurry = step_fn(cloud, cfg, st, secrets, notifier, data_dir, clock=clock) in FAST or hurry
            except Exception as e:
                log.exception("%s: watch round failed", name)
                notifier.send(f"error-{name}", f"RustPTT {name} 監控出錯: {type(e).__name__}: {str(e)[:200]}")
        Path(data_dir).mkdir(parents=True, exist_ok=True)
        (Path(data_dir) / "heartbeat").write_text(str(int(clock())))
        sleep(fast_interval if hurry else interval)
