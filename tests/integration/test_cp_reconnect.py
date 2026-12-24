"""Restart the pinned v0.9.7 CP with a live Rust agent and loopback workload.

Build rust-agent/target/debug/witchgrid-rust-agent, set the absolute
WITCHGRID_HEMLOCK_CP_ORACLE path and run with python3 -I from the repo root.
"""

from contextlib import contextmanager
import errno
import json
from pathlib import Path
import secrets
import socket
import sys
import unittest


HERE = Path(__file__).resolve().parent
sys.path[:0] = [str(HERE), str(HERE.parents[1] / "rust-agent/tests")]
from cp_harness import CPTestCase, HOST, stop_process
from hemlock_parity import (
    CRATE, NODE, deadline, enable_child_reaping, exchange, fixture, placement, stat,
)


@contextmanager
def reserve_workload_port():
    # The Rust placement check rejects listeners on this port on any address.
    # Reserve both families without opening a listener while the agent boots.
    try:
        reservation = socket.socket(socket.AF_INET6, socket.SOCK_STREAM)
    except OSError as exc:
        if exc.errno not in (errno.EAFNOSUPPORT, errno.EPROTONOSUPPORT):
            raise
        reservation = socket.socket(socket.AF_INET, socket.SOCK_STREAM)

    with reservation:
        if reservation.family == socket.AF_INET6:
            reservation.setsockopt(socket.IPPROTO_IPV6, socket.IPV6_V6ONLY, 0)
            reservation.bind(("::", 0))
        else:
            reservation.bind(("0.0.0.0", 0))
        yield reservation


def listener_snapshot(port):
    matches = []
    for table in ("tcp", "tcp6"):
        try:
            lines = Path("/proc/self/net", table).read_text().splitlines()
        except OSError as exc:
            matches.append(f"{table}: {exc.strerror}")
            continue
        for line in lines[1:]:
            fields = line.split()
            if fields[3] == "0A" and fields[1].endswith(f":{port:04X}"):
                matches.append(f"{table}: local={fields[1]} inode={fields[9]}")
    return matches


class WorkloadPortReservation(unittest.TestCase):
    def test_reservation_blocks_same_port_on_other_addresses(self):
        with reserve_workload_port() as reservation:
            port = reservation.getsockname()[1]
            self.assertEqual(reservation.getsockopt(socket.SOL_SOCKET, socket.SO_ACCEPTCONN), 0)
            addresses = [(socket.AF_INET, HOST), (socket.AF_INET, "127.0.0.2")]
            if reservation.family == socket.AF_INET6:
                addresses.append((socket.AF_INET6, "::1"))
            for family, address in addresses:
                with self.subTest(address=address), socket.socket(family, socket.SOCK_STREAM) as rival:
                    rival.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
                    with self.assertRaises(OSError) as conflict:
                        rival.bind((address, port))
                    self.assertEqual(conflict.exception.errno, errno.EADDRINUSE)
        self.assertEqual(reservation.fileno(), -1)


