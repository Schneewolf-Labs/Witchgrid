//! Pure parsers for the macOS host probes. They hold no platform code, so
//! they build and are tested (and compared with the pinned v0.9.7 Hemlock
//! functions by `tests/run_macos_source.py`) on every platform. The thin
//! executors that feed them live behind `cfg(target_os = "macos")`.
//!
//! v0.9.7 references (commit `bf54c615…`):
//! - `agent/services.hml` `proc_runs_binary`, `is_our_uid`, `read_arg_after`
//!   and `process_alive` take a `ps` branch when `/proc/self` is absent.
//! - `agent/hardware.hml` `probe_gpus_metal` parses `system_profiler
//!   SPDisplaysDataType` and derives the unified-memory budget from RAM.
//!
//! Rust-only parsers (no v0.9.7 counterpart): `KERN_PROCARGS2`, `lsof -t`
//! and `netstat -an -p tcp`, used for the identity and listener evidence
//! the Rust supervisor requires before adopting or signalling a group.

use serde::Serialize;

use crate::inventory::unmanaged::hemlock_i32;

/// v0.9.7 `APPLE_METAL_RAM_FRACTION`.
pub const APPLE_METAL_RAM_FRACTION: f64 = 0.66;

/// Hemlock `string.trim()`: space, tab, LF and CR only.
fn trim(text: &str) -> &str {
    text.trim_matches([' ', '\t', '\n', '\r'])
}

// ---------------------------------------------------------------- ps ----

/// Output of one `ps -o <column>= -p <pid>` run as v0.9.7 sees it: `None`
/// when `exec_argv` threw (no `ps`) or the exit code was nonzero.
pub type PsOutput<'a> = Option<&'a str>;

/// v0.9.7 `proc_runs_binary` (no-proc branch): `ps -o command= -p PID`
/// output contains `binary` anywhere.
pub fn ps_runs_binary(command: PsOutput<'_>, binary: &str) -> bool {
    command.is_some_and(|output| output.contains(binary))
}

/// v0.9.7 `is_our_uid` (no-proc branch): `i32(ps -o uid= output.trim())`
/// equals `uid`; a conversion error is `false`.
pub fn ps_uid_matches(uid_column: PsOutput<'_>, uid: i32) -> bool {
    uid_column.and_then(|output| hemlock_i32(trim(output))) == Some(uid)
}

/// v0.9.7 `read_arg_after` (no-proc branch): split the trimmed command on
/// single spaces (runs of spaces give empty tokens) and return the token
/// after the first exact `name`. Lossy for arguments containing spaces.
pub fn ps_arg_after<'a>(command: PsOutput<'a>, name: &str) -> Option<&'a str> {
    let parts: Vec<&str> = trim(command?).split(' ').collect();
    parts
        .windows(2)
        .find(|pair| pair[0] == name)
        .map(|pair| pair[1])
}

/// v0.9.7 `process_alive` (no-proc branch): the trimmed `ps -o state=`
/// column is nonempty and its first character is neither `Z` (zombie) nor
/// `T` (stopped).
pub fn ps_state_alive(state: PsOutput<'_>) -> bool {
    state
        .map(trim)
        .and_then(|state| state.chars().next())
        .is_some_and(|first| first != 'Z' && first != 'T')
}

/// v0.9.7's per-PID `ps` arguments after `argv[0]`:
/// `ps -o <column>= -p <pid>`.
pub fn ps_column_args(pid: i32, column: &str) -> [String; 4] {
    [
        "-o".to_owned(),
        format!("{column}="),
        "-p".to_owned(),
        pid.to_string(),
    ]
}

/// The space-separated argv `ps -o command=` shows, as v0.9.7's
/// `read_arg_after` splits it (Rust uses token 0 as argv[0]).
pub fn ps_argv(command: &str) -> Vec<&str> {
    trim(command).split(' ').collect()
}

/// One row of `ps -ax -ww -o pid=,uid=,state=,command=`: the per-process
/// columns the v0.9.7 predicates read, so one snapshot answers them all.
#[derive(Debug, PartialEq, Eq)]
pub struct PsRow<'a> {
    pub pid: i32,
    pub uid: &'a str,
    pub state: &'a str,
    pub command: &'a str,
}

