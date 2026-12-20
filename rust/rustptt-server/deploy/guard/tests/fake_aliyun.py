#!/usr/bin/env python3
"""Fake `aliyun` CLI for tests: `fake_aliyun.py <product> <Action> --Param value ...`.

State: JSON file at $FAKE_ALIYUN_STATE.
Faults: $FAKE_ALIYUN_FAULTS = {"errors": {"<Action>": "<ErrorCode>"}, "no_stock": ["<InstanceType>", ...],
                              "type_errors": {"<InstanceType>": "<ErrorCode>"},
                              "disks": {"<InstanceType>": ["<SystemDisk.Category>", ...]},  # the only ones it takes
                              "more_images": [{"ImageId": ..., "ImageName": ..., "CreationTime": ...}],
                              "gone_images": ["<ImageId>", ...],
                              "fail_after_create": {"<InstanceType>": "<ErrorCode>"}}  # made it, then errored
`--<Param>-FILE <path>` reads the value from the file, like the real CLI.

Actions (extend here; add a handler to ACTIONS):
  ECS : DescribeInstances CreateInstance StartInstance DeleteInstance
        DescribeImages ImportKeyPair DescribeKeyPairs
        CreateSecurityGroup DescribeSecurityGroups AuthorizeSecurityGroup TagResources
  VPC : CreateVpc DescribeVpcs CreateVSwitch DescribeVSwitches
        AllocateEipAddress DescribeEipAddresses AssociateEipAddress UnassociateEipAddress
Resources live in state[kind] = {id: {...}}; each has "Tags" {key: value}.
"""
import json
import os
import sys

# kind -> (id prefix, id field, describe outer key, inner key, id filter param)
KINDS = {
    "instance": ("i", "InstanceId", "Instances", "Instance", "InstanceIds"),
    "eip": ("eip", "AllocationId", "EipAddresses", "EipAddress", "AllocationId"),
    "vpc": ("vpc", "VpcId", "Vpcs", "Vpc", "VpcId"),
    "vswitch": ("vsw", "VSwitchId", "VSwitches", "VSwitch", "VSwitchId"),
    "sg": ("sg", "SecurityGroupId", "SecurityGroups", "SecurityGroup", "SecurityGroupIds"),
    "keypair": ("kp", "KeyPairName", "KeyPairs", "KeyPair", "KeyPairName"),
}


class Fail(Exception):
    def __init__(self, code, commit=False):
        self.code, self.commit = code, commit  # commit: the service did the work before it failed


def tags(p):
    return {p[k]: p.get(k.replace("Key", "Value"), "") for k in p if k.startswith("Tag.") and k.endswith(".Key")}


def create(st, kind, p, **fields):
    prefix, idf, *_ = KINDS[kind]
    st["n"] += 1
    rid = p.get("KeyPairName") if kind == "keypair" else f"{prefix}-{st['n']}"
    res = {idf: rid, "Tags": tags(p), **fields}
    st[kind][rid] = res
    return res


def get(st, kind, rid):
    if rid not in st[kind]:
        raise Fail(f"Invalid{KINDS[kind][1]}.NotFound")
    return st[kind][rid]


def describe(kind):
    _, idf, outer, inner, idp = KINDS[kind]

    def h(st, p):
        out = h2(st, p)
        for r in st[kind].values():  # vpc / vswitch become Available one describe after creation
            if r.get("Status") == "Pending":
                r["Status"] = "Available"
        return out

    def h2(st, p):
        want = p.get(idp)
        if want and want.startswith("["):
            want = json.loads(want)
        elif want:
            want = [want]
        t = tags(p)
        items = [json.loads(json.dumps(r)) for r in st[kind].values()
                 if (not want or r[idf] in want) and all(r["Tags"].get(k) == v for k, v in t.items())
                 and all(r[k] == p[k] for k in ("VpcId", "ZoneId") if k in p and k in r)]
        return {outer: {inner: items}}
    return h


