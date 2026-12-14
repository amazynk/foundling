//! Builds scenarios 5-7 of the recovery comparison (docs/comparison.md):
//! exFAT, NTFS and ext4 drives holding the real files from
//! `make-corpus.sh`, with files deleted the way each system deletes them.
//!
//! There is no tool that writes exFAT or NTFS (and deletes from it) without
//! mounting, so these two use Foundling's test kit, whose writers are
//! independent of Foundling's readers and checked against `fsck.exfat`,
//! `ntfsinfo` and `ntfscat` (see crates/foundling-testkit). ext4 is made by
//! the real `mke2fs` and `debugfs`.
//!
//!     compare-mkimages <corpus dir> <out dir>
//!
//! Writes `<out>/NAME.img` and `<out>/NAME.manifest` (see make-fat-images.sh).
//! A manifest line can carry a 4th column: the date the volume records for
//! the file, as Unix seconds, when it differs from the corpus file's.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use foundling_testkit::exfat::{self, ExfatImage};
use foundling_testkit::ext::ExtImage;
use foundling_testkit::ntfs::{self, NtfsImage, Piece};

struct Manifest(String);

impl Manifest {
    fn add(&mut self, role: &str, corpus: &str, drive: &str, date: Option<i64>) {
        write!(self.0, "{role}\t{corpus}\t{drive}").unwrap();
        if let Some(d) = date {
            write!(self.0, "\t{d}").unwrap();
        }
        self.0.push('\n');
    }
}

fn read(corpus: &Path, rel: &str) -> Vec<u8> {
    std::fs::read(corpus.join(rel)).unwrap_or_else(|e| panic!("{rel}: {e}"))
}

fn base(rel: &str) -> &str {
    rel.rsplit('/').next().unwrap()
}

fn main() {
    let args: Vec<PathBuf> = std::env::args_os().skip(1).map(PathBuf::from).collect();
    let (corpus, out) = (&args[0], &args[1]);
    std::fs::create_dir_all(out).unwrap();
    exfat_card(corpus, out);
    ntfs_drive(corpus, out);
    ext4_drive(corpus, out);
}

/// 5: an exFAT card (camera folders plus a documents folder), some photos
/// and a video deleted, one photo stored in two pieces, a whole folder
/// deleted. Windows-style deletion: entries marked unused, bitmap freed,
/// FAT chains left as they were.
fn exfat_card(corpus: &Path, out: &Path) {
    // exFAT entries get one fixed time: 2024-06-01 12:30:10 (local).
    let date = Some(1_717_245_010);
    let mut m = Manifest(String::new());
    let mut img = ExfatImage::format(128 << 20, 32 * 1024, "EOS_DIGITAL");
    let dcim = img.mkdir(img.root(), "DCIM", 1);
    let cam = img.mkdir(dcim, "100CANON", 1);
    let docs = img.mkdir(img.root(), "Documents", 1);
    let mut nodes = Vec::new();
    for f in ["photos/IMG_0001.JPG", "photos/IMG_0002.JPG", "photos/IMG_0003.JPG", "photos/IMG_0004.JPG", "photos/IMG_0005.JPG"]
    {
        nodes.push((f, img.add_file(cam, base(f), &read(corpus, f), exfat::Layout::Contiguous)));
    }
    let mvi = img.add_file(cam, "MVI_0009.MP4", &read(corpus, "videos/MVI_0009.MP4"), exfat::Layout::Contiguous);
    // A gap, a live photo after it, then a photo that fills the gap and
    // goes on after the live one.
    let filler = img.add_file(cam, "IMG_0101.JPG", &read(corpus, "photos/IMG_0101.JPG"), exfat::Layout::Contiguous);
    let live = img.add_file(cam, "IMG_0102.JPG", &read(corpus, "photos/IMG_0102.JPG"), exfat::Layout::Contiguous);
    let gap = img.clusters(filler).to_vec();
    img.delete(filler);
    let end = img.clusters(live).last().copied().unwrap() + 1;
    let data = read(corpus, "photos/IMG_0301.JPG");
    let n = data.len().div_ceil(32 * 1024) as u32;
    let mut chain = gap.clone();
    chain.extend(end..end + (n - gap.len() as u32));
    let frag = img.add_file(cam, "IMG_0301.JPG", &data, exfat::Layout::Chain(chain));
    let mut docs_files = Vec::new();
    for f in ["docs/Quarterly report.docx", "docs/Invoice 2024-06.pdf", "docs/Budget 2024.xlsx", "music/01 Morning.mp3"] {
        docs_files.push(f);
        img.add_file(docs, base(f), &read(corpus, f), exfat::Layout::Contiguous);
    }
    img.delete(nodes[1].1);
    img.delete(nodes[3].1);
    img.delete(mvi);
    img.delete(frag);
    img.delete(docs);
    for (i, (f, _)) in nodes.iter().enumerate() {
        let role = if i == 1 || i == 3 { "target" } else { "other" };
        m.add(role, f, &format!("DCIM/100CANON/{}", base(f)), date);
    }
    m.add("target", "videos/MVI_0009.MP4", "DCIM/100CANON/MVI_0009.MP4", date);
    m.add("target", "photos/IMG_0301.JPG", "DCIM/100CANON/IMG_0301.JPG", date);
    m.add("gone", "photos/IMG_0101.JPG", "DCIM/100CANON/IMG_0101.JPG", date);
    m.add("other", "photos/IMG_0102.JPG", "DCIM/100CANON/IMG_0102.JPG", date);
    for f in docs_files {
        m.add("target", f, &format!("Documents/{}", base(f)), date);
    }
    std::fs::write(out.join("s5-exfat-deleted.img"), img.into_mbr_disk(4 << 20)).unwrap();
    std::fs::write(out.join("s5-exfat-deleted.manifest"), m.0).unwrap();
}

