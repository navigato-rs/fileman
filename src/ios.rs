//! Connected iPhones and iPads, listed in Go To and opened as a normal folder.
//!
//! Linux only. A desktop session often exposes the device already, through
//! kio-fuse or gvfs. Fileman uses that folder. Otherwise it mounts the device
//! with ifuse under the runtime directory.

use std::path::{Path, PathBuf};
#[cfg(target_os = "linux")]
use std::process::Command;

/// One device row in the Go To list.
pub struct IosPlace {
    pub label: String,
    pub udid: String,
    /// Set when a folder for this device can be opened right now.
    pub mounted_at: Option<PathBuf>,
}

/// Devices Fileman can open. Empty when nothing is plugged in, when the
/// tools and desktop mounts are both absent, or when not on Linux.
///
/// A phone shows up through kio-fuse, gvfs, or ifuse. Those are wired up
/// on Linux only.
pub fn discover() -> Vec<IosPlace> {
    discover_impl()
}

#[cfg(not(target_os = "linux"))]
fn discover_impl() -> Vec<IosPlace> {
    Vec::new()
}

#[cfg(target_os = "linux")]
fn discover_impl() -> Vec<IosPlace> {
    let runtime = runtime_dir();
    let desktop = desktop_mounts(runtime.as_deref());
    let mut udids = connected_udids();
    // `idevice_id` is missing, but the desktop has already mounted a device.
    if udids.is_empty() {
        udids.extend(desktop.iter().map(|mount| mount.udid.clone()));
    }
    let mut found = Vec::new();
    for udid in udids {
        let mounted_at = desktop
            .iter()
            .find(|mount| same_udid(&mount.udid, &udid))
            .map(|mount| mount.path.clone())
            .or_else(|| {
                let managed = mount_root().join(&udid);
                is_openable(&managed).then_some(managed)
            });
        let info = device_info(&udid);
        found.push(FoundDevice {
            udid,
            info,
            mounted_at,
        });
    }
    label_places(found)
}

/// Mount `udid` with ifuse and return the folder to open.
pub fn mount(udid: &str) -> Result<PathBuf, String> {
    mount_impl(udid)
}

#[cfg(not(target_os = "linux"))]
fn mount_impl(_udid: &str) -> Result<PathBuf, String> {
    Err("Opening an iPhone is only supported on Linux".to_string())
}

#[cfg(target_os = "linux")]
fn mount_impl(udid: &str) -> Result<PathBuf, String> {
    if !is_udid(udid) {
        return Err("Not an iOS device".to_string());
    }
    let dest = mount_root().join(udid);
    if is_openable(&dest) {
        return Ok(dest);
    }
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|err| format!("Could not create {}: {err}", parent.display()))?;
    }
    if !dest.exists() {
        std::fs::create_dir(&dest)
            .map_err(|err| format!("Could not create {}: {err}", dest.display()))?;
    }
    let program = program("ifuse")
        .ok_or_else(|| "ifuse is not installed, so the iPhone cannot be opened".to_string())?;
    let output = Command::new(program)
        .arg(&dest)
        .arg("--udid")
        .arg(udid)
        .output()
        .map_err(|err| format!("ifuse failed to start: {err}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stderr = stderr.trim();
        if stderr.is_empty() {
            return Err(format!("ifuse exited with {}", output.status));
        }
        return Err(stderr.to_string());
    }
    Ok(dest)
}

/// Directory where Fileman mounts a device that the desktop has not exposed.
pub fn mount_root() -> PathBuf {
    if let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR") {
        let path = PathBuf::from(&dir);
        if !dir.is_empty() && path.is_dir() {
            return path.join("fileman/ios");
        }
    }
    if let Some(home) = std::env::var_os("HOME") {
        return PathBuf::from(home).join(".cache/fileman/ios");
    }
    std::env::temp_dir().join("fileman-ios")
}

/// A folder Fileman can list: our ifuse mount, or a desktop AFC directory.
pub fn is_openable(path: &Path) -> bool {
    if is_mount_point(path) {
        return true;
    }
    is_desktop_afc(path) && path.is_dir()
}

