import hashlib
import json
from pathlib import Path
from tempfile import TemporaryDirectory
import unittest

from release import PACKAGE, prepare


class ReleaseTests(unittest.TestCase):
    def setUp(self):
        temp = TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.dist = Path(temp.name) / "dist"
        self.dist.mkdir()
        self.out = Path(temp.name) / "manifests"
        self.version = v = PACKAGE["version"]
        self.mac = f"Foundling-{v}-macos.dmg"
        self.win = f"Foundling-{v}-windows-x64-setup.exe"
        for name in (self.mac, self.win, f"foundling-{v}-linux-x86_64.tar.gz", f"Foundling-{v}.flatpak"):
            (self.dist / name).write_bytes(name.encode())

    def test_matches_each_package_to_its_own_bytes(self):
        for content in (b"first build", b"after signing"):
            (self.dist / self.win).write_bytes(content)
            prepare(self.dist, self.out)
            base = f"https://github.com/amazynk/foundling/releases/download/v{self.version}"
            cask = (self.out / "macos/foundling.rb").read_text()
            self.assertIn(f'sha256 "{hashlib.sha256(self.mac.encode()).hexdigest()}"', cask)
            self.assertIn(f"{base}/{self.mac}", cask.replace("#{version}", self.version))
            winget = self.out / "winget"
            self.assertEqual(len(list(winget.glob("*.yaml"))), 3)
            for path in winget.glob("*.yaml"):
                self.assertIn("PackageVersion: " + self.version, path.read_text())
            installer = (winget / "Amazynk.Foundling.installer.yaml").read_text()
            self.assertIn(f"InstallerUrl: {base}/{self.win}", installer)
            self.assertIn("InstallerSha256: " + hashlib.sha256(content).hexdigest(), installer)
            data = json.loads((self.dist / "foundling-latest.json").read_bytes())
            self.assertEqual(data["version"], self.version)
            self.assertEqual(data["url"], f"https://github.com/amazynk/foundling/releases/tag/v{self.version}")
            sums = (self.dist / "SHA256SUMS").read_text().splitlines()
            self.assertEqual(len(sums), 5)
            for line in sums:
                digest, name = line.split("  ")
                self.assertEqual(digest, hashlib.sha256((self.dist / name).read_bytes()).hexdigest())

    def test_rejects_extra_missing_and_empty_files_before_writing(self):
        for bad in ("unexpected", "missing", "empty"):
            with self.subTest(bad=bad):
                extra = self.dist / "Foundling-9.9.9-macos.dmg"
                if bad == "unexpected":
                    extra.touch()
                elif bad == "missing":
                    extra.unlink()
                    (self.dist / self.mac).unlink()
                else:
                    (self.dist / self.mac).touch()
                with self.assertRaises(ValueError):
                    prepare(self.dist, self.out)
                self.assertFalse((self.dist / "SHA256SUMS").exists())
                self.assertFalse(self.out.exists())
