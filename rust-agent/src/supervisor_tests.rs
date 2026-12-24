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
        let capabilities = ProcessCapabilities::preflight().unwrap();
        // Proves which group-signal mode the whole suite exercised.
        if std::env::var_os(process::FORCE_PGID_FALLBACK_ENV).is_some_and(|value| value == "1") {
            assert_eq!(
                capabilities.group_signal(),
                process::GroupSignal::KillPgidVerified
            );
        }
        self.agent = Some(
            Supervisor::open(
                capabilities,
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
        crate::test_exe::write_executable(&script, format!("#!/usr/bin/python3 -I\n{WORKER}"));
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

/// CP-shaped: v0.9.7's CP always sends the resolved port and GPUs.
fn start_payload(name: &str, port: u16, gpus: &[u32]) -> Value {
    json!({
        "profile_name": name, "port": port, "gpus": gpus,
        "profile": {"binary": "local", "local_service": name, "__version": 3,
            "argv": ["/bin/false"], "pin": {"node_id": "offline-fixture", "port": port, "gpus": gpus}},
    })
}

/// v0.9.7 answers an object/array `__version` with its SQLite bind error
/// (after launching); Rust gives the same 400 and launches nothing.
#[test]
fn structured_version_gets_the_release_bind_error_before_launch() {
    let mut lab = Lab::new();
    lab.declare("service", PORT, "ignore", "never");
    for (version, kind) in [(json!({"a": 1}), "object"), (json!([1]), "array")] {
        let mut payload = start_payload("service", PORT, &[]);
        payload["profile"]["__version"] = version;
        let error = lab.agent().start(decode_start(&payload)).err().unwrap();
        assert_eq!(error.status, StatusCode::BAD_REQUEST);
        assert_eq!(error.message, format!("Cannot bind value of type: {kind}"));
        assert!(lab.agent().db.rows().unwrap().is_empty());
        assert!(!lab.root.join("service").join("ready").exists());
    }
}

/// v0.9.7 dereferences `profile.binary` after the port checks; a profile
/// object without the field gets its runtime error as a 400, shared or not.
#[test]
fn missing_binary_field_gets_the_release_field_error() {
    let mut lab = Lab::new();
    for profile in [
        json!({}),
        json!({"intent": {"context": 64}}),
        json!({"share_group": "spark", "intent": {"context": 1, "parallel_slots": 1}}),
    ] {
        let payload = json!({"profile": profile, "model": "/m/plain.gguf", "port": PORT});
        let error = lab.agent().start(decode_start(&payload)).unwrap_err();
        assert_eq!(error.status, StatusCode::BAD_REQUEST, "{profile}");
        assert_eq!(error.message, crate::supervisor::MISSING_BINARY_FIELD);
    }
    // The model and port checks still come first.
    let error = lab
        .agent()
        .start(decode_start(&json!({"profile": {}, "port": PORT})))
        .unwrap_err();
    assert!(error.message.starts_with("profile+model required"));
    // A present null reaches the empty-capabilities refusal.
    let payload = json!({"profile": {"binary": null}, "model": "/m/plain.gguf", "port": PORT});
    let error = lab.agent().start(decode_start(&payload)).unwrap_err();
    assert!(
        error
            .message
            .starts_with("agent has no parsed capabilities for null"),
        "{}",
        error.message
    );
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
    // v0.9.7 `prune_service_history`: the superseded row is retired and then
    // deleted in the same tick, because the profile is running again.
    assert!(lab.agent().db.row(id(&first)).unwrap().is_none());
    assert!(lab.agent().db.identity(id(&first)).unwrap().is_none());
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
    // Like v0.9.7, create trusts the resolved placement over any pin.
    let foreign = lab.agent().start(decode_start(&request)).unwrap();
    assert_eq!(
        (&foreign["port"], &foreign["pid"].is_i64()),
        (&json!(OTHER), &true)
    );
    assert!(lab.agent().stop(stop(&foreign, 0.0)).unwrap().gone);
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

/// A reboot (or PID namespace change) is simulated through the recorded boot
/// ID, the injectable side of `Boot`: the next owner must neither adopt nor
/// signal the same PID, and the watchdog must not respawn over it.
#[test]
fn changed_boot_id_is_never_adopted_or_signaled() {
    let mut lab = Lab::new();
    lab.declare("service", PORT, "ignore", "before-reboot");
    let created = lab.service("service", PORT, &[]);
    let endpoint = lab.read_ready("service");
    let mut previous = lab.agent.take().unwrap();
    let mut managed = previous.managed.remove(id(&created)).unwrap();
    previous
        .db
        .0
        .execute(
            "update rust_local_identity set boot_id = 'previous-boot' where service_id = ?",
            [id(&created)],
        )
        .unwrap();
    drop(previous);
    lab.open();
    let agent = lab.agent();
    assert!(!agent.managed.contains_key(id(&created)));
    let list = agent.list().unwrap();
    assert_eq!(list[0]["alive"], false);
    assert_eq!(list[0]["state"], "running");
    let error = agent.stop(stop(&created, 0.0)).err().unwrap();
    assert_eq!(error.status, StatusCode::CONFLICT);
    assert!(error.message.contains("boot ID"), "{error}");
    agent.reconcile().unwrap();
    assert!(managed.group.leader_live().unwrap());
    assert_eq!(lab.read_ready("service"), endpoint);
    assert!(force_gone(&mut managed).unwrap());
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

fn insert_row(agent: &Supervisor, id: &str, profile: &str, state: &str, pid: i32, extra: &str) {
    agent
        .db
        .0
        .execute(
            "insert into services (id, profile, model_path, pid, port, log_path, args_json,
            started_at, state, profile_json) values (?, ?, 'm', ?, 1, '', '[]',
            datetime('now'), ?, '{\"binary\":\"whisper-server\"}')",
            params![id, profile, pid, state],
        )
        .unwrap();
    if !extra.is_empty() {
        agent
            .db
            .0
            .execute(&format!("update services set {extra} where id = ?"), [id])
            .unwrap();
    }
}

fn ids(agent: &Supervisor) -> Vec<String> {
    agent
        .db
        .0
        .prepare("select id from services order by id")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

#[test]
fn prune_selects_superseded_and_expired_history() {
    let mut lab = Lab::new();
    // A process this test started stands in for a still-running stopped row.
    let mut sleeper = std::process::Command::new("/bin/sleep")
        .arg("30")
        .spawn()
        .unwrap();
    let live = sleeper.id() as i32;
    let agent = lab.agent();
    let gone = 0x7fff_fff0;
    insert_row(agent, "a-running", "p", "running", gone, "");
    insert_row(agent, "b-dead", "p", "dead", gone, "");
    insert_row(agent, "c-failed", "p", "failed", gone, "");
    insert_row(
        agent,
        "d-stopped-gone",
        "p",
        "stopped",
        gone,
        "stopped_at = datetime('now')",
    );
    insert_row(
        agent,
        "e-stopped-live",
        "p",
        "stopped",
        live,
        "stopped_at = datetime('now')",
    );
    insert_row(
        agent,
        "f-stopped-old",
        "p",
        "stopped",
        live,
        "stopped_at = datetime('now', '-2 hours')",
    );
    insert_row(
        agent,
        "g-member",
        "p",
        "stopped",
        live,
        "share_role = 'member'",
    );
    insert_row(agent, "h-dead-recent", "q", "dead", gone, "");
    insert_row(
        agent,
        "i-dead-expired",
        "q",
        "dead",
        gone,
        "started_at = datetime('now', '-8 days')",
    );
    insert_row(agent, "j-failed-recent", "r", "failed", gone, "");
    Store::save_identity(&agent.db.0, "b-dead", &agent.boot.id.clone(), gone, 1).unwrap();
    assert_eq!(agent.prune_history().unwrap(), 6);
    assert_eq!(
        ids(agent),
        [
            "a-running",
            "e-stopped-live",
            "h-dead-recent",
            "j-failed-recent"
        ]
    );
    assert!(agent.db.identity("b-dead").unwrap().is_none());
    // Once the process is gone, its stopped row goes too.
    sleeper.kill().unwrap();
    sleeper.wait().unwrap();
    assert_eq!(agent.prune_history().unwrap(), 1);
    assert_eq!(
        ids(agent),
        ["a-running", "h-dead-recent", "j-failed-recent"]
    );
}

#[test]
fn prune_keeps_a_stopped_row_whose_recorded_process_survives_the_window() {
    let mut lab = Lab::new();
    lab.declare("service", PORT, "ignore", "x");
    let first = lab.service("service", PORT, &[]);
    lab.read_ready("service");
    let agent = lab.agent();
    // Rust-recorded identity for the same live group, stopped long ago and
    // superseded by a running row of the same profile: Rust keeps it.
    agent
        .db
        .0
        .execute(
            "update services set state = 'stopped', stopped_at = datetime('now', '-2 hours') where id = ?",
            [id(&first)],
        )
        .unwrap();
    insert_row(agent, "z-running", "service", "running", 0x7fff_fff0, "");
    let managed = agent.managed.remove(id(&first)).unwrap();
    assert_eq!(agent.prune_history().unwrap(), 0);
    assert!(agent.db.row(id(&first)).unwrap().is_some());
    agent.managed.insert(id(&first).to_owned(), managed);
    lab.hard_stop(&first);
    assert_eq!(lab.agent().prune_history().unwrap(), 1);
    assert!(lab.agent().db.row(id(&first)).unwrap().is_none());
}

#[test]
fn crash_loop_policy_parks_after_five_rapid_attempts_and_resets_when_stable() {
    assert_eq!(next_attempt(None, 0), Some(1));
    assert_eq!(next_attempt(Some(5), 4), Some(5));
    assert_eq!(next_attempt(Some(5), 5), None);
    assert_eq!(next_attempt(Some(119), 5), None);
    assert_eq!(next_attempt(Some(120), 5), Some(1));
    assert_eq!(next_attempt(Some(86_400), u32::MAX), Some(1));
    assert_eq!(next_attempt(None, u32::MAX), None);
}

#[test]
fn injected_clock_decides_park_or_reset_on_the_watchdog() {
    let mut lab = Lab::new();
    lab.declare("service", PORT, "ignore", "x");
    for (age, expected) in [(119, None), (120, Some(1))] {
        let first = lab.service("service", PORT, &[]);
        lab.read_ready("service");
        fs::remove_file(lab.root.join("service/ready")).unwrap();
        lab.hard_stop(&first);
        let agent = lab.agent();
        agent
            .db
            .0
            .execute(
                "update services set restart_count = 5 where id = ?",
                [id(&first)],
            )
            .unwrap();
        let started = agent
            .db
            .row(id(&first))
            .unwrap()
            .unwrap()
            .started_epoch
            .unwrap();
        agent.set_clock(Some(started + age));
        agent.reconcile().unwrap();
        agent.set_clock(None);
        let rows = agent.db.rows().unwrap();
        match expected {
            None => {
                assert_eq!(rows.len(), 1);
                assert_eq!(
                    (rows[0].id.as_str(), rows[0].state.as_str()),
                    (id(&first), "failed")
                );
                assert_eq!(rows[0].restarts, 5);
                // A parked row is history: a fresh start supersedes it.
            }
            Some(count) => {
                assert_eq!(rows.len(), 1);
                assert_ne!(rows[0].id, id(&first));
                assert_eq!(
                    (rows[0].state.as_str(), rows[0].restarts),
                    ("running", count)
                );
                lab.read_ready("service");
                let new = json!({"id": rows[0].id});
                lab.hard_stop(&new);
            }
        }
    }
}

#[test]
fn duplicate_dead_rows_on_one_port_respawn_once_and_retire_the_rest() {
    let mut lab = Lab::new();
    lab.declare("service", PORT, "ignore", "x");
    let first = lab.service("service", PORT, &[]);
    lab.read_ready("service");
    fs::remove_file(lab.root.join("service/ready")).unwrap();
    lab.hard_stop(&first);
    let agent = lab.agent();
    // A second stale running row for the same port and profile, inserted later.
    let row = agent.db.row(id(&first)).unwrap().unwrap();
    agent
        .db
        .0
        .execute(
            "insert into services (id, profile, model_path, pid, port, log_path, args_json,
            started_at, state, profile_json, profile_version)
            select 'ZZ-duplicate', profile, model_path, pid, port, log_path, args_json,
            started_at, 'running', profile_json, profile_version from services where id = ?",
            [&row.id],
        )
        .unwrap();
    agent.reconcile().unwrap();
    let rows = agent.db.rows().unwrap();
    // The first row (rowid order) respawned; the duplicate was retired as
    // dead and then pruned because the profile is running again.
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].state, "running");
    assert_eq!(rows[0].restarts, 1);
    assert!(agent.db.row("ZZ-duplicate").unwrap().is_none());
    assert!(agent.db.row(id(&first)).unwrap().is_none());
    lab.read_ready("service");
}

#[test]
fn running_rows_without_profile_metadata_are_retired() {
    let mut lab = Lab::new();
    let agent = lab.agent();
    agent
        .db
        .0
        .execute(
            "insert into services (id, profile, model_path, pid, port, log_path, args_json,
            started_at) values ('legacy', 'old', 'm', 2147483600, 4242, '', '[]', datetime('now'))",
            [],
        )
        .unwrap();
    agent.reconcile().unwrap();
    assert_eq!(agent.db.row("legacy").unwrap().unwrap().state, "dead");
}

