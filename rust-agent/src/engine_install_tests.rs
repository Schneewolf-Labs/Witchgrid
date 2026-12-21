use super::*;
use std::collections::HashMap;

struct Lab(PathBuf);

impl Lab {
    fn new(label: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "witchgrid-install-{label}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn s(&self) -> String {
        self.0.to_string_lossy().into_owned()
    }

    fn file(&self, rel: &str) {
        let path = self.0.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, "").unwrap();
    }
}

impl Drop for Lab {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Records argv; answers by argv[0] (or "argv0 argv1") from a table.
#[derive(Default)]
struct FakeTools {
    calls: Vec<Vec<String>>,
    answers: HashMap<String, Ran>,
    /// Files to create when a command (by "argv0 argv1") runs.
    creates: HashMap<String, String>,
}

impl FakeTools {
    fn answer(mut self, key: &str, exit_code: i32, stdout: &str, stderr: &str) -> Self {
        self.answers.insert(
            key.into(),
            Ran {
                exit_code,
                stdout: stdout.into(),
                stderr: stderr.into(),
            },
        );
        self
    }

    fn creates(mut self, key: &str, path: &str) -> Self {
        self.creates.insert(key.into(), path.into());
        self
    }
}

impl Tools for FakeTools {
    fn run(&mut self, argv: &[&str]) -> Ran {
        self.calls
            .push(argv.iter().map(|s| (*s).to_owned()).collect());
        let two = format!("{} {}", argv[0], argv.get(1).unwrap_or(&""));
        if let Some(path) = self.creates.get(&two).or_else(|| self.creates.get(argv[0])) {
            let path = Path::new(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, "binary!").unwrap();
        }
        self.answers
            .get(&two)
            .or_else(|| self.answers.get(argv[0]))
            .cloned()
            .unwrap_or_default()
    }
}

fn host(nvcc: bool, vulkan: bool, lab: &Lab) -> Host {
    let nvcc_path = lab.0.join("cuda/bin/nvcc");
    let header = lab.0.join("vulkan/vulkan.h");
    if nvcc {
        lab.file("cuda/bin/nvcc");
    }
    if vulkan {
        lab.file("vulkan/vulkan.h");
    }
    Host {
        nvcc: nvcc_path,
        vulkan_header: header,
    }
}

#[test]
fn install_root_for_home_and_fallback() {
    assert_eq!(
        install_root_for("/home/u", "llama-server"),
        "/home/u/.witchgrid/llama-server"
    );
    assert_eq!(install_root_for("", "piper"), "/var/lib/witchgrid/piper");
    assert_eq!(
        Engine::Sd.install_root("/h"),
        "/h/.witchgrid/sd-server".to_owned()
    );
}

#[test]
fn probe_binary_prefers_direct_candidates_then_children_in_order() {
    let lab = Lab::new("probe");
    let d = lab.s();
    let c = Engine::Whisper.candidates();
    assert_eq!(probe_binary(&d, c), None);
    lab.file("child/whisper-server");
    assert_eq!(
        probe_binary(&d, c),
        Some(format!("{d}/child/whisper-server"))
    );
    // Any direct candidate, even a later one, beats every child.
    lab.file("build/bin/server");
    assert_eq!(probe_binary(&d, c), Some(format!("{d}/build/bin/server")));
    // Earlier candidates win among the direct ones.
    lab.file("bin/server");
    assert_eq!(probe_binary(&d, c), Some(format!("{d}/bin/server")));
    // Directories count (release `exists`), dangling links do not.
    let lab = Lab::new("probe2");
    let d = lab.s();
    fs::create_dir_all(lab.0.join("piper")).unwrap();
    assert_eq!(
        probe_binary(&d, Engine::Piper.candidates()),
        Some(format!("{d}/piper"))
    );
    let lab = Lab::new("probe3");
    symlink(lab.0.join("missing"), lab.0.join("llama-server")).unwrap();
    assert_eq!(probe_binary(&lab.s(), Engine::Llama.candidates()), None);
    // Only one child level is searched.
    lab.file("a/b/llama-server");
    assert_eq!(probe_binary(&lab.s(), Engine::Llama.candidates()), None);
    assert_eq!(probe_binary("/nonexistent/witchgrid", &["x"]), None);
}

#[test]
fn resolve_current_falls_back_to_the_bare_name() {
    let lab = Lab::new("resolve");
    let root = lab.s();
    let c = Engine::Llama.candidates();
    assert_eq!(resolve_current(&root, c, "llama-server"), "llama-server");
    fs::create_dir_all(lab.0.join("b1")).unwrap();
    symlink(lab.0.join("b1"), lab.0.join("current")).unwrap();
    assert_eq!(resolve_current(&root, c, "llama-server"), "llama-server");
    lab.file("b1/llama-b1/llama-server");
    assert_eq!(
        resolve_current(&root, c, "llama-server"),
        format!("{root}/current/llama-b1/llama-server")
    );
}

#[test]
fn list_installs_skips_current_and_non_directories() {
    let lab = Lab::new("list");
    let root = lab.s();
    let c = Engine::Llama.candidates();
    assert!(list_installs_at(&format!("{root}/missing"), c, "x").is_empty());
    lab.file("b1/build/bin/llama-server");
    fs::create_dir_all(lab.0.join("empty")).unwrap();
    lab.file("stray.tar.gz");
    symlink(lab.0.join("b1"), lab.0.join("current")).unwrap();
    let current = resolve_current(&root, c, "llama-server");
    let mut got = list_installs_at(&root, c, &current);
    got.sort_by(|a, b| a.tag.cmp(&b.tag));
    assert_eq!(
        got,
        vec![
            Install {
                tag: "b1".into(),
                path: format!("{root}/b1"),
                binary: Some(format!("{root}/b1/build/bin/llama-server")),
                // `current` resolves through the link, so no install matches.
                is_current: false,
                has_binary: true,
            },
            Install {
                tag: "empty".into(),
                path: format!("{root}/empty"),
                binary: None,
                is_current: false,
                has_binary: false,
            },
        ]
    );
    let got = list_installs_at(&root, c, &format!("{root}/b1/build/bin/llama-server"));
    assert!(got.iter().any(|i| i.tag == "b1" && i.is_current));
    assert_eq!(
        serde_json::to_string(&got.iter().find(|i| i.tag == "empty").unwrap()).unwrap(),
        format!(
            r#"{{"tag":"empty","path":"{root}/empty","binary":null,"is_current":false,"has_binary":false}}"#
        )
    );
}

#[test]
fn flip_current_errors_and_resulting_links() {
    let lab = Lab::new("flip");
    let root = lab.s();
    let c = Engine::Sd.candidates();
    assert_eq!(
        flip_current(&root, "nope", c, "sd-server"),
        Err(format!("no install for tag 'nope' at {root}/nope"))
    );
    fs::create_dir_all(lab.0.join("empty")).unwrap();
    assert_eq!(
        flip_current(&root, "empty", c, "sd-server"),
        Err(format!(
            "install dir exists but no sd-server binary inside {root}/empty"
        ))
    );
    assert!(!lab.0.join("current").exists());
    lab.file("a/bin/sd-server");
    lab.file("b/sd-server");
    flip_current(&root, "a", c, "sd-server").unwrap();
    assert_eq!(
        fs::read_link(lab.0.join("current")).unwrap(),
        PathBuf::from(format!("{root}/a"))
    );
    // Replacing an existing link leaves exactly one `current`, no temp names.
    flip_current(&root, "b", c, "sd-server").unwrap();
    assert_eq!(
        fs::read_link(lab.0.join("current")).unwrap(),
        PathBuf::from(format!("{root}/b"))
    );
    let mut names: Vec<_> = fs::read_dir(&lab.0)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    assert_eq!(names, ["a", "b", "current", "empty"]);
    // A real `current` directory gets the link inside it, like `ln -sfn`.
    let lab = Lab::new("flipdir");
    let root = lab.s();
    lab.file("a/sd-server");
    fs::create_dir_all(lab.0.join("current")).unwrap();
    flip_current(&root, "a", c, "sd-server").unwrap();
    assert_eq!(
        fs::read_link(lab.0.join("current/a")).unwrap(),
        PathBuf::from(format!("{root}/a"))
    );
}

#[test]
fn schema_ddl_is_the_release_text_and_rows_round_trip() {
    assert_eq!(
        schema_sql("llama_cpp_installs"),
        "create table if not exists llama_cpp_installs (id text primary key,tag text not null,\
         flavor text not null,source_url text not null,target_dir text not null,\
         status text not null,bytes_downloaded integer default 0,bytes_total integer default 0,\
         error text,started_at text not null,completed_at text)"
    );
    let db = Connection::open_in_memory().unwrap();
    ensure_schemas(&db).unwrap();
    ensure_schemas(&db).unwrap();
    let tables: Vec<String> = db
        .prepare("select name from sqlite_master where type='table' order by name")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(
        tables,
        [
            "llama_cpp_installs",
            "piper_cpp_installs",
            "sd_cpp_installs",
            "whisper_cpp_installs"
        ]
    );
    let id = insert_queued(&db, Kind::Piper, "p1", "cpu", Kind::Piper.repo(), "/t/p1").unwrap();
    assert_eq!(id.len(), 16);
    apply_step(&db, Kind::Piper, &id, &Step::Status("cloning")).unwrap();
    apply_step(&db, Kind::Piper, &id, &Step::Complete(42)).unwrap();
    let old = insert_queued(&db, Kind::Piper, "old", "cpu", "u", "/t/old").unwrap();
    apply_step(&db, Kind::Piper, &old, &Step::Error("boom".into())).unwrap();
    db.execute(
        "update piper_cpp_installs set started_at = datetime('now','-2 hours') where id = ?",
        [&old],
    )
    .unwrap();
    let stuck = insert_queued(&db, Kind::Piper, "stuck", "cpu", "u", "/t/s").unwrap();
    apply_step(&db, Kind::Piper, &stuck, &Step::Status("building")).unwrap();
    db.execute(
        "update piper_cpp_installs set started_at = datetime('now','-3 hours') where id = ?",
        [&stuck],
    )
    .unwrap();
    let jobs: serde_json::Value =
        serde_json::from_str(&recent_jobs(&db, Kind::Piper).unwrap()).unwrap();
    // Old finished jobs drop out of the hour window; active ones never do.
    let tags: Vec<&str> = jobs
        .as_array()
        .unwrap()
        .iter()
        .map(|j| j["tag"].as_str().unwrap())
        .collect();
    assert_eq!(tags, ["p1", "stuck"]);
    assert_eq!(jobs[0]["status"], "complete");
    assert_eq!(jobs[0]["bytes_total"], 42);
    assert!(jobs[0]["completed_at"].is_string());
    let text = recent_jobs(&db, Kind::Piper).unwrap();
    assert!(text.starts_with(&format!(
        r#"[{{"id":"{id}","tag":"p1","flavor":"cpu","status""#
    )));
    // whisper/piper never treat downloading/extracting as active.
    assert!(!Kind::Whisper.recent_jobs_sql().contains("downloading"));
    assert!(Kind::Sd.recent_jobs_sql().contains("'extracting'"));
}

#[test]
fn error_tail_keeps_the_last_characters() {
    assert_eq!(error_tail("abcdef", 0), "abcdef");
    assert_eq!(error_tail("abcdef", 6), "abcdef");
    assert_eq!(error_tail("abcdef", 4), "cdef");
    assert_eq!(error_tail("ééééé", 2), "éé");
}

#[test]
fn pick_backend_with_injected_probes() {
    let lab = Lab::new("backend");
    let none = host(false, false, &lab);
    for (flavor, want) in [
        ("cuda", "cuda"),
        ("vulkan", "vulkan"),
        ("cpu", "cpu"),
        ("macos-arm64", "metal"),
    ] {
        let mut tools = FakeTools::default();
        assert_eq!(pick_backend(flavor, &none, &mut tools), want);
        assert!(tools.calls.is_empty());
    }
    let mut tools = FakeTools::default().answer("which", 1, "", "");
    assert_eq!(pick_backend("source", &none, &mut tools), "cpu");
    assert_eq!(tools.calls, [["which", "nvcc"]]);
    let mut tools = FakeTools::default().answer("which", 0, "  /opt/nvcc\n", "");
    assert_eq!(pick_backend("rocm", &none, &mut tools), "cuda");
    assert_eq!(detect_nvcc(&none, &mut tools).as_deref(), Some("/opt/nvcc"));
    let lab2 = Lab::new("backend2");
    let vulkan = host(false, true, &lab2);
    let mut tools = FakeTools::default().answer("which", 0, " \n", "");
    assert_eq!(pick_backend("source", &vulkan, &mut tools), "vulkan");
    let lab3 = Lab::new("backend3");
    let cuda = host(true, true, &lab3);
    let mut tools = FakeTools::default();
    assert_eq!(pick_backend("source", &cuda, &mut tools), "cuda");
    assert!(tools.calls.is_empty());
}

#[test]
fn cuda_arch_and_nproc_parsing() {
    let mut tools = FakeTools::default().answer("nvidia-smi", 0, "\n 8.9 \n7.5\n", "");
    assert_eq!(detect_cuda_arch(&mut tools), "89");
    assert_eq!(
        tools.calls[0],
        [
            "nvidia-smi",
            "--query-gpu=compute_cap",
            "--format=csv,noheader"
        ]
    );
    let mut tools = FakeTools::default().answer("nvidia-smi", 9, "8.9", "");
    assert_eq!(detect_cuda_arch(&mut tools), "86;89");
    let mut tools = FakeTools::default().answer("nvidia-smi", 0, ".\n\n", "");
    assert_eq!(detect_cuda_arch(&mut tools), "86;89");
    let mut tools = FakeTools::default().answer("nproc", 0, "12\n", "");
    assert_eq!(nproc_str(&mut tools), "12");
    let mut tools = FakeTools::default().answer("nproc", 127, "", "");
    assert_eq!(nproc_str(&mut tools), "8");
}

#[test]
fn asset_and_cmake_tables() {
    assert_eq!(
        llama_asset_url("b9124", "ubuntu-vulkan-x64"),
        "https://github.com/ggerganov/llama.cpp/releases/download/b9124/llama-b9124-bin-ubuntu-vulkan-x64.tar.gz"
    );
    let linux = "sd-master-602-bin-Linux-Ubuntu-24.04-x86_64";
    for (name, flavor, want) in [
        (format!("{linux}.zip"), "cpu", true),
        (format!("{linux}-vulkan.zip"), "cpu", false),
        (format!("{linux}-cuda12.zip"), "cpu", false),
        (format!("{linux}-cu12.zip"), "cpu", false),
        (format!("{linux}-rocm.zip"), "rocm", true),
        (format!("{linux}-vulkan.zip"), "vulkan", true),
        (format!("{linux}-vulkan.tar"), "vulkan", false),
        (format!("{linux}-cuda12.zip"), "cuda", false),
        ("sd-bin-Darwin-macOS-arm64.zip".into(), "macos-arm64", true),
        ("sd-bin-Linux-arm64.zip".into(), "cpu", false),
    ] {
        assert_eq!(sd_asset_matches(&name, flavor), want, "{name} {flavor}");
    }
    let lab = Lab::new("cmake");
    let cuda = host(true, false, &lab);
    let nvcc = cuda.nvcc.to_string_lossy().into_owned();
    let table = [
        (Kind::Llama, "cuda", vec!["-DGGML_CUDA=ON".to_owned()]),
        (Kind::Llama, "vulkan", vec!["-DGGML_VULKAN=ON".into()]),
        (Kind::Llama, "metal", vec![]),
        (Kind::Sd, "cuda", vec!["-DSD_CUDA=ON".into()]),
        (Kind::Sd, "vulkan", vec!["-DSD_VULKAN=ON".into()]),
        (Kind::Sd, "cpu", vec![]),
        (Kind::Whisper, "cuda", vec!["-DGGML_CUDA=1".into()]),
        (Kind::Whisper, "vulkan", vec!["-DGGML_VULKAN=1".into()]),
        (
            Kind::Whisper,
            "metal",
            vec!["-DGGML_METAL=1".into(), "-DWHISPER_COREML=1".into()],
        ),
        (Kind::Whisper, "cpu", vec![]),
        (Kind::Piper, "cuda", vec![]),
    ];
    for (kind, backend, mut want) in table {
        let mut tools = FakeTools::default().answer("nvidia-smi", 0, "8.6\n", "");
        if backend == "cuda" && kind != Kind::Piper {
            want.push(format!("-DCMAKE_CUDA_COMPILER={nvcc}"));
            want.push("-DCMAKE_CUDA_ARCHITECTURES=86".into());
        }
        assert_eq!(
            kind.cmake_flags(backend, &cuda, &mut tools),
            Ok(want),
            "{kind:?} {backend}"
        );
    }
    let lab2 = Lab::new("cmake2");
    let none = host(false, false, &lab2);
    let mut tools = FakeTools::default().answer("which", 1, "", "");
    assert!(
        Kind::Whisper
            .cmake_flags("cuda", &none, &mut tools)
            .unwrap_err()
            .starts_with("flavor=cuda but nvcc not found")
    );
    assert!(
        Kind::Llama
            .cmake_flags("cuda", &none, &mut tools)
            .unwrap_err()
            .starts_with("backend=cuda but nvcc not found")
    );
    for kind in Kind::ALL {
        assert_eq!(Kind::from_prefix(kind.prefix()), Some(kind));
    }
    assert_eq!(Kind::from_prefix("llama"), None);
}

#[test]
fn detect_flavor_table() {
    use Kind::*;
    for (kind, platform, arch, role, want) in [
        (Llama, "linux", "x86_64", "gpu", Some("ubuntu-vulkan-x64")),
        (Llama, "linux", "x86_64", "cpu", Some("ubuntu-x64")),
        (Sd, "linux", "x86_64", "gpu", Some("vulkan")),
        (Sd, "linux", "x86_64", "cpu", Some("cpu")),
        (Whisper, "linux", "x86_64", "gpu", Some("cuda")),
        (Whisper, "linux", "x86_64", "cpu", Some("cpu")),
        (Piper, "linux", "x86_64", "gpu", Some("cpu")),
        (Piper, "darwin", "arm64", "cpu", Some("macos-arm64")),
        (Llama, "darwin", "x86_64", "gpu", None),
        (Sd, "linux", "arm64", "cpu", None),
        // Decided: Hemlock's real Apple spelling (v0.9.7 answers null).
        (Llama, "macos", "arm64", "gpu", Some("macos-arm64")),
        (Sd, "macos", "arm64", "cpu", Some("macos-arm64")),
        (Whisper, "macos", "arm64", "gpu", Some("macos-arm64")),
        (Piper, "macos", "arm64", "cpu", Some("macos-arm64")),
        (Whisper, "macos", "x86_64", "gpu", None),
        (Llama, "linux", "aarch64", "gpu", None),
    ] {
        assert_eq!(kind.detect_flavor_for(platform, arch, role), want);
    }
}

#[test]
fn host_platform_uses_hemlock_spelling() {
    assert_eq!(host_platform("macos", "aarch64"), ("macos", "arm64"));
    assert_eq!(host_platform("macos", "x86_64"), ("macos", "x86_64"));
    assert_eq!(host_platform("linux", "x86_64"), ("linux", "x86_64"));
    assert_eq!(host_platform("linux", "aarch64"), ("linux", "aarch64"));
    // The compiled host resolves to the same detection as its spelling.
    let (os, arch) = host_platform(std::env::consts::OS, std::env::consts::ARCH);
    assert_eq!(
        Kind::Llama.detect_flavor("cpu"),
        Kind::Llama.detect_flavor_for(os, arch, "cpu")
    );
}

#[test]
fn sd_asset_resolution_errors() {
    let api = sd_release_api("t");
    let mut tools = FakeTools::default().answer("curl", 22, "", "curl: (22) 404\n");
    assert_eq!(
        sd_resolve_asset_url("t", "cpu", &mut tools),
        Err(format!(
            "GitHub API GET {api} failed (exit 22): tag may not exist. curl: (22) 404\n"
        ))
    );
    assert_eq!(
        tools.calls[0],
        [
            "curl",
            "-fsSL",
            "-H",
            "Accept: application/vnd.github+json",
            &api
        ]
    );
    let mut tools = FakeTools::default().answer("curl", 0, "<html>", "");
    assert_eq!(
        sd_resolve_asset_url("t", "cpu", &mut tools),
        Err("could not parse GitHub API response for tag t".into())
    );
    let body = r#"{"assets":[{"name":"x-Linux-x86_64-vulkan.zip","browser_download_url":"u1"},
        {"name":"x-Linux-x86_64.zip"},{"name":"y-Linux-x86_64.zip","browser_download_url":"u2"}]}"#;
    let mut tools = FakeTools::default().answer("curl", 0, body, "");
    assert_eq!(
        sd_resolve_asset_url("t", "cpu", &mut tools),
        Ok("u2".into())
    );
    let mut tools = FakeTools::default().answer("curl", 0, body, "");
    assert_eq!(
        sd_resolve_asset_url("t", "rocm", &mut tools),
        Err("no 'rocm' asset found in release t (assets exist but none matched; check flavor or tag)".into())
    );
}

