//! LVM2 physical volumes with a volume group's text metadata and its
//! logical volumes' data, written from lvm2's format notes (and libyal's
//! libvslvm documentation), independently of `foundling-raid`'s reader.

/// Where one piece of a logical volume lives.
#[derive(Debug, Clone)]
pub enum Seg {
    /// `extents` extents on PV `pv` from its extent `pe`.
    Linear { pv: usize, pe: u64, extents: u64 },
    /// `extents` extents striped over `(pv, pe)` in `stripe_size` bytes.
    Striped { stripe_size: u64, stripes: Vec<(usize, u64)>, extents: u64 },
}

/// A logical volume: its name, its segments in order, and what it holds.
#[derive(Debug, Clone)]
pub struct Lv {
    pub name: String,
    pub segs: Vec<Seg>,
    pub data: Vec<u8>,
    /// Hidden volumes (raid images) aren't "VISIBLE".
    pub visible: bool,
    /// Extra lines for the segment (e.g. a `type = "thin"`), used instead of
    /// the segments' own when set.
    pub raw_segments: Option<String>,
}

impl Lv {
    pub fn new(name: &str, segs: Vec<Seg>, data: Vec<u8>) -> Self {
        Self { name: name.into(), segs, data, visible: true, raw_segments: None }
    }

    /// Not "VISIBLE" (a RAID image, a pool's metadata…).
    pub fn hidden(mut self) -> Self {
        self.visible = false;
        self
    }

    /// `extents` extents of linear data on PV `pv` from extent `pe`
    /// (`data` padded with zeros to whole extents of `extent` bytes).
    pub fn linear(name: &str, pv: usize, pe: u64, extent: u64, mut data: Vec<u8>) -> Self {
        let extents = (data.len() as u64).div_ceil(extent).max(1);
        data.resize((extents * extent) as usize, 0);
        Self::new(name, vec![Seg::Linear { pv, pe, extents }], data)
    }

    /// A volume of one segment `extents` long whose lines (inside
    /// `segment1 { }`, after its start and length) are `body`.
    pub fn raw(name: &str, extents: u64, body: &str) -> Self {
        let mut l = Self::new(name, Vec::new(), Vec::new());
        l.raw_segments = Some(format!(
            "segment_count = 1\n\nsegment1 {{\nstart_extent = 0\nextent_count = {extents}\n\n{body}\n}}\n"
        ));
        l
    }
}

/// A RAID volume of LVM type `ty` (`extents` long, `stripe_size` bytes a
/// chunk, `extra` more lines for its segment) over `images`, each with
/// its rmeta and rimage on `places[i]` = (PV, first extent): one extent
/// of (empty) metadata, then the image. Returns the visible volume and
/// its hidden ones.
#[allow(clippy::too_many_arguments)]
pub fn raid_lvs(
    name: &str,
    ty: &str,
    extents: u64,
    stripe_size: u64,
    extra: &str,
    images: Vec<Vec<u8>>,
    extent: u64,
    places: &[(usize, u64)],
) -> Vec<Lv> {
    let n = images.len();
    let mut out = Vec::new();
    let mut raids = Vec::new();
    for (i, img) in images.into_iter().enumerate() {
        let (pv, pe) = places[i];
        out.push(Lv::linear(&format!("{name}_rmeta_{i}"), pv, pe, extent, vec![0u8; extent as usize]).hidden());
        out.push(Lv::linear(&format!("{name}_rimage_{i}"), pv, pe + 1, extent, img).hidden());
        raids.push(format!("\"{name}_rmeta_{i}\", \"{name}_rimage_{i}\""));
    }
    let body = format!(
        "type = \"{ty}\"\ndevice_count = {n}\nstripe_size = {}\nregion_size = 4096\n{extra}\nraids = [\n{}\n]",
        stripe_size / 512,
        raids.join(",\n")
    );
    out.insert(0, Lv::raw(name, extents, &body));
    out
}

/// What to write.
#[derive(Debug, Clone)]
pub struct VgSpec {
    pub name: String,
    pub id: String,
    pub extent: u64,
    pub seqno: u64,
    /// Size of each PV in bytes.
    pub pv_sizes: Vec<u64>,
    pub lvs: Vec<Lv>,
    /// Put the metadata text so it wraps round the end of the circular buffer.
    pub wrap: bool,
}

