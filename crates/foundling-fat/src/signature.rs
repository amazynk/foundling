//! What the first bytes of a file should be, judged by its extension.
//!
//! Used to tell which of several possible places a deleted file started at
//! (see `FatVolume`'s handling of FAT32 entries whose high cluster bits
//! were cleared): a photo named `.jpg` starts with `FF D8 FF`, so a place
//! that starts with anything else is not where it was.

/// Whether `head` (the first bytes of a cluster) is how a file with
/// extension `ext` begins. `None` when the extension says nothing reliable
/// about the content (text, unknown types).
pub fn matches(ext: &str, head: &[u8]) -> Option<bool> {
    let ext = ext.to_ascii_lowercase();
    let starts = |sig: &[u8]| head.starts_with(sig);
    let tiff = || starts(b"II*\0") || starts(b"MM\0*");
    let ok = match ext.as_str() {
        "jpg" | "jpeg" | "jpe" | "jfif" => starts(&[0xFF, 0xD8, 0xFF]),
        "png" => starts(b"\x89PNG\r\n\x1a\n"),
        "gif" => starts(b"GIF87a") || starts(b"GIF89a"),
        "bmp" => starts(b"BM"),
        "tif" | "tiff" | "dng" | "nef" | "nrw" | "cr2" | "arw" | "srw" | "pef" => tiff(),
        "orf" => starts(b"IIRO") || starts(b"IIRS") || starts(b"MMOR"),
        "rw2" => starts(b"IIU\0"),
        "raf" => starts(b"FUJIFILMCCD-RAW"),
        "webp" | "wav" | "avi" => starts(b"RIFF"),
        "mp4" | "m4v" | "m4a" | "mov" | "qt" | "3gp" | "3g2" | "heic" | "heif" | "avif" | "cr3" => {
            // An ISO/QuickTime box: a size, then a known box type.
            head.get(4..8).is_some_and(|t| {
                [b"ftyp", b"moov", b"mdat", b"wide", b"free", b"skip", b"pnot"].iter().any(|k| t == *k)
            })
        }
        "mkv" | "mka" | "webm" | "weba" => starts(&[0x1A, 0x45, 0xDF, 0xA3]),
        "mp3" => starts(b"ID3") || (head.len() >= 2 && head[0] == 0xFF && head[1] & 0xE0 == 0xE0),
        "flac" => starts(b"fLaC"),
        "ogg" | "oga" | "ogv" | "opus" | "spx" => starts(b"OggS"),
        "mng" => starts(b"\x8aMNG\r\n\x1a\n"),
        "jng" => starts(b"\x8bJNG\r\n\x1a\n"),
        "jp2" | "jpx" | "jpm" => starts(&[0, 0, 0, 12, b'j', b'P', b' ', b' ']),
        "j2k" | "j2c" => starts(&[0xFF, 0x4F, 0xFF, 0x51]),
        "ico" => starts(&[0, 0, 1, 0]),
        "cur" => starts(&[0, 0, 2, 0]),
        "icns" => starts(b"icns"),
        "x3f" => starts(b"FOVb"),
        "mrw" => starts(b"\0MRM"),
        "wmv" | "wma" | "asf" => starts(&[0x30, 0x26, 0xB2, 0x75, 0x8E, 0x66, 0xCF, 0x11]),
        "flv" => starts(b"FLV\x01"),
        "aif" | "aiff" | "aifc" => starts(b"FORM"),
        "ape" => starts(b"MAC "),
        "wv" => starts(b"wvpk"),
        "mid" | "midi" => starts(b"MThd"),
        "amr" => starts(b"#!AMR"),
        "rm" | "rmvb" | "ra" => starts(b".RMF"),
        "caf" => starts(b"caff"),
        "au" | "snd" => starts(b".snd"),
        "dsf" => starts(b"DSD "),
        "dff" => starts(b"FRM8"),
        "vob" | "tod" => starts(&[0, 0, 1, 0xBA]),
        "swf" => starts(b"FWS") || starts(b"CWS") || starts(b"ZWS"),
        "dpx" => starts(b"SDPX") || starts(b"XPDS"),
        "pbm" => starts(b"P1") || starts(b"P4"),
        "pgm" => starts(b"P2") || starts(b"P5"),
        "ppm" => starts(b"P3") || starts(b"P6"),
        "pdf" => starts(b"%PDF"),
        "zip" | "docx" | "xlsx" | "pptx" | "vsdx" | "odt" | "ods" | "odp" | "odg" | "epub" | "jar" | "apk"
        | "pages" | "numbers" | "kra" | "ora" | "xd" | "sketch" | "xps" => starts(b"PK\x03\x04"),
        // Not `.key` or `.pub`: as often SSH and PGP keys as Keynote or
        // Publisher files.
        "doc" | "xls" | "ppt" | "msg" | "vsd" | "wps" => starts(&[0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1]),
        "rar" => starts(b"Rar!\x1a\x07"),
        "7z" => starts(&[0x37, 0x7A, 0xBC, 0xAF, 0x27, 0x1C]),
        "gz" | "tgz" => starts(&[0x1F, 0x8B]),
        "bz2" | "tbz2" => starts(b"BZh"),
        "xz" | "txz" => starts(&[0xFD, b'7', b'z', b'X', b'Z', 0]),
        "lzma" | "tlz" => starts(&[0x5D, 0]),
        "cab" => starts(b"MSCF"),
        "pst" | "ost" => starts(b"!BDN"),
        "rtf" => starts(b"{\\rtf"),
        "djvu" | "djv" => starts(b"AT&TFORM"),
        "kdbx" | "kdb" => starts(&[0x03, 0xD9, 0xA2, 0x9A]),
        "wpd" => starts(b"\xFFWPC"),
        "one" => starts(&[0xE4, 0x52, 0x5C, 0x7B]),
        "onetoc2" => starts(&[0xA1, 0x2F, 0xFF, 0x43]),
        "mdb" => starts(b"\0\x01\0\0Standard Jet DB"),
        "accdb" => starts(b"\0\x01\0\0Standard ACE DB"),
        "dbx" => starts(&[0xCF, 0xAD, 0x12, 0xFE]),
        "psd" | "psb" => starts(b"8BPS"),
        "sqlite" | "sqlite3" | "db" => starts(b"SQLite format 3\0"),
        "exe" | "dll" | "efi" | "sys" => starts(b"MZ"),
        "fit" => head.len() >= 12 && matches!(head[0], 12 | 14) && &head[8..12] == b".FIT",
        "ttf" => starts(&[0, 1, 0, 0]) || starts(b"true"),
        "otf" => starts(b"OTTO") || starts(&[0, 1, 0, 0]),
        "ttc" => starts(b"ttcf"),
        "woff" => starts(b"wOFF"),
        "woff2" => starts(b"wOF2"),
        "emf" => starts(&[1, 0, 0, 0]) && head.get(40..44) == Some(b" EMF".as_slice()),
        "wmf" => starts(&[0xD7, 0xCD, 0xC6, 0x9A]) || starts(&[1, 0, 9, 0]) || starts(&[2, 0, 9, 0]),
        "icc" | "icm" => head.get(36..40) == Some(b"acsp".as_slice()),
        "chm" => starts(b"ITSF"),
        // Blender saves compressed scenes as gzip or Zstandard.
        "blend" => starts(b"BLENDER") || starts(&[0x1F, 0x8B]) || starts(&[0x28, 0xB5, 0x2F, 0xFD]),
        "deb" => starts(b"!<arch>\n"),
        "rpm" => starts(&[0xED, 0xAB, 0xEE, 0xDB]),
        "wim" | "swm" | "esd" => starts(b"MSWIM\0\0\0"),
        "arj" => starts(&[0x60, 0xEA]),
        "lzh" | "lha" => head.get(2..5).is_some_and(|m| m == b"-lh" || m == b"-lz"),
        "sit" => starts(b"SIT!") || starts(b"StuffIt (c)") || head.get(10..14) == Some(b"rLau".as_slice()),
        "zst" | "tzst" => starts(&[0x28, 0xB5, 0x2F, 0xFD]),
        "lz4" => starts(&[0x04, 0x22, 0x4D, 0x18]),
        "jsonlz4" | "mozlz4" | "baklz4" => starts(b"mozLz40\0"),
        "lzo" => starts(&[0x89, b'L', b'Z', b'O', 0]),
        "par2" => starts(b"PAR2\0PKT"),
        "pcapng" => starts(&[0x0A, 0x0D, 0x0D, 0x0A]),
        "fits" | "fts" => starts(b"SIMPLE  ="),
        "nes" => starts(b"NES\x1A"),
        "3ds" => starts(&[0x4D, 0x4D]),
        "flp" => starts(b"FLhd"),
        "ani" | "qcp" => starts(b"RIFF"),
        // CorelDRAW X4 on are ZIP files.
        "cdr" => starts(b"RIFF") || starts(b"PK\x03\x04"),
        "ppk" => starts(b"PuTTY-User-Key-File-"),
        "pfx" | "p12" => starts(&[0x30]),
        "dylib" => {
            [[0xCF, 0xFA, 0xED, 0xFE], [0xCE, 0xFA, 0xED, 0xFE], [0xCA, 0xFE, 0xBA, 0xBE]].iter().any(|m| starts(m))
        }
        _ => return None,
    };
    Some(ok)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn common_types() {
        assert_eq!(matches("JPG", &[0xFF, 0xD8, 0xFF, 0xE1]), Some(true));
        assert_eq!(matches("jpg", b"PK\x03\x04"), Some(false));
        assert_eq!(matches("docx", b"PK\x03\x04rest"), Some(true));
        assert_eq!(matches("mov", b"\0\0\0\x14ftypqt  "), Some(true));
        assert_eq!(matches("mp4", b"\0\0\0\x14abcd"), Some(false));
        assert_eq!(matches("pdf", b"%PDF-1.7"), Some(true));
        assert_eq!(matches("txt", b"anything"), None);
        assert_eq!(matches("sqlite", b"SQLite format 3\0\x10\0"), Some(true));
        assert_eq!(matches("weba", &[0x1A, 0x45, 0xDF, 0xA3, 1]), Some(true));
        assert_eq!(matches("mp4", b"ab"), Some(false));
        assert_eq!(matches("MTS", b"\0\0\0\0\x47\x40\0\x10"), None);
        assert_eq!(matches("wmv", &[0x30, 0x26, 0xB2, 0x75, 0x8E, 0x66, 0xCF, 0x11, 0xA6]), Some(true));
        assert_eq!(matches("rw2", b"IIU\0\x18\0\0\0"), Some(true));
        assert_eq!(matches("ogg", b"RIFF"), Some(false));
        assert_eq!(matches("rtf", b"{\\rtf1\\ansi"), Some(true));
        assert_eq!(matches("pst", b"!BDN\0\0\0\0SM"), Some(true));
        assert_eq!(matches("pages", b"PK\x03\x04"), Some(true));
        assert_eq!(matches("ttf", b"\0\x01\0\0\0\x0c"), Some(true));
        assert_eq!(matches("fit", b"\x0e\x20\x54\x08\0\0\0\0.FIT"), Some(true));
        assert_eq!(matches("blend", b"BLENDER-v300"), Some(true));
        assert_eq!(matches("rpm", b"PK"), Some(false));
    }
}
