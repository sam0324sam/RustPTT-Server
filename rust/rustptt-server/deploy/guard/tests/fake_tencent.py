"""In-process fake of the Tencent Cloud API subset the guard uses: FakeTencent().call(service, action, **params).

Faults (constructor `faults=`):
  errors      {"<Action>": "<ErrorCode>"}       every call of the action fails
  type_errors {"<InstanceType>": "<ErrorCode>"} RunInstances / InquiryPriceRunInstances of the type fail
  spot_no_stock ["<InstanceType>"]               SPOTPAID RunInstances of the type: ResourceInsufficient
  gone_images ["<ImageId>"]                      RunInstances with the image: InvalidImageId.NotFound
Errors are raised the way the real client raises them (tencent.classify).
"""
import json

from rustptt_guard import tencent

IMAGES = [
    {"ImageId": "img-deb12", "ImageName": "Debian Server 12.8 64位", "CreatedTime": "2025-01-01T00:00:00Z",
     "Architecture": "x86_64", "ImageState": "NORMAL"},
    {"ImageId": "img-deb13a", "ImageName": "Debian Server 13.1 64位", "CreatedTime": "2026-09-01T00:00:00Z",
     "Architecture": "x86_64", "ImageState": "NORMAL"},
    {"ImageId": "img-deb13arm", "ImageName": "Debian Server 13.2 64位 ARM", "CreatedTime": "2026-11-01T00:00:00Z",
     "Architecture": "arm", "ImageState": "NORMAL"},
    {"ImageId": "img-ubuntu", "ImageName": "Ubuntu Server 24.04 LTS 64位", "CreatedTime": "2026-10-01T00:00:00Z",
     "Architecture": "x86_64", "ImageState": "NORMAL"},
]


