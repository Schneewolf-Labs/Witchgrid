use crate::declaration::{self, Declaration, gpu_csv};
use crate::engine::{self, PlanError};
use crate::models::Catalog;
use crate::process::{self, Boot, Group, ProcessCapabilities};
use crate::profile::{Profile, recovery_profile};
use crate::store::{Row, RowKind, Store};
use axum::http::StatusCode;
use rusqlite::params;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::fmt::Display;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom};
use std::net::IpAddr;
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::process::{Child, Stdio};
use std::time::{Duration, Instant};

type Result<T> = std::result::Result<T, ApiError>;

#[derive(Debug)]
pub struct ApiError {
    pub status: StatusCode,
    pub message: String,
    /// False for an unexpected failure: like v0.9.7's `dispatch` catch, the
    /// client gets `{"error":"internal"}` and the detail goes to the log.
    pub exposed: bool,
}

impl ApiError {
    fn new(status: StatusCode, message: impl Display) -> Self {
        Self {
            status,
            message: message.to_string(),
            exposed: true,
        }
    }

    fn bad(message: impl Display) -> Self {
        Self::new(StatusCode::BAD_REQUEST, message)
    }

    fn conflict(message: impl Display) -> Self {
        Self::new(StatusCode::CONFLICT, message)
    }

    pub fn internal(message: impl Display) -> Self {
        Self {
            exposed: false,
            ..Self::new(StatusCode::INTERNAL_SERVER_ERROR, message)
        }
    }
}

impl Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for ApiError {}

impl From<rusqlite::Error> for ApiError {
    fn from(error: rusqlite::Error) -> Self {
        Self::internal(error)
    }
}

#[derive(Deserialize)]
pub struct Start {
    profile_name: Option<String>,
    profile: Option<Profile>,
    port: Option<u16>,
    gpus: Option<Vec<u32>>,
    /// Engine launches only; `local` ignores the request model.
    model: Option<String>,
    /// Kept as Hemlock serializes it for `tensor_split_json`.
    tensor_split: Option<Profile>,
}

pub struct Stop {
    id: String,
    grace_s: Option<f64>,
    pub report: bool,
}

impl Stop {
    /// v0.9.7 `svc.stop`: `id` must be non-null, `grace_s` goes through
    /// `f64()` (numbers, bools and numeric strings), `report` is `== true`.
    pub fn from_value(payload: &Value) -> Result<Self> {
        let fields = match payload {
            Value::Null => return Err(ApiError::bad("id required")),
            Value::Object(fields) => fields,
            _ => return Err(ApiError::internal("stop body is not an object")),
        };
        let id = match fields.get("id") {
            None | Some(Value::Null) => return Err(ApiError::bad("id required")),
            Some(Value::String(id)) => id.clone(),
            // A non-string ID can never match a row; v0.9.7 answers 404.
            Some(other) => other.to_string(),
        };
        let grace_s = match fields.get("grace_s") {
            None | Some(Value::Null) => None,
            Some(Value::Number(n)) => n.as_f64(),
            Some(Value::Bool(b)) => Some(if *b { 1.0 } else { 0.0 }),
            Some(Value::String(text)) => Some(
                strtod_exact(text).ok_or_else(|| ApiError::internal("grace_s is not numeric"))?,
            ),
            Some(_) => return Err(ApiError::internal("grace_s is not numeric")),
        };
        let report = fields.get("report") == Some(&Value::Bool(true));
        Ok(Self {
            id,
            grace_s,
            report,
        })
    }
}

/// Hemlock's `f64(string)`: C `strtod` that must consume the whole
/// string (leading whitespace and hex floats are accepted) to a finite value.
fn strtod_exact(text: &str) -> Option<f64> {
    let c = std::ffi::CString::new(text).ok()?;
    let mut end: *mut libc::c_char = std::ptr::null_mut();
    // SAFETY: `c` is a NUL-terminated buffer that outlives the call; strtod
    // only reads it and stores a pointer into it in `end`.
    let value = unsafe { libc::strtod(c.as_ptr(), &mut end) };
    // SAFETY: strtod sets `end` within `c`'s buffer (or to its start).
    let consumed = unsafe { end.offset_from(c.as_ptr()) } as usize;
    (!text.is_empty() && consumed == text.len() && value.is_finite()).then_some(value)
}

pub struct StopReport {
    id: String,
    /// Absent for a shared-LoRA member that stopped without its server.
    pid: Option<i32>,
    found: bool,
    pub gone: bool,
    killed: bool,
    sigterm_unreceivable: bool,
    waited_s: f64,
    /// Rust-only: why the wait itself failed.
    error: Option<String>,
    /// v0.9.7 `stop_service_report` for shared-LoRA rows.
    role: Option<&'static str>,
    server_stopped: Option<bool>,
    server_id: Option<String>,
}

impl Serialize for StopReport {
    /// v0.9.7 key order: the terminate report, then (member-only fields
    /// set before) `found`, `id`, (fields set after), `role`.
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut map = serializer.serialize_map(None)?;
        if let Some(pid) = self.pid {
            map.serialize_entry("pid", &pid)?;
        }
        map.serialize_entry("gone", &self.gone)?;
        map.serialize_entry("killed", &self.killed)?;
        map.serialize_entry("sigterm_unreceivable", &self.sigterm_unreceivable)?;
        map.serialize_entry("waited_s", &self.waited_s)?;
        if self.server_id.is_none()
            && let Some(stopped) = self.server_stopped
        {
            map.serialize_entry("server_stopped", &stopped)?;
        }
        map.serialize_entry("found", &self.found)?;
        map.serialize_entry("id", &self.id)?;
        if let Some(server_id) = &self.server_id {
            map.serialize_entry("server_stopped", &self.server_stopped.unwrap_or(true))?;
            map.serialize_entry("server_id", server_id)?;
        }
        if let Some(role) = self.role {
            map.serialize_entry("role", role)?;
        }
        if let Some(error) = &self.error {
            map.serialize_entry("error", error)?;
        }
        map.end()
    }
}

/// `profile.pin`, applied by recovery (v0.9.7 `reconcile_services`).
#[derive(Deserialize)]
struct Pin {
    node_id: String,
    port: Option<u16>,
    gpus: Option<Vec<u32>>,
}

struct Launch {
    name: String,
    profile: Value,
    stored_profile: String,
    kind: LaunchKind,
    port: u16,
    gpus: Vec<u32>,
}

enum LaunchKind {
    Local(Declaration),
    Engine {
        plan: engine::Plan,
        model: String,
        tensor_split: Option<String>,
    },
}

