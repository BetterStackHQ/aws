"""The update check passes on the template against itself and fails on each change that breaks a stack update."""

import contextlib
import io
import os
import tempfile
import unittest

import yaml

import check_update
from check_update import cfn_yaml

BASE = """
Parameters:
  Mode:
    Type: String
    Default: fast
    AllowedValues: [fast, slow]
Resources:
  Role:
    Type: AWS::IAM::Role
    Properties:
      RoleName: !Sub 'example-role'
  Bucket:
    Type: Custom::S3Bucket
    DeletionPolicy: Retain
    Properties:
      ServiceToken: !GetAtt Manager.Arn
      BucketName: !Sub 'example-${AWS::AccountId}'
  Manager:
    Type: AWS::Lambda::Function
    Properties:
      FunctionName: example-manager
Outputs:
  RoleArn:
    Description: The role
    Value: !GetAtt Role.Arn
"""


def template(text):
    return yaml.load(text, Loader=cfn_yaml.CfnLoader)


def errors(head_text, head_retired=(), base_retired=(), base_text=BASE, base_is_release=False):
    return check_update.check(template(base_text), template(head_text), set(base_retired), set(head_retired),
                              base_is_release)


class ResourceChanges(unittest.TestCase):
    def test_the_same_template_passes(self):
        self.assertEqual(errors(BASE), [])

    def test_a_type_change_on_the_same_logical_id_fails(self):
        found = errors(BASE.replace("Type: Custom::S3Bucket", "Type: AWS::S3::Bucket"))
        self.assertEqual(len(found), 1)
        self.assertIn("Bucket changes its type from Custom::S3Bucket to AWS::S3::Bucket", found[0])

    def test_a_changed_fixed_name_fails(self):
        found = errors(BASE.replace("example-role", "another-role"))
        self.assertEqual(len(found), 1)
        self.assertIn("Role changes its fixed name", found[0])

    def test_a_changed_name_of_a_custom_resource_passes(self):
        self.assertEqual(errors(BASE.replace("example-${AWS::AccountId}", "another-${AWS::AccountId}")), [])

    def test_a_new_resource_with_the_fixed_name_of_a_removed_one_fails(self):
        found = errors(BASE.replace("  Role:\n", "  RoleV2:\n").replace("Role.Arn", "RoleV2.Arn"), head_retired=["Role"])
        self.assertEqual(len(found), 2)
        self.assertIn("RoleV2 takes the fixed name", found[0])
        self.assertIn("of the removed Role", found[0])
        self.assertIn("The output RoleArn changes its value", found[1])

    def test_a_custom_resource_under_a_new_logical_id_keeps_its_name(self):
        self.assertEqual(errors(BASE.replace("  Bucket:\n", "  ManagedBucket:\n"), head_retired=["Bucket"]), [])

    def test_a_removed_bucket_without_retain_fails(self):
        base = BASE.replace("    DeletionPolicy: Retain\n", "")
        found = errors(base.replace("  Bucket:\n", "  ManagedBucket:\n"), head_retired=["Bucket"], base_text=base)
        self.assertEqual(len(found), 1)
        self.assertIn("Bucket is removed and has no DeletionPolicy: Retain", found[0])


class ParameterAndOutputChanges(unittest.TestCase):
    def test_a_new_parameter_without_a_default_fails(self):
        found = errors(BASE.replace("Resources:\n", "  Region:\n    Type: String\nResources:\n"))
        self.assertEqual(len(found), 1)
        self.assertIn("The new parameter Region has no default", found[0])

    def test_a_new_parameter_with_a_default_passes(self):
        self.assertEqual(errors(BASE.replace("Resources:\n", "  Region:\n    Type: String\n    Default: ''\nResources:\n")), [])

    def test_a_lost_allowed_value_fails(self):
        found = errors(BASE.replace("AllowedValues: [fast, slow]", "AllowedValues: [fast]"))
        self.assertEqual(len(found), 1)
        self.assertIn("The parameter Mode loses the allowed values ['slow']", found[0])

    def test_a_removed_output_fails(self):
        found = errors(BASE[:BASE.index("Outputs:")])
        self.assertEqual(found, ["The output RoleArn is removed."])

    def test_a_changed_output_value_fails(self):
        found = errors(BASE.replace("Value: !GetAtt Role.Arn", "Value: !Ref Role"))
        self.assertEqual(len(found), 1)
        self.assertIn("The output RoleArn changes its value", found[0])

    def test_a_changed_output_description_passes(self):
        self.assertEqual(errors(BASE.replace("Description: The role", "Description: The integration role")), [])


