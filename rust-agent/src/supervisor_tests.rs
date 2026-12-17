use super::*;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::atomic::{AtomicU32, Ordering};

static NEXT: AtomicU32 = AtomicU32::new(0);
const PORT: u16 = 49171;
const OTHER: u16 = 49172;
const LEGACY_OPERATIONAL_PROFILES: [(&str, &str); 2] = [
    (
        r#"{"binary":"local","binary":"unsupported-fixture","local_service":"fake"}"#,
        r#"{"binary":"local","binary":"unsupported-fixture","local_service":"fake"}"#,
    ),
    (
        r#"{"binary":"local","local_service\u0000tail":"fake","local_service":"undeclared"}"#,
        r#"{"binary":"local","local_service":"fake","local_service":"undeclared"}"#,
    ),
];
const WORKER: &str = r#"
import json, os, signal, sys, time
from pathlib import Path
mode = os.environ["MODE"]
if mode == "crash":
    sys.exit(17)
if mode == "ignore":
    signal.signal(signal.SIGTERM, signal.SIG_IGN)
    child = 0
else:
    def drain(*_):
        time.sleep(0.12)
        Path("drained").write_text("done")
        sys.exit(0)
    child = os.fork()
    if child == 0:
        signal.signal(signal.SIGTERM, drain)
    else:
        signal.signal(signal.SIGTERM, lambda *_: None)
        signal.alarm(20)
        os.waitpid(child, 0)
        sys.exit(0)
signal.alarm(20)
data = {"pid": os.getpid(), "pgid": os.getpgrp(), "cwd": os.getcwd(), "argv": sys.argv[1:],
        "port": os.environ["PORT"], "cuda": os.environ["CUDA_VISIBLE_DEVICES"],
        "home": os.environ["HOME"], "device": os.environ["DEVICE"]}
Path("ready-tmp").write_text(json.dumps(data))
Path("ready-tmp").rename("ready")
while True:
    signal.pause()
"#;

struct Lab {
    root: PathBuf,
    agent: Option<Supervisor>,
}

impl Lab {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!(
            "witchgrid-rust-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&root).expect("fresh private fixture");
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
        for sub in ["data", "declarations", "home", "service", "sentinel"] {
            let path = root.join(sub);
            fs::create_dir(&path).unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let mut lab = Self { root, agent: None };
        lab.open();
        lab
    }

    fn open(&mut self) {
        assert!(self.agent.is_none());
        self.agent = Some(
            Supervisor::open(
                ProcessCapabilities::preflight().unwrap(),
                self.root.join("data"),
                self.root.join("declarations"),
                self.root.join("home"),
                "offline-fixture".into(),
                49001,
            )
            .unwrap(),
        );
    }

    fn agent(&mut self) -> &mut Supervisor {
        self.agent.as_mut().unwrap()
    }

    fn declare(&self, name: &str, port: u16, mode: &str, device: &str) {
        let root = &self.root;
        let work = root.join(name);
        // Declarations reject CR/LF in argv. Use a temporary Python fixture file.
        let script = root.join("worker.py");
        fs::write(&script, format!("#!/usr/bin/python3 -I\n{WORKER}")).unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).unwrap();
        let decl = json!({
            "name": name, "argv": [script, "port={port}", "x ; $(touch shell-used) *"],
            "cwd": work, "port": port,
            "env": {"HOME": root.join("home"), "MODE": mode, "DEVICE": device}, "health_path": "/fixture",
        });
        let path = root.join("declarations").join(format!("{name}.json"));
        fs::write(&path, decl.to_string()).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
    }

    fn service(&mut self, service: &str, port: u16, gpus: &[u32]) -> Value {
        self.agent().start(start(service, port, gpus)).unwrap()
    }

    fn read_ready(&self, service: &str) -> Value {
        let data = wait_file(&self.root.join(service).join("ready"));
        serde_json::from_slice(&data).unwrap()
    }

    fn hard_stop(&mut self, row: &Value) {
        let id = id(row);
        // Tests call this on the fixture whose leader has no descendants.
        assert!(force_gone(self.agent().managed.get_mut(id).unwrap()).unwrap());
    }
}

