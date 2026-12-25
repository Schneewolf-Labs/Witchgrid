//! v0.9.7 `services.hml::spawn_service` for non-local, non-shared engines
//! (`llama-server`, `sd-server`), plus `agent.hml::capabilities_for` and
//! `binary_path_for`. Engine installs are out of scope: resolution reads an
//! existing `~/.witchgrid/<engine>/current` or falls back to the bare name.

use crate::intent;
use crate::profile::{concat_text, object_fields};
use serde_json::Value;
use serde_json::value::RawValue;
use std::ffi::OsString;
use std::fs;
use std::path::Path;
use std::process::Command;
use witchgrid_agent::capabilities::{Capabilities, Engine, Flags};

/// A `share_group` (member) profile never launches a process of its own:
/// `Supervisor::join_shared` serves it through a shared server.
pub const SHARE_REFUSAL: &str =
    "share: share_group profiles join a shared server and are never launched directly";

#[derive(Debug, PartialEq, Eq)]
pub enum PlanError {
    /// 400 in v0.9.7 (any thrown message without a known marker).
    Bad(String),
    /// 409, for a member profile that reached the planner.
    Share,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    pub engine: Engine,
    pub argv: Vec<String>,
    /// `LD_LIBRARY_PATH` for sd-server (the binary's directory, or ".").
    pub library_path: Option<String>,
}

/// v0.9.7 `is_sharing_profile || is_shared_server_profile`: a row whose
/// profile has either is only supported with its `share_role`.
pub fn is_sharing(profile: &Value) -> bool {
    let binary = &profile["binary"];
    let group = match &profile["share_group"] {
        Value::Null => return !profile["__shared_server"].is_null(),
        Value::String(group) => !group.is_empty(),
        // `"" + g` of any non-null value is nonempty.
        _ => true,
    };
    (group && (binary.is_null() || binary == "llama-server"))
        || !profile["__shared_server"].is_null()
}

/// Hemlock `"" + value` for a decoded scalar (used only in error text).
fn text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

/// `capabilities_for`: parsed maps for llama/sd, empty for everything else.
pub fn capabilities_for<'a>(caps: &'a Capabilities, binary: &Value, empty: &'a Flags) -> &'a Flags {
    match binary.as_str() {
        Some("llama-server") => &caps.llama_server,
        Some("sd-server") => &caps.sd_server,
        _ => empty,
    }
}

/// `binary_path_for` for the engines Rust launches.
pub fn engine_for(binary: &Value) -> Option<Engine> {
    match binary.as_str() {
        Some("llama-server") => Some(Engine::Llama),
        Some("sd-server") => Some(Engine::Sd),
        Some("whisper-server") => Some(Engine::Whisper),
        Some("piper") => Some(Engine::Piper),
        _ => None,
    }
}

/// `find_mmproj_sibling`: f16 > q8 > first, in directory order.
pub fn find_mmproj_sibling(model_path: &str) -> Option<String> {
    // The release lists `substr(0, last slash)`; "" (a root-level model)
    // is not a listable directory there either.
    let dir = &model_path[..model_path.rfind('/')?];
    let entries = fs::read_dir(Some(dir).filter(|d| !d.is_empty())?).ok()?;
    let (mut f16, mut q8, mut any) = (None, None, None);
    for entry in entries.flatten() {
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        let lower = name.to_lowercase();
        if !lower.contains("mmproj") || !name.ends_with(".gguf") {
            continue;
        }
        let full = format!("{dir}/{name}");
        any.get_or_insert_with(|| full.clone());
        if lower.contains("f16") {
            f16.get_or_insert_with(|| full.clone());
        }
        if lower.contains("q8") {
            q8.get_or_insert(full);
        }
    }
    f16.or(q8).or(any)
}