def create_instance(st, p):
    if p.get("InstanceType") in st["faults"].get("no_stock", []):
        raise Fail("OperationDenied.NoStock")
    if p.get("InstanceType") in st["faults"].get("type_errors", {}):
        raise Fail(st["faults"]["type_errors"][p["InstanceType"]])
    takes = st["faults"].get("disks", {}).get(p.get("InstanceType"))
    if takes is not None and p.get("SystemDisk.Category") not in takes:
        raise Fail("InvalidSystemDiskCategory.ValueNotSupported")
    if p.get("SpotStrategy", "NoSpot") != "NoSpot" and not p.get("ZoneId"):
        raise Fail("InvalidSpotParam.EmptyZoneID")
    if p.get("ImageId") in st["faults"].get("gone_images", []):
        raise Fail("InvalidImageId.NotFound")
    if "VSwitchId" in p and get(st, "vswitch", p["VSwitchId"])["Status"] != "Available":
        raise Fail("IncorrectVSwitchStatus")
    token = p.get("ClientToken")
    if token and token in st.setdefault("tokens", {}):  # the real service: same token, same instance
        return {"InstanceId": st["tokens"][token]}
    extra = {k: p.get(k) for k in ("UserData", "KeyPairName", "ImageId", "SecurityGroupId", "VSwitchId", "ZoneId",
                                   "SpotInterruptionBehavior", "SystemDisk.Category", "SystemDisk.Size")}
    r = create(st, "instance", p, Status="Stopped", CreationTime=f"2026-01-01T00:{st['n'] + 1:02d}Z", InstanceType=p.get("InstanceType"),
               SpotStrategy=p.get("SpotStrategy", "NoSpot"), ClientToken=token, **extra)
    if token:
        st["tokens"][token] = r["InstanceId"]
    if p.get("InstanceType") in st["faults"].get("fail_after_create", {}):
        raise Fail(st["faults"]["fail_after_create"][p["InstanceType"]], commit=True)
    return {"InstanceId": r["InstanceId"]}


def start_instance(st, p):
    get(st, "instance", p["InstanceId"])["Status"] = "Running"
    return {}


def delete_instance(st, p):
    get(st, "instance", p["InstanceId"])
    del st["instance"][p["InstanceId"]]
    for e in st["eip"].values():
        if e.get("InstanceId") == p["InstanceId"]:
            e.update(Status="Available", InstanceId="")
    return {}


def allocate_eip(st, p):
    r = create(st, "eip", p, IpAddress=f"203.0.113.{st['n']}", Status="Available", InstanceId="")
    return {"AllocationId": r["AllocationId"], "EipAddress": r["IpAddress"]}


def associate_eip(st, p):
    get(st, "instance", p["InstanceId"])
    get(st, "eip", p["AllocationId"]).update(Status="InUse", InstanceId=p["InstanceId"])
    return {}


def unassociate_eip(st, p):
    get(st, "eip", p["AllocationId"]).update(Status="Available", InstanceId="")
    return {}


def authorize_sg(st, p):
    rules = get(st, "sg", p["SecurityGroupId"]).setdefault("Rules", [])
    for n in range(1, 21):
        if f"Permissions.{n}.IpProtocol" in p:
            rule = {k: p.get(f"Permissions.{n}.{k}") for k in ("IpProtocol", "PortRange", "SourceCidrIp")}
            if rule not in rules:  # a duplicate succeeds and adds nothing, like the real service
                rules.append(rule)
    return {}


def tag_resources(st, p):
    t = tags(p)
    for k, v in p.items():
        if k.startswith("ResourceId."):
            for kind in KINDS:
                if v in st[kind]:
                    st[kind][v]["Tags"].update(t)
    return {}


def simple_create(kind, key, **fixed):
    def h(st, p):
        return {key: create(st, kind, p, **fixed)[KINDS[kind][1]]}
    return h


def create_vswitch(st, p):
    if any(v["VpcId"] == p["VpcId"] and v["CidrBlock"] == p.get("CidrBlock") for v in st["vswitch"].values()):
        raise Fail("InvalidCidrBlock.Overlapped")
    return simple_create("vswitch", "VSwitchId", Status="Pending", VpcId=p["VpcId"], ZoneId=p.get("ZoneId"),
                         CidrBlock=p.get("CidrBlock"))(st, p)


def import_key_pair(st, p):
    if not p.get("PublicKeyBody", "").startswith(("ssh-rsa", "ecdsa-")):  # the real service has no ed25519
        raise Fail("InvalidPublicKeyBody.Malformed")
    return simple_create("keypair", "KeyPairName")(st, p)


def needs_vpc(st, p):
    if get(st, "vpc", p["VpcId"])["Status"] != "Available":
        raise Fail("IncorrectVpcStatus")


