use std::{
    fmt::Write,
    fs::{self, File},
    io::Read,
    os::unix::fs::OpenOptionsExt,
    path::Path,
};

use super::parse_cpu_temp;

const MAX_ENTRIES: usize = 1024;
const MAX_ATTRIBUTE_BYTES: u64 = 256;

/// Read a trusted, static synthetic sysfs tree at an absolute path above `class/`.
/// Skip links, nonregular files and attributes over 256 bytes. Return no sample
/// if the scan exceeds 1,024 directory entries, including unrelated entries.
pub fn read_cpu_temp(sysfs_root: &Path) -> Option<i32> {
    let class = sysfs_root.join("class");
    if !sysfs_root.is_absolute() || !is_dir(sysfs_root) || !is_dir(&class) {
        return None;
    }

    let mut remaining = MAX_ENTRIES;
    let mut output = String::new();
    for device in entries(&class.join("hwmon"), &mut remaining)? {
        let path = device.path();
        if !device.file_name().as_encoded_bytes().starts_with(b"hwmon") || !is_dir(&path) {
            continue;
        }
        let Some(name) = attribute(&path.join("name")) else {
            continue;
        };
        for input in entries(&path, &mut remaining)? {
            let file = input.file_name();
            let bytes = file.as_encoded_bytes();
            if bytes.starts_with(b"temp")
                && bytes.ends_with(b"_input")
                && let Some(value) = attribute(&input.path())
            {
                writeln!(output, "{name} {value}").unwrap();
            }
        }
    }
    for zone in entries(&class.join("thermal"), &mut remaining)? {
        let path = zone.path();
        let file = zone.file_name();
        if file.as_encoded_bytes().starts_with(b"thermal_zone")
            && is_dir(&path)
            && let Some(name) = attribute(&path.join("type"))
            && let Some(value) = attribute(&path.join("temp"))
        {
            writeln!(output, "{name} {value}").unwrap();
        }
    }
    parse_cpu_temp(&output)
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
