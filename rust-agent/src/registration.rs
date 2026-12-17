use crate::{Result, Shared, run};
use axum::body::Body;
use axum::http::{HeaderValue, Request, header};
use hyper_util::client::legacy::Client;
use hyper_util::rt::TokioExecutor;
use serde_json::Value;
use std::env;
use std::ffi::OsStr;
use std::net::SocketAddr;
use std::time::Duration;
use tokio::time::{sleep, timeout};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(2);

// Tests inject complete, successful snapshots.
#[cfg(all(test, target_os = "linux"))]
type HardwareSampler = Box<dyn FnMut() -> Value + Send>;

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

// Accept only literal loopback origins. Build the destination from the
// parsed address so the client never has to resolve a name or parse userinfo.
fn loopback(url: &str) -> Option<SocketAddr> {
    let addr: SocketAddr = url.strip_prefix("http://")?.parse().ok()?;
    (addr.ip().is_loopback() && addr.port() != 0 && !url.contains('%')).then_some(addr)
}

pub struct Registration {
    cp: SocketAddr,
    agent_url: String,
    hostname: String,
    credential: Option<(HeaderValue, String)>,
    #[cfg(all(test, target_os = "linux"))]
    hardware: Option<HardwareSampler>,
}

impl Registration {
    pub fn from_env() -> Result<Option<Self>> {
        let Some(cp_url) = env::var_os("WITCHGRID_CP_URL").filter(|s| !s.is_empty()) else {
            return Ok(None); // Standalone offline mode.
        };
        let cp = cp_url.to_str().and_then(loopback).ok_or("invalid CP URL")?;
        let agent_url = env::var("WITCHGRID_AGENT_URL")?;
        loopback(&agent_url).ok_or("invalid agent URL")?;
        let hostname = env::var("HOSTNAME").unwrap_or_default();
        let hostname = match hostname.trim() {
            "" => "unknown",
            name => name,
        }
        .to_owned();
        let credential = if let Some(secret) =
            env::var_os("WITCHGRID_SHARED_SECRET").filter(|s| !s.is_empty())
        {
            // An unrepresentable credential must never become an anonymous POST.
            let secret = secret.to_str().ok_or("invalid secret encoding")?;
            let mut bearer = HeaderValue::from_str(&format!("Bearer {secret}"))?;
            bearer.set_sensitive(true);
            Some((bearer, secret.to_owned()))
        } else {
            None
        };
        Ok(Some(Self {
            cp,
            agent_url,
            hostname,
            credential,
            #[cfg(all(test, target_os = "linux"))]
            hardware: None,
        }))
    }

    fn request(&mut self, mut payload: Value) -> Result<Request<Body>> {
        payload["hostname"] = self.hostname.as_str().into();
        payload["agent_url"] = self.agent_url.as_str().into();
        #[cfg(all(test, target_os = "linux"))]
        if let Some(sample) = &mut self.hardware {
            let hardware = sample();
            payload["role"] = hardware["role"].clone();
            payload["hardware"] = hardware;
        }
        let mut request = Request::post(format!("http://{}/register", self.cp))
            .header(header::CONTENT_TYPE, "application/json");
        if let Some((bearer, secret)) = &self.credential {
            request = request.header(header::AUTHORIZATION, bearer.clone());
            payload["_auth_token"] = secret.as_str().into();
        }
        Ok(request.body(Body::from(serde_json::to_vec(&payload)?))?)
    }

