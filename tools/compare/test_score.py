"""Regression checks for the comparison harness, independent of the scanner."""
import hashlib
import json
from pathlib import Path
import tempfile
import unittest

import public
import score


class Comparison(unittest.TestCase):
    def setUp(self):
        case = tempfile.TemporaryDirectory()
        self.addCleanup(case.cleanup)
        self.root = Path(case.name)
        self.out = self.root / "foundling"
        self.out.mkdir()

    def measure(self, originals, saved, missing=()):
        manifest = self.root / "manifest"
        entries = []
        with manifest.open("w") as stream:
            for i, (path, data) in enumerate(originals.items()):
                (self.root / str(i)).write_bytes(data)
                print("target", i, path, sep="\t", file=stream)
            for path, data in saved.items():
                out = self.out / path
                out.parent.mkdir(parents=True, exist_ok=True)
                out.write_bytes(data)
            for path in [*saved, *missing]:
                entries.append(dict(path=path, kind="file", origin="deleted",
                                    size=len(saved.get(path, b"")), recoverability={"tier": "full"}))
        image = self.root / "image"
        image.write_bytes(b"".join(saved.values()))
        (self.root / "foundling-scan.json").write_text(json.dumps([{"files": entries}]))
        return score.score(self.root, image, manifest, self.out, "foundling", "test")

    def test_swapped_files_are_not_good_named_recoveries(self):
        originals = {"A/foo": b"one", "B/foo": b"two", "C/foo": b"bad"}
        result = self.measure(originals, {"A/foo": b"two", "B/foo": b"one"}, ["C/foo"])
        self.assertEqual(result["counts"]["exact"], 2)
        self.assertEqual([r["really"] for r in result["claims"]],
                         ["wrong content", "wrong content", "missing output"])

    def test_repeated_blocks_and_unaligned_eof(self):
        block = b"X" * 512
        result = self.measure({"f": block * 3 + b"tail"}, {"f": block + b"tail"})
        self.assertEqual(result["files"][0]["cover"], 50)
        self.assertEqual(result["files"][0]["on_disk"], 50)
        incomplete = self.measure({"f": block * 200 + b"tail"}, {"f": block * 200})
        self.assertEqual(incomplete["files"][0]["cover"], 99)
        self.assertEqual(incomplete["files"][0]["on_disk"], 99)

    def test_independent_copies_and_missing_fat_initial(self):
        originals = {"A/IMG.JPG": b"abc", "B/IMG.JPG": b"abc"}
        result = self.measure(originals, {"A/_MG.JPG": b"abc", "B/IMG.JPG": b"abc"})
        self.assertEqual([r["copies"] for r in result["files"]], [1, 1])
        self.assertEqual(result["claims"], [])

    def test_reference_at_wrong_offset_gets_no_credit(self):
        data = b"A" * 512 + b"tail"
        disk = self.root / "case.dd"
        disk.write_bytes(data + bytes(512) + data)
        sha = hashlib.sha256(data).hexdigest()
        refs = [dict(file="copy", instance=1, hash=sha, layout="0+516", present=1, runs=1)]
        outputs = [dict(path="elsewhere", hash=sha, start=1028)]
        self.assertFalse(public.compare("carve", disk, refs, outputs)[0]["exact"])
        outputs.append(dict(path="truncated", hash=hashlib.sha256(data[:-1]).hexdigest(), start=0))
        self.assertFalse(public.compare("carve", disk, refs, outputs)[0]["exact"])
        outputs.append(dict(path="complete", hash=sha, start=0))
        self.assertTrue(public.compare("carve", disk, refs, outputs)[0]["exact"])

    def test_one_saved_copy_cannot_satisfy_two_originals(self):
        disk = self.root / "case.dd"
        disk.write_bytes(b"x")
        refs = [dict(file=name, instance=1, hash="abc", present=1, runs="") for name in ("A", "B")]
        outputs = [dict(path="carved", hash="abc")]
        checks = public.compare("dftt", disk, refs, outputs)
        self.assertEqual(sum(r["exact"] for r in checks), 1)

    def test_tags_detect_substitution_and_reordering(self):
        first = b"\nDFR\nFile xbeid.txt ".ljust(512, b" ")
        second = b"\nDFR\nBlock 1 Segment 0 file xbeid.txt ".ljust(512, b" ")
        self.assertTrue(public.tags_match("_BEID.TXT", first + second))
        self.assertFalse(public.tags_match("_BEID.TXT", first + first))
        self.assertFalse(public.tags_match("_BEID.TXT", first + second.replace(b"xbeid", b"other")))

    def test_ambiguous_fat_initial(self):
        result = self.measure({"A": b"one", "B": b"two"}, {"_": b"one"})
        self.assertEqual(result["claims"][0]["really"], "ambiguous original")