impl Drop for Lab {
    fn drop(&mut self) {
        if let Some(agent) = self.agent.as_mut() {
            for managed in agent.managed.values_mut() {
                // Give fixture wrappers a chance to reap their descendants.
                let _ = managed.group.signal(libc::SIGTERM);
                if !process::wait_gone(
                    &managed.group,
                    &mut managed.child,
                    Duration::from_millis(350),
                )
                .unwrap_or(false)
                {
                    let _ = force_gone(managed);
                }
            }
        }
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn wait_file(path: &Path) -> Vec<u8> {
    let until = Instant::now() + Duration::from_secs(3);
    loop {
        if let Ok(bytes) = fs::read(path) {
            return bytes;
        }
        assert!(Instant::now() < until, "fixture did not write {path:?}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn start_payload(name: &str, port: u16, gpus: &[u32]) -> Value {
    json!({
        "profile_name": name,
        "profile": {"binary": "local", "local_service": name, "__version": 3,
            "argv": ["/bin/false"], "pin": {"node_id": "offline-fixture", "port": port, "gpus": gpus}},
    })
}

fn decode_start(payload: &Value) -> Start {
    serde_json::from_str(&payload.to_string()).unwrap()
}

fn start(name: &str, port: u16, gpus: &[u32]) -> Start {
    decode_start(&start_payload(name, port, gpus))
}

#[test]
fn service_log_reads_the_stored_tail_for_a_dead_row() {
    let mut lab = Lab::new();
    let path = lab.root.join("service/worker output");
    let agent = lab.agent();
    agent.db.0.execute(
        "insert into services (id, profile, model_path, pid, port, log_path, args_json, started_at, state)
         values ('fixture/id', 'fixture', '', 0, 0, ?, '[]', datetime('now'), 'dead')",
        [path.to_str().unwrap()],
    ).unwrap();

    let error = agent.service_log("").unwrap_err();
    assert_eq!(
        (error.status, error.message.as_str()),
        (StatusCode::BAD_REQUEST, "id required")
    );
    let error = agent.service_log("fixture%2Fid").unwrap_err();
    assert_eq!(
        (error.status, error.message.as_str()),
        (StatusCode::NOT_FOUND, "no such service")
    );
    assert!(agent.service_log("fixture/id").unwrap().is_empty());

    let mut content = b"\xc3\xa9".to_vec();
    content.extend_from_slice(&[b'x'; 32_767]);
    fs::write(&path, &content).unwrap();
    assert_eq!(agent.service_log("fixture/id").unwrap(), content[1..]);

    fs::write(&path, b"text\xff\0hidden").unwrap();
    assert_eq!(agent.service_log("fixture/id").unwrap(), b"text\xff");
    fs::remove_file(&path).unwrap();
    fs::create_dir(&path).unwrap();
    assert!(agent.service_log("fixture/id").unwrap().is_empty());
}

fn id(row: &Value) -> &str {
    row["id"].as_str().unwrap()
}

fn stop(row: &Value, grace_s: f64) -> Stop {
    Stop {
        id: id(row).to_owned(),
        grace_s: Some(grace_s),
        report: true,
    }
}

#[test]
fn declaration_validation_and_unsupported_engine() {
    let mut lab = Lab::new();
    lab.declare("service", PORT, "drain", "first");
    let public = lab.agent().declarations();
    assert_eq!(public["services"][0]["health_path"], "/fixture");
    assert!(!public.to_string().contains("first"));
    let path = lab.root.join("declarations/service.json");
    let original = fs::read_to_string(&path).unwrap();
    let mut unicode: Value = serde_json::from_str(&original).unwrap();
    let description = "é".repeat(512);
    unicode["description"] = json!(description);
    unicode["argv"][1] = json!("é".repeat(4096));
    unicode["env"]["LABEL"] = json!("é".repeat(4096));
    unicode["health_path"] = json!(format!("/{}", "é".repeat(255)));
    fs::write(&path, unicode.to_string()).unwrap();
    assert_eq!(
        lab.agent().declarations()["services"][0]["description"],
        description
    );
    for (key, value) in [
        ("env", json!({"PORT": "1"})),
        ("inherit_env", json!(["CUDA_VISIBLE_DEVICES"])),
        ("inherit_env", json!(["WITCHGRID_SHARED_SECRET"])),
        ("argv", json!(["python3"])),
        ("argv", json!(["/usr/bin/python3", "a\nb"])),
        ("port", json!(1)),
        ("health_path", json!("not/a/path")),
        ("description", json!("é".repeat(513))),
        ("arbitrary", json!(true)),
    ] {
        let mut invalid: Value = serde_json::from_str(&original).unwrap();
        invalid[key] = value;
        fs::write(&path, invalid.to_string()).unwrap();
        assert_eq!(
            lab.agent()
                .start(start("service", PORT, &[]))
                .unwrap_err()
                .status,
            StatusCode::FORBIDDEN,
            "{key}"
        );
    }
    fs::write(&path, original).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o666)).unwrap();
    let listing = lab.agent().declarations();
    assert_eq!(listing["services"], json!([]));
    assert_eq!(listing["errors"][0]["file"], "service.json");
    let mut payload = start_payload("service", PORT, &[]);
    payload["profile"]["binary"] = json!("llama-server");
    assert_eq!(
        lab.agent()
            .start(decode_start(&payload))
            .unwrap_err()
            .status,
        StatusCode::BAD_REQUEST
    );
}

#[test]
fn decimal_zero_gpu_layers_hides_unpinned_gpus() {
    let mut lab = Lab::new();
    lab.declare("service", PORT, "ignore", "cpu");
    let path = lab.root.join("declarations/service.json");
    let mut decl: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    decl["vram_mb"] = json!(1024);
    fs::write(&path, decl.to_string()).unwrap();
    let mut request = start_payload("service", PORT, &[]);
    request["profile"]["intent"]["gpu_layers"] = json!(0.0);
    let service = lab.agent().start(decode_start(&request)).unwrap();
    assert_eq!(lab.read_ready("service")["cuda"], "");
    assert!(lab.agent().stop(stop(&service, 0.0)).unwrap().gone);
}

#[test]
fn graceful_stop_drains_the_descendant_and_leaves_the_other_group_alive() {
    let mut lab = Lab::new();
    lab.declare("service", PORT, "drain", "old");
    lab.declare("service", PORT, "drain", "reloaded");
    lab.declare("sentinel", OTHER, "ignore", "sentinel");
    let service = lab.service("service", PORT, &[2, 4]);
    let sentinel = lab.service("sentinel", OTHER, &[]);
    let child = lab.read_ready("service");
    assert_eq!(child["pgid"], service["pid"]);
    assert_ne!(child["pid"], service["pid"]);
    assert_eq!(
        child["argv"],
        json!(["port=49171", "x ; $(touch shell-used) *"])
    );
    assert_eq!(child["port"], "49171");
    assert_eq!(child["device"], "reloaded");
    assert_eq!(child["cuda"], "2,4");
    assert_eq!(child["home"], json!(lab.root.join("home")));
    assert_eq!(child["cwd"], json!(lab.root.join("service")));
    assert_eq!(lab.read_ready("sentinel")["cuda"], "");
    assert_eq!(lab.agent().list().unwrap().as_array().unwrap().len(), 2);
    assert_eq!(
        lab.agent()
            .start(start("service", PORT, &[2, 4]))
            .unwrap_err()
            .status,
        StatusCode::CONFLICT
    );
    let report = lab.agent().stop(stop(&service, 1.0)).unwrap();
    assert!(report.gone);
    assert!(!report.killed);
    assert_eq!(wait_file(&lab.root.join("service/drained")), b"done");
    assert!(!lab.root.join("service/shell-used").exists());
    assert_eq!(lab.agent().list().unwrap()[0]["id"], sentinel["id"]);
    assert_eq!(lab.agent().list().unwrap()[0]["alive"], true);
    let report = lab.agent().stop(stop(&sentinel, 0.05)).unwrap();
    assert!(report.killed && report.gone);
    assert!(report.sigterm_unreceivable);
    assert_eq!(lab.agent().list().unwrap(), json!([]));
}

#[test]
fn watchdog_and_repeat_leave_the_pending_stop_in_control() {
    let mut lab = Lab::new();
    lab.declare("service", PORT, "drain", "repeat");
    lab.declare("sentinel", PORT, "drain", "same-port");
    let service = lab.service("service", PORT, &[]);
    lab.read_ready("service");
    let agent = lab.agent();
    let id = id(&service);
    let identity = agent.db.identity(id).unwrap().unwrap();
    let mut pending = agent.begin_stop(stop(&service, 120.0)).unwrap();

    // Exercise a real reconcile between intent and completion, independent
    // of the HTTP fixture's heartbeat timer.
    agent.reconcile().unwrap();
    let repeat = agent.stop(stop(&service, 0.0)).err().unwrap();
    assert_eq!(repeat.status, StatusCode::NOT_FOUND);
    // Neither fixture binds a socket. The pending stop itself must reserve
    // the port, even for a different profile and after the group exits.
    let assert_reserved = |agent: &mut Supervisor| {
        let error = agent.start(start("sentinel", PORT, &[])).unwrap_err();
        assert_eq!(error.status, StatusCode::CONFLICT);
        assert_eq!(error.message, "port is still held by a stopping service");
    };
    assert_reserved(agent);
    let rows = agent.list().unwrap();
    assert_eq!(rows[0]["id"], id);
    assert_eq!(rows[0]["state"], "stopping");
    assert!(!agent.managed.contains_key(id));
    assert_eq!(agent.db.identity(id).unwrap(), Some(identity));

    pending.terminate();
    assert_reserved(agent);
    let report = agent.finish_stop(pending).unwrap();
    assert!(report.gone && !report.killed);
    agent.reconcile().unwrap();
    assert!(agent.stopping.is_empty());
    assert!(agent.db.identity(id).unwrap().is_none());
    assert_eq!(agent.list().unwrap(), json!([]));
}

#[test]
fn stop_validates_grace_before_changing_intent_and_handles_large_durations() {
    let mut lab = Lab::new();
    lab.declare("service", PORT, "drain", "long-grace");
    let service = lab.service("service", PORT, &[]);
    lab.read_ready("service");
    for grace in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, f64::MAX] {
        let error = lab.agent().stop(stop(&service, grace)).err().unwrap();
        assert_eq!(error.status, StatusCode::BAD_REQUEST);
        let row = lab.agent().db.rows().unwrap().pop().unwrap();
        assert_eq!(row.state, "running");
        assert!(row.stopped_at.is_none());
    }
    // Fits Duration but would overflow Instant + duration on Linux.
    let report = lab.agent().stop(stop(&service, 1e19)).unwrap();
    assert!(report.gone && !report.killed);
    assert_eq!(wait_file(&lab.root.join("service/drained")), b"done");
}

#[test]
fn stale_identity_refuses_stop_before_changing_intent() {
    let mut lab = Lab::new();
    lab.declare("service", PORT, "ignore", "live");
    let service = lab.service("service", PORT, &[]);
    let agent = lab.agent();
    let real_id = id(&service);
    for fake in ["reused", "legacy-stale"] {
        agent.db.0.execute("insert into services (id, profile, model_path, pid, port, log_path,
            args_json, started_at, profile_json, state)
            select ?, ?, model_path, pid, port, log_path, args_json, '2001-01-01 00:00:00', profile_json,
            'running' from services where id = ?", (fake, fake, real_id)).unwrap();
    }
    agent.db.0.execute("insert into rust_local_identity
        select 'reused', boot_id, pid, start_ticks + 1 from rust_local_identity where service_id = ?",
        [real_id]).unwrap();
    agent
        .db
        .0
        .execute(
            "insert into services (id, profile, model_path, pid, port, log_path,
        args_json, started_at, profile_json, state)
        select 'legacy-no-listener', 'legacy-no-listener', model_path, pid, port, log_path,
        args_json, started_at, profile_json, 'running' from services where id = ?",
            [real_id],
        )
        .unwrap();
    for (fake, stored) in [
        (
            "reused",
            r#"{"binary":"local","local_service":"service","pin":{"node_id":"offline-fixture","port":49172,"gpus":[4,2]},"pin":{"node_id":"other-fixture"}}"#,
        ),
        (
            "legacy-stale",
            r#"{"binary":"local","binary":"unsupported-fixture","local_service":"service"}"#,
        ),
        (
            "legacy-no-listener",
            r#"{"binary":"local","local_service\u0000tail":"service","local_service":"undeclared"}"#,
        ),
    ] {
        agent
            .db
            .0
            .execute(
                "update services set profile_json = ? where id = ?",
                (stored, fake),
            )
            .unwrap();
    }
    for (fake, reason) in [
        ("reused", "start identity"),
        ("legacy-stale", "launch"),
        ("legacy-no-listener", "TCP listener"),
    ] {
        let request = Stop {
            id: fake.to_owned(),
            grace_s: Some(0.0),
            report: true,
        };
        let error = agent.stop(request).err().unwrap();
        assert_eq!(error.status, StatusCode::CONFLICT);
        assert!(error.message.contains(reason), "{error}");
        let list = agent.list().unwrap();
        let stale = list
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["id"] == fake)
            .unwrap();
        assert_eq!(stale["alive"], false);
        assert_eq!(stale["state"], "running");
        if fake != "reused" {
            assert!(agent.db.identity(fake).unwrap().is_none());
        }
    }
    let before = agent.db.rows().unwrap();
    for auto_restart in [true, false] {
        agent.settings(Some(auto_restart)).unwrap();
        agent.reconcile().unwrap();
        let after = agent.db.rows().unwrap();
        assert_eq!(after.len(), before.len());
        for (old, current) in before.iter().zip(after) {
            assert_eq!(current.id, old.id);
            assert_eq!(current.pid, old.pid);
            assert_eq!(current.state, old.state);
            assert_eq!(current.restarts, old.restarts);
            assert_eq!(current.profile, old.profile);
        }
        assert!(agent.managed[real_id].group.leader_live().unwrap());
    }
    assert!(agent.stop(stop(&service, 0.0)).unwrap().gone);
}