/// The first free cluster after every file's data.
fn ntfs_end(img: &NtfsImage, nodes: &[ntfs::Node]) -> u64 {
    nodes.iter().flat_map(|&n| img.clusters(n)).max().unwrap() + 1
}

/// 6: an NTFS drive with documents in folders, two of them fragmented,
/// some deleted and a whole folder deleted.
fn ntfs_drive(corpus: &Path, out: &Path) {
    let date = Some(1_717_243_200); // the test kit's NTFS clock starts at 2024-06-01 12:00 UTC
    let cs = 4096u64;
    let mut m = Manifest(String::new());
    let mut img = NtfsImage::format(128 << 20, cs, "DATA");
    let docs = img.mkdir(img.root(), "Documents");
    let work = img.mkdir(docs, "Work");
    let personal = img.mkdir(docs, "Personal");
    let pics = img.mkdir(img.root(), "Pictures");
    let mut all = Vec::new();
    let add = |img: &mut NtfsImage, all: &mut Vec<ntfs::Node>, dir, rel: &str, layout| {
        let n = img.add_file(dir, base(rel), &read(corpus, rel), layout);
        all.push(n);
        n
    };
    let report = add(&mut img, &mut all, work, "docs/Quarterly report.docx", ntfs::Layout::Contiguous);
    let invoice = add(&mut img, &mut all, work, "docs/Invoice 2024-06.pdf", ntfs::Layout::Contiguous);
    add(&mut img, &mut all, work, "misc/budget.csv", ntfs::Layout::Contiguous);
    add(&mut img, &mut all, work, "docs/Thesis draft.docx", ntfs::Layout::Contiguous);
    add(&mut img, &mut all, personal, "docs/Old letter.doc", ntfs::Layout::Contiguous);
    add(&mut img, &mut all, personal, "docs/Letter to bank.docx", ntfs::Layout::Contiguous);
    add(&mut img, &mut all, personal, "misc/messages.sqlite", ntfs::Layout::Contiguous);
    // Two temporary files, a live picture after them, then the temp files
    // go and two documents are written into their gaps and past the picture.
    let tmp1 = add(&mut img, &mut all, work, "misc/notes.txt", ntfs::Layout::Contiguous);
    let tmp2 = add(&mut img, &mut all, work, "docs/Notes.odt", ntfs::Layout::Contiguous);
    add(&mut img, &mut all, pics, "misc/screenshot.png", ntfs::Layout::Contiguous);
    let gap1 = img.clusters(tmp1);
    let gap2 = img.clusters(tmp2);
    img.delete(tmp1);
    img.delete(tmp2);
    let mut end = ntfs_end(&img, &all);
    let frag = |img: &mut NtfsImage, all: &mut Vec<ntfs::Node>, dir, rel: &str, gap: &[u64], end: &mut u64| {
        let data = read(corpus, rel);
        let n = (data.len() as u64).div_ceil(cs);
        let first = gap.len() as u64;
        assert!(n > first, "{rel} must be bigger than its gap");
        let pieces = vec![Piece::At { lcn: gap[0], clusters: first }, Piece::At { lcn: *end, clusters: n - first }];
        *end += n - first;
        let node = img.add_file(dir, base(rel), &data, ntfs::Layout::Pieces(pieces));
        all.push(node);
        node
    };
    let manual = frag(&mut img, &mut all, personal, "docs/Manual.pdf", &gap1, &mut end);
    let budget = frag(&mut img, &mut all, work, "docs/Budget 2024.xlsx", &gap2, &mut end);
    img.delete(report);
    img.delete(invoice);
    img.delete(budget);
    img.delete(personal);
    let _ = manual;
    m.add("target", "docs/Quarterly report.docx", "Documents/Work/Quarterly report.docx", date);
    m.add("target", "docs/Invoice 2024-06.pdf", "Documents/Work/Invoice 2024-06.pdf", date);
    m.add("target", "docs/Budget 2024.xlsx", "Documents/Work/Budget 2024.xlsx", date);
    m.add("target", "docs/Old letter.doc", "Documents/Personal/Old letter.doc", date);
    m.add("target", "docs/Letter to bank.docx", "Documents/Personal/Letter to bank.docx", date);
    m.add("target", "misc/messages.sqlite", "Documents/Personal/messages.sqlite", date);
    m.add("target", "docs/Manual.pdf", "Documents/Personal/Manual.pdf", date);
    m.add("other", "misc/budget.csv", "Documents/Work/budget.csv", date);
    m.add("other", "docs/Thesis draft.docx", "Documents/Work/Thesis draft.docx", date);
    m.add("other", "misc/screenshot.png", "Pictures/screenshot.png", date);
    m.add("gone", "misc/notes.txt", "Documents/Work/notes.txt", date);
    m.add("gone", "docs/Notes.odt", "Documents/Work/Notes.odt", date);
    std::fs::write(out.join("s6-ntfs-deleted.img"), img.into_mbr_disk(1 << 20)).unwrap();
    std::fs::write(out.join("s6-ntfs-deleted.manifest"), m.0).unwrap();
}

