"""Create (or reuse, found by tag) the cloud resources, the instance, and bind everything to it."""
import base64
import json
import logging
import subprocess
import time
from dataclasses import dataclass
from pathlib import Path

from .cloud import CloudError, NoStock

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


def ensure_base(cloud, cfg, st) -> bool:
    """VPC, vSwitch, security group + rules, data disk, EIP. Returns True if the disk is new."""
    t = tag(cfg)
    name = f"rustptt-{cfg.name}"
    vpc = _first(cloud, "vpc", "DescribeVpcs", "Vpcs", "Vpc", **t)
    st.vpc_id = vpc["VpcId"] if vpc else cloud.call("vpc", "CreateVpc", CidrBlock="172.16.0.0/16", VpcName=name, **t)["VpcId"]
    vsw = _first(cloud, "vpc", "DescribeVSwitches", "VSwitches", "VSwitch", VpcId=st.vpc_id, ZoneId=cfg.zone)
    st.vswitch_id = vsw["VSwitchId"] if vsw else cloud.call(
        "vpc", "CreateVSwitch", VpcId=st.vpc_id, ZoneId=cfg.zone, CidrBlock="172.16.0.0/24", VSwitchName=name, **t)["VSwitchId"]
    sg = _first(cloud, "ecs", "DescribeSecurityGroups", "SecurityGroups", "SecurityGroup", **t)
    st.sg_id = sg["SecurityGroupId"] if sg else cloud.call(
        "ecs", "CreateSecurityGroup", VpcId=st.vpc_id, SecurityGroupName=name, **t)["SecurityGroupId"]
    for proto, port in (("tcp", cfg.port), ("udp", cfg.port), ("tcp", 22)):
        try:  # re-running after a crash must not duplicate rules
            cloud.call("ecs", "AuthorizeSecurityGroup", SecurityGroupId=st.sg_id, IpProtocol=proto,
                       PortRange=f"{port}/{port}", SourceCidrIp="0.0.0.0/0")
        except CloudError as e:
            if "Duplicate" not in e.code:
                raise
    disk = _first(cloud, "ecs", "DescribeDisks", "Disks", "Disk", **t)
    new_disk = disk is None
    st.disk_id = disk["DiskId"] if disk else cloud.call(
        "ecs", "CreateDisk", ZoneId=cfg.zone, Size=cfg.disk_size_gb, DiskCategory=cfg.disk_category,
        DiskName=name, **t)["DiskId"]
    eip = _first(cloud, "vpc", "DescribeEipAddresses", "EipAddresses", "EipAddress", **t)
    if eip:
        st.eip_id, st.eip_ip = eip["AllocationId"], eip["IpAddress"]
    else:
        r = cloud.call("vpc", "AllocateEipAddress", Bandwidth=cfg.eip_bandwidth_mbps,
                       InternetChargeType="PayByTraffic", Name=name, **t)
        st.eip_id, st.eip_ip = r["AllocationId"], r["EipAddress"]
    return new_disk


@dataclass
class Keys:
    host_pub: str
    deploy_pub: str
    host_key: Path
    deploy_key: Path
    known_hosts: Path


def _keygen(path: Path, comment):
    if not path.exists():
        subprocess.run(["ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-C", comment, "-f", str(path)],
                       check=True, capture_output=True)
    path.chmod(0o600)
    return " ".join(path.with_name(path.name + ".pub").read_text().split()[:2])  # drop the comment


def ensure_keys(data_dir, name) -> Keys:
    d = Path(data_dir) / name
    d.mkdir(parents=True, exist_ok=True)
    host, deploy = d / "host_ed25519_key", d / "deploy_ed25519_key"
    return Keys(_keygen(host, f"rustptt-host-{name}"), _keygen(deploy, f"rustptt-guard-{name}"),
                host, deploy, d / "known_hosts")


def write_known_hosts(keys: Keys, ip):
    keys.known_hosts.write_text(f"{ip} {keys.host_pub}\n")