// ---- Live inventory: managed_pids, measure_services, kill_unmanaged ----

fn sleeper() -> std::process::Child {
    std::process::Command::new("/bin/sleep")
        .arg("30")
        .spawn()
        .unwrap()
}

fn running_local(lab: &mut Lab) -> (Value, i32, i32) {
    lab.declare("service", PORT, "drain", "cpu");
    let created = lab.service("service", PORT, &[]);
    let worker = lab.read_ready("service")["pid"].as_i64().unwrap() as i32;
    let leader = created["pid"].as_i64().unwrap() as i32;
    assert_ne!(worker, leader);
    (created, leader, worker)
}

fn fake_gpu() -> Value {
    json!({"index": 0, "name": "Fake", "total_mb": 1000, "free_mb": 400, "used_mb": 600, "uuid": "GPU-0"})
}

fn app(
    pid: i32,
    gpu_index: i32,
    used_mb: i32,
) -> witchgrid_rust_agent::inventory::compute_apps::ComputeApp {
    witchgrid_rust_agent::inventory::compute_apps::ComputeApp {
        pid,
        gpu_index,
        used_mb,
    }
}

#[test]
fn known_pids_cover_every_row_and_running_local_groups() {
    let mut lab = Lab::new();
    let (_, leader, worker) = running_local(&mut lab);
    insert_row(lab.agent(), "history", "old", "dead", 777_777, "");
    let mut known = lab.agent().known_pids().unwrap();
    known.sort_unstable();
    let mut expected = vec![leader, worker, 777_777];
    expected.sort_unstable();
    assert_eq!(known, expected);
}

