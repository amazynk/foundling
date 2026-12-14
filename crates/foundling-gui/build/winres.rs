//! A Windows resource file (`.res`) with the app's icon and its application
//! manifest, written in plain Rust: no resource compiler (`rc.exe`,
//! `windres`) and no extra crate needed. The linker takes the `.res` file
//! as it is (MSVC's `link.exe` and `lld-link` both do).
//!
//! The format is the 32-bit resource file format: an empty first entry,
//! then one entry per resource, each a header followed by its data, both
//! padded to four bytes. See "Resource File Formats" in Microsoft's Win32
//! documentation.

/// `RT_ICON`: one picture of the icon.
const RT_ICON: u16 = 3;
/// `RT_GROUP_ICON`: the list of an icon's pictures.
const RT_GROUP_ICON: u16 = 14;
/// `RT_MANIFEST`.
const RT_MANIFEST: u16 = 24;
/// `CREATEPROCESS_MANIFEST_RESOURCE_ID`: the manifest Windows reads when
/// starting a program.
const MANIFEST_ID: u16 = 1;
/// The icon group's id. Explorer shows the group with the lowest id.
const ICON_GROUP_ID: u16 = 1;
/// English (United States), what resource compilers use by default.
const LANG_EN_US: u16 = 0x0409;
const MOVEABLE: u16 = 0x0010;
const PURE: u16 = 0x0020;
const DISCARDABLE: u16 = 0x1000;

/// Foundling's application manifest: runs as the person (the helper asks
/// for admin rights itself), sharp on every monitor (per-monitor DPI
/// awareness v2, falling back to per-monitor on older Windows 10), UTF-8 as
/// the program's code page, and the Windows versions it was made for.
pub const MANIFEST: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
  <assemblyIdentity type="win32" name="com.amazynk.Foundling" version="1.0.0.0"/>
  <description>Foundling</description>
  <trustInfo xmlns="urn:schemas-microsoft-com:asm.v3">
    <security>
      <requestedPrivileges>
        <requestedExecutionLevel level="asInvoker" uiAccess="false"/>
      </requestedPrivileges>
    </security>
  </trustInfo>
  <compatibility xmlns="urn:schemas-microsoft-com:compatibility.v1">
    <application>
      <!-- Windows 10 and 11 -->
      <supportedOS Id="{8e0f7a12-bfb3-4fe8-b9a5-48fd50a15a9a}"/>
      <!-- Windows 8.1 -->
      <supportedOS Id="{1f676c76-80e1-4239-95bb-83d0f6d0da78}"/>
    </application>
  </compatibility>
  <application xmlns="urn:schemas-microsoft-com:asm.v3">
    <windowsSettings>
      <dpiAware xmlns="http://schemas.microsoft.com/SMI/2005/WindowsSettings">true/pm</dpiAware>
      <dpiAwareness xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">PerMonitorV2, PerMonitor</dpiAwareness>
      <activeCodePage xmlns="http://schemas.microsoft.com/SMI/2019/WindowsSettings">UTF-8</activeCodePage>
      <longPathAware xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">true</longPathAware>
    </windowsSettings>
  </application>
</assembly>
"#;

/// One picture in an `.ico` file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IcoImage {
    /// The 8 bytes of the directory entry before the size and offset:
    /// width, height, colours, reserved, planes, bits per pixel.
    pub entry: [u8; 8],
    /// The picture (a PNG or a bitmap without its file header).
    pub data: Vec<u8>,
}

fn u16_at(b: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(b.get(at..at + 2)?.try_into().ok()?))
}

fn u32_at(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?))
}

/// The pictures in an `.ico` file.
pub fn parse_ico(ico: &[u8]) -> Result<Vec<IcoImage>, String> {
    if u16_at(ico, 0) != Some(0) || u16_at(ico, 2) != Some(1) {
        return Err("not an .ico file".into());
    }
    let count = usize::from(u16_at(ico, 4).ok_or("the .ico file is cut short")?);
    if count == 0 {
        return Err("the .ico file has no pictures".into());
    }
    (0..count)
        .map(|i| {
            let at = 6 + i * 16;
            let entry: [u8; 8] = ico
                .get(at..at + 8)
                .and_then(|e| e.try_into().ok())
                .ok_or("the .ico file's list of pictures is cut short")?;
            let size = u32_at(ico, at + 8).ok_or("the .ico file is cut short")? as usize;
            let offset = u32_at(ico, at + 12).ok_or("the .ico file is cut short")? as usize;
            let data = ico
                .get(offset..offset.checked_add(size).ok_or("bad picture size in the .ico file")?)
                .ok_or("a picture in the .ico file is cut short")?
                .to_vec();
            Ok(IcoImage { entry, data })
        })
        .collect()
}