#[test]
fn boot_recovers_pin_and_watchdog_parks_repeated_failed_launches() {
    let mut lab = Lab::new();
    lab.declare("service", PORT, "ignore", "before");
    let first = lab.service("service", PORT, &[3]);
    lab.read_ready("service");
    lab.hard_stop(&first);
    lab.agent.take();
    fs::remove_file(lab.root.join("service/ready")).unwrap();
    lab.declare("service", PORT, "ignore", "boot-reload");
    lab.open();
    lab.agent().reconcile().unwrap();
    let new = lab.agent().list().unwrap()[0].clone();
    assert_ne!(new["pid"], first["pid"]);
    assert_ne!(new["id"], first["id"]);
    assert_eq!(new["port"], first["port"]);
    assert_eq!(new["gpus"], json!([3]));
    assert_eq!(lab.read_ready("service")["device"], "boot-reload");
    let previous_state: String = lab
        .agent()
        .db
        .0
        .query_row(
            "select state from services where id = ?",
            [id(&first)],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(previous_state, "dead");
    lab.hard_stop(&new);
    lab.declare("service", PORT, "crash", "crash");
    for _ in 0..6 {
        lab.agent().reconcile().unwrap();
    }
    let list = lab.agent().list().unwrap();
    assert_eq!(list.as_array().unwrap().len(), 1);
    assert_eq!(list[0]["id"], new["id"]);
    assert_eq!(list[0]["state"], "failed");
    assert_eq!(list[0]["alive"], false);
    assert!(lab.agent().managed.is_empty());
    assert!(lab.agent().rollback.is_empty());
}

#[test]
fn boot_recovers_persisted_placement_when_pin_names_another_node() {
    let mut lab = Lab::new();
    lab.declare("service", PORT, "ignore", "before");
    let first = lab.service("service", PORT, &[3]);
    lab.hard_stop(&first);

    let mut request = start_payload("service", OTHER, &[9]);
    request["profile"]["pin"]["node_id"] = json!("other-node");
    let profile_json = request["profile"].to_string();
    assert_eq!(
        lab.agent()
            .start(decode_start(&request))
            .unwrap_err()
            .status,
        StatusCode::CONFLICT
    );
    // Model a v0.9.7 launch with an explicit placement and a foreign pin.
    lab.agent()
        .db
        .0
        .execute(
            "update services set profile_json = ? where id = ?",
            (profile_json, id(&first)),
        )
        .unwrap();
    lab.agent.take();
    lab.open();
    lab.agent().reconcile().unwrap();

    let list = lab.agent().list().unwrap();
    assert_ne!(list[0]["id"], first["id"]);
    assert_eq!(list[0]["port"], PORT);
    assert_eq!(list[0]["gpus"], json!([3]));
}

#[test]
fn immediate_exec_failure_does_not_publish_a_service() {
    let mut lab = Lab::new();
    lab.declare("service", PORT, "crash", "crash");
    let error = lab.agent().start(start("service", PORT, &[])).unwrap_err();
    assert_eq!(error.status, StatusCode::BAD_GATEWAY);
    assert_eq!(lab.agent().list().unwrap(), json!([]));
    assert!(lab.agent().rollback.is_empty());
    assert!(lab.agent().managed.is_empty());
}

#[test]
fn rust_reopens_active_service_with_the_same_persisted_identity() {
    let mut lab = Lab::new();
    lab.declare("service", PORT, "ignore", "before");
    let created = lab.service("service", PORT, &[]);
    let endpoint_before = lab.read_ready("service");
    lab.declare("service", PORT, "crash", "after");
    let list = reopen_and_list(&mut lab, &created);
    assert_eq!(list[0]["id"], created["id"]);
    assert_eq!(list[0]["pid"], created["pid"]);
    assert!(list[0]["alive"].as_bool().unwrap());
    assert_eq!(lab.read_ready("service"), endpoint_before);
    assert!(lab.agent().stop(stop(&created, 0.0)).unwrap().gone);
}

#[test]
fn legacy_operational_profiles_list_and_stop_with_recorded_identity() {
    for (stored, _) in LEGACY_OPERATIONAL_PROFILES {
        let mut lab = Lab::new();
        fs::create_dir(lab.root.join("fake")).unwrap();
        lab.declare("fake", PORT, "drain", "operational");
        let created = lab.service("fake", PORT, &[]);
        let worker = lab.read_ready("fake");
        lab.agent()
            .db
            .0
            .execute(
                "update services set profile_json = ? where id = ?",
                (stored, id(&created)),
            )
            .unwrap();

        // This socket-free test uses the identity recorded during Rust launch.
        let list = reopen_and_list(&mut lab, &created);
        for key in ["id", "pid", "port", "model_path"] {
            assert_eq!(list[0][key], created[key]);
        }
        assert_eq!(list[0]["alive"], true);
        assert_eq!(list[0]["profile_fp"], "08761aa9ec0effa8");
        assert_eq!(lab.read_ready("fake"), worker);
        let report = lab.agent().stop(stop(&created, 2.0)).unwrap();
        assert!(report.gone && !report.killed);
        assert_eq!(wait_file(&lab.root.join("fake/drained")), b"done");
        for pid in [&created["pid"], &worker["pid"]] {
            assert!(!Path::new(&format!("/proc/{}", pid.as_i64().unwrap())).exists());
        }

        let agent = lab.agent();
        agent.reconcile().unwrap();
        assert_eq!(agent.list().unwrap(), json!([]));
        let rows = agent.db.rows().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, id(&created));
        assert_eq!(rows[0].state, "stopped");
        assert_eq!(rows[0].profile.as_deref(), Some(stored));
        assert!(agent.db.identity(id(&created)).unwrap().is_none());
    }
}

