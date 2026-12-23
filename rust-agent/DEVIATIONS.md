# Intentional differences from v0.9.7

Where the Rust agent and CP behave differently from v0.9.7 on purpose. The bar (Nina, 2026-12-22): the same features as v0.9.7, and better behavior. v0.9.7 defects that were reproduced get fixed, not carried. Short IDs (C-numbers) are the ones code comments and tests cite. The approval history and the old per-row evidence are in git ([03e3352](https://github.com/Schneewolf-Labs/Witchgrid/blob/03e3352/rust-agent/DEVIATIONS.md)). Tests are listed in [PARITY.md](PARITY.md) and [rust-cp/PARITY.md](../rust-cp/PARITY.md).

## Headline items

| ID | What differs | Why it's better | What an operator might notice |
| --- | --- | --- | --- |
| C30 (reversed) | **Version reporting.** The goal is to report the real version. **The code doesn't do that yet:** the agent reports `witchgrid-rust-agent/0.1.0` (the crate version) and the CP reports `0.9.7` on `/healthz`, in MCP `serverInfo` and in its startup log `witchgrid control plane 0.9.7 (rust)` (issue #72). | You can tell which build is running. | A version-drift badge for Rust agents on `/ui/nodes`. A Rust CP looks like v0.9.7 to clients. |
| C42 | **Exec-wrapper rows fail closed at a swap.** The Rust agent won't adopt or stop a row that v0.9.7 created through an exec wrapper (`#!/bin/sh … exec`). The row is listed `alive=false` with an `identity_error`, and a stop gets 409. | The agent can't verify the process identity, so it never signals a process it can't prove is its own. | After a v0.9.7 → Rust swap, restart those services under Rust. On merlin, wan-host and bubbles were restarted. |
| C11, C49 | **Shared-LoRA member ports.** A member proxy binds `WITCHGRID_AGENT_HOST`, the same address the agent API binds. The default is `0.0.0.0`, as in v0.9.7, which always binds `0.0.0.0`. Each member port serves at most 256 connections at once (since ea0278f); clients past that wait in the listen backlog. The internal llama-server stays on loopback in both. | Member ports follow the operator's bind choice, and a flood can't open unbounded tasks. | No change with the default host. With a specific `WITCHGRID_AGENT_HOST`, member ports listen only on that address, so a consumer on `127.0.0.1` can't reach a LAN-only bind. Earlier docs said "loopback member proxies"; that is only true for a loopback agent host. |
| C5 (log_path) | **Service logs live in the data dir.** New services log to `<WITCHGRID_DATA_DIR>/witchgrid-<id>.log`, or to the CWD if that is unset. v0.9.7 uses `/tmp/witchgrid-<id>.log`. | Logs survive `/tmp` cleaning and avoid a world-writable directory. | `log_path` in `/services` and in spawn replies points at the data dir. Rows created by v0.9.7 keep their `/tmp` path and are still read from there. |
| C2, C27, C33, C49, C50 | **Bounded resources.** The agent and CP HTTP servers have a 30 s header read limit, 1024 connections and a bounded lingering close (≤ 4 MiB, 2 s). Agent: 30 s body deadline (408), 2 MiB JSON cap, 431 for >~400 KiB of headers or >100 fields. Member port: 300 s request deadline, 64 MiB body. CP: 32 MiB request bodies, 64 MiB buffered upstream bodies, HF curl output capped at 64 MiB and scanned in linear time. Probes: 2 s / 64 KiB. Install tools: 6 h, 64 MiB. `hf`: 24 h, 64 MiB. | One slow or hostile client or tool can't pin memory, tasks or threads. | A stalled upload gets 408 instead of hanging. Oversized requests get 413, 431 or 502 instead of being truncated. |
| C2, C21, C27, C1, C13 | **Strict parsing and canonical reason phrases.** Bad or conflicting `Content-Length` → 400, chunked bodies decoded, 415 without a JSON `Content-Type`, duplicate or NUL JSON keys → 422, no body on HEAD/204/304. Invalid startup config exits 1 at boot. Install tag and flavor are validated. The CP writes canonical reason phrases (`401 Unauthorized`, not `401 OK`; C24). **The agent still writes `401 OK`** (`src/auth.rs`, kept byte-equal to v0.9.7). | Requests are never half-applied or misread. Status lines are what HTTP tools expect. | Clients that sent malformed requests now get 4xx. A different status line in CP logs. |

## Agent

| ID | What differs | Why it's better | What an operator might notice |
| --- | --- | --- | --- |
| C3 | Inventory collectors degrade a field instead of exiting or stopping heartbeats. Unmanaged kill is stricter: 409 for group members, 403 for other users, pidfd re-verify. | One bad `nvidia-smi` line no longer takes the node offline. | RAM 0 or missing GPUs in a report instead of a dead node. |
| C4 | Symlinked local declarations are refused, directory trust is re-checked at spawn, an unreadable file is reported. | Declarations can't be swapped out from under the check. | A declaration error in `/local-services` instead of a crash. |
| C5 | An occupied port or one below 1024 is refused before launch (409/400). A failed DB publish kills the launched group. | No orphan processes, no port fights. | 409 instead of 502 on a port conflict. |
| C6 | Log tail works past 2 GiB, stays capped at 32 KiB on a growing log, and a FIFO returns empty at once. | Large logs are readable, and the request never blocks. | Log tails on huge logs instead of empty bodies. |
| C7, C8 | Stop honors the full requested grace, with no 15 s watchdog SIGKILL mid-drain. A 1 s tick reaps leader-gone groups. No bare-PGID signal. 2 s wait after KILL. | Long drains (WAN renders) finish cleanly. | Stops with a long `grace_s` take as long as asked. |
| C9 | Stricter orphan identity: exe, argv, UIDs, session and listener must match. In-flight stops are never re-adopted. | A different build at another path is not adopted by mistake. | Fewer `[adopt]` lines for llama-servers the agent didn't start. |
| C10 | Engine children don't inherit `WITCHGRID_SHARED_SECRET`. CUDA env is per child. Non-string `extra_flags` → 400. | The secret stays out of workload environments. | None. String `extra_flags` still pass through raw (issue #71). |
| C11 | Member port: unpinnable generation bodies → 400. Percent-encoded paths or control bytes in the head → 400. The port is checked before the server starts (409). | Closes adapter-pin and 403 bypasses. | 400 for odd clients on member ports. |
| C14 | https peer pulls work (rustls, fail-closed trust). Userinfo or non-LAN peers → 400. Short streams are never published. Same-target pulls are serialized. | v0.9.7 never completes an https pull, and could publish a truncated file. | https peers work. Truncated pulls show as errors. |
| C15, C16 | A structured `__version` is refused before launch. The nested `keys` listing fingerprint differs (v0.9.7 answers 500). | No leaked process, no crashed listing. | None in normal use. |
| C17, C20 | Refuses to start while another process holds the agent DB. Adds a `rust_local_identity` table and `rust-agent.lock`. | No second writer, and a restored backup doesn't respawn onto busy ports. | The agent exits 1 if v0.9.7 is still running. |
| C18 | Kernels < 6.9 use a verified `kill(-pgid)` fallback instead of pidfd group signals. | Supports 6.8 hosts safely. A small PGID-reuse window remains. | One startup log line naming the fallback (merlin, kernel 6.8.0). |
| C19 | Inspect CLI refuses a FIFO and caps key/string sizes. | Can't hang or exhaust memory on hostile files. | Errors on non-regular files. |

## Control plane

| ID | What differs | Why it's better | What an operator might notice |
| --- | --- | --- | --- |
| C22, C54 | The stop proxy forwards `grace_s` and `report`. The RPC budget is max(60 s, grace + 30 s), capped at 15 min, with `grace_s` read the way the agent reads it. | CP stops can drain instead of being SIGKILLed at 10 s. | Long stops through the CP succeed instead of returning 502. |
| C25 | JSON keys are sorted in non-profile bodies and stored JSON columns. | Deterministic output. | Different key order in JSON responses. |
| C26, C45, C52 | https agent URLs work. `agent_url` userinfo → 400. IP-literal LAN checks use the real address, and RPCs connect only to resolved LAN addresses. | Closes bearer-leak tricks at register. | Odd `agent_url` spellings are refused at register. |
| C28, C44 | The stop RPC bounds TCP connect. Hung agents get the full 60 s RPC deadline (v0.9.7 gives up at 20 s). | Deadlines are what the source intends. | Slower failure against a hung agent. |
| C29 | `curl_auth.cfg` is never written, and a stale copy is deleted at boot. The bearer stays in-process. | The secret is never on disk. | The file disappears from the data dir. |
| C31, C32, C43 | SSE and `/events` use chunked framing. The upstream is closed when the client leaves. A slow client slows the upstream (backpressure). | No runaway generation after a disconnect, and no unbounded buffering. | `transfer-encoding: chunked` on streams. |
| C34, C36, C46 | `/metrics` labels are escaped. Dashboard numeric slots, `onclick` strings and links are escaped (http(s) only). HF card image hosts are checked strictly. | Closes series forgery and dashboard injection. | None for well-formed data. |
| C35 | A failing bench completion stops its service. | No leaked bench services. | None. |
| C41 | Fan-outs run concurrently (merge order unchanged). Bounded GPU subset search above 16 GPUs. Backup path bound as a parameter. | Faster dashboards. Bounded work. | Faster `/services` and `/ui/*`. |
| C47 | Concurrent cold starts of one profile share one spawn. | No duplicate spawns or port collisions. | One instance per cold start. |
| C51 | Shutdown ends `/events` at once, drains in-flight requests for up to 10 s, then checkpoints the WAL. | Clean, bounded restarts. | Restarts take up to 10 s. |
| C53 | DB backup runs on its own read-only connection. | Requests aren't stalled during a backup. | None. |
| C55-C60 | A malformed agent or profile value no longer turns `/ui/profiles`, `/ui/nodes`, `/ui/services`, `/ui/transfers` or `/metrics` into a fleet-wide 500. | One bad node can't blank the dashboard. | Placeholders (`—`) where data is missing. |
| C61 | `/v1/llama` and bench wait up to 600 s for headers and stream gaps (v0.9.7: 20 s and 60 s). | Long non-streaming generations can be proxied. | Long requests succeed instead of 502. |

Old "rust-cp difference N" numbers in code comments map as follows: 1 → C24; 2 → C25; 3 → C26; 4, 9, 11-14, 18, 20, 28 → C27; 5, 10, 21, 24, 26, 27, 32 → C41; 6 → C28; 7 → C29; 8 → C30; 15, 23 → C31; 16 → C32; 17 → C43; 19 → C33; 22 → C34; 25 → C35; 29-31 → C36; 33 → C44; 34 → C45; 35 → C46.