class CPReconnect(CPTestCase):
    @classmethod
    def setUpClass(cls):
        enable_child_reaping()

    def start_release(self, *, port=None):
        return self.start_cp("WITCHGRID_HEMLOCK_CP_ORACLE", release=True, port=port)

    def nodes(self):
        status, body = self.request("/nodes")
        self.assertEqual(status, 200, body)
        return json.loads(body)

    def reject_anonymous_registration(self):
        self.assertEqual(
            self.request("/register", {"node_id": NODE, "hostname": "anonymous"},
                         authorized=False),
            (401, b'{"error":"unauthorized"}'),
        )

    def check_registration(self, *, agent_url, auto_restart, local_service):
        nodes = deadline(self.nodes)
        self.assertEqual(len(nodes), 1)
        node = nodes[0]
        self.assertEqual(node["node_id"], NODE)
        self.assertEqual(node["agent_url"], agent_url)
        self.assertEqual(node["agent_version"], "witchgrid-rust-agent/0.1.0")
        self.assertIs(node["auto_restart"], auto_restart)
        self.assertEqual(node["local_services"], [local_service])

    def test_packaged_cp_restart_preserves_service_and_receives_fresh_registration(self):
        self.secret = secrets.token_hex(24)
        cp = self.start_release()
        cp_port = self.port
        original_db = self.root / "data/witchgrid.db"
        self.reject_anonymous_registration()
        self.assertEqual(self.nodes(), [])

        with fixture(secret=self.secret, cp_port=cp_port) as lab:
            def call(method, path, payload=None, *, status=200):
                reply, body = exchange(lab.agent_port, method, path, payload,
                                       authorization="Bearer " + self.secret)
                detail = body
                if status == 201 and reply.status == 409:
                    detail = (
                        f"{body!r}; workload port={port}, agent port={lab.agent_port}, "
                        f"CP port={cp_port}, listeners after reply={listener_snapshot(port)}"
                    )
                self.assertEqual(reply.status, status, detail)
                return json.loads(body)

            with reserve_workload_port() as reservation:
                port = reservation.getsockname()[1]
                lab.declare(port, "cpu")
                lab.agent("rust", workload_ports=(port,))
                owner = lab.owner
                owner_identity = stat(owner.pid)[1:]
                url = f"http://{HOST}:{lab.agent_port}"
                public = {
                    "name": "fake", "description": "", "port": port,
                    "program": str(CRATE / "tests/fake_service.py"),
                    "health_path": "/ready-test", "vram_mb": 0, "startup_timeout_s": 60,
                }
                self.check_registration(agent_url=url, auto_restart=True, local_service=public)
                payload = placement(port, [])

            record = call("POST", "/services", payload, status=201)
            worker = lab.inspect(port)
            self.assertEqual(worker["bind"], [HOST, port])
            self.assertEqual(worker["pgid"], record["pid"])
            self.assertFalse(worker["canary_leaked"])
            pids = (record["pid"], worker["pid"])
            identities = [stat(pid)[1:] for pid in pids]  # PGID, session and kernel start ticks.

            # Each heartbeat (1 s here) measures VRAM into the service row.
            # Snapshot only after the first measurement so the row is settled;
            # vram_json stays in the exact comparison, vram_measured_at is the
            # heartbeat's timestamp and must only stay set and move forward.
            def measured_row():
                current = lab.row(record["id"])
                return current if current["vram_measured_at"] is not None else None

            def check_measured_at(value, *, not_before):
                self.assertIsNotNone(value)
                self.assertRegex(value, r"\A\d{4}-\d{2}-\d{2} \d{2}:\d{2}:\d{2}\Z")
                self.assertGreaterEqual(value, not_before)

            def untimed(service_row):
                return {key: value for key, value in service_row.items() if key != "vram_measured_at"}

            row = deadline(measured_row)
            check_measured_at(row["vram_measured_at"], not_before="")

            def check_continuity():
                self.assertIsNone(owner.poll())
                self.assertEqual(stat(owner.pid)[1:], owner_identity)
                self.assertEqual(lab.call("GET", "/healthz"), (200, {"status": "ok"}))
                keys = ("id", "pid", "started_at", "port")
                self.assertEqual(
                    [{key: service[key] for key in (*keys, "state", "alive")}
                     for service in call("GET", "/services")],
                    [{key: record[key] for key in keys} | {"state": "running", "alive": True}],
                )
                response, body = exchange(port, "GET", "/inspect", timeout=2)
                self.assertEqual((response.status, json.loads(body)), (200, worker))
                self.assertEqual([stat(pid)[1:] for pid in pids], identities)
                current = lab.row(record["id"])
                check_measured_at(current["vram_measured_at"], not_before=row["vram_measured_at"])
                self.assertEqual(untimed(current), untimed(row))
                self.assertCountEqual([marker["pid"] for _, marker in lab.markers()], pids)
                self.assertFalse((lab.root / "work/draining").exists())

            stop_process(cp)
            with self.assertRaises(ConnectionRefusedError):
                self.request("/healthz", timeout=2)
            check_continuity()

            def failed_heartbeats():
                return lab.logs[-1].read_text().splitlines().count(
                    "[register] request failed, continuing"
                )

            failures = failed_heartbeats()
            deadline(lambda: failed_heartbeats() > failures)
            check_continuity()
            self.assertEqual(call("PUT", "/settings", {"auto_restart": False}),
                             {"auto_restart": False})
            path = lab.root / "declarations/fake.json"
            edited = {"description": "edited during CP outage", "startup_timeout_s": 45}
            declaration = json.loads(path.read_text()) | edited
            replacement = path.with_suffix(".tmp")
            replacement.write_text(json.dumps(declaration))
            replacement.chmod(0o600)
            replacement.replace(path)
            failures = failed_heartbeats()
            deadline(lambda: failed_heartbeats() > failures)
            check_continuity()

            # start_cp creates a new private data directory for each launch.
            self.start_release(port=cp_port)
            self.assertNotEqual(original_db, self.root / "data/witchgrid.db")
            self.assertTrue(original_db.is_file())
            self.reject_anonymous_registration()
            self.check_registration(agent_url=url, auto_restart=False, local_service=public | edited)
            check_continuity()


if __name__ == "__main__":
    unittest.main(verbosity=2)