fn run(
    kind: Kind,
    job: &Job,
    tag: &str,
    target: &str,
    host: &Host,
    tools: &mut FakeTools,
) -> Vec<Step> {
    let mut steps = Vec::new();
    run_job(kind, job, tag, target, host, tools, &mut |s| steps.push(s));
    steps
}

#[test]
fn source_job_argv_and_status_sequence() {
    let lab = Lab::new("source");
    let target = format!("{}/v1", lab.s());
    let none = host(false, false, &lab);
    let mut tools = FakeTools::default().answer("nproc", 0, "6\n", "").creates(
        "cmake --build",
        &format!("{target}/build/bin/whisper-server"),
    );
    let job = Job::Source {
        flavor: "vulkan".into(),
    };
    let steps = run(Kind::Whisper, &job, "v1", &target, &none, &mut tools);
    assert_eq!(
        steps,
        [
            Step::Status("cloning"),
            Step::Status("building"),
            Step::Complete(7)
        ]
    );
    let build = format!("{target}/build");
    let bin = format!("{target}/build/bin/whisper-server");
    let want: Vec<Vec<&str>> = vec![
        vec![
            "git",
            "clone",
            "--recursive",
            "https://github.com/ggml-org/whisper.cpp",
            &target,
        ],
        vec!["git", "-C", &target, "checkout", "-q", "v1"],
        vec![
            "git",
            "-C",
            &target,
            "submodule",
            "update",
            "--init",
            "--recursive",
        ],
        vec![
            "cmake",
            "-S",
            &target,
            "-B",
            &build,
            "-DCMAKE_BUILD_TYPE=Release",
            "-DWHISPER_BUILD_SERVER=ON",
            "-DWHISPER_BUILD_EXAMPLES=ON",
            "-DGGML_VULKAN=1",
        ],
        vec!["nproc"],
        vec![
            "cmake",
            "--build",
            &build,
            "--config",
            "Release",
            "-j",
            "6",
            "--target",
            "whisper-server",
        ],
        vec!["chmod", "+x", &bin],
    ];
    assert_eq!(tools.calls, want);

    // llama: no --recursive, no submodule; head-like tags skip checkout;
    // source auto-detect asks `which nvcc` twice (pick_backend + flags).
    let target = format!("{}/Main", lab.s());
    let mut tools = FakeTools::default()
        .answer("which", 0, "/opt/cuda/nvcc\n", "")
        .answer("nvidia-smi", 0, "8.9\n", "");
    let job = Job::Source {
        flavor: "source".into(),
    };
    let steps = run(Kind::Llama, &job, "Main", &target, &none, &mut tools);
    assert_eq!(
        steps.last(),
        Some(&Step::Error(format!(
            "build completed but no llama-server binary found under {target} (expected build/bin/llama-server)"
        )))
    );
    let names: Vec<String> = tools
        .calls
        .iter()
        .map(|c| c.iter().take(2).cloned().collect::<Vec<_>>().join(" "))
        .collect();
    assert_eq!(
        names,
        [
            "git clone",
            "which nvcc",
            "which nvcc",
            "nvidia-smi --query-gpu=compute_cap",
            "cmake -S",
            "nproc",
            "cmake --build"
        ]
    );
    assert_eq!(tools.calls[0].len(), 4);
    assert!(tools.calls[4].contains(&"-DLLAMA_BUILD_SERVER=ON".to_owned()));
    assert!(tools.calls[4].contains(&"-DCMAKE_CUDA_COMPILER=/opt/cuda/nvcc".to_owned()));
    assert!(tools.calls[6].contains(&"8".to_owned()));
}

