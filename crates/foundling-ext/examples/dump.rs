//! Print what Foundling finds on an ext2/3/4 image:
//! `cargo run -p foundling-ext --example dump -- volume.img [--quick]`.

use std::ops::ControlFlow;
use std::sync::Arc;

use foundling_block::{FileSource, SharedSource};
use foundling_ext::{ExtVolume, ScanOptions};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let path = args.next().ok_or("usage: dump <image> [--quick]")?;
    let quick = args.next().as_deref() == Some("--quick");
    let src: SharedSource = Arc::new(FileSource::open(std::path::Path::new(&path))?);
    let vol = ExtVolume::open(src)?;
    println!("{:?}", vol.info());
    let r = vol.scan_detailed(ScanOptions { orphan_scan: !quick }, &mut |_| ControlFlow::Continue(()));
    for (id, how) in &r.found {
        let Some(e) = r.listing.get(*id) else { continue };
        let when = e.modified.map(|t| t.to_string()).unwrap_or_default();
        println!(
            "{:<60} {:<9} {:>10} {:<14} {when:<26} {how:?}",
            r.listing.path(*id).join("/"),
            format!("{:?}", e.origin),
            e.size,
            e.recoverability.to_string()
        );
    }
    Ok(())
}
