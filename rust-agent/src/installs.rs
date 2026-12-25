//! `/{llama,sd,whisper,piper}_cpp/{install,installed,activate,flavor}`
//! (v0.9.7 per-engine `make_handlers` and the agent.hml flavor routes).

use crate::port_check::json_body;
use crate::profile::{legacy_object_field, validate_legacy_json};
use crate::supervisor::ApiError;
use crate::{Shared, run};
use axum::Json;
use axum::body::Bytes;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::Serialize;
use serde_json::value::RawValue;
use std::os::unix::fs::DirBuilderExt;
use std::path::Path;
use witchgrid_rust_agent::capabilities::{Capabilities, introspect, probe_version};
use witchgrid_rust_agent::engine_install::{
    self as common, Host, Job, Kind, Step, SystemTools, flip_current, list_installs_at,
};

fn error(status: StatusCode, message: impl Into<String>) -> ApiError {
    ApiError {
        status,
        message: message.into(),
        exposed: true,
    }
}

fn bad(message: impl Into<String>) -> ApiError {
    error(StatusCode::BAD_REQUEST, message)
}

/// Top-level members of a release-style JSON body (`parse(body ?? "{}")`
/// then `payload?.<key>`): bad JSON is 400, a null root has no members,
/// and any other non-object root makes the release throw (500).
fn members(body: &[u8], keys: &[&str]) -> Result<Vec<Option<Box<RawValue>>>, ApiError> {
    let text = json_body(body);
    let root: &RawValue = serde_json::from_slice(&text).map_err(|_| bad("bad json"))?;
    validate_legacy_json(root).map_err(|_| bad("bad json"))?;
    let internal = || error(StatusCode::INTERNAL_SERVER_ERROR, "internal");
    match root.get().as_bytes()[0] {
        b'n' => Ok(keys.iter().map(|_| None).collect()),
        b'{' => keys
            .iter()
            .map(|key| {
                Ok(legacy_object_field(root, key)
                    .map_err(|_| internal())?
                    .filter(|raw| raw.get() != "null")
                    .map(|raw| raw.to_owned()))
            })
            .collect(),
        _ => Err(internal()),
    }
}

/// Rust-only: a tag must be a string naming one directory under the
/// install root. The release coerces other JSON to text and joins any
/// string, so `../x` escapes the root and `current` clobbers the link.
fn tag_text(raw: &RawValue) -> Result<String, ApiError> {
    let tag: String = serde_json::from_str(raw.get()).map_err(|_| bad(TAG_SHAPE))?;
    if tag.is_empty() || tag == "." || tag == ".." || tag == "current" || tag.contains(['/', '\0'])
    {
        return Err(bad(TAG_SHAPE));
    }
    Ok(tag)
}

pub const TAG_SHAPE: &str =
    "tag must be a string naming one install directory (not empty, '.', '..' or 'current'; no '/')";
pub const FLAVOR_SHAPE: &str = "flavor must be a string";

fn home(state: &Shared) -> impl Future<Output = Result<String, ApiError>> {
    run(state.clone(), |agent| {
        Ok(agent.home().to_string_lossy().into_owned())
    })
}

#[derive(Serialize)]
struct Accepted<'a> {
    install_id: &'a str,
    tag: &'a str,
    flavor: &'a str,
    target_dir: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    mode: Option<&'static str>,
}

