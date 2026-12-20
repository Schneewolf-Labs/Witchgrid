use crate::config::Config;
use crate::{Result, Shared, run};
use axum::body::Body;
use axum::http::{HeaderValue, Request, Uri, header};
use hyper_util::client::legacy::Client;
use hyper_util::rt::TokioExecutor;
use serde_json::Value;
use std::convert::Infallible;
use std::ffi::OsStr;
use std::pin::Pin;
use std::time::Duration;
use tokio::time::{sleep, timeout};
use witchgrid_rust_agent::inventory::linux::HardwareSample;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(2);

type SampleFuture<E> = Pin<Box<dyn Future<Output = std::result::Result<HardwareSample, E>> + Send>>;
type HardwareSampler<E> = Box<dyn FnMut() -> SampleFuture<E> + Send>;

pub fn heartbeat_interval(value: &OsStr) -> Result<Duration> {
    if value.is_empty() {
        return Ok(Duration::from_secs(30));
    }
    value
        .to_str()
        .and_then(|value| value.parse::<i32>().ok())
        .filter(|&seconds| seconds > 0)
        .map(|seconds| Duration::from_secs(seconds as u64))
        .ok_or_else(|| "WITCHGRID_HEARTBEAT_SECONDS must be a positive 32-bit integer".into())
}

pub struct Registration<E = Infallible> {
    /// `WITCHGRID_CP_URL + "/register"` (validated by `config`).
    register: Uri,
    agent_url: String,
    hostname: String,
    credential: Option<(HeaderValue, String)>,
    hardware: Option<HardwareSampler<E>>,
}

impl Registration<Infallible> {
    pub fn new(config: &Config, hostname: &str) -> Result<Self> {
        Self::with_hardware(config, hostname, None)
    }

    // Boot and the periodic loop only accept infallible providers. A fallible
    // provider needs a caller that handles the outcome of each attempt.
    pub async fn send(&mut self, payload: Option<Value>) {
        let Ok(()) = self.send_once(payload).await;
    }

    pub async fn heartbeat_loop(mut self, state: Shared, interval: Duration) {
        loop {
            // The release sleeps before each heartbeat, including after failures.
            sleep(interval).await;
            let payload = match run(state.clone(), |agent| agent.registration()).await {
                Ok(payload) => Some(crate::live::heartbeat(&state, payload).await),
                Err(_) => None,
            };
            self.send(payload).await;
        }
    }
}

impl<E> Registration<E> {
    /// The caller supplies the hardware provider (tests inject one).
    pub fn with_hardware(
        config: &Config,
        hostname: &str,
        hardware: Option<HardwareSampler<E>>,
    ) -> Result<Self> {
        let credential = if let Some(secret) = &config.secret {
            // An unrepresentable credential must never become an anonymous POST.
            let secret = secret.to_str().ok_or("invalid secret encoding")?;
            let mut bearer = HeaderValue::from_str(&format!("Bearer {secret}"))?;
            bearer.set_sensitive(true);
            Some((bearer, secret.to_owned()))
        } else {
            None
        };
        Ok(Self {
            register: config.register.clone(),
            agent_url: config.agent_url.clone(),
            hostname: hostname.to_owned(),
            credential,
            hardware,
        })
    }

    /// From the process environment (the ignored packaged-CP fixtures).
    #[cfg(test)]
    pub fn from_env_with_hardware(hardware: Option<HardwareSampler<E>>) -> Result<Self> {
        let config = Config::from_env()?;
        Self::with_hardware(&config, &crate::config::detect_hostname(), hardware)
    }

    async fn request(
        &mut self,
        payload: Option<Value>,
    ) -> std::result::Result<Option<Request<Body>>, E> {
        let Some(mut payload) = payload else {
            return Ok(None);
        };
        if let Some(sample) = &mut self.hardware {
            let hardware = sample().await?;
            payload["role"] = hardware.role().into();
            payload["hardware"] = hardware.into_hardware();
        }
        Ok(self.build_request(payload).ok())
    }

    fn build_request(&self, mut payload: Value) -> Result<Request<Body>> {
        payload["hostname"] = self.hostname.as_str().into();
        payload["agent_url"] = self.agent_url.as_str().into();
        let mut request =
            Request::post(self.register.clone()).header(header::CONTENT_TYPE, "application/json");
        if let Some((bearer, secret)) = &self.credential {
            request = request.header(header::AUTHORIZATION, bearer.clone());
            payload["_auth_token"] = secret.as_str().into();
        }
        Ok(request.body(Body::from(serde_json::to_vec(&payload)?))?)
    }

