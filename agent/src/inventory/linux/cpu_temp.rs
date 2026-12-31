use std::{
    fmt::Write,
    fs::{self, File},
    io::Read,
    os::unix::fs::OpenOptionsExt,
    path::{Component, Path, PathBuf},
};

use super::parse_cpu_temp;

const MAX_ENTRIES: usize = 1024;
const MAX_ATTRIBUTE_BYTES: u64 = 256;
const MAX_LINK_BYTES: u64 = 1024;

/// Read a trusted, private, static synthetic sysfs tree at an absolute path above `class/`.
/// Only `hwmon*` and `thermal_zone*` entries may link, once, to `../../devices/...` (up to
/// 1,024 target bytes). All other directories must be real. Skip invalid entries and
/// nonregular, non-UTF-8 or over-256-byte attributes. Return no sample above 1,024
/// directory entries, counting unrelated entries and repeated scans of linked devices.
pub fn read_cpu_temp(sysfs_root: &Path) -> Option<i32> {
    let class = sysfs_root.join("class");
    if !sysfs_root.is_absolute() || !is_dir(sysfs_root) || !is_dir(&class) {
        return None;
    }

    let mut remaining = MAX_ENTRIES;
    let mut output = String::new();
    for device in entries(&class.join("hwmon"), &mut remaining)? {
        let Some(path) = sensor_dir(sysfs_root, &device, b"hwmon") else {
            continue;
        };
        let Some(name) = attribute(&path.join("name")) else {
            continue;
        };
        let mut tdie = Vec::new();
        let mut all = Vec::new();
        for input in entries(&path, &mut remaining)? {
            let file = input.file_name();
            let bytes = file.as_encoded_bytes();
            if bytes.starts_with(b"temp")
                && bytes.ends_with(b"_input")
                && let Some(value) = attribute(&input.path())
            {
                // AMD k10temp/zenpower exposes a +10/+20/+27°C fan-curve offset
                // on Tctl (and un-offset/raw Tccd on Zen+) alongside the true
                // die temp on Tdie. Prefer Tdie per device when present.
                let prefix = &bytes[..bytes.len() - b"_input".len()];
                let is_tdie = std::str::from_utf8(prefix)
                    .ok()
                    .and_then(|stem| attribute(&path.join(format!("{stem}_label"))))
                    .is_some_and(|label| label.trim() == "Tdie");
                if is_tdie
                    && value
                        .trim()
                        .parse::<i32>()
                        .ok()
                        .is_some_and(|raw| (20..=120).contains(&(raw / 1000)))
                {
                    tdie.push(value);
                } else {
                    all.push(value);
                }
            }
        }
        for value in if tdie.is_empty() { all } else { tdie } {
            writeln!(output, "{name} {value}").unwrap();
        }
    }
    for zone in entries(&class.join("thermal"), &mut remaining)? {
        if let Some(path) = sensor_dir(sysfs_root, &zone, b"thermal_zone")
            && let Some(name) = attribute(&path.join("type"))
            && let Some(value) = attribute(&path.join("temp"))
        {
            writeln!(output, "{name} {value}").unwrap();
        }
    }
    parse_cpu_temp(&output)
}

fn sensor_dir(root: &Path, entry: &fs::DirEntry, prefix: &[u8]) -> Option<PathBuf> {
    if !entry.file_name().as_encoded_bytes().starts_with(prefix) {
        return None;
    }
    let path = entry.path();
    let metadata = fs::symlink_metadata(&path).ok()?;
    if metadata.is_dir() {
        return Some(path);
    }
    // Ordinary fixture links report their byte length before read_link; live
    // sysfs links report zero. Either way the target itself is bounded.
    if !metadata.is_symlink() || metadata.len() > MAX_LINK_BYTES {
        return None;
    }
    let target = fs::read_link(path).ok()?;
    if !(1..=MAX_LINK_BYTES).contains(&(target.as_os_str().len() as u64)) {
        return None;
    }
    let relative = target.strip_prefix("../../devices").ok()?;
    let mut dir = root.join("devices");
    if relative.as_os_str().is_empty() || !is_dir(&dir) {
        return None;
    }
    // Rebuild from the trusted root. Never follow the link or look up a child
    // through an unchecked parent, even if a later ".." would come back inside.
    for component in relative.components() {
        let Component::Normal(name) = component else {
            return None;
        };
        dir.push(name);
        if !is_dir(&dir) {
            return None;
        }
    }
    Some(dir)
}

fn is_dir(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_dir())
}

fn entries(dir: &Path, remaining: &mut usize) -> Option<Vec<fs::DirEntry>> {
    let mut entries = Vec::new();
    if is_dir(dir)
        && let Ok(children) = fs::read_dir(dir)
    {
        for child in children {
            *remaining = remaining.checked_sub(1)?;
            if let Ok(child) = child {
                entries.push(child);
            }
        }
    }
    Some(entries)
}

fn attribute(path: &Path) -> Option<String> {
    if !fs::symlink_metadata(path).ok()?.is_file() {
        return None;
    }
    let file = File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    let mut text = String::new();
    let bytes = file
        .take(MAX_ATTRIBUTE_BYTES + 1)
        .read_to_string(&mut text)
        .ok()?;
    // Shell command substitution removes all trailing newlines.
    text.truncate(text.trim_end_matches('\n').len());
    (bytes <= MAX_ATTRIBUTE_BYTES as usize).then_some(text)
}
