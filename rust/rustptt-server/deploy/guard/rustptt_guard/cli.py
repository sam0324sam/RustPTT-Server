"""Command line: `up SITE` builds everything for a site and installs the server."""
import argparse
import logging
import os
import subprocess
import sys
import time
from pathlib import Path

from . import config, deploy, provision, store
from .cloud import Aliyun, CloudError
from .notify import Notifier

log = logging.getLogger("rustptt_guard")


def up(cfg, secrets, data_dir, cloud, notifier, *, run=subprocess.run, http_get=deploy.http_get,
       ping=deploy.udp_ping, sleep=time.sleep):
    site = Path(data_dir) / cfg.name
    if not (site / "state-seed.json").exists():
        raise SystemExit(f"{site / 'state-seed.json'} is missing: put the server state seed there first, then run up again")
    if not secrets.server_password:
        raise config.ConfigError("RUSTPTT_SERVER_PASSWORD is not set")
    started = time.time()
    st = store.load(data_dir, cfg.name)
    keys = provision.ensure_keys(data_dir, cfg.name)
    provision.ensure_base(cloud, cfg, st, sleep=sleep)
    provision.write_known_hosts(keys, st.eip_ip)
    store.save(data_dir, cfg.name, st)
    provision.ensure_keypair(cloud, cfg, keys)
    if not provision.adopt_instance(cloud, cfg, st):
        provision.create_instance(cloud, cfg, st, provision.user_data(keys, cfg))
        store.save(data_dir, cfg.name, st)
    provision.attach_and_start(cloud, st, sleep=sleep)
    bundle = deploy.fetch_bundle(cfg.server_version, cfg.arch, site / "bundles", http_get=http_get)
    deploy.install(cfg, st, data_dir, bundle, secrets.server_password, format_new_disk=st.disk_needs_format,
                   import_seed=True, run=run, sleep=sleep)
    st.disk_needs_format = False  # only after a good install: a crash before this must still format on the rerun
    store.save(data_dir, cfg.name, st)
    if not wait_ping(ping, st.eip_ip, cfg.port, sleep):
        raise deploy.DeployError(f"installed, but no UDP ping answer from {st.eip_ip}:{cfg.port}")
    st.deployed_instance_id = st.instance_id
    store.save(data_dir, cfg.name, st)
    notifier.send("up-done", f"RustPTT {cfg.name} 建置完成: {st.eip_ip}, {st.instance_type} ({st.billing}), "
                  f"{int(time.time() - started)} 秒", dedupe_s=0)


def wait_ping(ping, host, port, sleep, tries=30):
    for _ in range(tries):
        if ping(host, port):
            return True
        sleep(2)
    return False


def main(argv=None):
    ap = argparse.ArgumentParser(prog="rustptt_guard")
    sub = ap.add_subparsers(dest="cmd", required=True)
    sub.add_parser("up", help="build the VPS and install the server").add_argument("site")
    a = ap.parse_args(argv)
    logging.basicConfig(level=logging.INFO, format="%(asctime)s %(levelname)s %(message)s")
    config_dir = os.environ.get("GUARD_CONFIG_DIR", "/config/sites")
    data_dir = os.environ.get("GUARD_DATA_DIR", "/data")
    try:
        cfg = config.load_site(config_dir, a.site)
        secrets = config.load_secrets(os.environ)
        # the aliyun CLI only needs its own credentials, not the server password or the Telegram token
        env = {k: v for k, v in os.environ.items() if k != "RUSTPTT_SERVER_PASSWORD" and not k.startswith("TELEGRAM_")}
        cloud = Aliyun(cfg.region, env)
        notifier = Notifier(secrets.telegram_token, secrets.telegram_chat_id, data_dir)
        up(cfg, secrets, data_dir, cloud, notifier)
    except (config.ConfigError, deploy.DeployError, CloudError, TimeoutError) as e:
        sys.exit(f"error: {e}")


if __name__ == "__main__":
    main()
