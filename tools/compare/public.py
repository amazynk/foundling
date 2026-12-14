"""Offline recovery benchmark. See docs/recovery-benchmarks.md for the inputs."""
import argparse
from collections import Counter
import csv
import hashlib
import json
import os
from pathlib import Path
import random
import re
import subprocess
import sys
import time

from score import same_identity

TABLES = Path(__file__).with_name("public")


def table(name):
    with (TABLES / name).open(newline="") as source:
        return list(csv.DictReader(source))


def digest(path, algorithm):
    with path.open("rb") as source:
        return hashlib.file_digest(source, algorithm).hexdigest()


def verify_layout(source, ref):
    """Check eligibility from the sectors, independently of the scanner."""
    runs = 0
    next_sector = None
    hasher = hashlib.sha256()
    for piece in ref["layout"].split():
        sector, size = map(int, piece.split("+"))
        runs += int(next_sector != sector)
        next_sector = sector + (size + 511) // 512
        source.seek(sector * 512)
        data = source.read(size)
        # Missing-fragment controls can deliberately end outside the image.
        if len(data) != size and int(ref["present"]):
            raise ValueError(f"short read in {ref}")
        hasher.update(data)
    present = hasher.hexdigest() == ref["hash"]
    if present != bool(int(ref["present"])) or runs != int(ref["runs"]):
        raise ValueError(f"inconsistent reference layout for {ref}")
    return int(ref["layout"].split("+")[0]) * 512


def tags_match(name, data):
    """Check the identifiers in every returned NIST DFR text block."""
    wanted = name.lower().replace("_", "x")
    for i in range(0, len(data), 512):
        head = data[i:i+128]
        if tail := re.match(rb"\nDFR\nTail ([^\n]+)\n", head):
            if len(data) - i >= 512 or tail[1].decode().lower() != wanted:
                return False
        elif tag := re.match(rb"\nDFR\n(?:File |Block (\d+) Segment \d+ file )([^ ]+) ", head):
            if tag[2].decode().lower() != wanted or int(tag[1] or "0") != i // 512:
                return False
        else:
            return False
    return bool(data)


def recover(binary, source, dest, suite, metrics):
    all_files = suite == "dftt" and source.name in ("11.dd", "12.dd")
    options = [source, "--json", "--no-questions", "--what", "deleted", "--media", "card",
               "--carve" if suite == "carve" or all_files else "--no-carve"]
    if all_files:
        options.append("--all")
    dest.mkdir()

    def run(command, *args):
        log = dest / (command + ".log")
        report = dest / (command + ".json")
        argv = [binary, command, *options, "-v", *args]
        start = time.monotonic()
        peak = None
        # wait4 reports this child's peak, unlike RUSAGE_CHILDREN which
        # carries the highest peak forward into later, smaller cases.
        with log.open("wb") as err, report.open("wb") as out, subprocess.Popen(
                argv, stdout=out, stderr=err) as child:
            if hasattr(os, "wait4"):
                _, status, usage = os.wait4(child.pid, 0)
                child.returncode = os.waitstatus_to_exitcode(status)
                if sys.platform in ("darwin", "linux"):
                    peak = usage.ru_maxrss * (1 if sys.platform == "darwin" else 1024)
            if child.wait() != 0:
                raise subprocess.CalledProcessError(child.returncode, argv)
        seconds = time.monotonic() - start
        reads = re.findall(rb"^\[INFO\s+foundling::logging\] source_bytes_read=(\d+)$",
                           log.read_bytes(), re.MULTILINE)
        metrics[command] = dict(seconds=seconds, peak_rss_bytes=peak,
                                logical_bytes_read=sum(map(int, reads)) if reads else None)
        return json.loads(report.read_bytes())

    scanned = run("scan")
    index = {(v["number"], e["id"]): e for v in scanned for e in v["files"]}
    saved = run("recover", "--to", dest / "files")
    if saved["skipped_duplicates"] or saved.get("failed") or saved.get("incomplete"):
        raise ValueError(f"check the recovery log for {source}")
    seen = set()
    for volume in saved["sections"]:
        for item in volume["files"]:
            key = (volume["number"], item["id"])
            entry = index[key]
            path = (Path(volume["destination"]) / item["path"]).resolve()
            if (not path.is_relative_to(dest) or path in seen or entry["path"] != item["path"]
                    or entry["recoverability"] != item["recoverability"]
                    or entry["size"] != path.stat().st_size):
                raise ValueError(f"scan and saved output disagree at {path}")
            seen.add(path)
            start = entry["extents"][0]["offset"] if entry["extents"] else None
            yield dict(volume=key[0], path=item["path"], start=start, origin=entry["origin"],
                       tier=item["recoverability"]["tier"], confidence=entry.get("confidence"),
                       hash=digest(path, "md5" if suite == "dftt" else "sha256"),
                       tags=tags_match(entry["name"], path.read_bytes())
                       if suite == "dfr" and entry["name"].lower().endswith(".txt") else None)