#[test]
fn measurement_persists_attributed_vram_and_the_listing_reports_it() {
    let mut lab = Lab::new();
    let (created, _, worker) = running_local(&mut lab);
    let listed = lab.agent().list().unwrap();
    assert_eq!(listed[0]["vram_mb"], json!({}));
    assert_eq!(listed[0]["vram_total_mb"], 0);
    assert_eq!(listed[0]["vram_measured_at"], Value::Null);

    let apps = Ok(vec![
        app(worker, 0, 300),
        app(worker, -1, 5),
        app(2_000_000_000, 0, 100),
    ]);
    let measured = lab.agent().measure(&[fake_gpu()], &apps);
    let at = measured["measured_at"].as_str().unwrap().to_owned();
    assert_eq!(measured["services"].as_array().unwrap().len(), 1);
    let service = &measured["services"][0];
    assert_eq!(service["id"], created["id"]);
    assert_eq!(service["vram_mb"], json!({"0": 300}));
    assert_eq!(service["vram_total_mb"], 300);
    assert_eq!(service["state"], "running");
    assert_eq!(
        measured["gpus"],
        json!([{"index": 0, "name": "Fake", "total_mb": 1000, "used_mb": 600, "free_mb": 400,
                "services_mb": 300, "other_mb": 300}])
    );
    // A negative GPU index is never claimed; unclaimed apps stay in order.
    assert_eq!(
        measured["other"],
        json!([{"pid": worker, "gpu_index": -1, "used_mb": 5},
               {"pid": 2_000_000_000, "gpu_index": 0, "used_mb": 100}])
    );
    let listed = lab.agent().list().unwrap();
    assert_eq!(listed[0]["vram_mb"], json!({"0": 300}));
    assert_eq!(listed[0]["vram_total_mb"], 300);
    assert_eq!(listed[0]["vram_measured_at"], json!(at));

    // A failed compute-app query is the empty measurement and writes nothing.
    let failed = lab.agent().measure(&[fake_gpu()], &Err("deadline".into()));
    assert_eq!(failed, failed_measurement());
    // A GPU row without memory fields cannot be measured either.
    let failed = lab.agent().measure(&[json!({"index": 0})], &Ok(vec![]));
    assert_eq!(failed, failed_measurement());
    assert_eq!(lab.agent().list().unwrap()[0]["vram_total_mb"], 300);
}

fn kill(agent: &Supervisor, body: &str) -> (StatusCode, Value) {
    agent.kill_unmanaged(body.as_bytes())
}

