"""Linux loopback comparison of both Hemlock CPs stopping a Rust-owned fake service.

Build rust-agent/target/debug/witchgrid-rust-agent and set the two binary paths
from test_cp_stop_grace.py. Run separately with python3 -I to allow a real 61 s drain.
"""

from concurrent.futures import ThreadPoolExecutor
import json
from pathlib import Path
import sys
import time
import unittest


# -I omits the script directory. Share the private CP launcher, fake worker,
# process identity checks and subreaper cleanup with the two contract suites.
HERE = Path(__file__).resolve().parent
sys.path[:0] = [str(HERE), str(HERE.parents[1] / "rust-agent/tests")]
from test_cp_stop_grace import CPTestCase, HOST, STOP
from hemlock_parity import (
    NODE, available_port, deadline, enable_child_reaping, exchange, fixture, placement,
)


class StopDrain(CPTestCase):
    @classmethod
    def setUpClass(cls):
        enable_child_reaping()

    def check_drain(self, *, release):
        self.start_cp("WITCHGRID_HEMLOCK_CP_ORACLE" if release else "WITCHGRID_CP_BIN", release=release)
        with fixture(secret=self.secret, cp_port=self.port) as lab:
            port = available_port()
            lab.declare(port, "cpu", drain=61)
            lab.agent("rust", workload_ports=(port,))
            # The real agent must have registered with this CP before we stop through it.
            status, nodes = self.request("/nodes")
            self.assertEqual(status, 200)
            self.assertEqual([(n["node_id"], n["agent_url"]) for n in json.loads(nodes)],
                             [(NODE, f"http://{HOST}:{lab.agent_port}")])
            auth = "Bearer " + self.secret
            response, body = exchange(lab.agent_port, "POST", "/services", placement(port, []),
                                      authorization=auth)
            self.assertEqual(response.status, 201, body)
            record = json.loads(body)
            worker = lab.inspect(port)
            self.assertEqual(worker["pgid"], record["pid"])
            self.assertFalse(worker["canary_leaked"])
            target = {"node_id": NODE, "id": record["id"], "grace_s": 120, "report": True}
            self.assertEqual(self.request(STOP, target, authorized=False), (401, b'{"error":"unauthorized"}'))
            if not release:
                # A saturated RPC deadline must not turn a rejected duration into a stop.
                status, body = self.request(STOP, target | {"grace_s": 1e300})
                self.assertEqual(status, 400, body)
                self.assertEqual(json.loads(body), {"error": "grace_s must be a finite, representable duration"})
            self.assertEqual(lab.row(record["id"])["state"], "running")
            self.assertEqual(lab.inspect(port), worker)

            work = lab.root / "work"
            self.assertFalse((work / "draining").exists())
            with ThreadPoolExecutor(max_workers=1) as pool:
                start = time.monotonic()
                pending = pool.submit(self.request, STOP, target, timeout=80)
                deadline((work / "draining").exists, limit=5)
                row = lab.row(record["id"])
                self.assertEqual(row["state"], "stopped")
                self.assertIsNotNone(row["stopped_at"])
                self.assertFalse(pending.done())
                result = pending.result()
                elapsed = time.monotonic() - start
            print(f"release={release} HTTP {result[0]} in {elapsed:.3f}s "
                  f"draining={(work / 'draining').exists()} drained={(work / 'drained').exists()}", flush=True)
            self.assertEqual(result, (204, b""))
            self.assertTrue((work / "draining").exists())
            if release:
                # v0.9.7 discards grace_s, so Rust escalates after its 10 s default.
                self.assertGreaterEqual(elapsed, 10)
                self.assertLess(elapsed, 20)
                self.assertFalse((work / "drained").exists())
            else:
                self.assertGreaterEqual(elapsed, 61)
                self.assertEqual((work / "drained").read_text(), "done")

            self.assertEqual(lab.row(record["id"])["stopped_at"], row["stopped_at"])
            markers = [rec for _, rec in lab.markers()]
            self.assertCountEqual([rec["pid"] for rec in markers], [record["pid"], worker["pid"]])
            self.assertFalse(any(lab.marker_alive(rec) for rec in markers))
            response, body = exchange(lab.agent_port, "GET", "/services", authorization=auth)
            self.assertEqual((response.status, json.loads(body)), (200, []))

    def test_packaged_cp_uses_agent_default(self):
        self.check_drain(release=True)

    def test_working_cp_waits_for_drain(self):
        self.check_drain(release=False)


if __name__ == "__main__":
    unittest.main(verbosity=2)
