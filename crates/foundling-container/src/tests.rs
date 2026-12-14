//! Unit tests on hand-made inputs; the real-tool tests are in `tests/`.

use std::path::Path;

use super::*;

#[test]
fn companions_are_only_looked_for_beside_the_file() {
    let child = Path::new("/vm/disks/child.vmdk");
    for (stored, want) in [
        ("base.vmdk", Some("/vm/disks/base.vmdk")),
        ("../../etc/shadow", Some("/vm/disks/shadow")),
        ("C:\\Users\\me\\VMs\\base.vhd", Some("/vm/disks/base.vhd")),
        ("/Users/me/Parallels/base.hds", Some("/vm/disks/base.hds")),
        ("file:///Users/me/base.vhd", Some("/vm/disks/base.vhd")),
        ("..", None),
        ("", None),
    ] {
        assert_eq!(Ctx::sibling(child, stored).as_deref(), want.map(Path::new), "{stored}");
    }
}

fn write(dir: &Path, name: &str, data: &[u8]) -> std::path::PathBuf {
    let p = dir.join(name);
    std::fs::write(&p, data).unwrap_or_default();
    p
}

#[test]
fn damaged_headers_give_plain_errors() {
    let Ok(dir) = tempfile::tempdir_in(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target")) else { return };
    let d = dir.path();
    let cases: Vec<(&str, Vec<u8>)> = vec![
        // A DMG trailer whose block list points past the end.
        ("bad.dmg", {
            let mut v = vec![0u8; 4096];
            let n = v.len();
            let k = &mut v[n - 512..];
            k[..4].copy_from_slice(b"koly");
            k[216..224].copy_from_slice(&100u64.to_be_bytes());
            k[224..232].copy_from_slice(&1_000_000u64.to_be_bytes());
            v
        }),
        // An E01 whose first section descriptor is garbage.
        ("bad.E01", {
            let mut v = b"EVF\t\r\n\xff\0\x01\x01\0\0\0".to_vec();
            v.extend([0x55u8; 200]);
            v
        }),
        // A QCOW2 header with an impossible cluster size.
        ("bad.qcow2", {
            let mut v = vec![0u8; 512];
            v[..4].copy_from_slice(b"QFI\xfb");
            v[4..8].copy_from_slice(&3u32.to_be_bytes());
            v[20..24].copy_from_slice(&40u32.to_be_bytes());
            v
        }),
        // A VMDK descriptor that names a missing extent.
        ("bad.vmdk", b"# Disk DescriptorFile\nversion=1\nCID=1\nparentCID=ffffffff\ncreateType=\"monolithicFlat\"\nRW 2048 FLAT \"bad-flat.vmdk\" 0\n".to_vec()),
        // A VHD Set is refused by its name, a MAME CHD by its signature.
        ("set.vhds", vec![0u8; 4096]),
        ("game.chd", b"MComprHD\0\0\0\x7c\0\0\0\x05".to_vec()),
        // An L01 holds files, not a disk.
        ("files.L01", b"LVF\t\r\n\xff\0\x01\x01\0\0\0".to_vec()),
    ];
    for (name, data) in cases {
        let p = write(d, name, &data);
        match open(&p, &OpenOptions::default()) {
            Err(e) => {
                let m = e.to_string();
                assert!(m.contains(name.split('.').next().unwrap_or(name)), "{name}: {m}");
                eprintln!("{name}: {m}");
            }
            Ok(r) => panic!("{name}: opened ({:?})", r.map(|o| o.info)),
        }
    }
}

/// Inputs the fuzzer found (`fuzz/`, see `docs/fuzzing.md`): each must open
/// or fail with an error, never panic, and read back without panicking.
#[test]
fn fuzzed_inputs_never_panic() {
    let Ok(dir) = tempfile::tempdir_in(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target")) else { return };
    let d = dir.path();
    let cases: Vec<(&str, Vec<u8>)> = vec![
        // A sparse VMDK header whose descriptor sector number is text:
        // multiplying it by the sector size overflowed.
        (
            "kdmv.vmdk",
            b"KDMV# Disk Descrir#iptormdk\" 0\nicFlat\"\n\nRW 8 FLARW 8 FLAT \"disk-f\" 5\n\nddb.adapterType = \"ide\"\n"
                .to_vec(),
        ),
        // Flat extents whose offset or size is past any disk.
        ("off.vmdk", b"# Disk DescriptorFile\ncreateType=\"monolithicFlat\"\nRW 8 FLAT \"off.vmdk\" 36028797018963968\n".to_vec()),
        ("big.vmdk", b"# Disk DescriptorFile\ncreateType=\"monolithicFlat\"\nRW 18446744073709551615 FLAT \"big.vmdk\" 0\nRW 8 FLAT \"big.vmdk\" 0\n".to_vec()),
    ];
    for (name, data) in cases {
        let p = write(d, name, &data);
        if let Ok(Some(o)) = open(&p, &OpenOptions::default()) {
            let len = o.source.len();
            let mut buf = [0u8; 512];
            for at in [0, len / 2, len.saturating_sub(512)] {
                let _ = o.source.read_at(at, &mut buf);
            }
        }
    }
}