def describe_images(st, p):
    """120 decoys, then Debian images: the newest matching one sits on page 2. ImageName is NOT filtered."""
    imgs = [{"ImageId": f"u{i}", "ImageName": f"ubuntu_22_{i}_x64", "CreationTime": "2026-01-01T00:00Z"} for i in range(110)]
    imgs += [{"ImageId": "deb13-old", "ImageName": "debian_13_5_x64_20G_alibase_20260101.vhd", "CreationTime": "2026-01-01T00:00Z"},
             {"ImageId": "deb12-new", "ImageName": "debian_12_9_x64_20G_alibase_20260701.vhd", "CreationTime": "2026-07-01T00:00Z"},
             {"ImageId": "deb13-new", "ImageName": "debian_13_5_x64_20G_alibase_20260601.vhd", "CreationTime": "2026-06-01T00:00Z"}]
    imgs += st["faults"].get("more_images", [])
    imgs = [i for i in imgs if i["ImageId"] not in st["faults"].get("gone_images", [])]
    size, n = int(p.get("PageSize", 10)), int(p.get("PageNumber", 1))
    return {"TotalCount": len(imgs), "Images": {"Image": imgs[(n - 1) * size:n * size]}}


ACTIONS = {
    "DescribeInstances": describe("instance"), "CreateInstance": create_instance,
    "StartInstance": start_instance, "DeleteInstance": delete_instance,
    "AllocateEipAddress": allocate_eip, "DescribeEipAddresses": describe("eip"),
    "AssociateEipAddress": associate_eip, "UnassociateEipAddress": unassociate_eip,
    "CreateVpc": simple_create("vpc", "VpcId", Status="Pending"), "DescribeVpcs": describe("vpc"),
    "CreateVSwitch": lambda st, p: needs_vpc(st, p) or create_vswitch(st, p),
    "DescribeVSwitches": describe("vswitch"),
    "CreateSecurityGroup": lambda st, p: needs_vpc(st, p) or simple_create("sg", "SecurityGroupId")(st, p),
    "DescribeSecurityGroups": describe("sg"),
    "AuthorizeSecurityGroup": authorize_sg,
    "ImportKeyPair": import_key_pair, "DescribeKeyPairs": describe("keypair"),
    "DescribeImages": describe_images,
    "TagResources": tag_resources,
}


def main(argv):
    action = argv[2]
    p = {}
    for i in range(3, len(argv) - 1, 2):
        k, v = argv[i][2:], argv[i + 1]
        if k.endswith("-FILE"):
            k, v = k[:-len("-FILE")], open(v).read()
        p[k] = v
    path = os.environ["FAKE_ALIYUN_STATE"]
    st = {"n": 0, **{k: {} for k in KINDS}}
    if os.path.exists(path):
        st.update(json.load(open(path)))
    st["faults"] = json.loads(os.environ.get("FAKE_ALIYUN_FAULTS", "{}"))
    try:
        code = st["faults"].get("errors", {}).get(action)
        if code:
            raise Fail(code)
        if action not in ACTIONS:
            raise Fail("InvalidAction.NotFound")
        out = ACTIONS[action](st, p)
    except Fail as e:
        if e.commit:
            del st["faults"]
            json.dump(st, open(path, "w"))
        sys.stderr.write(f"ERROR: SDK.ServerError\nErrorCode: {e.code}\nMessage: fake {action}\n")
        return 1
    del st["faults"]
    json.dump(st, open(path, "w"))
    print(json.dumps({"RequestId": "fake", **out}))
    return 0


def make_api(tmpdir, faults=None):
    """An Aliyun wrapper backed by this fake; state lives in <tmpdir>/s.json (api.state() reads it)."""
    import subprocess
    from rustptt_guard import cloud
    path = os.path.join(tmpdir, "s.json")
    env = dict(os.environ, FAKE_ALIYUN_STATE=path)
    if faults:
        env["FAKE_ALIYUN_FAULTS"] = json.dumps(faults)

    argvs = []

    def runner(argv, **kw):
        argvs.append(list(argv))
        return subprocess.run([sys.executable, os.path.abspath(__file__)] + argv[1:], **kw)

    api = cloud.Aliyun("cn-x", env, runner=runner)
    api.argvs = argvs  # every command line the guard ran

    def state():
        if not os.path.exists(path):
            return {}
        with open(path) as f:
            return json.load(f)
    api.state = state
    return api


if __name__ == "__main__":
    sys.exit(main(sys.argv))
