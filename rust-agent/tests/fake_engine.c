/* Fake llama-server / sd-server for the differential parity suite.
 *
 * Compiled per fixture (a real ELF, so /proc/<pid>/cmdline argv[0] is the
 * engine name as v0.9.7's proc_runs_binary expects):
 *   -DRECORD_DIR="..."  where launch records and cleanup markers go
 *   -DFA_ENUM=0|1       legacy boolean `-fa` vs `--flash-attn [on|off|auto]`
 *   -DHAS_TS=0|1        advertise -ts/--tensor-split
 *   -DSD=0|1            sd-server help text instead of llama-server
 *   -DLORA=0|1          shared-LoRA build: --help advertises -a/--lora/
 *                       --lora-scaled/--lora-init-without-apply (and
 *                       -cram/--cache-ram with -DCRAM=1); the server
 *                       answers /health (and /sdapi/v1/options with
 *                       -DSD=1), /v1/models, /models, /props,
 *                       GET+POST /lora-adapters and generation POSTs
 *                       (`"stream":true` → SSE whose second frame waits for
 *                       RECORD_DIR/sse-gate), one forked child per
 *                       connection, recording every request to
 *                       RECORD_DIR/request-<server pid>-<child pid>.json
 *
 * `--help` / `--version` print and exit. Otherwise it records argv, selected
 * env, cwd and session, then serves GET /health on 127.0.0.1:<port> until
 * signalled (sd-server builds also answer GET /sdapi/v1/options, the
 * release CP's sd readiness path). A model path ending in "die.gguf" exits 1 after logging, to
 * exercise the release's spawn-died path; one ending in "crash.gguf" serves
 * past the 2 s spawn check, then dies of SIGALRM at 3 s (a crash loop for
 * the watchdog's park policy). Loopback only.
 *
 * First thing, it closes every inherited descriptor above stderr (see
 * close_inherited_fds).
 */
#include <arpa/inet.h>
#include <dirent.h>
#include <signal.h>
#include <time.h>
#include <netinet/in.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <unistd.h>

#ifndef RECORD_DIR
#error RECORD_DIR required
#endif
#ifndef LORA
#define LORA 0
#endif
#ifndef CRAM
#define CRAM 1
#endif

static void put_json(FILE *f, const char *s) {
	if (s == NULL) { fputs("null", f); return; }
	fputc('"', f);
	for (; *s; s++) {
		unsigned char c = (unsigned char)*s;
		if (c == '"' || c == '\\') { fputc('\\', f); fputc(c, f); }
		else if (c < 0x20) { fprintf(f, "\\u%04x", c); }
		else { fputc(c, f); }
	}
	fputc('"', f);
}

static void help(void) {
#if SD
	puts("usage: sd-server [options]\n\nsvr options:\n"
	     "  -l, --listen-ip <string>           server listen ip (default: 127.0.0.1)\n"
	     "  --listen-port <int>                server listen port (default: 1234)\n"
	     "  -v, --verbose                      print extra info\n\ncontext options:\n"
	     "  -m, --model <string>               path to full model\n"
	     "  --vae <string>                     path to standalone vae model\n"
	     "  --offload-to-cpu                   place the weights in RAM\n"
	     "  --diffusion-fa                     use flash attention in the diffusion model");
#else
	puts("----- common params -----\n\n"
	     "-h,    --help, --usage                  print usage and exit\n"
	     "--version                               show version and build info\n"
	     "-t,    --threads N                      number of threads to use during generation\n"
	     "-c,    --ctx-size N                     size of the prompt context (default: 4096)\n"
	     "-np,   --parallel N                     number of parallel sequences to decode\n"
#if FA_ENUM
	     "-fa,   --flash-attn [on|off|auto]       set Flash Attention use ('on', 'off', or 'auto')\n"
#else
	     "-fa,   --flash-attn                     enable Flash Attention (default: disabled)\n"
#endif
	     "-ctk,  --cache-type-k TYPE              KV cache data type for K\n"
	     "-ctv,  --cache-type-v TYPE              KV cache data type for V\n"
	     "-ngl,  --gpu-layers, --n-gpu-layers N   max. number of layers to store in VRAM\n"
#if HAS_TS
	     "-ts,   --tensor-split N0,N1,N2,...      fraction of the model to offload to each GPU\n"
#endif
	     "-m,    --model FNAME                    model path\n"
	     "--mmproj FILE                           path to a multimodal projector file\n"
	     "--embedding, --embeddings               restrict to only support embedding use case\n"
	     "--jinja                                 use jinja template for chat\n"
	     "--chat-template-file JINJA_TEMPLATE_FILE  set custom jinja chat template file\n"
	     "--host HOST                             ip address to listen (default: 127.0.0.1)\n"
#if LORA
	     "-a,    --alias STRING                   set model name aliases, comma-separated\n"
	     "--lora FNAME                            path to LoRA adapter\n"
	     "--lora-scaled FNAME:SCALE,...           path to LoRA adapter with user defined scaling\n"
	     "--lora-init-without-apply               load LoRA adapters without applying them\n"
#if CRAM
	     "-cram, --cache-ram N                    set the maximum cache size in MiB\n"
#endif
#endif
	     "--port PORT                             port to listen (default: 8080)");
#endif
}

