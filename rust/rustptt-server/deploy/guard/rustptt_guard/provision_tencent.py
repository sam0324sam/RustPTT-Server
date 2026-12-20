"""Tencent Cloud (CVM + VPC API 2017-03-12) version of provision.py: the same functions with the same arguments,
so the watch and `up` work on either cloud. Every resource carries the tag rustptt-site=<site>, which finds it again
when the state file is lost. Instances are handed out in provision.py's (Aliyun) shape, see list_instances()."""
import base64
import fnmatch
import hashlib
import logging
import re
import time
import uuid

from .cloud import CloudError, NoStock, Transient
from .provision import Keys, adopt, ensure_keys, pick, user_data, wait_for, write_known_hosts  # noqa: F401 (shared)

log = logging.getLogger("rustptt_guard")

TAG_KEY = "rustptt-site"
CHARGE = "TRAFFIC_POSTPAID_BY_HOUR"
_STATUS = {"RUNNING": "Running", "STOPPED": "Stopped", "PENDING": "Pending", "STARTING": "Starting",
           "STOPPING": "Stopping", "REBOOTING": "Rebooting"}
# gone for good (spot reclaimed, isolated for arrears, never started): the watch treats them as missing and rebuilds
_GONE = ("SHUTDOWN", "TERMINATING", "LAUNCH_FAILED")


def tags(cfg):
    return [{"Key": TAG_KEY, "Value": cfg.name}]


def tag_filter(cfg):
    return [{"Name": f"tag:{TAG_KEY}", "Values": [cfg.name]}]


def _first(r, key):
    items = r.get(key) or []
    return items[0] if items else None


def ensure_base(cloud, cfg, st, sleep=time.sleep) -> None:
    """VPC, subnet, security group + rules, EIP. Found by tag, created if missing; safe to repeat."""
    name = f"rustptt-{cfg.name}"
    vpc = _first(cloud.call("vpc", "DescribeVpcs", Filters=tag_filter(cfg)), "VpcSet")
    st.vpc_id = vpc["VpcId"] if vpc else cloud.call(
        "vpc", "CreateVpc", VpcName=name, CidrBlock="172.16.0.0/16", Tags=tags(cfg))["Vpc"]["VpcId"]
    subnets = cloud.call("vpc", "DescribeSubnets", Filters=[{"Name": "vpc-id", "Values": [st.vpc_id]}],
                         Limit="100").get("SubnetSet") or []  # a String in this API
    here = [s for s in subnets if s.get("Zone") == cfg.zone]
    if here:
        st.vswitch_id = here[0]["SubnetId"]
    else:  # a site moved to another zone keeps its old subnet: the new one needs a range of its own
        used = {s.get("CidrBlock") for s in subnets}
        cidr = next(c for c in (f"172.16.{n}.0/24" for n in range(256)) if c not in used)
        st.vswitch_id = cloud.call("vpc", "CreateSubnet", VpcId=st.vpc_id, SubnetName=name, CidrBlock=cidr,
                                   Zone=cfg.zone, Tags=tags(cfg))["Subnet"]["SubnetId"]
    sg = _first(cloud.call("vpc", "DescribeSecurityGroups", Filters=tag_filter(cfg)), "SecurityGroupSet")
    st.sg_id = sg["SecurityGroupId"] if sg else cloud.call(
        "vpc", "CreateSecurityGroup", GroupName=name, GroupDescription="RustPTT server",
        Tags=tags(cfg))["SecurityGroup"]["SecurityGroupId"]
    # the whole rule set at once, so repeating it is a no-op; egress is explicit because an empty set blocks it
    ingress = [{"Protocol": p, "Port": str(port), "CidrBlock": "0.0.0.0/0", "Action": "ACCEPT"}
               for p, port in (("TCP", cfg.port), ("UDP", cfg.port), ("TCP", 22))]
    cloud.call("vpc", "ModifySecurityGroupPolicies", SecurityGroupId=st.sg_id, SecurityGroupPolicySet={
        "Ingress": ingress,
        "Egress": [{"Protocol": "ALL", "CidrBlock": "0.0.0.0/0", "Action": "ACCEPT"}]})  # Port only with TCP/UDP
    eip = _first(cloud.call("vpc", "DescribeAddresses", Filters=tag_filter(cfg)), "AddressSet")
    if eip:
        st.eip_id = eip["AddressId"]
    else:
        st.eip_id = cloud.call("vpc", "AllocateAddresses", AddressCount=1, InternetChargeType=CHARGE,
                               InternetMaxBandwidthOut=cfg.eip_bandwidth_mbps, AddressName=name,
                               Tags=tags(cfg))["AddressSet"][0]
    st.eip_ip = wait_for(lambda: (_address(cloud, st) or {}).get("AddressIp"), "EIP address", sleep=sleep)