/// Outcome of `Supervisor::begin_start`.
pub enum Begun {
    /// Completed under the supervisor (a shared-LoRA join).
    Done(Value),
    /// Launched and unpublished: wait, then `finish_spawn`.
    Pending(Box<PendingSpawn<'static>>),
}

/// A launched, unpublished service between `begin_spawn` and
/// `finish_spawn`. Its readiness wait reads only its own process group.
pub struct PendingSpawn<'a> {
    launch: Launch,
    recovery: Option<Recovery<'a>>,
    managed: Managed,
    pid: i32,
    id: String,
    started_at: String,
    log_path: PathBuf,
    model: String,
    argv: Vec<String>,
    tensor_split: Option<String>,
    failed_status: StatusCode,
    ready: Result<()>,
}

impl PendingSpawn<'_> {
    /// v0.9.7's 2 s spawn check: the leader must stay alive. Needs no
    /// supervisor state, so callers may run it without the supervisor lock.
    pub fn wait(&mut self) {
        let status = self.failed_status;
        let until = Instant::now() + SPAWN_CHECK;
        self.ready = loop {
            match self.managed.group.leader_live() {
                Err(error) => {
                    break Err(ApiError::new(status, format!("spawn failed: {error}")));
                }
                Ok(false) => {
                    let message = died_message(self.pid, &self.log_path);
                    break Err(ApiError::new(StatusCode::BAD_GATEWAY, message));
                }
                Ok(true) if Instant::now() >= until => break Ok(()),
                Ok(true) => std::thread::sleep(Duration::from_millis(20)),
            }
        };
    }
}

struct Recovery<'a> {
    previous: &'a Row,
    restarts: u32,
    prune_previous: bool,
}

struct Managed {
    group: Group,
    child: Option<Child>,
}

pub struct PendingStop {
    report: StopReport,
    managed: Option<Managed>,
    grace: Duration,
    /// The row whose process group this stop terminates (None: a member
    /// that left without stopping its server).
    target: Option<String>,
    /// Stopping a shared server stops every member of this share key.
    members_of: Option<String>,
}

enum Observed {
    Live,
    Lingering,
    Gone,
    Unverified(String),
}

pub struct Supervisor {
    _lock: File,
    db: Store,
    boot: Boot,
    declarations_dir: PathBuf,
    data: PathBuf,
    home: PathBuf,
    node: String,
    port: u16,
    managed: HashMap<String, Managed>,
    stopping: HashSet<String>,
    rollback: Vec<(u16, Managed)>,
    catalog: Catalog,
    /// Shared-LoRA member proxies owned by this agent: member id → port, task.
    proxies: HashMap<String, (u16, tokio::task::JoinHandle<()>)>,
    runtime: Option<tokio::runtime::Handle>,
    proxy_host: IpAddr,
    /// Fixed epoch seconds for the crash-loop clock (tests only); None
    /// reads the system clock.
    clock: Option<i64>,
    /// Running rows this reconcile pass verified gone. Placement ignores
    /// them, as v0.9.7's respawn does: the duplicate-row guard retires them.
    verified_gone: HashSet<String>,
    /// False until the first (boot) reconcile has run: v0.9.7 runs
    /// `finish_stops` on heartbeat ticks only, never at boot.
    ticking: bool,
    /// Native procfs/sysfs roots and command lookup for live inventory.
    roots: witchgrid_agent::inventory::linux::NativeRoots,
    /// Host NVIDIA/AMD GPU counts for mixed-vendor device env routing.
    gpu_topology: engine::GpuTopology,
}

const MAX_RAPID_RESTARTS: u32 = 5;
const STABLE_SECONDS: i64 = 120;
const KILL_WAIT: Duration = Duration::from_secs(2);
/// v0.9.7 `STOP_GRACE_SECONDS`: the watchdog leaves a stopped row alone
/// this long before escalating.
const STOP_ESCALATE_AFTER_SECONDS: i64 = 15;
const SPAWN_CHECK: Duration = Duration::from_secs(2);
/// v0.9.7's create answer for a profile object without `binary`.
pub(crate) const MISSING_BINARY_FIELD: &str =
    "[agent.hml:2230] Object has no field 'binary' (use ?. for optional access)";

impl Supervisor {
    pub fn open(
        capabilities: ProcessCapabilities,
        data: PathBuf,
        declarations_dir: PathBuf,
        home: PathBuf,
        node: String,
        port: u16,
    ) -> Result<Self> {
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(data.join("agent.lock"))
            .map_err(ApiError::internal)?;
        lock.try_lock().map_err(|error| {
            ApiError::conflict(format!("another agent owns this state directory: {error}"))
        })?;
        let db_path = data.join("witchgrid-agent.db");
        let holders = process::open_file_holders(&db_path).map_err(ApiError::internal)?;
        if !holders.is_empty() {
            return Err(ApiError::conflict(format!(
                "another agent holds {} open (pid {:?}); refusing to become a second writer",
                db_path.display(),
                holders
            )));
        }
        let db = Store::open(&db_path)?;
        db.record_node_id(&node)?;
        Ok(Self {
            _lock: lock,
            db,
            boot: capabilities.into_boot(),
            declarations_dir,
            data,
            home,
            node,
            port,
            managed: HashMap::new(),
            stopping: HashSet::new(),
            rollback: Vec::new(),
            catalog: Catalog::default(),
            proxies: HashMap::new(),
            runtime: tokio::runtime::Handle::try_current().ok(),
            proxy_host: IpAddr::from([127, 0, 0, 1]),
            clock: None,
            verified_gone: HashSet::new(),
            ticking: false,
            roots: witchgrid_agent::inventory::linux::NativeRoots::production(),
            gpu_topology: engine::GpuTopology::default(),
        })
    }

    /// Record the host's NVIDIA/AMD GPU counts probed at boot so mixed-vendor
    /// and AMD-only nodes set `ROCR_VISIBLE_DEVICES`/`HIP_VISIBLE_DEVICES`
    /// with vendor-local indices while masking the unused runtime.
    pub fn set_gpu_topology(&mut self, topology: engine::GpuTopology) {
        self.gpu_topology = topology;
    }

    /// Shared-LoRA member proxies bind the same address as the agent API:
    /// `WITCHGRID_AGENT_HOST` (default `0.0.0.0`, as v0.9.7's member ports
    /// always bind), not loopback; each member port serves at most 256
    /// connections at once (`lora_proxy::MAX_CONNECTIONS`, C11/C49). Only
    /// the internal shared llama-server stays on loopback. Boot calls this
    /// with the configured host; the `127.0.0.1` from `new` only remains in
    /// supervisors that never boot (unit tests).
    pub fn set_proxy_host(&mut self, host: IpAddr) {
        self.proxy_host = host;
    }

    pub fn settings(&self, enabled: Option<bool>) -> Result<Value> {
        if let Some(enabled) = enabled {
            self.db.set_auto_restart(enabled)?;
        }
        Ok(json!({ "auto_restart": self.db.auto_restart()? }))
    }