    pub async fn send(&mut self, payload: Option<Value>) {
        let Some(request) = payload.and_then(|payload| self.request(payload).ok()) else {
            eprintln!("[register] cannot build loopback registration, continuing");
            return;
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
    }

    pub async fn heartbeat_loop(mut self, state: Shared, interval: Duration) {
        loop {
            // The release sleeps before each heartbeat, including after failures.
            sleep(interval).await;
            let payload = run(state.clone(), |agent| agent.registration()).await.ok();
            self.send(payload).await;
        }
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
    fn only_literal_loopback_http_origins_with_ports_are_accepted() {
        for url in ["http://127.0.0.1:8765", "http://[::1]:8765"] {
            assert!(loopback(url).is_some());
        }
        for url in [
            "http://127.0.0.1",
            "http://127.0.0.1:0",
            "http://localhost:8765",
            "http://192.0.2.1:8765",
            "http://[2001:db8::1]:8765",
            "http://[::1%2]:8765",
            "http://127.0.0.1:8765@example.com:80",
            "http://user@127.0.0.1:8765",
            "http://127.0.0.1:8765/path",
            "http://127.0.0.1:8765?key=value",
            "http://127.0.0.1:8765#fragment",
            "https://127.0.0.1:8765",
        ] {
            assert!(loopback(url).is_none(), "{url}");
        }
    }

    #[cfg(target_os = "linux")]
    mod hardware {
        use super::*;
        use axum::{Json, Router, extract::State, routing::post};
        use std::path::PathBuf;
        use tokio::{net::TcpListener, sync::mpsc};
        use witchgrid_rust_agent::inventory::{
            Inventory,
            amd::AmdGpu,
            linux::{SysinfoSample, collect_with, run_nvidia_smi, run_rocm_smi},
            nvidia::{NvidiaGpu, NvidiaOutput, parse_nvidia_csv},
        };

        #[derive(serde::Deserialize)]
        struct Sample {
            cpu_temp: Option<String>,
            nvidia_stdout: Option<String>,
            gpu_commands: Option<PathBuf>,
            expected: Value,
        }

        #[derive(serde::Serialize)]
        #[serde(untagged)]
        enum Gpu<'a> {
            Nvidia(NvidiaGpu<'a>),
            Amd(AmdGpu),
        }

        #[derive(serde::Serialize)]
        struct Hardware<'a> {
            #[serde(flatten)]
            inventory: Inventory<'a>,
            role: &'static str,
            gpus: Vec<Gpu<'a>>,
        }

        fn fixture(cp: SocketAddr) -> (Registration, Vec<Value>) {
            let samples: Vec<Sample> = serde_json::from_reader(std::io::stdin().lock()).unwrap();
            assert!((2..=3).contains(&samples.len()));
            let expected: Vec<_> = samples
                .iter()
                .map(|sample| sample.expected.clone())
                .collect();
            for pair in expected.windows(2) {
                assert_ne!(pair[0]["hardware"], pair[1]["hardware"]);
            }
            // The first heartbeat sees only the canonical path, before the
            // pinned source fixture updates the live scans and CPU count.
            let scans = &["scan with space", "models"][..];
            let mut samples = [(8, scans), (7, &[][..]), (8, scans)]
                .into_iter()
                .zip(samples);
            let sampler: HardwareSampler = Box::new(move || {
                let ((cpu, scans), sample) = samples.next().expect("boot or heartbeat sample");
                let mut ram = [
                    SysinfoSample {
                        totalram: 4097,
                        freeram: 0,
                        bufferram: 0,
                        mem_unit: 2048,
                    },
                    SysinfoSample {
                        totalram: 0,
                        freeram: 3073,
                        bufferram: 1023,
                        mem_unit: 1024,
                    },
                ]
                .into_iter();
                let inventory = collect_with(
                    Some("models"),
                    scans,
                    || cpu,
                    || Ok(ram.next().unwrap()),
                    |_| true,
                    |_| Some(include_str!("../tests/fixtures/inventory_df.txt").into()),
                    sample.cpu_temp.as_deref(),
                )
                .expect("nominal injected CPU, RAM and disk sample");
                let nvidia_capture;
                let nvidia = if let Some(commands) = &sample.gpu_commands {
                    nvidia_capture = run_nvidia_smi(&commands.join("nvidia-smi"));
                    nvidia_capture.parse()
                } else {
                    parse_nvidia_csv(sample.nvidia_stdout.as_deref().map(|stdout| NvidiaOutput {
                        exit_code: 0,
                        stdout,
                    }))
                }
                .expect("successful NVIDIA sample");
                let start_index = i32::try_from(nvidia.len()).expect("bounded NVIDIA fixture");
                let mut gpus: Vec<_> = nvidia.into_iter().map(Gpu::Nvidia).collect();
                if let Some(commands) = &sample.gpu_commands {
                    let amd = run_rocm_smi(&commands.join("rocm-smi"))
                        .parse(start_index)
                        .expect("successful AMD sample");
                    gpus.extend(amd.into_iter().map(Gpu::Amd));
                }
                let role = if gpus.is_empty() { "cpu" } else { "gpu" };
                serde_json::to_value(Hardware {
                    inventory,
                    role,
                    gpus,
                })
                .unwrap()
            });
            let registration = Registration {
                cp,
                agent_url: "http://127.0.0.1:8766".into(),
                hostname: "fixture".into(),
                credential: None,
                hardware: Some(sampler),
            };
            (registration, expected)
        }

        fn check_hardware(payload: Value, source: Value) {
            assert_eq!(payload["role"], source["role"]);
            assert_eq!(payload["hardware"], source["hardware"]);
        }

        #[tokio::test]
        #[ignore = "run_inventory_source.py supplies the pinned source observations"]
        async fn injected_hardware_matches_source_in_request_body() {
            let (mut registration, expected) = fixture("127.0.0.1:8765".parse().unwrap());
            for source in expected {
                let request = registration.request(serde_json::json!({})).unwrap();
                let body = axum::body::to_bytes(request.into_body(), 65536)
                    .await
                    .unwrap();
                check_hardware(serde_json::from_slice(&body).unwrap(), source);
            }
        }

        #[tokio::test]
        #[ignore = "run_inventory_source.py supplies the pinned source observations and private paths"]
        async fn injected_hardware_matches_source_over_loopback() {
            let listener = TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind fake loopback CP");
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
                result = crate::run_agent(|| Ok(Some(registration))) => panic!("agent stopped: {result:?}"),
                result = axum::serve(listener, cp) => panic!("fake CP stopped: {result:?}"),
                result = timeout(Duration::from_secs(8), check_posts) => result.expect("boot and heartbeat POSTs"),
            }
        }
    }
}
