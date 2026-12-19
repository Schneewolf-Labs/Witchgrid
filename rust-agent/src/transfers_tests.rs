use super::*;
use std::net::TcpListener;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};

struct Lab(PathBuf);

impl Lab {
    fn new(label: &str) -> Self {
        let root = std::env::temp_dir().join(format!(
            "witchgrid-transfers-{label}-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("models")).unwrap();
        Self(root)
    }

    fn path(&self, rel: &str) -> String {
        self.0.join(rel).to_str().unwrap().to_owned()
    }
}

impl Drop for Lab {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn arr(items: &[&str]) -> Arg {
    Arg::Arr(items.iter().map(|s| Some((*s).to_owned())).collect())
}

#[test]
fn alias_validation_table() {
    for ok in ["a", "Mahou-1.5.Q5_K_M", "a.b_c-d", "x-", &"a".repeat(128)] {
        assert_eq!(valid_alias(&Arg::str(ok)), Ok(true), "{ok}");
    }
    for bad in [
        "",
        "-x",
        "--help",
        "..",
        "a..b",
        "../x",
        "a/b",
        "/abs",
        "a b",
        "a\0b",
        "é",
        "a\\b",
        "a:b",
        "a?b",
        "a%2fb",
        &"a".repeat(129),
    ] {
        assert_eq!(valid_alias(&Arg::str(bad)), Ok(false), "{bad:?}");
    }
    // Release type behavior: arrays have a length and `find`; others throw.
    assert_eq!(valid_alias(&arr(&[])), Ok(false));
    assert_eq!(valid_alias(&arr(&["x", "/"])), Ok(false));
    assert_eq!(valid_alias(&arr(&[".."])), Ok(false));
    assert_eq!(valid_alias(&arr(&["a"])), Err(()));
    assert_eq!(valid_alias(&Arg::Other), Err(()));
}

#[test]
fn hf_component_validation_table() {
    for ok in [
        "o/r",
        "org/repo-GGUF",
        "sub/dir/model.Q4_K_M.gguf",
        "/lead",
        "a.",
    ] {
        assert_eq!(valid_hf_component(&Arg::str(ok)), Ok(true), "{ok}");
    }
    for bad in [
        "",
        "-o",
        "--local-dir",
        "..",
        "a/../b",
        "o r",
        "o\nr",
        "o;r",
        "$(x)",
        "o\\r",
        "é",
        &"a".repeat(257),
    ] {
        assert_eq!(valid_hf_component(&Arg::str(bad)), Ok(false), "{bad:?}");
    }
    assert_eq!(valid_hf_component(&arr(&[])), Ok(false));
    assert_eq!(valid_hf_component(&arr(&["o"])), Err(()));
    assert_eq!(valid_hf_component(&Arg::Other), Err(()));
}

#[test]
fn hemlock_integer_parsing_and_lan_hosts() {
    assert_eq!(hemlock_i32("0"), Some(0));
    assert_eq!(hemlock_i32("01"), Some(1));
    assert_eq!(hemlock_i32("010"), Some(8));
    assert_eq!(hemlock_i32("0377"), Some(255));
    assert_eq!(hemlock_i32("08"), None);
    assert_eq!(hemlock_i32(""), None);
    assert_eq!(hemlock_i32("2147483647"), Some(2147483647));
    assert_eq!(hemlock_i32("2147483648"), None);
    for lan in [
        "127.0.0.1",
        "127.255.0.1",
        "10.1.2.3",
        "192.168.0.9",
        "172.16.0.1",
        "172.31.255.255",
        "127.0.0.01",
        "10.0.0.0377",
        "127.0.0.00000000000000000000001",
        "host",
        "nas.lan",
        "127.0.0.-1",
        "[",
    ] {
        assert!(host_is_lan(lan), "{lan}");
    }
    for public in [
        "",
        "8.8.8.8",
        "169.254.169.254",
        "0.0.0.0",
        "172.32.0.1",
        "172.15.0.1",
        "192.169.0.1",
        "1.2.3",
        "10..1.1",
        ".10.1.1",
        "10.1.1.",
        "127.0.0.256",
        "010.0.0.1",
        "10.0.0.08",
        "10.0.0.0400",
        "127.4294967297.0.1",
        "....",
        "1.2.3.4.5",
    ] {
        assert!(!host_is_lan(public), "{public}");
    }
}

#[test]
fn peer_url_validation_table() {
    for ok in [
        "http://127.0.0.1:8766/models/m/blob",
        "https://10.0.0.5/models/m/blob",
        "http://127.0.0.1:1?x",
        "http://nas.lan:8766/models/m/blob",
        "http://[::1]:1/",
        "http://127.0.0.01/",
    ] {
        assert_eq!(valid_peer_url(&Arg::str(ok)), Ok(true), "{ok}");
    }
    for bad in [
        "",
        "ftp://127.0.0.1/",
        "HTTP://127.0.0.1/",
        "file:///etc/passwd",
        "gopher://127.0.0.1/",
        "//127.0.0.1/",
        "http://",
        "http:///x",
        "http://8.8.8.8/",
        "http://169.254.169.254/latest/meta-data",
        "http://127.0.0.1 /",
        "http://127.0.0.1/\r\nX: y",
        "http://127.0.0.1/a\nb",
        &format!("http://{}", "1".repeat(2041)),
        // Rust-only: the authority actually contacted must be LAN, no userinfo.
        "http://user@8.8.8.8/",
        "http://user:pw@127.0.0.1/",
        "http://10.0.0.1@8.8.8.8/",
        "http://8.8.8.8?x=/",
        "http://8.8.8.8#/",
        "http://127.0.0.1:notaport/",
    ] {
        assert_eq!(valid_peer_url(&Arg::str(bad)), Ok(false), "{bad:?}");
    }
    assert_eq!(valid_peer_url(&arr(&[])), Ok(false));
    assert_eq!(valid_peer_url(&arr(&["http://127.0.0.1/"])), Ok(false));
    assert_eq!(valid_peer_url(&arr(&["http://", " "])), Ok(false));
    assert_eq!(valid_peer_url(&arr(&["http://"])), Err(()));
    assert_eq!(valid_peer_url(&arr(&["https://", "x"])), Err(()));
    assert_eq!(valid_peer_url(&Arg::Other), Err(()));
    assert_eq!(peer_host("http://user@8.8.8.8/"), "user@8.8.8.8");
    assert_eq!(peer_host("http://8.8.8.8?x=/"), "8.8.8.8?x=");
}

#[test]
fn pull_request_shapes_match_release() {
    let ok = |body: &str| pull_request(body.as_bytes()).unwrap();
    assert_eq!(
        ok(r#"{"alias":"a","source":{"kind":"peer","url":"http://127.0.0.1:1/models/a/blob"}}"#),
        Pull {
            alias: "a".into(),
            source: Source::Peer {
                url: "http://127.0.0.1:1/models/a/blob".into()
            }
        }
    );
    assert_eq!(
        ok(r#"{"alias":"a","source":{"kind":"huggingface","repo":"o/r","file":"f.gguf"},"x":1}"#)
            .source,
        Source::Hf {
            repo: "o/r".into(),
            file: "f.gguf".into()
        }
    );
    let unknown = |k: &str| format!("unknown source kind: {k} (expected 'peer' or 'huggingface')");
    let cases: Vec<(&str, u16, String)> = vec![
        ("", 400, "bad json".into()),
        ("{", 400, "bad json".into()),
        ("null", 400, "alias + source required".into()),
        ("[]", 500, "internal".into()),
        ("5", 500, "internal".into()),
        (r#""x""#, 500, "internal".into()),
        ("{}", 400, "alias + source required".into()),
        (r#"{"alias":"a"}"#, 400, "alias + source required".into()),
        (
            r#"{"alias":null,"source":{"kind":"peer"}}"#,
            400,
            "alias + source required".into(),
        ),
        (r#"{"alias":5,"source":{}}"#, 500, "internal".into()),
        (r#"{"alias":true,"source":{}}"#, 500, "internal".into()),
        (r#"{"alias":["a"],"source":{}}"#, 500, "internal".into()),
        (r#"{"alias":[],"source":{}}"#, 400, BAD_ALIAS.into()),
        (r#"{"alias":"a","source":"str"}"#, 500, "internal".into()),
        (r#"{"alias":"a","source":[]}"#, 500, "internal".into()),
        (r#"{"alias":"../x","source":"str"}"#, 400, BAD_ALIAS.into()),
        (r#"{"alias":"a","source":{}}"#, 400, unknown("null")),
        (r#"{"alias":"a","source":{"kind":5}}"#, 400, unknown("5")),
        (
            r#"{"alias":"a","source":{"kind":{"x":1}}}"#,
            400,
            unknown(r#"{"x":1}"#),
        ),
        (
            r#"{"alias":"a","source":{"kind":"Peer"}}"#,
            400,
            unknown("Peer"),
        ),
        (
            r#"{"alias":"a","source":{"kind":["peer"]}}"#,
            400,
            unknown(r#"["peer"]"#),
        ),
        (
            r#"{"alias":"a","source":{"kind":"peer"}}"#,
            400,
            "source.url required for kind=peer".into(),
        ),
        (
            r#"{"alias":"a","source":{"kind":"peer","url":5}}"#,
            500,
            "internal".into(),
        ),
        (
            r#"{"alias":"a","source":{"kind":"peer","url":{}}}"#,
            500,
            "internal".into(),
        ),
        (
            r#"{"alias":"a","source":{"kind":"peer","url":[]}}"#,
            400,
            BAD_URL.into(),
        ),
        (
            r#"{"alias":"a","source":{"kind":"peer","url":"http://8.8.8.8/"}}"#,
            400,
            BAD_URL.into(),
        ),
        (
            r#"{"alias":"a","source":{"kind":"huggingface","repo":"o/r"}}"#,
            400,
            "source.repo + source.file required for kind=huggingface".into(),
        ),
        (
            r#"{"alias":"a","source":{"kind":"huggingface","repo":5,"file":"f"}}"#,
            500,
            "internal".into(),
        ),
        (
            r#"{"alias":"a","source":{"kind":"huggingface","repo":"-o","file":{}}}"#,
            400,
            BAD_HF.into(),
        ),
        (
            r#"{"alias":"a","source":{"kind":"huggingface","repo":"o","file":{}}}"#,
            500,
            "internal".into(),
        ),
        (
            r#"{"alias":"a","source":{"kind":"huggingface","repo":"o","file":[]}}"#,
            400,
            BAD_HF.into(),
        ),
        (
            r#"{"alias":"a","source":{"kind":"huggingface","repo":"o","file":"../f"}}"#,
            400,
            BAD_HF.into(),
        ),
        (
            r#"{"alias":"a","alias":"../b","source":{"kind":"x"}}"#,
            400,
            unknown("x"),
        ),
        (
            r#"{"alias\u0000z":"a","source":{"kind":"x"}}"#,
            400,
            unknown("x"),
        ),
    ];
    for (body, status, message) in cases {
        let error = pull_request(body.as_bytes()).unwrap_err();
        assert_eq!(
            (error.status.as_u16(), error.message),
            (status, message),
            "{body}"
        );
    }
}

#[test]
fn scrub_replaces_every_occurrence_left_to_right() {
    assert_eq!(
        scrub("a TOK b TOKTOK", "TOK", "[token]"),
        "a [token] b [token][token]"
    );
    assert_eq!(scrub("aaa", "aa", "x"), "xa");
    assert_eq!(scrub("none", "", "x"), "none");
    assert_eq!(scrub("", "tok", "x"), "");
    assert_eq!(
        fetch_url("http://h/models/a/blob", Some("t")),
        "http://h/models/a/blob?token=t"
    );
    assert_eq!(
        fetch_url("http://h/b?x=1", Some("t")),
        "http://h/b?x=1&token=t"
    );
    assert_eq!(fetch_url("http://h/b", None), "http://h/b");
}

#[test]
fn target_path_stays_one_segment_under_canonical() {
    assert_eq!(target_path_for("/m", "a.b"), "/m/a.b.gguf");
    for alias in ["a", "x.y-z_1", &"q".repeat(128)] {
        assert_eq!(valid_alias(&Arg::str(alias)), Ok(true));
        let target = target_path_for("/m", alias);
        let rel = target.strip_prefix("/m/").unwrap();
        assert!(!rel.contains('/') && !rel.starts_with('-') && rel != "..gguf");
    }
}

#[test]
fn blob_alias_parsing_matches_release() {
    assert_eq!(blob_alias("/models/m/blob"), Ok("m"));
    assert_eq!(blob_alias("/models/m/blob?token=x"), Ok("m"));
    assert_eq!(blob_alias("/models//blob"), Ok(""));
    assert_eq!(blob_alias("/models/..%2F/blob"), Ok("..%2F"));
    assert_eq!(
        blob_alias("/models/m"),
        Err("expected /models/{alias}/blob")
    );
    assert_eq!(blob_alias("/models/"), Err("expected /models/{alias}/blob"));
    assert_eq!(
        blob_alias("/models/transfers?x"),
        Err("expected /models/{alias}/blob")
    );
    assert_eq!(
        blob_alias("/models/m/blobs"),
        Err("only /models/{alias}/blob is served")
    );
    assert_eq!(
        blob_alias("/models/m/blob/"),
        Err("only /models/{alias}/blob is served")
    );
    assert_eq!(
        blob_alias("/models/../x/blob"),
        Err("only /models/{alias}/blob is served")
    );
}

#[test]
fn transfer_rows_follow_the_release_state_machine() {
    let lab = Lab::new("rows");
    let db = Store::open(&lab.0.join("agent.db")).unwrap();
    let schema: String =
        db.0.query_row(
            "select sql from sqlite_master where name='model_transfers'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(schema.contains("(id text primary key,alias text not null,source_kind"));
    let peer = Pull {
        alias: "p".into(),
        source: Source::Peer {
            url: "http://127.0.0.1:1/models/p/blob".into(),
        },
    };
    let hf = Pull {
        alias: "h".into(),
        source: Source::Hf {
            repo: "o/r".into(),
            file: "f.gguf".into(),
        },
    };
    let a = insert(&db, &peer, "/m/p.gguf").unwrap();
    let b = insert(&db, &hf, "/m/h.gguf").unwrap();
    assert_eq!(a.len(), 16);
    assert!(
        a.chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_lowercase())
    );
    let rows = |db: &Store| -> Vec<serde_json::Value> {
        serde_json::from_str(list(db).unwrap().get()).unwrap()
    };
    let by_id = |id: &str| rows(&db).into_iter().find(|r| r["id"] == id).unwrap();
    assert_eq!(by_id(&a)["status"], "queued");
    assert_eq!(by_id(&a)["hf_repo"], serde_json::Value::Null);
    assert_eq!(by_id(&b)["source_url"], serde_json::Value::Null);
    assert_eq!(by_id(&b)["bytes_total"], 0);
    mark_downloading(&db, &a).unwrap();
    assert_eq!(by_id(&a)["status"], "downloading");
    mark_complete(&db, &a, 1 << 40).unwrap();
    let done = by_id(&a);
    assert_eq!(
        (done["status"].as_str(), done["bytes_downloaded"].as_i64()),
        (Some("complete"), Some(1 << 40))
    );
    assert!(done["completed_at"].is_string());
    mark_error(&db, &b, "boom").unwrap();
    assert_eq!(
        (by_id(&b)["status"].as_str(), by_id(&b)["error"].as_str()),
        (Some("error"), Some("boom"))
    );
    assert!(by_id(&b)["completed_at"].is_null());
    // Member order is the column order.
    let text = list(&db).unwrap().get().to_owned();
    assert!(text.starts_with(r#"[{"id":"#), "{text}");
    assert!(
        text.contains(r#""started_at":"#) && text.find("\"error\"") < text.find("\"started_at\"")
    );
    // Finished rows older than an hour fall off; active ones never do.
    db.0.execute(
        "update model_transfers set started_at = datetime('now','-2 hours')",
        [],
    )
    .unwrap();
    assert!(rows(&db).is_empty());
    mark_downloading(&db, &b).unwrap();
    assert_eq!(rows(&db).len(), 1);
}

/// A loopback peer that sends `head` then `body` and closes.
async fn peer(head: String, body: Vec<u8>) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        while let Ok((mut conn, _)) = listener.accept() {
            let mut buf = [0; 4096];
            let _ = conn.read(&mut buf);
            let _ = conn.write_all(head.as_bytes());
            for chunk in body.chunks(1 << 20) {
                if conn.write_all(chunk).is_err() {
                    break;
                }
            }
            let _ = conn.shutdown(std::net::Shutdown::Both);
        }
    });
    port
}

#[tokio::test]
async fn peer_download_streams_publishes_and_cleans_up() {
    let lab = Lab::new("download");
    let len = 24 << 20;
    let mut data = vec![7u8; len];
    data[len - 1] = 9;
    let port = peer(
        format!("HTTP/1.1 200 OK\r\nContent-Length: {len}\r\n\r\n"),
        data,
    )
    .await;
    let target = lab.path("models/ok.gguf");
    let stats = download(&format!("http://127.0.0.1:{port}/models/ok/blob"), &target)
        .await
        .unwrap();
    assert_eq!(stats.bytes, len as u64);
    // Written frame by frame, never as one buffer.
    assert!(stats.writes > 8, "{stats:?}");
    assert!(stats.max_write <= 1 << 20, "{stats:?}");
    assert_eq!(fs::metadata(&target).unwrap().len(), len as u64);
    assert!(!Path::new(&format!("{target}.partial")).exists());

    // Truncated body: Rust records an error and removes the partial
    // (v0.9.7 publishes the short file as complete).
    let port = peer(
        "HTTP/1.1 200 OK\r\nContent-Length: 1000000\r\n\r\n".into(),
        vec![1; 70000],
    )
    .await;
    let short = lab.path("models/short.gguf");
    let error = download(&format!("http://127.0.0.1:{port}/b"), &short)
        .await
        .unwrap_err();
    assert!(
        error.starts_with("download_streaming() error mid-transfer: "),
        "{error}"
    );
    assert!(!Path::new(&short).exists());
    assert!(!Path::new(&format!("{short}.partial")).exists());

    let port = peer(
        "HTTP/1.1 404 Not Found\r\nContent-Length: 2\r\n\r\n".into(),
        b"no".to_vec(),
    )
    .await;
    assert_eq!(
        download(&format!("http://127.0.0.1:{port}/b"), &short)
            .await
            .unwrap_err(),
        "download_streaming() failed with status 404"
    );
    let port = peer(
        "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:1/\r\nContent-Length: 0\r\n\r\n".into(),
        vec![],
    )
    .await;
    assert_eq!(
        download(&format!("http://127.0.0.1:{port}/b"), &short)
            .await
            .unwrap_err(),
        "download_streaming() failed with status 302"
    );
    let port = peer("NOT HTTP\r\n\r\n".into(), vec![]).await;
    assert_eq!(
        download(&format!("http://127.0.0.1:{port}/b"), &short)
            .await
            .unwrap_err(),
        CONNECT_FAILED
    );
    assert_eq!(
        download("http://127.0.0.1:1/b", &short).await.unwrap_err(),
        CONNECT_FAILED
    );
    assert_eq!(
        download("https://127.0.0.1:1/b", &short).await.unwrap_err(),
        "https peers are not supported by the Rust agent"
    );
    assert!(!Path::new(&short).exists());
    assert!(!Path::new(&format!("{short}.partial")).exists());

    // A planted symlink at the partial path is never written through.
    let outside = lab.path("outside");
    fs::write(&outside, b"keep").unwrap();
    let linked = lab.path("models/linked.gguf");
    symlink(&outside, format!("{linked}.partial")).unwrap();
    let port = peer(
        "HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\n".into(),
        b"new".to_vec(),
    )
    .await;
    let error = download(&format!("http://127.0.0.1:{port}/b"), &linked)
        .await
        .unwrap_err();
    assert!(
        error.starts_with("download_streaming() error mid-transfer: "),
        "{error}"
    );
    assert_eq!(fs::read(&outside).unwrap(), b"keep");
}

#[test]
fn resolved_addresses_must_be_lan() {
    for ok in [
        "127.0.0.1",
        "10.2.3.4",
        "192.168.1.1",
        "::1",
        "fd00::1",
        "::ffff:10.0.0.1",
    ] {
        assert!(lan_addr(ok.parse().unwrap()), "{ok}");
    }
    for bad in [
        "8.8.8.8",
        "169.254.169.254",
        "0.0.0.0",
        "2001:db8::1",
        "fe80::1",
        "::ffff:8.8.8.8",
    ] {
        assert!(!lan_addr(bad.parse().unwrap()), "{bad}");
    }
}

#[tokio::test]
async fn blob_body_streams_a_large_sparse_file_with_bounded_read_ahead() {
    let lab = Lab::new("blob");
    let path = lab.path("models/sparse.gguf");
    let len: u64 = (1 << 30) + 12345;
    let file = File::create(&path).unwrap();
    file.set_len(len).unwrap();
    drop(file);
    let read = Arc::new(AtomicU64::new(0));
    let mut body = FileBody::new(File::open(&path).unwrap(), len, read.clone());
    assert_eq!(hyper::body::Body::size_hint(&body).exact(), Some(len));
    async fn next(body: &mut FileBody) -> Option<io::Result<Frame<Bytes>>> {
        std::future::poll_fn(|cx| hyper::body::Body::poll_frame(Pin::new(&mut *body), cx)).await
    }
    let first = next(&mut body).await.unwrap().unwrap().into_data().unwrap();
    assert_eq!(first.len(), BLOB_CHUNK);
    // A stalled consumer holds the reader to a few chunks, not the file.
    tokio::time::sleep(Duration::from_millis(200)).await;
    let ahead = read.load(Ordering::Relaxed);
    assert!(
        ahead <= ((BLOB_QUEUE + 2) * BLOB_CHUNK) as u64,
        "read ahead {ahead}"
    );
    let mut total = first.len() as u64;
    let mut frames = 1u64;
    while let Some(frame) = next(&mut body).await {
        let data = frame.unwrap().into_data().unwrap();
        assert!(data.len() <= BLOB_CHUNK);
        total += data.len() as u64;
        frames += 1;
    }
    assert_eq!(total, len);
    assert_eq!(frames, len.div_ceil(BLOB_CHUNK as u64));
    assert!(hyper::body::Body::is_end_stream(&body));

    // A file that shrinks mid-stream ends in an error, not a short success.
    let file = File::open(&path).unwrap();
    let mut body = FileBody::new(file, len + 1, Arc::default());
    let mut saw_error = false;
    while let Some(frame) =
        std::future::poll_fn(|cx| hyper::body::Body::poll_frame(Pin::new(&mut body), cx)).await
    {
        if frame.is_err() {
            saw_error = true;
            break;
        }
    }
    assert!(saw_error);
}

fn fake_hf(lab: &Lab, script: &str) -> PathBuf {
    let path = lab.0.join("hf");
    fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
    path
}

const TEST_LIMITS: Limits = Limits {
    bytes: 1 << 20,
    timeout: Duration::from_secs(10),
};

#[test]
fn hf_download_argv_errors_and_moves() {
    let lab = Lab::new("hf");
    let canonical = lab.path("models");
    let target = format!("{canonical}/alias.gguf");
    let run = |hf: &Path, file: &str| {
        hf_download_with(
            hf.as_os_str(),
            TEST_LIMITS,
            &canonical,
            "o/r",
            file,
            &target,
        )
    };
    // Exact argv, flags before `--`, then repo and file.
    let hf = fake_hf(
        &lab,
        r#"printf '%s\n' "$@" > "$3/argv"; mkdir -p "$3/sub"; printf data > "$3/$6""#,
    );
    assert_eq!(run(&hf, "sub/x.gguf"), Ok(4));
    assert_eq!(
        fs::read_to_string(format!("{canonical}/argv")).unwrap(),
        format!("download\n--local-dir\n{canonical}\n--\no/r\nsub/x.gguf\n")
    );
    assert!(!Path::new(&format!("{canonical}/sub/x.gguf")).exists());
    assert_eq!(fs::read(&target).unwrap(), b"data");
    // Missing file after success.
    let hf = fake_hf(&lab, "exit 0");
    assert_eq!(
        run(&hf, "gone.gguf").unwrap_err(),
        format!(
            "hf download said success but expected file at {canonical}/gone.gguf is missing — check repo path"
        )
    );
    // Nonzero exit keeps only the last 1024 characters of stderr.
    let hf = fake_hf(
        &lab,
        "printf 'é%.0s' $(seq 1 1500) >&2; printf tail >&2; exit 3",
    );
    let error = run(&hf, "f.gguf").unwrap_err();
    let tail = error.strip_prefix("hf download exited 3: ").unwrap();
    assert_eq!(tail.chars().count(), 1024);
    assert!(tail.ends_with("éétail"));
    let hf = fake_hf(&lab, "kill -9 $$");
    assert_eq!(run(&hf, "f.gguf").unwrap_err(), "hf download exited -1: ");
    // Missing binary: the release's forked-child diagnostic and exit 127.
    assert_eq!(
        run(&lab.0.join("missing-hf"), "f.gguf").unwrap_err(),
        "hf download exited 127: exec_argv() failed to execute 'hf': No such file or directory\n"
    );
    // Rust-only bounds on runtime and output.
    let hf = fake_hf(&lab, "sleep 30");
    let quick = Limits {
        bytes: 16,
        timeout: Duration::from_millis(200),
    };
    let bounded = hf_download_with(hf.as_os_str(), quick, &canonical, "o/r", "f", &target);
    assert!(bounded.unwrap_err().contains("Deadline"));
}
