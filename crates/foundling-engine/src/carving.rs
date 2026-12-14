//! Carving, wired to volumes: decide what to carve, then add the results to
//! the listing.

use std::ops::ControlFlow;

use foundling_block::{BlockSource, SharedSource};
use foundling_carve::{CarveOptions, CarveProgress, claimed_ranges, sample_blank};
use foundling_core::{Listing, Origin};

use crate::OpenedVolume;

pub use foundling_carve::{BlankSample, CarveProgress as Progress, CarvedFile, SearchSpace, append_to_listing};

/// How many 4 KiB samples the blank check reads. A few hundred seeks: seconds
/// even on a hard drive.
const BLANK_SAMPLES: u32 = 512;

/// What to carve on an opened volume: its free clusters, minus everything
/// reliably located. Revisit weak deleted claims in place. Results
/// are volume-relative, like the rest of the listing.
pub fn volume_search_space(vol: &OpenedVolume, listing: &Listing) -> SearchSpace {
    // With allocation unknown, `free_space` is everything that can hold
    // file data; the exclusions below still apply.
    let free = vol.fs.free_space();
    let found = listing.entries.iter().filter(|e| {
        !e.is_dir()
            && match e.origin {
                Origin::Live => true,
                Origin::Deleted | Origin::Orphaned => e.appears_complete(),
                Origin::Synthetic | Origin::Carved => false,
            }
    });
    SearchSpace::new(free).subtract(&claimed_ranges(found))
}

