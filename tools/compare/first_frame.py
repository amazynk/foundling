"""Compare the first decoded frame of a non-exact CFReDS output with its original."""
import argparse
from collections import Counter
import json
from pathlib import Path
import subprocess

from public import digest, table


def frame(path, stream):
    codec = "rawvideo" if stream == "v" else "pcm_s16le"
    command = ["ffmpeg", "-hide_banner", "-loglevel", "error", "-nostdin",
               "-protocol_whitelist", "file", "-threads", "1", "-i", path,
               "-map", f"0:{stream}:0", f"-frames:{stream}", "1", "-threads", "1",
               f"-c:{stream}", codec, "-f", "framehash", "-hash", "sha256", "pipe:1"]
    try:
        output = subprocess.run(command, capture_output=True, timeout=30)
    except subprocess.TimeoutExpired:
        return None
    if output.returncode:
        return None
    for line in output.stdout.decode().splitlines():
        if line.startswith("0,"):
            return line.split(",")[-1].strip()
    return None


def checked(root, name, expected):
    path = (root / name).resolve()
    if not path.is_relative_to(root) or not path.is_file() or digest(path, "sha256") != expected:
        raise ValueError(f"missing or changed file {path}")
    return path


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--run", type=Path, required=True, help="output of public.py --suite carve")
    parser.add_argument("--originals", type=Path, required=True, help="NIST test files, in one directory")
    args = parser.parse_args()
    root = args.run.resolve()
    originals = args.originals.resolve()
    refs = {(r["image"], int(r["layout"].split("+")[0]) * 512): r
            for r in table("originals.csv") if r["layout"]}
    version = subprocess.check_output(["ffmpeg", "-version"], text=True).splitlines()[0]
    rows = []
    known = {}
    for im in json.loads((root / "results.json").read_text()):
        image = im["image"]
        family = image.split("_")[-1].removesuffix(".dd")
        if family not in ("Graphic", "Video", "Audio"):
            continue
        stream = "a" if family == "Audio" else "v"
        for result in im["outputs"]:
            if result.get("matches_original") is not False:
                continue
            ref = refs[image, result["start"]]
            name = ref["file"]
            original = checked(originals, name, ref["hash"])
            relative = Path(image).with_suffix("") / "files" / result["path"]
            copy = checked(root, relative, result["hash"])
            if name not in known:
                known[name] = frame(original, stream)
            actual = frame(copy, stream)
            if not known[name]:
                verdict = "reference unavailable"
            elif not actual:
                verdict = "no frame"
            else:
                verdict = "same" if actual == known[name] else "different"
            rows.append(dict(image=image, file=name, family=family, present=bool(int(ref["present"])),
                             path=result["path"], first_frame=verdict))
    (root / "frames.json").write_text(json.dumps({"decoder": version, "rows": rows}, indent=2) + "\n")
    print(version)
    print(Counter((r["family"], r["first_frame"]) for r in rows))


if __name__ == "__main__":
    main()