/// Parse a `pid= uid= state= command=` snapshot. The first three columns
/// are whitespace-separated; the command is the rest of the line. Rows
/// with a non-numeric PID are skipped.
pub fn parse_ps_table(output: &str) -> Vec<PsRow<'_>> {
    output
        .lines()
        .filter_map(|line| {
            let line = line.trim_start_matches([' ', '\t']);
            let (pid, rest) = line.split_once([' ', '\t'])?;
            let rest = rest.trim_start_matches([' ', '\t']);
            let (uid, rest) = rest.split_once([' ', '\t'])?;
            let rest = rest.trim_start_matches([' ', '\t']);
            let (state, command) = rest.split_once([' ', '\t']).unwrap_or((rest, ""));
            Some(PsRow {
                pid: pid.parse().ok().filter(|pid| *pid > 0)?,
                uid,
                state,
                command: command.trim_start_matches([' ', '\t']),
            })
        })
        .collect()
}

// ----------------------------------------------------------- Metal ----

/// The single unified-memory GPU v0.9.7 reports on Apple Silicon, in its
/// key order. It has no power or temperature keys (consumers read null).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MetalGpu {
    pub index: i32,
    pub name: String,
    pub total_mb: i32,
    pub free_mb: i32,
    pub uuid: &'static str,
}

/// The first `Chipset Model:` value that names an Apple chip (discrete
/// AMD/NVIDIA/Intel GPUs on Intel Macs are skipped).
pub fn parse_metal_chipset(output: &str) -> Option<&str> {
    output.split('\n').map(trim).find_map(|line| {
        let rest = trim(line.strip_prefix("Chipset Model:")?);
        rest.starts_with("Apple ").then_some(rest)
    })
}

/// v0.9.7 `probe_gpus_metal(ram_total_mb, ram_free_mb)`. `output` is
/// `None` when `system_profiler` could not run or exited nonzero.
pub fn metal_gpus(output: Option<&str>, ram_total_mb: i32, ram_free_mb: i32) -> Vec<MetalGpu> {
    let Some(chipset) = output
        .filter(|output| !output.is_empty())
        .and_then(parse_metal_chipset)
    else {
        return Vec::new();
    };
    // Hemlock `i32(f64)` truncates toward zero.
    let total_mb = (f64::from(ram_total_mb) * APPLE_METAL_RAM_FRACTION) as i32;
    let free_mb = ((f64::from(ram_free_mb) * APPLE_METAL_RAM_FRACTION) as i32).min(total_mb);
    vec![MetalGpu {
        index: 0,
        name: chipset.to_owned(),
        total_mb,
        free_mb,
        uuid: "metal-0",
    }]
}

/// v0.9.7 `probe_gpus`: the NVIDIA-then-AMD list when it is nonempty;
/// only otherwise the Metal fallback, so `system_profiler` (the closure's
/// output, `None` when it could not run or exited nonzero) is consulted
/// only on hosts without those GPUs.
pub fn gpus_or_metal(
    vendor: Vec<serde_json::Value>,
    ram_total_mb: i32,
    ram_free_mb: i32,
    system_profiler: impl FnOnce() -> Option<String>,
) -> Vec<serde_json::Value> {
    if !vendor.is_empty() {
        return vendor;
    }
    let output = system_profiler();
    metal_gpus(output.as_deref(), ram_total_mb, ram_free_mb)
        .into_iter()
        .filter_map(|gpu| serde_json::to_value(gpu).ok())
        .collect()
}

// ------------------------------------------------------------ memory ----

/// `host_statistics64(HOST_VM_INFO64)` fields the Hemlock runtime reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VmSample {
    pub free_count: u32,
    pub inactive_count: u32,
    pub page_size: u64,
}

/// Hemlock 2.16.0 `free_memory()` on macOS: `(free + inactive) pages ×
/// host page size`, or `hw.memsize / 10` when `host_statistics64` fails.
pub fn free_memory_bytes(memsize: i64, vm: Option<VmSample>) -> Option<i64> {
    match vm {
        Some(vm) => (i64::from(vm.free_count) + i64::from(vm.inactive_count))
            .checked_mul(i64::try_from(vm.page_size).ok()?),
        None => Some(memsize / 10),
    }
}