#[test]
fn source_job_failure_points() {
    let lab = Lab::new("fail");
    let target = format!("{}/t", lab.s());
    let none = host(false, false, &lab);
    let job = Job::Source {
        flavor: "cpu".into(),
    };
    let long = format!("{}END", "x".repeat(900));
    let cases: Vec<(Kind, FakeTools, Step)> = vec![
        (
            Kind::Sd,
            FakeTools::default().answer("git clone", 128, "", &long),
            Step::Error(error_tail(&format!("git clone exit 128: {long}"), 400)),
        ),
        (
            Kind::Sd,
            FakeTools::default().answer("git -C", 1, "", "bad ref"),
            Step::Error(
                "git checkout 't' failed (not a valid ref; use a release tag like master-602-0665a7f, or 'head' to build the default branch)"
                    .into(),
            ),
        ),
        (
            Kind::Llama,
            FakeTools::default().answer("cmake -S", 1, "out", &long),
            Step::Error(error_tail(&format!("cmake configure exit 1: {long}"), 600)),
        ),
        (
            Kind::Piper,
            FakeTools::default().answer("cmake -S", 1, "", "e"),
            Step::Error("cmake configure exit 1: e\n(piper's build pulls onnxruntime via its own download script — needs curl + a working network)".into()),
        ),
        (
            Kind::Piper,
            FakeTools::default().answer("cmake --build", 2, "", &long),
            Step::Error(error_tail(&format!("cmake build exit 2: {long}"), 600)),
        ),
        (
            Kind::Whisper,
            FakeTools::default().answer("which", 1, "", ""),
            Step::Error("flavor=cuda but nvcc not found on PATH or /usr/local/cuda/bin (install CUDA toolkit, or use flavor=cpu/vulkan/source)".into()),
        ),
    ];
    for (i, (kind, mut tools, want)) in cases.into_iter().enumerate() {
        let job = if i == 5 {
            Job::Source {
                flavor: "cuda".into(),
            }
        } else {
            job.clone()
        };
        let steps = run(kind, &job, "t", &target, &none, &mut tools);
        assert_eq!(steps.last(), Some(&want), "case {i}");
        assert!(!steps.iter().any(|s| matches!(s, Step::Complete(_))));
    }
    // The submodule update result is ignored.
    let mut tools = FakeTools::default()
        .answer("git -C", 0, "", "")
        .creates("cmake --build", &format!("{target}/build/piper"));
    let steps = run(Kind::Piper, &job, "t", &target, &none, &mut tools);
    assert_eq!(steps.last(), Some(&Step::Complete(7)));
}

