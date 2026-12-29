#!/usr/bin/env python3
"""Run with python3 -IB scripts/test_serve_docs.py -v. No real sharing commands run."""

import json
import os
from pathlib import Path
import shutil
import signal
import socket
import subprocess
import tempfile
import time
import unittest


SCRIPTS = Path(__file__).resolve().parent
MINISERVE = '''#!/usr/bin/env python3
import json, os, pathlib, signal, socket, sys, time
args = sys.argv[1:]
root = pathlib.Path(args[-1])
files = {str(p.relative_to(root)): p.read_text(errors="replace") for p in root.rglob("*") if p.is_file()}
pathlib.Path(os.environ["RECORD"]).write_text(json.dumps({"args": args, "root": str(root), "files": files}))
if os.environ.get("HOLD"):
    listener = socket.socket()
    listener.bind(("127.0.0.1", int(args[args.index("--port") + 1])))
    listener.listen()
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(0))
    while True:
        time.sleep(0.02)
sys.exit(int(os.environ.get("SERVER_EXIT", "0")))
'''
TAILSCALE = '''#!/usr/bin/env python3
import json, os, pathlib, sys
with pathlib.Path(os.environ["TS_LOG"]).open("a") as log:
    log.write(json.dumps(sys.argv[1:]) + "\\n")
if sys.argv[1] == "status":
    print(json.dumps({"Self": {"DNSName": "docs.example.ts.net.", "TailscaleIPs": json.loads(os.environ["TS_IPS"])}}))
elif sys.argv[-1] != "off":
    sys.exit(int(os.environ.get("MOUNT_EXIT", "0")))
'''


class ServeDocsTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory(prefix="kwiry-docs-test-")
        self.addCleanup(self.tmp.cleanup)
        self.base = Path(self.tmp.name)
        self.repo = self.base / "repo"
        self.repo.mkdir()
        self.bin = self.base / "bin"
        self.bin.mkdir()
        self.exports = self.base / "exports"
        self.exports.mkdir()
        self.record = self.base / "record.json"
        self.ts_log = self.base / "tailscale.jsonl"
        files = {
            "README.md": '[Guide](docs/guide.md) [Ref][asset] <img src="assets/pic.svg">\n[asset]: assets/linked.txt\n[code](source/linked.rs) [dir](other/) [outside](docs/outside) [ignored](docs/ignored.md)',
            "ROADMAP.md": "Roadmap",
            "docs/guide.md": '[Home](../README.md) [More](../other/README.md) [Page](page.html)',
            "docs/page.html": '<link href="../assets/style.css">',
            "assets/style.css": 'body { background: url("background.svg"); }',
            "assets/background.svg": "Background",
            "assets/pic.svg": "Picture",
            "assets/linked.txt": "Linked text",
            "other/README.md": '[Nested](nested.md)',
            "other/nested.md": "Nested documentation",
            "other/unlinked.txt": "Do not share",
            "source/linked.rs": "// Linked source",
            "source/unlinked.rs": "// Do not share",
            ".gitignore": "docs/ignored.md\n",
            "docs/ignored.md": "Ignored, even though tracked",
        }
        for name, content in files.items():
            self.write(name, content)
        outside = self.base / "private.txt"
        outside.write_text("Outside private data")
        (self.repo / "docs/outside").symlink_to(outside)
        (self.repo / "docs/dir-link").symlink_to(self.base, target_is_directory=True)
        self.git("init", "-q")
        self.git("add", ".")
        self.git("add", "-f", "docs/ignored.md")
        self.git("-c", "user.name=Test", "-c", "user.email=test@example.invalid", "commit", "-qm", "fixture")
        self.write("docs/untracked.md", "Untracked private data")
        self.write("README.md", "Uncommitted private draft")
        # The server executable is not part of the documentation fixture's commit.
        self.write("scripts/serve-docs.sh", Path(os.environ.get("KWIRY_DOCS_SCRIPT", SCRIPTS / "serve-docs.sh")).read_text())
        shutil.copyfile(SCRIPTS / "export-docs.py", self.repo / "scripts/export-docs.py")
        for name, content in [("miniserve", MINISERVE), ("tailscale", TAILSCALE)]:
            (self.bin / name).write_text(content)
            (self.bin / name).chmod(0o700)
        with socket.socket() as listener:
            listener.bind(("127.0.0.1", 0))
            self.port = str(listener.getsockname()[1])
        self.env = dict(os.environ, PATH=f"{self.bin}:{os.environ['PATH']}", TMPDIR=str(self.exports),
                        RECORD=str(self.record), TS_LOG=str(self.ts_log), KWIRY_DOCS_PORT=self.port,
                        TS_IPS='["100.101.102.103", "fd7a:115c:a1e0::1234"]')
        for key in ("HOLD", "SERVER_EXIT", "MOUNT_EXIT"):
            self.env.pop(key, None)

    def write(self, name, content):
        path = self.repo / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(content)

    def git(self, *args):
        subprocess.run(["git", *args], cwd=self.repo, check=True, capture_output=True)

    def command(self, mode):
        return ["bash", str(self.repo / "scripts/serve-docs.sh"), mode]

    def run_mode(self, mode, **env):
        return subprocess.run(self.command(mode), env=dict(self.env, **env), text=True,
                              capture_output=True, timeout=10)

    def assert_clean(self):
        self.assertEqual(list(self.exports.iterdir()), [])
        self.assertTrue((self.repo / "docs/untracked.md").exists())
        self.assertTrue((self.base / "private.txt").exists())

    def assert_scope(self, interfaces):
        record = json.loads(self.record.read_text())
        args = record["args"]
        actual = [args[i + 1] for i, arg in enumerate(args) if arg == "--interfaces"]
        self.assertEqual(actual, interfaces)
        self.assertEqual(args[args.index("--port") + 1], self.port)
        self.assertNotEqual(Path(record["root"]), self.repo)
        self.assertEqual(set(record["files"]), {
            "README.md", "ROADMAP.md", "docs/guide.md", "docs/page.html", "assets/pic.svg",
            "assets/linked.txt", "assets/style.css", "assets/background.svg",
            "other/README.md", "other/nested.md", "source/linked.rs",
        })
        self.assertIn("[Guide]", record["files"]["README.md"])
        self.assertFalse(Path(record["root"]).exists())
        self.assert_clean()

    def test_local_scope_and_cleanup(self):
        result = self.run_mode("local")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn(f"http://127.0.0.1:{self.port}/", result.stdout)
        self.assert_scope(["127.0.0.1"])
        self.assertFalse(self.ts_log.exists())

    def test_tailnet_binds_only_both_tailscale_addresses(self):
        result = self.run_mode("tailnet")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn(f"http://docs.example.ts.net:{self.port}/", result.stdout)
        self.assert_scope(["100.101.102.103", "fd7a:115c:a1e0::1234"])

    def test_tailnet_accepts_single_address_and_filters_other_interfaces(self):
        for addresses, expected in [('["100.101.102.103", "192.168.1.5", "0.0.0.0"]', ["100.101.102.103"]),
                                    ('["fd7a:115c:a1e0::1234"]', ["fd7a:115c:a1e0::1234"])]:
            with self.subTest(addresses=addresses):
                result = self.run_mode("tailnet", TS_IPS=addresses)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assert_scope(expected)

    def test_tailnet_refuses_missing_invalid_or_non_tailscale_address(self):
        for addresses in ("[]", '["not-an-ip"]', '["192.168.1.5"]', '["0.0.0.0", "::"]'):
            with self.subTest(addresses=addresses):
                result = self.run_mode("tailnet", TS_IPS=addresses)
                self.assertNotEqual(result.returncode, 0)
                self.assertFalse(self.record.exists())
                self.assert_clean()

    def test_server_failure_cleans_export(self):
        result = self.run_mode("local", SERVER_EXIT="7")
        self.assertEqual(result.returncode, 7, result.stderr)
        self.assert_scope(["127.0.0.1"])

    def start_held(self, mode, **env):
        process = subprocess.Popen(self.command(mode), env=dict(self.env, HOLD="1", **env),
                                   stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
        self.addCleanup(self.stop, process)
        return process

    @staticmethod
    def stop(process):
        if process.poll() is None:
            process.terminate()
        process.communicate(timeout=10)

    def await_file(self, path, text=""):
        deadline = time.monotonic() + 5
        while time.monotonic() < deadline:
            if path.exists() and (not text or text in path.read_text()):
                return
            time.sleep(0.02)
        self.fail(f"Timed out waiting for {path.name}: {text}")

    def test_term_and_int_clean_export(self):
        for sig, code in [(signal.SIGTERM, 143), (signal.SIGINT, 130)]:
            with self.subTest(signal=sig):
                self.record.unlink(missing_ok=True)
                process = self.start_held("local")
                self.await_file(self.record, '"files"')
                process.send_signal(sig)
                _, stderr = process.communicate(timeout=10)
                self.assertEqual(process.returncode, code, stderr)
                self.assert_scope(["127.0.0.1"])

    def test_tailscale_mounts_loopback_and_unmounts_on_exit(self):
        process = self.start_held("tailscale")
        # The script prints its links after the mount succeeds, so wait for the
        # last line. Stopping it at the mount call would race with the output.
        stdout = ""
        for line in process.stdout:
            stdout += line
            if line.startswith("Press Ctrl+C"):
                break
        process.terminate()
        _, stderr = process.communicate(timeout=10)
        self.assertEqual(process.returncode, 143, stderr)
        self.assertIn("https://docs.example.ts.net/kwiry/", stdout)
        self.assert_scope(["127.0.0.1"])
        calls = [json.loads(line) for line in self.ts_log.read_text().splitlines()]
        self.assertIn(["serve", "--bg", "--set-path=/kwiry", f"http://127.0.0.1:{self.port}"], calls)
        self.assertEqual(calls[-1], ["serve", "--set-path=/kwiry", "off"])

    def test_mount_failure_cleans_export(self):
        process = self.start_held("tailscale", MOUNT_EXIT="8")
        _, stderr = process.communicate(timeout=10)
        self.assertEqual(process.returncode, 8, stderr)
        self.assert_scope(["127.0.0.1"])
        self.assertIn('["serve", "--set-path=/kwiry", "off"]', self.ts_log.read_text())

    def test_unmount_does_not_export_or_start_server(self):
        result = self.run_mode("unmount")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertFalse(self.record.exists())
        self.assertEqual(json.loads(self.ts_log.read_text()), ["serve", "--set-path=/kwiry", "off"])
        self.assert_clean()

    def test_export_failure_cleans_export(self):
        (self.repo / "scripts/export-docs.py").write_text('import sys\nif sys.argv[1] == "export": sys.exit(9)\nelse:\n import shutil\n shutil.rmtree(sys.argv[2])\n')
        result = self.run_mode("local")
        self.assertEqual(result.returncode, 9, result.stderr)
        self.assertFalse(self.record.exists())
        self.assert_clean()


if __name__ == "__main__":
    unittest.main()