    pub fn service_log(&self, id: &str) -> Result<Vec<u8>> {
        if id.is_empty() {
            return Err(ApiError::bad("id required"));
        }
        let path = self
            .db
            .service_log_path(id)
            .map_err(|_| ApiError::internal("internal"))?
            .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "no such service"))?;
        Ok(read_log_tail(&path).unwrap_or_default())
    }

    /// `GET /local-services`, in the release's key and directory order.
    pub fn declarations_listing(&self) -> declaration::Loaded {
        declaration::list(&self.declarations_dir, &self.home)
    }

    pub fn declarations(&self) -> Value {
        serde_json::to_value(self.declarations_listing()).expect("declarations serialize")
    }

    pub fn registration(&self) -> Result<Value> {
        // Missing measurements must stay absent. The catalog and runtime are
        // measured at boot (and on rescans), so they are always sent, as in
        // v0.9.7; an empty catalog is a real observation of no models.
        Ok(json!({
            "node_id": self.node,
            "agent_version": witchgrid_agent::agent_version(),
            "auto_restart": self.db.auto_restart()?,
            "local_services": self.declarations()["services"].take(),
            "models": self.catalog.models(),
            "runtime": self.catalog.runtime(),
        }))
    }

    /// Install the boot catalog: engine probes plus the first model scan.
    pub fn boot_catalog(
        &mut self,
        caps: witchgrid_agent::capabilities::Capabilities,
        canonical: String,
        env_extra: Vec<String>,
    ) -> Result<()> {
        self.catalog = Catalog::boot(&self.db, caps, canonical, env_extra)?;
        Ok(())
    }

    /// The agent's HOME (engine install roots live under it).
    pub fn home(&self) -> &std::path::Path {
        &self.home
    }

    pub fn catalog(&mut self) -> (&mut Catalog, &Store) {
        (&mut self.catalog, &self.db)
    }

    /// `GET /capabilities`: engines by wire name, plus declared local
    /// services keyed by name with their public views.
    pub fn capabilities(&self) -> Box<serde_json::value::RawValue> {
        let local = declaration::capabilities(&self.declarations_dir, &self.home);
        self.catalog.capabilities(&local)
    }

    fn declaration(&self, profile: &Value) -> Result<Declaration> {
        if profile["binary"] != "local" {
            return Err(ApiError::bad(
                "unsupported engine; only binary 'local' is implemented",
            ));
        }
        declaration::find(
            &self.declarations_dir,
            &self.home,
            &profile["local_service"],
        )
        .map_err(|error| ApiError::new(StatusCode::FORBIDDEN, error))
    }

    fn pin(&self, profile: &Value) -> Result<Option<Pin>> {
        if profile["pin"].is_null() {
            return Ok(None);
        }
        let pin: Pin = serde_json::from_value(profile["pin"].clone()).map_err(ApiError::bad)?;
        if pin.node_id != self.node {
            return Err(ApiError::conflict("profile pin names a different node"));
        }
        Ok(Some(pin))
    }

    /// `POST /services` with the readiness wait inline (tests, and any
    /// caller that holds the supervisor for the whole start). Its only
    /// callers are in `supervisor_tests.rs`, which is Linux-only, hence the
    /// same gate as that module (and as `stop` below).
    #[cfg(all(test, target_os = "linux"))]
    pub fn start(&mut self, payload: Start) -> Result<Value> {
        match self.begin_start(payload)? {
            Begun::Done(value) => Ok(value),
            Begun::Pending(mut pending) => {
                pending.wait();
                self.finish_spawn(*pending)
            }
        }
    }

    /// Everything of a start up to and including the launch. A
    /// `Begun::Pending` launch has not been published; the caller runs
    /// `PendingSpawn::wait` (which needs no supervisor) and then
    /// `finish_spawn`. See `main.rs` `start` for the lock invariant.
    pub fn begin_start(&mut self, payload: Start) -> Result<Begun> {
        // v0.9.7 `make_handlers.create`: a missing or null profile is the
        // same 400 as a missing model.
        let Some(profile) = payload.profile else {
            return Err(ApiError::bad(
                "profile+model required (CP must inline profile object since v0.7)",
            ));
        };
        let local = profile.value["binary"] == "local";
        let declaration = if local {
            Some(self.declaration(&profile.value)?)
        } else {
            // v0.9.7 `make_handlers.create`, before any placement checks.
            if payload.model.is_none() {
                return Err(ApiError::bad(
                    "profile+model required (CP must inline profile object since v0.7)",
                ));
            }
            None
        };
        // v0.9.7 create trusts the resolved placement: request port, then
        // the profile default, then the declaration; GPUs as requested.
        // `profile.pin` only steers CP placement and agent recovery.
        let port = match (payload.port, &declaration) {
            (Some(port), _) => port,
            (None, _) if !profile.value["default_port"].is_null() => {
                serde_json::from_value(profile.value["default_port"].clone())
                    .map_err(ApiError::bad)?
            }
            (None, Some(declaration)) => declaration.port,
            (None, None) => {
                return Err(ApiError::bad("port required (profile has no default_port)"));
            }
        };
        let name = payload
            .profile_name
            .unwrap_or_else(|| "<unnamed>".to_owned());
        let gpus = payload.gpus.unwrap_or_default();
        if declaration.is_none() {
            // The release refuses a reserved port first; Rust also refuses an
            // occupied one before starting or resizing any server.
            self.check_placement(port, None)?;
            // v0.9.7 then reads `profile.binary` (services.hml:2230); an
            // object without the field throws this runtime error, which the
            // create handler answers with 400. A present null goes on to the
            // empty-capabilities refusal.
            if profile
                .value
                .as_object()
                .is_some_and(|object| !object.contains_key("binary"))
            {
                return Err(ApiError::bad(MISSING_BINARY_FIELD));
            }
        }
        if declaration.is_none() && crate::lora_share::is_sharing_profile(&profile.value) {
            let model = payload.model.expect("checked above");
            let tensor_split = payload.tensor_split.map(|split| split.stored);
            return self
                .join_shared(&name, profile, model, port, gpus, tensor_split)
                .map(Begun::Done);
        }
        let kind = match declaration {
            Some(declaration) => LaunchKind::Local(declaration),
            None => {
                let model = payload.model.expect("checked above");
                let tensor_split = payload.tensor_split.map(|split| split.stored);
                self.engine_kind(&profile.value, &profile.stored, model, port, tensor_split)?
            }
        };
        // v0.9.7 binds `__version` as the profile_version column; an object
        // or array fails that bind with this 400 after it has spawned and
        // leaves the unpublished process running. Same answer, before launch.
        if let Some(kind) = match &profile.value["__version"] {
            Value::Object(_) => Some("object"),
            Value::Array(_) => Some("array"),
            _ => None,
        } {
            return Err(ApiError::bad(format!("Cannot bind value of type: {kind}")));
        }
        let launch = Launch {
            name,
            profile: profile.value,
            stored_profile: profile.stored,
            kind,
            port,
            gpus,
        };
        self.begin_spawn(launch, None)
            .map(|pending| Begun::Pending(Box::new(pending)))
    }

    /// Plan a llama/sd launch against the boot capability maps.
    fn engine_kind(
        &self,
        profile: &Value,
        stored_profile: &str,
        model: String,
        port: u16,
        tensor_split: Option<String>,
    ) -> Result<LaunchKind> {
        let request = engine::Request {
            profile,
            stored_profile,
            model: &model,
            port,
            tensor_split: tensor_split.as_deref(),
        };
        let home = self.home.to_string_lossy();
        let plan =
            engine::plan(&request, self.catalog.caps(), &home).map_err(|error| match error {
                PlanError::Bad(message) => ApiError::bad(message),
                PlanError::Share => ApiError::conflict(engine::SHARE_REFUSAL),
            })?;
        Ok(LaunchKind::Engine {
            plan,
            model,
            tensor_split,
        })
    }

    fn observe(&mut self, row: &Row, kind: RowKind, profile: &Value) -> Result<Observed> {
        if kind == RowKind::Member {
            // Members are proxies inside the agent; their pid is ours.
            return Ok(Observed::Unverified(
                "shared-LoRA members have no process of their own".to_owned(),
            ));
        }
        // The stop worker exclusively owns the verified pidfd and child.
        // Keep the port reserved without recapturing a numeric PID.
        if self.stopping.contains(&row.id) {
            return Ok(Observed::Lingering);
        }
        if let Some(managed) = self.managed.get_mut(&row.id) {
            if managed.group.pid != row.pid {
                return Ok(Observed::Unverified(
                    "stored PID changed during ownership".to_owned(),
                ));
            }
            let observed = observe_group(managed).unwrap_or_else(unverified);
            if matches!(observed, Observed::Gone) {
                self.managed.remove(&row.id);
            }
            return Ok(observed);
        }

        // A missing leader with remaining group members is ambiguous across
        // handoff until Rust has a pidfd for that exact group.
        let capture = match Group::capture(row.pid) {
            Ok(group) => group,
            Err(error) => {
                return Ok(if process::number_available(row.pid).unwrap_or(false) {
                    Observed::Gone
                } else {
                    unverified(error)
                });
            }
        };

        if let Some((boot, pid, ticks)) = self.db.identity(&row.id)? {
            if (boot.as_str(), pid, ticks) != (self.boot.id.as_str(), row.pid, capture.ticks) {
                return Ok(Observed::Unverified(
                    "boot ID or process start identity differs from the recorded service"
                        .to_owned(),
                ));
            }
        } else {
            if process::number_available(row.pid).unwrap_or(false) {
                return Ok(Observed::Gone);
            }
            let verified = self.verify_launch(row, kind, profile, &capture, true);
            if let Err(error) = verified {
                return Ok(unverified(error));
            }
            Store::save_identity(&self.db.0, &row.id, &self.boot.id, row.pid, capture.ticks)?;
        }

        let mut managed = Managed {
            group: capture,
            child: None,
        };
        let observed = observe_group(&mut managed).unwrap_or_else(unverified);
        if !matches!(observed, Observed::Gone) {
            self.managed.insert(row.id.clone(), managed);
        }
        Ok(observed)
    }

    /// The launch evidence a process must match before Rust records its
    /// identity: UID, executable and argv, environment, working directory and
    /// a group-owned listener on the row's port (plus, for a handoff, a start
    /// time matching `started_at`). Boot orphan adoption skips the time.
    fn verify_launch(
        &self,
        row: &Row,
        kind: RowKind,
        profile: &Value,
        capture: &Group,
        check_start: bool,
    ) -> Result<()> {
        let argv: Vec<String> = serde_json::from_str(&row.argv).map_err(ApiError::bad)?;
        let gpus = row.placement_gpus().map_err(ApiError::bad)?;
        let (hides_gpus, cwd, program, mut env) = match kind {
            RowKind::Local => {
                let decl = self.declaration(profile)?;
                let program = PathBuf::from(argv.first().cloned().unwrap_or_default());
                let port = vec![("PORT", row.port.to_string())];
                (decl.hides_gpus(), decl.cwd, program, port)
            }
            RowKind::Member => {
                return Err(ApiError::conflict(
                    "shared-LoRA members have no process of their own",
                ));
            }
            RowKind::Engine => {
                // The release spawns engines in its own working
                // directory, so a handoff peer shares the agent's.
                let cwd = std::env::current_dir().map_err(ApiError::conflict)?;
                let program = argv
                    .first()
                    .and_then(|program| engine::resolve_program(program))
                    .ok_or_else(|| ApiError::conflict("legacy engine binary cannot be resolved"))?;
                let mut env = Vec::new();
                if profile["binary"] == "sd-server" {
                    let library = argv[0]
                        .rfind('/')
                        .map_or_else(|| ".".to_owned(), |slash| argv[0][..slash].to_owned());
                    env.push(("LD_LIBRARY_PATH", library));
                } else if profile["binary"] == "sabrewing" {
                    env.push(("COLI_ALLOW_INSECURE_BIND", "1".to_owned()));
                    if gpus.is_empty() && cpu_only(profile) {
                        env.push(("NOCUDA", "1".to_owned()));
                        env.push(("INK2_NOCUDA", "1".to_owned()));
                    }
                }
                (false, cwd, program, env)
            }
        };
        if kind == RowKind::Engine {
            env.extend(engine::gpu_env_overrides(
                &gpus,
                cpu_only(profile),
                self.gpu_topology,
            ));
        } else if !gpus.is_empty() {
            env.push(("CUDA_VISIBLE_DEVICES", gpu_csv(&gpus)));
        } else if cpu_only(profile) || hides_gpus {
            env.push(("CUDA_VISIBLE_DEVICES", String::new()));
        }
        let env: Vec<(&str, &str)> = env.iter().map(|(k, v)| (*k, v.as_str())).collect();
        if check_start {
            let timestamp = row
                .started_epoch
                .ok_or_else(|| ApiError::bad("legacy started_at is missing or malformed"))?;
            capture
                .validate_legacy(&self.boot, timestamp, &program, &argv, row.port, &env)
                .map_err(ApiError::conflict)?;
        } else {
            capture
                .validate_launch(&self.boot, &program, &argv, row.port, &env)
                .map_err(ApiError::conflict)?;
        }
        if !capture.cwd_matches(&cwd).map_err(ApiError::conflict)? {
            return Err(ApiError::conflict(
                "legacy leader working directory differs from the launch",
            ));
        }
        capture.signal(0).map_err(ApiError::conflict)?;
        Ok(())
    }

    pub fn list(&mut self) -> Result<Value> {
        let mut services = Vec::new();
        for row in self.db.rows()? {
            let Some((kind, profile)) = row.supported_profile() else {
                continue;
            };
            let binary = &profile["binary"];
            let entry = if kind == RowKind::Member {
                // v0.9.7 `list_services`: a member is never "stopping"; it is
                // up when its proxy is this agent's and its server is up.
                if row.state == "stopped" {
                    continue;
                }
                let view = self.shared_view(&row)?;
                let alive = i64::from(row.pid) == i64::from(std::process::id())
                    && view["server_alive"] == true;
                let binary = if binary.is_null() {
                    json!("llama-server")
                } else {
                    binary.clone()
                };
                let mut value = row.public(&row.state, alive, &binary);
                value["shared"] = view;
                services.push(value);
                continue;
            } else if row.state == "failed" {
                Some(row.public("failed", false, binary))
            } else {
                match (row.state.as_str(), self.observe(&row, kind, &profile)?) {
                    ("stopped", Observed::Gone) => {
                        self.db.forget_identity(&row.id)?;
                        None
                    }
                    ("stopped", Observed::Unverified(reason)) => {
                        // Legacy completed stops can leave stale PID numbers
                        // behind. Leave their rows alone and withhold liveness.
                        if self.db.identity(&row.id)?.is_some() {
                            let mut value = row.public("stopping", false, binary);
                            value["identity_error"] = json!(reason);
                            Some(value)
                        } else {
                            None
                        }
                    }
                    ("stopped", _) => Some(row.public("stopping", false, binary)),
                    (_, Observed::Unverified(reason)) => {
                        let mut value = row.public("running", false, binary);
                        value["identity_error"] = json!(reason);
                        Some(value)
                    }
                    (_, observed) => {
                        let alive = matches!(observed, Observed::Live);
                        Some(row.public("running", alive, binary))
                    }
                }
            };
            if let Some(mut value) = entry {
                if row.shared.is_some() {
                    value["shared"] = self.shared_view(&row)?;
                }
                services.push(value);
            }
        }
        Ok(json!(services))
    }

    /// Refuse a port the agent or another of its groups holds. Like v0.9.7,
    /// one profile may run several instances on distinct ports.
    fn check_placement(&mut self, port: u16, previous: Option<&Row>) -> Result<()> {
        if port < 1024 {
            return Err(ApiError::bad("service port must be in 1024–65535"));
        }
        if port == self.port {
            return Err(ApiError::conflict(format!(
                "port {port} is reserved by the agent itself"
            )));
        }
        if self.rollback.iter().any(|(held, _)| *held == port) {
            return Err(ApiError::conflict(
                "port belongs to a launch awaiting rollback",
            ));
        }
        for row in self.db.rows()? {
            if previous.is_some_and(|old| old.id == row.id) || self.verified_gone.contains(&row.id)
            {
                continue;
            }
            if row.state == "running" && row.port == port {
                return Err(ApiError::conflict("port already has a running row"));
            }
            if row.port == port
                && row.state == "stopped"
                && let Some((kind, profile)) = row.supported_profile()
                && kind != RowKind::Member
                && matches!(
                    self.observe(&row, kind, &profile)?,
                    Observed::Live | Observed::Lingering
                )
            {
                return Err(ApiError::conflict(
                    "port is still held by a stopping service",
                ));
            }
        }
        if process::port_has_listener(port).map_err(ApiError::internal)? {
            return Err(ApiError::conflict("port already has a TCP listener"));
        }
        Ok(())
    }

    /// Launch, readiness check and publication back to back, holding the
    /// supervisor throughout (watchdog recovery and shared servers).
    fn spawn(&mut self, launch: Launch, recovery: Option<Recovery<'_>>) -> Result<Value> {
        let mut pending = self.begin_spawn(launch, recovery)?;
        pending.wait();
        self.finish_spawn(pending)
    }

    /// Start a launch and return it unpublished.
    fn begin_spawn<'a>(
        &mut self,
        launch: Launch,
        recovery: Option<Recovery<'a>>,
    ) -> Result<PendingSpawn<'a>> {
        let local = matches!(launch.kind, LaunchKind::Local(_));
        self.check_placement(launch.port, recovery.as_ref().map(|r| r.previous))?;
        let cpu = cpu_only(&launch.profile);
        let (mut command, argv, model, tensor_split) = match &launch.kind {
            LaunchKind::Local(declaration) => {
                let (command, argv) = declaration.command(launch.port, &launch.gpus, cpu);
                (command, argv, format!("local:{}", declaration.name), None)
            }
            LaunchKind::Engine {
                plan,
                model,
                tensor_split,
            } => (
                engine::command_with_topology(plan, &launch.gpus, cpu, self.gpu_topology),
                plan.argv.clone(),
                model.clone(),
                tensor_split.clone(),
            ),
        };
        let (id, started_at): (String, String) =
            self.db
                .0
                .query_row("select hex(randomblob(16)), datetime('now')", [], |row| {
                    Ok((row.get(0)?, row.get(1)?))
                })?;
        let log_path = self.data.join(format!("witchgrid-{id}.log"));
        let log = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&log_path)
            .map_err(ApiError::internal)?;
        command
            .stdin(Stdio::null())
            .stdout(log.try_clone().map_err(ApiError::internal)?)
            .stderr(log);
        // v0.9.7 reports an engine posix_spawn failure as a plain 400.
        let failed_status = if local {
            StatusCode::BAD_GATEWAY
        } else {
            StatusCode::BAD_REQUEST
        };
        let spawn_failed =
            |error: io::Error| ApiError::new(failed_status, format!("spawn failed: {error}"));
        let child = process::spawn(&mut command).map_err(spawn_failed)?;
        let pid = child.id() as i32;
        // Every error between here and `Managed` owning the child aborts
        // the whole launched group (see `abort_owned_launch`).
        let group =
            match launch_fault(LaunchStep::Capture, pid).map_or_else(|| Group::capture(pid), Err) {
                Ok(group) => group,
                Err(error) => {
                    process::abort_owned_launch(child);
                    return Err(spawn_failed(error));
                }
            };
        if let Err(error) =
            launch_fault(LaunchStep::Probe, pid).map_or_else(|| group.signal(0), Err)
        {
            process::abort_owned_launch(child);
            return Err(spawn_failed(error));
        }
        let managed = Managed {
            group,
            child: Some(child),
        };
        Ok(PendingSpawn {
            launch,
            recovery,
            managed,
            pid,
            id,
            started_at,
            log_path,
            model,
            argv,
            tensor_split,
            failed_status,
            ready: Ok(()),
        })
    }

    /// Publish a launched service whose readiness wait has run, or roll it
    /// back when the wait (or publication) failed.
    pub fn finish_spawn(&mut self, pending: PendingSpawn<'_>) -> Result<Value> {
        let PendingSpawn {
            launch,
            recovery,
            mut managed,
            pid,
            id,
            started_at,
            log_path,
            model,
            argv,
            tensor_split,
            failed_status: _,
            ready,
        } = pending;
        let result = (|| {
            ready?;
            let log = log_path
                .to_str()
                .ok_or_else(|| ApiError::bad("log path must be UTF-8"))?;
            let version = crate::store::version_param(&launch.profile["__version"]);
            let echoed = crate::store::version_echo(&launch.profile["__version"]);
            let gpus = (!launch.gpus.is_empty()).then(|| json!(launch.gpus).to_string());
            let restarts = recovery.as_ref().map_or(0, |r| r.restarts);
            // v0.9.7 `finish_spawn` marks a shared-LoRA server's row.
            let (share_key, share_role) =
                if crate::lora_share::is_shared_server_profile(&launch.profile) {
                    let key = crate::lora_share::concat(&launch.profile["__shared_server"]["key"]);
                    (Some(key), Some("server"))
                } else {
                    (None, None)
                };
            // v0.9.7 answers a failed publication with its SQL error as a
            // 400; unlike it, Rust then kills the unpublished group below.
            let publish =
                |error: rusqlite::Error| ApiError::bad(format!("SQL execution error: {error}"));
            let published = (|| {
                let tx = self.db.0.transaction()?;
                tx.execute("insert into services (id, profile, model_path, pid, port, log_path, args_json, started_at,
                    profile_version, profile_json, gpus_json, tensor_split_json, restart_count, state, share_key, share_role)
                    values (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 'running', ?, ?)",
                    params![id, launch.name, model, pid, launch.port, log, json!(argv).to_string(), started_at,
                        version, launch.stored_profile, gpus, tensor_split, restarts, share_key, share_role])?;
                Store::save_identity(&tx, &id, &self.boot.id, pid, managed.group.ticks)?;
                if let Some(recovery) = recovery {
                    let row = recovery.previous;
                    let retire = if recovery.prune_previous {
                        "delete from services where id = ? and state = 'running'"
                    } else {
                        "update services set state = 'dead' where id = ? and state = 'running'"
                    };
                    tx.execute(retire, [&row.id])?;
                    tx.execute(
                        "delete from rust_local_identity where service_id = ?",
                        [&row.id],
                    )?;
                }
                tx.commit()
            })();
            published.map_err(publish)?;
            Ok(
                json!({ "id": id, "profile": launch.name, "model_path": model, "pid": pid, "port": launch.port,
                "log_path": log, "started_at": started_at, "profile_version": echoed }),
            )
        })();
        if result.is_ok() {
            self.managed.insert(id, managed);
        } else if !force_gone(&mut managed).unwrap_or(false) {
            self.rollback.push((launch.port, managed));
        }
        result
    }

    pub fn begin_stop(&mut self, payload: Stop) -> Result<PendingStop> {
        let requested = payload.grace_s.unwrap_or(-1.0);
        // v0.9.7 treats negative grace as the default. Validate before
        // recording intent. Decided: a grace no Duration can hold (v0.9.7
        // waits on it without end) is refused instead.
        let grace = if requested.is_finite() && requested < 0.0 {
            Duration::from_secs(10)
        } else {
            Duration::try_from_secs_f64(requested)
                .map_err(|_| ApiError::bad("grace_s must be a finite, representable duration"))?
        };
        if self.stopping.contains(&payload.id) {
            return Err(ApiError::new(StatusCode::NOT_FOUND, "not found"));
        }
        // v0.9.7 `stop_service_report` only looks at running rows: a
        // repeat stop of a lingering ("stopping") row is 404, and the
        // watchdog owns its escalation (`escalate_stopped`).
        let missing = || ApiError::new(StatusCode::NOT_FOUND, "not found");
        let row = self
            .db
            .rows()?
            .into_iter()
            .find(|row| row.id == payload.id && row.state == "running")
            .ok_or_else(missing)?;
        match row.shared.as_deref() {
            Some("member") => return self.stop_member(row, grace),
            Some("server") => {
                let key = row.share_key.clone();
                let mut stop = self.begin_stop_row(row, grace)?;
                stop.report.role = Some("server");
                stop.members_of = key;
                return Ok(stop);
            }
            _ => {}
        }
        self.begin_stop_row(row, grace)
    }

    /// Record stop intent for one process-backed row and take its group.
    fn begin_stop_row(&mut self, row: Row, grace: Duration) -> Result<PendingStop> {
        let (kind, profile) = row
            .supported_profile()
            .ok_or_else(|| ApiError::bad("unsupported stored engine or profile"))?;
        let observed = self.observe(&row, kind, &profile)?;
        if let Observed::Unverified(reason) = observed {
            return Err(ApiError::conflict(format!(
                "refusing to signal an unverified group: {reason}"
            )));
        }
        self.db.stop_intent(&row.id)?;
        self.stopping.insert(row.id.clone());
        let managed = self.managed.remove(&row.id);
        let report = StopReport {
            id: row.id.clone(),
            pid: Some(row.pid),
            found: true,
            gone: true,
            killed: false,
            sigterm_unreceivable: false,
            waited_s: 0.0,
            error: None,
            role: None,
            server_stopped: None,
            server_id: None,
        };
        Ok(PendingStop {
            report,
            managed,
            grace,
            target: Some(row.id),
            members_of: None,
        })
    }

    pub fn finish_stop(&mut self, stop: PendingStop) -> Result<StopReport> {
        let report = stop.report;
        if let Some(target) = stop.target {
            self.stopping.remove(&target);
            if report.gone {
                self.db.forget_identity(&target)?;
            } else if let Some(managed) = stop.managed {
                // Retain the same group for the watchdog's escalation.
                self.managed.insert(target, managed);
            }
        }
        if let Some(key) = stop.members_of {
            self.stop_members_of(&key)?;
        }
        Ok(report)
    }

    #[cfg(all(test, target_os = "linux"))]
    fn stop(&mut self, payload: Stop) -> Result<StopReport> {
        let mut stop = self.begin_stop(payload)?;
        stop.terminate();
        self.finish_stop(stop)
    }
}