/// Weak claims are searchable. Avoid returning the very same validated
/// structure twice when the raw scan agrees with its name, length and map.
#[derive(Debug, Default)]
pub struct NamedFiles(std::collections::HashSet<(&'static str, Vec<foundling_core::Extent>)>);

impl NamedFiles {
    pub fn new(listing: &Listing) -> Self {
        let mut files = Self::default();
        for e in &listing.entries {
            if e.recoverability != foundling_core::Recoverability::Unverified
                || !e.evidence.contains(&foundling_core::Evidence::StructureValid)
                || !crate::mend::plain(e)
                || e.valid_size() != e.size
            {
                continue;
            }
            if let Some(format) = foundling_carve::format_for_name(&e.name) {
                files.0.insert((format.name(), crate::mend::take(&e.extents, e.size)));
            }
        }
        files
    }

    pub fn contains(&self, f: &CarvedFile) -> bool {
        !self.0.is_empty()
            && f.carved.check == foundling_carve::Check::StructureOk
            && self.0.contains(&(f.format, crate::mend::take(&f.extents, f.carved.len)))
    }
}

/// A recording can occupy a fixed-size slot. Only consider plain, live
/// files with trustworthy extents. Do not expose these allocations to the
/// general free-space scanner or allow a join between two recordings.
#[derive(Debug)]
pub struct Recording {
    space: SearchSpace,
    format: &'static dyn foundling_carve::Format,
    valid: u64,
}

pub fn recordings(listing: &Listing) -> Vec<Recording> {
    listing
        .entries
        .iter()
        .filter_map(|e| {
            if e.origin != Origin::Live
                || e.is_dir()
                || e.size < 4096
                || !e.appears_complete()
                || !crate::mend::plain(e)
            {
                return None;
            }
            let suffix = e.name.rsplit_once('.')?.1.to_ascii_lowercase();
            if !matches!(suffix.as_str(), "mov" | "mp4" | "m4v" | "3gp" | "avi" | "asf" | "wmv") {
                return None;
            }
            let format = foundling_carve::format_for_name(&e.name)?;
            let mut left = e.size;
            let space = SearchSpace::chain(e.extents.iter().map(|x| {
                let n = left.min(x.len);
                left -= n;
                x.offset..x.offset.saturating_add(n)
            }));
            (space.len() == e.size).then_some(Recording { space, format, valid: e.valid_size().min(e.size) })
        })
        .collect()
}

/// Content search only. Limit the extra work per volume, and return
/// physical extents so saving a result follows the normal read-only path.
pub fn video_slack(
    src: &dyn BlockSource,
    recordings: &[Recording],
    mut poll: impl FnMut() -> ControlFlow<()>,
) -> Vec<CarvedFile> {
    let mut budget = 1u64 << 30;
    let mut found = Vec::new();
    for slot in recordings {
        if budget == 0 || poll().is_break() {
            break;
        }
        if foundling_carve::recording_tail(
            src,
            &slot.space,
            slot.format,
            slot.valid,
            &mut budget,
            &mut found,
            &mut poll,
        )
        .is_break()
        {
            break;
        }
    }
    found
}

/// Carve a volume's free space.
pub fn carve_volume(
    vol: &OpenedVolume,
    listing: &Listing,
    progress: &mut dyn FnMut(CarveProgress) -> ControlFlow<()>,
) -> Vec<CarvedFile> {
    let space = volume_search_space(vol, listing);
    let mut found = video_slack(&**vol.source(), &recordings(listing), || {
        progress(CarveProgress { done_bytes: 0, total_bytes: space.len(), found: 0 })
    });
    let named = NamedFiles::new(listing);
    found.extend(
        foundling_carve::carve(&**vol.source(), &space, CarveOptions::default(), progress)
            .into_iter()
            .filter(|f| !named.contains(f)),
    );
    found
}

/// Sample a volume's free space to see whether anything is left to find
/// there (see [`BlankSample`]). Run it before carving to set expectations.
///
/// It samples all of the free space, including what the file-system pass
/// finds there: deleted files and files lost in a quick format sit in space
/// the file system calls free. Leaving them out would measure only the
/// never-written rest and call the lost files' space "blank".
pub fn blank_check_volume(vol: &OpenedVolume) -> BlankSample {
    sample_blank(&**vol.source(), &volume_search_space(vol, &Listing::default()), BLANK_SAMPLES)
}

/// The same for a whole source with no usable filesystem.
pub fn blank_check_source(src: &SharedSource) -> BlankSample {
    sample_blank(&**src, &SearchSpace::whole(src.len()), BLANK_SAMPLES)
}

/// Carve an arbitrary [`SearchSpace`], handing each found file to `on_file`
/// immediately so callers can checkpoint or stream results.
pub fn carve_space_each(
    src: &dyn BlockSource,
    space: &SearchSpace,
    on_file: &mut dyn FnMut(&CarvedFile),
    progress: &mut dyn FnMut(CarveProgress) -> ControlFlow<()>,
) -> Vec<CarvedFile> {
    foundling_carve::carve_each(src, space, CarveOptions::default(), foundling_carve::formats::all(), on_file, progress)
}

/// Carve an entire source with no usable filesystem (RAW, wiped or
/// unsupported). Offsets are relative to the source.
pub fn carve_source(src: &SharedSource, progress: &mut dyn FnMut(CarveProgress) -> ControlFlow<()>) -> Vec<CarvedFile> {
    foundling_carve::carve(&**src, &SearchSpace::whole(src.len()), CarveOptions::default(), progress)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ScanOptions;
    use crate::{DiscoverOptions, discover, open, scan};
    use foundling_block::MemSource;
    use foundling_testkit::exfat::{ExfatImage, Layout};
    use foundling_testkit::samples;
    use std::sync::Arc;

    #[test]
    fn a_deleted_fat_guess_does_not_reserve_a_photo_or_claim_the_extra_bytes() {
        use foundling_core::{Confidence, Evidence, Recoverability};
        use foundling_testkit::fat::{FatImage, FatKind, Layout as FatLayout};
        let mut img = FatImage::format(FatKind::Fat16, 16 << 20, 2048, "CAMERA");
        let photo = samples::jpeg(188, 240, 320, None);
        let mut padded = photo.clone();
        padded.extend_from_slice(&[31; 4096]);
        let jpeg = img.add_file(img.root(), "OLD.JPG", &padded, FatLayout::Contiguous);
        let unknown = img.add_file(img.root(), "LOG.TXT", &[42; 9000], FatLayout::Contiguous);
        img.delete(jpeg);
        img.delete(unknown);
        let disk: SharedSource = Arc::new(MemSource::new(img.into_mbr_disk(1 << 20)));
        let d = discover(&disk, DiscoverOptions { deep: false });
        let vol = open(&disk, &d.volumes[0]).unwrap();
        let listing = scan(&vol, ScanOptions::default(), &mut |_| ControlFlow::Continue(()));
        for suffix in [".JPG", ".TXT"] {
            let named = listing.entries.iter().find(|e| e.name.to_uppercase().ends_with(suffix)).unwrap();
            assert_eq!(named.confidence(), Confidence::Unverified, "{named:?}");
            assert_eq!(named.recoverability, Recoverability::Unverified);
            assert!(!named.appears_complete());
            if suffix == ".JPG" {
                assert!(named.evidence.iter().any(|e| matches!(e, Evidence::UnexplainedTail { .. })));
                let found = carve_volume(&vol, &listing, &mut |_| ControlFlow::Continue(()));
                assert!(found.iter().any(|f| f.offset == named.extents[0].offset
                    && f.carved.len == photo.len() as u64
                    && f.carved.check == foundling_carve::Check::Verified));
            }
        }
    }

    /// The case the intake planner calls "carving required": a card
    /// quick-formatted and then reused, so the old folder records are gone.
    #[test]
    fn reused_card_photos_are_found_by_content() {
        let mut img = ExfatImage::format(32 << 20, 32 * 1024, "EOS_DIGITAL");
        let dcim = img.mkdir(img.root(), "DCIM", 1);
        let cam = img.mkdir(dcim, "100CANON", 1);
        let exif = samples::Exif::canon("2024:06:01 12:30:10");
        let old: Vec<Vec<u8>> = (0..4).map(|i| samples::jpeg(100 + i, 1024, 768, Some(&exif))).collect();
        for (i, p) in old.iter().enumerate() {
            img.add_file(cam, &format!("IMG_{:04}.JPG", i + 1), p, Layout::Contiguous);
        }
        img.quick_format();
        // The camera shoots again: first-fit lands on the old folder clusters.
        let dcim = img.mkdir(img.root(), "DCIM", 1);
        let cam = img.mkdir(dcim, "101CANON", 1);
        let new = samples::jpeg(200, 640, 480, Some(&exif));
        img.add_file(cam, "IMG_0100.JPG", &new, Layout::Contiguous);
        let disk: SharedSource = Arc::new(MemSource::new(img.into_mbr_disk(4 << 20)));

        let d = discover(&disk, DiscoverOptions { deep: false });
        let vol = open(&disk, &d.volumes[0]).unwrap();
        let mut listing = scan(&vol, ScanOptions::default(), &mut |_| ControlFlow::Continue(()));
        assert!(listing.entries.iter().all(|e| !e.name.starts_with("IMG_000")), "names should be gone");

        let carved = carve_volume(&vol, &listing, &mut |_| ControlFlow::Continue(()));
        append_to_listing(&mut listing, &carved);
        let st = listing.stats();
        // Every old photo whose data survived, and not the live new one again.
        let survivors: Vec<&Vec<u8>> =
            old.iter().filter(|p| carved.iter().any(|c| c.carved.len == p.len() as u64)).collect();
        assert!(survivors.len() >= 3, "found {} of {}", survivors.len(), old.len());
        assert_eq!(st.carved.files as usize, carved.len());
        assert!(carved.iter().all(|c| c.carved.len != new.len() as u64), "live file was carved again");
        for e in listing.entries.iter().filter(|e| e.origin == Origin::Carved) {
            let mut out = Vec::new();
            foundling_core::restore_to(&**vol.source(), e, &mut out).unwrap();
            assert!(old.contains(&out), "restored bytes must equal an original photo");
            assert!(e.name.starts_with("2024-06-01 12-30-10 Canon EOS R6"));
        }
    }

    /// The same on a FAT32 stick: carving searches the clusters the FAT
    /// shows free, minus what the file system pass found.
    #[test]
    fn reused_fat32_card_photos_are_found_by_content() {
        use foundling_testkit::fat::{FatImage, FatKind, Layout as FatLayout};
        let mut img = FatImage::format(FatKind::Fat32, 40 << 20, 512, "CAMERA");
        let dcim = img.mkdir(img.root(), "DCIM");
        let cam = img.mkdir(dcim, "100CANON");
        let exif = samples::Exif::canon("2024:06:01 12:30:10");
        let old: Vec<Vec<u8>> = (0..4).map(|i| samples::jpeg(100 + i, 1024, 768, Some(&exif))).collect();
        for (i, p) in old.iter().enumerate() {
            img.add_file(cam, &format!("IMG_{:04}.JPG", i + 1), p, FatLayout::Contiguous);
        }
        img.quick_format();
        let dcim = img.mkdir(img.root(), "DCIM");
        let cam = img.mkdir(dcim, "101CANON");
        let new = samples::jpeg(200, 640, 480, Some(&exif));
        img.add_file(cam, "IMG_0100.JPG", &new, FatLayout::Contiguous);
        let disk: SharedSource = Arc::new(MemSource::new(img.into_mbr_disk(1 << 20)));

        let d = discover(&disk, DiscoverOptions { deep: false });
        let vol = open(&disk, &d.volumes[0]).unwrap();
        let mut listing = scan(&vol, ScanOptions::default(), &mut |_| ControlFlow::Continue(()));
        assert!(listing.entries.iter().all(|e| !e.name.starts_with("IMG_000")), "names should be gone");
        assert!(!blank_check_volume(&vol).mostly_blank());

        let carved = carve_volume(&vol, &listing, &mut |_| ControlFlow::Continue(()));
        append_to_listing(&mut listing, &carved);
        let survivors = old.iter().filter(|p| carved.iter().any(|c| c.carved.len == p.len() as u64)).count();
        assert!(survivors >= 3, "found {survivors} of {}", old.len());
        assert!(carved.iter().all(|c| c.carved.len != new.len() as u64), "live file was carved again");
        for e in listing.entries.iter().filter(|e| e.origin == Origin::Carved) {
            let mut out = Vec::new();
            foundling_core::restore_to(&**vol.source(), e, &mut out).unwrap();
            assert!(old.contains(&out), "restored bytes must equal an original photo");
        }
    }

    /// A quick-formatted card whose free space is nearly all lost photos.
    /// The quick check must say the free space holds data, even though the
    /// file-system pass finds every one of those photos: they sit in space
    /// the FAT calls free. (It used to sample only the space the found files
    /// didn't cover and called that "99% blank".)
    #[test]
    fn free_space_full_of_lost_files_is_not_blank() {
        use foundling_testkit::fat::{FatImage, FatKind, Layout as FatLayout};
        let mut img = FatImage::format(FatKind::Fat16, 16 << 20, 2048, "CAMERA");
        let capacity = u64::from(img.cluster_count()) * img.cluster_size();
        let dcim = img.mkdir(img.root(), "DCIM");
        let cam = img.mkdir(dcim, "100CANON");
        let exif = samples::Exif::canon("2024:06:01 12:30:10");
        // A few distinct photos, stored again and again to fill the card.
        let photos: Vec<Vec<u8>> = (0..4).map(|i| samples::jpeg(300 + i, 1024, 768, Some(&exif))).collect();
        let mut written = 0u64;
        let mut n = 0u64;
        while written < capacity * 85 / 100 {
            let p = &photos[n as usize % photos.len()];
            n += 1;
            written += p.len() as u64;
            img.add_file(cam, &format!("IMG_{n:04}.JPG"), p, FatLayout::Contiguous);
        }
        img.quick_format();
        let disk: SharedSource = Arc::new(MemSource::new(img.into_mbr_disk(1 << 20)));
        let d = discover(&disk, DiscoverOptions { deep: false });
        let vol = open(&disk, &d.volumes[0]).unwrap();
        let listing = scan(&vol, ScanOptions::default(), &mut |_| ControlFlow::Continue(()));
        let found = listing.entries.iter().filter(|e| e.name.starts_with("IMG_")).count() as u64;
        assert_eq!(found, n, "the file-system pass should find every lost photo");

        let b = blank_check_volume(&vol);
        assert!(b.conclusive() && !b.mostly_blank(), "{b:?}");
        assert!(b.blank_percent() <= 20, "{}% blank, but {written} of {capacity} bytes are photos", b.blank_percent());
        let est = b.data_estimate();
        assert!(est.abs_diff(written) < written / 10, "estimated {est} bytes of data, wrote {written}");

        // What the old check measured: only what the found files don't
        // cover. That reads as blank, which is why it mustn't be reported
        // as "the free space".
        let rest = sample_blank(&**vol.source(), &volume_search_space(&vol, &listing), BLANK_SAMPLES);
        assert!(rest.blank_percent() >= 95, "{rest:?}");
    }
}