class RetiredList(unittest.TestCase):
    WITHOUT_MANAGER = BASE[:BASE.index("  Manager:")] + BASE[BASE.index("Outputs:"):]

    def test_a_removal_that_is_not_in_the_list_fails(self):
        found = errors(self.WITHOUT_MANAGER)
        self.assertEqual(found, ["Manager is removed from the template: add it to retired-logical-ids.txt."])

    def test_a_removal_that_is_in_the_list_passes(self):
        self.assertEqual(errors(self.WITHOUT_MANAGER, head_retired=["Manager"]), [])

    def test_an_entry_that_leaves_the_list_fails(self):
        found = errors(BASE, base_retired=["Old"], head_retired=[])
        self.assertEqual(found, ["Old is gone from retired-logical-ids.txt: a retired logical ID stays retired."])

    def test_an_entry_for_a_resource_this_change_does_not_remove_fails(self):
        found = errors(BASE, head_retired=["Never"])
        self.assertEqual(len(found), 1)
        self.assertIn("Never is new in retired-logical-ids.txt, but this change removes no resource", found[0])

    def test_an_entry_for_a_resource_that_is_still_in_the_template_fails(self):
        found = errors(BASE, head_retired=["Role"])
        self.assertEqual(len(found), 2)
        self.assertIn("Role is new in retired-logical-ids.txt", found[0])
        self.assertIn("The retired logical ID Role is back in the template", found[1])

    def test_a_retired_logical_id_that_comes_back_fails(self):
        found = errors(BASE, base_retired=["Manager"], head_retired=["Manager"], base_text=self.WITHOUT_MANAGER)
        self.assertEqual(len(found), 1)
        self.assertIn("The retired logical ID Manager is back in the template", found[0])

    def test_since_a_release_an_entry_for_a_resource_that_came_and_went_passes(self):
        self.assertEqual(errors(BASE, head_retired=["Never"], base_is_release=True), [])

    def test_since_a_release_the_other_list_rules_hold(self):
        found = errors(self.WITHOUT_MANAGER, base_retired=["Old"], head_retired=["Role"], base_is_release=True)
        self.assertEqual(found, ["Manager is removed from the template: add it to retired-logical-ids.txt.",
                                 "Old is gone from retired-logical-ids.txt: a retired logical ID stays retired.",
                                 "The retired logical ID Role is back in the template: a stack from before its removal "
                                 "holds another resource under it. Use a new logical ID."])

    def test_the_list_skips_comments_and_empty_lines(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = os.path.join(tmp, "retired.txt")
            with open(path, "w", encoding="utf-8") as f:
                f.write("# why\n\nOld\nOlder  # removed in 2026\n")
            self.assertEqual(check_update.read_retired(path), {"Old", "Older"})


class CommandLine(unittest.TestCase):
    def run_main(self, *argv):
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            code = check_update.main(list(argv))
        return code, out.getvalue()

    def test_the_template_updates_from_itself_with_its_own_list(self):
        code, out = self.run_main("--base-template", check_update.DEFAULT_TEMPLATE,
                                  "--base-retired", check_update.DEFAULT_RETIRED)
        self.assertEqual((code, out), (0, "OK: a stack deployed from the base template can update to this template\n"))

    def test_a_base_branch_without_a_list_has_an_empty_list(self):
        with tempfile.TemporaryDirectory() as tmp:
            retired = os.path.join(tmp, "retired.txt")
            with open(retired, "w", encoding="utf-8") as f:
                f.write("Old\n")
            code, out = self.run_main("--base-template", check_update.DEFAULT_TEMPLATE, "--retired", retired)
        self.assertEqual(code, 1)
        self.assertIn("FAIL: Old is new in retired-logical-ids.txt", out)

    def test_base_is_release_accepts_an_entry_that_the_release_template_lacks(self):
        with tempfile.TemporaryDirectory() as tmp:
            retired = os.path.join(tmp, "retired.txt")
            with open(retired, "w", encoding="utf-8") as f:
                f.write("Old\n")
            code, out = self.run_main("--base-template", check_update.DEFAULT_TEMPLATE, "--retired", retired,
                                      "--base-is-release")
        self.assertEqual((code, out), (0, "OK: a stack deployed from the base template can update to this template\n"))

    def test_a_missing_list_fails(self):
        with tempfile.TemporaryDirectory() as tmp:
            missing = os.path.join(tmp, "retired.txt")
            code, out = self.run_main("--base-template", check_update.DEFAULT_TEMPLATE, "--retired", missing)
        self.assertEqual((code, out), (1, f"FAIL: {missing} is missing\n"))


if __name__ == "__main__":
    unittest.main()