pub async fn install(state: Shared, kind: Kind, body: Bytes) -> Result<Response, ApiError> {
    let [tag, flavor]: [Option<Box<RawValue>>; 2] = members(&body, &["tag", "flavor"])?
        .try_into()
        .expect("two members");
    let tag = tag.ok_or_else(|| bad(kind.tag_required()))?;
    let flavor = flavor.ok_or_else(|| bad(kind.flavor_required()))?;
    let tag = tag_text(&tag)?;
    let flavor: String = serde_json::from_str(flavor.get()).map_err(|_| bad(FLAVOR_SHAPE))?;

    let root = kind.engine().install_root(&home(&state).await?);
    let _ = std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o755)
        .create(&root);
    let target = format!("{root}/{tag}");
    let source = !kind.has_prebuilt() || flavor == "source";
    if source && Path::new(&target).exists() {
        return Err(error(
            StatusCode::CONFLICT,
            format!("target dir already exists: {target} (remove it or pick a different tag)"),
        ));
    }
    let (job, stored_flavor, source_url) = if source {
        let stored = if kind.has_prebuilt() {
            "source"
        } else {
            &flavor
        };
        let job = Job::Source {
            flavor: stored.to_owned(),
        };
        (job, stored.to_owned(), kind.repo().to_owned())
    } else {
        let url = if kind == Kind::Sd {
            let (t, f) = (tag.clone(), flavor.clone());
            tokio::task::spawn_blocking(move || {
                common::sd_resolve_asset_url(&t, &f, &mut SystemTools)
            })
            .await
            .map_err(ApiError::internal)?
            .map_err(bad)?
        } else {
            common::llama_asset_url(&tag, &flavor)
        };
        (Job::Prebuilt { url: url.clone() }, flavor.clone(), url)
    };

    let (row_tag, row_flavor, row_target) = (tag.clone(), stored_flavor.clone(), target.clone());
    let id = run(state.clone(), move |agent| {
        let (_, db) = agent.catalog();
        Ok(common::insert_queued(
            &db.0,
            kind,
            &row_tag,
            &row_flavor,
            &source_url,
            &row_target,
        )?)
    })
    .await?;

    let (job_id, job_tag, job_target) = (id.clone(), tag.clone(), target.clone());
    // The job runs off the request; each row update takes the agent lock briefly.
    tokio::task::spawn_blocking(move || {
        let mut sink = |step: Step| {
            // Gate first, as everywhere but the heartbeat (`crate::REQUESTS`).
            let _gate = crate::REQUESTS.blocking_lock();
            let mut agent = state.blocking_lock();
            let (_, db) = agent.catalog();
            if let Err(e) = common::apply_step(&db.0, kind, &job_id, &step) {
                eprintln!("[{}] {job_id}: row update failed: {e}", kind.prefix());
            }
            if let Step::Complete(_) = step {
                eprintln!("[{}] {job_id} complete: {job_tag}", kind.prefix());
            }
        };
        common::run_job(
            kind,
            &job,
            &job_tag,
            &job_target,
            &Host::from_env(),
            &mut SystemTools,
            &mut sink,
        );
    });

    let mode = source.then_some("source-build");
    Ok((
        StatusCode::ACCEPTED,
        Json(Accepted {
            install_id: &id,
            tag: &tag,
            flavor: &stored_flavor,
            target_dir: &target,
            mode,
        }),
    )
        .into_response())
}

pub async fn installed(state: Shared, kind: Kind) -> Result<Response, ApiError> {
    let raw = run(state, move |agent| {
        let home = agent.home().to_string_lossy().into_owned();
        let engine = kind.engine();
        let root = engine.install_root(&home);
        let current = engine.current_binary_path(&home);
        let installs = list_installs_at(&root, engine.candidates(), &current);
        let (_, db) = agent.catalog();
        let jobs = common::recent_jobs(&db.0, kind)?;
        let body = format!(
            "{{\"installed\":{},\"recent_jobs\":{jobs},\"current_path\":{}}}",
            serde_json::to_string(&installs).map_err(ApiError::internal)?,
            serde_json::to_string(&current).map_err(ApiError::internal)?,
        );
        RawValue::from_string(body).map_err(ApiError::internal)
    })
    .await?;
    Ok(Json(raw).into_response())
}

pub async fn activate(state: Shared, kind: Kind, body: Bytes) -> Result<Response, ApiError> {
    let [tag]: [Option<Box<RawValue>>; 1] =
        members(&body, &["tag"])?.try_into().expect("one member");
    let tag = tag.ok_or_else(|| bad("tag required"))?;
    let tag = tag_text(&tag)?;
    let engine = kind.engine();
    let flip_tag = tag.clone();
    let (home, current_path) = run(state.clone(), move |agent| {
        let home = agent.home().to_string_lossy().into_owned();
        flip_current(
            &engine.install_root(&home),
            &flip_tag,
            engine.candidates(),
            engine.name(),
        )
        .map_err(bad)?;
        let current = engine.current_binary_path(&home);
        Ok((home, current))
    })
    .await?;
    // `rescan_caps_after`: re-probe the newly current binary off the lock,
    // then record it the way the release's do_rescan_caps* closures do.
    let probed = tokio::task::spawn_blocking(move || {
        let bin = engine.current_binary_path(&home);
        match kind {
            Kind::Llama => {
                let flags = introspect(&bin);
                let version = probe_version(&bin);
                Rescan::Llama(flags, version)
            }
            Kind::Sd => Rescan::Sd(introspect(&bin)),
            Kind::Whisper | Kind::Piper => Rescan::Present(bin != engine.name()),
        }
    })
    .await
    .map_err(ApiError::internal)?;
    let rescanned = run(state, move |agent| {
        let (catalog, db) = agent.catalog();
        let runtime = matches!(probed, Rescan::Llama(..));
        catalog.update_caps(db, runtime, |caps: &mut Capabilities| match probed {
            Rescan::Llama(flags, version) => {
                caps.llama_server = flags;
                caps.llama_version = version;
            }
            Rescan::Sd(flags) => caps.sd_server = flags,
            Rescan::Present(installed) if kind == Kind::Whisper => {
                caps.whisper_installed = installed
            }
            Rescan::Present(installed) => caps.piper_installed = installed,
        })?;
        Ok(())
    })
    .await;
    if let Err(e) = rescanned {
        eprintln!(
            "[{}] post-activate rescan failed: {}",
            kind.prefix(),
            e.message
        );
    }
    #[derive(Serialize)]
    struct Activated<'a> {
        tag: &'a str,
        current_path: &'a str,
    }
    Ok(Json(Activated {
        tag: &tag,
        current_path: &current_path,
    })
    .into_response())
}

