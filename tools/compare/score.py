#!/usr/bin/env python3
"""Score one recovery tool's output on one scenario, by content.

    score.py <corpus> <image> <manifest> <tool output dir> <tool> <scenario> > result.json
    score.py --table result1.json result2.json ...   # Markdown tables

Every output file is compared with the files the scenario hid on the drive
(see the manifests written by make-fat-images.sh / compare-mkimages):

  exact       SHA-256 equal to the original
  complete+   the whole original, followed by extra bytes (PhotoRec and
              foremost often round up to a block; most viewers still open it)
  partial     not whole: the share of the original's 512-byte blocks that the
              output holds (at 512-byte steps from the file's start)
  embedded    the output is a piece of an original (e.g. a JPEG's EXIF
              thumbnail, a frame of a video): not garbage, but not the file
  junk        matches nothing that was on the drive

For each lost file ("target" in the manifest) the best output counts. Names,
folders and dates are checked on the best exact output: name = same file
name (case-insensitive); name~ = same except the first letter, which FAT
loses on deleted 8.3 entries; folder = the output sits in the original
folder path; date = modification time within a day of the original's
(time zones differ in how tools read FAT's local times).

For Foundling, its own verdict per file (`scan --json`: full / partial) is
also checked against the restored copy, when <output dir>/../foundling-scan.json
exists (run-all.sh writes it).

"on disk" is an upper bound: the share of the original's 512-byte blocks
still somewhere on the image, at 512-byte alignment.
"""
from collections import Counter, defaultdict
import hashlib
import json
import os
import sys
from pathlib import Path

BLOCK = 512
SKIP_NAMES = {"report.xml", "audit.txt", "photorec.log", "photorec.ses", "out.txt"}


def blocks(data):
    return [hashlib.blake2b(data[i:i + BLOCK], digest_size=12).digest()
            for i in range(0, len(data), BLOCK)]


def load_manifest(corpus, path):
    items = []
    for line in Path(path).read_text().splitlines():
        if not line.strip():
            continue
        cols = line.split("\t")
        role, rel, drive = cols[:3]
        data = (Path(corpus) / rel).read_bytes()
        date = int(cols[3]) if len(cols) > 3 else int((Path(corpus) / rel).stat().st_mtime)
        items.append({
            "role": role, "corpus": rel, "drive": drive, "data": data, "date": date,
            "sha": hashlib.sha256(data).hexdigest(), "blocks": blocks(data),
        })
    return items


def on_disk(image, items):
    """Upper bound only. Membership cannot establish file order or ownership."""
    want = set()
    tails = defaultdict(set)
    for it in items:
        want.update(it["blocks"])
        data = it.get("data", b"")
        length = len(data) % BLOCK
        if length:
            tail = data[-length:]
            tails[tail[0]].add(length)
    found = Counter()
    with open(image, "rb") as f:
        while chunk := f.read(BLOCK * 8192):
            for i in range(0, len(chunk), BLOCK):
                sector = chunk[i:i + BLOCK]
                # A final partial sector can have arbitrary bytes past EOF.
                for length in (BLOCK, *tails.get(sector[0], ())):
                    if length <= len(sector):
                        h = hashlib.blake2b(sector[:length], digest_size=12).digest()
                        if h in want:
                            found[h] += 1
    for it in items:
        need = Counter(it["blocks"])
        n = need.total()
        it["on_disk"] = 100 * (found & need).total() // n if n else 100


def same_identity(path, expected):
    """Allow only FAT's missing initial, never an arbitrary suffix."""
    def part(a, b):
        return a == b or (a.startswith("_") and a[1:] == b[1:])
    a = Path(path.casefold()).parts
    b = Path(expected.casefold()).parts
    return len(a) == len(b) and all(part(x, y) for x, y in zip(a, b))


def strip_first(name):
    return name[1:].lower()