class FakeTencent:
    label = "騰訊雲"

    def __init__(self, faults=None):
        self.faults = faults or {}
        self.calls = []  # (action, params)
        self.n = 0
        self.vpcs, self.subnets, self.sgs, self.eips, self.keys, self.instances = {}, {}, {}, {}, {}, {}
        self.tokens = {}
        self.sg_policies = {}
        self.images = [dict(i) for i in IMAGES] + [dict(i) for i in self.faults.get("more_images", [])]

    # helpers -------------------------------------------------------------------------------------------------
    def _id(self, prefix):
        self.n += 1
        return f"{prefix}-{self.n}"

    @staticmethod
    def _tagged(res, filters):
        for f in filters or []:
            if f["Name"].startswith("tag:"):
                if res.get("Tags", {}).get(f["Name"][4:]) not in f["Values"]:
                    return False
        return True

    @staticmethod
    def _tags(params):
        return {t["Key"]: t["Value"] for t in params.get("Tags", [])}

    def fail(self, code):
        raise tencent.classify(code, "fake")

    # API -----------------------------------------------------------------------------------------------------
    def call(self, service, action, **params):
        params = json.loads(json.dumps(params))  # what the real client would send must be JSON
        self.calls.append((action, params))
        if action in self.faults.get("errors", {}):
            self.fail(self.faults["errors"][action])
        return getattr(self, action)(**params)

    def DescribeVpcs(self, Filters=None):
        return {"VpcSet": [v for v in self.vpcs.values() if self._tagged(v, Filters)]}

    def CreateVpc(self, VpcName, CidrBlock, Tags=()):
        v = {"VpcId": self._id("vpc"), "VpcName": VpcName, "CidrBlock": CidrBlock, "Tags": self._tags({"Tags": Tags})}
        self.vpcs[v["VpcId"]] = v
        return {"Vpc": v}

    def DescribeSubnets(self, Filters=None, Limit=20):
        vpc = next((f["Values"][0] for f in Filters or [] if f["Name"] == "vpc-id"), None)
        return {"SubnetSet": [s for s in self.subnets.values() if vpc is None or s["VpcId"] == vpc]}

    def CreateSubnet(self, VpcId, SubnetName, CidrBlock, Zone, Tags=()):
        s = {"SubnetId": self._id("subnet"), "VpcId": VpcId, "CidrBlock": CidrBlock, "Zone": Zone}
        self.subnets[s["SubnetId"]] = s
        return {"Subnet": s}

    def DescribeSecurityGroups(self, Filters=None):
        return {"SecurityGroupSet": [g for g in self.sgs.values() if self._tagged(g, Filters)]}

    def CreateSecurityGroup(self, GroupName, GroupDescription, Tags=()):
        g = {"SecurityGroupId": self._id("sg"), "Tags": self._tags({"Tags": Tags})}
        self.sgs[g["SecurityGroupId"]] = g
        return {"SecurityGroup": g}

    def ModifySecurityGroupPolicies(self, SecurityGroupId, SecurityGroupPolicySet):
        if SecurityGroupId not in self.sgs:
            self.fail("ResourceNotFound")
        self.sg_policies[SecurityGroupId] = SecurityGroupPolicySet
        return {}

    def DescribeAddresses(self, Filters=None, AddressIds=None):
        items = [e for e in self.eips.values() if self._tagged(e, Filters)
                 and (AddressIds is None or e["AddressId"] in AddressIds)]
        return {"AddressSet": items, "TotalCount": len(items)}

    def AllocateAddresses(self, AddressCount, InternetChargeType, InternetMaxBandwidthOut, AddressName, Tags=()):
        e = {"AddressId": self._id("eip"), "AddressIp": f"203.0.113.{self.n}", "InstanceId": None,
             "InternetChargeType": InternetChargeType, "Bandwidth": InternetMaxBandwidthOut,
             "Tags": self._tags({"Tags": Tags})}
        self.eips[e["AddressId"]] = e
        return {"AddressSet": [e["AddressId"]], "TaskId": "t-1"}

    def AssociateAddress(self, AddressId, InstanceId):
        e = self.eips[AddressId]
        if e["InstanceId"]:
            self.fail("UnsupportedOperation.AddressStatusNotPermit")
        e["InstanceId"] = InstanceId
        return {"TaskId": "t-2"}

    def DisassociateAddress(self, AddressId):
        self.eips[AddressId]["InstanceId"] = None
        return {"TaskId": "t-3"}

    def DescribeKeyPairs(self, Filters=None):
        name = next((f["Values"][0] for f in Filters or [] if f["Name"] == "key-name"), None)
        return {"KeyPairSet": [k for k in self.keys.values() if name is None or k["KeyName"] == name]}

    def ImportKeyPair(self, KeyName, ProjectId, PublicKey):
        k = {"KeyId": self._id("skey"), "KeyName": KeyName, "PublicKey": PublicKey}
        self.keys[k["KeyId"]] = k
        return {"KeyId": k["KeyId"]}

    def DescribeImages(self, Filters=None, Offset=0, Limit=20):
        return {"ImageSet": self.images[Offset:Offset + Limit], "TotalCount": len(self.images)}

    def _check_type(self, itype):
        if itype in self.faults.get("type_errors", {}):
            self.fail(self.faults["type_errors"][itype])

    def InquiryPriceRunInstances(self, InstanceType, **_):
        self._check_type(InstanceType)
        return {"Price": {"InstancePrice": {"UnitPrice": 0.31, "UnitPriceDiscount": 0.31, "ChargeUnit": "HOUR"}}}

    def RunInstances(self, InstanceType, ImageId, InstanceChargeType, ClientToken=None, **p):
        if ClientToken and ClientToken in self.tokens:
            return {"InstanceIdSet": [self.tokens[ClientToken]]}
        self._check_type(InstanceType)
        if InstanceChargeType == "SPOTPAID" and InstanceType in self.faults.get("spot_no_stock", []):
            self.fail("ResourceInsufficient.SpecifiedInstanceType")
        if ImageId in self.faults.get("gone_images", []):
            self.fail("InvalidImageId.NotFound")
        iid = self._id("ins")
        tags = {t["Key"]: t["Value"] for spec in p.get("TagSpecification", []) for t in spec["Tags"]}
        self.instances[iid] = {"InstanceId": iid, "InstanceState": "RUNNING", "InstanceType": InstanceType,
                               "InstanceChargeType": InstanceChargeType, "CreatedTime": f"2026-12-20T00:00:{self.n:02d}Z",
                               "ImageId": ImageId, "Tags": tags, "Params": p}
        if ClientToken:
            self.tokens[ClientToken] = iid
        return {"InstanceIdSet": [iid]}

    def DescribeInstances(self, Filters=None, InstanceIds=None, Limit=20):
        items = [dict(i) for i in self.instances.values()
                 if self._tagged(i, Filters) and (InstanceIds is None or i["InstanceId"] in InstanceIds)]
        for i in items:
            i.pop("Params", None)
        return {"InstanceSet": items, "TotalCount": len(items)}

    def StartInstances(self, InstanceIds):
        for i in InstanceIds:
            self.instances[i]["InstanceState"] = "RUNNING"
        return {}

    # test helpers --------------------------------------------------------------------------------------------
    def reclaim(self, iid):
        """What a spot reclaim leaves behind: the instance is gone, its EIP is free again."""
        del self.instances[iid]
        for e in self.eips.values():
            if e["InstanceId"] == iid:
                e["InstanceId"] = None

    def actions(self):
        return [a for a, _ in self.calls]
