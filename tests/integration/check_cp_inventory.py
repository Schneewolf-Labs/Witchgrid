"""Packaged CP boundary for rust-agent/tests/run_inventory_source.py --packaged-cp."""

from contextlib import closing
import json
import secrets
import socket
import sqlite3
import subprocess
import time
import unittest

from cp_harness import CPTestCase, HOST, stop_process


NODE = "inventory-fixture"
TEST = "registration::tests::hardware::injected_hardware_registers_with_packaged_cp"
NEED_MB = 17408  # GPU 7 has 18432 free on the first heartbeat and 16384 on the second.


class InventoryCP(CPTestCase):
    def __init__(self, test_bin, scratch, env, label, samples, placements=None):
        super().__init__()
        self.test_bin = test_bin
        self.scratch = scratch
        self.env = env
        self.label = label
        self.samples = samples
        self.placements = placements

    def shortDescription(self):
        return self.label

    def nodes(self):
        status, body = self.request("/nodes")
        self.assertEqual(status, 200, body)
        return json.loads(body)

    def check_json(self, actual, expected):
        # Compare JSON types too. Python otherwise considers True equal to 1.
        self.assertEqual(json.dumps(actual, sort_keys=True), json.dumps(expected, sort_keys=True))

    def check_registry(self, node, expected, url):
        self.assertEqual(node["node_id"], NODE)
        self.assertEqual(node["agent_url"], url)
        self.assertEqual(node["agent_version"], "witchgrid-rust-agent/0.1.0")
        self.assertEqual(node["role"], expected["role"])
        self.assertEqual(node["role"], node["hardware"]["role"])
        # /nodes derives used_mb for AMD. Check the unmodified registration
        # separately in the private CP database, including absent fields.
        db = self.root / "data/witchgrid.db"
        with closing(sqlite3.connect(db.as_uri() + "?mode=ro", uri=True)) as conn:
            rows = conn.execute("SELECT node_id, role, hardware_json, service_vram_json, gpu_usage_json"
                                " FROM nodes").fetchall()
        self.assertEqual(len(rows), 1)
        node_id, role, raw, service_vram, gpu_usage = rows[0]
        self.assertEqual((node_id, role), (NODE, expected["role"]))
        hardware = expected["hardware"]
        self.check_json(json.loads(raw), hardware)
        # The agent reports service_vram and gpu_usage arrays on every
        # register, as v0.9.7 does. This fixture runs no service.
        self.check_json(json.loads(service_vram), [])
        self.assertIsInstance(json.loads(gpu_usage), list)
        # v0.9.7 cp.hml gpus_with_usage: with gpu_usage stored, /nodes adds the
        # services holding VRAM on each GPU, their sum and the rest of used_mb.
        gpus = []
        for gpu in hardware["gpus"]:
            view = {"used_mb": gpu["total_mb"] - gpu["free_mb"]} | gpu
            gpus.append(view | {"services": [], "services_mb": 0, "other_mb": max(view["used_mb"], 0)})
        self.check_json(node["hardware"], hardware | {"gpus": gpus})

    def prepare_preview(self, declarations):
        # The real agent advertises this private declaration. Never POST /services.
        program = self.root / "preview-only"
        program.write_text("#!/bin/sh\n: > spawned\nexit 1\n")
        program.chmod(0o700)
        declaration = declarations / "preview.json"
        declaration.write_text(json.dumps({
            "name": "preview", "argv": [str(program)], "port": 18080, "vram_mb": NEED_MB,
        }))
        declaration.chmod(0o600)
        status, body = self.request("/api/profiles", {
            "name": "preview", "profile": {"binary": "local", "local_service": "preview",
                                          "intent": {}, "extra_flags": []},
        })
        self.assertEqual(status, 201, body)

    def check_preview(self, gpu):
        status, body = self.request("/api/placement_preview", {"profile_name": "preview"})
        self.assertEqual(status, 200, body)
        if gpu is None:
            expected = {"ok": False, "reason": f"no single GPU has {NEED_MB} MB free for local service 'preview'"}
        else:
            expected = {"ok": True, "node_id": NODE, "gpu_indices": [gpu], "cpu_only": False,
                        "est_mb": NEED_MB, "model_path": "local:preview"}
        self.check_json(json.loads(body), expected)
        self.assertFalse((self.root / "spawned").exists())
        print(f"  placement preview {NEED_MB} MB: {body.decode()}", flush=True)

    def runTest(self):
        self.secret = secrets.token_hex(24)
        self.start_cp("WITCHGRID_HEMLOCK_CP_ORACLE", release=True)
        self.assertEqual(self.request("/register", {"node_id": NODE, "hostname": "anonymous"},
                                      authorized=False), (401, b'{"error":"unauthorized"}'))
        self.assertEqual(self.nodes(), [])
        data = self.root / "agent"
        declarations = self.root / "declarations"
        data.mkdir(mode=0o700)
        declarations.mkdir(mode=0o700)
        if self.placements is not None:
            self.assertEqual(len(self.samples), len(self.placements))
            self.prepare_preview(declarations)
        with socket.socket() as sock:
            sock.bind((HOST, 0))
            port = sock.getsockname()[1]
        url = f"http://{HOST}:{port}"
        env = self.env | {
            "WITCHGRID_DATA_DIR": str(data), "WITCHGRID_LOCAL_SERVICES": str(declarations),
            "WITCHGRID_NODE_ID": NODE, "HOSTNAME": "fixture", "WITCHGRID_HEARTBEAT_SECONDS": "1",
            "WITCHGRID_AGENT_PORT": str(port), "WITCHGRID_AGENT_URL": url,
            "WITCHGRID_CP_URL": f"http://{HOST}:{self.port}", "WITCHGRID_SHARED_SECRET": self.secret,
        }
        samples = data / "samples.json"
        samples.write_text(json.dumps(self.samples))
        log = data / "agent.log"
        with samples.open() as stdin, log.open("wb") as output:
            agent = subprocess.Popen([self.test_bin, "--ignored", "--exact", TEST],
                                     cwd=self.scratch, env=env, stdin=stdin,
                                     stdout=output, stderr=subprocess.STDOUT, start_new_session=True)
        self.addCleanup(stop_process, agent)
        previous = []
        for count, sample in enumerate(self.samples, 1):
            deadline = time.monotonic() + 8
            while agent.poll() is None and time.monotonic() < deadline:
                nodes = self.nodes()
                if nodes != previous:
                    break
                time.sleep(0.04)
            else:
                self.fail(f"missing registration {count}, previous={previous!r}\n{log.read_text()}")
            self.assertEqual(len(nodes), 1)
            self.check_registry(nodes[0], sample["expected"], url)
            observed = {key: nodes[0][key] for key in ("role", "hardware")}
            print(f"  {self.label} registration {count} SQLite and /nodes passed: {json.dumps(observed)}",
                  flush=True)
            if self.placements is not None:
                self.check_preview(self.placements[count - 1])
            previous = nodes
            (data / f"checked-{count}").touch()
        self.assertEqual(agent.wait(timeout=5), 0, log.read_text())
        self.assertIn(f"test {TEST} ... ok", log.read_text())


def check_packaged_cp(test_bin, scratch, env, sequences):
    """One fresh, authenticated CP and one injected agent per source sequence."""
    cpu_boot = "empty NVIDIA boot"
    suite = unittest.TestSuite([InventoryCP(test_bin, scratch, env, cpu_boot, sequences[cpu_boot],
                                            placements=(None, 7, None))])
    for label, samples in sequences.items():
        if label != cpu_boot:
            suite.addTest(InventoryCP(test_bin, scratch, env, label, samples))
    if not unittest.TextTestRunner(verbosity=2).run(suite).wasSuccessful():
        raise SystemExit("Packaged v0.9.7 CP inventory checks failed")
