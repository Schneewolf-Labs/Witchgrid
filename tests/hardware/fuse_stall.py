#!/usr/bin/python3
"""B8 helper: a one-file FUSE filesystem whose READ never answers, in pure
stdlib Python (raw /dev/fuse protocol, no libfuse), plus the fake managed
service that gets stuck reading it. Used by dstate_stuck_group.py.

    fuse_stall.py serve <mountpoint>   FUSE server (driven over stdin/stdout)
    fuse_stall.py service              managed local service (env: PORT, WG_B8_STALL)
    fuse_stall.py plain                the same health endpoint, no stuck child
    fuse_stall.py read <path>          bare reader (the stand-in self-check)
    fuse_stall.py guard <pid> <ticks>  detached: sweep that harness's runs once it exits
    fuse_stall.py sweep                sweep runs whose owner is gone

Why the reader ends up in true D state: the kernel's request_wait_answer()
waits interruptibly, then (after any signal) killably, and once the server
has *read* the request (FR_SENT) a fatal signal drops it into a plain
uninterruptible wait for the reply. This server reads the READ and never
replies, so after a signal the reader is 'D' and SIGKILL cannot end it. It
is released by replying (the `release` command) or by closing /dev/fuse
(the server exiting aborts the connection).

Mount: fusermount3 (setuid) with the _FUSE_COMMFD socketpair hands us the
/dev/fuse fd. When the server exits the connection aborts (every waiter is
released with an error) but the mount stays until `fusermount3 -u -z`, which
the test runs; a mount left by a SIGKILLed test is dead and is swept by the
next run.

Server protocol: one JSON line per event on stdout ({"event": "mounted"},
{"event": "read", "pid": ..}, {"event": "interrupt"}); commands on stdin:
`release` answers every stalled READ with EIO. stdin EOF (the test died)
exits the server, and PR_SET_PDEATHSIG does the same if the parent is
killed outright.
"""

import contextlib
import ctypes
import errno
import json
import os
import select
import shutil
import signal
import socket
import stat
import struct
import subprocess
import sys
import time

FUSERMOUNT = "/usr/bin/fusermount3"
LOOKUP, FORGET, GETATTR, OPEN, READ, RELEASE, FLUSH, INIT = 1, 2, 3, 14, 15, 18, 25, 26
OPENDIR, RELEASEDIR, INTERRUPT, BATCH_FORGET = 27, 29, 36, 42
NO_REPLY = {FORGET, BATCH_FORGET, INTERRUPT}
FOPEN_DIRECT_IO = 1
ROOT, STALL = 1, 2
STALL_NAME = b"stall"
IN_HEADER = struct.Struct("<IIQQIIIHH")  # len opcode unique nodeid uid gid pid total_extlen padding
OUT_HEADER = struct.Struct("<IiQ")


def pdeathsig(sig=signal.SIGKILL):
    PR_SET_PDEATHSIG = 1
    ctypes.CDLL(None, use_errno=True).prctl(PR_SET_PDEATHSIG, int(sig), 0, 0, 0)


def emit(**event):
    sys.stdout.write(json.dumps(event) + "\n")
    sys.stdout.flush()


def attr(node):
    now = int(time.time())
    if node == ROOT:
        mode, nlink, size = stat.S_IFDIR | 0o555, 2, 0
    else:
        mode, nlink, size = stat.S_IFREG | 0o444, 1, 4096
    # fuse_attr: ino size blocks atime mtime ctime atimensec mtimensec ctimensec
    #            mode nlink uid gid rdev blksize flags
    return struct.pack("<QQQQQQIIIIIIIIII", node, size, (size + 511) // 512, now, now, now, 0, 0, 0,
                       mode, nlink, os.getuid(), os.getgid(), 0, 4096, 0)


def mount(mountpoint):
    """Mount through fusermount3; return (fuse fd, commfd socket kept open)."""
    ours, theirs = socket.socketpair(socket.AF_UNIX, socket.SOCK_STREAM)
    env = {"PATH": "/usr/bin:/bin", "_FUSE_COMMFD": str(theirs.fileno())}
    # No auto_unmount: fusermount3 3.10's watcher declined to unmount after
    # the server died (tried), so the test unmounts explicitly and sweeps
    # stale `wgb8` mounts on start instead.
    opts = "fsname=wgb8,subtype=wgb8,default_permissions"
    proc = subprocess.Popen([FUSERMOUNT, "-o", opts, "--", mountpoint], env=env, pass_fds=(theirs.fileno(),),
                            stdin=subprocess.DEVNULL, stdout=sys.stderr, stderr=sys.stderr, close_fds=True)
    theirs.close()
    _, fds, _, _ = socket.recv_fds(ours, 16, 1)
    proc.wait()
    if not fds:
        raise SystemExit(f"fusermount3 sent no fd (rc {proc.returncode})")
    os.set_inheritable(fds[0], False)
    return fds[0], ours


