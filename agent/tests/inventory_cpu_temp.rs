#![cfg(target_os = "linux")]

use std::{
    collections::BTreeMap,
    env, fs, io,
    os::unix::fs::{DirBuilderExt, symlink},
    path::{Path, PathBuf},
};

use serde::Deserialize;
use witchgrid_agent::inventory::linux::read_cpu_temp;

#[derive(Deserialize)]
struct Case {
    name: String,
    files: BTreeMap<String, String>,
    #[serde(default)]
    devices: BTreeMap<String, String>,
    #[serde(default)]
    links: BTreeMap<String, String>,
    source: Option<i32>,
}

fn cases() -> Vec<Case> {
    serde_json::from_str(include_str!("fixtures/inventory_cpu_temp_cases.json")).unwrap()
}

struct Fixture(PathBuf);

impl Fixture {
    fn new(name: &str) -> Self {
        let root = env::temp_dir().join(format!("witchgrid sysfs {} {name}", std::process::id()));
        fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
        Self(root)
    }

    fn write(&self, file: &str, contents: &str) {
        self.write_under("class", file, contents);
    }

    fn write_under(&self, base: &str, file: &str, contents: &str) {
        let path = self.0.join(base).join(file);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
    }

    fn class_link(&self, entry: &str, target: impl AsRef<Path>) {
        let path = self.0.join("class").join(entry);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        symlink(target, path).unwrap();
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn cpu_temp_samples_match_shared_fixtures() {
    for case in cases() {
        let tree = Fixture::new(&case.name);
        for (path, contents) in case.files {
            tree.write(&path, &contents);
        }
        for (path, contents) in case.devices {
            tree.write_under("devices", &path, &contents);
        }
        for (entry, target) in case.links {
            tree.class_link(&entry, target);
        }
        assert_eq!(read_cpu_temp(&tree.0), case.source, "{}", case.name);
    }
}

#[test]
#[ignore = "run_inventory_source.py supplies synthetic trees and pinned observations on stdin"]
fn cpu_temp_samples_match_pinned_source() {
    let observed: BTreeMap<String, Option<i32>> =
        serde_json::from_reader(io::stdin().lock()).unwrap();
    let scratch = env::current_dir().unwrap();
    let cases = cases();
    assert_eq!(observed.len(), cases.len());
    for case in cases {
        let name = case.name;
        let actual = observed[&name];
        assert_eq!(actual, case.source, "pinned source case {name}");
        assert_eq!(read_cpu_temp(&scratch.join(&name)), actual, "{name}");
    }
}

#[test]
fn reads_fresh_bounded_attributes_and_ignores_outside_links() {
    let tree = Fixture::new("attributes");
    let other = Fixture::new("outside");
    other.write("hwmon/hwmon0/name", "coretemp");
    other.write("hwmon/hwmon0/temp1_input", "92000");
    tree.write("hwmon/hwmon1/name", "coretemp");
    let hwmon = tree.0.join("class/hwmon");
    let outside = other.0.join("class/hwmon/hwmon0");
    symlink(&outside, hwmon.join("hwmon0")).unwrap();
    symlink(
        outside.join("temp1_input"),
        hwmon.join("hwmon1/temp2_input"),
    )
    .unwrap();
    assert_eq!(read_cpu_temp(Path::new("")), None);
    assert_eq!(read_cpu_temp(&tree.0), None);
    let input = "hwmon/hwmon1/temp1_input";
    tree.write(input, &format!("{:256}", "53000"));
    assert_eq!(read_cpu_temp(&tree.0), Some(53));
    tree.write(input, &format!("{:257}", "53000"));
    assert_eq!(read_cpu_temp(&tree.0), None);
    tree.write(input, "64500\n");
    assert_eq!(read_cpu_temp(&tree.0), Some(64));
}

#[test]
fn skips_escapes_loops_and_missing_targets_before_falling_back() {
    let tree = Fixture::new("links");
    let other = Fixture::new("sibling");
    other.write("hwmon/hwmon0/name", "coretemp");
    other.write("hwmon/hwmon0/temp1_input", "99000");
    let sibling = Path::new(other.0.file_name().unwrap()).join("class/hwmon/hwmon0");
    tree.class_link("hwmon/hwmon0", Path::new("../../..").join(&sibling));
    tree.class_link(
        "hwmon/hwmon1",
        Path::new("../../devices/../..").join(&sibling),
    );

    let devices = tree.0.join("devices");
    fs::create_dir(&devices).unwrap();
    symlink(other.0.join("class/hwmon"), devices.join("redirect")).unwrap();
    tree.class_link("hwmon/hwmon2", "../../devices/redirect/hwmon0");
    symlink("loop", devices.join("loop")).unwrap();
    tree.class_link("hwmon/hwmon3", "../../devices/loop");
    tree.class_link("thermal/thermal_zone0", "thermal_zone1");
    tree.class_link("thermal/thermal_zone1", "thermal_zone0");
    tree.class_link("thermal/thermal_zone2", "../../devices/missing");
    tree.write_under("devices", "pkg/type", "x86_pkg_temp");
    symlink(
        other.0.join("class/hwmon/hwmon0/temp1_input"),
        devices.join("pkg/temp"),
    )
    .unwrap();
    tree.class_link("thermal/thermal_zone3", "../../devices/pkg");
    assert_eq!(read_cpu_temp(&tree.0), None);

    tree.write_under("devices", "zone/type", "acpitz");
    tree.write_under("devices", "zone/temp", "43900");
    tree.class_link("thermal/thermal_zone4", "../../devices/zone");
    assert_eq!(read_cpu_temp(&tree.0), Some(43));
}

#[test]
fn accepts_only_a_single_bounded_relative_class_link() {
    let tree = Fixture::new("link bounds");
    tree.write_under("devices", "cpu/name", "coretemp");
    tree.write_under("devices", "cpu/temp1_input", "59000");
    let devices = tree.0.join("devices");
    symlink("cpu", devices.join("alias")).unwrap();
    tree.class_link("hwmon/hwmon0", devices.join("cpu"));
    tree.class_link("hwmon/hwmon1", "../../devices/alias");
    // Extra separators change the byte count without changing the target.
    let padding = "/".repeat(1024 - "../../devices/cpu".len());
    let target = format!("../../devices/{padding}cpu");
    tree.class_link("hwmon/hwmon2", format!("{target}/"));
    assert_eq!(read_cpu_temp(&tree.0), None);
    tree.class_link("hwmon/hwmon3", target);
    assert_eq!(read_cpu_temp(&tree.0), Some(59));
}

#[test]
fn repeated_linked_device_scans_share_the_entry_limit() {
    let tree = Fixture::new("aliases");
    tree.write_under("devices", "cpu/name", "k10temp");
    tree.write_under("devices", "cpu/temp1_input", "55000");
    // Each alias costs one class entry and two device entries.
    for index in 0..341 {
        tree.class_link(&format!("hwmon/hwmon{index}"), "../../devices/cpu");
    }
    tree.write("thermal/other", "");
    assert_eq!(read_cpu_temp(&tree.0), Some(55));
    tree.write("thermal/extra", "");
    assert_eq!(read_cpu_temp(&tree.0), None);
}

#[test]
fn counts_unrelated_entries_across_both_classes_and_rejects_partial_scans() {
    let tree = Fixture::new("entries");
    tree.write("hwmon/hwmon0/name", "coretemp");
    tree.write("hwmon/hwmon0/temp1_input", "51000");
    tree.write("thermal/thermal_zone0/type", "acpitz");
    tree.write("thermal/thermal_zone0/temp", "77000");
    // One device, its two attributes, one zone and 1020 unrelated entries.
    for index in 0..1020 {
        tree.write(&format!("hwmon/hwmon0/fan{index}"), "");
    }
    assert_eq!(read_cpu_temp(&tree.0), Some(51));
    tree.write("thermal/other", "");
    assert_eq!(read_cpu_temp(&tree.0), None);
}

#[test]
fn prefers_tdie_over_tctl_and_tccd_per_hwmon_device() {
    // Threadripper 2950X k10temp shape: Tctl has +27C offset, Tccd1 can also read
    // high; Tdie is the true die temperature.
    let tree = Fixture::new("tdie");
    tree.write("hwmon/hwmon1/name", "k10temp\n");
    tree.write("hwmon/hwmon1/temp1_label", "Tctl\n");
    tree.write("hwmon/hwmon1/temp1_input", "82875\n");
    tree.write("hwmon/hwmon1/temp2_label", "Tdie\n");
    tree.write("hwmon/hwmon1/temp2_input", "55875\n");
    tree.write("hwmon/hwmon1/temp3_label", "Tccd1\n");
    tree.write("hwmon/hwmon1/temp3_input", "83500\n");
    tree.write("hwmon/hwmon2/name", "k10temp\n");
    tree.write("hwmon/hwmon2/temp1_label", "Tctl\n");
    tree.write("hwmon/hwmon2/temp1_input", "71250\n");
    tree.write("hwmon/hwmon2/temp2_label", "Tdie\n");
    tree.write("hwmon/hwmon2/temp2_input", "44250\n");
    assert_eq!(read_cpu_temp(&tree.0), Some(55));

    // Without Tdie (e.g. modern Zen 4/5 k10temp), Tctl / Tccd still work as before.
    let no_tdie = Fixture::new("no-tdie");
    no_tdie.write("hwmon/hwmon6/name", "k10temp\n");
    no_tdie.write("hwmon/hwmon6/temp1_label", "Tctl\n");
    no_tdie.write("hwmon/hwmon6/temp1_input", "66000\n");
    no_tdie.write("hwmon/hwmon6/temp3_label", "Tccd1\n");
    no_tdie.write("hwmon/hwmon6/temp3_input", "58375\n");
    assert_eq!(read_cpu_temp(&no_tdie.0), Some(66));

    // If Tdie is unreadable/out-of-range, fall back to the device's other channels.
    let bad_tdie = Fixture::new("bad-tdie");
    bad_tdie.write("hwmon/hwmon1/name", "k10temp\n");
    bad_tdie.write("hwmon/hwmon1/temp1_label", "Tctl\n");
    bad_tdie.write("hwmon/hwmon1/temp1_input", "64000\n");
    bad_tdie.write("hwmon/hwmon1/temp2_label", "Tdie\n");
    bad_tdie.write("hwmon/hwmon1/temp2_input", "bad\n");
    assert_eq!(read_cpu_temp(&bad_tdie.0), Some(64));
}