def _address(cloud, st):
    return _first(cloud.call("vpc", "DescribeAddresses", AddressIds=[st.eip_id]), "AddressSet")


def keypair_name(cfg):
    """Tencent key names allow letters, digits and underscores only, at most 25 characters. A longer name is cut
    and given a hash of the full one, so two long site names never share a key pair."""
    name = re.sub(r"[^A-Za-z0-9_]", "_", f"rustptt_{cfg.name}")
    return name if len(name) <= 25 else f"{name[:18]}_{hashlib.sha1(cfg.name.encode()).hexdigest()[:6]}"


def _keypair_id(cloud, cfg):
    kp = _first(cloud.call("cvm", "DescribeKeyPairs", Filters=[{"Name": "key-name", "Values": [keypair_name(cfg)]}]),
                "KeyPairSet")
    return kp["KeyId"] if kp else None


def ensure_keypair(cloud, cfg, keys: Keys) -> None:
    if not _keypair_id(cloud, cfg):
        cloud.call("cvm", "ImportKeyPair", KeyName=keypair_name(cfg), ProjectId=0, PublicKey=keys.deploy_pub)


def _norm(inst) -> dict:
    return {"InstanceId": inst["InstanceId"],
            "Status": _STATUS.get(inst.get("InstanceState", ""), inst.get("InstanceState", "")),
            "CreationTime": inst.get("CreatedTime") or "", "InstanceType": inst.get("InstanceType") or "",
            "SpotStrategy": "SpotAsPriceGo" if inst.get("InstanceChargeType") == "SPOTPAID" else "NoSpot"}


def list_instances(cloud, cfg) -> list:
    r = cloud.call("cvm", "DescribeInstances", Filters=tag_filter(cfg), Limit=100)
    if "InstanceSet" not in r:  # only an explicit empty list counts as "gone"
        raise Transient("NoInstances", "DescribeInstances answered without an InstanceSet")
    return [_norm(i) for i in r["InstanceSet"] if i.get("InstanceState") not in _GONE]


def adopt_instance(cloud, cfg, st) -> bool:
    items = list_instances(cloud, cfg)
    if items:
        adopt(st, pick(items, st))
    return bool(items)


_ARCH = {"aarch64": "arm"}  # Tencent's name for it


def _version(name):
    """'Debian 13.7 64bit' -> (13, 7, 64): orders public images, whose CreatedTime the API leaves null."""
    return tuple(int(n) for n in re.findall(r"\d+", name or ""))


def find_image(cloud, cfg) -> str:
    """Newest public image whose name matches cfg.image_name_pattern, for cfg.arch: by CreatedTime when the API
    gives one, else by the version numbers in the name."""
    found, offset = [], 0
    while True:
        r = cloud.call("cvm", "DescribeImages", Filters=[{"Name": "image-type", "Values": ["PUBLIC_IMAGE"]}],
                       Offset=offset, Limit=100)
        page = r.get("ImageSet") or []
        found += page
        offset += len(page)
        if not page or offset >= r.get("TotalCount", 0):
            break
    arch = _ARCH.get(cfg.arch, cfg.arch)
    ok = [i for i in found if i.get("Architecture", arch) == arch and i.get("ImageState", "NORMAL") == "NORMAL"
          and (fnmatch.fnmatchcase(i.get("ImageName", ""), cfg.image_name_pattern)
               or fnmatch.fnmatchcase(i.get("ImageId", ""), cfg.image_name_pattern))]
    if not ok:
        raise CloudError("NoImage", cfg.image_name_pattern)
    return max(ok, key=lambda i: (i.get("CreatedTime") or "", _version(i.get("ImageName")), i["ImageId"]))["ImageId"]


def ensure_image(cloud, cfg, st, fresh=False) -> str:
    if cfg.image_id:
        return cfg.image_id
    if fresh or not st.image_id:
        st.image_id = find_image(cloud, cfg)
    return st.image_id


def _image_gone(e) -> bool:
    return "ImageId" in e.code or e.code.startswith("InvalidImage")


# request-validation families: the type, zone, disk or spot settings cannot be had, so nothing was created
_NOT_THIS_TYPE = ("InvalidParameter", "UnsupportedOperation", "ResourceUnavailable", "ResourceInsufficient",
                  "ResourcesSoldOut", "LimitExceeded", "InvalidInstanceType", "InvalidZone")


def _not_this_type(e) -> bool:
    return isinstance(e, NoStock) or _image_gone(e) or e.code.startswith(_NOT_THIS_TYPE)


