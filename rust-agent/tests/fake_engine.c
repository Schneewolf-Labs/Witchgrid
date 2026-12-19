/* Fake llama-server / sd-server for the differential parity suite.
 *
 * Compiled per fixture (a real ELF, so /proc/<pid>/cmdline argv[0] is the
 * engine name as v0.9.7's proc_runs_binary expects):
 *   -DRECORD_DIR="..."  where launch records and cleanup markers go
 *   -DFA_ENUM=0|1       legacy boolean `-fa` vs `--flash-attn [on|off|auto]`
 *   -DHAS_TS=0|1        advertise -ts/--tensor-split
 *   -DSD=0|1            sd-server help text instead of llama-server
 *
 * `--help` / `--version` print and exit. Otherwise it records argv, selected
 * env, cwd and session, then serves GET /health on 127.0.0.1:<port> until
 * signalled. A model path ending in "die.gguf" exits 1 after logging, to
 * exercise the release's spawn-died path. Loopback only.
 */
#include <arpa/inet.h>
#include <netinet/in.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <unistd.h>

#ifndef RECORD_DIR
#error RECORD_DIR required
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
	     "--port PORT                             port to listen (default: 8080)");
#endif
}

int main(int argc, char **argv) {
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
	alarm(120);
	for (;;) {
		int c = accept(s, NULL, NULL);
		if (c < 0) { continue; }
		char req[2048];
		ssize_t got = read(c, req, sizeof req - 1);
		req[got < 0 ? 0 : got] = 0;
		const char *ok = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n"
		                 "Content-Length: 15\r\nConnection: close\r\n\r\n{\"status\":\"ok\"}";
		const char *miss = "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
		const char *out = strncmp(req, "GET /health ", 12) ? miss : ok;
		ssize_t w = write(c, out, strlen(out));
		(void)w;
		close(c);
	}
}