    /// Return collection errors before dispatch. Request construction and CP
    /// transport failures retain their existing handling.
    pub async fn send_once(&mut self, payload: Option<Value>) -> std::result::Result<(), E> {
        let Some(request) = self.request(payload).await? else {
            eprintln!("[register] cannot build the registration request, continuing");
            return Ok(());
        };

        // A direct, single HTTP request. Never follow a redirect with credentials
        // or read/log a CP response body (it could echo the token).
        let client = Client::builder(TokioExecutor::new())
            .retry_canceled_requests(false)
            .build_http();
        match timeout(REQUEST_TIMEOUT, client.request(request)).await {
            Ok(Ok(response)) if response.status().is_success() => {}
            Ok(Ok(response)) => eprintln!("[register] CP returned {}", response.status().as_u16()),
            Ok(Err(_)) => eprintln!("[register] request failed, continuing"),
            Err(_) => eprintln!("[register] request timed out, continuing"),
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn heartbeat_interval_matches_default_and_requires_positive_i32_seconds() {
        for (value, seconds) in [("", 30), ("1", 1), ("2147483647", 2147483647)] {
            assert_eq!(
                heartbeat_interval(OsStr::new(value)).unwrap(),
                Duration::from_secs(seconds)
            );
        }
        for value in ["0", "-1", "1.5", " ", "2147483648"] {
            assert!(heartbeat_interval(OsStr::new(value)).is_err(), "{value:?}");
        }
    }

    #[test]
    fn requests_target_the_configured_cp_url_with_both_credentials() {
        // Any reachable http:// CP (LAN hosts included) as v0.9.7; config.rs
        // rejects TLS, userinfo, queries and fragments at startup.
        let config = crate::config::tests::config(&[
            ("WITCHGRID_CP_URL", "http://cp.lan:8765/base"),
            ("WITCHGRID_SHARED_SECRET", "s3cret"),
        ]);
        let registration = Registration::new(&config, "box").unwrap();
        let request = registration
            .build_request(serde_json::json!({"node_id": "n"}))
            .unwrap();
        assert_eq!(request.uri(), "http://cp.lan:8765/base/register");
        assert_eq!(request.headers()[header::AUTHORIZATION], "Bearer s3cret");
        assert!(request.headers()[header::AUTHORIZATION].is_sensitive());
    }

    #[cfg(target_os = "linux")]
    mod hardware {
        use super::*;
        use axum::{Json, Router, extract::State, routing::post};
        use std::os::unix::fs::PermissionsExt;
        use std::path::{Path, PathBuf};
        use std::{fs, io};
        use tokio::{net::TcpListener, sync::mpsc};
        use witchgrid_rust_agent::inventory::linux::{
            HardwareError, HardwareInputs, InventoryError, MemoryField, SysinfoSample,
            sample_hardware_with,
        };

        #[derive(serde::Deserialize)]
        struct Sample {
            cpu_temp: Option<String>,
            sysfs_root: Option<PathBuf>,
            nvidia_stdout: Option<String>,
            gpu_commands: Option<PathBuf>,
            expected: Value,
        }

        fn executable(path: &Path, script: &str) {
            fs::write(path, script).unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
        }

        // Materialize the oracle's raw stdout fixtures before the agent starts.
        // Only the assertions see the captured Hemlock payloads.
        fn inputs(sample: Sample, root: PathBuf, scans: &[&str], df: &Path) -> HardwareInputs {
            fs::create_dir(&root).unwrap();
            if let Some(stdout) = sample.nvidia_stdout {
                assert!(sample.gpu_commands.is_none());
                fs::write(root.join("nvidia-smi.stdout"), stdout).unwrap();
                executable(
                    &root.join("nvidia-smi"),
                    "#!/bin/sh\nexec /bin/cat -- \"$0.stdout\"\n",
                );
            }
            if sample.sysfs_root.is_some() {
                assert!(sample.cpu_temp.is_none(), "unexpected sensor stdout");
            }
            if let Some(stdout) = sample.cpu_temp {
                for (i, line) in stdout.lines().enumerate() {
                    let (name, reading) = line.split_once(' ').unwrap();
                    let sensor = root.join(format!("class/hwmon/hwmon{i}"));
                    fs::create_dir_all(&sensor).unwrap();
                    fs::write(sensor.join("name"), name).unwrap();
                    fs::write(sensor.join("temp1_input"), reading).unwrap();
                }
            }
            let commands = sample.gpu_commands.as_deref().unwrap_or(&root);
            HardwareInputs {
                canonical: Some("models".into()),
                scan_dirs: scans.iter().map(|s| (*s).to_owned()).collect(),
                df: df.to_owned(),
                nvidia_smi: commands.join("nvidia-smi"),
                rocm_smi: commands.join("rocm-smi"),
                sysfs_root: sample.sysfs_root.unwrap_or(root),
            }
        }

        async fn collect(
            inputs: HardwareInputs,
            cpu: libc::c_long,
            free: io::Result<SysinfoSample>,
        ) -> std::result::Result<HardwareSample, HardwareError> {
            let executor = std::thread::current().id();
            let mut ram = [
                Ok(SysinfoSample {
                    totalram: 4097,
                    freeram: 0,
                    bufferram: 0,
                    mem_unit: 2048,
                }),
                free,
            ]
            .into_iter();
            sample_hardware_with(
                inputs,
                move || cpu,
                move || {
                    assert_ne!(std::thread::current().id(), executor);
                    ram.next().expect("two separate RAM reads")
                },
            )
            .await
        }

        fn registration<E>(
            cp: std::net::SocketAddr,
            hardware: Option<HardwareSampler<E>>,
        ) -> Registration<E> {
            Registration {
                register: format!("http://{cp}/register").parse().unwrap(),
                agent_url: "http://127.0.0.1:8766".into(),
                hostname: "fixture".into(),
                credential: None,
                hardware,
            }
        }

        fn fixture_sampler() -> (HardwareSampler<Infallible>, Vec<Value>) {
            let samples: Vec<Sample> = serde_json::from_reader(std::io::stdin().lock()).unwrap();
            assert!((2..=3).contains(&samples.len()));
            let expected: Vec<_> = samples
                .iter()
                .map(|sample| sample.expected.clone())
                .collect();
            for pair in expected.windows(2) {
                assert_ne!(pair[0]["hardware"], pair[1]["hardware"]);
            }
            let root = crate::config::Config::from_env()
                .unwrap()
                .data_dir
                .join("probes");
            fs::create_dir(&root).unwrap();
            let df = root.join("df");
            executable(
                &df,
                r#"#!/bin/sh
[ "$#" -eq 3 ] && [ "$1" = -B1 ] && [ "$2" = -- ] && [ "$LC_ALL" = C ] || exit 64
exec ./bin/df "$1" "$3"
"#,
            );
            // The first heartbeat sees only the canonical path, before the
            // pinned source fixture updates the live scans and CPU count.
            let scans = &["scan with space", "models"][..];
            let mut samples = [(8, scans), (7, &[][..]), (8, scans)]
                .into_iter()
                .zip(samples)
                .enumerate()
                .map(|(i, ((cpu, scans), sample))| {
                    (cpu, inputs(sample, root.join(i.to_string()), scans, &df))
                })
                .collect::<Vec<_>>()
                .into_iter();
            let sampler: HardwareSampler<Infallible> = Box::new(move || {
                let (cpu, inputs) = samples.next().expect("boot or heartbeat sample");
                Box::pin(async move {
                    let free = SysinfoSample {
                        totalram: 0,
                        freeram: 3073,
                        bufferram: 1023,
                        mem_unit: 1024,
                    };
                    Ok(collect(inputs, cpu, Ok(free))
                        .await
                        .expect("successful complete hardware sample"))
                })
            });
            (sampler, expected)
        }

        fn fixture(cp: std::net::SocketAddr) -> (Registration, Vec<Value>) {
            let (sampler, expected) = fixture_sampler();
            (registration(cp, Some(sampler)), expected)
        }

        fn check_hardware(payload: Value, source: Value) {
            assert_eq!(payload["role"], source["role"]);
            assert_eq!(payload["hardware"], source["hardware"]);
            assert_eq!(payload["role"], payload["hardware"]["role"]);
        }

        #[tokio::test]
        async fn no_provider_preserves_the_registration_envelope() {
            let mut registration: Registration =
                registration("127.0.0.1:8765".parse().unwrap(), None);
            let base = serde_json::json!({"node_id": "fixture", "auto_restart": false, "local_services": []});
            let request = registration
                .request(Some(base.clone()))
                .await
                .unwrap()
                .unwrap();
            let body = axum::body::to_bytes(request.into_body(), 65536)
                .await
                .unwrap();
            let mut expected = base;
            expected["hostname"] = "fixture".into();
            expected["agent_url"] = "http://127.0.0.1:8766".into();
            assert_eq!(serde_json::from_slice::<Value>(&body).unwrap(), expected);
        }

        fn failing_registration(cp: std::net::SocketAddr) -> Registration<HardwareError> {
            registration(
                cp,
                Some(Box::new(|| {
                    let root = std::env::temp_dir().join("unused-after-ram-error");
                    let inputs = HardwareInputs {
                        canonical: None,
                        scan_dirs: vec![],
                        df: root.join("df"),
                        nvidia_smi: root.join("nvidia-smi"),
                        rocm_smi: root.join("rocm-smi"),
                        sysfs_root: root,
                    };
                    Box::pin(collect(
                        inputs,
                        8,
                        Err(io::Error::from_raw_os_error(libc::EIO)),
                    ))
                })),
            )
        }

        #[tokio::test]
        async fn failed_collection_returns_the_typed_error_before_building_a_request() {
            let mut registration = failing_registration("127.0.0.1:8765".parse().unwrap());
            assert!(matches!(
                registration.request(Some(serde_json::json!({}))).await,
                Err(HardwareError::Memory(InventoryError::MemoryUnavailable(MemoryField::Free, e)))
                    if e.raw_os_error() == Some(libc::EIO)
            ));
        }

        #[tokio::test]
        #[ignore = "run_inventory_source.py supplies the pinned source observations"]
        async fn injected_hardware_matches_source_in_request_body() {
            let (mut registration, expected) = fixture("127.0.0.1:8765".parse().unwrap());
            for source in expected {
                let request = registration
                    .request(Some(serde_json::json!({})))
                    .await
                    .unwrap()
                    .unwrap();
                let body = axum::body::to_bytes(request.into_body(), 65536)
                    .await
                    .unwrap();
                check_hardware(serde_json::from_slice(&body).unwrap(), source);
            }
        }

        #[tokio::test]
        #[ignore = "run_inventory_source.py supplies the pinned source observations and private paths"]
        async fn injected_hardware_matches_source_over_loopback() {
            let listener =
                std::net::TcpListener::bind("127.0.0.1:0").expect("bind fake loopback CP");
            listener.set_nonblocking(true).unwrap();
            let mut failed = failing_registration(listener.local_addr().unwrap());
            assert!(matches!(
                failed.send_once(Some(serde_json::json!({"node_id": "inventory-fixture"}))).await,
                Err(HardwareError::Memory(InventoryError::MemoryUnavailable(MemoryField::Free, e)))
                    if e.raw_os_error() == Some(libc::EIO)
            ));
            // A completed attempt must not even have queued a connection.
            assert_eq!(
                listener.accept().unwrap_err().kind(),
                io::ErrorKind::WouldBlock
            );
            let listener = TcpListener::from_std(listener).unwrap();
            let (registration, expected) = fixture(listener.local_addr().unwrap());
            let (sent, mut received) = mpsc::channel(expected.len());
            let cp = Router::new()
                .route(
                    "/register",
                    post(
                        async |State(sent): State<mpsc::Sender<Value>>,
                               Json(payload): Json<Value>| {
                            sent.send(payload).await.unwrap();
                        },
                    ),
                )
                .with_state(sent);
            let check_posts = async {
                for source in expected {
                    check_hardware(received.recv().await.unwrap(), source);
                }
            };
            tokio::select! {
                result = crate::run_agent(|_, _| Ok(registration)) => panic!("agent stopped: {result:?}"),
                result = axum::serve(listener, cp) => panic!("fake CP stopped: {result:?}"),
                result = timeout(Duration::from_secs(8), check_posts) => result.expect("boot and heartbeat POSTs"),
            }
        }

        #[tokio::test]
        #[ignore = "run_inventory_source.py --packaged-cp checks each snapshot before releasing the next"]
        async fn injected_hardware_registers_with_packaged_cp() {
            async fn checked(count: usize) {
                let marker = crate::config::Config::from_env()
                    .unwrap()
                    .data_dir
                    .join(format!("checked-{count}"));
                while !marker.try_exists().unwrap() {
                    sleep(Duration::from_millis(20)).await;
                }
            }

            // Keep the real boot and heartbeat drivers. A slow CP reader must
            // never miss an intermediate registration or exhaust the fixture.
            let (mut sampler, expected) = fixture_sampler();
            let count = expected.len();
            let mut probes = (0..count).map(move |index| (index, sampler()));
            let gated: HardwareSampler<Infallible> = Box::new(move || {
                let Some((index, probe)) = probes.next() else {
                    return Box::pin(std::future::pending());
                };
                Box::pin(async move {
                    if index > 0 {
                        checked(index).await;
                    }
                    probe.await
                })
            });
            let registration =
                Registration::from_env_with_hardware(Some(gated)).expect("private loopback CP");
            tokio::select! {
                result = crate::run_agent(|_, _| Ok(registration)) => panic!("agent stopped: {result:?}"),
                result = timeout(Duration::from_secs(30), checked(count)) => result.expect("CP registry checks"),
            }
        }
    }
}
