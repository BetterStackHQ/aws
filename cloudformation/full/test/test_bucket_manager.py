"""Tests of the bucket manager, the Lambda that better-stack-full.yaml carries inline, against a stand-in for S3."""
import json
import sys
import types
import unittest
import urllib.request  # noqa: F401 (loaded before the handler, so that the mock below patches the copy it uses)
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "ai-sre" / "test"))
import cfn_yaml  # noqa: E402

TEMPLATE = Path(__file__).resolve().parents[1] / "better-stack-full.yaml"
BUCKET = "better-stack-firehose-123456789012-eu-central-1"
# What CloudFormation puts on a bucket it creates from an AWS::S3::Bucket resource, as the template had until July 2026.
SYSTEM_TAGS = [
    {"Key": "aws:cloudformation:stack-name", "Value": "better-stack"},
    {"Key": "aws:cloudformation:logical-id", "Value": "FirehoseBackupBucket"},
    {"Key": "aws:cloudformation:stack-id", "Value": "arn:aws:cloudformation:eu-central-1:123456789012:stack/better-stack/1"},
]
OWN_TAGS = [{"Key": "Solution", "Value": "BetterStack"}, {"Key": "BetterStackSourceId", "Value": "1234"}]


class ClientError(Exception):
    pass


class BucketAlreadyOwnedByYou(ClientError):
    pass


class FakeS3:
    """S3 as the bucket manager meets it: a bucket that exists or not, with or without tags."""
    exceptions = types.SimpleNamespace(ClientError=ClientError, BucketAlreadyOwnedByYou=BucketAlreadyOwnedByYou)
    meta = types.SimpleNamespace(region_name="eu-central-1")

    def __init__(self, exists=False, tags=None, may_read_tags=True, encryption_error=None):
        self.exists = exists
        self.tags = tags
        self.may_read_tags = may_read_tags
        self.encryption_error = encryption_error
        self.calls = []

    def create_bucket(self, **kwargs):
        self.calls.append("create_bucket")
        if self.exists:
            raise BucketAlreadyOwnedByYou("BucketAlreadyOwnedByYou")
        self.exists = True

    def put_bucket_encryption(self, **kwargs):
        self.calls.append("put_bucket_encryption")
        if self.encryption_error:
            raise ClientError(self.encryption_error)

    def put_public_access_block(self, **kwargs):
        self.calls.append("put_public_access_block")

    def put_bucket_lifecycle_configuration(self, **kwargs):
        self.calls.append("put_bucket_lifecycle_configuration")

    def get_bucket_tagging(self, Bucket):
        self.calls.append("get_bucket_tagging")
        if not self.may_read_tags:
            raise ClientError("An error occurred (AccessDenied) when calling the GetBucketTagging operation")
        if not self.tags:
            raise ClientError("An error occurred (NoSuchTagSet) when calling the GetBucketTagging operation")
        return {"TagSet": list(self.tags)}

    def put_bucket_tagging(self, Bucket, Tagging):
        self.calls.append("put_bucket_tagging")
        for tag in self.tags or []:
            if tag["Key"].startswith("aws:") and tag not in Tagging["TagSet"]:
                raise ClientError("An error occurred (InvalidTag) when calling the PutBucketTagging operation: "
                                  "System tags cannot be removed by requester")
        self.tags = Tagging["TagSet"]


def run(s3, request_type="Create"):
    """Runs the template's handler for one custom resource request and returns what it answers CloudFormation."""
    code = cfn_yaml.load(TEMPLATE)["Resources"]["BucketManagerFunction"]["Properties"]["Code"]["ZipFile"]
    boto3 = types.ModuleType("boto3")
    boto3.client = lambda name: s3
    module = types.ModuleType("bucket_manager")
    event = {
        "RequestType": request_type,
        "ResponseURL": "https://cloudformation.invalid/response",
        "StackId": "arn:aws:cloudformation:eu-central-1:123456789012:stack/better-stack/2",
        "RequestId": "request-1",
        "LogicalResourceId": "FirehoseBackupManagedBucket",
        "ResourceProperties": {"BucketName": BUCKET, "LifecycleRuleId": "DeleteOldBackups", "ExpirationInDays": "7",
                               "Tags": OWN_TAGS},
    }
    context = types.SimpleNamespace(log_stream_name="2026/12/10/[$LATEST]abc")
    with mock.patch.dict(sys.modules, {"boto3": boto3}):
        exec(compile(code, "bucket_manager", "exec"), module.__dict__)
    with mock.patch("urllib.request.urlopen") as urlopen:
        module.handler(event, context)
    return json.loads(urlopen.call_args.args[0].data)


class BucketManagerTest(unittest.TestCase):
    def test_creates_a_bucket_with_its_tags(self):
        s3 = FakeS3()
        response = run(s3)
        self.assertEqual("SUCCESS", response["Status"])
        self.assertEqual(BUCKET, response["PhysicalResourceId"])
        self.assertEqual({"Arn": "arn:aws:s3:::" + BUCKET, "BucketName": BUCKET}, response["Data"])
        self.assertEqual(OWN_TAGS, s3.tags)

    def test_adopts_a_bucket_that_cloudformation_created(self):
        s3 = FakeS3(exists=True, tags=SYSTEM_TAGS + [{"Key": "Solution", "Value": "Old"}])
        response = run(s3)
        self.assertEqual("SUCCESS", response["Status"])
        self.assertEqual(SYSTEM_TAGS + OWN_TAGS, s3.tags)

    def test_adopts_a_bucket_and_keeps_the_tags_that_the_customer_added(self):
        customer_tags = [{"Key": "CostCenter", "Value": "42"}, {"Key": "Owner", "Value": "platform"}]
        s3 = FakeS3(exists=True, tags=SYSTEM_TAGS + customer_tags + [{"Key": "Solution", "Value": "Old"}])
        response = run(s3)
        self.assertEqual("SUCCESS", response["Status"])
        self.assertEqual(SYSTEM_TAGS + customer_tags + OWN_TAGS, s3.tags)

    def test_adopts_a_bucket_of_its_own_with_a_role_that_cannot_read_tags(self):
        s3 = FakeS3(exists=True, tags=[{"Key": "Solution", "Value": "Old"}], may_read_tags=False)
        response = run(s3)
        self.assertEqual("SUCCESS", response["Status"])
        self.assertEqual(OWN_TAGS, s3.tags)

    def test_a_failure_names_its_cause_in_the_stack_event(self):
        s3 = FakeS3(encryption_error="An error occurred (AccessDenied) when calling the PutBucketEncryption operation")
        response = run(s3)
        self.assertEqual("FAILED", response["Status"])
        self.assertIn("An error occurred (AccessDenied) when calling the PutBucketEncryption operation", response["Reason"])
        self.assertIn("2026/12/10/[$LATEST]abc", response["Reason"])

    def test_delete_leaves_the_bucket_alone(self):
        s3 = FakeS3(exists=True, tags=OWN_TAGS)
        response = run(s3, "Delete")
        self.assertEqual("SUCCESS", response["Status"])
        self.assertEqual([], s3.calls)


if __name__ == "__main__":
    unittest.main()
