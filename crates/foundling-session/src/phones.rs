//! Phones, tablets and cameras plugged in by USB.
//!
//! They aren't drives: an iPhone talks Apple's own protocol, Android phones
//! share their files over MTP, cameras (and phones set to "PTP") over PTP.
//! None of them lets a program read the storage underneath, so they can't
//! be searched. Seeing one is still useful: the window can explain what to
//! do instead, rather than leave the person wondering why it isn't listed.
//!
//! - Linux reads `/sys/bus/usb/devices` directly.
//! - macOS reads `ioreg -p IOUSB -l -w 0` (throttled in `Session::poll`).
//! - Windows queries `Win32_PnPEntity` via hidden PowerShell (throttled in `Session::poll`).

use std::path::Path;

use foundling_api::{PhoneInfo, PhoneKind};

/// Apple's USB vendor id.
const APPLE: u16 = 0x05ac;

/// The phones and cameras plugged in right now.
pub fn list_phones() -> Vec<PhoneInfo> {
    #[cfg(target_os = "linux")]
    {
        phones_in(Path::new("/sys/bus/usb/devices"))
    }
    #[cfg(target_os = "macos")]
    {
        list_phones_macos()
    }
    #[cfg(windows)]
    {
        list_phones_windows()
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        Vec::new()
    }
}

