"""Prepare the four finished downloads for review. Requires Python 3.11+."""

import argparse
import hashlib
import json
from pathlib import Path
import re
import tomllib

HERE = Path(__file__).resolve().parent
PACKAGE = tomllib.loads((HERE.parent / "Cargo.toml").read_text())["workspace"]["package"]


def sha256(path):
    with path.open("rb") as file:
        return hashlib.file_digest(file, "sha256").hexdigest()


def prepare(dist, manifests):
    version = PACKAGE["version"]
    if not re.fullmatch(r"\d+\.\d+\.\d+", version):
        raise ValueError(f"expected a numeric release version, got {version!r}")
    mac = f"Foundling-{version}-macos.dmg"
    win = f"Foundling-{version}-windows-x64-setup.exe"
    downloads = {mac, win, f"Foundling-{version}.flatpak", f"foundling-{version}-linux-x86_64.tar.gz"}
    feed = "foundling-latest.json"
    sums = "SHA256SUMS"
    unexpected = {f.name for f in dist.iterdir()} - downloads - {feed, sums}
    if unexpected:
        raise ValueError(f"unexpected release files: {sorted(unexpected)}")
    for name in downloads | {feed, sums}:
        path = dist / name
        if path.is_symlink() or (name in downloads and (not path.is_file() or not path.stat().st_size)):
            raise ValueError(f"missing, linked or empty release file: {name}")

    hashes = {name: sha256(dist / name) for name in downloads}
    templates = [(HERE / "macos/foundling.rb.in", mac)]
    for suffix in ("", ".installer", ".locale.en-US"):
        templates.append((HERE / f"windows/winget/Amazynk.Foundling{suffix}.yaml.in", win))
    for template, asset in templates:
        out = manifests / template.parent.name / template.stem
        out.parent.mkdir(exist_ok=True, parents=True)
        text = template.read_text(encoding="utf-8")
        text = text.replace("@VERSION@", version).replace("@SHA256@", hashes[asset])
        out.write_text(text, encoding="utf-8", newline="\n")

    data = {"version": version, "url": f"{PACKAGE['repository']}/releases/tag/v{version}", "notes": ""}
    (dist / feed).write_bytes((json.dumps(data) + "\n").encode())
    hashes[feed] = sha256(dist / feed)
    lines = [f"{digest}  {name}\n" for name, digest in sorted(hashes.items())]
    (dist / sums).write_bytes("".join(lines).encode())


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("downloads", type=Path)
    parser.add_argument("manifests", type=Path)
    args = parser.parse_args()
    prepare(args.downloads, args.manifests)