def score(corpus, image, manifest, outdir, tool, scenario):
    items = load_manifest(corpus, manifest)
    on_disk(image, items)
    by_sha = defaultdict(list)
    for it in items:
        by_sha[it["sha"]].append(it)
    outputs = []
    for root, _, files in os.walk(outdir):
        for fn in files:
            if fn in SKIP_NAMES:
                continue
            p = Path(root) / fn
            outputs.append(p)
    results = {it["drive"]: {"best": "missing", "cover": 0, "outputs": []} for it in items}
    counts = {"outputs": len(outputs), "exact": 0, "complete+": 0, "partial": 0, "embedded": 0, "junk": 0}
    junk_kinds = {}
    verdicts = []
    for p in sorted(outputs):
        data = p.read_bytes()
        rel = str(p.relative_to(outdir))
        mtime = int(p.stat().st_mtime)
        sha = hashlib.sha256(data).hexdigest()
        # Preserve separate instances of identical payloads. Prefer a
        # matching path, then a still-unmatched copy of the same bytes.
        it = min(by_sha[sha], key=lambda row: (
            any(x[0] == "exact" for x in results[row["drive"]]["outputs"]),
            not same_identity(rel, row["drive"]),
        ), default=None)
        verdicts.append((rel, "pending", len(data)))
        if it:
            verdicts[-1] = (rel, "exact " + it["role"], len(data))
            counts["exact"] += 1
            results[it["drive"]]["outputs"].append(("exact", 100, rel, mtime))
            continue
        hit = next((it for it in items if len(data) > len(it["data"]) and data.startswith(it["data"])), None)
        if hit:
            verdicts[-1] = (rel, "complete+", len(data))
            counts["complete+"] += 1
            results[hit["drive"]]["outputs"].append(("complete+", 100, rel, mtime))
            continue
        ob = Counter(blocks(data))
        best, cover = None, 0.0
        for it in items:
            if not it["blocks"] or not ob:
                continue
            c = (Counter(it["blocks"]) & ob).total() / len(it["blocks"])
            if c > cover:
                best, cover = it, c
        percent = min(99, int(100 * cover))
        verdicts[-1] = (rel, f"partial: {percent}% of {best['drive'] if best else '-'}", len(data))
        if best and cover >= 0.05:
            counts["partial"] += 1
            results[best["drive"]]["outputs"].append(("partial", percent, rel, mtime))
            continue
        if len(data) >= 64 and len(data) < (4 << 20) and any(data in it["data"] for it in items):
            counts["embedded"] += 1
            continue
        counts["junk"] += 1
        ext = p.suffix.lower() or "(none)"
        junk_kinds[ext] = junk_kinds.get(ext, 0) + 1

    claims = check_claims(outdir, items, verdicts)
    rank = {"exact": 3, "complete+": 2, "partial": 1, "missing": 0}
    per_file = []
    for it in items:
        r = results[it["drive"]]
        outs = sorted(r["outputs"], key=lambda o: (rank[o[0]], o[1]), reverse=True)
        best = outs[0] if outs else ("missing", 0, None, None)
        drive_parent, drive_name = os.path.split(it["drive"])
        entry = {
            "drive": it["drive"], "role": it["role"], "on_disk": it["on_disk"],
            "best": best[0], "cover": best[1], "output": best[2], "copies": len(outs),
        }
        if best[0] in ("exact", "complete+"):
            out_parent, out_name = os.path.split(best[2])
            entry["name"] = ("yes" if out_name.lower() == drive_name.lower()
                             else "first letter lost" if strip_first(out_name) == strip_first(drive_name)
                             and out_name[0] == "_" else "no")
            norm = lambda s: [x.lower() for x in s.split("/") if x]
            dp, op = norm(drive_parent), norm(out_parent)
            same = lambda a, b: a == b or (a[:1] == "_" and a[1:] == b[1:])
            entry["folder"] = ("n/a" if not dp else "yes" if len(op) >= len(dp) and all(
                same(a, b) for a, b in zip(op[-len(dp):], dp)) else "innermost" if op and same(op[-1], dp[-1]) else "no")
            entry["date"] = "yes" if abs(best[3] - it["date"]) <= 86400 else "no"
        per_file.append(entry)
    return {"tool": tool, "scenario": scenario, "counts": counts, "junk_kinds": junk_kinds, "files": per_file,
            "claims": claims}