def serve(mountpoint):
    pdeathsig()
    fd, keep = mount(mountpoint)
    emit(event="mounted", pid=os.getpid())
    stalled = []  # unique ids of READs we read and are not answering

    def reply(unique, error=0, body=b""):
        os.write(fd, OUT_HEADER.pack(OUT_HEADER.size + len(body), -error, unique) + body)

    poller = select.poll()
    poller.register(fd, select.POLLIN)
    poller.register(sys.stdin.fileno(), select.POLLIN | select.POLLHUP)
    while True:
        for ready, mask in poller.poll():
            if ready == sys.stdin.fileno():
                line = sys.stdin.readline()
                if not line:
                    return  # the test went away: exit, closing /dev/fuse
                if line.strip() == "release":
                    for unique in stalled:
                        try:
                            reply(unique, errno.EIO)
                        except OSError:  # ENOENT: the kernel already dropped it
                            pass
                    emit(event="released", count=len(stalled))
                    stalled.clear()
                continue
            try:
                data = os.read(fd, 1 << 20 | 1 << 16)
            except OSError as exc:
                if exc.errno in (errno.EINTR, errno.EAGAIN, errno.ENOENT):
                    continue
                if exc.errno == errno.ENODEV:  # unmounted
                    return
                raise
            length, opcode, unique, node, _, _, pid, _, _ = IN_HEADER.unpack_from(data)
            body = data[IN_HEADER.size:length]
            if opcode in NO_REPLY:
                if opcode == INTERRUPT:
                    emit(event="interrupt", unique=struct.unpack_from("<Q", body)[0])
                continue
            if opcode == INIT:
                major, minor = struct.unpack_from("<II", body)
                # fuse_init_out (64 bytes): major minor max_readahead flags
                # max_background congestion_threshold max_write time_gran
                # max_pages map_alignment flags2 max_stack_depth request_timeout unused[11]
                out = struct.pack("<IIIIHHIIHHIIH22x", 7, min(minor, 31), 0, 0, 16, 12, 1 << 17, 1, 32, 0, 0, 0, 0)
                reply(unique, body=out)
            elif opcode == LOOKUP and node == ROOT and body.rstrip(b"\0") == STALL_NAME:
                reply(unique, body=struct.pack("<QQQQII", STALL, 0, 0, 0, 0, 0) + attr(STALL))
            elif opcode == LOOKUP:
                reply(unique, errno.ENOENT)
            elif opcode == GETATTR and node in (ROOT, STALL):
                reply(unique, body=struct.pack("<QII", 0, 0, 0) + attr(node))
            elif opcode == OPEN and node == STALL:
                reply(unique, body=struct.pack("<QIi", 0, FOPEN_DIRECT_IO, 0))
            elif opcode == READ and node == STALL:
                stalled.append(unique)  # read it, never answer it
                emit(event="read", pid=pid, unique=unique)
            elif opcode in (RELEASE, FLUSH, RELEASEDIR):
                reply(unique)
            elif opcode == OPENDIR and node == ROOT:
                reply(unique, body=struct.pack("<QIi", 0, 0, 0))
            else:
                reply(unique, errno.ENOSYS)
    del keep


# --- leftovers ----------------------------------------------------------------
# Every run dir is /tmp/witchgrid-b8-*, holds owner.json (the harness pid and
# its start time) and is the value of MARKER in the environment of every
# process started for it. A dir whose owner is gone is stale: its marked
# processes are SIGKILLed, its fuse.wgb8 mounts lazily unmounted, and it is
# removed. Nothing outside that prefix is ever signalled or unmounted.

RUN_PREFIX = "/tmp/witchgrid-b8-"
MARKER = "WG_B8_RUN"


def start_ticks(pid):
    try:
        return int(open(f"/proc/{pid}/stat").read().rsplit(")", 1)[1].split()[19])
    except (OSError, ValueError, IndexError):
        return None


def write_owner(run, pid, ticks):
    with open(os.path.join(run, "owner.json"), "w") as f:
        json.dump({"pid": pid, "ticks": ticks}, f)


def read_owner(run):
    try:
        with open(os.path.join(run, "owner.json")) as f:
            owner = json.load(f)
        return owner["pid"], owner["ticks"]
    except (OSError, ValueError, KeyError, TypeError):
        return None


def run_dirs():
    out = []
    for name in os.listdir("/tmp"):
        path = "/tmp/" + name
        if path.startswith(RUN_PREFIX) and os.path.isdir(path) and not os.path.islink(path):
            out.append(path)
    return out


def stale_runs(owner=None):
    """Run dirs owned by `owner` ((pid, ticks)), or by default every run dir
    whose owner is no longer alive (no owner.json: older than 60 s)."""
    stale = []
    for run in run_dirs():
        recorded = read_owner(run)
        if owner is not None:
            if recorded == tuple(owner):
                stale.append(run)
        elif recorded is None:
            with contextlib.suppress(OSError):
                if time.time() - os.lstat(run).st_mtime > 60:
                    stale.append(run)
        elif start_ticks(recorded[0]) != recorded[1]:
            stale.append(run)
    return stale