def user_data(keys: Keys, cfg) -> str:
    private = "".join("    " + ln + "\n" for ln in keys.host_key.read_text().strip().splitlines())
    authorized = "".join(f"  - {k}\n" for k in [keys.deploy_pub] + cfg.authorized_keys)
    return ("#cloud-config\n"
            "ssh_deletekeys: true\n"
            "ssh_genkeytypes: []\n"
            "ssh_keys:\n"
            "  ed25519_private: |\n" + private +
            f"  ed25519_public: {keys.host_pub}\n"
            "ssh_authorized_keys:\n" + authorized)


def adopt_instance(cloud, cfg, st) -> bool:
    """Use the site's existing instance, if any (found by tag)."""
    inst = _first(cloud, "ecs", "DescribeInstances", "Instances", "Instance", **tag(cfg))
    if inst:
        st.instance_id, st.instance_type = inst["InstanceId"], inst.get("InstanceType", st.instance_type)
        st.billing = "spot" if inst.get("SpotStrategy", "NoSpot") != "NoSpot" else "payg"
    return inst is not None


def create_instance(cloud, cfg, st, user_data) -> None:
    key_name = f"rustptt-guard-{cfg.name}"
    if not _first(cloud, "ecs", "DescribeKeyPairs", "KeyPairs", "KeyPair", KeyPairName=key_name):
        # the deploy key is the first authorized key in the user-data
        pub = [ln for ln in user_data.splitlines() if ln.startswith("  - ssh-")][0][4:]
        cloud.call("ecs", "ImportKeyPair", KeyPairName=key_name, PublicKeyBody=pub)
    image = cfg.image_id
    if not image:
        imgs = _items(cloud.call("ecs", "DescribeImages", ImageName=cfg.image_name_pattern, ImageOwnerAlias="system"),
                      "Images", "Image")
        if not imgs:
            raise CloudError("NoImage", cfg.image_name_pattern)
        image = max(imgs, key=lambda i: i.get("CreationTime", ""))["ImageId"]
    common = dict(ImageId=image, SecurityGroupId=st.sg_id, VSwitchId=st.vswitch_id, KeyPairName=key_name,
                  InstanceName=f"rustptt-{cfg.name}", InternetMaxBandwidthOut=0,
                  UserData=base64.b64encode(user_data.encode()).decode(), **tag(cfg))
    spot = dict(SpotStrategy="SpotAsPriceGo", SpotInterruptionBehavior="Terminate")
    plans = [(t, "spot", spot) for t in cfg.spot_types] + [(t, "payg", dict(SpotStrategy="NoSpot")) for t in cfg.payg_types]
    last = NoStock("NoStock", "no instance type configured")
    for itype, billing, extra in plans:
        try:
            r = cloud.call("ecs", "CreateInstance", InstanceType=itype, **extra, **common)
        except NoStock as e:
            log.info("no stock for %s (%s)", itype, billing)
            last = e
            continue
        st.instance_id, st.instance_type, st.billing = r["InstanceId"], itype, billing
        return
    raise last


def _instance(cloud, st):
    return _first(cloud, "ecs", "DescribeInstances", "Instances", "Instance", InstanceIds=json.dumps([st.instance_id]))


def attach_and_start(cloud, st, sleep=time.sleep) -> None:
    wait_for(lambda: (_instance(cloud, st) or {}).get("Status") in ("Stopped", "Running"), "instance ready", sleep=sleep)
    disk = _first(cloud, "ecs", "DescribeDisks", "Disks", "Disk", DiskIds=json.dumps([st.disk_id]))
    if disk.get("InstanceId") != st.instance_id:
        if disk.get("InstanceId"):
            cloud.call("ecs", "DetachDisk", DiskId=st.disk_id, InstanceId=disk["InstanceId"])
            wait_for(lambda: not _first(cloud, "ecs", "DescribeDisks", "Disks", "Disk",
                                        DiskIds=json.dumps([st.disk_id]))["InstanceId"], "disk detached", sleep=sleep)
        cloud.call("ecs", "AttachDisk", DiskId=st.disk_id, InstanceId=st.instance_id, DeleteWithInstance=False)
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