// Discovery helpers stay out of a non-Linux binary. Clippy on macOS and
// Windows does not pass `--tests`, so a test-only caller still counts as dead
// code there. `cfg(test)` keeps the unit tests.
#[cfg(any(target_os = "linux", test))]
struct DeviceInfo {
    name: String,
    kind: String,
}

#[cfg(any(target_os = "linux", test))]
struct FoundDevice {
    udid: String,
    info: DeviceInfo,
    mounted_at: Option<PathBuf>,
}

// The walk looks at real kio and gvfs directories. The gvfs name contains
// `:`, which Windows will not create, so the fixture test is Unix-only.
#[cfg(any(target_os = "linux", all(test, unix)))]
struct DesktopMount {
    udid: String,
    path: PathBuf,
}

#[cfg(any(target_os = "linux", test))]
fn label_places(found: Vec<FoundDevice>) -> Vec<IosPlace> {
    let labels: Vec<String> = found
        .iter()
        .map(|device| place_label(&device.info.kind, &device.info.name))
        .collect();
    found
        .into_iter()
        .enumerate()
        .map(|(index, device)| {
            let label = &labels[index];
            let duplicated = labels
                .iter()
                .enumerate()
                .any(|(other, candidate)| other != index && candidate == label);
            let label = if duplicated {
                format!("{label} ({})", udid_tail(&device.udid))
            } else {
                label.clone()
            };
            IosPlace {
                label,
                udid: device.udid,
                mounted_at: device.mounted_at,
            }
        })
        .collect()
}

#[cfg(target_os = "linux")]
fn device_info(udid: &str) -> DeviceInfo {
    let Some(text) = command_stdout("ideviceinfo", &["-u", udid]) else {
        return DeviceInfo {
            name: String::new(),
            kind: "iPhone".to_string(),
        };
    };
    let name = info_value(&text, "DeviceName").unwrap_or("").to_string();
    let product = info_value(&text, "ProductType").unwrap_or("");
    DeviceInfo {
        name,
        kind: device_kind(product).to_string(),
    }
}

#[cfg(target_os = "linux")]
fn connected_udids() -> Vec<String> {
    let Some(text) = command_stdout("idevice_id", &["-l"]) else {
        return Vec::new();
    };
    parse_udids(&text)
}

#[cfg(target_os = "linux")]
fn runtime_dir() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR") {
        let path = PathBuf::from(&dir);
        if !dir.is_empty() && path.is_dir() {
            return Some(path);
        }
    }
    let uid = current_uid()?;
    let path = PathBuf::from("/run/user").join(uid.to_string());
    path.is_dir().then_some(path)
}

#[cfg(target_os = "linux")]
fn current_uid() -> Option<u32> {
    let text = std::fs::read_to_string("/proc/self/status").ok()?;
    for line in text.lines() {
        let Some(rest) = line.strip_prefix("Uid:") else {
            continue;
        };
        return rest.split_whitespace().next()?.parse().ok();
    }
    None
}

#[cfg(any(target_os = "linux", all(test, unix)))]
fn desktop_mounts(runtime: Option<&Path>) -> Vec<DesktopMount> {
    let Some(runtime) = runtime else {
        return Vec::new();
    };
    let mut found = Vec::new();
    if let Ok(entries) = std::fs::read_dir(runtime) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with("kio-fuse") {
                collect_kio_afc(&entry.path().join("afc"), &mut found);
            }
        }
    }
    collect_gvfs_afc(&runtime.join("gvfs"), &mut found);
    found
}

#[cfg(any(target_os = "linux", all(test, unix)))]
fn collect_kio_afc(afc: &Path, found: &mut Vec<DesktopMount>) {
    let Ok(entries) = std::fs::read_dir(afc) else {
        return;
    };
    for entry in entries.flatten() {
        let udid = entry.file_name().to_string_lossy().into_owned();
        if is_udid(&udid) && entry.path().is_dir() {
            push_mount(found, udid, entry.path());
        }
    }
}