/// Append one resource (numeric type and name) to `out`.
fn resource(out: &mut Vec<u8>, kind: u16, name: u16, flags: u16, lang: u16, data: &[u8]) {
    // Header: sizes, type and name as ordinals, then the fixed fields.
    // 8 + 4 + 4 + 16 = 32 bytes, already a multiple of four.
    let header_size: u32 = 32;
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out.extend_from_slice(&header_size.to_le_bytes());
    out.extend_from_slice(&0xFFFFu16.to_le_bytes());
    out.extend_from_slice(&kind.to_le_bytes());
    out.extend_from_slice(&0xFFFFu16.to_le_bytes());
    out.extend_from_slice(&name.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes()); // DataVersion
    out.extend_from_slice(&flags.to_le_bytes());
    out.extend_from_slice(&lang.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes()); // Version
    out.extend_from_slice(&0u32.to_le_bytes()); // Characteristics
    out.extend_from_slice(data);
    while out.len() % 4 != 0 {
        out.push(0);
    }
}

/// The whole `.res` file: the icon's pictures, its group, and the manifest.
pub fn res_file(ico: &[u8], manifest: &str) -> Result<Vec<u8>, String> {
    let images = parse_ico(ico)?;
    if images.len() > usize::from(u16::MAX - 1) {
        return Err("too many pictures in the .ico file".into());
    }
    let mut out = Vec::new();
    // The empty entry every .res file starts with.
    resource(&mut out, 0, 0, 0, 0, &[]);
    for (i, img) in images.iter().enumerate() {
        resource(&mut out, RT_ICON, i as u16 + 1, MOVEABLE | DISCARDABLE, LANG_EN_US, &img.data);
    }
    // The group: the .ico header and directory, with each picture's
    // resource id in place of its offset (14-byte entries).
    let mut group = Vec::new();
    group.extend_from_slice(&0u16.to_le_bytes());
    group.extend_from_slice(&1u16.to_le_bytes());
    group.extend_from_slice(&(images.len() as u16).to_le_bytes());
    for (i, img) in images.iter().enumerate() {
        group.extend_from_slice(&img.entry);
        group.extend_from_slice(&(img.data.len() as u32).to_le_bytes());
        group.extend_from_slice(&(i as u16 + 1).to_le_bytes());
    }
    resource(&mut out, RT_GROUP_ICON, ICON_GROUP_ID, MOVEABLE | PURE | DISCARDABLE, LANG_EN_US, &group);
    resource(&mut out, RT_MANIFEST, MANIFEST_ID, MOVEABLE | PURE, LANG_EN_US, manifest.as_bytes());
    Ok(out)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    /// A tiny .ico with two "pictures".
    fn ico() -> Vec<u8> {
        let mut v = vec![0, 0, 1, 0, 2, 0];
        let pics: [&[u8]; 2] = [b"abc", b"defgh"];
        let mut offset = 6 + 16 * pics.len();
        for (i, p) in pics.iter().enumerate() {
            v.extend_from_slice(&[16 * (i as u8 + 1), 16 * (i as u8 + 1), 0, 0, 1, 0, 32, 0]);
            v.extend_from_slice(&(p.len() as u32).to_le_bytes());
            v.extend_from_slice(&(offset as u32).to_le_bytes());
            offset += p.len();
        }
        for p in pics {
            v.extend_from_slice(p);
        }
        v
    }

    #[test]
    fn ico_pictures() {
        let imgs = parse_ico(&ico()).unwrap();
        assert_eq!(imgs.len(), 2);
        assert_eq!(imgs[1].data, b"defgh");
        assert_eq!(imgs[1].entry[0], 32);
        assert!(parse_ico(b"nope").is_err());
        let mut short = ico();
        short.truncate(30);
        assert!(parse_ico(&short).is_err());
    }

    #[test]
    fn res_layout() {
        let res = res_file(&ico(), "<m/>").unwrap();
        // The empty first entry.
        assert_eq!(&res[..8], &[0, 0, 0, 0, 32, 0, 0, 0]);
        assert_eq!(&res[8..16], &[0xFF, 0xFF, 0, 0, 0xFF, 0xFF, 0, 0]);
        // Walk the entries: (type, name, size).
        let mut at = 0;
        let mut seen = vec![];
        while at < res.len() {
            let size = u32_at(&res, at).unwrap() as usize;
            let header = u32_at(&res, at + 4).unwrap() as usize;
            seen.push((u16_at(&res, at + 10).unwrap(), u16_at(&res, at + 14).unwrap(), size));
            at += (header + size).div_ceil(4) * 4;
        }
        assert_eq!(at, res.len());
        assert_eq!(
            seen,
            [(0, 0, 0), (RT_ICON, 1, 3), (RT_ICON, 2, 5), (RT_GROUP_ICON, 1, 6 + 2 * 14), (RT_MANIFEST, 1, 4)]
        );
    }

    #[test]
    fn the_real_icon_and_manifest() {
        let ico = std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/../../packaging/icons/foundling.ico")).unwrap();
        let n = parse_ico(&ico).unwrap().len();
        assert!(n >= 4, "{n} pictures");
        assert!(res_file(&ico, MANIFEST).is_ok());
        for must in ["asInvoker", "PerMonitorV2", "UTF-8"] {
            assert!(MANIFEST.contains(must), "{must}");
        }
    }
}