#[test]
fn verified_gone_legacy_profiles_recover_at_boot_and_on_watchdog() {
    for (original, replacement) in LEGACY_OPERATIONAL_PROFILES {
        check_legacy_recovery(original, replacement, PORT, &[1]);
    }
}

#[test]
fn verified_gone_duplicate_pins_recover_at_boot_and_on_watchdog() {
    let original = r#"{"binary":"local","local_service":"fake","pin":{"node_id":"offline-fixture","port":49172,"gpus":[4,2]},"p\u0069n":{"node_id":"other-fixture","port":49173,"gpus":[7]}}"#;
    let replacement = r#"{"binary":"local","local_service":"fake","pin":{"node_id":"offline-fixture","port":49172,"gpus":[4,2]},"pin":{"node_id":"other-fixture","port":49173,"gpus":[7]}}"#;
    check_legacy_recovery(original, replacement, OTHER, &[4, 2]);
}

#[test]
fn verified_gone_legacy_pin_fields_recover_at_boot_and_on_watchdog() {
    let prefix = r#"{"binary":"local","local_service":"fake","#;
    for members in [
        r#""pin":{"node_id":"offline-fixture","node_id":"other-fixture","port":49172,"gpus":[4,2]}}"#,
        r#""pin":{"node_id":"offline-fixture","port":49172,"gpus":[4,2],"port":49173,"gpus":[7]}}"#,
        r#""pin":{"node_id":"offline-fixture","port\u0000tail":49172,"gpus\u0000tail":[4,2],"port":49173,"gpus":[7]}}"#,
        r#""pin\u0000tail":{"node_id":"offline-fixture","port":49172,"gpus":[4,2]},"pin":{"node_id":"other-fixture","port":49173,"gpus":[7]}}"#,
    ] {
        let original = format!("{prefix}{members}");
        let replacement = original.replace(r"\u0000tail", "");
        check_legacy_recovery(&original, &replacement, OTHER, &[4, 2]);
    }
}

