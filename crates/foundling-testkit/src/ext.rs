//! ext2/ext3/ext4 images made by the real e2fsprogs tools (`mke2fs`,
//! `debugfs -w`), plus an emulation of what the Linux driver leaves behind
//! when it deletes a file.
//!
//! `debugfs rm` frees the inode and its blocks but keeps the block map,
//! as ext2 did. Linux's ext3/ext4 driver also empties the map and sets the
//! size to 0, and the inode-table and folder blocks it changed are written
//! through the journal first, so the journal keeps the copies from when
//! the file was written. [`ExtImage::delete_like_linux`] reproduces that:
//! it logs the blocks as they are (`jo`, `jw`, `jc`: a real, committed jbd2
//! transaction written by libext2fs), replays the journal so the volume is
//! clean (`jr`), deletes the file with `rm`, then empties the inode with
//! `sif`. What it doesn't do is wipe the folder entry (Linux 5.19+ does):
//! the name stays in the folder block's gap. The kernel-made images in
//! `foundling-ext`'s tests cover the wiping.
//!
//! These need `mke2fs`, `debugfs` and `e2fsck`; use [`tools`] to skip
//! when they're missing.

use std::path::{Path, PathBuf};
use std::process::Command;

use crate::find_tool;

/// The three tools, if installed.
pub fn tools() -> Option<(PathBuf, PathBuf, PathBuf)> {
    Some((find_tool("mke2fs")?, find_tool("debugfs")?, find_tool("e2fsck")?))
}

/// An image file being built with e2fsprogs.
#[derive(Debug)]
pub struct ExtImage {
    pub path: PathBuf,
    debugfs: PathBuf,
    e2fsck: PathBuf,
}

impl ExtImage {
    /// `mke2fs -t <kind> <args> <path> <size_kib>k`, quietly and without
    /// discarding (so whatever was in the file before stays, as on a card
    /// formatted in a reader that can't erase).
    pub fn format(path: &Path, kind: &str, size_kib: u64, args: &[&str]) -> Self {
        let (mke2fs, debugfs, e2fsck) = tools().expect("e2fsprogs installed");
        let out = Command::new(mke2fs)
            .env("E2FSPROGS_FAKE_TIME", "1700000000")
            .args(["-q", "-F", "-E", "nodiscard", "-t", kind])
            .args(args)
            .arg(path)
            .arg(format!("{size_kib}k"))
            .output()
            .expect("run mke2fs");
        assert!(out.status.success(), "mke2fs failed: {}", String::from_utf8_lossy(&out.stderr));
        Self { path: path.to_path_buf(), debugfs, e2fsck }
    }

