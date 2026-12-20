"""Command line: `up SITE` builds everything for a site and installs the server."""
import argparse
import logging
import os
import subprocess
import sys
import time
from pathlib import Path

from . import config, deploy, ota_mirror, providers, store, watch
from .cloud import CloudError, cloud_env
from .deploy import wait_ping
from .notify import Notifier

log = logging.getLogger("rustptt_guard")

LOCK_WAIT = 600  # seconds `up` / `redeploy` wait for the watch to finish its round on the site


def _busy(name):
    return SystemExit(f"{name}: 監控（或另一個指令）正在處理這個站點，一直沒有結束；請等它完成再試")


def up(cfg, secrets, data_dir, cloud, notifier, *, run=subprocess.run, http_get=deploy.http_get,
       ping=deploy.udp_ping, sleep=time.sleep, lock_wait=LOCK_WAIT):
    site = Path(data_dir) / cfg.name
    if not (site / "state-seed.json").exists():
        raise SystemExit(f"{site / 'state-seed.json'} is missing: put the server state seed there first, then run up again")
    if not secrets.server_password:
        raise config.ConfigError("RUSTPTT_SERVER_PASSWORD is not set")
    if store.is_paused(data_dir, cfg.name):
        raise SystemExit(f"{cfg.name} 已暫停：up 不會解除暫停，請先執行 resume {cfg.name} 再 up")
    with store.site_lock(data_dir, cfg.name, lock_wait) as held:
        if not held:
            raise _busy(cfg.name)
        _up(cfg, secrets, data_dir, cloud, notifier, run, http_get, ping, sleep)


UP_STEPS = 5


def _up(cfg, secrets, data_dir, cloud, notifier, run, http_get, ping, sleep):
    """Every step is reported on Telegram as it starts (or ends), and so is a failure, with the step it stopped at.
    The last message carries the address the radios connect to. Never the server password."""
    site = Path(data_dir) / cfg.name
    provision = providers.module(cfg)
    started = time.time()
    st = store.load(data_dir, cfg.name)
    at = [0]

    def save():
        store.save(data_dir, cfg.name, st)

    def progress(n, text):
        at[0] = n
        log.info("%s: up %d/%d %s", cfg.name, n, UP_STEPS, text)
        notifier.send(f"up-{cfg.name}-{n}", f"RustPTT {cfg.name} 建置 {n}/{UP_STEPS}：{text}", dedupe_s=0)

    try:
        progress(1, f"開始，{providers.label(cfg)} {cfg.region} / {cfg.zone}，伺服器 {cfg.server_version}")
        keys = provision.ensure_keys(data_dir, cfg.name)
        provision.ensure_base(cloud, cfg, st, sleep=sleep)
        provision.write_known_hosts(keys, st.eip_ip)
        save()
        provision.ensure_keypair(cloud, cfg, keys)
        progress(2, f"網路、防火牆、固定 IP 就緒：{st.eip_ip}")
        if provision.adopt_instance(cloud, cfg, st):
            provision.ensure_image(cloud, cfg, st)  # pin the image for later rebuilds (a no-op once pinned)
            save()
            made = "沿用現有機器"
        else:
            provision.create_with_token(cloud, cfg, st, keys, save)
            if st.billing == "payg":
                notifier.send(f"payg-{cfg.name}", f"RustPTT {cfg.name} 搶佔式都開不成（無庫存或不支援），改開按量付費 {st.instance_type}")
            made = "機器已開"
        progress(3, f"{made} {st.instance_id}，{st.instance_type}（{_billing(st.billing)}），綁定 IP、等開機")
        provision.bind_and_start(cloud, st, sleep=sleep)
        progress(4, "機器運行中，安裝伺服器、還原身分")
        bundle = deploy.fetch_bundle(cfg.server_version, cfg.arch, site / "bundles", http_get=http_get)
        cache = providers.cache(cfg, cloud)
        deploy.install(cfg, st, data_dir, bundle, secrets.server_password, import_seed=True, run=run, sleep=sleep,
                       cache=cache)
        if not wait_ping(ping, st.eip_ip, cfg.port, sleep):
            raise deploy.DeployError(f"installed, but no UDP ping answer from {st.eip_ip}:{cfg.port}")
        st.deployed_instance_id, st.create_nonce = st.instance_id, ""  # the next rebuild gets a fresh ClientToken
        save()
        apk = ota_mirror.restore_quietly(cfg, st, data_dir, run=run, cache=cache)
        deploy.prune_cache(cache, cfg, data_dir, st, run)
    except Exception as e:
        notifier.send(f"up-{cfg.name}-failed", f"RustPTT {cfg.name} 建置失敗（第 {at[0]}/{UP_STEPS} 步）："
                      f"{type(e).__name__}: {str(e)[:200]}", dedupe_s=0)
        raise
    notifier.send("up-done", f"RustPTT {cfg.name} 建置 {UP_STEPS}/{UP_STEPS} 完成 ✅\n"
                  f"對講機連線位址：{st.eip_ip}:{cfg.port}\n"
                  f"{st.instance_type}（{_billing(st.billing)}），{providers.label(cfg)}，耗時 {int(time.time() - started)} 秒"
                  + (f"\nAPK 已補回 {apk}" if apk else ""), dedupe_s=0)