fn check_legacy_recovery(
    original: &str,
    replacement: &str,
    replacement_port: u16,
    replacement_gpus: &[u32],
) {
    for boot in [true, false] {
        for auto_restart in [true, false] {
            let mut lab = Lab::new();
            let work = lab.root.join("fake");
            fs::create_dir(&work).unwrap();
            lab.declare("fake", PORT, "ignore", "original");
            let created = lab.service("fake", PORT, &[1]);
            let original_worker = lab.read_ready("fake");
            let old_id = id(&created);
            let agent = lab.agent();
            agent.settings(Some(auto_restart)).unwrap();
            agent
                .db
                .0
                .execute(
                    "update services set profile_json = ? where id = ?",
                    (original, old_id),
                )
                .unwrap();
            agent.reconcile().unwrap();
            let live = agent.list().unwrap();
            assert_eq!(live.as_array().unwrap().len(), 1);
            assert_eq!(live[0]["id"], old_id);
            assert_eq!(live[0]["pid"], created["pid"]);
            assert_eq!(live[0]["port"], PORT);
            assert_eq!(live[0]["gpus"], json!([1]));
            assert_eq!(live[0]["alive"], true);
            assert_eq!(live[0]["profile_fp"], "08761aa9ec0effa8");
            assert_eq!(
                agent.db.rows().unwrap()[0].profile.as_deref(),
                Some(original)
            );
            assert_eq!(lab.read_ready("fake"), original_worker);

            lab.hard_stop(&created);
            fs::remove_file(work.join("ready")).unwrap();
            if boot {
                // Model a release row without a Rust identity record.
                lab.agent().db.forget_identity(old_id).unwrap();
                lab.agent.take();
                lab.open();
            }
            lab.declare("fake", PORT, "ignore", "replacement");
            let agent = lab.agent();
            agent.reconcile().unwrap();
            agent.reconcile().unwrap();
            let listed = agent.list().unwrap();
            let stored: Vec<(String, String, u32, u16, String, String)> = agent
                .db
                .0
                .prepare(
                    "select id, state, restart_count, port, gpus_json, profile_json from services",
                )
                .unwrap()
                .query_map([], |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                    ))
                })
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap();
            assert_eq!(stored.len(), 1);
            let (id, state, restarts, port, gpus, bytes) = &stored[0];
            if auto_restart {
                assert_ne!(id, old_id);
                assert_eq!(*port, replacement_port);
                assert_eq!(gpus, &json!(replacement_gpus).to_string());
                assert_eq!(
                    (state.as_str(), *restarts, bytes.as_str()),
                    ("running", 1, replacement)
                );
                assert_eq!(listed.as_array().unwrap().len(), 1);
                assert_eq!(listed[0]["id"], id.as_str());
                assert_eq!(listed[0]["port"], replacement_port);
                assert_eq!(listed[0]["gpus"], json!(replacement_gpus));
                assert_eq!(listed[0]["alive"], true);
                assert_eq!(listed[0]["profile_fp"], "08761aa9ec0effa8");
                assert!(agent.db.identity(old_id).unwrap().is_none());
                let (boot_id, pid, ticks) = agent.db.identity(id).unwrap().unwrap();
                assert_eq!(boot_id, agent.boot.id);
                assert_eq!(listed[0]["pid"], pid);
                assert_ne!(json!(pid), created["pid"]);
                assert_eq!(ticks, agent.managed[id].group.ticks);
                let ready = lab.read_ready("fake");
                assert_eq!(ready["pid"], pid);
                assert_eq!(ready["device"], "replacement");
                assert_eq!(ready["port"], replacement_port.to_string());
                assert_eq!(ready["cuda"], gpu_csv(replacement_gpus));
            } else {
                assert_eq!(id, old_id);
                assert_eq!((*port, gpus.as_str()), (PORT, "[1]"));
                assert_eq!(
                    (state.as_str(), *restarts, bytes.as_str()),
                    ("dead", 0, original)
                );
                assert_eq!(listed, json!([]));
                assert!(!work.join("ready").exists());
            }
        }
    }
}