#[cfg(any(target_os = "linux", all(test, unix)))]
fn collect_gvfs_afc(gvfs: &Path, found: &mut Vec<DesktopMount>) {
    let Ok(entries) = std::fs::read_dir(gvfs) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(udid) = gvfs_afc_udid(&name) else {
            continue;
        };
        if entry.path().is_dir() {
            push_mount(found, udid, entry.path());
        }
    }
}

#[cfg(any(target_os = "linux", all(test, unix)))]
fn push_mount(found: &mut Vec<DesktopMount>, udid: String, path: PathBuf) {
    if found.iter().any(|mount| same_udid(&mount.udid, &udid)) {
        return;
    }
    found.push(DesktopMount { udid, path });
}

#[cfg(target_os = "linux")]
fn command_stdout(name: &str, args: &[&str]) -> Option<String> {
    let program = program(name)?;
    let output = Command::new(program).args(args).output().ok()?;
    if !output.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&output.stdout).into_owned())
}

#[cfg(target_os = "linux")]
fn program(name: &str) -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path) {
            let candidate = dir.join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    // A desktop launch can omit these directories from PATH.
    for dir in ["/run/current-system/sw/bin", "/usr/bin", "/usr/local/bin"] {
        let candidate = Path::new(dir).join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn is_mount_point(path: &Path) -> bool {
    let Ok(text) = std::fs::read_to_string("/proc/mounts") else {
        return false;
    };
    let want = path.to_string_lossy();
    text.lines().any(|line| {
        line.split_whitespace()
            .nth(1)
            .is_some_and(|point| point == want)
    })
}

fn is_desktop_afc(path: &Path) -> bool {
    let text = path.to_string_lossy();
    (text.contains("/kio-fuse") && text.contains("/afc/")) || text.contains("/gvfs/afc:")
}

#[cfg(any(target_os = "linux", test))]
fn same_udid(left: &str, right: &str) -> bool {
    left.eq_ignore_ascii_case(right)
}

#[cfg(any(target_os = "linux", test))]
fn udid_tail(udid: &str) -> &str {
    let tail = udid.rfind('-').map(|index| index + 1).unwrap_or(0);
    let tail = &udid[tail..];
    if tail.len() <= 4 {
        tail
    } else {
        &tail[tail.len() - 4..]
    }
}

#[cfg(any(target_os = "linux", test))]
fn parse_udids(text: &str) -> Vec<String> {
    let mut udids: Vec<String> = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if is_udid(line) && !udids.iter().any(|udid| same_udid(udid, line)) {
            udids.push(line.to_string());
        }
    }
    udids
}

#[cfg(any(target_os = "linux", test))]
fn is_udid(text: &str) -> bool {
    let len = text.len();
    if !(24..=44).contains(&len) {
        return false;
    }
    text.chars().all(|ch| ch.is_ascii_hexdigit() || ch == '-')
}

#[cfg(any(target_os = "linux", test))]
fn info_value<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    for line in text.lines() {
        let Some((found, value)) = line.split_once(':') else {
            continue;
        };
        if found.trim() == key {
            let value = value.trim();
            if !value.is_empty() {
                return Some(value);
            }
        }
    }
    None
}

#[cfg(any(target_os = "linux", test))]
fn device_kind(product_type: &str) -> &'static str {
    let lower = product_type.to_ascii_lowercase();
    if lower.starts_with("ipad") {
        "iPad"
    } else if lower.starts_with("ipod") {
        "iPod"
    } else {
        "iPhone"
    }
}

#[cfg(any(target_os = "linux", test))]
fn place_label(kind: &str, name: &str) -> String {
    let name = name.trim();
    if name.is_empty() {
        kind.to_string()
    } else {
        format!("{kind}: {name}")
    }
}

/// `afc:host=00008110-0011223344556677,port=3`
#[cfg(any(target_os = "linux", test))]
fn gvfs_afc_udid(dirname: &str) -> Option<String> {
    let rest = dirname.strip_prefix("afc:host=")?;
    let host = rest.split([',', '/']).next().unwrap_or(rest);
    is_udid(host).then(|| host.to_string())
}