def compare(suite, source, refs, outputs):
    """Match instances once. Never award an embedded copy at another offset."""
    rows = []
    used = set()
    with source.open("rb") as stream:
        for ref in refs:
            start = verify_layout(stream, ref) if suite == "carve" else None
            candidates = [i for i, o in enumerate(outputs) if i not in used and
                          (o["start"] == start if suite == "carve" else o["hash"] == ref["hash"])]
            exact = [i for i in candidates if outputs[i]["hash"] == ref["hash"]]
            path_match = [i for i in exact if same_identity(outputs[i]["path"], ref["file"])]
            winner = next(iter(path_match or exact), None)
            if winner is not None:
                used.add(winner)
            if suite == "carve":
                for i in candidates:
                    outputs[i]["matches_original"] = i in exact
            rows.append(dict(file=ref["file"], instance=int(ref["instance"]),
                             present=bool(int(ref["present"])), runs=int(ref["runs"] or 0),
                             exact=winner is not None, path_match=bool(path_match), output=winner))
    return rows


def jpeg_layouts(photo, other):
    """Controlled layouts using two public originals and deterministic gaps."""
    for label in ("continuous", "gap", "zero", "random", "other-jpeg", "large-gap",
                  "backward", "random-backward", "three", "random-three"):
        pieces = [(0, photo[:24576]), (65536, photo[24576:])]
        if label == "continuous":
            pieces = [(0, photo)]
        elif label.endswith("backward"):
            pieces = [(65536, photo[:24576]), (0, photo[24576:])]
        elif label.endswith("three"):
            pieces = [(0, photo[:16384]), (65536, photo[16384:36864]), (131072, photo[36864:])]
        elif label == "large-gap":
            pieces = [(0, photo[:24576]), (10 << 20, photo[24576:])]
        n = (1 << 20) + max(pos + len(data) for pos, data in pieces)
        disk = bytearray([0 if label == "zero" else 0x87]) * n
        if label.startswith("random"):
            disk = bytearray(random.Random(2811).randbytes(n))
        base = 1 << 19
        if label == "other-jpeg":
            disk[base + 24576:base + 65536] = other[:40960]
        for pos, data in pieces:
            disk[base + pos:base + pos + len(data)] = data
        yield label, disk, base + pieces[0][0]


def public_jpegs(images):
    originals = {"02010026.jpg": "6ae594d44bfa5e51babc212fc9b45fa020353b5e4699ad8ee0e6bf5762763f60",
                 "09260002.jpg": "4f99dcc33967f1739a4448e9ec61ad85e3b20b4a1e70a63a62ae69d66b42ed5a"}
    for name, reference in originals.items():
        path = images / name
        if not path.is_file() or path.is_symlink() or digest(path, "sha256") != reference:
            raise ValueError(f"missing or incorrect original {path}")
    return originals


def jpeg_trials(root, images, binary):
    originals = public_jpegs(images)
    rows = []
    for name, reference in originals.items():
        other = next(k for k in originals if k != name)
        for label, disk, start in jpeg_layouts((images / name).read_bytes(), (images / other).read_bytes()):
            source = root / f"{name}-{label}.dd"
            source.write_bytes(disk)
            metrics = {}
            outputs = list(recover(binary, source, root / source.stem, "carve", metrics))
            exact = any(o["start"] == start and o["hash"] == reference for o in outputs)
            rows.append(dict(photo=name, layout=label, exact=exact, outputs=outputs, metrics=metrics))
    (root / "results.json").write_text(json.dumps(rows, indent=2) + "\n")
    print(f"Exact {sum(r['exact'] for r in rows)}/{len(rows)}")


def recut_layouts(data):
    """Vary the widths independently of the published three-run layouts."""
    for x, y in ((8, 8), (10, 11), (8, 13), (17, 6)):
        cut = (x + y) * 512
        if cut >= len(data):
            raise ValueError("not enough data for three runs")
        pieces = {"A": data[:x * 512], "B": data[x * 512:cut], "C": data[cut:]}
        for order in ("ACB", "BAC", "CBA"):
            disk = bytearray([0x65]) * (127 * 512)
            layout = {}
            for piece in order:
                layout[piece] = f"{len(disk) // 512}+{len(pieces[piece])}"
                disk.extend(pieces[piece])
                disk.extend(bytes(-len(disk) % 512))
            disk.extend(bytes([0x57]) * (255 * 512))
            yield f"{order}-{x}-{y}", disk, " ".join(layout[p] for p in "ABC")