/// Where extents start on each PV.
pub const PE_START: u64 = 1 << 20;
const MDA_START: u64 = 4096;

/// A PV's 32-character id.
pub fn pv_id(i: usize) -> String {
    format!("PVid{i:02}abcdefghijklmnopqrstuvwxyzAB")[..32].to_string()
}

fn dashed(id: &str) -> String {
    // 6-4-4-4-4-4-6
    let cuts = [6, 4, 4, 4, 4, 4, 6];
    let mut out = Vec::new();
    let mut pos = 0;
    for c in cuts {
        out.push(&id[pos..pos + c]);
        pos += c;
    }
    out.join("-")
}

/// lvm2's CRC, bit by bit: reflected 0xEDB88320, start 0xf597a6cf, no final XOR.
pub fn crc(data: &[u8]) -> u32 {
    let mut c: u32 = 0xf597_a6cf;
    for &b in data {
        c ^= u32::from(b);
        for _ in 0..8 {
            c = if c & 1 != 0 { (c >> 1) ^ 0xedb8_8320 } else { c >> 1 };
        }
    }
    c
}

/// The metadata text.
pub fn metadata(spec: &VgSpec) -> String {
    let mut t = format!(
        "{} {{\nid = \"{}\"\nseqno = {}\nformat = \"lvm2\"\nstatus = [\"RESIZEABLE\", \"READ\", \"WRITE\"]\nflags = []\n\
         extent_size = {}\nmax_lv = 0\nmax_pv = 0\nmetadata_copies = 0\n\nphysical_volumes {{\n",
        spec.name,
        spec.id,
        spec.seqno,
        spec.extent / 512
    );
    for (i, &size) in spec.pv_sizes.iter().enumerate() {
        t += &format!(
            "\npv{i} {{\nid = \"{}\"\ndevice = \"/dev/sd{}\"\n\nstatus = [\"ALLOCATABLE\"]\nflags = []\ndev_size = {}\n\
             pe_start = {}\npe_count = {}\n}}\n",
            dashed(&pv_id(i)),
            (b'b' + i as u8) as char,
            size / 512,
            PE_START / 512,
            (size - PE_START) / spec.extent
        );
    }
    t += "}\n\nlogical_volumes {\n";
    for (n, lv) in spec.lvs.iter().enumerate() {
        let status = if lv.visible { "\"READ\", \"WRITE\", \"VISIBLE\"" } else { "\"READ\", \"WRITE\"" };
        t += &format!(
            "\n{} {{\nid = \"LVid{n:02}-abcd-efgh-ijkl-mnop-qrst-uvwxyz\"\nstatus = [{status}]\nflags = []\n\
             creation_time = 1700000000\t# 2023-11-14\ncreation_host = \"nas\"\n",
            lv.name
        );
        if let Some(raw) = &lv.raw_segments {
            t += raw;
            t += "}\n";
            continue;
        }
        t += &format!("segment_count = {}\n", lv.segs.len());
        let mut start = 0;
        for (k, s) in lv.segs.iter().enumerate() {
            match s {
                Seg::Linear { pv, pe, extents } => {
                    t += &format!(
                        "\nsegment{} {{\nstart_extent = {start}\nextent_count = {extents}\n\ntype = \"striped\"\n\
                         stripe_count = 1\t# linear\n\nstripes = [\n\"pv{pv}\", {pe}\n]\n}}\n",
                        k + 1
                    );
                    start += extents;
                }
                Seg::Striped { stripe_size, stripes, extents } => {
                    let list: Vec<String> = stripes.iter().map(|(pv, pe)| format!("\"pv{pv}\", {pe}")).collect();
                    t += &format!(
                        "\nsegment{} {{\nstart_extent = {start}\nextent_count = {extents}\n\ntype = \"striped\"\n\
                         stripe_count = {}\nstripe_size = {}\n\nstripes = [\n{}\n]\n}}\n",
                        k + 1,
                        stripes.len(),
                        stripe_size / 512,
                        list.join(",\n")
                    );
                    start += extents;
                }
            }
        }
        t += "}\n";
    }
    t += "}\n}\n# Generated by LVM2 version 2.03.16(2) (2022-05-18): Tue Nov 14 22:13:20 2023\n\n\
          contents = \"Text Format Volume Group\"\nversion = 1\n\ndescription = \"\"\n\n\
          creation_host = \"nas\"\t# Linux nas 6.1.0 #1 SMP x86_64\ncreation_time = 1700000000\t# Tue Nov 14 22:13:20 2023\n\n";
    t
}

