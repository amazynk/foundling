"""Exercise the runner's signing gate without a keychain, Apple account or network."""

from pathlib import Path
import shutil
import subprocess
import unittest


@unittest.skipUnless(shutil.which("sh"), "Needs a POSIX shell")
class SigningTests(unittest.TestCase):
    script = Path(__file__).parent / "macos" / "ci-package.sh"
    cert = {"APPLE_CERT_P12_BASE64": "fake", "APPLE_CERT_PASSWORD": "fake"}
    identity = {"APPLE_SIGN_APP_IDENTITY": "example"}
    apple_id = {"APPLE_TEAM_ID": "team", "APPLE_ID": "example", "APPLE_APP_PASSWORD": "fake"}
    api_key = {"APPLE_API_KEY_ID": "id", "APPLE_API_ISSUER": "issuer", "APPLE_API_KEY_P8_BASE64": "fake"}

    def check(self, secrets, event="push"):
        result = subprocess.run(
            [shutil.which("sh"), self.script, "--check"],
            env={"GITHUB_EVENT_NAME": event, **secrets},
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertNotIn("fake", result.stdout + result.stderr)
        return result.returncode

    def test_existing_apple_id_configurations(self):
        for key in ("APPLE_SIGN_APP_IDENTITY", "APPLE_SIGNING_IDENTITY"):
            self.assertEqual(self.check(self.cert | self.apple_id | {key: "example"}), 0)

    def test_complete_api_key_can_replace_apple_id(self):
        self.assertEqual(self.check(self.cert | self.identity | self.api_key), 0)

    def test_only_manual_rehearsals_allow_no_credentials(self):
        self.assertNotEqual(self.check({}), 0)
        self.assertEqual(self.check({}, "workflow_dispatch"), 0)
        self.assertNotEqual(self.check({"REQUIRE_SIGNED_MAC": "true"}, "workflow_dispatch"), 0)

    def test_incomplete_configuration_stops_both_kinds_of_build(self):
        for event in ("push", "workflow_dispatch"):
            all_keys = self.cert | self.identity | self.apple_id
            for missing in all_keys:
                partial = {k: v for k, v in all_keys.items() if k != missing}
                self.assertNotEqual(self.check(partial, event), 0)
            self.assertNotEqual(self.check(all_keys | {"APPLE_API_KEY_ID": "partial"}, event), 0)