def recut_trials(root, images, binary):
    originals = {name: ((images / name).read_bytes(), sha) for name, sha in public_jpegs(images).items()}
    ref = next(r for r in table("originals.csv") if r["image"] == "L0_Documents.dd" and r["file"] == "D3.xlsx")
    source = images / ref["image"]
    expected = next(r["sha256"] for r in table("images.csv") if r["image"] == source.name)
    if not source.is_file() or source.is_symlink() or digest(source, "sha256") != expected:
        raise ValueError(f"missing or incorrect test image {source}")
    with source.open("rb") as stream:
        stream.seek(verify_layout(stream, ref))
        originals[ref["file"]] = stream.read(int(ref["layout"].split("+")[1])), ref["hash"]
    rows = []
    for name, (data, sha) in originals.items():
        for label, disk, layout in recut_layouts(data):
            path = root / f"{name}-{label}.dd"
            path.write_bytes(disk)
            metrics = {}
            outputs = list(recover(binary, path, root / path.stem, "carve", metrics))
            reference = dict(file=name, hash=sha, layout=layout, instance=1, present=1, runs=3)
            check, = compare("carve", path, [reference], outputs)
            rows.append(dict(file=name, order=label, layout=layout, exact=check["exact"],
                             outputs=outputs, metrics=metrics))
    (root / "results.json").write_text(json.dumps(rows, indent=2) + "\n")
    print(f"Exact {sum(r['exact'] for r in rows)}/{len(rows)}")
    print("Full at known starts", Counter(o["matches_original"] for r in rows for o in r["outputs"]
                                          if o["tier"] == "full" and "matches_original" in o))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, required=True)
    parser.add_argument("--images", type=Path, required=True)
    parser.add_argument("--out", type=Path, required=True)
    parser.add_argument("--suite", choices=["carve", "dfr", "dftt", "jpeg", "recut"], required=True)
    args = parser.parse_args()
    root = args.out.resolve()
    root.mkdir(parents=True, exist_ok=False)
    if args.suite == "jpeg":
        jpeg_trials(root, args.images, args.binary.resolve())
        return
    if args.suite == "recut":
        recut_trials(root, args.images, args.binary.resolve())
        return
    refs = table("originals.csv")
    results = []
    for image in table("images.csv"):
        if image["suite"] != args.suite:
            continue
        source = args.images.resolve() / image["image"]
        if not source.is_file() or source.is_symlink() or digest(source, "sha256") != image["sha256"]:
            raise ValueError(f"missing or incorrect test image {source}")
        named = [ref for ref in refs if ref["image"] == source.name]
        start = time.monotonic()
        metrics = {}
        outputs = list(recover(args.binary.resolve(), source, root / source.stem, args.suite, metrics))
        duration = time.monotonic() - start
        checks = compare(args.suite, source, named, outputs)
        duplicates = len(outputs) - len({o["hash"] for o in outputs})
        results.append(dict(image=source.name, image_bytes=source.stat().st_size, seconds=duration,
                            metrics=metrics, repeat_payloads=duplicates, outputs=outputs, references=checks))
        eligible = [row for row in checks if row["present"]]
        tags = [o["tags"] for o in outputs if o["tags"] is not None]
        score = (f"{sum(tags)}/{len(tags)} consistent tag sequences" if args.suite == "dfr" else
                 f"{sum(r['exact'] for r in eligible)}/{len(eligible)} exact")
        print(f"{source.name}  {score}  {duration:.2f}s", flush=True)

    (root / "results.json").write_text(json.dumps(results, indent=2) + "\n")
    rows = [r for im in results for r in im["references"] if r["present"]]
    files = [o for im in results for o in im["outputs"]]
    for command in ("scan", "recover"):
        measurements = [im["metrics"][command] for im in results]
        seconds = sum(m["seconds"] for m in measurements)
        peak = [m["peak_rss_bytes"] for m in measurements]
        reads = [m["logical_bytes_read"] for m in measurements]
        print(command, f"{seconds:.2f}s", "peak RSS bytes", max(peak) if None not in peak else "unknown",
              "logical bytes read", sum(reads) if None not in reads else "unknown")
    print("Repeated payloads within images", sum(im["repeat_payloads"] for im in results))
    if args.suite == "dfr":
        print("Returned text files by tier and tag consistency",
              Counter((o["tier"], o["tags"]) for o in files if o["tags"] is not None))
    else:
        print(f"Exact {sum(r['exact'] for r in rows)}/{len(rows)}")
    if args.suite == "carve":
        print("By runs and exact match", Counter((r["runs"], r["exact"]) for r in rows))
        print("Full at known starts", Counter(o["matches_original"] for o in files
                                              if o["tier"] == "full" and "matches_original" in o))
        print("Full at other starts", sum(o["tier"] == "full" and "matches_original" not in o for o in files))


if __name__ == "__main__":
    main()
