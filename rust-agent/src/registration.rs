use crate::{Result, Shared, run};
use axum::body::Body;
use axum::http::{HeaderValue, Request, header};
use hyper_util::client::legacy::Client;
use hyper_util::rt::TokioExecutor;
use serde_json::{Value, json};
use std::env;
use std::ffi::OsStr;
use std::net::SocketAddr;
use std::time::Duration;
use tokio::time::{sleep, timeout};
use witchgrid_rust_agent::inventory::Inventory;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(2);

// Accept only successful CPU-only snapshots. A native collector needs a separate
// policy for deciding what to do when sampling fails.
type HardwareSampler = Box<dyn FnMut() -> Inventory<'static> + Send>;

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
            hardware: None,
        }))
    }

    fn request(&mut self, mut payload: Value) -> Result<Request<Body>> {
        payload["hostname"] = self.hostname.as_str().into();
        payload["agent_url"] = self.agent_url.as_str().into();
        if let Some(sample) = &mut self.hardware {
            let mut hardware = serde_json::to_value(sample())?;
            hardware["role"] = json!("cpu");
            hardware["gpus"] = json!([]);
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
    #[tokio::test]
    #[ignore = "run_inventory_source.py supplies the pinned source observations and private paths"]
    async fn injected_hardware_matches_source_over_loopback() {
        use axum::{Json, Router, extract::State, routing::post};
        use tokio::{net::TcpListener, sync::mpsc};
        use witchgrid_rust_agent::inventory::linux::{SysinfoSample, collect_with};

        let [(boot_temp, boot), (heartbeat_temp, heartbeat)]: [(Option<String>, Value); 2] =
            serde_json::from_reader(std::io::stdin().lock()).unwrap();
        let expected = [boot, heartbeat];
        assert_ne!(expected[0]["hardware"], expected[1]["hardware"]);

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind fake loopback CP");
        // The source's ordered boot has both scans. Its first heartbeat sees
        // just the canonical path before the fixture switches the live scans.
        let mut samples = [
            (8, &["scan with space", "models"][..], boot_temp),
            (7, &[][..], heartbeat_temp),
        ]
        .into_iter();
        let registration = Registration {
            cp: listener.local_addr().unwrap(),
            agent_url: "http://127.0.0.1:8766".into(),
            hostname: "fixture".into(),
            credential: None,
            hardware: Some(Box::new(move || {
                let (cpu, scans, cpu_temp) =
                    samples.next().expect("boot and first heartbeat samples");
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
                collect_with(
                    Some("models"),
                    scans,
                    || cpu,
                    || Ok(ram.next().unwrap()),
                    |_| true,
                    |_| Some(include_str!("../tests/fixtures/inventory_df.txt").into()),
                    cpu_temp.as_deref(),
                )
                .expect("nominal injected sample")
            })),
        };

        let (sent, mut received) = mpsc::channel(2);
        let cp = Router::new()
            .route(
                "/register",
                post(
                    async |State(sent): State<mpsc::Sender<Value>>, Json(payload): Json<Value>| {
                        sent.send(payload).await.unwrap();
                    },
                ),
            )
            .with_state(sent);
        let check_posts = async {
            for source in expected {
                let payload = received.recv().await.unwrap();
                assert_eq!(payload["role"], source["role"]);
                assert_eq!(payload["hardware"], source["hardware"]);
            }
        };
        tokio::select! {
            result = crate::run_agent(|| Ok(Some(registration))) => panic!("agent stopped: {result:?}"),
            result = axum::serve(listener, cp) => panic!("fake CP stopped: {result:?}"),
            result = timeout(Duration::from_secs(8), check_posts) => result.expect("boot and heartbeat POSTs"),
        }
    }
}