/// The PVs' bytes.
pub fn pvs(spec: &VgSpec) -> Vec<Vec<u8>> {
    let mut out: Vec<Vec<u8>> = spec.pv_sizes.iter().map(|&s| vec![0u8; s as usize]).collect();
    let text = metadata(spec);
    for (i, pv) in out.iter_mut().enumerate() {
        // Label in sector 1.
        let l = &mut pv[512..1024];
        l[..8].copy_from_slice(b"LABELONE");
        l[8..16].copy_from_slice(&1u64.to_le_bytes());
        l[20..24].copy_from_slice(&32u32.to_le_bytes());
        l[24..32].copy_from_slice(b"LVM2 001");
        l[32..64].copy_from_slice(pv_id(i).as_bytes());
        l[64..72].copy_from_slice(&spec.pv_sizes[i].to_le_bytes());
        // One data area, then a zero entry; one metadata area, then zeros.
        l[72..80].copy_from_slice(&PE_START.to_le_bytes());
        l[104..112].copy_from_slice(&MDA_START.to_le_bytes());
        l[112..120].copy_from_slice(&(PE_START - MDA_START).to_le_bytes());
        let c = crc(&l[20..]);
        l[16..20].copy_from_slice(&c.to_le_bytes());
        // Metadata area: header, then the text in the circular buffer.
        let size = PE_START - MDA_START;
        let body = text.as_bytes();
        let off: u64 = if spec.wrap { size - 100 } else { 512 };
        let mda = &mut pv[MDA_START as usize..PE_START as usize];
        for (k, &b) in body.iter().enumerate() {
            let mut at = off + k as u64;
            if at >= size {
                at = at - size + 512;
            }
            mda[at as usize] = b;
        }
        let h = &mut mda[..512];
        h[4..20].copy_from_slice(b" LVM2 x[5A%r0N*>");
        h[20..24].copy_from_slice(&1u32.to_le_bytes());
        h[24..32].copy_from_slice(&MDA_START.to_le_bytes());
        h[32..40].copy_from_slice(&size.to_le_bytes());
        h[40..48].copy_from_slice(&off.to_le_bytes());
        h[48..56].copy_from_slice(&(body.len() as u64).to_le_bytes());
        h[56..60].copy_from_slice(&crc(body).to_le_bytes());
        let c = crc(&h[4..]);
        h[..4].copy_from_slice(&c.to_le_bytes());
    }
    // The volumes' data.
    let e = spec.extent;
    for lv in &spec.lvs {
        let mut pos = 0u64;
        for s in &lv.segs {
            match s {
                Seg::Linear { pv, pe, extents } => {
                    let len = extents * e;
                    let at = (PE_START + pe * e) as usize;
                    let src = &lv.data[pos as usize..(pos + len) as usize];
                    out[*pv][at..at + len as usize].copy_from_slice(src);
                    pos += len;
                }
                Seg::Striped { stripe_size, stripes, extents } => {
                    let len = extents * e;
                    let n = stripes.len() as u64;
                    let mut done = 0u64;
                    let mut chunk = 0u64;
                    while done < len {
                        let (pv, pe) = stripes[(chunk % n) as usize];
                        let row = chunk / n;
                        let at = (PE_START + pe * e + row * stripe_size) as usize;
                        let k = (*stripe_size).min(len - done) as usize;
                        let src = &lv.data[(pos + done) as usize..(pos + done) as usize + k];
                        out[pv][at..at + k].copy_from_slice(src);
                        done += k as u64;
                        chunk += 1;
                    }
                    pos += len;
                }
            }
        }
    }
    out
}
