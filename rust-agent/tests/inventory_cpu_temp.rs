#![cfg(target_os = "linux")]

use std::{
    collections::BTreeMap,
    env, fs, io,
    os::unix::fs::{DirBuilderExt, symlink},
    path::{Path, PathBuf},
};

use serde::Deserialize;
use witchgrid_rust_agent::inventory::linux::read_cpu_temp;

#[derive(Deserialize)]
struct Case {
    name: String,
    files: BTreeMap<String, String>,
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
        let path = self.0.join("class").join(file);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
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
fn reads_fresh_bounded_attributes_and_ignores_links() {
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
