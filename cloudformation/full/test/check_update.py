#!/usr/bin/env python3
"""Checks that a stack deployed from the base better-stack-full.yaml can update to this checkout's template. The base is
the base branch's template in a pull request, and the previous release's template when a release is cut.

Fails when:
- a resource keeps its logical ID and changes its type (CloudFormation refuses the update),
- a resource keeps its logical ID and changes its fixed name (the update replaces the resource, and the role ARNs and
  names that Better Stack and the other regions' stacks use change),
- a new resource takes the fixed name of a removed one (CloudFormation creates before it deletes, so the name is taken),
- a removed bucket has no DeletionPolicy: Retain (the update deletes it),
- a new parameter has no default, or a parameter loses an allowed value,
- an output goes or its value changes (the source in Better Stack holds the old value),
- retired-logical-ids.txt is not the base branch's list plus the logical IDs this change removes,
- a retired logical ID is back in the template (a stack from before the removal holds another resource under it).

The check compares two versions only. The retired list carries the removals across versions, so the list must be
exact: a removal adds its logical ID in the same pull request, and nothing else changes the list.

Between two releases a resource can come and go, so its logical ID is in the list and in neither template. With
--base-is-release the check accepts such an entry.

Usage: check_update.py --base-template BASE [--base-retired BASE_LIST] [--base-is-release] [TEMPLATE] [--retired LIST]
"""

import argparse
import json
import os
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, os.path.join(HERE, "..", "..", "ai-sre", "test"))

import cfn_yaml  # noqa: E402

DEFAULT_TEMPLATE = os.path.join(HERE, "..", "better-stack-full.yaml")
DEFAULT_RETIRED = os.path.join(HERE, "..", "retired-logical-ids.txt")
RETIRED_NAME = os.path.basename(DEFAULT_RETIRED)

# Properties that give an AWS resource a name of our choice. Custom resources are left out: their handler decides what a
# name means (the bucket manager adopts a bucket that exists).
FIXED_NAME_PROPERTIES = ("RoleName", "FunctionName", "LogGroupName", "LogStreamName", "BucketName",
                         "DeliveryStreamName", "TrailName", "PolicyName", "ManagedPolicyName", "Name")
BUCKET_TYPES = ("AWS::S3::Bucket", "Custom::S3Bucket")


def fixed_name(resource):
    """The resource's fixed name as text, such as 'RoleName "better-stack-firehose-role"', or None."""
    if not resource["Type"].startswith("AWS::"):
        return None
    properties = resource.get("Properties") or {}
    for key in FIXED_NAME_PROPERTIES:
        if key in properties:
            return f"{key} {json.dumps(properties[key], sort_keys=True)}"
    return None


def read_retired(path):
    """The logical IDs of the list: one per line, with # comments and empty lines skipped."""
    with open(path, encoding="utf-8") as f:
        lines = (line.split("#", 1)[0].strip() for line in f)
        return {line for line in lines if line}


def check_resources(base, head):
    errors = []
    base_resources, head_resources = base["Resources"], head["Resources"]
    for logical_id in sorted(set(base_resources) & set(head_resources)):
        old, new = base_resources[logical_id], head_resources[logical_id]
        if old["Type"] != new["Type"]:
            errors.append(f"{logical_id} changes its type from {old['Type']} to {new['Type']}: CloudFormation refuses "
                          f"to update a stack that holds it. Give the new resource a new logical ID.")
        elif fixed_name(old) != fixed_name(new):
            errors.append(f"{logical_id} changes its fixed name from {fixed_name(old) or 'none'} to "
                          f"{fixed_name(new) or 'none'}: the update replaces the resource under a new name.")
    removed = {lid: base_resources[lid] for lid in set(base_resources) - set(head_resources)}
    added = {lid: head_resources[lid] for lid in set(head_resources) - set(base_resources)}
    removed_names = {(r["Type"], fixed_name(r)): lid for lid, r in removed.items() if fixed_name(r)}
    for logical_id in sorted(added):
        key = (added[logical_id]["Type"], fixed_name(added[logical_id]))
        if key in removed_names:
            errors.append(f"{logical_id} takes the fixed name {key[1]} of the removed {removed_names[key]}: "
                          f"CloudFormation creates it before it deletes the old resource, and the name is taken.")
    for logical_id in sorted(removed):
        if removed[logical_id]["Type"] in BUCKET_TYPES and removed[logical_id].get("DeletionPolicy") != "Retain":
            errors.append(f"{logical_id} is removed and has no DeletionPolicy: Retain on the base branch: the update "
                          f"deletes the bucket.")
    return errors