// ----------------------------------------------- Rust-only evidence ----

/// `sysctl(KERN_PROCARGS2)` contents: the exec path, argv and the
/// environment (up to the first empty string, before the apple strings).
#[derive(Debug, PartialEq, Eq)]
pub struct ProcArgs<'a> {
    pub exec_path: &'a [u8],
    pub argv: Vec<&'a [u8]>,
    pub env: Vec<&'a [u8]>,
}

/// Parse a `KERN_PROCARGS2` buffer: native-endian `int argc`, the exec
/// path, NUL padding, `argc` NUL-terminated arguments, then environment
/// strings. Truncated or inconsistent buffers are refused.
pub fn parse_procargs2(raw: &[u8]) -> Option<ProcArgs<'_>> {
    let argc = i32::from_ne_bytes(raw.get(..4)?.try_into().ok()?);
    let argc = usize::try_from(argc).ok()?;
    let mut rest = &raw[4..];
    let end = rest.iter().position(|&b| b == 0)?;
    let exec_path = &rest[..end];
    rest = &rest[end..];
    let start = rest.iter().position(|&b| b != 0)?;
    rest = &rest[start..];
    let mut argv = Vec::with_capacity(argc.min(4096));
    for _ in 0..argc {
        let end = rest.iter().position(|&b| b == 0)?;
        argv.push(&rest[..end]);
        rest = &rest[end + 1..];
    }
    let mut env = Vec::new();
    while let Some(end) = rest.iter().position(|&b| b == 0) {
        if end == 0 {
            break;
        }
        env.push(&rest[..end]);
        rest = &rest[end + 1..];
    }
    Some(ProcArgs {
        exec_path,
        argv,
        env,
    })
}

/// The path in a `vnode_info_path.vip_path` (`PROC_PIDVNODEPATHINFO`):
/// NUL-terminated within the whole `MAXPATHLEN` (1024-byte) field.
///
/// libc declares the field as `[[c_char; 32]; 32]` rather than
/// `[c_char; 1024]`, so the outer `len()` is 32 rows, not 1024 bytes; the
/// path must be read from the flattened field. `None` when there is no NUL
/// anywhere in the field.
pub fn vnode_path<const ROW: usize, const ROWS: usize>(
    raw: &[[std::ffi::c_char; ROW]; ROWS],
) -> Option<&[u8]> {
    let flat: &[std::ffi::c_char] = raw.as_flattened();
    let end = flat.iter().position(|&c| c == 0)?;
    // SAFETY: c_char and u8 have the same size and alignment, and
    // `end <= flat.len()` bytes of `flat` are initialised and borrowed for
    // the lifetime of `raw`.
    Some(unsafe { std::slice::from_raw_parts(flat.as_ptr().cast::<u8>(), end) })
}

/// `lsof -t` output: one PID per line. `None` for any malformed line, so
/// callers fail closed rather than skip evidence.
pub fn parse_lsof_pids(output: &str) -> Option<Vec<i32>> {
    output
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(|line| line.parse().ok().filter(|pid| *pid > 0))
        .collect()
}