#[test]
fn prebuilt_job_paths() {
    let lab = Lab::new("prebuilt");
    let none = host(false, false, &lab);
    let target = format!("{}/b1", lab.s());
    let url = llama_asset_url("b1", "ubuntu-x64");
    let job = Job::Prebuilt { url: url.clone() };
    let mut tools = FakeTools::default().answer("curl", 22, "", "404");
    assert_eq!(
        run(Kind::Llama, &job, "b1", &target, &none, &mut tools),
        [
            Step::Status("downloading"),
            Step::Error("curl exit 22: 404".into())
        ]
    );
    assert_eq!(
        tools.calls,
        [["curl", "-fsSL", "-o", &format!("{target}.tar.gz"), &url]]
    );
    let mut tools = FakeTools::default().answer("tar", 2, "", "bad gzip");
    let steps = run(Kind::Llama, &job, "b1", &target, &none, &mut tools);
    assert_eq!(
        steps.last(),
        Some(&Step::Error("tar exit 2: bad gzip".into()))
    );
    assert_eq!(
        tools.calls[1],
        ["tar", "-xzf", &format!("{target}.tar.gz"), "-C", &target]
    );
    // tar "succeeds" without a binary; the target dir exists with mode 0755.
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(
        fs::metadata(&target).unwrap().permissions().mode() & 0o777,
        0o755
    );
    let mut tools = FakeTools::default();
    let steps = run(Kind::Llama, &job, "b1", &target, &none, &mut tools);
    assert_eq!(
        steps.last(),
        Some(&Step::Error(format!(
            "extracted tarball but no llama-server binary found under {target} (tried flat, build/bin, and llama-*/ layouts)"
        )))
    );
    // sd: zip + unzip + chmod, archive removed after success.
    let target = format!("{}/m1", lab.s());
    let archive = format!("{target}.zip");
    fs::write(&archive, "zip").unwrap();
    let mut tools = FakeTools::default().creates("unzip", &format!("{target}/sd-m1/bin/sd-server"));
    let job = Job::Prebuilt { url: "u".into() };
    let steps = run(Kind::Sd, &job, "m1", &target, &none, &mut tools);
    assert_eq!(
        steps,
        [
            Step::Status("downloading"),
            Step::Status("extracting"),
            Step::Complete(7)
        ]
    );
    let bin = format!("{target}/sd-m1/bin/sd-server");
    assert_eq!(tools.calls[1], ["unzip", "-o", &archive, "-d", &target]);
    assert_eq!(tools.calls[2], ["chmod", "+x", &bin]);
    assert!(!Path::new(&archive).exists());
}