fn string_list(value: &Value, field: &str) -> Result<Vec<String>, PlanError> {
    match value {
        Value::Null => Ok(Vec::new()),
        Value::Array(items) => items
            .iter()
            .map(|item| {
                item.as_str().map(str::to_owned).ok_or_else(|| {
                    PlanError::Bad(format!("{field} entries must be strings (Rust agent)"))
                })
            })
            .collect(),
        _ => Err(PlanError::Bad(format!(
            "{field} must be an array (Rust agent)"
        ))),
    }
}

/// Intent members in stored order. The stored profile is Hemlock's
/// serialization, so each key appears once.
fn intent_fields(stored: &str) -> Result<Vec<(String, &RawValue)>, PlanError> {
    let bad = |_| PlanError::Bad("profile must be a JSON object".to_owned());
    let Some((_, intent)) = object_fields(stored)
        .map_err(bad)?
        .into_iter()
        .rfind(|(key, _)| key == "intent")
    else {
        return Ok(Vec::new());
    };
    match intent.get().as_bytes()[0] {
        b'n' => Ok(Vec::new()),
        b'{' => object_fields(intent.get())
            .map_err(|_| PlanError::Bad("intent must be an object (Rust agent)".to_owned())),
        _ => Err(PlanError::Bad(
            "intent must be an object (Rust agent)".to_owned(),
        )),
    }
}

pub struct Request<'a> {
    pub profile: &'a Value,
    pub stored_profile: &'a str,
    pub model: &'a str,
    pub port: u16,
    /// Hemlock-serialized `tensor_split`, when present.
    pub tensor_split: Option<&'a str>,
}

/// Canonical long flag names (without leading `--`) for `llama-server` options
/// that write files, directories, or sockets on the agent host (Issue #71).
/// Audited against `ggml-org/llama.cpp` `common/arg.cpp`. Read-only path flags
/// (`--chat-template-file`, `--mmproj`, `--lora`, `--grammar-file`, etc.) are
/// intentionally not listed.
const DENIED_LLAMA_FILE_WRITE_LONGS: &[&str] = &[
    "log-file",
    "log-prompts-dir",
    "slot-save-path",
    "cache-disk",
    "kv-offload-dir",
    "lookup-cache-dynamic",
    "prompt-cache",
    "service-sock",
    "logits-output-dir",
];

/// Known short aliases for [`DENIED_LLAMA_FILE_WRITE_LONGS`] so refusal holds
/// even when the installed binary's `--help` output omits them.
const DENIED_LLAMA_FILE_WRITE_SHORTS: &[&str] = &["-cdisk", "-lcd"];

/// Refuse `llama-server` `extra_flags` that write files on the agent host
/// (Issue #71). Combines a fixed deny-list of audited file-writing flags with
/// any additional short/long aliases advertised for those flags in the
/// binary's parsed `--help` capability map.
pub fn validate_llama_extra_flags(extra_flags: &[String], caps: &Flags) -> Result<(), String> {
    let mut cap_aliases: Vec<&str> = Vec::new();
    for (_, flag) in caps.iter() {
        let is_denied = flag.longs.iter().any(|long| {
            long.strip_prefix("--")
                .is_some_and(|name| DENIED_LLAMA_FILE_WRITE_LONGS.contains(&name))
        });
        if is_denied {
            if let Some(short) = flag.short.as_deref() {
                cap_aliases.push(short);
            }
            for long in &flag.longs {
                cap_aliases.push(long.as_str());
            }
        }
    }
    for token in extra_flags {
        let flag_name = token
            .split_once('=')
            .map_or(token.as_str(), |(name, _)| name);
        let denied = flag_name
            .strip_prefix("--")
            .is_some_and(|name| DENIED_LLAMA_FILE_WRITE_LONGS.contains(&name))
            || DENIED_LLAMA_FILE_WRITE_SHORTS.contains(&flag_name)
            || cap_aliases.contains(&flag_name);
        if denied {
            return Err(format!(
                "extra_flags: '{flag_name}' is refused because it writes files on the agent host"
            ));
        }
    }
    Ok(())
}