fn reopen_and_list(lab: &mut Lab, created: &Value) -> Value {
    let mut previous = lab.agent.take().unwrap();
    let mut managed = previous.managed.remove(id(created)).unwrap();
    let ticks = managed.group.ticks;
    drop(previous);
    lab.open();
    let list = lab.agent().list();
    // The two Supervisor instances never coexist. In this process-only test
    // the Rust test runner stays the actual parent, so return its Child to
    // the replacement supervisor for normal bounded reaping.
    let Some(replacement) = lab.agent().managed.get_mut(id(created)) else {
        assert!(force_gone(&mut managed).unwrap());
        panic!("replacement supervisor did not adopt: {list:?}");
    };
    replacement.child = managed.child.take();
    assert_eq!(replacement.group.ticks, ticks);
    list.unwrap()
}

#[test]
fn corpus_profiles_persist_through_supervisor_reopen() {
    #[derive(Deserialize)]
    struct Case {
        name: String,
        profile_json: String,
        stored_profile_json: String,
        expected_profile_fp: String,
    }

    let cases: Vec<Case> =
        serde_json::from_str(include_str!("../tests/fingerprint_corpus.json")).unwrap();
    assert!(!cases.is_empty());
    for case in cases {
        let mut lab = Lab::new();
        fs::create_dir(lab.root.join("fake")).unwrap();
        lab.declare("fake", PORT, "ignore", "fingerprint");
        let envelope = format!(r#"{{"profile":{}, "port":{PORT}}}"#, case.profile_json);
        let axum::Json(request) = axum::Json::<Start>::from_bytes(envelope.as_bytes()).unwrap();
        let created = lab.agent().start(request).unwrap();
        for reopened in [false, true] {
            let list = if reopened {
                reopen_and_list(&mut lab, &created)
            } else {
                lab.agent().list().unwrap()
            };
            assert_eq!(list[0]["id"], created["id"], "{}", case.name);
            assert_eq!(list[0]["pid"], created["pid"], "{}", case.name);
            assert_eq!(list[0]["alive"], true, "{}", case.name);
            assert_eq!(
                list[0]["profile_fp"], case.expected_profile_fp,
                "{}",
                case.name
            );
            let rows = lab.agent().db.rows().unwrap();
            assert_eq!(rows.len(), 1, "{}", case.name);
            assert_eq!(
                rows[0].profile.as_deref(),
                Some(case.stored_profile_json.as_str()),
                "{}",
                case.name
            );
        }
        assert!(lab.agent().stop(stop(&created, 0.0)).unwrap().gone);
    }
}

#[test]
fn nested_keys_member_lists_with_a_rust_fingerprint() {
    #[derive(Deserialize)]
    struct KeysCase {
        name: String,
        profile_json: String,
        stored_profile_json: String,
        rust_profile_fp: String,
    }

    #[derive(Deserialize)]
    struct ProjectionCorpus {
        keys_shadow: KeysCase,
    }

    let corpus: ProjectionCorpus =
        serde_json::from_str(include_str!("../tests/fingerprint_projection.json")).unwrap();
    let case = corpus.keys_shadow;
    let mut lab = Lab::new();
    fs::create_dir(lab.root.join("fake")).unwrap();
    lab.declare("fake", PORT, "ignore", "fingerprint-projection");
    let envelope = format!(
        r#"{{"profile_name":"{}", "profile":{}, "port":{PORT}}}"#,
        case.name, case.profile_json
    );
    let axum::Json(request) = axum::Json::<Start>::from_bytes(envelope.as_bytes()).unwrap();
    let created = lab.agent().start(request).unwrap();

    let list = lab.agent().list().unwrap();
    assert_eq!(list.as_array().unwrap().len(), 1);
    assert_eq!(list[0]["id"], created["id"]);
    assert_eq!(list[0]["pid"], created["pid"]);
    assert_eq!(list[0]["alive"], true);
    assert_eq!(list[0]["profile_fp"], case.rust_profile_fp);
    let rows = lab.agent().db.rows().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(
        rows[0].profile.as_deref(),
        Some(case.stored_profile_json.as_str())
    );
    assert!(lab.agent().stop(stop(&created, 0.0)).unwrap().gone);
}

#[test]
fn legacy_profile_hashes_and_bytes_survive_supervisor_reopen() {
    let cases: Vec<Value> =
        serde_json::from_str(include_str!("../tests/fingerprint_key_cases.json")).unwrap();
    let mut lab = Lab::new();
    fs::create_dir(lab.root.join("fake")).unwrap();
    lab.declare("fake", PORT, "ignore", "legacy-fingerprint");
    let created = lab.service("fake", PORT, &[]);
    let ready = lab.read_ready("fake");

    for case in cases {
        for origin in ["hemlock", "rust_before_fix"] {
            let expected = &case[origin];
            let Some(stored) = expected["stored_profile_json"].as_str() else {
                continue;
            };
            assert_eq!(
                lab.agent()
                    .db
                    .0
                    .execute(
                        "update services set profile_json = ? where id = ?",
                        (stored, id(&created)),
                    )
                    .unwrap(),
                1,
            );
            let list = reopen_and_list(&mut lab, &created);
            assert_eq!(list.as_array().unwrap().len(), 1);
            assert_eq!(list[0]["id"], created["id"]);
            assert_eq!(list[0]["pid"], created["pid"]);
            assert_eq!(list[0]["alive"], true);
            assert_eq!(list[0]["profile_fp"], expected["profile_fp"]["hemlock"]);
            let rows = lab.agent().db.rows().unwrap();
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].profile.as_deref(), Some(stored));
            assert_eq!(lab.read_ready("fake"), ready);
        }
    }
    assert!(lab.agent().stop(stop(&created, 0.0)).unwrap().gone);
}
