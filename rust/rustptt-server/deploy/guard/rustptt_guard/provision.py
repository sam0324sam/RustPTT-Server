"""Create (or reuse, found by tag) the cloud resources, the instance, and bind everything to it."""
import base64
import fnmatch
import hashlib
import json
import logging
import os
import subprocess
import tempfile
import time
import uuid
from dataclasses import dataclass
from pathlib import Path

from .cloud import CloudError, NoStock, Transient

log = logging.getLogger("rustptt_guard")


def tag(cfg):
    return {"Tag.1.Key": "rustptt-site", "Tag.1.Value": cfg.name}


def wait_for(check, what, timeout=300, step=5, sleep=time.sleep):
    """Poll check() until it returns something truthy; raise after `timeout` seconds."""
    for _ in range(timeout // step + 1):
        v = check()
        if v:
            return v
        sleep(step)
    raise TimeoutError(f"gave up waiting for {what}")


def _items(r, outer, inner):
    return r.get(outer, {}).get(inner, [])


def _first(cloud, product, action, outer, inner, **params):
    items = _items(cloud.call(product, action, **params), outer, inner)
    return items[0] if items else None


def _status(cloud, product, action, outer, inner, want="Available", **params):
    item = _first(cloud, product, action, outer, inner, **params)
    return bool(item) and item.get("Status") == want


def ensure_base(cloud, cfg, st, sleep=time.sleep) -> None:
    """VPC, vSwitch, security group + rules, EIP."""
    t = tag(cfg)
    name = f"rustptt-{cfg.name}"
    vpc = _first(cloud, "vpc", "DescribeVpcs", "Vpcs", "Vpc", **t)
    st.vpc_id = vpc["VpcId"] if vpc else cloud.call("vpc", "CreateVpc", CidrBlock="172.16.0.0/16", VpcName=name, **t)["VpcId"]
    wait_for(lambda: _status(cloud, "vpc", "DescribeVpcs", "Vpcs", "Vpc", VpcId=st.vpc_id), "VPC available", sleep=sleep)
    vsw = _first(cloud, "vpc", "DescribeVSwitches", "VSwitches", "VSwitch", VpcId=st.vpc_id, ZoneId=cfg.zone)
    if vsw:
        st.vswitch_id = vsw["VSwitchId"]
    else:  # a site moved to another zone keeps its old vSwitch: the new one needs a range of its own
        used = {v.get("CidrBlock") for v in _items(cloud.call("vpc", "DescribeVSwitches", VpcId=st.vpc_id, PageSize=50),
                                                    "VSwitches", "VSwitch")}
        cidr = next(c for c in (f"172.16.{n}.0/24" for n in range(256)) if c not in used)
        st.vswitch_id = cloud.call("vpc", "CreateVSwitch", VpcId=st.vpc_id, ZoneId=cfg.zone, CidrBlock=cidr,
                                   VSwitchName=name, **t)["VSwitchId"]
    wait_for(lambda: _status(cloud, "vpc", "DescribeVSwitches", "VSwitches", "VSwitch", VSwitchId=st.vswitch_id),
             "vSwitch available", sleep=sleep)
    sg = _first(cloud, "ecs", "DescribeSecurityGroups", "SecurityGroups", "SecurityGroup", **t)
    st.sg_id = sg["SecurityGroupId"] if sg else cloud.call(
        "ecs", "CreateSecurityGroup", VpcId=st.vpc_id, SecurityGroupName=name, **t)["SecurityGroupId"]
    rules = {}  # an existing identical rule is a no-op for the service, so this is safe to repeat
    for n, (proto, port) in enumerate((("tcp", cfg.port), ("udp", cfg.port), ("tcp", 22)), 1):
        rules.update({f"Permissions.{n}.Policy": "accept", f"Permissions.{n}.IpProtocol": proto,
                      f"Permissions.{n}.PortRange": f"{port}/{port}", f"Permissions.{n}.SourceCidrIp": "0.0.0.0/0"})
    cloud.call("ecs", "AuthorizeSecurityGroup", SecurityGroupId=st.sg_id, **rules)
    eip = _first(cloud, "vpc", "DescribeEipAddresses", "EipAddresses", "EipAddress", **t)
    if eip:
        st.eip_id, st.eip_ip = eip["AllocationId"], eip["IpAddress"]
    else:
        r = cloud.call("vpc", "AllocateEipAddress", Bandwidth=cfg.eip_bandwidth_mbps,
                       InternetChargeType="PayByTraffic", Name=name, **t)
        st.eip_id, st.eip_ip = r["AllocationId"], r["EipAddress"]


@dataclass
class Keys:
    host_pub: str
    deploy_pub: str
    host_key: Path
    deploy_key: Path
    known_hosts: Path


def _keygen(path: Path, comment, kind=("ed25519",)):
    if not path.exists():
        subprocess.run(["ssh-keygen", "-q", "-t", *kind, "-N", "", "-C", comment, "-f", str(path)],
                       check=True, capture_output=True)
    path.chmod(0o600)
    return " ".join(path.with_name(path.name + ".pub").read_text().split()[:2])  # drop the comment


def ensure_keys(data_dir, name) -> Keys:
    d = Path(data_dir) / name
    d.mkdir(parents=True, exist_ok=True)
    host, deploy = d / "host_ed25519_key", d / "deploy_ed25519_key"
    return Keys(_keygen(host, f"rustptt-host-{name}"), _keygen(deploy, f"rustptt-guard-{name}", ("rsa", "-b", "3072")),
                host, deploy, d / "known_hosts")


def write_known_hosts(keys: Keys, ip):
    keys.known_hosts.write_text(f"{ip} {keys.host_pub}\n")


def user_data(keys: Keys, cfg) -> str:
    private = "".join("    " + ln + "\n" for ln in keys.host_key.read_text().strip().splitlines())
    authorized = "".join(f"  - {json.dumps(k)}\n" for k in [keys.deploy_pub] + cfg.authorized_keys)  # JSON strings are YAML
    return ("#cloud-config\n"
            "ssh_deletekeys: true\n"
            "ssh_genkeytypes: []\n"
            "ssh_keys:\n"
            "  ed25519_private: |\n" + private +
            f"  ed25519_public: {keys.host_pub}\n"
            "ssh_authorized_keys:\n" + authorized)


def list_instances(cloud, cfg) -> list:
    """The site's tagged instances. Each has InstanceId, Status (Running, Stopped, Pending...), CreationTime,
    InstanceType and SpotStrategy: the shape every provider hands to pick() / adopt() and the watch."""
    r = cloud.call("ecs", "DescribeInstances", **tag(cfg))
    if "Instances" not in r:  # only an explicit empty list counts as "gone"
        raise Transient("NoInstances", "DescribeInstances answered without an Instances list")
    return r["Instances"].get("Instance", [])


def adopt_instance(cloud, cfg, st) -> bool:
    """Use the site's existing instance, if any (found by tag; picked the same way as the watch does)."""
    items = list_instances(cloud, cfg)
    if items:
        adopt(st, pick(items, st))
    return bool(items)


def pick(items, st):
    """The site's instance among the tagged ones: the one we already know, else the newest."""
    known = [i for i in items if i["InstanceId"] == st.instance_id]
    return known[0] if known else max(items, key=lambda i: (i.get("CreationTime", ""), i["InstanceId"]))


def adopt(st, inst) -> None:
    st.instance_id, st.instance_type = inst["InstanceId"], inst.get("InstanceType", st.instance_type)
    st.billing = "spot" if inst.get("SpotStrategy", "NoSpot") != "NoSpot" else "payg"


def keypair_name(cfg):
    return f"rustptt-guard-{cfg.name}"


def ensure_keypair(cloud, cfg, keys: Keys) -> None:
    """Import the (RSA) deploy public key as the instance key pair; ImportKeyPair rejects ed25519."""
    if not _first(cloud, "ecs", "DescribeKeyPairs", "KeyPairs", "KeyPair", KeyPairName=keypair_name(cfg)):
        cloud.call("ecs", "ImportKeyPair", KeyPairName=keypair_name(cfg), PublicKeyBody=keys.deploy_pub)


_ARCH = {"x86_64": "x86_64", "aarch64": "arm64"}


def find_image(cloud, cfg) -> str:
    """Newest system image whose name matches cfg.image_name_pattern (matched here, not by the server)."""
    found, page = [], 1
    while True:
        r = cloud.call("ecs", "DescribeImages", ImageOwnerAlias="system", OSType="linux",
                       Architecture=_ARCH.get(cfg.arch, cfg.arch), PageSize=100, PageNumber=page)
        found += _items(r, "Images", "Image")
        if page * 100 >= r.get("TotalCount", 0) or not _items(r, "Images", "Image"):
            break
        page += 1
    ok = [i for i in found if fnmatch.fnmatchcase(i.get("ImageName", ""), cfg.image_name_pattern)
          or fnmatch.fnmatchcase(i.get("ImageId", ""), cfg.image_name_pattern)]
    if not ok:
        raise CloudError("NoImage", cfg.image_name_pattern)
    return max(ok, key=lambda i: i.get("CreationTime", ""))["ImageId"]


def ensure_image(cloud, cfg, st, fresh=False) -> str:
    """The image to create from: the configured id, else the one resolved once and pinned in the state, so a
    rebuild months later does not pick up a newer image that merely matches the pattern."""
    if cfg.image_id:
        return cfg.image_id
    if fresh or not st.image_id:
        st.image_id = find_image(cloud, cfg)
    return st.image_id


def _image_gone(e) -> bool:
    return e.code.startswith("InvalidImageId") or e.code == "IncorrectImageStatus"


def _not_this_type(e) -> bool:
    """Errors that say this type/zone/disk/image combination cannot be had, so nothing was created."""
    return (isinstance(e, NoStock) or _image_gone(e) or e.code in ("CategoryNotSupported", "Zone.NotOnSale")
            or e.code.startswith(("InvalidInstanceType.", "InvalidSystemDiskCategory.", "InvalidSpotParam.",
                                  "InvalidResourceType.")))


def create_instance(cloud, cfg, st, keys: Keys, nonce="") -> None:
    """Try each spot type, then each payg type. Only an error that says this type cannot be had (no stock, not
    sold in the zone, disk category, spot parameters, image gone) moves on to the next one. Every other error stops
    at once: after a timeout or a 5xx the instance may exist, and the next type would carry another ClientToken.
    disk_category may list several categories: a type that refuses one (economy ecs.e-* want cloud_essd_entry,
    t5 wants cloud_efficiency) tries the next before the next type."""
    image = ensure_image(cloud, cfg, st)
    spot = dict(SpotStrategy="SpotAsPriceGo", SpotInterruptionBehavior="Terminate")
    disks = cfg.disk_category.split()
    types = [(t, "spot", spot) for t in cfg.spot_types] + [(t, "payg", dict(SpotStrategy="NoSpot")) for t in cfg.payg_types]
    plans = [(t, b, x, d) for t, b, x in types for d in disks]
    last = NoStock("NoStock", "no instance type configured")
    may_repin = not cfg.image_id
    # UserData holds the host private key: hand it to the CLI in a 0600 file, never on the command line
    fd, ud_file = tempfile.mkstemp(prefix="user-data-", dir=keys.host_key.parent)
    try:
        with os.fdopen(fd, "w") as f:
            f.write(base64.b64encode(user_data(keys, cfg).encode()).decode())
        skip = None
        for itype, billing, extra, disk in plans:
            if (itype, billing) == skip:
                continue  # this type is out for a reason other than its disk
            for _ in range(2):  # a second go only after the pinned image turned out to be gone
                # same nonce, same plan -> same ClientToken: a repeated call returns the instance it already made
                plan = f"{cfg.name}|{nonce}|{itype}|{billing}|{image}" + (f"|{disk}" if len(disks) > 1 else "")
                token = hashlib.sha1(plan.encode()).hexdigest() if nonce else None
                try:
                    r = cloud.call("ecs", "CreateInstance", InstanceType=itype, ZoneId=cfg.zone, ImageId=image,
                                   SecurityGroupId=st.sg_id, VSwitchId=st.vswitch_id, KeyPairName=keypair_name(cfg),
                                   InstanceName=f"rustptt-{cfg.name}", InternetMaxBandwidthOut=0, **extra,
                                   **{"SystemDisk.Category": disk, "SystemDisk.Size": cfg.system_disk_gb},
                                   **tag(cfg), **({"ClientToken": token} if token else {}), files={"UserData": ud_file})
                except CloudError as e:
                    if not _not_this_type(e):
                        raise
                    last = e
                    if may_repin and _image_gone(e):
                        may_repin = False
                        old, image = image, ensure_image(cloud, cfg, st, fresh=True)
                        log.info("image %s is gone (%s), now using %s", old, e.code, image)
                        if image != old:
                            continue
                    if not e.code.startswith("InvalidSystemDiskCategory."):
                        skip = (itype, billing)
                    log.info("%s (%s, %s) failed: %s, trying the next", itype, billing, disk, e.code)
                    break
                st.instance_id, st.instance_type, st.billing = r["InstanceId"], itype, billing
                return
    finally:
        os.unlink(ud_file)
    raise last


def create_with_token(cloud, cfg, st, keys: Keys, save) -> None:
    """create_instance with a nonce saved before the call: if the call times out or the process dies, the next
    attempt carries the same ClientToken and the service returns the instance it already made."""
    st.create_nonce = st.create_nonce or uuid.uuid4().hex
    ensure_image(cloud, cfg, st)
    save()
    try:
        create_instance(cloud, cfg, st, keys, nonce=st.create_nonce)
    finally:
        save()  # also keeps an image re-resolved during a failed attempt


def _instance(cloud, st):
    return _first(cloud, "ecs", "DescribeInstances", "Instances", "Instance", InstanceIds=json.dumps([st.instance_id]))


def bind_and_start(cloud, st, sleep=time.sleep) -> None:
    wait_for(lambda: (_instance(cloud, st) or {}).get("Status") in ("Stopped", "Running"), "instance ready", sleep=sleep)
    eip = _first(cloud, "vpc", "DescribeEipAddresses", "EipAddresses", "EipAddress", AllocationId=st.eip_id)
    if eip.get("InstanceId") != st.instance_id:
        if eip.get("InstanceId"):
            cloud.call("vpc", "UnassociateEipAddress", AllocationId=st.eip_id, InstanceId=eip["InstanceId"],
                       InstanceType="EcsInstance")
            wait_for(lambda: not _first(cloud, "vpc", "DescribeEipAddresses", "EipAddresses", "EipAddress",
                                        AllocationId=st.eip_id)["InstanceId"], "EIP released", sleep=sleep)
        cloud.call("vpc", "AssociateEipAddress", AllocationId=st.eip_id, InstanceId=st.instance_id,
                   InstanceType="EcsInstance")
    if _instance(cloud, st)["Status"] != "Running":
        cloud.call("ecs", "StartInstance", InstanceId=st.instance_id)
    wait_for(lambda: _instance(cloud, st)["Status"] == "Running", "instance running", sleep=sleep)