def _billing(b):
    return {"spot": "搶佔式／競價", "payg": "按量付費"}.get(b, b or "-")


def redeploy(cfg, secrets, data_dir, *, run=subprocess.run, http_get=deploy.http_get, ping=deploy.udp_ping,
             sleep=time.sleep, lock_wait=LOCK_WAIT, cloud=None):
    """Install the configured version over the running server. The state stays as it is (no seed import)."""
    with store.site_lock(data_dir, cfg.name, lock_wait) as held:
        if not held:
            raise _busy(cfg.name)
        _redeploy(cfg, secrets, data_dir, run, http_get, ping, sleep, cloud)


def _redeploy(cfg, secrets, data_dir, run, http_get, ping, sleep, cloud=None):
    st = store.load(data_dir, cfg.name)
    provision = providers.module(cfg)
    if not st.eip_ip:
        raise SystemExit(f"{cfg.name}: no server yet, run up first")
    if st.instance_id != st.deployed_instance_id:
        raise SystemExit(f"{cfg.name}: 監控正在重建（實例 {st.instance_id} 還沒部署完），請等 watch 完成再 redeploy")
    if not secrets.server_password:
        raise config.ConfigError("RUSTPTT_SERVER_PASSWORD is not set")
    provision.write_known_hosts(provision.ensure_keys(data_dir, cfg.name), st.eip_ip)
    bundle = deploy.fetch_bundle(cfg.server_version, cfg.arch, Path(data_dir) / cfg.name / "bundles", http_get=http_get)
    deploy.install(cfg, st, data_dir, bundle, secrets.server_password, import_seed=False, run=run, sleep=sleep,
                   cache=providers.cache(cfg, cloud) if cloud else None)  # a new version lands in the cache too
    if not wait_ping(ping, st.eip_ip, cfg.port, sleep):
        raise deploy.DeployError(f"installed, but no UDP ping answer from {st.eip_ip}:{cfg.port}")


def status_line(cloud, cfg, st, data_dir) -> str:
    provision = providers.module(cfg)
    try:
        items = provision.list_instances(cloud, cfg)
        inst = provision.pick(items, st)["Status"] if items else "none"
        if len(items) > 1:
            inst += f"(+{len(items) - 1} extra)"
    except CloudError as e:
        inst = f"unknown({type(e).__name__})"
    paused = "paused" if store.is_paused(data_dir, cfg.name) else "active"
    return (f"{cfg.name}: {paused} instance={inst} eip={st.eip_ip or '-'} type={st.instance_type or '-'} "
            f"billing={st.billing or '-'} version={cfg.server_version}")


def main(argv=None):
    ap = argparse.ArgumentParser(prog="rustptt_guard")
    sub = ap.add_subparsers(dest="cmd", required=True)
    for cmd, h in (("up", "build the VPS and install the server"), ("pause", "stop the watch loop acting on a site"),
                   ("resume", "let the watch loop act on a site again"),
                   ("redeploy", "install the configured server version over the running one")):
        sub.add_parser(cmd, help=h).add_argument("site")
    sub.add_parser("watch", help="check every site every 30 seconds and rebuild what is missing")
    sub.add_parser("status", help="one line per site")
    a = ap.parse_args(argv)
    logging.basicConfig(level=logging.INFO, format="%(asctime)s %(levelname)s %(message)s")
    config_dir = os.environ.get("GUARD_CONFIG_DIR", "/config/sites")
    data_dir = os.environ.get("GUARD_DATA_DIR", "/data")
    try:
        if a.cmd in ("pause", "resume"):
            config.load_site(config_dir, a.site)  # refuse a typo
            store.set_paused(data_dir, a.site, a.cmd == "pause")
            print(f"{a.site}: {'paused' if a.cmd == 'pause' else 'resumed'}")
            return
        secrets = config.load_secrets(os.environ)
        if a.cmd == "watch":
            watch.run(config_dir, data_dir, env=os.environ)
            return
        if a.cmd == "status":
            for conf in sorted(Path(config_dir).glob("*.conf")):
                try:
                    cfg = config.load_site(config_dir, conf.stem)
                    print(status_line(providers.client(cfg, cloud_env(os.environ)), cfg, store.load(data_dir, cfg.name),
                                      data_dir))
                except config.ConfigError as e:
                    print(f"{conf.stem}: bad config: {e}")
            return
        cfg = config.load_site(config_dir, a.site)
        cloud = providers.client(cfg, cloud_env(os.environ))
        if a.cmd == "redeploy":
            redeploy(cfg, secrets, data_dir, cloud=cloud)
            return
        notifier = Notifier(secrets.telegram_token, secrets.telegram_chat_id, data_dir)
        up(cfg, secrets, data_dir, cloud, notifier)
    except (config.ConfigError, deploy.DeployError, CloudError, TimeoutError) as e:
        sys.exit(f"error: {e}")


if __name__ == "__main__":
    main()