#[cfg(test)]
mod tests {
    use super::{device_kind, gvfs_afc_udid, info_value, is_udid, parse_udids, place_label};

    #[test]
    fn udids_come_from_idevice_id_lines() {
        let text = "\n00008110-0011223344556677\nnot-a-device\n00008110-0011223344556677\n";
        let udids = parse_udids(text);
        assert_eq!(udids, vec!["00008110-0011223344556677".to_string()]);
        assert!(is_udid("0123456789abcdef0123456789abcdef01234567"));
        assert!(!is_udid("../etc"));
        assert!(!is_udid("00008110"));
    }

    #[test]
    fn device_info_lines_and_labels() {
        let text = "DeviceName: firefly\nProductType: iPhone14,6\nProductVersion: 27.2.1\n";
        assert_eq!(info_value(text, "DeviceName"), Some("firefly"));
        assert_eq!(info_value(text, "ProductType"), Some("iPhone14,6"));
        assert_eq!(device_kind("iPhone14,6"), "iPhone");
        assert_eq!(device_kind("iPad13,4"), "iPad");
        assert_eq!(device_kind("iPod9,1"), "iPod");
        assert_eq!(place_label("iPhone", "firefly"), "iPhone: firefly");
        assert_eq!(place_label("iPhone", "  "), "iPhone");
    }

    #[test]
    fn gvfs_directory_names_carry_the_udid() {
        assert_eq!(
            gvfs_afc_udid("afc:host=00008110-0011223344556677,port=3").as_deref(),
            Some("00008110-0011223344556677")
        );
        assert!(gvfs_afc_udid("smb-share:server=nas,share=home").is_none());
    }

    // gvfs names the share `afc:host=…`. Windows rejects `:` in a directory.
    #[cfg(unix)]
    #[test]
    fn kio_and_gvfs_folders_are_devices() {
        let root = std::env::temp_dir().join(format!("fileman-ios-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let kio_udid = "00008110-0011223344556677";
        let gvfs_udid = "00008030-00AABBCCDDEEFF01";
        let kio = root
            .join("kio-fuse-test")
            .join("afc")
            .join(kio_udid.to_lowercase());
        std::fs::create_dir_all(kio.join("DCIM")).unwrap();
        let gvfs_name = format!("afc:host={gvfs_udid},port=3");
        std::fs::create_dir_all(root.join("gvfs").join(&gvfs_name)).unwrap();
        // A file with a udid-shaped name is not a device folder.
        std::fs::create_dir_all(root.join("kio-fuse-other").join("afc")).unwrap();
        std::fs::write(
            root.join("kio-fuse-other")
                .join("afc")
                .join("0123456789abcdef0123456789abcdef01234567"),
            b"",
        )
        .unwrap();

        let found = super::desktop_mounts(Some(&root));
        assert_eq!(found.len(), 2);
        assert!(found.iter().any(|mount| {
            super::same_udid(&mount.udid, kio_udid) && mount.path.ends_with(kio_udid.to_lowercase())
        }));
        assert!(
            found
                .iter()
                .any(|mount| super::same_udid(&mount.udid, gvfs_udid))
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn two_phones_with_the_same_name_stay_distinct() {
        let firefly = super::DeviceInfo {
            name: "firefly".to_string(),
            kind: "iPhone".to_string(),
        };
        let places = super::label_places(vec![
            super::FoundDevice {
                udid: "00008110-0011223344556677".to_string(),
                info: firefly,
                mounted_at: None,
            },
            super::FoundDevice {
                udid: "00008110-0011223344559999".to_string(),
                info: super::DeviceInfo {
                    name: "firefly".to_string(),
                    kind: "iPhone".to_string(),
                },
                mounted_at: None,
            },
        ]);
        assert_eq!(places[0].label, "iPhone: firefly (6677)");
        assert_eq!(places[1].label, "iPhone: firefly (9999)");
    }
}
