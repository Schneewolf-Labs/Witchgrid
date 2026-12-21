//! Live inventory in the registration payload and its two routes, as in
//! v0.9.7 `agent.hml`: the boot `/register` and every heartbeat carry
//! `role`, `hardware`, `unmanaged_processes`, `service_vram` and
//! `gpu_usage`; `GET /vram` measures now; `POST /unmanaged/kill` SIGTERMs
//! a process the agent did not spawn.
//!
//! Host probes (commands, `/proc`, `/sys`) run on a blocking worker without
//! the supervisor lock; only the known-PID snapshot and the measurement
//! (SQLite reads/writes plus `/proc` reads) take the lock. A collector
//! failure never delays or skips a registration: the affected field
//! degrades instead (see PARITY "Observed mismatches").

use crate::supervisor::{Supervisor, failed_measurement};
use crate::{Shared, run, run_ungated};
use axum::Json;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::StatusCode;
use serde_json::{Value, json};
use witchgrid_rust_agent::inventory::linux::{
    HardwareInputs, InventoryProbe, NativeRoots, probe_inventory, probe_vram,
};

/// Which scan directories the disk probe sees: v0.9.7 probes the
/// environment's extras at boot (before the persisted override is applied)
/// and the live scan list on every heartbeat.
pub enum Phase {
    Boot { env_extra: Vec<String> },
    Heartbeat,
}

struct Snapshot {
    roots: NativeRoots,
    inputs: HardwareInputs,
    known: Vec<i32>,
}

fn snapshot(agent: &Supervisor, phase: Phase) -> Snapshot {
    let (canonical, live) = agent.disk_dirs();
    let scans = match phase {
        Phase::Boot { env_extra } => env_extra,
        Phase::Heartbeat => live,
    };
    let roots = agent.native_roots().clone();
    let inputs = roots.hardware_inputs(Some(canonical), scans);
    let known = agent.known_pids().unwrap_or_else(|error| {
        eprintln!("[inventory] known PIDs unavailable: {error}");
        Vec::new()
    });
    Snapshot {
        roots,
        inputs,
        known,
    }
}

async fn probe(snapshot: Snapshot) -> Option<InventoryProbe> {
    let probe = tokio::task::spawn_blocking(move || {
        probe_inventory(&snapshot.roots, &snapshot.inputs, &snapshot.known)
    })
    .await;
    match probe {
        Ok(probe) => {
            for error in probe.hardware_errors() {
                eprintln!("[hardware] degraded: {error:?}");
            }
            for reason in &probe.degraded {
                eprintln!("[inventory] degraded: {reason}");
            }
            Some(probe)
        }
        Err(error) => {
            eprintln!("[inventory] probe worker failed: {error}");
            None
        }
    }
}

/// Add the probed fields to a registration payload. Without a probe (the
/// worker itself failed) the payload keeps the CPU role and empty lists.
fn merge(payload: &mut Value, probe: Option<&InventoryProbe>, vram: Value) {
    let (role, hardware, unmanaged) = match probe {
        Some(probe) => (
            probe.hardware.sample.role(),
            probe.hardware.sample.hardware().clone(),
            probe.unmanaged.clone(),
        ),
        None => ("cpu", Value::Null, json!([])),
    };
    payload["role"] = role.into();
    if !hardware.is_null() {
        payload["hardware"] = hardware;
    }
    payload["unmanaged_processes"] = unmanaged;
    payload["service_vram"] = vram["services"].clone();
    payload["gpu_usage"] = vram["gpus"].clone();
}

/// The boot registration's inventory, before the agent is shared.
pub async fn boot(agent: &mut Supervisor, mut payload: Value, env_extra: Vec<String>) -> Value {
    let probe = probe(snapshot(agent, Phase::Boot { env_extra })).await;
    let vram = match &probe {
        Some(probe) => agent.measure(probe.gpus(), &probe.apps),
        None => failed_measurement(),
    };
    merge(&mut payload, probe.as_ref(), vram);
    payload
}

/// One heartbeat's inventory. Never fails: every step degrades.
pub async fn heartbeat(state: &Shared, mut payload: Value) -> Value {
    let Ok(snapshot) =
        run_ungated(state.clone(), |agent| Ok(snapshot(agent, Phase::Heartbeat))).await
    else {
        merge(&mut payload, None, failed_measurement());
        return payload;
    };
    let mut probe = probe(snapshot).await;
    let vram = match &mut probe {
        Some(found) => {
            let gpus = found.gpus().to_vec();
            let apps = std::mem::replace(&mut found.apps, Ok(Vec::new()));
            run_ungated(state.clone(), move |agent| Ok(agent.measure(&gpus, &apps)))
                .await
                .unwrap_or_else(|_| failed_measurement())
        }
        None => failed_measurement(),
    };
    merge(&mut payload, probe.as_ref(), vram);
    payload
}

/// `GET /vram`: `probe_gpu_list()` then `measure_vram`, always 200.
pub async fn vram(State(state): State<Shared>) -> Json<Value> {
    let roots = run(state.clone(), |agent| Ok(agent.native_roots().clone())).await;
    let Ok(roots) = roots else {
        return Json(failed_measurement());
    };
    let Ok((gpus, apps, errors)) = tokio::task::spawn_blocking(move || probe_vram(&roots)).await
    else {
        return Json(failed_measurement());
    };
    for error in errors {
        eprintln!("[hardware] degraded: {error:?}");
    }
    Json(
        run(state, move |agent| Ok(agent.measure(&gpus, &apps)))
            .await
            .unwrap_or_else(|_| failed_measurement()),
    )
}

/// `POST /unmanaged/kill`.
pub async fn kill(State(state): State<Shared>, body: Bytes) -> (StatusCode, Json<Value>) {
    let outcome = run(state, move |agent| Ok(agent.kill_unmanaged(&body))).await;
    let (status, body) = outcome.unwrap_or_else(|_| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({ "error": "internal" }),
        )
    });
    (status, Json(body))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merge_adds_every_inventory_field_and_degrades_without_a_probe() {
        let mut payload = json!({"node_id": "n"});
        let vram = json!({"measured_at": "t", "services": [{"id": "a"}], "gpus": [{"index": 0}], "other": []});
        merge(&mut payload, None, vram);
        assert_eq!(
            payload,
            json!({"node_id": "n", "role": "cpu", "unmanaged_processes": [],
                   "service_vram": [{"id": "a"}], "gpu_usage": [{"index": 0}]})
        );
        let mut payload = json!({});
        merge(&mut payload, None, failed_measurement());
        assert_eq!(payload["service_vram"], json!([]));
        assert_eq!(payload["gpu_usage"], json!([]));
    }
}