def wgb8_mounts(run):
    out = []
    with open("/proc/mounts") as f:
        for line in f:
            fields = line.split()
            if len(fields) >= 3 and fields[0] == "wgb8" and fields[2] == "fuse.wgb8":
                point = fields[1].replace("\\040", " ")
                if point.startswith(run + "/"):
                    out.append(point)
    return out


def marked_pids(run):
    needle = f"{MARKER}={run}".encode()
    me = os.getpid()
    found = []
    for name in os.listdir("/proc"):
        if not name.isdigit() or int(name) == me:
            continue
        try:
            with open(f"/proc/{name}/environ", "rb") as f:
                if needle in f.read().split(b"\0"):
                    found.append(int(name))
        except OSError:
            pass
    return found


def sweep(runs, wait=10.0):
    """SIGKILL the marked processes of `runs` (FUSE servers included, which
    aborts their connections and releases D-state readers), unmount their
    wgb8 mounts, remove the dirs. Returns what could not be cleaned."""
    left = []
    for run in runs:
        if not run.startswith(RUN_PREFIX):
            continue
        expires = time.monotonic() + wait
        while True:
            pids = marked_pids(run)
            for pid in pids:
                with contextlib.suppress(OSError):
                    os.kill(pid, signal.SIGKILL)
            for point in wgb8_mounts(run):
                subprocess.run([FUSERMOUNT, "-u", "-z", "--", point], env={"PATH": "/usr/bin:/bin"},
                               stdin=subprocess.DEVNULL, capture_output=True, timeout=20)
            if not pids and not wgb8_mounts(run) or time.monotonic() > expires:
                break
            time.sleep(0.05)
        if wgb8_mounts(run) or marked_pids(run):
            left.append(run)
            continue  # never remove a dir that is still mounted
        shutil.rmtree(run, ignore_errors=True)
    return left


def guard(pid, ticks):
    """Wait for the harness to exit (however it dies), then sweep its runs."""
    try:
        fd = os.pidfd_open(pid)
    except OSError:
        fd = None
    if fd is not None and start_ticks(pid) == ticks:
        select.select([fd], [], [])
    sweep(stale_runs(owner=(pid, ticks)))


def read_stall(path):
    """Open + read the stall file. A SIGUSR1 handler lets the test move the
    reader from the interruptible into the killable ('D') wait without
    killing it; the read itself never returns until released."""
    signal.signal(signal.SIGUSR1, lambda *_: None)
    fd = os.open(path, os.O_RDONLY)
    try:
        os.read(fd, 4096)
    except OSError:
        pass
    os._exit(0)


def service(stall=True):
    """Managed local service: an HTTP health endpoint (the group leader)
    plus, with `stall`, a child in the same process group stuck reading the
    stall file. The child writes reader.json (its pid) in the cwd first."""
    from http.server import BaseHTTPRequestHandler, HTTPServer
    import threading
    # Exit once the agent process is gone (reparented). Not PR_SET_PDEATHSIG:
    # that fires when the parent *thread* exits, and v0.9.7 spawns from a
    # short-lived worker thread, so it would kill the leader at once.
    agent = os.getppid()

    def orphan_watch():
        while os.getppid() == agent:
            time.sleep(0.5)
        os._exit(0)
    threading.Thread(target=orphan_watch, daemon=True).start()
    signal.alarm(300)  # never outlive a broken test by much
    if stall and os.fork() == 0:
        pdeathsig()
        signal.alarm(300)
        with open("reader.tmp", "w") as f:
            json.dump({"pid": os.getpid(), "pgid": os.getpgid(0)}, f)
        os.rename("reader.tmp", "reader.json")
        read_stall(os.environ["WG_B8_STALL"])

    class Handler(BaseHTTPRequestHandler):
        def do_GET(self):
            self.send_response(200)
            self.send_header("Content-Length", "0")
            self.end_headers()

        def log_message(self, *args):
            pass

    with HTTPServer(("127.0.0.1", int(os.environ["PORT"])), Handler) as server:
        server.serve_forever()


if __name__ == "__main__":
    mode = sys.argv[1]
    if mode == "serve":
        serve(sys.argv[2])
    elif mode == "service":
        service()
    elif mode == "plain":
        service(stall=False)
    elif mode == "guard":
        guard(int(sys.argv[2]), int(sys.argv[3]))
    elif mode == "sweep":
        print(json.dumps({"left": sweep(stale_runs())}))
    elif mode == "read":
        pdeathsig()
        read_stall(sys.argv[2])
    else:
        raise SystemExit(f"unknown mode {mode}")