#if LORA
static const char *g_model = "fake-model.gguf";
static char g_adapters[8192] = "[]";

static void write_str(int c, const char *s) {
	size_t left = strlen(s);
	while (left > 0) {
		ssize_t w = write(c, s, left);
		if (w <= 0) { return; }
		s += w;
		left -= (size_t)w;
	}
}

static void reply(int c, const char *status, const char *body) {
	char head[256];
	snprintf(head, sizeof head, "HTTP/1.1 %s\r\nContent-Type: application/json\r\n"
	         "Content-Length: %zu\r\nConnection: close\r\n\r\n", status, strlen(body));
	write_str(c, head);
	write_str(c, body);
}

/* Serve one connection in a forked child, then exit. */
static void serve_one(int c, pid_t server) {
	static char req[1 << 20];
	size_t got = 0;
	char *end = NULL;
	while (got < sizeof req - 1) {
		ssize_t n = read(c, req + got, sizeof req - 1 - got);
		if (n <= 0) { break; }
		got += (size_t)n;
		req[got] = 0;
		if (end == NULL && (end = strstr(req, "\r\n\r\n")) != NULL) {
			size_t head_len = (size_t)(end - req) + 4, length = 0;
			for (char *p = req; p < end; p++) {
				if (!strncasecmp(p, "\r\ncontent-length:", 17)) { length = strtoul(p + 17, NULL, 10); }
			}
			while (got < head_len + length && got < sizeof req - 1) {
				n = read(c, req + got, sizeof req - 1 - got);
				if (n <= 0) { break; }
				got += (size_t)n;
			}
			req[got] = 0;
			break;
		}
	}
	if (end == NULL) { _exit(0); }
	*end = 0;
	char *body = end + 4;
	char method[16] = "", target[2048] = "";
	sscanf(req, "%15s %2047s", method, target);
	char path[2048];
	snprintf(path, sizeof path, "%s", target);
	char *q = strchr(path, '?');
	if (q) { *q = 0; }

	char rec[4096], tmp[4096];
	struct timespec ts;
	clock_gettime(CLOCK_MONOTONIC, &ts);
	snprintf(tmp, sizeof tmp, "%s/request-%d-%d.tmp", RECORD_DIR, server, getpid());
	snprintf(rec, sizeof rec, "%s/request-%d-%d.json", RECORD_DIR, server, getpid());
	FILE *f = fopen(tmp, "w");
	if (f) {
		fprintf(f, "{\"server_pid\":%d,\"t\":%lld,\"method\":", server,
		        (long long)ts.tv_sec * 1000000000LL + ts.tv_nsec);
		put_json(f, method);
		fputs(",\"target\":", f);
		put_json(f, target);
		fputs(",\"head\":", f);
		put_json(f, req);
		fputs(",\"body\":", f);
		put_json(f, body);
		fputs("}", f);
		fclose(f);
		rename(tmp, rec);
	}

	char out[16384];
	if (SD && !strcmp(method, "GET") && !strcmp(path, "/sdapi/v1/options")) {
		/* stable-diffusion.cpp's A1111-compatible options: the loaded
		 * checkpoint's file name (the release CP's sd readiness probe). */
		const char *base = strrchr(g_model, '/');
		snprintf(out, sizeof out, "{\"sd_model_checkpoint\":\"%s\"}", base ? base + 1 : g_model);
		reply(c, "200 OK", out);
	} else if (!strcmp(method, "GET") && !strcmp(path, "/health")) {
		reply(c, "200 OK", "{\"status\":\"ok\"}");
	} else if (!strcmp(method, "GET") && (!strcmp(path, "/v1/models") || !strcmp(path, "/models"))) {
		snprintf(out, sizeof out, "{\"object\":\"list\",\"data\":[{\"id\":\"%s\",\"object\":\"model\","
		         "\"owned_by\":\"llamacpp\",\"meta\":{\"n_ctx_train\":4096.0,\"ratio\":0.25,"
		         "\"note\":\"caf\\u00e9 \\/ x\"}}],\"models\":[{\"name\":\"%s\",\"model\":\"%s\","
		         "\"tags\":[]}]}", g_model, g_model, g_model);
		reply(c, "200 OK", out);
	} else if (!strcmp(method, "GET") && !strcmp(path, "/props")) {
		snprintf(out, sizeof out, "{\"model_alias\":\"%s\",\"n_ctx\":4096,\"ratio\":1.5}", g_model);
		reply(c, "200 OK", out);
	} else if (!strcmp(path, "/lora-adapters")) {
		reply(c, "200 OK", strcmp(method, "POST") ? g_adapters : "{\"success\":true}");
	} else if (!strcmp(method, "POST")) {
		if (strstr(body, "\"stream\":true") || strstr(body, "\"stream\": true")) {
			write_str(c, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n"
			             "Cache-Control: no-cache\r\nConnection: close\r\n\r\ndata: {\"n\":0}\n\n");
			char gate[4096];
			snprintf(gate, sizeof gate, "%s/sse-gate", RECORD_DIR);
			int gated = 0;
			for (int i = 0; i < 500 && !gated; i++) {
				gated = access(gate, F_OK) == 0;
				if (!gated) { usleep(20000); }
			}
			snprintf(tmp, sizeof tmp, "%s/sse-%d.json", RECORD_DIR, getpid());
			FILE *g = fopen(tmp, "w");
			if (g) { fprintf(g, "{\"gated\":%s}", gated ? "true" : "false"); fclose(g); }
			write_str(c, "data: {\"n\":1}\n\ndata: [DONE]\n\n");
		} else {
			snprintf(out, sizeof out, "{\"content\":\"ok\",\"body_bytes\":%zu}", strlen(body));
			reply(c, "200 OK", out);
		}
	} else {
		reply(c, "404 Not Found", "{\"error\":\"not found\"}");
	}
	shutdown(c, SHUT_WR);
	_exit(0);
}
#endif