def check_parameters(base, head):
    errors = []
    base_parameters, head_parameters = base.get("Parameters", {}), head.get("Parameters", {})
    for name in sorted(set(head_parameters) - set(base_parameters)):
        if "Default" not in head_parameters[name]:
            errors.append(f"The new parameter {name} has no default: an update that keeps the existing values fails.")
    for name in sorted(set(base_parameters) & set(head_parameters)):
        allowed = head_parameters[name].get("AllowedValues")
        lost = [] if allowed is None else [v for v in base_parameters[name].get("AllowedValues", []) if v not in allowed]
        if lost:
            errors.append(f"The parameter {name} loses the allowed values {lost}: a stack that uses one cannot update.")
    return errors


def check_outputs(base, head):
    errors = []
    head_outputs = head.get("Outputs", {})
    for name, output in sorted(base.get("Outputs", {}).items()):
        if name not in head_outputs:
            errors.append(f"The output {name} is removed.")
        elif output["Value"] != head_outputs[name]["Value"]:
            errors.append(f"The output {name} changes its value: the source in Better Stack holds the old one.")
    return errors


def check_retired(base, head, base_retired, head_retired, base_is_release=False):
    errors = []
    base_ids, head_ids = set(base["Resources"]), set(head["Resources"])
    removed = base_ids - head_ids
    for logical_id in sorted((removed | base_retired) - head_retired):
        if logical_id in removed:
            errors.append(f"{logical_id} is removed from the template: add it to {RETIRED_NAME}.")
        else:
            errors.append(f"{logical_id} is gone from {RETIRED_NAME}: a retired logical ID stays retired.")
    for logical_id in sorted(set() if base_is_release else head_retired - removed - base_retired):
        errors.append(f"{logical_id} is new in {RETIRED_NAME}, but this change removes no resource with that logical "
                      f"ID from the template.")
    for logical_id in sorted((head_retired | base_retired) & head_ids):
        errors.append(f"The retired logical ID {logical_id} is back in the template: a stack from before its removal "
                      f"holds another resource under it. Use a new logical ID.")
    return errors


def check(base, head, base_retired, head_retired, base_is_release=False):
    return (check_resources(base, head) + check_parameters(base, head) + check_outputs(base, head)
            + check_retired(base, head, base_retired, head_retired, base_is_release))


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("template", nargs="?", default=DEFAULT_TEMPLATE)
    parser.add_argument("--retired", default=DEFAULT_RETIRED)
    parser.add_argument("--base-template", required=True)
    parser.add_argument("--base-retired", help="the base's list; leave out when the base has none")
    parser.add_argument("--base-is-release", action="store_true",
                        help="the base is the previous release: accept a retired logical ID that its template lacks")
    args = parser.parse_args(argv)

    if not os.path.exists(args.retired):
        print(f"FAIL: {args.retired} is missing")
        return 1
    base_retired = read_retired(args.base_retired) if args.base_retired else set()
    errors = check(cfn_yaml.load(args.base_template), cfn_yaml.load(args.template), base_retired,
                   read_retired(args.retired), args.base_is_release)
    for error in errors:
        print(f"FAIL: {error}")
    if errors:
        return 1
    print("OK: a stack deployed from the base template can update to this template")
    return 0


if __name__ == "__main__":
    sys.exit(main())