/// 7: an ext4 volume (no partition table, as a Linux data disk often is)
/// with files deleted the way Linux's ext4 driver deletes them: the inode's
/// block map emptied and size set to 0, older copies of the inode table and
/// folder blocks left in the journal.
fn ext4_drive(corpus: &Path, out: &Path) {
    let path = out.join("s7-ext4-deleted.img");
    let _ = std::fs::remove_file(&path);
    let img = ExtImage::format(&path, "ext4", 128 * 1024, &["-b", "4096"]);
    let mut m = Manifest(String::new());
    img.mkdir("/home");
    img.mkdir("/home/user");
    for d in ["Photos", "Documents", "Music"] {
        img.mkdir(&format!("/home/user/{d}"));
    }
    let files = [
        ("photos/IMG_0001.JPG", "Photos", false),
        ("photos/IMG_0002.JPG", "Photos", true),
        ("photos/IMG_0003.JPG", "Photos", false),
        ("photos/IMG_0004.JPG", "Photos", true),
        ("videos/MVI_0009.MP4", "Photos", true),
        ("docs/Quarterly report.docx", "Documents", true),
        ("docs/Invoice 2024-06.pdf", "Documents", true),
        ("docs/Budget 2024.xlsx", "Documents", false),
        ("misc/messages.sqlite", "Documents", true),
        ("misc/notes.txt", "Documents", true),
        ("music/01 Morning.mp3", "Music", true),
        ("music/02 Evening.mp3", "Music", false),
    ];
    // debugfs reads its requests as words, so no spaces in names here.
    let scratch = out.join("ext-scratch");
    std::fs::create_dir_all(&scratch).unwrap();
    let mut gone = Vec::new();
    for (rel, dir, del) in files {
        let src = corpus.join(rel);
        let mtime = std::fs::metadata(&src)
            .unwrap()
            .modified()
            .unwrap()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let name = base(rel).replace(' ', "_");
        let host = scratch.join(&name);
        std::fs::copy(&src, &host).unwrap();
        let dest = format!("/home/user/{dir}/{name}");
        img.write(&host, &dest, &format!("@{mtime}"));
        m.add(if del { "target" } else { "other" }, rel, &dest[1..], None);
        if del {
            gone.push(dest);
        }
    }
    let refs: Vec<&str> = gone.iter().map(String::as_str).collect();
    img.delete_all_like_linux(&refs, &scratch);
    std::fs::remove_dir_all(&scratch).unwrap();
    let (ok, report) = img.fsck();
    assert!(ok, "e2fsck: {report}");
    std::fs::write(out.join("s7-ext4-deleted.manifest"), m.0).unwrap();
}