/* v0.9.7 (Hemlock 2.16.0 runtime) leaks pipes into its workloads.
 * exec()/exec_argv() create their stdout/stderr capture pipes with plain
 * pipe(2), not O_CLOEXEC, and wait with poll(-1) until both reach EOF.
 * posix_spawn() closes nothing either. So when the HTTP thread spawns a
 * workload while the heartbeat thread is between pipe() and its
 * close-after-fork in an exec_argv (nvidia-smi, ss, df, ...), the workload
 * inherits the write ends. The heartbeat then blocks until the workload
 * exits, and the node goes stale at the CP (fleet_interop: 33-37 s
 * heartbeat ages, "measured VRAM reaches the CP listing" and "chat ready"
 * timeouts). A real llama-server keeps those fds too. This is a v0.9.7
 * defect we cannot fix, and it is not what the suites test, so the fake
 * engine drops them like a daemon would. The Rust agent never passes a
 * descriptor above 2 (std creates every fd O_CLOEXEC). */
static void close_inherited_fds(void) {
	DIR *d = opendir("/proc/self/fd");
	if (d == NULL) { return; }
	int fds[256], count = 0;
	struct dirent *e;
	while ((e = readdir(d)) != NULL && count < 256) {
		int fd = atoi(e->d_name);
		if (fd > 2 && fd != dirfd(d)) { fds[count++] = fd; }
	}
	closedir(d);
	for (int i = 0; i < count; i++) { close(fds[i]); }
}