fn exited_by_term(child: &mut std::process::Child) -> bool {
    use std::os::unix::process::ExitStatusExt;
    let until = Instant::now() + Duration::from_secs(3);
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return status.signal() == Some(libc::SIGTERM);
        }
        assert!(Instant::now() < until, "sleeper did not exit");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn kill_unmanaged_keeps_release_statuses_and_refuses_managed_and_foreign_pids() {
    let mut lab = Lab::new();
    let (_, leader, worker) = running_local(&mut lab);
    let mut dead_row = sleeper();
    insert_row(
        lab.agent(),
        "history",
        "old",
        "dead",
        dead_row.id() as i32,
        "",
    );
    let agent = lab.agent();
    let internal = (
        StatusCode::INTERNAL_SERVER_ERROR,
        json!({"error": "internal"}),
    );
    for body in [
        "{bad",
        "",
        "[]",
        "5",
        "\"x\"",
        r#"{"pid":"abc"}"#,
        r#"{"pid":2147483648}"#,
        r#"{"pid":{}}"#,
    ] {
        assert_eq!(kill(agent, body), internal, "{body}");
    }
    for body in ["{}", "null", r#"{"pid":null}"#] {
        assert_eq!(
            kill(agent, body),
            (StatusCode::BAD_REQUEST, json!({"error": "pid required"}))
        );
    }
    let small = (
        StatusCode::BAD_REQUEST,
        json!({"error": "pid must be >= 2 (group/broadcast kills refused)"}),
    );
    for body in [
        r#"{"pid":1}"#,
        r#"{"pid":0}"#,
        r#"{"pid":-1}"#,
        r#"{"pid":true}"#,
        r#"{"pid":1.9}"#,
    ] {
        assert_eq!(kill(agent, body), small, "{body}");
    }
    let me = std::process::id();
    assert_eq!(
        kill(agent, &format!(r#"{{"pid":"{me}"}}"#)),
        (
            StatusCode::BAD_REQUEST,
            json!({"error": "refusing to kill the agent itself"})
        )
    );
    let managed = (
        StatusCode::CONFLICT,
        json!({"error": "that pid is a managed witchgrid service \u{2014} use stop"}),
    );
    // The running row (as v0.9.7), its group member and a history row's PID
    // (both of which v0.9.7 would signal) are refused.
    for pid in [leader, worker, dead_row.id() as i32] {
        assert_eq!(
            kill(agent, &format!(r#"{{"pid":{pid}}}"#)),
            managed,
            "{pid}"
        );
    }
    assert!(
        dead_row.try_wait().unwrap().is_none(),
        "history PID must not be signaled"
    );
    // A PID above pid_max never exists: nothing to signal, the release's 200.
    let pid_max: i64 = fs::read_to_string("/proc/sys/kernel/pid_max")
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert_eq!(
        kill(agent, &format!(r#"{{"pid":{}}}"#, pid_max + 1)),
        (StatusCode::OK, json!({"ok": true}))
    );
    // Another user's process is refused before any signal is attempted.
    // SAFETY: geteuid has no preconditions.
    if unsafe { libc::geteuid() } != 0 && crate::orphans::uid_matches(Path::new("/proc"), 2, 0) {
        assert_eq!(
            kill(agent, r#"{"pid":2}"#),
            (
                StatusCode::FORBIDDEN,
                json!({"error": "refusing to signal another user's process"})
            )
        );
    }
    // An unmanaged process of ours gets SIGTERM, with string coercion.
    let mut target = sleeper();
    assert_eq!(
        kill(agent, &format!(r#"{{"pid":" {}"}}"#, target.id())),
        (StatusCode::OK, json!({"ok": true}))
    );
    assert!(exited_by_term(&mut target));
    dead_row.kill().unwrap();
    dead_row.wait().unwrap();
}

#[test]
fn boot_and_heartbeat_payloads_carry_probed_inventory_and_measurements() {
    let mut lab = Lab::new();
    let (created, leader, worker) = running_local(&mut lab);
    let mut squatter = sleeper();
    let bin = lab.root.join("bin");
    fs::create_dir(&bin).unwrap();
    let script = |name: &str, body: String| {
        let path = bin.join(name);
        crate::test_exe::write_executable(&path, format!("#!/bin/sh\n{body}\n"));
    };
    let squat = squatter.id();
    script(
        "nvidia-smi",
        format!(
            "case \"$1\" in\n\
         --query-gpu=*) echo '0, Fake, 1000, 400, GPU-0, [N/A], [N/A], 41';;\n\
         --query-compute-apps=pid,used_memory,gpu_uuid) echo '{worker}, 300, GPU-0'; echo '{squat}, 100, GPU-0';;\n\
         *) echo '{worker}, w, 300, GPU-0'; echo '{squat}, sleep, 100, GPU-0';;\n\
         esac"
        ),
    );
    script(
        "ss",
        format!("echo 'LISTEN 0 1 127.0.0.1:41000 0.0.0.0:* users:((\"sleep\",pid={squat},fd=3))'"),
    );
    script("stat", "echo 'fixture 4242'".into());
    // Only the private fakes: host GPU tools must never run in tests.
    let search = std::ffi::OsString::from(&bin);
    let roots = witchgrid_rust_agent::inventory::linux::NativeRoots::with_roots(
        "/proc",
        lab.root.join("no-sysfs"),
        Some(search),
    );
    lab.agent().set_native_roots(roots);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let boot = runtime.block_on(crate::live::boot(
        lab.agent(),
        json!({"node_id": "n"}),
        vec![],
    ));
    assert_eq!(boot["node_id"], "n");
    assert_eq!(boot["role"], "gpu");
    assert_eq!(boot["hardware"]["role"], "gpu");
    assert_eq!(boot["hardware"]["gpus"][0]["uuid"], "GPU-0");
    assert_eq!(boot["hardware"]["gpus"][0]["power_draw_w"], Value::Null);
    assert_eq!(
        boot["unmanaged_processes"],
        json!([{"pid": squat, "process_name": "sleep", "vram_mb": 100, "gpu_index": 0,
                "owner_name": "fixture", "owner_uid": 4242, "ports": [41000], "cmdline": "/bin/sleep 30"}])
    );
    assert_eq!(boot["service_vram"].as_array().unwrap().len(), 1);
    assert_eq!(boot["service_vram"][0]["id"], created["id"]);
    assert_eq!(boot["service_vram"][0]["pid"], leader);
    assert_eq!(boot["service_vram"][0]["vram_mb"], json!({"0": 300}));
    assert_eq!(boot["gpu_usage"][0]["services_mb"], 300);
    assert_eq!(boot["gpu_usage"][0]["other_mb"], 300);

    // The heartbeat runs the same collection through the shared supervisor,
    // and a later failing nvidia-smi still produces a registration.
    let agent = lab.agent.take().unwrap();
    let state: crate::Shared = std::sync::Arc::new(tokio::sync::Mutex::new(agent));
    let beat = runtime.block_on(crate::live::heartbeat(&state, json!({"node_id": "n"})));
    for key in ["role", "unmanaged_processes", "gpu_usage"] {
        assert_eq!(beat[key], boot[key], "{key}");
    }
    // service_vram rows carry a live uptime_s, which may tick across a
    // second boundary between the two collections: every other field must
    // be identical, and uptime may only move forward.
    let uptime = |row: &Value| row["uptime_s"].as_u64().expect("uptime_s is a number");
    let without_uptime = |rows: &Value| {
        let mut rows = rows.clone();
        for row in rows.as_array_mut().expect("service_vram is an array") {
            row.as_object_mut().expect("row object").remove("uptime_s");
        }
        rows
    };
    assert_eq!(
        without_uptime(&beat["service_vram"]),
        without_uptime(&boot["service_vram"]),
        "service_vram"
    );
    assert!(
        uptime(&beat["service_vram"][0]) >= uptime(&boot["service_vram"][0]),
        "uptime_s went backwards"
    );
    script("nvidia-smi", "exit 9".into());
    let failed = runtime.block_on(crate::live::heartbeat(&state, json!({"node_id": "n"})));
    assert_eq!(failed["role"], "cpu");
    assert_eq!(failed["hardware"]["gpus"], json!([]));
    assert_eq!(failed["unmanaged_processes"], json!([]));
    assert_eq!(failed["gpu_usage"], json!([]));
    // The service is still measured (no GPU apps now) and persisted.
    assert_eq!(failed["service_vram"][0]["vram_mb"], json!({}));
    let agent = std::sync::Arc::try_unwrap(state).ok().unwrap().into_inner();
    lab.agent = Some(agent);
    assert_eq!(lab.agent().list().unwrap()[0]["vram_total_mb"], 0);
    squatter.kill().unwrap();
    squatter.wait().unwrap();
}

#[test]
fn stop_payload_coerces_like_v097() {
    for (text, expected) in [
        (" 5", Some(5.0)),
        ("0x10", Some(16.0)),
        ("1e1", Some(10.0)),
        ("-2", Some(-2.0)),
    ] {
        assert_eq!(strtod_exact(text), expected, "{text:?}");
    }
    for text in ["", "5abc", "5 ", "inf", "nan", "1e400", "5\0"] {
        assert_eq!(strtod_exact(text), None, "{text:?}");
    }
    let parsed = Stop::from_value(&json!({"id": "x", "grace_s": true, "report": "true"})).unwrap();
    assert_eq!((parsed.grace_s, parsed.report), (Some(1.0), false));
    let parsed = Stop::from_value(&json!({"id": 5, "grace_s": "0x10", "report": true})).unwrap();
    assert_eq!(
        (parsed.id.as_str(), parsed.grace_s, parsed.report),
        ("5", Some(16.0), true)
    );
    for (body, status) in [
        (json!(null), StatusCode::BAD_REQUEST),
        (json!({"id": null}), StatusCode::BAD_REQUEST),
        (json!([]), StatusCode::INTERNAL_SERVER_ERROR),
        (
            json!({"id": "x", "grace_s": "abc"}),
            StatusCode::INTERNAL_SERVER_ERROR,
        ),
        (
            json!({"id": "x", "grace_s": [1]}),
            StatusCode::INTERNAL_SERVER_ERROR,
        ),
    ] {
        assert_eq!(
            Stop::from_value(&body).err().unwrap().status,
            status,
            "{body}"
        );
    }
}

#[test]
fn stop_report_uses_v097_key_order() {
    let mut report = StopReport {
        id: "i".into(),
        pid: Some(7),
        found: true,
        gone: true,
        killed: false,
        sigterm_unreceivable: false,
        waited_s: 0.5,
        error: None,
        role: None,
        server_stopped: None,
        server_id: None,
    };
    let text = |r: &StopReport| serde_json::to_string(r).unwrap();
    assert_eq!(
        text(&report),
        r#"{"pid":7,"gone":true,"killed":false,"sigterm_unreceivable":false,"waited_s":0.5,"found":true,"id":"i"}"#
    );
    report.pid = None;
    report.role = Some("member");
    report.server_stopped = Some(false);
    assert_eq!(
        text(&report),
        r#"{"gone":true,"killed":false,"sigterm_unreceivable":false,"waited_s":0.5,"server_stopped":false,"found":true,"id":"i","role":"member"}"#
    );
    report.pid = Some(7);
    report.server_stopped = Some(true);
    report.server_id = Some("s".into());
    assert_eq!(
        text(&report),
        r#"{"pid":7,"gone":true,"killed":false,"sigterm_unreceivable":false,"waited_s":0.5,"found":true,"id":"i","server_stopped":true,"server_id":"s","role":"member"}"#
    );
}

/// A pidfd for a fixture process this test started (never a bare number
/// for the liveness check that follows).
fn watch(pid: i32) -> std::os::fd::OwnedFd {
    // SAFETY: pidfd_open takes a PID and flags and returns a new descriptor.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
    assert!(fd >= 0, "pidfd_open: {}", io::Error::last_os_error());
    // SAFETY: the kernel just returned this descriptor to us.
    unsafe { std::os::fd::FromRawFd::from_raw_fd(fd as i32) }
}

fn exited(fd: &std::os::fd::OwnedFd) -> bool {
    use std::os::fd::AsRawFd;
    let mut poll = libc::pollfd {
        fd: fd.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: one valid pollfd for the duration of the call.
    unsafe { libc::poll(&mut poll, 1, 0) == 1 }
}

#[test]
fn watchdog_escalates_lingering_stopped_groups_on_ticks_not_at_boot() {
    let mut lab = Lab::new();
    for name in ["due", "recent"] {
        fs::create_dir(lab.root.join(name)).unwrap();
    }
    lab.declare("due", PORT, "ignore", "due");
    lab.declare("recent", OTHER, "ignore", "recent");
    let due = lab.service("due", PORT, &[]);
    let recent = lab.service("recent", OTHER, &[]);
    let due_fd = watch(lab.read_ready("due")["pid"].as_i64().unwrap() as i32);
    let recent_fd = watch(lab.read_ready("recent")["pid"].as_i64().unwrap() as i32);
    let agent = lab.agent();
    // Stops whose SIGTERM was ignored: rows stopped, groups still present.
    for (row, offset) in [(&due, "-20 seconds"), (&recent, "-0 seconds")] {
        agent
            .db
            .0
            .execute(
                "update services set state = 'stopped', stopped_at = datetime('now', ?) where id = ?",
                (offset, id(row)),
            )
            .unwrap();
    }
    // A repeat stop of a lingering row is 404 (v0.9.7 stops running rows only).
    let error = agent.stop(stop(&due, 0.0)).err().unwrap();
    assert_eq!(error.status, StatusCode::NOT_FOUND);

    // The first (boot) pass never escalates.
    agent.reconcile().unwrap();
    std::thread::sleep(Duration::from_millis(200));
    assert!(!exited(&due_fd) && !exited(&recent_fd));
    assert!(agent.db.identity(id(&due)).unwrap().is_some());

    // A tick SIGKILLs the verified group 15 s..1 h past stopped_at only.
    agent.reconcile().unwrap();
    let until = Instant::now() + Duration::from_secs(3);
    while !exited(&due_fd) && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(exited(&due_fd));
    // The escalation does not wait for the group; the next tick sees it gone.
    agent.reconcile().unwrap();
    assert!(!agent.managed.contains_key(id(&due)));
    assert!(agent.db.identity(id(&due)).unwrap().is_none());
    assert!(!exited(&recent_fd));
    assert!(agent.db.identity(id(&recent)).unwrap().is_some());
    // The stopped rows stay stopped: no respawn.
    let states: Vec<_> = agent
        .db
        .rows()
        .unwrap()
        .into_iter()
        .map(|row| row.state)
        .collect();
    assert_eq!(states, ["stopped", "stopped"]);
}

/// A stopped group SIGKILL cannot empty: the leader forks a keeper that
/// forks a child which exits at once, then the keeper leaves the group and
/// never reaps it, so the zombie keeps the group present (the unprivileged
/// stand-in for a member in uninterruptible sleep, as in
/// tests/fake_zombie_group.py). The keeper ignores SIGTERM and writes its
/// PID to `keeper`.
const UNKILLABLE_GROUP: &str = r#"
import os, signal
from pathlib import Path
signal.alarm(30)
if os.fork() == 0:
    if os.fork() == 0:
        os._exit(0)
    os.setpgid(0, 0)
    signal.signal(signal.SIGTERM, signal.SIG_IGN)
    Path("keeper.tmp").write_text(str(os.getpid()))
    Path("keeper.tmp").rename("keeper")
    while True:
        signal.pause()
signal.signal(signal.SIGTERM, signal.SIG_IGN)
while True:
    signal.pause()
"#;

/// SIGKILLs the keeper (releasing the zombie) when dropped, even on panic.
struct Keeper(std::os::fd::OwnedFd);

impl Drop for Keeper {
    fn drop(&mut self) {
        use std::os::fd::AsRawFd;
        // SAFETY: a pidfd for the fixture's own keeper process.
        unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                self.0.as_raw_fd(),
                libc::SIGKILL,
                0,
                0,
            );
        }
    }
}

/// Start `service` on PORT running `UNKILLABLE_GROUP` (after `prelude`);
/// returns the row, a pidfd for its leader and the keeper's release.
fn unkillable_service(lab: &mut Lab, prelude: &str) -> (Value, std::os::fd::OwnedFd, Keeper) {
    let script = lab.root.join("unkillable.py");
    crate::test_exe::write_executable(
        &script,
        format!("#!/usr/bin/python3 -I\n{prelude}{UNKILLABLE_GROUP}"),
    );
    let decl = json!({
        "name": "service", "argv": [script], "cwd": lab.root.join("service"), "port": PORT,
        "env": {"HOME": lab.root.join("home"), "DEVICE": "unkillable"}, "health_path": "/fixture",
    });
    let path = lab.root.join("declarations/service.json");
    fs::write(&path, decl.to_string()).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
    let service = lab.service("service", PORT, &[]);
    let leader = watch(service["pid"].as_i64().unwrap() as i32);
    let keeper: i32 = String::from_utf8(wait_file(&lab.root.join("service/keeper")))
        .unwrap()
        .parse()
        .unwrap();
    let release = Keeper(watch(keeper));
    (service, leader, release)
}

/// SIGKILL one process through its pidfd.
fn kill_watched(fd: &std::os::fd::OwnedFd) {
    use std::os::fd::AsRawFd;
    // SAFETY: a pidfd for a fixture process this test started.
    let sent = unsafe {
        libc::syscall(
            libc::SYS_pidfd_send_signal,
            fd.as_raw_fd(),
            libc::SIGKILL,
            0,
            0,
        )
    };
    assert_eq!(sent, 0, "pidfd_send_signal: {}", io::Error::last_os_error());
}

/// Assert one reconcile tick does not wait out KILL_WAIT.
fn quick_tick(agent: &mut Supervisor, what: &str) {
    let started = Instant::now();
    agent.reconcile().unwrap();
    assert!(
        started.elapsed() < Duration::from_millis(500),
        "{what} held the supervisor for {:?}",
        started.elapsed()
    );
}

/// Each tick's escalation of a group that cannot empty re-sends SIGKILL
/// without waiting for it: the tick holds the supervisor, and a KILL_WAIT
/// there stalls every request for ~2 s per tick for up to an hour
/// (B8, tests/hardware/dstate_stuck_group.py, with a real D-state member).
#[test]
fn escalating_an_unkillable_stopped_group_never_waits_under_the_supervisor() {
    let mut lab = Lab::new();
    let (service, leader, release) = unkillable_service(&mut lab, "");
    let agent = lab.agent();
    agent
        .db
        .0
        .execute(
            "update services set state = 'stopped', stopped_at = datetime('now', '-20 seconds') where id = ?",
            [id(&service)],
        )
        .unwrap();
    agent.reconcile().unwrap(); // the boot pass never escalates
    for _ in 0..2 {
        let started = Instant::now();
        agent.reconcile().unwrap();
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "escalation held the supervisor for {:?}",
            started.elapsed()
        );
    }
    wait_exited(&leader, "leader");
    // SIGKILLed but still present: the group, its managed entry and identity stay.
    assert!(agent.managed.contains_key(id(&service)));
    assert!(agent.db.identity(id(&service)).unwrap().is_some());
    drop(release);
    let until = Instant::now() + Duration::from_secs(5);
    while agent.managed.contains_key(id(&service)) {
        assert!(Instant::now() < until, "group never observed gone");
        std::thread::sleep(Duration::from_millis(50));
        agent.reconcile().unwrap();
    }
    assert!(agent.db.identity(id(&service)).unwrap().is_none());
}

/// On its second launch (the watchdog's respawn) the fixture is an ordinary
/// long-running leader that records its PID in `respawned`.
const RESPAWN_PLAIN: &str = r#"
import os, signal
from pathlib import Path
if Path("ran").exists():
    signal.alarm(30)
    Path("respawned.tmp").write_text(str(os.getpid()))
    Path("respawned.tmp").rename("respawned")
    while True:
        signal.pause()
Path("ran").write_text("")
"#;

/// A running row whose leader died while its group cannot empty (a member
/// in D state) is SIGKILLed on each tick without waiting: the tick holds the
/// supervisor. The port stays reserved while the group lingers; the tick
/// that sees it empty respawns the row.
#[test]
fn a_lingering_running_group_is_killed_without_waiting_and_respawned_once_empty() {
    let mut lab = Lab::new();
    let (service, leader, release) = unkillable_service(&mut lab, RESPAWN_PLAIN);
    let respawned = lab.root.join("service/respawned");
    let agent = lab.agent();
    kill_watched(&leader);
    wait_exited(&leader, "leader");
    for _ in 0..3 {
        quick_tick(agent, "a lingering running group");
    }
    // Still present: no respawn onto the held port, the row stays running.
    let list = agent.list().unwrap();
    assert_eq!(list.as_array().unwrap().len(), 1);
    assert_eq!(list[0]["id"], service["id"]);
    assert_eq!(list[0]["state"], "running");
    assert!(agent.managed.contains_key(id(&service)));
    assert!(!respawned.exists());
    drop(release);
    let until = Instant::now() + Duration::from_secs(5);
    while agent
        .db
        .row(id(&service))
        .unwrap()
        .is_some_and(|row| row.state == "running")
    {
        assert!(
            Instant::now() < until,
            "lingering group never observed gone"
        );
        std::thread::sleep(Duration::from_millis(50));
        agent.reconcile().unwrap();
    }
    assert!(!agent.managed.contains_key(id(&service)));
    let list = agent.list().unwrap();
    assert_eq!(list.as_array().unwrap().len(), 1);
    assert_ne!(list[0]["id"], service["id"]);
    assert_eq!(list[0]["port"], PORT);
    assert_eq!(list[0]["state"], "running");
    let new = agent
        .db
        .row(list[0]["id"].as_str().unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(new.restarts, 1);
    let pid: i64 = String::from_utf8(wait_file(&respawned))
        .unwrap()
        .parse()
        .unwrap();
    assert_eq!(list[0]["pid"], pid);
}

/// A rolled-back launch whose group cannot empty is re-signaled on each
/// tick without waiting, keeps its port refused meanwhile, and is dropped
/// on the first tick that sees the group empty.
#[test]
fn an_unkillable_rollback_group_never_waits_under_the_supervisor() {
    let mut lab = Lab::new();
    let (service, leader, release) = unkillable_service(&mut lab, "");
    let agent = lab.agent();
    // Model a launch whose publication failed with its group still present.
    let managed = agent.managed.remove(id(&service)).unwrap();
    agent.rollback.push((PORT, managed));
    agent
        .db
        .0
        .execute("delete from services where id = ?", [id(&service)])
        .unwrap();
    for _ in 0..3 {
        quick_tick(agent, "a lingering rollback group");
    }
    wait_exited(&leader, "leader");
    assert_eq!(agent.rollback.len(), 1);
    let refused = agent.start(start("service", PORT, &[])).unwrap_err();
    assert!(
        refused.message.contains("awaiting rollback"),
        "{}",
        refused.message
    );
    drop(release);
    let until = Instant::now() + Duration::from_secs(5);
    while !agent.rollback.is_empty() {
        assert!(Instant::now() < until, "rollback group never observed gone");
        std::thread::sleep(Duration::from_millis(50));
        agent.reconcile().unwrap();
    }
}

/// v0.9.7 defers a reconcile tick while `SHARE_LOCK` is held so a respawn
/// cannot interleave with a shared-server join/restart. Rust serializes
/// every supervisor operation (join included) behind the one `Shared`
/// mutex, so the tick waits instead: it can never observe the transient
/// "old server gone, replacement not yet recorded" state of a restart. Here
/// a holder swaps a server under the lock (hard-kills it, retires its row,
/// starts the replacement on the same port); the tick queued meanwhile runs
/// only after the release and neither respawns the retired server nor
/// starts a second process on the port.
#[test]
fn reconcile_tick_during_a_server_swap_neither_respawns_nor_duplicates() {
    let mut lab = Lab::new();
    for name in ["server-old", "server-new"] {
        fs::create_dir(lab.root.join(name)).unwrap();
    }
    lab.declare("server-old", PORT, "ignore", "old");
    lab.declare("server-new", PORT, "ignore", "new");
    let old = lab.service("server-old", PORT, &[]);
    lab.read_ready("server-old");
    let state: crate::Shared =
        std::sync::Arc::new(tokio::sync::Mutex::new(lab.agent.take().unwrap()));

    let (locked_tx, locked_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let holder = {
        let state = state.clone();
        let old_id = id(&old).to_owned();
        std::thread::spawn(move || {
            let mut agent = state.blocking_lock();
            // Mid-restart: the old server is gone while its row still says running.
            assert!(force_gone(agent.managed.get_mut(&old_id).unwrap()).unwrap());
            agent.managed.remove(&old_id);
            locked_tx.send(()).unwrap();
            release_rx.recv().unwrap();
            // Finish the swap before letting go.
            agent.db.mark(&old_id, "dead").unwrap();
            agent.db.forget_identity(&old_id).unwrap();
            agent.start(start("server-new", PORT, &[])).unwrap()
        })
    };
    locked_rx.recv().unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let tick = runtime.spawn(crate::run(state.clone(), Supervisor::reconcile));
    // The tick cannot run while the swap holds the supervisor.
    runtime.block_on(async { tokio::time::sleep(Duration::from_millis(300)).await });
    assert!(!tick.is_finished());
    release_tx.send(()).unwrap();
    let new = holder.join().unwrap();
    runtime.block_on(tick).unwrap().unwrap();
    // A further tick is just as quiet.
    runtime
        .block_on(crate::run(state.clone(), Supervisor::reconcile))
        .unwrap();

    lab.agent = Some(std::sync::Arc::try_unwrap(state).ok().unwrap().into_inner());
    let list = lab.agent().list().unwrap();
    let running: Vec<_> = list
        .as_array()
        .unwrap()
        .iter()
        .filter(|row| row["state"] == "running")
        .collect();
    assert_eq!(running.len(), 1, "{list}");
    assert_eq!(running[0]["id"], new["id"]);
    assert_eq!(running[0]["alive"], true);
    assert_eq!(lab.agent().managed.len(), 1);
    assert_eq!(lab.read_ready("server-new")["device"], "new");
    // The retired server was not respawned: its only launch was the first.
    assert_eq!(lab.read_ready("server-old")["device"], "old");
    assert_ne!(new["pid"], old["pid"]);
}

/// Fault injection: the agent dies after the launch but before the row
/// commit. Rust records the row and its identity in one transaction, so a
/// crash before the commit leaves neither. The next owner (boot discovery
/// and reconcile ticks) must not adopt the unrecorded group into any row
/// nor signal it, and must refuse to stack a second service on its port.
/// (v0.9.7 by source: `spawn_service` inserts after `posix_spawn`, not
/// atomically with retiring a respawned row; boot discovery adopts only
/// llama/sd orphans that match a dead/stopped row on port and model, so an
/// unrecorded local group is likewise left alone.)
#[test]
fn crash_between_spawn_and_commit_leaves_a_foreign_group_alone() {
    let mut lab = Lab::new();
    lab.declare("service", PORT, "ignore", "uncommitted");
    let created = lab.service("service", PORT, &[]);
    let endpoint = lab.read_ready("service");
    let mut crashed = lab.agent.take().unwrap();
    let managed = crashed.managed.remove(id(&created)).unwrap();
    // Roll the publication back: as if the transaction never committed.
    crashed
        .db
        .0
        .execute("delete from services where id = ?", [id(&created)])
        .unwrap();
    crashed.db.forget_identity(id(&created)).unwrap();
    drop(crashed);
    let watch_fd = watch(managed.group.pid);

    lab.open();
    assert_eq!(lab.agent().discover_orphans().unwrap(), 0);
    for _ in 0..3 {
        lab.agent().reconcile().unwrap();
    }
    assert_eq!(lab.agent().list().unwrap(), json!([]));
    assert!(lab.agent().managed.is_empty());
    assert!(!exited(&watch_fd), "the unrecorded group was signalled");
    assert_eq!(lab.read_ready("service"), endpoint);
    // (A foreign group that listens on the port gets the create-time
    // "port already has a TCP listener" 409; this fixture does not listen.)
    // A fresh create is its own supervised service; the foreign group is
    // still never touched, by the create or by later ticks.
    fs::remove_file(lab.root.join("service/ready")).unwrap();
    let fresh = lab.service("service", PORT, &[]);
    lab.agent().reconcile().unwrap();
    assert_ne!(fresh["pid"], created["pid"]);
    assert_eq!(lab.agent().list().unwrap().as_array().unwrap().len(), 1);
    assert!(!exited(&watch_fd), "the unrecorded group was signalled");
    let mut managed = managed;
    assert!(force_gone(&mut managed).unwrap());
}

/// Fault injection: the row insert fails during publication. Rust answers
/// v0.9.7's 400 `SQL execution error: …` and, unlike v0.9.7 (which leaves
/// the unpublished process running), kills the launched group: nothing is
/// listed, held or listening afterwards.
#[test]
fn db_write_failure_during_publish_kills_the_launched_group() {
    let mut lab = Lab::new();
    lab.declare("service", PORT, "ignore", "unpublished");
    lab.agent()
        .db
        .0
        .execute_batch(
            "create temp trigger fail_publish before insert on main.services
             begin select raise(abort, 'injected publish failure'); end",
        )
        .unwrap();
    let error = lab.agent().start(start("service", PORT, &[])).unwrap_err();
    assert_eq!(error.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        error.message,
        "SQL execution error: injected publish failure"
    );
    assert_eq!(lab.agent().list().unwrap(), json!([]));
    assert!(lab.agent().managed.is_empty());
    assert!(lab.agent().rollback.is_empty());
    let pid = lab.read_ready("service")["pid"].as_i64().unwrap();
    let until = Instant::now() + Duration::from_secs(2);
    while Path::new(&format!("/proc/{pid}")).exists() {
        assert!(
            Instant::now() < until,
            "unpublished group {pid} still present"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Fault injection: two creates race for one port. Every supervisor
/// operation runs behind the one `Shared` mutex, so exactly one launches
/// and the other gets a 409 for the occupied port.
#[test]
fn concurrent_creates_on_one_port_one_wins_the_other_409() {
    let mut lab = Lab::new();
    for name in ["first", "second"] {
        fs::create_dir(lab.root.join(name)).unwrap();
        lab.declare(name, PORT, "ignore", name);
    }
    let state: crate::Shared =
        std::sync::Arc::new(tokio::sync::Mutex::new(lab.agent.take().unwrap()));
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
    let racers: Vec<_> = ["first", "second"]
        .into_iter()
        .map(|name| {
            let state = state.clone();
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                barrier.wait();
                state.blocking_lock().start(start(name, PORT, &[]))
            })
        })
        .collect();
    let results: Vec<_> = racers.into_iter().map(|r| r.join().unwrap()).collect();
    lab.agent = Some(std::sync::Arc::try_unwrap(state).ok().unwrap().into_inner());
    let won: Vec<_> = results.iter().filter_map(|r| r.as_ref().ok()).collect();
    let lost: Vec<_> = results.iter().filter_map(|r| r.as_ref().err()).collect();
    assert_eq!((won.len(), lost.len()), (1, 1));
    assert_eq!(lost[0].status, StatusCode::CONFLICT);
    let list = lab.agent().list().unwrap();
    assert_eq!(list.as_array().unwrap().len(), 1);
    assert_eq!(list[0]["id"], won[0]["id"]);
    assert_eq!(lab.agent().managed.len(), 1);
}

/// C30 reversed (issue #72): the registration reports this crate's version.
#[test]
fn registration_reports_the_crate_version() {
    let mut lab = Lab::new();
    let registration = lab.agent().registration().unwrap();
    assert_eq!(
        registration["agent_version"],
        format!("witchgrid-rust-agent/{}", env!("CARGO_PKG_VERSION"))
    );
}

/// v0.9.7's heartbeat runs independently of a spawn. A start holds the
/// request gate but not the supervisor during its 2 s readiness wait
/// (`crate::REQUESTS`), so a heartbeat built meanwhile completes at once,
/// while a gated request still waits for the start to publish.
#[test]
fn heartbeat_is_not_blocked_by_a_start_readiness_wait() {
    let mut lab = Lab::new();
    fs::create_dir(lab.root.join("slow")).unwrap();
    lab.declare("slow", PORT, "ignore", "slow");
    let state: crate::Shared =
        std::sync::Arc::new(tokio::sync::Mutex::new(lab.agent.take().unwrap()));
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let started = runtime.spawn(crate::start_service(
        state.clone(),
        start("slow", PORT, &[]),
    ));
    let (row, listed) = runtime.block_on(async {
        // Well inside the 2 s readiness wait.
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!started.is_finished(), "start still in its readiness wait");
        let clock = std::time::Instant::now();
        let beat = crate::live::heartbeat(&state, json!({"node_id": "n"})).await;
        let registration = crate::run_ungated(state.clone(), |agent| agent.registration())
            .await
            .unwrap();
        let took = clock.elapsed();
        assert!(
            took < Duration::from_millis(1000),
            "heartbeat waited {took:?}"
        );
        assert!(!started.is_finished(), "heartbeat finished during the wait");
        assert_eq!(beat["node_id"], "n");
        assert_eq!(registration["node_id"], "offline-fixture");
        // As in v0.9.7, the unpublished launch is not measured yet.
        assert!(
            beat["service_vram"]
                .as_array()
                .is_none_or(|rows| rows.is_empty()),
            "{beat}"
        );
        // Every other request still waits for the start (start serialization).
        let gated = tokio::spawn(crate::run(state.clone(), Supervisor::list));
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!gated.is_finished(), "a gated request ran during the start");
        let row = started.await.unwrap().unwrap();
        (row, gated.await.unwrap().unwrap())
    });
    let rows = listed.as_array().unwrap();
    assert_eq!(rows.len(), 1, "{listed}");
    assert_eq!(rows[0]["id"], row["id"]);
    assert_eq!(rows[0]["alive"], true);
    lab.agent = Some(std::sync::Arc::try_unwrap(state).ok().unwrap().into_inner());
    assert_eq!(lab.read_ready("slow")["device"], "slow");
}

// ---- Aborting an unpublished launch (`process::abort_owned_launch`) ----

type FaultHook = Box<dyn FnMut(LaunchStep, i32) -> Option<io::Error>>;

thread_local! {
    /// Per test thread: libtest runs each test on its own thread.
    static LAUNCH_FAULT: std::cell::RefCell<Option<FaultHook>> = const { std::cell::RefCell::new(None) };
}

pub(super) fn launch_fault(step: LaunchStep, pid: i32) -> Option<io::Error> {
    LAUNCH_FAULT.with(|hook| hook.borrow_mut().as_mut().and_then(|hook| hook(step, pid)))
}

/// A group fixture: the leader (`/bin/sh`, session + group leader) starts a
/// member (`/bin/sleep`) in its own group, publishes the member's PID in
/// `member`, then waits (MODE=wait) or exits at once (MODE=exit).
const GROUP_SCRIPT: &str = "#!/bin/sh\n/bin/sleep 30 &\necho $! > member.tmp && /bin/mv member.tmp member\n\
[ \"$MODE\" = exit ] && exit 0\nwait\n";

fn declare_group(lab: &Lab, mode: &str, marker: &str) {
    let script = lab.root.join("group.sh");
    crate::test_exe::write_executable(&script, GROUP_SCRIPT);
    let decl = json!({
        "name": "service", "argv": [script], "cwd": lab.root.join("service"), "port": PORT,
        "env": {"HOME": lab.root.join("home"), "MODE": mode, "DEVICE": marker}, "health_path": "/fixture",
    });
    let path = lab.root.join("declarations/service.json");
    fs::write(&path, decl.to_string()).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
}

/// Live processes (any of ours) whose environment carries `DEVICE=marker`.
fn marked_processes(marker: &str) -> Vec<i32> {
    let needle = format!("DEVICE={marker}");
    fs::read_dir("/proc")
        .unwrap()
        .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse::<i32>().ok())
        .filter(|pid| {
            fs::read(format!("/proc/{pid}/environ"))
                .is_ok_and(|env| env.split(|b| *b == 0).any(|var| var == needle.as_bytes()))
        })
        .collect()
}

fn wait_exited(fd: &std::os::fd::OwnedFd, what: &str) {
    let until = Instant::now() + Duration::from_secs(2);
    while !exited(fd) {
        assert!(Instant::now() < until, "{what} still running");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// True once the pidfd's process has been reaped (waitid answers ECHILD).
fn reaped(fd: &std::os::fd::OwnedFd) -> bool {
    use std::os::fd::AsRawFd;
    // SAFETY: siginfo_t is plain data; all-zero is valid.
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    // SAFETY: a valid pidfd and a writable siginfo_t; WNOWAIT reaps nothing.
    let result = unsafe {
        libc::waitid(
            libc::P_PIDFD,
            fd.as_raw_fd() as libc::id_t,
            &mut info,
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        )
    };
    result != 0 && io::Error::last_os_error().raw_os_error() == Some(libc::ECHILD)
}

fn member_pid(dir: &Path) -> i32 {
    String::from_utf8(wait_file(&dir.join("member")))
        .unwrap()
        .trim()
        .parse()
        .unwrap()
}

fn spawn_group(lab: &Lab, mode: &str) -> (std::process::Child, i32) {
    crate::test_exe::write_executable(lab.root.join("group.sh"), GROUP_SCRIPT);
    let mut command = std::process::Command::new(lab.root.join("group.sh"));
    command
        .current_dir(lab.root.join("service"))
        .env("MODE", mode);
    let child = process::spawn(&mut command).unwrap();
    let member = member_pid(&lab.root.join("service"));
    (child, member)
}

fn proc_state(pid: i32) -> Option<String> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    Some(stat.rsplit_once(") ")?.1.split(' ').next()?.to_owned())
}

/// A live leader and its member: both SIGKILLed, the leader reaped.
#[test]
fn abort_kills_the_whole_live_group_and_reaps_the_leader() {
    let lab = Lab::new();
    let (child, member) = spawn_group(&lab, "wait");
    let leader_fd = watch(child.id() as i32);
    let member_fd = watch(member);
    process::abort_owned_launch(child);
    assert!(reaped(&leader_fd), "leader left unreaped");
    wait_exited(&member_fd, "group member");
}

/// The leader already exited but is unreaped (a zombie): its PID, and so
/// PGID, is still held, so the abort still drains the member and reaps it.
#[test]
fn abort_after_the_leader_exited_unreaped_still_drains_its_group() {
    let lab = Lab::new();
    let (child, member) = spawn_group(&lab, "exit");
    let leader = child.id() as i32;
    let leader_fd = watch(leader);
    wait_exited(&leader_fd, "leader");
    assert_eq!(proc_state(leader).as_deref(), Some("Z"));
    let member_fd = watch(member);
    process::abort_owned_launch(child);
    assert!(reaped(&leader_fd), "zombie leader left unreaped");
    wait_exited(&member_fd, "group member");
}

/// The leader was reaped before the abort (a caller contract violation):
/// its number may already name a foreign group, so nothing is signalled by
/// number. The surviving member stands in for that foreign group.
#[test]
fn abort_after_the_leader_was_reaped_never_signals_by_number() {
    let lab = Lab::new();
    let (mut child, member) = spawn_group(&lab, "exit");
    let leader = child.id() as i32;
    child.wait().unwrap();
    let member_fd = watch(member);
    // The member still holds PGID `leader`; a kill(-leader) would hit it.
    let stat = fs::read_to_string(format!("/proc/{member}/stat")).unwrap();
    let pgid: i32 = stat
        .rsplit_once(") ")
        .unwrap()
        .1
        .split(' ')
        .nth(2)
        .unwrap()
        .parse()
        .unwrap();
    assert_eq!(pgid, leader);
    process::abort_owned_launch(child);
    std::thread::sleep(Duration::from_millis(200));
    assert!(
        !exited(&member_fd),
        "a reaped leader's group number was signalled"
    );
    // SAFETY: member_fd is a pidfd for the fixture's own sleep process.
    let result = unsafe {
        use std::os::fd::AsRawFd;
        libc::syscall(
            libc::SYS_pidfd_send_signal,
            member_fd.as_raw_fd(),
            libc::SIGKILL,
            0,
            0,
        )
    };
    assert_eq!(result, 0);
    wait_exited(&member_fd, "fixture member");
}

/// Each launch error after `process::spawn` (group capture, first probe)
/// aborts the launch: the request fails with v0.9.7's local spawn status,
/// nothing is listed, held or queued for rollback, the leader is reaped and
/// no process of the launched group (leader or member) survives.
#[test]
fn launch_failure_at_each_error_path_leaves_no_process_behind() {
    for step in [LaunchStep::Capture, LaunchStep::Probe] {
        let mut lab = Lab::new();
        let marker = format!("abort-{step:?}-{}", std::process::id());
        declare_group(&lab, "wait", &marker);
        let fds = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let seen = fds.clone();
        let service = lab.root.join("service");
        let hook: FaultHook = Box::new(move |at, pid| {
            if at != step {
                return None;
            }
            // Fail only once the whole group is running.
            let leader = watch(pid);
            let member = watch(member_pid(&service));
            seen.borrow_mut().extend([leader, member]);
            Some(io::Error::other(format!("injected {at:?} failure")))
        });
        LAUNCH_FAULT.with(|slot| *slot.borrow_mut() = Some(hook));
        let error = lab.agent().start(start("service", PORT, &[])).unwrap_err();
        LAUNCH_FAULT.with(|slot| *slot.borrow_mut() = None);
        assert_eq!(error.status, StatusCode::BAD_GATEWAY, "{step:?}");
        assert_eq!(
            error.message,
            format!("spawn failed: injected {step:?} failure")
        );
        assert_eq!(lab.agent().list().unwrap(), json!([]), "{step:?}");
        assert!(lab.agent().managed.is_empty(), "{step:?}");
        assert!(lab.agent().rollback.is_empty(), "{step:?}");
        let fds = fds.borrow();
        assert_eq!(fds.len(), 2, "{step:?}: the fault never fired");
        assert!(reaped(&fds[0]), "{step:?}: leader left unreaped");
        wait_exited(&fds[1], "group member");
        assert_eq!(marked_processes(&marker), Vec::<i32>::new(), "{step:?}");
    }
}

/// The leader dies inside the readiness wait but leaves a member in its
/// group: the 502 died path kills the member too (both signal modes).
#[test]
fn leader_death_during_readiness_leaves_no_group_member() {
    let mut lab = Lab::new();
    let marker = format!("abort-died-{}", std::process::id());
    declare_group(&lab, "exit", &marker);
    // Pin the member (no fault) before the readiness wait can kill it.
    let member = std::rc::Rc::new(std::cell::RefCell::new(None));
    let seen = member.clone();
    let service = lab.root.join("service");
    let hook: FaultHook = Box::new(move |at, _| {
        if at == LaunchStep::Probe {
            *seen.borrow_mut() = Some(watch(member_pid(&service)));
        }
        None
    });
    LAUNCH_FAULT.with(|slot| *slot.borrow_mut() = Some(hook));
    let error = lab.agent().start(start("service", PORT, &[])).unwrap_err();
    LAUNCH_FAULT.with(|slot| *slot.borrow_mut() = None);
    assert_eq!(error.status, StatusCode::BAD_GATEWAY);
    assert!(error.message.contains("died"), "{}", error.message);
    assert_eq!(lab.agent().list().unwrap(), json!([]));
    assert!(lab.agent().managed.is_empty());
    assert!(lab.agent().rollback.is_empty());
    let member = member.borrow_mut().take().expect("probe step ran");
    wait_exited(&member, "group member");
    assert_eq!(marked_processes(&marker), Vec::<i32>::new());
}