enum Rescan {
    Llama(
        witchgrid_rust_agent::capabilities::Flags,
        Option<witchgrid_rust_agent::capabilities::Version>,
    ),
    Sd(witchgrid_rust_agent::capabilities::Flags),
    Present(bool),
}

/// GET `/{engine}/flavor`: `detect_flavor(probe(...).role)`. The role is
/// "gpu" when nvidia-smi or rocm-smi (found on PATH) report any GPU.
pub async fn flavor(kind: Kind) -> Result<Response, ApiError> {
    let role = tokio::task::spawn_blocking(|| {
        use witchgrid_rust_agent::inventory::linux::run_gpu_commands;
        let missing = || std::path::PathBuf::from("/nonexistent/witchgrid-gpu-tool");
        let nvidia = crate::engine::resolve_program("nvidia-smi").unwrap_or_else(missing);
        let rocm = crate::engine::resolve_program("rocm-smi").unwrap_or_else(missing);
        let gpus = run_gpu_commands(&nvidia, &rocm);
        if gpus.parse().is_ok_and(|list| !list.is_empty()) {
            "gpu"
        } else {
            "cpu"
        }
    })
    .await
    .map_err(ApiError::internal)?;
    #[derive(Serialize)]
    struct Flavor {
        flavor: Option<&'static str>,
    }
    Ok(Json(Flavor {
        flavor: kind.detect_flavor(role),
    })
    .into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fields(body: &[u8]) -> Result<Vec<Option<String>>, (u16, String)> {
        members(body, &["tag", "flavor"])
            .map(|v| {
                v.into_iter()
                    .map(|r| r.map(|r| r.get().to_owned()))
                    .collect()
            })
            .map_err(|e| (e.status.as_u16(), e.message))
    }

    #[test]
    fn body_shapes_follow_the_release() {
        let bad = Err((400, "bad json".to_owned()));
        let internal = Err((500, "internal".to_owned()));
        assert_eq!(fields(b""), bad);
        assert_eq!(fields(b"{"), bad);
        assert_eq!(fields(b"[1]"), internal);
        assert_eq!(fields(b"\"s\""), internal);
        assert_eq!(fields(b"5"), internal);
        assert_eq!(fields(b"null"), Ok(vec![None, None]));
        assert_eq!(fields(b"{}"), Ok(vec![None, None]));
        assert_eq!(
            fields(br#"{"tag":null,"flavor":"cpu"}"#),
            Ok(vec![None, Some("\"cpu\"".into())])
        );
        // First occurrence wins, as in the release's object lookup.
        assert_eq!(
            fields(br#"{"tag":"a","tag":"b","flavor":1}"#),
            Ok(vec![Some("\"a\"".into()), Some("1".into())])
        );
    }

    #[test]
    fn tags_must_name_one_directory() {
        let raw = |s: &str| RawValue::from_string(s.to_owned()).unwrap();
        assert_eq!(tag_text(&raw("\"b9124\"")).unwrap(), "b9124");
        assert_eq!(
            tag_text(&raw("\"master-602-0665a7f\"")).unwrap(),
            "master-602-0665a7f"
        );
        for bad in [
            "5",
            "true",
            "[\"a\"]",
            "{}",
            "\"\"",
            "\".\"",
            "\"..\"",
            "\"current\"",
            "\"../x\"",
            "\"a/b\"",
            "\"/abs\"",
            "\"a\\u0000b\"",
        ] {
            let error = tag_text(&raw(bad)).unwrap_err();
            assert_eq!(
                (error.status, error.message.as_str()),
                (StatusCode::BAD_REQUEST, TAG_SHAPE),
                "{bad}"
            );
        }
    }
}
