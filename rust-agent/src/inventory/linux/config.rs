use std::{
    env, io,
    path::{Component, Path, PathBuf},
};

use rusqlite::{Connection, OptionalExtension, types::Type};

use super::HardwareInputs;

/// Immutable boot configuration. Only the live scan list changes between probes.
pub struct HardwareConfig {
    root: PathBuf,
    canonical: String,
    extra_dirs: Vec<String>,
}

impl HardwareConfig {
    /// The caller must trust the root and its usr/bin and sys trees, including
    /// any links. Never search the ambient PATH or take commands from SQLite.
    /// This only constructs paths, even if a command or model directory is absent.
    pub fn from_env(root: &Path) -> io::Result<Self> {
        if !root.is_absolute() || root.components().any(|part| part == Component::ParentDir) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected an absolute Linux root without '..'",
            ));
        }
        let (canonical, extra_dirs) = model_dirs_from_env()?;
        Ok(Self {
            root: root.to_owned(),
            canonical,
            extra_dirs,
        })
    }

    /// v0.9.7 probes before applying the persisted scan override.
    pub fn boot_inputs(&self) -> HardwareInputs {
        self.inputs(self.extra_dirs.clone())
    }

    /// Value for the catalog owner to publish as live:scan_dirs after boot.
    /// Ignore any previous owner's live snapshot. This adapter never writes it.
    pub fn initial_scan_dirs(&self, db: &Connection) -> rusqlite::Result<Vec<String>> {
        Ok(read_dirs(db, "scan_dirs_extra")?.unwrap_or_else(|| self.extra_dirs.clone()))
    }

    /// Read the published snapshot anew, with the source's empty live_get fallback.
    pub fn heartbeat_inputs(&self, db: &Connection) -> rusqlite::Result<HardwareInputs> {
        Ok(self.inputs(read_dirs(db, "live:scan_dirs")?.unwrap_or_default()))
    }

    fn inputs(&self, scan_dirs: Vec<String>) -> HardwareInputs {
        let bin = self.root.join("usr/bin");
        HardwareInputs {
            canonical: Some(self.canonical.clone()),
            scan_dirs,
            df: bin.join("df"),
            nvidia_smi: bin.join("nvidia-smi"),
            rocm_smi: bin.join("rocm-smi"),
            sysfs_root: self.root.join("sys"),
        }
    }
}

/// The canonical model directory and the environment's extra scan dirs, as
/// v0.9.7 `agent.hml` derives them. Shared by hardware probing and the catalog.
pub fn model_dirs_from_env() -> io::Result<(String, Vec<String>)> {
    let canonical = match env_string("WITCHGRID_MODEL_DIR")? {
        path if !path.is_empty() => path,
        _ => {
            // Hemlock's homedir() consults HOME, then passwd, then /home.
            let home = env::home_dir().unwrap_or_else(|| "/home".into());
            default_canonical(&home)?
        }
    };
    let extra_dirs = split_paths(&env_string("WITCHGRID_MODEL_DIRS_EXTRA")?);
    Ok((canonical, extra_dirs))
}

/// v0.9.7 `split_paths`: colon-separated, each part trimmed, empties dropped.
pub fn split_paths(value: &str) -> Vec<String> {
    value
        .split(':')
        .map(|path| path.trim_matches([' ', '\t', '\n', '\r']))
        .filter(|path| !path.is_empty())
        .map(str::to_owned)
        .collect()
}

fn env_string(key: &str) -> io::Result<String> {
    env::var_os(key)
        .unwrap_or_default()
        .into_string()
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, format!("non-UTF-8 {key}")))
}

fn default_canonical(home: &Path) -> io::Result<String> {
    match home.to_str() {
        Some("") => Ok("/var/lib/witchgrid/models".into()),
        Some(home) => Ok(format!("{home}/.witchgrid/models")),
        None => Err(io::Error::new(io::ErrorKind::InvalidData, "non-UTF-8 home")),
    }
}