/// Everything `spawn_service` decides before `posix_spawn`, in its order.
pub fn plan(request: &Request<'_>, caps: &Capabilities, home: &str) -> Result<Plan, PlanError> {
    let profile = request.profile;
    if crate::lora_share::is_sharing_profile(profile) {
        return Err(PlanError::Share);
    }
    let empty = Flags::default();
    let flags = capabilities_for(caps, &profile["binary"], &empty);
    let is_sd = profile["binary"] == "sd-server";
    if !is_sd && flags.is_empty() {
        return Err(PlanError::Bad(format!(
            "agent has no parsed capabilities for {} (introspection may have failed at boot \u{2014} check agent log)",
            text(&profile["binary"])
        )));
    }
    // Only llama-server and sd-server can reach here with capabilities.
    let Some(engine) = engine_for(&profile["binary"]) else {
        return Err(PlanError::Bad(format!(
            "unsupported engine {} (Rust agent)",
            text(&profile["binary"])
        )));
    };
    let binary = engine.current_binary_path(home);
    let extra_flags = string_list(&profile["extra_flags"], "extra_flags")?;
    if engine == Engine::Llama {
        validate_llama_extra_flags(&extra_flags, flags).map_err(PlanError::Bad)?;
    }
    let mut argv = vec![binary.clone()];
    argv.extend(
        intent::render_argv(&intent_fields(request.stored_profile)?, &extra_flags, flags)
            .map_err(PlanError::Bad)?,
    );
    argv.extend(["-m".to_owned(), request.model.to_owned()]);
    let port = request.port.to_string();
    if is_sd {
        argv.extend([
            "--listen-port".to_owned(),
            port,
            "-l".to_owned(),
            "0.0.0.0".to_owned(),
        ]);
    } else {
        // A shared-LoRA server binds loopback only: members reach it
        // through their proxies, which pin the adapter per request.
        let host = if crate::lora_share::is_shared_server_profile(profile) {
            match &profile["bind_host"] {
                Value::Null => "127.0.0.1".to_owned(),
                host => crate::lora_share::concat(host),
            }
        } else {
            "0.0.0.0".to_owned()
        };
        argv.extend(["--port".to_owned(), port, "--host".to_owned(), host]);
        if !extra_flags.iter().any(|flag| flag == "--mmproj")
            && let Some(mmproj) = find_mmproj_sibling(request.model)
        {
            eprintln!("[spawn] mmproj autoloaded: {mmproj}");
            argv.extend(["--mmproj".to_owned(), mmproj]);
        }
    }
    if !is_sd && let Some(stored) = request.tensor_split {
        let split = tensor_split_csv(stored, flags)?;
        argv.extend(split);
    }
    let library_path = is_sd.then(|| {
        binary
            .rfind('/')
            .map_or_else(|| ".".to_owned(), |slash| binary[..slash].to_owned())
    });
    Ok(Plan {
        engine,
        argv,
        library_path,
    })
}

/// The capability-gated `--tensor-split` pair, or nothing for 0–1 weights.
pub fn tensor_split_csv(stored: &str, flags: &Flags) -> Result<Vec<String>, PlanError> {
    let weights: Vec<&RawValue> = match stored.as_bytes().first() {
        Some(b'[') => serde_json::from_str(stored)
            .map_err(|_| PlanError::Bad("tensor_split must be an array (Rust agent)".into()))?,
        Some(b'n') | None => return Ok(Vec::new()),
        _ => {
            return Err(PlanError::Bad(
                "tensor_split must be an array (Rust agent)".into(),
            ));
        }
    };
    if weights.len() <= 1 {
        return Ok(Vec::new());
    }
    let Some(cap) = flags.get("tensor-split") else {
        return Err(PlanError::Bad(format!(
            "binary does not support --tensor-split but CP placed a multi-GPU spawn ({} GPUs). \
             Either upgrade llama.cpp on this node or pin to a single GPU.",
            weights.len()
        )));
    };
    let csv = weights
        .iter()
        .map(|weight| concat_text(weight))
        .collect::<Vec<_>>()
        .join(",");
    let flag = cap
        .short
        .clone()
        .unwrap_or_else(|| "--tensor-split".to_owned());
    Ok(vec![flag, csv])
}