#[cfg(target_os = "macos")]
fn list_phones_macos() -> Vec<PhoneInfo> {
    let usb_plane = foundling_sys::command("ioreg")
        .args(["-p", "IOUSB", "-l", "-w", "0"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default();
    let iface_plane = foundling_sys::command("ioreg")
        .args(["-r", "-c", "IOUSBHostInterface", "-d", "1", "-l", "-w", "0"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default();
    parse_macos_ioreg_combined(&usb_plane, &iface_plane)
}

#[cfg(windows)]
fn list_phones_windows() -> Vec<PhoneInfo> {
    const SCRIPT: &str = "[Console]::OutputEncoding = [Text.Encoding]::UTF8; Get-CimInstance Win32_PnPEntity | Where-Object { $_.PNPClass -in 'WPD','Image','Camera' -or $_.DeviceID -like '*VID_05AC*' } | Select-Object PNPClass,Name,DeviceID | ConvertTo-Json -Compress";
    let Ok(out) =
        foundling_sys::command("powershell").args(["-NoProfile", "-NonInteractive", "-Command", SCRIPT]).output()
    else {
        return Vec::new();
    };
    if !out.status.success() {
        return Vec::new();
    }
    parse_windows_pnp_json(&String::from_utf8_lossy(&out.stdout))
}

/// Whether an Apple product id is an iPhone, iPad or iPod touch (they sit
/// together at 0x1290–0x12af; keyboards, mice and adapters don't).
fn apple_handheld(product: u16) -> bool {
    (0x1290..=0x12af).contains(&product)
}

fn read_trim(p: &Path) -> Option<String> {
    std::fs::read_to_string(p).ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

fn hex(p: &Path) -> Option<u16> {
    u16::from_str_radix(&read_trim(p)?, 16).ok()
}

/// What one USB device is, from its sysfs folder.
fn classify(dev: &Path) -> Option<PhoneKind> {
    let vendor = hex(&dev.join("idVendor"))?;
    let product = hex(&dev.join("idProduct")).unwrap_or(0);
    if vendor == APPLE && apple_handheld(product) {
        return Some(PhoneKind::Iphone);
    }
    let dev_name = dev.file_name()?.to_str()?.to_string();
    let mut kind = None;
    for e in std::fs::read_dir(dev).ok()?.flatten().take(64) {
        let name = e.file_name();
        let Some(name) = name.to_str() else { continue };
        // Interfaces are "<device>:<config>.<interface>".
        if !name.starts_with(&format!("{dev_name}:")) {
            continue;
        }
        let ip = e.path();
        let class = hex(&ip.join("bInterfaceClass"));
        let sub = hex(&ip.join("bInterfaceSubClass"));
        let label = read_trim(&ip.join("interface")).unwrap_or_default().to_ascii_uppercase();
        if label.contains("MTP") {
            return Some(PhoneKind::Android);
        }
        // Still Image class, subclass 1: PTP.
        if class == Some(0x06) && sub == Some(0x01) {
            kind = Some(PhoneKind::Camera);
        }
    }
    kind
}

/// The phones and cameras among the USB devices listed in `root` (Linux sysfs).
pub fn phones_in(root: &Path) -> Vec<PhoneInfo> {
    let Ok(rd) = std::fs::read_dir(root) else { return Vec::new() };
    let mut out: Vec<(String, PhoneInfo)> = Vec::new();
    for e in rd.flatten().take(512) {
        let name = e.file_name().to_string_lossy().into_owned();
        // Interfaces (with ':') and the root hubs ("usb1") aren't devices.
        if name.contains(':') || name.starts_with("usb") {
            continue;
        }
        let dev = e.path();
        let Some(kind) = classify(&dev) else { continue };
        let product = read_trim(&dev.join("product"));
        let maker = read_trim(&dev.join("manufacturer"));
        let shown = match (product, maker) {
            (Some(p), _) => p,
            (None, Some(m)) => m,
            (None, None) if kind == PhoneKind::Iphone => "iPhone".to_string(),
            (None, None) => String::new(),
        };
        out.push((name, PhoneInfo { name: shown, kind }));
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out.into_iter().map(|(_, p)| p).collect()
}

#[derive(Debug, Default, Clone)]
struct IoregNode {
    depth: usize,
    vendor: Option<u16>,
    product: Option<u16>,
    location_id: Option<u64>,
    device_class: Option<u16>,
    product_name: Option<String>,
    vendor_name: Option<String>,
    iface_class: Option<u16>,
    iface_subclass: Option<u16>,
    iface_name: Option<String>,
    is_device: bool,
    is_iface: bool,
}

#[derive(Debug, Default, Clone)]
struct UsbCandidate {
    vendor: Option<u16>,
    product: Option<u16>,
    location_id: Option<u64>,
    product_name: Option<String>,
    vendor_name: Option<String>,
    kind: Option<PhoneKind>,
}

impl UsbCandidate {
    fn apply_iface(&mut self, iface_class: Option<u16>, iface_subclass: Option<u16>, iface_name: Option<&str>) {
        if self.kind == Some(PhoneKind::Iphone) {
            return;
        }
        let label = iface_name.unwrap_or("").to_ascii_uppercase();
        if label.contains("MTP") {
            self.kind = Some(PhoneKind::Android);
        } else if self.kind.is_none() && iface_class == Some(0x06) && iface_subclass == Some(0x01) {
            self.kind = Some(PhoneKind::Camera);
        }
    }
}

fn parse_ioreg_nodes(text: &str) -> Vec<IoregNode> {
    let mut nodes: Vec<IoregNode> = Vec::new();
    let mut cur: Option<IoregNode> = None;

    for raw in text.lines() {
        if let Some(plus) = raw.find("+-o ")
            && raw[..plus].bytes().all(|b| matches!(b, b' ' | b'|' | b'\t'))
        {
            if let Some(prev) = cur.take() {
                nodes.push(prev);
            }
            let header = &raw[plus..];
            let is_iface = ["<class IOUSBHostInterface", "<class IOUSBInterface", "<class AppleUSBInterface"]
                .iter()
                .any(|c| header.contains(c));
            let is_device = !is_iface
                && ["<class IOUSBHostDevice", "<class IOUSBDevice", "<class AppleUSBDevice"]
                    .iter()
                    .any(|c| header.contains(c))
                && !header.contains("RootHub");
            cur = Some(IoregNode { depth: plus, is_device, is_iface, ..Default::default() });
            continue;
        }
        let Some(node) = cur.as_mut() else { continue };
        let trimmed = raw.trim_start_matches([' ', '|', '\t']).trim();
        let Some((k, v)) = trimmed.split_once('=') else { continue };
        let key = k.trim().trim_matches('"');
        let val = v.trim();
        match key {
            "idVendor" => node.vendor = parse_ioreg_u64(val).and_then(|n| u16::try_from(n).ok()),
            "idProduct" => node.product = parse_ioreg_u64(val).and_then(|n| u16::try_from(n).ok()),
            "locationID" => node.location_id = parse_ioreg_u64(val),
            "bDeviceClass" => node.device_class = parse_ioreg_u64(val).and_then(|n| u16::try_from(n).ok()),
            "bInterfaceClass" => node.iface_class = parse_ioreg_u64(val).and_then(|n| u16::try_from(n).ok()),
            "bInterfaceSubClass" => node.iface_subclass = parse_ioreg_u64(val).and_then(|n| u16::try_from(n).ok()),
            "USB Product Name" | "kUSBProductString" => node.product_name = parse_ioreg_str(val),
            "USB Vendor Name" | "kUSBVendorString" => node.vendor_name = parse_ioreg_str(val),
            "USB Interface Name" | "kUSBString" => node.iface_name = parse_ioreg_str(val),
            _ => {}
        }
    }
    if let Some(prev) = cur.take() {
        nodes.push(prev);
    }
    nodes
}

/// Parse `ioreg -p IOUSB -l -w 0` output into detected phones and cameras.
pub fn parse_macos_ioreg(text: &str) -> Vec<PhoneInfo> {
    parse_macos_ioreg_combined(text, "")
}

/// Parse both `ioreg -p IOUSB -l -w 0` (devices/hubs) and `ioreg -r -c
/// IOUSBHostInterface -d 1 -l -w 0` (interfaces in the IOService plane).
pub fn parse_macos_ioreg_combined(usb_plane: &str, iface_plane: &str) -> Vec<PhoneInfo> {
    let mut devices: Vec<UsbCandidate> = Vec::new();
    let mut stack: Vec<(usize, Option<usize>)> = Vec::new();

    for node in parse_ioreg_nodes(usb_plane) {
        while stack.last().is_some_and(|(d, _)| *d >= node.depth) {
            stack.pop();
        }
        if node.is_iface {
            if let Some((_, Some(idx))) = stack.last() {
                devices[*idx].apply_iface(node.iface_class, node.iface_subclass, node.iface_name.as_deref());
            }
            stack.push((node.depth, None));
            continue;
        }
        let is_hub = node.device_class == Some(9);
        if node.is_device
            && !is_hub
            && let Some(vendor) = node.vendor
        {
            let product = node.product.unwrap_or(0);
            let kind = if vendor == APPLE && apple_handheld(product) { Some(PhoneKind::Iphone) } else { None };
            let idx = devices.len();
            devices.push(UsbCandidate {
                vendor: Some(vendor),
                product: node.product,
                location_id: node.location_id,
                product_name: node.product_name,
                vendor_name: node.vendor_name,
                kind,
            });
            stack.push((node.depth, Some(idx)));
        } else {
            stack.push((node.depth, None));
        }
    }

    for node in parse_ioreg_nodes(iface_plane) {
        if !node.is_iface {
            continue;
        }
        let matched = devices.iter().position(|d| {
            (d.location_id.is_some() && d.location_id == node.location_id)
                || (d.vendor.is_some()
                    && d.vendor == node.vendor
                    && d.product == node.product
                    && (d.product_name.is_none() || node.product_name.is_none() || d.product_name == node.product_name))
        });
        let idx = match matched {
            Some(i) => {
                if devices[i].product_name.is_none() {
                    devices[i].product_name = node.product_name.clone();
                }
                if devices[i].vendor_name.is_none() {
                    devices[i].vendor_name = node.vendor_name.clone();
                }
                i
            }
            None => {
                let kind = if node.vendor == Some(APPLE) && apple_handheld(node.product.unwrap_or(0)) {
                    Some(PhoneKind::Iphone)
                } else {
                    None
                };
                let i = devices.len();
                devices.push(UsbCandidate {
                    vendor: node.vendor,
                    product: node.product,
                    location_id: node.location_id,
                    product_name: node.product_name.clone(),
                    vendor_name: node.vendor_name.clone(),
                    kind,
                });
                i
            }
        };
        devices[idx].apply_iface(node.iface_class, node.iface_subclass, node.iface_name.as_deref());
    }

    let mut out: Vec<PhoneInfo> = Vec::new();
    for dev in devices {
        let Some(kind) = dev.kind else { continue };
        let name = dev
            .product_name
            .or(dev.vendor_name)
            .unwrap_or_else(|| if kind == PhoneKind::Iphone { "iPhone".to_string() } else { String::new() });
        let info = PhoneInfo { name, kind };
        if !out.contains(&info) {
            out.push(info);
        }
    }
    out
}

fn parse_ioreg_u64(val: &str) -> Option<u64> {
    let s = val.trim();
    if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        u64::from_str_radix(hex, 16).ok()
    } else {
        s.parse::<u64>().ok()
    }
}

fn parse_ioreg_str(val: &str) -> Option<String> {
    let s = val.trim();
    let inner = s.strip_prefix('"')?.strip_suffix('"')?.trim();
    (!inner.is_empty()).then(|| inner.to_string())
}

/// Parse PowerShell `Get-CimInstance Win32_PnPEntity | Select-Object PNPClass,Name,DeviceID | ConvertTo-Json` output.
pub fn parse_windows_pnp_json(text: &str) -> Vec<PhoneInfo> {
    let trimmed = text.trim_start_matches('\u{feff}').trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed) else {
        return Vec::new();
    };
    let objs: Vec<&serde_json::Map<String, serde_json::Value>> = match &val {
        serde_json::Value::Array(arr) => arr.iter().filter_map(|v| v.as_object()).collect(),
        serde_json::Value::Object(obj) => vec![obj],
        _ => return Vec::new(),
    };
    let mut out = Vec::new();
    for obj in objs {
        if let Some(info) = classify_windows_map(obj)
            && !out.contains(&info)
        {
            out.push(info);
        }
    }
    out
}

fn classify_windows_map(obj: &serde_json::Map<String, serde_json::Value>) -> Option<PhoneInfo> {
    let str_field = |k: &str| obj.get(k).and_then(|v| v.as_str()).unwrap_or("").to_string();
    let pnp_class = str_field("PNPClass").to_ascii_uppercase();
    let name = str_field("Name");
    let dev_id = str_field("DeviceID").to_ascii_uppercase();
    let upper_name = name.to_ascii_uppercase();

    // Apple iPhone/iPad VID 05AC with handheld PID 129x / 12Ax.
    if let Some(pid) = extract_usb_pid(&dev_id, "VID_05AC")
        && apple_handheld(pid)
    {
        return Some(PhoneInfo {
            name: if name.is_empty() { "iPhone".to_string() } else { name },
            kind: PhoneKind::Iphone,
        });
    }

    if pnp_class == "WPD"
        && (dev_id.contains("MTP")
            || upper_name.contains("MTP")
            || dev_id.starts_with("USB\\")
            || (dev_id.starts_with("SWD\\WPDBUSENUM\\") && dev_id.contains("_??_USB#") && !dev_id.contains("USBSTOR#")))
    {
        // Skip generic USB mass-storage / card reader names if misfiled under WPD.
        if upper_name.contains("CARD READER") || upper_name.contains("MASS STORAGE") {
            return None;
        }
        return Some(PhoneInfo { name, kind: PhoneKind::Android });
    }

    if matches!(pnp_class.as_str(), "IMAGE" | "CAMERA") {
        if upper_name.contains("INTEGRATED CAMERA") || upper_name.contains("WEBCAM") || dev_id.contains("USB\\ROOT_HUB")
        {
            return None;
        }
        return Some(PhoneInfo { name, kind: PhoneKind::Camera });
    }

    None
}

fn extract_usb_pid(dev_id: &str, vid_tag: &str) -> Option<u16> {
    let pos = dev_id.find(vid_tag)?;
    let rest = &dev_id[pos..];
    let pid_pos = rest.find("PID_")?;
    let hex_part = rest.get(pid_pos + 4..pid_pos + 8)?;
    u16::from_str_radix(hex_part, 16).ok()
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    // Linux sysfs names contain a colon, which Windows reserves for streams.
    #[cfg(unix)]
    fn dev(root: &Path, name: &str, vendor: &str, product: &str, label: Option<&str>, ifs: &[(&str, &str, &str)]) {
        let d = root.join(name);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("idVendor"), format!("{vendor}\n")).unwrap();
        std::fs::write(d.join("idProduct"), format!("{product}\n")).unwrap();
        if let Some(l) = label {
            std::fs::write(d.join("product"), format!("{l}\n")).unwrap();
        }
        for (i, (class, sub, text)) in ifs.iter().enumerate() {
            let ip = d.join(format!("{name}:1.{i}"));
            std::fs::create_dir_all(&ip).unwrap();
            std::fs::write(ip.join("bInterfaceClass"), format!("{class}\n")).unwrap();
            std::fs::write(ip.join("bInterfaceSubClass"), format!("{sub}\n")).unwrap();
            std::fs::write(ip.join("interface"), format!("{text}\n")).unwrap();
        }
    }

    #[cfg(unix)]
    #[test]
    fn iphones_android_phones_and_cameras_are_told_apart() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path();
        dev(root, "1-1", "05ac", "12a8", Some("iPhone"), &[("06", "01", "PTP"), ("ff", "fe", "Apple USB Multiplexor")]);
        dev(root, "1-2", "18d1", "4ee1", Some("Pixel 8"), &[("ff", "ff", "MTP")]);
        dev(root, "1-3", "04a9", "32b4", Some("Canon Digital Camera"), &[("06", "01", "")]);
        // A keyboard from Apple, and a card reader: not phones.
        dev(root, "1-4", "05ac", "024f", Some("Magic Keyboard"), &[("03", "01", "")]);
        dev(root, "2-1", "0bda", "0129", Some("USB3.0-CRW"), &[("08", "06", "")]);
        dev(root, "usb1", "1d6b", "0002", None, &[]);
        let p = phones_in(root);
        assert_eq!(
            p,
            vec![
                PhoneInfo { name: "iPhone".into(), kind: PhoneKind::Iphone },
                PhoneInfo { name: "Pixel 8".into(), kind: PhoneKind::Android },
                PhoneInfo { name: "Canon Digital Camera".into(), kind: PhoneKind::Camera },
            ]
        );
        assert!(phones_in(&root.join("missing")).is_empty());
    }

    #[test]
    fn macos_ioreg_parses_iphone_android_and_ptp_camera() {
        let sample = r#"
+-o Root  <class IORegistryEntry, id 0x1>
  +-o iPhone@01100000  <class IOUSBHostDevice, id 0x2>
    {
      "idVendor" = 1452
      "idProduct" = 4776
      "USB Product Name" = "iPhone"
    }
    +-o PTP@0  <class IOUSBHostInterface, id 0x3>
      {
        "bInterfaceClass" = 6
        "bInterfaceSubClass" = 1
        "USB Interface Name" = "PTP"
      }
  +-o Pixel 8@01200000  <class IOUSBHostDevice, id 0x4>
    {
      "idVendor" = 6353
      "idProduct" = 20193
      "USB Product Name" = "Pixel 8"
    }
    +-o MTP@0  <class IOUSBHostInterface, id 0x5>
      {
        "bInterfaceClass" = 255
        "bInterfaceSubClass" = 255
        "USB Interface Name" = "MTP"
      }
  +-o EOS R6@01300000  <class IOUSBHostDevice, id 0x6>
    {
      "idVendor" = 1193
      "idProduct" = 12980
      "USB Product Name" = "Canon EOS R6"
    }
    +-o StillImage@0  <class IOUSBHostInterface, id 0x7>
      {
        "bInterfaceClass" = 6
        "bInterfaceSubClass" = 1
      }
  +-o Magic Keyboard@01400000  <class IOUSBHostDevice, id 0x8>
    {
      "idVendor" = 1452
      "idProduct" = 591
      "USB Product Name" = "Magic Keyboard"
    }
    +-o HID@0  <class IOUSBHostInterface, id 0x9>
      {
        "bInterfaceClass" = 3
        "bInterfaceSubClass" = 1
      }
"#;
        assert_eq!(
            parse_macos_ioreg(sample),
            vec![
                PhoneInfo { name: "iPhone".into(), kind: PhoneKind::Iphone },
                PhoneInfo { name: "Pixel 8".into(), kind: PhoneKind::Android },
                PhoneInfo { name: "Canon EOS R6".into(), kind: PhoneKind::Camera },
            ]
        );
    }

    #[test]
    fn windows_pnp_json_parses_array_and_single_object() {
        let json = r#"[
            {"PNPClass":"USB","Name":"Apple iPhone","DeviceID":"USB\\VID_05AC\u0026PID_12A8\\0001"},
            {"PNPClass":"WPD","Name":"Pixel 8","DeviceID":"USB\\VID_18D1\u0026PID_4EE1\\99"},
            {"PNPClass":"Image","Name":"Canon Digital Camera","DeviceID":"USB\\VID_04A9\u0026PID_32B4\\77"},
            {"PNPClass":"Camera","Name":"Integrated Camera","DeviceID":"USB\\VID_04F2\u0026PID_B6BF\\1"}
        ]"#;
        assert_eq!(
            parse_windows_pnp_json(json),
            vec![
                PhoneInfo { name: "Apple iPhone".into(), kind: PhoneKind::Iphone },
                PhoneInfo { name: "Pixel 8".into(), kind: PhoneKind::Android },
                PhoneInfo { name: "Canon Digital Camera".into(), kind: PhoneKind::Camera },
            ]
        );
        let single = r#"{"PNPClass":"WPD","Name":"Galaxy S24","DeviceID":"USB\\VID_04E8\u0026PID_6860\\MTP"}"#;
        assert_eq!(
            parse_windows_pnp_json(single),
            vec![PhoneInfo { name: "Galaxy S24".into(), kind: PhoneKind::Android }]
        );

        let edge_cases = "\u{feff}[
            {\"Name\":\"DeviceID\",\"PNPClass\":\"WPD\",\"DeviceID\":\"SWD\\\\WPDBUSENUM\\\\_??_USB#VID_18D1&PID_4EE1#99\"},
            {\"PNPClass\":\"WPD\",\"Name\":\"SD Card Reader\",\"DeviceID\":\"SWD\\\\WPDBUSENUM\\\\_??_USBSTOR#DISK&VEN_GEN#1\"},
            {\"PNPClass\":\"USB\",\"Name\":\"My Phone \\uD83D\\uDCF1\",\"DeviceID\":\"USB\\\\VID_05AC\\\\0001\",\"Extra\":{\"Nested\":\"PID_12A8\"}},
            {\"PNPClass\":\"USB\",\"Name\":\"Phone \\uD83D\\uDCF1\",\"DeviceID\":\"USB\\\\VID_05AC\\u0026PID_12A8\\\\2\"}
        ]";
        assert_eq!(
            parse_windows_pnp_json(edge_cases),
            vec![
                PhoneInfo { name: "DeviceID".into(), kind: PhoneKind::Android },
                PhoneInfo { name: "Phone 📱".into(), kind: PhoneKind::Iphone },
            ]
        );
    }

    #[test]
    fn macos_ioreg_handles_hubs_pipes_and_separate_interface_plane() {
        let usb_plane = r#"
+-o Root  <class IORegistryEntry, id 0x1>
  | +-o USB2.0 Hub@01100000  <class IOUSBHostDevice, id 0x2>
  |   {
  |     "bDeviceClass" = 9
  |     "idVendor" = 1507
  |     "idProduct" = 1544
  |     "USB Product Name" = "USB2.0 Hub"
  |   }
  | | +-o iPhone@01110000  <class IOUSBHostDevice, id 0x3>
  | |   {
  | |   | "idVendor" = 1452
  | |   | "idProduct" = 4776
  | |   | "locationID" = 17891328
  | |   | "USB Product Name" = "iPhone"
  | |   }
  | | +-o Pixel 8@01120000  <class IOUSBHostDevice, id 0x4>
  | |   {
  | |   | | "idVendor" = 6353
  | |   | | "idProduct" = 20193
  | |   | | "locationID" = 17956864
  | |   | | "USB Product Name" = "Pixel 8"
  | |   }
"#;
        let iface_plane = r#"
+-o PTP@0  <class IOUSBHostInterface, id 0x10>
    {
      "idVendor" = 6353
      "idProduct" = 20193
      "locationID" = 17956864
      "bInterfaceClass" = 6
      "bInterfaceSubClass" = 1
      "USB Product Name" = "Pixel 8"
    }
+-o MTP@1  <class IOUSBHostInterface, id 0x11>
    {
      "idVendor" = 6353
      "idProduct" = 20193
      "locationID" = 17956864
      "bInterfaceClass" = 255
      "bInterfaceSubClass" = 255
      "USB Interface Name" = "MTP"
      "USB Product Name" = "Pixel 8"
    }
"#;
        assert_eq!(
            parse_macos_ioreg_combined(usb_plane, iface_plane),
            vec![
                PhoneInfo { name: "iPhone".into(), kind: PhoneKind::Iphone },
                PhoneInfo { name: "Pixel 8".into(), kind: PhoneKind::Android },
            ]
        );
    }
}