impl PendingStop {
    pub fn terminate(&mut self) {
        let report = &mut self.report;
        if let Some(managed) = &mut self.managed {
            report.sigterm_unreceivable = managed
                .group
                .leader_ignores_or_blocks_term()
                .unwrap_or(false);
            let start = Instant::now();
            let outcome = (|| {
                managed.group.signal(libc::SIGTERM)?;
                if process::wait_gone(&managed.group, &mut managed.child, self.grace)? {
                    return Ok(true);
                }
                report.killed = managed.group.signal(libc::SIGKILL)?;
                process::wait_gone(&managed.group, &mut managed.child, KILL_WAIT)
            })();
            report.waited_s = start.elapsed().as_secs_f64();
            match outcome {
                Ok(gone) => report.gone = gone,
                Err(error) => {
                    report.gone = false;
                    report.error = Some(error.to_string());
                }
            }
        }
    }
}

/// A running row whose process is gone, classified in reconcile's first
/// phase (v0.9.7 `reconcile_services_locked` phase 1).
struct DeadRow {
    row: Row,
    /// None: a row without stored profile metadata to respawn from.
    supported: Option<(RowKind, Value)>,
}

impl Supervisor {
    /// v0.9.7 `reconcile_services`, the boot and per-tick supervisor pass.
    ///
    /// Phase 1 classifies running rows without writing; phase 2 retires
    /// duplicates (a port already served by a live row, or respawned this
    /// tick), parks crash loops, respawns, and finally prunes history.
    /// Rows Rust cannot supervise (whisper/piper and other unknown
    /// profiles) are left as they are and keep their port reserved.
    pub fn reconcile(&mut self) -> Result<()> {
        // Every tick runs under the supervisor: signal without waiting for
        // KILL_WAIT, or a group that cannot empty (a member in D state)
        // would hold it for ~2 s per tick. A group still present keeps its
        // port reserved and is re-checked next tick.
        self.rollback
            .retain_mut(|(_, managed)| !kill_now(managed).unwrap_or(false));
        let auto_restart = self.db.auto_restart()?;
        let escalate = std::mem::replace(&mut self.ticking, true);
        let mut rows = self.db.rows()?;
        rows.sort_by_key(|row| row.rowid);
        let mut live_ports = HashSet::new();
        let mut dead = Vec::new();
        for row in rows {
            if row.shared.as_deref() == Some("member") {
                continue;
            }
            let Some((kind, profile)) = row.supported_profile() else {
                if row.state == "running" {
                    if row.profile.is_none() && self.legacy_gone(&row) {
                        dead.push(DeadRow {
                            row,
                            supported: None,
                        });
                    } else {
                        live_ports.insert(row.port);
                    }
                }
                continue;
            };
            if row.state == "stopped" {
                self.escalate_stopped(&row, kind, &profile, escalate)?;
                continue;
            }
            if row.state != "running" {
                continue;
            }
            match self.observe(&row, kind, &profile)? {
                Observed::Live | Observed::Unverified(_) => {
                    live_ports.insert(row.port);
                    continue;
                }
                Observed::Lingering => {
                    let Some(managed) = self.managed.get_mut(&row.id) else {
                        live_ports.insert(row.port);
                        continue;
                    };
                    // Not waited for (see the rollback pass above): the
                    // port stays reserved until a tick sees the group empty,
                    // and that tick handles the row as dead.
                    if !kill_now(managed).unwrap_or(false) {
                        live_ports.insert(row.port);
                        continue;
                    }
                    self.managed.remove(&row.id);
                }
                Observed::Gone => {}
            }
            dead.push(DeadRow {
                row,
                supported: Some((kind, profile)),
            });
        }

        self.verified_gone = dead.iter().map(|dead| dead.row.id.clone()).collect();
        let result = self.reconcile_dead(dead, auto_restart, &live_ports);
        self.verified_gone.clear();
        result?;
        // v0.9.7 `reconcile_services`: with the watchdog on, members are
        // re-checked each tick; with it off, a plain reap drops members
        // whose proxy is not this process's.
        if auto_restart {
            self.ensure_member_proxies()?;
        } else {
            self.reap_foreign_members()?;
        }
        self.prune_history()?;
        Ok(())
    }