/// Whether macOS `netstat -an -p tcp` lists a TCP socket in `LISTEN` on
/// `port` (any address family; the port follows the last `.`).
pub fn netstat_has_listener(output: &str, port: u16) -> bool {
    output.lines().any(|line| {
        let fields: Vec<&str> = line.split_ascii_whitespace().collect();
        fields.len() >= 6
            && fields[0].starts_with("tcp")
            && fields.last() == Some(&"LISTEN")
            && fields[3]
                .rsplit_once('.')
                .and_then(|(_, p)| p.parse::<u16>().ok())
                == Some(port)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ps_predicates_follow_v097_no_proc_branches() {
        let cmd = Some("/opt/llama-server -m /m/a b.gguf --port 18080  --host x\n");
        assert!(ps_runs_binary(cmd, "llama-server"));
        assert!(!ps_runs_binary(cmd, "sd-server"));
        assert!(!ps_runs_binary(None, "llama-server"));
        assert_eq!(ps_arg_after(cmd, "--port"), Some("18080"));
        assert_eq!(ps_arg_after(cmd, "-m"), Some("/m/a"));
        // Two spaces leave an empty token after 18080.
        assert_eq!(ps_arg_after(cmd, "18080"), Some(""));
        assert_eq!(ps_arg_after(cmd, "x"), None);
        assert_eq!(ps_arg_after(None, "--port"), None);
        assert!(ps_uid_matches(Some("  501\n"), 501));
        assert!(!ps_uid_matches(Some("501"), 0));
        assert!(!ps_uid_matches(Some("five"), 501));
        assert!(!ps_uid_matches(Some(""), 0));
        assert!(!ps_uid_matches(None, 501));
        for (state, alive) in [
            (Some("Ss\n"), true),
            (Some("R+"), true),
            (Some("U"), true),
            (Some("Z"), false),
            (Some(" T+\n"), false),
            (Some("\n"), false),
            (None, false),
        ] {
            assert_eq!(ps_state_alive(state), alive, "{state:?}");
        }
    }

    #[test]
    fn ps_table_keeps_the_command_verbatim() {
        let rows = parse_ps_table(
            "  1     0 Ss   /sbin/launchd\n\
             4242   501 S+   /a b/llama-server --port 1\n\
             junk\n\
             77 501 Z\n\
             x 501 S y\n",
        );
        assert_eq!(
            rows,
            [
                PsRow {
                    pid: 1,
                    uid: "0",
                    state: "Ss",
                    command: "/sbin/launchd"
                },
                PsRow {
                    pid: 4242,
                    uid: "501",
                    state: "S+",
                    command: "/a b/llama-server --port 1"
                },
                PsRow {
                    pid: 77,
                    uid: "501",
                    state: "Z",
                    command: ""
                },
            ]
        );
        assert_eq!(ps_argv(rows[1].command)[0], "/a");
    }

    #[test]
    fn metal_budget_and_chipset_selection() {
        let sp = "Graphics/Displays:\n\n    Apple M3 Pro:\n\n      Chipset Model: Apple M3 Pro\n      Type: GPU\n";
        let gpus = metal_gpus(Some(sp), 36864, 20000);
        assert_eq!(
            gpus,
            [MetalGpu {
                index: 0,
                name: "Apple M3 Pro".into(),
                total_mb: 24330,
                free_mb: 13200,
                uuid: "metal-0"
            }]
        );
        assert_eq!(
            serde_json::to_string(&gpus[0]).unwrap(),
            r#"{"index":0,"name":"Apple M3 Pro","total_mb":24330,"free_mb":13200,"uuid":"metal-0"}"#
        );
        // free is capped at total.
        assert_eq!(metal_gpus(Some(sp), 100, 200)[0].free_mb, 66);
        let intel = "      Chipset Model: Intel Iris Plus Graphics\n      Chipset Model: AMD Radeon Pro 5500M\n";
        assert!(metal_gpus(Some(intel), 16384, 8000).is_empty());
        assert!(metal_gpus(Some(""), 16384, 8000).is_empty());
        assert!(metal_gpus(None, 16384, 8000).is_empty());
        assert!(metal_gpus(Some("Chipset Model:Apple"), 1, 1).is_empty());
    }

    #[test]
    fn metal_is_consulted_only_without_vendor_gpus() {
        let vendor = vec![serde_json::json!({"index": 0, "uuid": "GPU-0"})];
        let got = gpus_or_metal(vendor.clone(), 1000, 1000, || unreachable!());
        assert_eq!(got, vendor);
        let sp = || Some("Chipset Model: Apple M1\n".to_owned());
        let got = gpus_or_metal(Vec::new(), 1000, 500, sp);
        assert_eq!(
            got,
            [
                serde_json::json!({"index": 0, "name": "Apple M1", "total_mb": 660, "free_mb": 330, "uuid": "metal-0"})
            ]
        );
        assert!(gpus_or_metal(Vec::new(), 1000, 500, || None).is_empty());
        assert_eq!(ps_column_args(42, "state"), ["-o", "state=", "-p", "42"]);
    }

    #[test]
    fn free_memory_matches_the_hemlock_runtime() {
        let vm = VmSample {
            free_count: 1000,
            inactive_count: 24,
            page_size: 16384,
        };
        assert_eq!(free_memory_bytes(1 << 34, Some(vm)), Some(1024 * 16384));
        assert_eq!(free_memory_bytes(1000, None), Some(100));
    }

    #[test]
    fn procargs2_layout() {
        let mut raw = 2i32.to_ne_bytes().to_vec();
        raw.extend_from_slice(b"/usr/bin/x\0\0\0\0/usr/bin/x\0--port 1\0A=1\0B=\0\0ptr_munge=\0");
        let args = parse_procargs2(&raw).unwrap();
        assert_eq!(args.exec_path, b"/usr/bin/x");
        assert_eq!(args.argv, [&b"/usr/bin/x"[..], b"--port 1"]);
        assert_eq!(args.env, [&b"A=1"[..], b"B="]);
        // argc larger than the strings present is refused.
        let mut short = 3i32.to_ne_bytes().to_vec();
        short.extend_from_slice(b"/x\0/x\0a\0");
        assert_eq!(parse_procargs2(&short), None);
        assert_eq!(parse_procargs2(b"\x01\0"), None);
        assert_eq!(parse_procargs2(&(-1i32).to_ne_bytes()), None);
    }

    #[test]
    fn lsof_and_netstat() {
        assert_eq!(parse_lsof_pids("12\n 34 \n\n"), Some(vec![12, 34]));
        assert_eq!(parse_lsof_pids(""), Some(vec![]));
        assert_eq!(parse_lsof_pids("12\nlsof: WARNING\n"), None);
        assert_eq!(parse_lsof_pids("0\n"), None);
        let netstat = "Active Internet connections (including servers)\n\
Proto Recv-Q Send-Q  Local Address          Foreign Address        (state)\n\
tcp4       0      0  127.0.0.1.8766         *.*                    LISTEN\n\
tcp46      0      0  *.18080                *.*                    LISTEN\n\
tcp6       0      0  fe80::1%lo0.5000       *.*                    LISTEN\n\
tcp4       0      0  10.0.0.2.51000         10.0.0.9.9000          ESTABLISHED\n\
udp4       0      0  *.9999                 *.*\n";
        for (port, listening) in [
            (8766, true),
            (18080, true),
            (5000, true),
            (51000, false),
            (9000, false),
            (9999, false),
            (80, false),
        ] {
            assert_eq!(netstat_has_listener(netstat, port), listening, "{port}");
        }
    }

    /// libc's `vnode_info_path.vip_path` shape (`[[c_char; 32]; 32]`).
    fn vip_path(path: &[u8]) -> [[std::ffi::c_char; 32]; 32] {
        let mut raw = [[0 as std::ffi::c_char; 32]; 32];
        for (i, &byte) in path.iter().enumerate() {
            raw[i / 32][i % 32] = byte as std::ffi::c_char;
        }
        raw
    }

    #[test]
    fn vnode_path_reads_the_whole_maxpathlen_field() {
        // Shorter than one 32-byte row.
        assert_eq!(vnode_path(&vip_path(b"/tmp")), Some(&b"/tmp"[..]));
        // A CI runner's cwd: longer than one row (the macOS CI failure).
        let long = b"/Users/runner/work/Witchgrid/Witchgrid/rust-agent";
        assert!(long.len() > 32);
        assert_eq!(vnode_path(&vip_path(long)), Some(&long[..]));
        // Exactly one row: the NUL is the first byte of row two.
        let row = [b'a'; 32];
        assert_eq!(vnode_path(&vip_path(&row)), Some(&row[..]));
        // 1023 bytes + NUL fills the field.
        let max = [b'b'; 1023];
        assert_eq!(vnode_path(&vip_path(&max)), Some(&max[..]));
        // No NUL anywhere in the 1024 bytes: refused.
        assert_eq!(vnode_path(&vip_path(&[b'c'; 1024])), None);
        assert_eq!(vnode_path(&vip_path(b"")), Some(&b""[..]));
    }
}