fn read_dirs(db: &Connection, key: &str) -> rusqlite::Result<Option<Vec<String>>> {
    let raw: Option<String> = db
        .query_row(
            "select value from agent_settings where key = ?",
            [key],
            |row| row.get(0),
        )
        .optional()?;
    // Missing, empty and unparseable settings use the phase-specific fallback.
    // A valid JSON value of the wrong shape is not a list of path strings.
    let Some(value) = raw.and_then(|s| serde_json::from_str(&s).ok()) else {
        return Ok(None);
    };
    serde_json::from_value(value)
        .map(Some)
        .map_err(|err| rusqlite::Error::FromSqlConversionFailure(0, Type::Text, Box::new(err)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::inventory::linux::{SysinfoSample, sample_hardware_with};
    use serde_json::{Value, json};
    use std::{
        fs,
        os::unix::fs::{DirBuilderExt, PermissionsExt},
    };

    fn settings() -> Connection {
        let db = Connection::open_in_memory().unwrap();
        db.execute(
            "create table agent_settings (key text primary key, value text not null)",
            [],
        )
        .unwrap();
        db
    }

    fn put(db: &Connection, key: &str, raw: &str) {
        db.execute(
            "insert or replace into agent_settings (key, value) values (?, ?)",
            [key, raw],
        )
        .unwrap();
    }

    fn check_paths(inputs: &HardwareInputs, root: &Path) {
        assert_eq!(inputs.df, root.join("usr/bin/df"));
        assert_eq!(inputs.nvidia_smi, root.join("usr/bin/nvidia-smi"));
        assert_eq!(inputs.rocm_smi, root.join("usr/bin/rocm-smi"));
        assert_eq!(inputs.sysfs_root, root.join("sys"));
    }

    #[test]
    fn rejects_unrooted_commands_and_preserves_home_spelling() {
        for root in ["", "relative", "/fixture/../other"] {
            assert!(HardwareConfig::from_env(Path::new(root)).is_err());
        }
        assert_eq!(
            default_canonical(Path::new("")).unwrap(),
            "/var/lib/witchgrid/models"
        );
        assert_eq!(
            default_canonical(Path::new("/home/test/")).unwrap(),
            "/home/test//.witchgrid/models"
        );
    }

    #[test]
    fn settings_read_errors_are_not_missing_settings() {
        let db = Connection::open_in_memory().unwrap();
        assert!(read_dirs(&db, "live:scan_dirs").is_err());
        let db = settings();
        put(&db, "live:scan_dirs", r#"["first", 42]"#);
        assert!(matches!(
            read_dirs(&db, "live:scan_dirs"),
            Err(rusqlite::Error::FromSqlConversionFailure(..))
        ));
    }

    struct Fixture(PathBuf);

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn successful_samples_follow_live_edits() {
        let root = env::temp_dir().join(format!("witchgrid-inputs-{}", std::process::id()));
        fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
        let _fixture = Fixture(root.clone());
        let bin = root.join("usr/bin");
        fs::create_dir_all(&bin).unwrap();
        let sensor = root.join("sys/class/hwmon/hwmon0");
        fs::create_dir_all(&sensor).unwrap();
        fs::write(sensor.join("name"), "coretemp").unwrap();
        fs::write(sensor.join("temp1_input"), "51000").unwrap();
        for (name, body) in [
            ("df", "echo '/dev/fake 4194304 0 2097152 50% /'"),
            ("nvidia-smi", "exit 0"),
            ("rocm-smi", "echo '{}'"),
        ] {
            let file = bin.join(name);
            fs::write(&file, format!("#!/bin/sh\n{body}\n")).unwrap();
            fs::set_permissions(file, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let config = HardwareConfig {
            root: root.clone(),
            canonical: root.to_str().unwrap().into(),
            extra_dirs: vec![],
        };
        let db = settings();
        for scans in [vec![&bin], vec![&sensor, &bin, &sensor], vec![]] {
            put(&db, "live:scan_dirs", &json!(scans).to_string());
            let inputs = config.heartbeat_inputs(&db).unwrap();
            check_paths(&inputs, &root);
            let sample = sample_hardware_with(
                inputs,
                || 2,
                || {
                    Ok(SysinfoSample {
                        totalram: 4096,
                        freeram: 1024,
                        bufferram: 0,
                        mem_unit: 1024,
                    })
                },
            )
            .await
            .unwrap();
            let disks = sample.hardware()["disks"].as_array().unwrap();
            assert_eq!(disks.len(), 1 + scans.len());
            assert_eq!(disks[0]["path"], json!(root));
            assert_eq!(disks[0]["role"], "canonical");
            for (disk, path) in disks[1..].iter().zip(scans) {
                assert_eq!(disk["path"], json!(path));
                assert_eq!(disk["role"], "scan");
            }
            assert_eq!(sample.hardware()["cpu_temp_c"], 51);
        }
    }

    #[test]
    #[ignore = "run_inventory_source.py --inputs-only supplies private pinned settings sequences"]
    fn inputs_match_pinned_source() {
        let expected: Vec<Value> = serde_json::from_reader(io::stdin().lock()).unwrap();
        let root = env::current_dir().unwrap().join("linux");
        let config = HardwareConfig::from_env(&root).unwrap();
        let db = settings();
        put(&db, "live:scan_dirs", r#"["stale"]"#);
        if let Ok(saved) = env::var("ORACLE_SAVED") {
            put(&db, "scan_dirs_extra", &saved);
        }
        let check = |inputs: HardwareInputs, index: usize| {
            check_paths(&inputs, &root);
            assert_eq!(
                json!({"canonical": inputs.canonical, "scan_dirs": inputs.scan_dirs}),
                expected[index]
            );
        };
        let updates: Vec<Option<String>> =
            serde_json::from_str(&env::var("ORACLE_UPDATES").unwrap()).unwrap();
        assert_eq!(expected.len(), 2 + updates.len());
        let changes = db.total_changes();
        check(config.boot_inputs(), 0);
        let initial = config.initial_scan_dirs(&db).unwrap();
        assert_eq!(db.total_changes(), changes);
        put(&db, "live:scan_dirs", &json!(initial).to_string());
        check(config.heartbeat_inputs(&db).unwrap(), 1);
        for (i, raw) in updates.iter().enumerate() {
            if let Some(raw) = raw {
                put(&db, "live:scan_dirs", raw);
            } else {
                db.execute(
                    "delete from agent_settings where key = 'live:scan_dirs'",
                    [],
                )
                .unwrap();
            }
            check(config.heartbeat_inputs(&db).unwrap(), i + 2);
        }
        assert!(!root.exists());
    }
}