    /// v0.9.7 `finish_stops`: SIGKILL a stopped row's group that is still
    /// present 15 s to 1 h after `stopped_at`, and reap leaders that exited
    /// after the HTTP wait. Only groups this agent verified (an owned pidfd
    /// or a matching boot + start-time identity) are signaled; v0.9.7's
    /// bare-PGID fallback for unverified rows is not ported.
    fn escalate_stopped(
        &mut self,
        row: &Row,
        kind: RowKind,
        profile: &Value,
        escalate: bool,
    ) -> Result<()> {
        if self.stopping.contains(&row.id)
            || (!self.managed.contains_key(&row.id) && self.db.identity(&row.id)?.is_none())
        {
            return Ok(());
        }
        let since = self.db.stopped_since(&row.id)?;
        let due = escalate
            && since.is_some_and(|since| {
                (STOP_ESCALATE_AFTER_SECONDS..=crate::orphans::STOP_ESCALATE_WINDOW_SECONDS)
                    .contains(&since)
            });
        match self.observe(row, kind, profile)? {
            Observed::Gone => self.db.forget_identity(&row.id)?,
            Observed::Live | Observed::Lingering if due => {
                let Some(managed) = self.managed.get_mut(&row.id) else {
                    return Ok(());
                };
                // v0.9.7 `finish_stops` wording per kind (Rust signals the
                // verified group in both cases).
                let since = since.unwrap_or_default();
                if matches!(kind, RowKind::Local) {
                    eprintln!(
                        "[watchdog] local service {} (pgid {}) still running {since}s after SIGTERM; \
                         sending SIGKILL to the group",
                        row.id, row.pid
                    );
                } else {
                    eprintln!(
                        "[watchdog] service {} (pid {}) ignored SIGTERM for {since}s; sending SIGKILL",
                        row.id, row.pid
                    );
                }
                // Like v0.9.7, signal without waiting: this runs under the
                // supervisor on every tick, and a group that cannot empty
                // (a member in D state) would hold it for KILL_WAIT each
                // time. A group that does exit is observed gone next tick.
                if kill_now(managed).unwrap_or(false) {
                    self.managed.remove(&row.id);
                    self.db.forget_identity(&row.id)?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// Reconcile phase 2 (writes only, no longer scanning the table).
    fn reconcile_dead(
        &mut self,
        dead: Vec<DeadRow>,
        auto_restart: bool,
        live_ports: &HashSet<u16>,
    ) -> Result<()> {
        let mut handled_ports = HashSet::new();
        for DeadRow { row, supported } in dead {
            if !auto_restart {
                // v0.9.7 `reap_zombie_services`. The identity record stays
                // until `prune_history` deletes the row (as before this pass).
                self.db.mark(&row.id, "dead")?;
                continue;
            }
            // Duplicate-row guard: never stack a second server on a port a
            // live row serves or that was respawned this tick.
            if live_ports.contains(&row.port) || handled_ports.contains(&row.port) {
                self.retire(&row.id)?;
                continue;
            }
            let Some((kind, profile)) = supported else {
                self.retire(&row.id)?;
                eprintln!(
                    "[watchdog] {} down but no profile metadata to respawn \u{2014} marked dead",
                    row.name
                );
                continue;
            };
            let uptime = row.started_epoch.map(|started| self.now() - started);
            let Some(next) = next_attempt(uptime, row.restarts) else {
                self.db.mark(&row.id, "failed")?;
                eprintln!(
                    "[watchdog] {} crash-looping ({} rapid restarts) \u{2014} parked in 'failed'. \
                     Fix the underlying cause and re-spawn it manually.",
                    row.name, row.restarts
                );
                continue;
            };
            match self.respawn(&row, kind, profile, next) {
                Ok(pid) => {
                    handled_ports.insert(row.port);
                    // v0.9.7 prints the old row's port, even when a pin moved it.
                    eprintln!(
                        "[watchdog] restarted {} on port {} (pid {pid}, attempt {next})",
                        row.name, row.port
                    );
                }
                Err(error) => {
                    eprintln!(
                        "[watchdog] failed to restart {} (attempt {next}): {error}",
                        row.name
                    );
                    self.db.record_failed_attempt(&row.id, next)?;
                }
            }
        }
        Ok(())
    }

    /// Soft-delete a running row whose process is gone.
    fn retire(&mut self, id: &str) -> Result<()> {
        self.db.mark(id, "dead")?;
        self.db.forget_identity(id)?;
        Ok(())
    }

    /// Respawn a dead row; returns the new process ID.
    fn respawn(&mut self, row: &Row, kind: RowKind, profile: Value, next: u32) -> Result<Value> {
        // Stored decoding selects the first pin. It overrides the
        // persisted placement only when it names this node.
        let pin = if profile["pin"]["node_id"] == self.node {
            self.pin(&profile)?
        } else {
            None
        };
        let gpus = row.placement_gpus().map_err(ApiError::bad)?;
        // A respawn writes a new row, so serialize the reloaded profile
        // again. The existing row's bytes stay visible across handoffs.
        let stored = row.profile.as_deref().expect("supported profile has JSON");
        let (stored_profile, prune_previous) = recovery_profile(stored).map_err(ApiError::bad)?;
        let port = pin.as_ref().and_then(|p| p.port).unwrap_or(row.port);
        let pinned_gpus = pin.and_then(|p| p.gpus);
        let kind = match kind {
            RowKind::Member => unreachable!("members are skipped above"),
            RowKind::Local => LaunchKind::Local(self.declaration(&profile)?),
            RowKind::Engine => {
                // v0.9.7 drops the split weights when the pin moves
                // the service to a different GPU set.
                let split = match &pinned_gpus {
                    Some(pinned) if *pinned != gpus => None,
                    _ => row.tensor_split.clone(),
                };
                self.engine_kind(&profile, &stored_profile, row.model.clone(), port, split)?
            }
        };
        let launch = Launch {
            name: row.name.clone(),
            port,
            gpus: pinned_gpus.unwrap_or(gpus),
            stored_profile,
            profile,
            kind,
        };
        let created = self.spawn(
            launch,
            Some(Recovery {
                previous: row,
                restarts: next,
                prune_previous,
            }),
        )?;
        Ok(created["pid"].clone())
    }
}

/// v0.9.7 crash-loop accounting. A row that ran at least `STABLE_SECONDS`
/// restarts as attempt 1; otherwise the count climbs, and past
/// `MAX_RAPID_RESTARTS` the row is parked (None).
fn next_attempt(uptime: Option<i64>, restarts: u32) -> Option<u32> {
    let next = if uptime.is_some_and(|seconds| seconds >= STABLE_SECONDS) {
        1
    } else {
        restarts.saturating_add(1)
    };
    (next <= MAX_RAPID_RESTARTS).then_some(next)
}

#[path = "supervisor_boot.rs"]
mod boot;

#[path = "supervisor_shared.rs"]
mod shared;

#[path = "supervisor_inventory.rs"]
mod inventory;
pub use inventory::failed_measurement;

#[cfg(all(test, target_os = "linux"))]
#[path = "supervisor_tests.rs"]
mod tests;

/// The fallible steps between `process::spawn` and `Managed` taking the child.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LaunchStep {
    /// `Group::capture` of the new leader.
    Capture,
    /// The first `group.signal(0)`.
    Probe,
}

/// Test-only fault injection at a launch step; never fails in a build.
#[cfg(all(test, target_os = "linux"))]
fn launch_fault(step: LaunchStep, pid: i32) -> Option<io::Error> {
    tests::launch_fault(step, pid)
}

#[cfg(not(all(test, target_os = "linux")))]
fn launch_fault(_step: LaunchStep, _pid: i32) -> Option<io::Error> {
    None
}

fn cpu_only(profile: &Value) -> bool {
    profile["intent"]["gpu_layers"].as_f64() == Some(0.0)
}

/// v0.9.7 `finish_spawn`'s crash-on-launch text, with up to 4096 log bytes.
fn died_message(pid: i32, log_path: &std::path::Path) -> String {
    let mut message = format!("spawn died immediately (pid {pid} exited within 2.0s)");
    let tail = std::fs::read(log_path).unwrap_or_default();
    let tail = &tail[tail.len().saturating_sub(4096)..];
    if tail.is_empty() {
        message.push_str(&format!(
            " (no log output captured at {})",
            log_path.display()
        ));
    } else {
        message.push_str("; log tail:\n");
        message.push_str(&String::from_utf8_lossy(tail));
    }
    message
}

fn read_log_tail(path: &str) -> io::Result<Vec<u8>> {
    const MAX_BYTES: u64 = 32_768;
    // Avoid waiting on a FIFO if the stored file has been replaced.
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)?;
    let metadata = file.metadata()?;
    let mut tail = Vec::new();
    if metadata.is_file() {
        file.seek(SeekFrom::Start(metadata.len().saturating_sub(MAX_BYTES)))?;
        file.take(MAX_BYTES).read_to_end(&mut tail)?;
        // The packaged Hemlock reader constructs a C string from the bytes.
        if let Some(nul) = tail.iter().position(|&byte| byte == 0) {
            tail.truncate(nul);
        }
    }
    Ok(tail)
}

fn unverified(error: impl Display) -> Observed {
    Observed::Unverified(error.to_string())
}

fn observe_group(managed: &mut Managed) -> io::Result<Observed> {
    process::reap(&mut managed.child)?;
    if managed.group.leader_live()? {
        return Ok(Observed::Live);
    }
    if managed.group.signal(0)? {
        return Ok(Observed::Lingering);
    }
    Ok(Observed::Gone)
}

fn force_gone(managed: &mut Managed) -> io::Result<bool> {
    managed.group.signal(libc::SIGKILL)?;
    process::wait_gone(&managed.group, &mut managed.child, KILL_WAIT)
}

/// SIGKILL the group and report whether it is already empty, without waiting.
fn kill_now(managed: &mut Managed) -> io::Result<bool> {
    managed.group.signal(libc::SIGKILL)?;
    process::wait_gone(&managed.group, &mut managed.child, Duration::ZERO)
}