#[test]
fn system_tools_report_spawn_failure_like_the_release() {
    let ran = SystemTools.run(&["/nonexistent/witchgrid-tool", "x"]);
    assert_eq!(ran.exit_code, 127);
    assert_eq!(
        ran.stderr,
        "exec_argv() failed to execute '/nonexistent/witchgrid-tool': No such file or directory\n"
    );
    let ran = SystemTools.run(&["sh", "-c", "echo out; echo err >&2; exit 3"]);
    assert_eq!(
        ran,
        Ran {
            exit_code: 3,
            stdout: "out\n".into(),
            stderr: "err\n".into()
        }
    );
}

#[test]
fn test_cuda_root_replaces_only_the_fixed_nvcc_probe() {
    let default = Host::default();
    for root in [None, Some(std::ffi::OsString::new())] {
        let host = Host::with_cuda_root(root);
        assert_eq!(host.nvcc, default.nvcc);
        assert_eq!(host.vulkan_header, default.vulkan_header);
    }
    assert_eq!(default.nvcc, PathBuf::from("/usr/local/cuda/bin/nvcc"));
    let lab = Lab::new("cuda-root");
    let host = Host::with_cuda_root(Some(lab.0.join("cuda").into_os_string()));
    assert_eq!(host.nvcc, lab.0.join("cuda/bin/nvcc"));
    assert_eq!(host.vulkan_header, default.vulkan_header);
    // Absent under the injected root: falls back to `which nvcc`, never the host path.
    let mut tools = FakeTools::default().answer("which", 1, "", "");
    assert_eq!(detect_nvcc(&host, &mut tools), None);
    assert_eq!(tools.calls, [["which", "nvcc"]]);
    lab.file("cuda/bin/nvcc");
    let mut tools = FakeTools::default();
    assert_eq!(
        detect_nvcc(&host, &mut tools),
        Some(lab.0.join("cuda/bin/nvcc").to_string_lossy().into_owned())
    );
    assert!(tools.calls.is_empty());
}