int main(int argc, char **argv) {
	close_inherited_fds();
	const char *port_flag = SD ? "--listen-port" : "--port";
	const char *port_s = NULL, *model = NULL;
	for (int i = 1; i < argc; i++) {
		if (!strcmp(argv[i], "--help")) { help(); return 0; }
		if (!strcmp(argv[i], "--version")) {
			puts("version: 4242 (fakehash)\nbuilt with fake cc for Linux x86_64");
			return 0;
		}
		if (i + 1 < argc && !strcmp(argv[i], port_flag)) { port_s = argv[i + 1]; }
		if (i + 1 < argc && !strcmp(argv[i], "-m")) { model = argv[i + 1]; }
	}
	pid_t pid = getpid();
	char path[4096], tmp[4096], cwd[4096], log[4096];
	if (getcwd(cwd, sizeof cwd) == NULL) { cwd[0] = 0; }
	ssize_t n = readlink("/proc/self/fd/1", log, sizeof log - 1);
	log[n < 0 ? 0 : n] = 0;

	/* Cleanup marker in the shape the fixture already sweeps. */
	unsigned long long ticks = 0;
	FILE *st = fopen("/proc/self/stat", "r");
	if (st) {
		char buf[2048];
		size_t len = fread(buf, 1, sizeof buf - 1, st);
		buf[len] = 0;
		fclose(st);
		char *p = strrchr(buf, ')');
		for (int field = 0; p && field < 20; field++) { p = strchr(p + 1, ' '); }
		if (p) { ticks = strtoull(p + 1, NULL, 10); }
	}
	snprintf(tmp, sizeof tmp, "%s/process-%d.tmp", RECORD_DIR, pid);
	snprintf(path, sizeof path, "%s/process-%d.json", RECORD_DIR, pid);
	FILE *m = fopen(tmp, "w");
	if (m) {
		fprintf(m, "{\"pid\":%d,\"pgid\":%d,\"ticks\":%llu,\"log\":", pid, getpgrp(), ticks);
		put_json(m, log);
		fputs("}", m);
		fclose(m);
		rename(tmp, path);
	}

	snprintf(tmp, sizeof tmp, "%s/launch-%d.tmp", RECORD_DIR, pid);
	snprintf(path, sizeof path, "%s/launch-%d.json", RECORD_DIR, pid);
	FILE *f = fopen(tmp, "w");
	if (f) {
		fprintf(f, "{\"pid\":%d,\"pgid\":%d,\"sid\":%d,\"argv\":[", pid, getpgrp(), getsid(0));
		for (int i = 0; i < argc; i++) { if (i) fputc(',', f); put_json(f, argv[i]); }
		fputs("],\"CUDA_VISIBLE_DEVICES\":", f);
		put_json(f, getenv("CUDA_VISIBLE_DEVICES"));
		fputs(",\"LD_LIBRARY_PATH\":", f);
		put_json(f, getenv("LD_LIBRARY_PATH"));
		fputs(",\"secret_inherited\":", f);
		fputs(getenv("WITCHGRID_SHARED_SECRET") ? "true" : "false", f);
		fputs(",\"stdin\":", f);
		char in[256];
		n = readlink("/proc/self/fd/0", in, sizeof in - 1);
		in[n < 0 ? 0 : n] = 0;
		put_json(f, in);
		fputs(",\"cwd\":", f);
		put_json(f, cwd);
		fputs("}", f);
		fclose(f);
		snprintf(tmp, sizeof tmp, "%s/launch-%d.tmp", RECORD_DIR, pid);
		rename(tmp, path);
	}
	fprintf(stderr, "fake engine pid %d starting\n", pid);
	if (model != NULL && strlen(model) >= 8 && !strcmp(model + strlen(model) - 8, "die.gguf")) {
		fprintf(stderr, "error: failed to load model '%s'\n", model);
		return 1;
	}
	if (port_s == NULL) { fprintf(stderr, "no port\n"); return 2; }
#if LORA
	if (model) { g_model = model; }
	size_t used = 0;
	int ids = 0;
	g_adapters[used++] = '[';
	for (int i = 1; i + 1 < argc; i++) {
		if (strcmp(argv[i], "--lora-scaled")) { continue; }
		char items[4096];
		snprintf(items, sizeof items, "%s", argv[i + 1]);
		for (char *item = strtok(items, ","); item; item = strtok(NULL, ",")) {
			char *colon = strrchr(item, ':');
			if (!colon) { continue; }
			*colon = 0;
			used += (size_t)snprintf(g_adapters + used, sizeof g_adapters - used,
			                         "%s{\"id\":%d,\"path\":\"%s\",\"scale\":%s}",
			                         ids ? "," : "", ids, item, colon + 1);
			ids++;
		}
	}
	snprintf(g_adapters + used, sizeof g_adapters - used, "]");
#endif

	int s = socket(AF_INET, SOCK_STREAM, 0);
	int one = 1;
	setsockopt(s, SOL_SOCKET, SO_REUSEADDR, &one, sizeof one);
	struct sockaddr_in addr = {0};
	addr.sin_family = AF_INET;
	addr.sin_port = htons((unsigned short)atoi(port_s));
	addr.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
	if (bind(s, (struct sockaddr *)&addr, sizeof addr) || listen(s, 16)) {
		perror("bind");
		return 3;
	}
	fprintf(stderr, "listening on 127.0.0.1:%s\n", port_s);
#if LORA
	alarm(900);
	signal(SIGCHLD, SIG_IGN);
	pid_t server = getpid();
	for (;;) {
		int c = accept(s, NULL, NULL);
		if (c < 0) { continue; }
		if (fork() == 0) { close(s); serve_one(c, server); }
		close(c);
	}
#endif
	int crash = model != NULL && strlen(model) >= 10 && !strcmp(model + strlen(model) - 10, "crash.gguf");
	alarm(crash ? 3 : 120);
	for (;;) {
		int c = accept(s, NULL, NULL);
		if (c < 0) { continue; }
		char req[2048];
		ssize_t got = read(c, req, sizeof req - 1);
		req[got < 0 ? 0 : got] = 0;
		const char *ok = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n"
		                 "Content-Length: 15\r\nConnection: close\r\n\r\n{\"status\":\"ok\"}";
		const char *miss = "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
		int sd_ready = SD && !strncmp(req, "GET /sdapi/v1/options ", 22);
		const char *out = strncmp(req, "GET /health ", 12) && !sd_ready ? miss : ok;
		ssize_t w = write(c, out, strlen(out));
		(void)w;
		close(c);
	}
}