def _base_params(cfg, st, itype, image):
    return dict(Placement={"Zone": cfg.zone}, ImageId=image, InstanceType=itype,
                SystemDisk={"DiskType": cfg.disk_category.split()[0], "DiskSize": cfg.system_disk_gb},
                VirtualPrivateCloud={"VpcId": st.vpc_id, "SubnetId": st.vswitch_id},
                InternetAccessible={"InternetChargeType": CHARGE, "InternetMaxBandwidthOut": 0,
                                    "PublicIpAssigned": False},
                InstanceCount=1)


def spot_price(cloud, cfg, st, itype, image) -> str:
    """The spot bid: the configured one, else the type's pay-as-you-go hourly price, so the instance is only
    reclaimed when the zone runs out of capacity, never because someone bid more."""
    if cfg.spot_max_price:
        return cfg.spot_max_price
    p = cloud.call("cvm", "InquiryPriceRunInstances", InstanceChargeType="POSTPAID_BY_HOUR",
                   **_base_params(cfg, st, itype, image))["Price"]["InstancePrice"]
    return str(p.get("UnitPrice") or p["UnitPriceDiscount"])


def create_instance(cloud, cfg, st, keys: Keys, nonce="") -> None:
    """Each spot type, then each payg type; only an error that says this type cannot be had moves on (see
    provision.create_instance: anything else may have created the instance, so it stops at once)."""
    image = ensure_image(cloud, cfg, st)
    key_id = _keypair_id(cloud, cfg)
    if not key_id:
        raise CloudError("NoKeyPair", keypair_name(cfg))
    plans = [(t, "spot") for t in cfg.spot_types] + [(t, "payg") for t in cfg.payg_types]
    last = NoStock("NoStock", "no instance type configured")
    may_repin = not cfg.image_id
    ud = base64.b64encode(user_data(keys, cfg).encode()).decode()  # sent in the HTTPS body, never on a command line
    for itype, billing in plans:
        for _ in range(2):  # a second go only after the pinned image turned out to be gone
            plan = f"{cfg.name}|{nonce}|{itype}|{billing}|{image}"
            token = hashlib.sha1(plan.encode()).hexdigest() if nonce else None
            try:
                params = _base_params(cfg, st, itype, image)
                if billing == "spot":
                    params.update(InstanceChargeType="SPOTPAID", InstanceMarketOptions={
                        "MarketType": "spot",
                        "SpotOptions": {"MaxPrice": spot_price(cloud, cfg, st, itype, image),
                                        "SpotInstanceType": "one-time"}})
                else:
                    params["InstanceChargeType"] = "POSTPAID_BY_HOUR"
                r = cloud.call("cvm", "RunInstances", **params, InstanceName=f"rustptt-{cfg.name}",
                               LoginSettings={"KeyIds": [key_id]}, SecurityGroupIds=[st.sg_id], UserData=ud,
                               TagSpecification=[{"ResourceType": "instance", "Tags": tags(cfg)}],
                               **({"ClientToken": token} if token else {}))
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
                log.info("%s (%s) failed: %s, trying the next type", itype, billing, e.code)
                break
            st.instance_id, st.instance_type, st.billing = r["InstanceIdSet"][0], itype, billing
            return
    raise last


def create_with_token(cloud, cfg, st, keys: Keys, save) -> None:
    st.create_nonce = st.create_nonce or uuid.uuid4().hex
    ensure_image(cloud, cfg, st)
    save()
    try:
        create_instance(cloud, cfg, st, keys, nonce=st.create_nonce)
    finally:
        save()


def _instance(cloud, st):
    i = _first(cloud.call("cvm", "DescribeInstances", InstanceIds=[st.instance_id]), "InstanceSet")
    return _norm(i) if i else None


def bind_and_start(cloud, st, sleep=time.sleep) -> None:
    wait_for(lambda: (_instance(cloud, st) or {}).get("Status") in ("Stopped", "Running"), "instance ready", sleep=sleep)
    eip = _address(cloud, st)
    if eip.get("InstanceId") != st.instance_id:
        if eip.get("InstanceId"):
            cloud.call("vpc", "DisassociateAddress", AddressId=st.eip_id)
            wait_for(lambda: not _address(cloud, st).get("InstanceId"), "EIP released", sleep=sleep)
        cloud.call("vpc", "AssociateAddress", AddressId=st.eip_id, InstanceId=st.instance_id)
        wait_for(lambda: _address(cloud, st).get("InstanceId") == st.instance_id, "EIP bound", sleep=sleep)
    if _instance(cloud, st)["Status"] != "Running":
        cloud.call("cvm", "StartInstances", InstanceIds=[st.instance_id])
    wait_for(lambda: _instance(cloud, st)["Status"] == "Running", "instance running", sleep=sleep)
