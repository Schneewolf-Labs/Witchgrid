# Witchgrid

Orchestration + dashboard for self-hosted AI inference. The control plane that lets you stop SSH-ing into your GPU box to swap models — point your apps at one URL and let Witchgrid decide *what runs where, right now*.

For the case where you have a small fleet of CPU/GPU boxes and want to manage what's running where, what's loaded, and what's available — without hand-wiring each consumer to a hardcoded inference URL.

> **Status: Rust workspace — production.** Single-operator, LAN-first. In daily production use serving [flammen.ai](https://github.com/Schneewolf-Labs). Multi-node capacity-aware placement, auto-spawn, on-demand model management, a real-time dashboard (SSE-pushed, failure-first), a self-healing service supervisor, a first-class CPU/GPU toggle, a guided profile wizard, declarative GPU layouts, MCP server, and graceful WAL-checkpoint shutdown.

Built in Rust (MSRV 1.94, Cargo workspace at repo root). `witchgrid-cp`, `witchgrid-agent`, and `witchgrid-inspect` are standalone native binaries with **bundled SQLite** (via `rusqlite`) and **rustls** — no external SQLite or OpenSSL runtime packages needed. On Linux x86-64, the only dynamic deps are glibc (≥ 2.35, Ubuntu 22.04 floor) and `libgcc_s`. Deploy is a single tarball or binary swap + a systemd/launchd unit. (The legacy Hemlock implementation stays tagged at `v0.9.7` in git history.)

---

## What it does

- **Node registry + heartbeats** — every box runs an agent that reports hardware (GPU model, total/free VRAM via `nvidia-smi`, CPU, RAM, disk) on register and every 30 s. Stale (> 90 s) nodes drop out of placement.
- **Capacity-aware placement** — a GGUF metadata parser extracts model weights + KV-cache footprint at decision time; placement picks the (node, GPU set) that fits in live free VRAM. Tensor-split across GPUs when needed.
- **Auto-spawn & opt-in scale-to-zero** — `POST /v1/llama/{profile}/*` proxies to a running instance, or — if none — places + spawns one, waits for its `/health`, then completes the request. Profiles can optionally set `idle_timeout_secs` to reclaim VRAM when idle (respecting in-flight buffered and SSE requests) and re-warm on the next request.
- **Self-healing supervision** — the agent keeps its services as *desired state*: an **auto-restart watchdog** (default on, per-node toggle) respawns any service that dies, covering both crashes and host reboots, with crash-loop backoff. Orphan adoption re-attaches services that outlived an agent crash.
- **Multi-engine** — not just llama.cpp. Manages **`llama-server`** (chat/embeddings/vision), **`sabrewing`** (Schneewolf Labs safetensors C/CUDA engine with PLE-aware VRAM sizing), **`sd-server`** (stable-diffusion.cpp images), **`whisper-server`** (STT), and **`piper`** (TTS), each with a normalized profile — plus **`local`**: any HTTP service that is "a command + a port" (e.g. a Python venv), declared in a file on the agent and supervised like the rest (GPU pin, watchdog, re-adoption). The CP can only *name* a declared local service, never send a command; see [`agent/README.md`](agent/README.md#local-services-local-engine).
- **Shared-base LoRA serving** — profiles that run the same base GGUF with different LoRAs can opt in with `share_group`: one llama-server holds the base once with every member's adapter, each member keeps its own port (an agent-side proxy selects its adapter per request, SSE included), outputs are bit-identical to dedicated servers. Trade-off: different-adapter requests don't batch. See [`docs/shared-lora.md`](docs/shared-lora.md).
- **Model management** — agents scan model dirs into a per-node catalog (advertised by alias, so profiles stop pinning host paths); CP can pull from HuggingFace and distribute models peer-to-peer between nodes.
- **Intent-driven argv** — profiles declare normalized intents (`flash_attention: true`, `kv_cache_k: "q4_0"`, `context: 131072`); the agent translates each into the binary's actual flag form from its parsed `--help`, so one profile produces the right argv across llama.cpp versions.
- **Routing + OpenAI-compatible proxy + SSE** — direct `/resolve/{profile}` for resolve-then-connect consumers (CP stays off the data path), OpenAI-compatible root endpoints (`GET /v1/models`, `POST /v1/chat/completions`, `/v1/completions`, `/v1/embeddings` routing by `model` name or alias), or the `/v1/llama/{profile}/*` proxy — all with **SSE passthrough** (`stream:true` streams `text/event-stream` straight through).
- **Observability** — Prometheus `/metrics` (node liveness, per-GPU VRAM, watchdog state) + a live HTMX dashboard (nodes, services, profiles, capabilities, catalog, transfers, bench, declarative layout).
- **Declarative layout on measured VRAM** — agents attribute nvidia-smi memory to each service (pid + process group + descendants) and report it per GPU. `GET /api/layout` is the fleet as a document; `POST /api/layout/plan` turns an edited one into an ordered, capacity-safe list of patch/stop/start/restart steps (never over capacity − margin on any card or node RAM, only what changes, ports kept, blockers moved first, infeasible → which GPU/node and by how much); `POST /api/layout/apply` executes it step by step with health waits, verified stops, re-measurement + re-planning and rollback. Placements become sticky `pin`s honoured by spawns, auto-spawn, the watchdog and shared joins. See [`docs/operations.md`](docs/operations.md#declarative-layout).
- **MCP server** — the CP speaks the [Model Context Protocol](https://modelcontextprotocol.io) (`2025-06-18`) over Streamable HTTP at `POST /mcp`, exposing full fleet control via 49 tools, 12 static resources + 3 resource templates (`witchgrid://...`), and 4 built-in operator prompts (`fleet-triage`, `rebalance-layout`, `deploy-model`, `drain-node`), alongside reusable agent skills in [`skills/`](skills/). Point Claude (or any MCP client) at it to introspect and drive Witchgrid in natural language. Gated by the same shared bearer as the rest of the operator API.

## What it isn't

- **Not a job queue.** Consumers bring their own (pgmq, RabbitMQ, …). Witchgrid answers "where does this request go *now*," not "when does this job run."
- **Not a fine-tuning harness.** See [Merlina](https://github.com/Schneewolf-Labs/Merlina) — the intended composition is *Merlina trains, Witchgrid serves*.
- **Not Kubernetes.** Single-binary CP + lightweight agents over plain HTTP. No pods, no manifests, no networking abstractions.
- **Not multi-tenant (yet).** Single operator. Auth is an *optional* shared bearer secret (`WITCHGRID_SHARED_SECRET`), with opt-in knobs to also gate the read-only surface (`WITCHGRID_AUTH_PROTECT_READ`) and the `/v1/llama/*` inference plane (`WITCHGRID_AUTH_PROTECT_INFERENCE`) — see [`docs/security.md`](docs/security.md). The design target is a trusted LAN — **don't expose the CP to the internet.**
- **Not for single-node setups.** One machine? Just SSH and edit your scripts. The value kicks in at ≥2 nodes, or when sharing a GPU between workloads.

## Architecture

```
┌──────────────┐   embedded HTMX dashboard + Prometheus /metrics
│  operator /  │
│  Grafana     │
└──────┬───────┘
       ▼
┌──────────────────┐        ┌───────────────────────────────┐
│  control plane   │ ◄───── │  consumers                    │
│   cp/  :8765     │  HTTP  │  resolve-then-connect, or the │
│  registry · place │       │  /v1/llama proxy (+ SSE)      │
│   · route · catalog│      └───────────────────────────────┘
└────────┬─────────┘
         │  /register heartbeats  +  spawn/stop/settings RPC
   ┌─────┼───────────────┬────────────────────┐
   ▼     ▼               ▼                    ▼
┌──────────┐      ┌──────────┐        ┌──────────────┐
│ agent    │      │ agent    │        │ agent (cpu)  │
│  :8766   │      │  :8766   │        │  :8766       │
│ llama /  │      │ sd /     │        │ whisper /    │
│ sd /...  │      │ llama    │        │ piper        │
│  :18xxx  │      │  :19xxx  │        │  :19xxx      │
└──────────┘      └──────────┘        └──────────────┘
```

`cp/` and `agent/` are Rust workspace crates compiling to standalone binaries (`witchgrid-cp`, `witchgrid-agent`, `witchgrid-inspect`). Profiles, the node registry, and routing all live on the CP; agents are lightweight supervisors that run whatever the CP inlines into a spawn.

## Quickstart

```bash
# Build workspace (requires Rust 1.94+ and a C compiler for bundled SQLite)
cargo build --release --locked

# Control plane — on the box you'll call from
./target/release/witchgrid-cp
#  → :8765, dashboard at GET /, metrics at GET /metrics

# Agent — on every box that hosts inference
WITCHGRID_CP_URL=http://<cp-host>:8765 \
WITCHGRID_AGENT_URL=http://<this-host>:8766 \
WITCHGRID_DATA_DIR=$HOME/.witchgrid \
  ./target/release/witchgrid-agent
#  → registers, heartbeats every 30s, supervises engines on demand

# Drive it
curl -s http://<cp-host>:8765/nodes | jq            # who's in the grid
curl -X POST http://<cp-host>:8765/v1/llama/chat-llama3.1-8b/completion \
  -H 'content-type: application/json' \
  -d '{"prompt":"hello","n_predict":32}'             # auto-place + spawn + complete
```

A fresh CP seeds a set of ready-to-use **default profiles** — no config to write before the first request. General-purpose starters (all auto-pull their GGUF from a trusted quanter on first spawn):

- **Chat by VRAM tier** — `chat-llama3.2-3b` (CPU/8 GB), `chat-llama3.1-8b` (12-16 GB), `chat-qwen2.5-14b` (24 GB), `chat-qwen2.5-32b` (32-48 GB).
- **Trade-offs on the 8B workhorse** — `chat-llama3.1-8b-quality` (Q6_K, fidelity over speed) and `chat-llama3.1-8b-serving` (4 slots, throughput over latency).
- **Specialists** — `reason-deepseek-r1-14b` (reasoning), `code-qwen2.5-7b` / `code-qwen2.5-32b` (coding), `embed-nomic` (embeddings), `vision-qwen` (multimodal), `audio-whisper-base` (STT), `tts-piper-en` (TTS).

Plus the flammen.ai production profiles (`chat-mahou`, `designer-cpu`, `memory-phoenix`, `image-niku`) kept as worked examples. Clone any of them in the dashboard's profile wizard to retune for your hardware. Defaults are filled in with insert-or-ignore, so upgrades pick up new ones without touching profiles you've edited.

Prebuilt release packages (linux-x86_64 tarballs + macos-arm64 binaries + `SHA256SUMS`) are attached to each [GitHub release](https://github.com/Schneewolf-Labs/Witchgrid/releases).

## Docs

| Doc | What's in it |
|-----|--------------|
| [`docs/operations.md`](docs/operations.md) | **Deploy + run in production**: service units (systemd / pm2 / launchd), the full env-var reference, auto-restart, **declarative layout** (measured VRAM, pins, plan/apply), metrics scraping, backup/restore, reboot recovery, upgrades. |
| [`docs/examples/layouts/schneewolf.json`](docs/examples/layouts/schneewolf.json) | A layout document: one main service per 16 GB card, two profiles sharing one server. |
| [`cp/README.md`](cp/README.md) | Control-plane overview, configuration, reproducible packaging, upgrade/rollback. |
| [`agent/README.md`](agent/README.md) | Agent requirements, process-group supervision, installer (`install-agent.sh`), packaging. |
| [`CLAUDE.md`](CLAUDE.md) | Architecture, components, design decisions, project relationships. |
| [`docs/shared-lora.md`](docs/shared-lora.md) | Shared-base LoRA serving: `share_group` profiles, the member-port proxy, llama-server LoRA/cache semantics, equivalence + cache + concurrency measurements, the Luna/Familiar example. |
| [`docs/test-cases-todo.md`](docs/test-cases-todo.md) | Test backlog (what's automated vs. still manual). |
| [`docs/llama-cpp-as-managed-runtime.md`](docs/llama-cpp-as-managed-runtime.md) | The "Witchgrid as the llama.cpp manager" long-game (vendoring, canary/rollback). |

## Layout

| Dir | What's there |
|-----|--------------|
| `Cargo.toml`, `Cargo.lock`, `deny.toml` | Root Cargo workspace (`agent`, `cp`) + license/dependency policy. |
| `cp/` | Control-plane crate (`witchgrid-cp`): registry, placement, routing, profiles, catalog, dashboard, GGUF introspection, layout, MCP, packaging. |
| `agent/` | Per-node agent crate (`witchgrid-agent`, `witchgrid-inspect`): hardware probe, capability introspection, process-group supervisor + watchdog, shared-LoRA proxy, engine install lifecycle, installer + packaging. |
| `dashboard/`, `assets/` | HTMX + Alpine + Pico assets, embedded directly into `witchgrid-cp` via `include_bytes!`. |
| `tests/` | Black-box integration harnesses (`tests/integration/`), GGUF fixtures (`tests/fixtures/`), opt-in GPU suite (`tests/gpu/`). |
| `docs/` | Design docs, ops guide, security guide, layout & profile examples. |

## Tests

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked

cargo build --workspace --locked
bash tests/integration/run_integration.sh     # integration: real CP+agent, fake backend
bash tests/integration/run_shared_lora.sh     # integration: shared-base LoRA serving, fake backend
bash tests/integration/run_layout.sh          # integration: measured VRAM + layout plan/apply, fake nvidia-smi
bash tests/gpu/run_shared_lora_gpu.sh         # opt-in, GPU + GGUFs: equivalence/cache/concurrency (see the script)
```

Reproducible Linux x86-64 release tarballs:

```bash
agent/scripts/package.sh                      # → target/package/witchgrid-agent-<ver>-linux-x86_64.tar.gz
cp/scripts/package.sh                         # → target/package/witchgrid-cp-<ver>-linux-x86_64.tar.gz
```

CI (`.github/workflows/build.yml`) builds and tests both Linux x86-64 and macOS arm64, verifies reproducibility and the glibc 2.35 floor, runs all three integration suites, and on a `v*` tag attaches per-platform artifacts + `SHA256SUMS` to the GitHub release. See [`tests/README.md`](tests/README.md).

## Related projects

- **[Merlina](https://github.com/Schneewolf-Labs/Merlina)** — the lab's fine-tuning UI. *Merlina trains, Witchgrid serves.*
- **[flammen.ai](https://github.com/Schneewolf-Labs)** — Witchgrid's first consumer (chat + image + caption workers route through it).