/// Per-child environment overrides: the release's three placement modes
/// plus sd's library path. `None` leaves the inherited value untouched.
pub fn env_overrides(plan: &Plan, gpus: &[u32], cpu_only: bool) -> Vec<(&'static str, OsString)> {
    let mut env = Vec::new();
    if !gpus.is_empty() {
        env.push((
            "CUDA_VISIBLE_DEVICES",
            crate::declaration::gpu_csv(gpus).into(),
        ));
    } else if cpu_only {
        env.push(("CUDA_VISIBLE_DEVICES", OsString::new()));
    }
    if let Some(dir) = &plan.library_path {
        env.push(("LD_LIBRARY_PATH", dir.into()));
    }
    env
}

/// The child command. It inherits the agent's environment (as v0.9.7's
/// posix_spawn does) with overrides applied to this child only, except the
/// agent's shared secret: an inference server never needs it (v0.9.7 leaks it).
pub fn command(plan: &Plan, gpus: &[u32], cpu_only: bool) -> Command {
    let mut command = Command::new(&plan.argv[0]);
    command.args(&plan.argv[1..]);
    command.env_remove("WITCHGRID_SHARED_SECRET");
    command.envs(env_overrides(plan, gpus, cpu_only));
    command
}

/// Resolve a stored argv[0] as `posix_spawnp` would: absolute paths as is,
/// bare names through the agent's PATH.
pub fn resolve_program(program: &str) -> Option<std::path::PathBuf> {
    if program.contains('/') {
        return Some(program.into());
    }
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(program))
        .find(|candidate| {
            fs::metadata(candidate).is_ok_and(|meta| {
                use std::os::unix::fs::PermissionsExt;
                meta.is_file() && meta.permissions().mode() & 0o111 != 0
            })
        })
        .filter(|candidate| Path::new(candidate).is_absolute())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use witchgrid_agent::capabilities::parse_help;

    #[test]
    fn engine_child_never_inherits_the_shared_secret() {
        let plan = Plan {
            engine: Engine::Llama,
            argv: vec!["/bin/true".to_owned()],
            library_path: None,
        };
        let command = command(&plan, &[], false);
        assert!(
            command
                .get_envs()
                .any(|(key, value)| { key == "WITCHGRID_SHARED_SECRET" && value.is_none() })
        );
    }

    const HELP: &str = "-c, --ctx-size N  ctx\n-fa, --flash-attn [on|off|auto]  fa\n\
        -ngl, --gpu-layers N  layers\n-ts, --tensor-split N0,N1  split\n";

    fn caps(llama: &str, sd: &str) -> Capabilities {
        Capabilities {
            llama_server: parse_help(llama),
            sd_server: parse_help(sd),
            ..Default::default()
        }
    }

    fn temp(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("wg-engine-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn run(
        profile: Value,
        model: &str,
        split: Option<&str>,
        caps: &Capabilities,
        home: &str,
    ) -> Result<Plan, PlanError> {
        let stored = profile.to_string();
        plan(
            &Request {
                profile: &profile,
                stored_profile: &stored,
                model,
                port: 18080,
                tensor_split: split,
            },
            caps,
            home,
        )
    }

    #[test]
    fn llama_argv_order_and_bind() {
        let plan = run(
            json!({"binary": "llama-server", "intent": {"context": 4096, "flash_attention": true},
                "extra_flags": ["--jinja", "--chat-template-file", "/t.jinja"]}),
            "/nonexistent-dir/m.gguf",
            None,
            &caps(HELP, ""),
            "/nonexistent-home",
        )
        .unwrap();
        assert_eq!(
            plan.argv,
            [
                "llama-server",
                "-c",
                "4096",
                "-fa",
                "on",
                "--jinja",
                "--chat-template-file",
                "/t.jinja",
                "-m",
                "/nonexistent-dir/m.gguf",
                "--port",
                "18080",
                "--host",
                "0.0.0.0"
            ]
        );
        assert_eq!(plan.library_path, None);
    }

    #[test]
    fn mmproj_selection() {
        let dir = temp("mmproj");
        let model = format!("{}/model.gguf", dir.display());
        let pick = |names: &[&str]| {
            for entry in fs::read_dir(&dir).unwrap() {
                fs::remove_file(entry.unwrap().path()).unwrap();
            }
            for name in names {
                fs::write(dir.join(name), b"").unwrap();
            }
            find_mmproj_sibling(&model).map(|p| p.rsplit('/').next().unwrap().to_owned())
        };
        assert_eq!(pick(&["model.gguf"]), None);
        assert_eq!(pick(&["mmproj-x.bin", "mmproj.GGUF"]), None);
        assert_eq!(
            pick(&["mmproj-q8_0.gguf", "MMPROJ-F16.gguf"]).as_deref(),
            Some("MMPROJ-F16.gguf")
        );
        assert_eq!(
            pick(&["mmproj-Q8_0.gguf", "mmproj-q4.gguf"]).as_deref(),
            Some("mmproj-Q8_0.gguf")
        );
        assert_eq!(
            pick(&["vision-MmProj.gguf"]).as_deref(),
            Some("vision-MmProj.gguf")
        );
        // No slash: no directory to search.
        assert_eq!(find_mmproj_sibling("model.gguf"), None);

        pick(&["mmproj-f16.gguf"]);
        let auto = run(
            json!({"binary": "llama-server"}),
            &model,
            None,
            &caps(HELP, ""),
            "/x",
        )
        .unwrap();
        assert_eq!(
            auto.argv[auto.argv.len() - 2..],
            [
                "--mmproj".to_owned(),
                format!("{}/mmproj-f16.gguf", dir.display())
            ]
        );
        let explicit = run(
            json!({"binary": "llama-server", "extra_flags": ["--mmproj", "/mine.gguf"]}),
            &model,
            None,
            &caps(HELP, ""),
            "/x",
        )
        .unwrap();
        assert_eq!(explicit.argv.iter().filter(|a| *a == "--mmproj").count(), 1);
        // sd-server never autoloads a projector.
        let sd = run(
            json!({"binary": "sd-server"}),
            &model,
            None,
            &caps("", ""),
            "/x",
        )
        .unwrap();
        assert!(!sd.argv.contains(&"--mmproj".to_owned()));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn tensor_split_gate() {
        let with = parse_help(HELP);
        assert_eq!(
            tensor_split_csv("[0.6,0.4]", &with).unwrap(),
            ["-ts", "0.6,0.4"]
        );
        assert_eq!(
            tensor_split_csv("[3,1,2]", &with).unwrap(),
            ["-ts", "3,1,2"]
        );
        assert!(tensor_split_csv("[1]", &with).unwrap().is_empty());
        assert!(tensor_split_csv("null", &with).unwrap().is_empty());
        let long = parse_help("--tensor-split N  split\n");
        assert_eq!(
            tensor_split_csv("[1,1]", &long).unwrap(),
            ["--tensor-split", "1,1"]
        );
        assert_eq!(
            tensor_split_csv("[1,1]", &parse_help("-c, --ctx-size N  c\n")).unwrap_err(),
            PlanError::Bad(
                "binary does not support --tensor-split but CP placed a multi-GPU spawn (2 GPUs). \
                 Either upgrade llama.cpp on this node or pin to a single GPU."
                    .into()
            )
        );
        // sd-server ignores the split entirely.
        let sd = run(
            json!({"binary": "sd-server"}),
            "/m.gguf",
            Some("[1,2]"),
            &caps("", ""),
            "/x",
        )
        .unwrap();
        assert_eq!(
            sd.argv,
            [
                "sd-server",
                "-m",
                "/m.gguf",
                "--listen-port",
                "18080",
                "-l",
                "0.0.0.0"
            ]
        );
    }

    #[test]
    fn env_per_placement_mode() {
        let llama = Plan {
            engine: Engine::Llama,
            argv: vec!["llama-server".into()],
            library_path: None,
        };
        assert_eq!(
            env_overrides(&llama, &[2, 0], false),
            [("CUDA_VISIBLE_DEVICES", OsString::from("2,0"))]
        );
        assert_eq!(
            env_overrides(&llama, &[], true),
            [("CUDA_VISIBLE_DEVICES", OsString::new())]
        );
        // Pinned wins over gpu_layers 0.
        assert_eq!(
            env_overrides(&llama, &[1], true),
            [("CUDA_VISIBLE_DEVICES", OsString::from("1"))]
        );
        assert!(env_overrides(&llama, &[], false).is_empty());
        let home = temp("sdhome");
        let bin = home.join(".witchgrid/sd-server/current/bin");
        fs::create_dir_all(&bin).unwrap();
        fs::write(bin.join("sd-server"), b"").unwrap();
        let sd = run(
            json!({"binary": "sd-server"}),
            "/m.gguf",
            None,
            &caps("", ""),
            home.to_str().unwrap(),
        )
        .unwrap();
        assert_eq!(sd.argv[0], format!("{}/sd-server", bin.display()));
        assert_eq!(
            env_overrides(&sd, &[], false),
            [("LD_LIBRARY_PATH", OsString::from(bin.as_os_str()))]
        );
        fs::remove_dir_all(&home).unwrap();
        // Bare-name fallback uses ".", as the release does.
        let bare = run(
            json!({"binary": "sd-server"}),
            "/m.gguf",
            None,
            &caps("", ""),
            "/x",
        )
        .unwrap();
        assert_eq!(bare.library_path.as_deref(), Some("."));
    }

    #[test]
    fn binary_resolution_falls_back_to_path_name() {
        let home = temp("resolve");
        let home_str = home.to_str().unwrap();
        let c = caps(HELP, "");
        let argv0 = |c: &Capabilities| {
            run(
                json!({"binary": "llama-server"}),
                "/m.gguf",
                None,
                c,
                home_str,
            )
            .unwrap()
            .argv[0]
                .clone()
        };
        // No install dir, then an install without a binary: bare name.
        assert_eq!(argv0(&c), "llama-server");
        fs::create_dir_all(home.join(".witchgrid/llama-server/current")).unwrap();
        assert_eq!(argv0(&c), "llama-server");
        let bin = home.join(".witchgrid/llama-server/current/build/bin");
        fs::create_dir_all(&bin).unwrap();
        fs::write(bin.join("llama-server"), b"").unwrap();
        assert_eq!(argv0(&c), format!("{}/llama-server", bin.display()));
        fs::remove_dir_all(&home).unwrap();
        assert_eq!(resolve_program("/abs/x").unwrap(), Path::new("/abs/x"));
        assert_eq!(resolve_program("witchgrid-no-such-program-anywhere"), None);
    }

    #[test]
    fn refusals_for_empty_caps_and_sharing() {
        let c = caps(HELP, "");
        for binary in ["whisper-server", "piper", "nonsense"] {
            assert_eq!(
                run(json!({"binary": binary}), "/m", None, &c, "/x").unwrap_err(),
                PlanError::Bad(format!(
                    "agent has no parsed capabilities for {binary} (introspection may have failed at boot \u{2014} check agent log)"
                ))
            );
        }
        // llama-server with an empty map (binary missing at boot).
        assert!(matches!(
            run(json!({"binary": "llama-server"}), "/m", None, &caps("", ""), "/x"),
            Err(PlanError::Bad(message)) if message.contains("for llama-server")
        ));
        for profile in [
            json!({"binary": "llama-server", "share_group": "g"}),
            json!({"share_group": "g"}),
            json!({"binary": "llama-server", "share_group": 1}),
        ] {
            assert_eq!(
                run(profile, "/m", None, &c, "/x").unwrap_err(),
                PlanError::Share
            );
        }
        // The shared server itself plans like any llama-server, bound to
        // loopback (v0.9.7 `spawn_service` for `__shared_server` profiles).
        let server = run(
            json!({"binary": "llama-server", "__shared_server": {"key": "k"}}),
            "/m",
            None,
            &c,
            "/x",
        )
        .unwrap();
        assert_eq!(
            server.argv[server.argv.len() - 2..],
            ["--host", "127.0.0.1"]
        );
        let server = run(
            json!({"binary": "llama-server", "bind_host": "::1", "__shared_server": {}}),
            "/m",
            None,
            &c,
            "/x",
        )
        .unwrap();
        assert_eq!(server.argv.last().unwrap(), "::1");
        // An empty group is not sharing, nor is a group on another engine.
        assert!(
            run(
                json!({"binary": "llama-server", "share_group": ""}),
                "/m",
                None,
                &c,
                "/x"
            )
            .is_ok()
        );
        assert!(
            run(
                json!({"binary": "sd-server", "share_group": "g"}),
                "/m",
                None,
                &c,
                "/x"
            )
            .is_ok()
        );
        assert!(matches!(
            run(
                json!({"binary": "llama-server", "extra_flags": [1]}),
                "/m",
                None,
                &c,
                "/x"
            ),
            Err(PlanError::Bad(_))
        ));
    }

    #[test]
    fn refuses_file_writing_llama_extra_flags() {
        let c = caps(
            "-c, --ctx-size N  ctx\n\
             -lf, --log-file, --log-out FNAME  Log to file\n\
             --slot-save-path PATH  path to save slot kv cache\n",
            "",
        );
        // Every audited file-writing flag (long, short, =value, and cap-discovered aliases) is refused.
        for bad in [
            vec!["--log-file", "/tmp/pwn.log"],
            vec!["--log-file=/tmp/pwn.log"],
            vec!["-lf", "/tmp/pwn.log"],
            vec!["-lf=/tmp/pwn.log"],
            vec!["--log-out", "/tmp/pwn.log"],
            vec!["--log-prompts-dir", "/tmp/prompts"],
            vec!["--slot-save-path", "/tmp/slots"],
            vec!["--slot-save-path=/tmp/slots"],
            vec!["--cache-disk", "/tmp/cache"],
            vec!["-cdisk", "/tmp/cache"],
            vec!["-cdisk=/tmp/cache"],
            vec!["--kv-offload-dir", "/tmp/kv"],
            vec!["--lookup-cache-dynamic", "/tmp/dyn.bin"],
            vec!["-lcd", "/tmp/dyn.bin"],
            vec!["--prompt-cache", "/tmp/prompt.bin"],
            vec!["--service-sock", "/tmp/llama.sock"],
            vec!["--logits-output-dir", "/tmp/logits"],
            vec!["--jinja", "--log-file", "/etc/evil"],
        ] {
            let err = run(
                json!({"binary": "llama-server", "extra_flags": bad}),
                "/m",
                None,
                &c,
                "/x",
            )
            .unwrap_err();
            assert!(
                matches!(err, PlanError::Bad(ref msg) if msg.contains("writes files")),
                "expected file-write refusal for {bad:?}, got {err:?}"
            );
        }

        // Read-only path flags and non-writing log/cache flags remain allowed.
        for ok in [
            vec!["--jinja", "--chat-template-file", "/t.jinja"],
            vec!["--mmproj", "/m/mmproj.gguf"],
            vec!["--lora", "/m/a.gguf"],
            vec!["--grammar-file", "/g.gbnf"],
            vec!["--json-schema-file", "/s.json"],
            vec!["--log-disable"],
            vec!["--log-colors", "off"],
            vec!["--cache-ram", "0"],
            vec!["--cache-reuse", "256"],
        ] {
            assert!(
                run(
                    json!({"binary": "llama-server", "extra_flags": ok}),
                    "/m",
                    None,
                    &c,
                    "/x"
                )
                .is_ok(),
                "expected safe flag {ok:?} to be allowed"
            );
        }
    }
}
