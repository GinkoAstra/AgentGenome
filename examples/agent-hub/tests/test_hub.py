"""Offline tests use the same five toolkit modules and a private store."""
import json
from pathlib import Path
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT))
from prepare import snapshot
from hub import Hub


class TestHub(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.home = self.root / "private"
        store = self.home / ".agents"
        (store / "agents").mkdir(parents=True)
        (store / "lib").symlink_to(Path.home() / ".agents/lib")
        for i in range(27):
            (store / f"agents/demo{i}.md").write_text("---\nname: demo\ndescription: 测试\n---\nhello")
        self.src = self.root / "catalog"
        snapshot(self.home, self.src)
        self.hub = Hub(self.src, self.root / "state")
        self.seq = 0

    def call(self, kind="query", teacher=True, **data):
        self.seq += 1
        msg = {"msg_id": str(self.seq), "from": {"caller_type":"teacher", "machine_id":"local","caller_id":"caller"},
               "kind":kind, "mode":"exact", "payload":data, "reply_to":None}
        result = self.hub.handle(msg, teacher)
        self.assertLessEqual(len(json.dumps(result, ensure_ascii=False).encode()), 2048)
        return result

    def test_pages_and_gap(self):
        self.assertEqual(len(self.call()["checkpoints"]), 5)
        self.assertEqual(len(self.call(offset=25)["checkpoints"]), 2)
        self.assertIn("gap", self.call(name="missing")["summary"])
        self.assertIn("gap", self.call("report")["summary"])

    def test_load_and_backup(self):
        req = dict(name="demo1",cli="codex")
        for _ in range(2):
            pending = self.call("load", **req)
            self.assertEqual(pending["status"],400)
            gate = pending["refs"][0]
            self.assertEqual(self.call("load",approve=True,gate_id=gate, **req)["status"],200)
            self.assertEqual(self.call("load",approve=True,gate_id=gate, **req)["status"],500)
        self.assertTrue(list((self.hub.state / "_backup").iterdir()))
        self.assertIn("zero drift",self.call(op="status",**req)["summary"])
        self.assertFalse((self.home / ".codex").exists())

    def test_bad_inputs_and_downgrade(self):
        for req in [dict(name="../demo"),dict(name="demo1",cli="all"),dict(name="demo1",cli=[])]:
            self.assertEqual(self.call("load",**req)["status"],500)
        self.assertEqual(self.call("load",False,name="demo1",cli="codex")["status"],500)
        self.assertIn("read-only",self.call("load",False,name="demo1")["summary"])
        f=self.src / "source/demo1"
        f.write_text(f.read_text().replace("hello","hallo"))
        self.assertEqual(self.call("load",name="demo1",cli="codex")["status"],500)


    def test_stale_target_and_link(self):
        req = dict(name="demo2", cli="gemini")
        preview = self.call("load", **req)
        home = self.hub.state / "targets/gemini/demo2"
        home.mkdir(parents=True)
        (home / "mine").write_bytes(b"mine")
        self.assertEqual(self.call("load", approve=True, gate_id=preview["refs"][0], **req)["status"], 500)
        self.assertEqual((home / "mine").read_bytes(), b"mine")
        (self.hub.state / "targets/codex").symlink_to(self.home)
        self.assertEqual(self.call("load", cli="codex", name="demo3")["status"], 500)
        self.assertFalse((self.home / "demo3").exists())

    def test_export_and_generated_drift(self):
        out = self.call("load", False, name="demo3")
        path = Path(out["refs"][0])
        self.assertTrue(path.is_absolute() and path.read_text().endswith("hello"))
        self.assertEqual(path.stat().st_mode & 0o222, 0)
        path.chmod(0o600)
        self.assertEqual(self.call("load", False, name="demo3")["status"], 500)
        req = dict(name="demo3", cli="gemini")
        preview = self.call("load", **req)
        self.assertEqual(self.call("load", approve=True, gate_id=preview["refs"][0], **req)["status"], 200)
        file = self.hub.state / "targets/gemini/demo3/.gemini/agents/demo3.md"
        file.write_text("changed")
        self.assertEqual(self.call(op="status", **req)["status"],500)


if __name__ == "__main__":
    unittest.main()