    /// Run debugfs requests (one per line) with the image open read-write,
    /// and return what it printed.
    pub fn debugfs(&self, requests: &[String]) -> String {
        let script = requests.join("\n");
        let mut child = Command::new(&self.debugfs)
            .args(["-w", "-f", "-"])
            .arg(&self.path)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("run debugfs");
        // Feed the requests from another thread while the output is read:
        // a long script makes debugfs fill its output pipe before it has
        // read all its input, and writing everything first then deadlocks.
        let mut stdin = child.stdin.take().expect("stdin");
        let writer = std::thread::spawn(move || {
            use std::io::Write;
            stdin.write_all(script.as_bytes())
        });
        let out = child.wait_with_output().expect("debugfs output");
        writer.join().expect("request writer").expect("write requests");
        String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr)
    }

    /// Copy a host file into the image at `dest` (its folder must exist),
    /// and set its modification and creation time.
    pub fn write(&self, host: &Path, dest: &str, mtime: &str) {
        let (dir, name) = dest.rsplit_once('/').unwrap_or(("", dest));
        let dir = if dir.is_empty() { "/" } else { dir };
        let out = self.debugfs(&[
            format!("cd {dir}"),
            format!("write {} {name}", host.display()),
            format!("sif {name} mtime {mtime}"),
            format!("sif {name} crtime {mtime}"),
        ]);
        assert!(out.contains("Allocated inode"), "debugfs write {dest}: {out}");
    }

    pub fn mkdir(&self, path: &str) {
        self.debugfs(&[format!("mkdir {path}")]);
    }

    /// The inode number of `path`.
    pub fn inode_of(&self, path: &str) -> u32 {
        let out = self.debugfs(&[format!("stat {path}")]);
        out.split("Inode: ")
            .nth(1)
            .and_then(|s| s.split_whitespace().next())
            .and_then(|n| n.parse().ok())
            .unwrap_or_else(|| panic!("no inode for {path}: {out}"))
    }

    /// The block holding inode `n`.
    pub fn inode_block(&self, n: u32) -> u64 {
        let out = self.debugfs(&[format!("imap <{n}>")]);
        out.split("located at block ")
            .nth(1)
            .and_then(|s| s.split(',').next())
            .and_then(|n| n.trim().parse().ok())
            .unwrap_or_else(|| panic!("imap <{n}>: {out}"))
    }

    /// The data blocks of `path` (none for inline data).
    pub fn blocks_of(&self, path: &str) -> Vec<u64> {
        let out = self.debugfs(&[format!("blocks {path}")]);
        out.lines()
            .filter(|l| !l.starts_with("debugfs"))
            .flat_map(|l| l.split_whitespace())
            .filter_map(|w| w.parse().ok())
            .collect()
    }

    /// Write the current contents of `blocks` into the journal as one
    /// committed transaction, then replay it so the volume is clean again.
    pub fn journal_blocks(&self, blocks: &[u64], scratch: &Path) {
        if blocks.is_empty() {
            return;
        }
        let bs = self.block_size();
        let data = std::fs::read(&self.path).expect("read image");
        let mut buf = Vec::new();
        for &b in blocks {
            buf.extend_from_slice(&data[(b * bs) as usize..((b + 1) * bs) as usize]);
        }
        let file = scratch.join("journal-blocks.bin");
        std::fs::write(&file, &buf).expect("write blocks");
        let list = blocks.iter().map(u64::to_string).collect::<Vec<_>>().join(",");
        let out = self.debugfs(&["jo -c".into(), format!("jw -b {list} {}", file.display()), "jc".into(), "jr".into()]);
        assert!(!out.contains("rror"), "journal write: {out}");
    }

    pub fn block_size(&self) -> u64 {
        let out = self.debugfs(&["stats".into()]);
        out.lines().find_map(|l| l.strip_prefix("Block size:")).and_then(|s| s.trim().parse().ok()).expect("block size")
    }

    /// Delete `path` with `debugfs rm`: the inode keeps its block map
    /// (what ext2 does, and e2fsprogs).
    pub fn delete_keep_map(&self, path: &str) {
        self.debugfs(&[format!("rm {path}")]);
    }

    /// Delete `path` the way Linux's ext3/ext4 driver does (see the module
    /// docs): the journal gets the inode's and its folder's blocks as they
    /// were, then the file is removed and its inode emptied.
    pub fn delete_like_linux(&self, path: &str, scratch: &Path) {
        self.delete_all_like_linux(&[path], scratch);
    }

    /// [`Self::delete_like_linux`] for several files in one journal
    /// transaction. Separate calls each start the journal over (as Linux
    /// does on every mount), overwriting the copies the previous call left.
    pub fn delete_all_like_linux(&self, paths: &[&str], scratch: &Path) {
        let mut blocks = Vec::new();
        let mut inodes = Vec::new();
        for path in paths {
            let n = self.inode_of(path);
            let parent = match path.rsplit_once('/') {
                Some(("", _)) | None => "/".to_string(),
                Some((d, _)) => d.to_string(),
            };
            blocks.push(self.inode_block(n));
            blocks.extend(self.blocks_of(&parent));
            inodes.push((n, *path));
        }
        let mut seen = std::collections::HashSet::new();
        blocks.retain(|b| seen.insert(*b));
        self.journal_blocks(&blocks, scratch);
        for (n, path) in inodes {
            let mut reqs = vec![format!("rm {path}")];
            // An empty extent header (magic 0xF30A, no entries, room for 4)
            // or, without extents, no block pointers at all.
            let extents = self.debugfs(&[format!("stat <{n}>")]).contains("EXTENTS");
            for i in 0..15 {
                let v = match (extents, i) {
                    (true, 0) => "0xF30A".to_string(),
                    (true, 1) => "4".to_string(),
                    (true, 2) => continue, // generation of the tree: kept
                    _ => "0".to_string(),
                };
                // debugfs calls the last three pointers IND, DIND and TIND.
                let slot = match i {
                    12 => "IND".to_string(),
                    13 => "DIND".to_string(),
                    14 => "TIND".to_string(),
                    _ => i.to_string(),
                };
                reqs.push(format!("sif <{n}> block[{slot}] {v}"));
            }
            reqs.push(format!("sif <{n}> size 0"));
            reqs.push(format!("sif <{n}> blocks 0"));
            self.debugfs(&reqs);
        }
    }

    /// Pin the seed of the folder-name hash (a UUID) that `mke2fs` picks at
    /// random, so an indexed folder's layout is the same on every run. Set it
    /// before any folder is indexed.
    pub fn set_hash_seed(&self, uuid: &str) {
        let out = self.debugfs(&[format!("ssv hash_seed {uuid}")]);
        assert!(!out.contains("nvalid") && !out.contains("rror"), "debugfs ssv hash_seed {uuid}: {out}");
        let shown = self.debugfs(&["stats".into()]);
        assert!(shown.contains(uuid), "hash seed {uuid} not set: {shown}");
    }

    /// Index every large folder (htree), as `e2fsck -fyD` does: libext2fs
    /// adds entries to folders linearly, Linux indexes them as they grow.
    pub fn index_folders(&self) {
        let out = Command::new(&self.e2fsck).arg("-fyD").arg(&self.path).output().expect("run e2fsck");
        // Exit 1: file system changed (indexed), which is the point.
        assert!(matches!(out.status.code(), Some(0 | 1)), "e2fsck -fyD: {}", String::from_utf8_lossy(&out.stdout));
    }

    /// `e2fsck -fn`: whether the volume is consistent, and its report.
    pub fn fsck(&self) -> (bool, String) {
        let out = Command::new(&self.e2fsck).arg("-fn").arg(&self.path).output().expect("run e2fsck");
        (
            out.status.success(),
            String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr),
        )
    }
}