def check_claims(outdir, items, verdicts):
    """Foundling only: compare what `scan --json` said about each file
    (intact / partly overwritten) with what its restored copy really is."""
    scan = Path(outdir).parent / "foundling-scan.json"
    if Path(outdir).name != "foundling" or not scan.exists():
        return []
    vols = json.loads(scan.read_text())
    out = []
    used = set()
    for v in vols:
        for f in v.get("files", []):
            if f.get("kind") != "file" or f.get("origin") == "live":
                continue
            tier = (f.get("recoverability") or {}).get("tier")
            if tier == "name_only":
                continue
            path = f["path"]
            prefix = f"volume-{v['number']}/" if len(vols) > 1 else ""
            hits = [(rel, size) for rel, _, size in verdicts
                    if rel not in used and rel.casefold() == (prefix + path).casefold()]
            if len(hits) != 1:
                really = "ambiguous output" if hits else "missing output"
            else:
                rel, size = hits[0]
                used.add(rel)
                digest = hashlib.sha256((Path(outdir) / rel).read_bytes()).hexdigest()
                if f["origin"] == "carved":
                    # No surviving path. Only check the payload against lost files.
                    matches = [it for it in items if it["role"] in ("target", "lost") and it["sha"] == digest]
                else:
                    matches = [it for it in items if it["role"] in ("target", "lost") and same_identity(path, it["drive"])]
                if size != f.get("size"):
                    really = "wrong size"
                elif not matches:
                    really = "no corresponding original"
                elif len(matches) > 1:
                    really = "ambiguous original"
                else:
                    really = "exact" if digest == matches[0]["sha"] else "wrong content"
            # Unverified is an abstention, not a claim of damage.
            if ((tier == "full" and really != "exact")
                    or (tier in ("partial", "damaged") and really == "exact")
                    or really in ("missing output", "ambiguous output")):
                out.append({"path": path, "said": tier, "really": really})
    return out


def summarize(res, role):
    fs = [f for f in res["files"] if f["role"] == role]
    s = {"n": len(fs), "exact": 0, "complete+": 0, "partial": 0, "missing": 0, "name": 0, "folder": 0, "date": 0,
         "recoverable": sum(f["on_disk"] == 100 for f in fs), "innermost": 0}
    for f in fs:
        s[f["best"]] += 1
        if f.get("name") in ("yes", "first letter lost"):
            s["name"] += 1
        if f.get("folder") == "yes":
            s["folder"] += 1
        if f.get("folder") == "innermost":
            s["innermost"] += 1
        if f.get("date") == "yes":
            s["date"] += 1
    return s


def table(paths):
    res = [json.loads(Path(p).read_text()) for p in paths]
    print("| Scenario | Tool | Lost files (whole on disk) | Exact | Whole + extra bytes | Partial | Missing "
          "| Name kept | Folder kept | Date kept | Other outputs: real files / pieces / junk |")
    print("|---|---|---|---|---|---|---|---|---|---|---|")
    for r in res:
        s = summarize(r, "target")
        o = summarize(r, "other")
        c = r["counts"]
        real_other = o["exact"] + o["complete+"]
        print(f"| {r['scenario']} | {r['tool']} | {s['n']} ({s['recoverable']}) | {s['exact']} | {s['complete+']} "
              f"| {s['partial']} | {s['missing']} | {s['name']} | {s['folder']}{' (+' + str(s['innermost']) + ' innermost only)' if s['innermost'] else ''} | {s['date']} "
              f"| {real_other} / {c['embedded']} / {c['junk']} |")
    print()
    print("Per file (best output for each lost file):")
    print()
    scen = None
    for r in res:
        if r["scenario"] != scen:
            scen = r["scenario"]
            print(f"\n**{scen}**\n")
            tools = [x for x in res if x["scenario"] == scen]
            print("| File (on disk %) | " + " | ".join(t["tool"] for t in tools) + " |")
            print("|---|" + "---|" * len(tools))
            for i, f in enumerate(r["files"]):
                if f["role"] != "target":
                    continue
                cells = []
                for t in tools:
                    g = t["files"][i]
                    cell = g["best"] if g["best"] != "partial" else f"partial {g['cover']}%"
                    if g["best"] in ("exact", "complete+"):
                        flags = [k for k in ("name", "folder", "date") if g.get(k) == "yes"]
                        if g.get("folder") == "innermost":
                            flags.append("folder~")
                        if g.get("name") == "first letter lost":
                            flags.insert(0, "name~")
                        cell += " (" + ",".join(flags) + ")" if flags else ""
                    if g["copies"] > 1:
                        cell += f" x{g['copies']}"
                    cells.append(cell)
                print(f"| {f['drive']} ({f['on_disk']}%) | " + " | ".join(cells) + " |")
    print("\nFoundling's own verdicts (scan --json) that disagree with the restored copy:\n")
    for r in res:
        for c in r.get("claims", []):
            print(f"- {r['scenario']}: `{c['path']}` said **{c['said']}**, restored copy is {c['really']}")


if __name__ == "__main__":
    if sys.argv[1] == "--table":
        table(sys.argv[2:])
    else:
        print(json.dumps(score(*sys.argv[1:7]), indent=1))
