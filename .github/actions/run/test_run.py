import contextlib
import hashlib
import importlib.util
import io
import json
import os
from pathlib import Path
import subprocess
import sys
import tarfile
import tempfile
import tomllib
import unittest
from unittest.mock import patch

spec = importlib.util.spec_from_file_location("action", Path(__file__).with_name("run.py"))
action = importlib.util.module_from_spec(spec)
spec.loader.exec_module(action)


class ActionTest(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.tmp = tmp = Path(temp.name)
        self.repo = tmp / "repo"
        self.repo.mkdir()
        self.inputs = dict(
            RUNNER_OS="Linux", RUNNER_ARCH="X64", RUNNER_TEMP=str(tmp), GITHUB_WORKSPACE=str(self.repo),
            GITHUB_OUTPUT=str(tmp / "outputs"), GITHUB_STEP_SUMMARY=str(tmp / "summary"),
            FR_API_KEY="fake-key%700", FR_TASK="--yes is text\nnot an argument", FR_TASK_FILE="",
            FR_TIMEOUT="1h30m", FR_MODEL="fixture", FR_ROLE="", FR_VERSION=action.PIN, FR_SHA256="",
            FR_BASE_URL="http://127.0.0.1:1234/v1", FR_APPROVE="false", FR_UPLOAD="true",
            GITHUB_TOKEN="unrelated", FORMLESS_CONFIG_DIR="/unused",
        )
        self.calls = []
        self.code = 0
        self.watchdog = False
        self.fail_export = False
        self.events = [
            dict(type="run_started", session_id="session-1", run_id="run-2"),
            dict(type="message_complete", message=dict(role="assistant", content="draft")),
            dict(type="message_complete", message=dict(role="assistant", content="answer\nEOF\nkey=fake-key%700")),
            dict(type="run_usage", usage=dict(cost=0.0123)),
            dict(type="run_finished", status="completed"),
        ]

    def command(self, args, *, env, cwd, input, timeout, **kwargs):
        self.calls.append(args)
        self.assertEqual(args[1], "--secure")
        self.assertEqual(cwd, self.repo)
        self.assertNotIn("GITHUB_TOKEN", env)
        self.assertEqual(env["FORMLESS_API_KEY"], self.inputs["FR_API_KEY"])
        self.assertEqual(env["FORMLESS_SECURE"], "1")
        cfg = (Path(env["FORMLESS_CONFIG_DIR"]) / "config.toml").read_text()
        self.assertNotIn(self.inputs["FR_API_KEY"], cfg)
        parsed = tomllib.loads(cfg)
        self.assertTrue(parsed["security"]["secure"])
        self.assertFalse(parsed["security"]["trust_writes"])
        if args[2] == "run":
            self.assertEqual(args[-1], "-")
            self.assertEqual(timeout, 5415)
            self.assertEqual(input, self.task.encode())
            if "--role" in args:
                self.assertEqual(parsed["roles"]["reviewer"]["model"], "fixture")
                self.assertNotIn("--model", args)
            data = "".join(json.dumps(row) + "\n" for row in self.events).encode()
            if self.watchdog:
                raise subprocess.TimeoutExpired(args, timeout, output=data[:data.index(b"\n")+1])
            return subprocess.CompletedProcess(args, self.code, data, b"never log me")
        if args[2] == "sessions":
            self.assertEqual(args[3:], ["export", "session-1", "--format", "json"])
            return subprocess.CompletedProcess(args, int(self.fail_export), b'{"text":"fake-key%700"}')
        self.assertEqual(args[2:], ["daemon", "stop"])
        return subprocess.CompletedProcess(args, 0, b"")

    def invoke(self, expected, **changes):
        env = self.inputs | changes
        self.task = env["FR_TASK"] or "review this diff"
        log = io.StringIO()
        for path in ("outputs", "summary"):
            (self.tmp / path).write_text("")
        with patch.dict(os.environ, env, clear=True), patch.object(action, "install", return_value="formless"), \
                patch.object(subprocess, "run", side_effect=self.command), contextlib.redirect_stdout(log):
            self.assertEqual(action.main(), expected)
        self.assertNotIn("never log", log.getvalue())
        self.assertNotIn("fake-key%700", log.getvalue())
        self.assertNotIn("answer\nEOF", log.getvalue())
        self.assertFalse(list(self.tmp.glob("formless-ci-*")))
        raw = (self.tmp / "outputs").read_text()
        self.assertNotIn("fake-key%700", raw)
        outputs = {}
        while raw:
            header, raw = raw.split("\n", 1)
            name, delimiter = header.split("<<")
            outputs[name], raw = raw.split(f"\n{delimiter}\n", 1)
        self.assertIn(outputs["exit-class"], (self.tmp / "summary").read_text())
        return outputs

    def test_success_export_cleanup_and_multiline_output(self):
        result = self.invoke(0)
        self.assertEqual(result["exit-class"], "completed")
        self.assertEqual(result["answer"], "answer\nEOF\nkey=[redacted]")
        self.assertEqual(result["cost"], "0.0123")
        self.assertNotIn("--yes", self.calls[0])
        self.assertIn("--model", self.calls[0])
        self.assertEqual(self.calls[-1][2:], ["daemon", "stop"])
        folder = self.tmp / result["export-dir"]
        self.assertEqual(json.loads((folder / "session.json").read_text()), {"text": "[redacted]"})
        self.assertNotIn("draft", (folder / "trace.jsonl").read_text())
        with patch.dict(os.environ, self.inputs | {"EXPORT_DIR": folder.name}), patch.object(sys, "argv", ["run", "cleanup"]):
            self.assertEqual(action.main(), 0)
        self.assertFalse(folder.exists())

    def test_role_task_file_explicit_opt_in_and_no_upload(self):
        (self.repo / "task.txt").write_text("review this diff")
        self.events.insert(1, dict(type="approval_requested"))
        self.events[-2]["usage"]["cost"] = None
        result = self.invoke(0, FR_TASK="", FR_TASK_FILE="task.txt", FR_ROLE="reviewer",
                             FR_APPROVE="true", FR_UPLOAD="false")
        self.assertEqual(result["cost"], "")
        self.assertNotIn("export-dir", result)
        self.assertIn("--yes", self.calls[0])
        self.assertIn("--role", self.calls[0])
        self.assertEqual(len(self.calls), 2)

    def test_denied_approval_outweighs_completed(self):
        self.events.insert(1, dict(type="approval_requested"))
        result = self.invoke(3, FR_UPLOAD="false")
        self.assertEqual(result["exit-class"], "approval-needed")
        self.assertFalse(result["answer"])
        self.assertIn("denied", (self.tmp / "summary").read_text())

    def test_timeout_and_error(self):
        for code, outcome in [(124, "timeout"), (2, "failed"), (1, "failed")]:
            self.code = code
            result = self.invoke(124 if code == 124 else 1, FR_UPLOAD="false")
            self.assertEqual(result["exit-class"], outcome)
            self.assertFalse(result["answer"])
        self.assertEqual(action.parse_events(b'{"type":"partial', 124, False)[0], "timeout")
        self.assertEqual(action.parse_events(b"", 0, False)[0], "failed")

    def test_outer_watchdog_and_cleanup(self):
        self.watchdog = True
        result = self.invoke(124, FR_UPLOAD="false")
        self.assertEqual(result["exit-class"], "timeout")
        self.assertEqual(result["session-id"], "session-1")
        self.assertEqual(self.calls[-1][2:], ["daemon", "stop"])

    def test_failed_export_fails_closed(self):
        self.fail_export = True
        result = self.invoke(1)
        self.assertEqual(result["exit-class"], "failed")
        self.assertNotIn("export-dir", result)
        self.assertFalse(result["answer"])
        self.assertEqual(self.calls[-1][2:], ["daemon", "stop"])

    def test_invalid_input_never_runs(self):
        (self.repo / "outside").symlink_to(self.tmp / "outputs")
        for change in [
            dict(FR_API_KEY=""), dict(FR_API_KEY="bad\nkey"), dict(FR_TASK=""),
            dict(FR_TASK_FILE="also"), dict(FR_TASK="", FR_TASK_FILE="outside"),
            dict(FR_TASK="", FR_TASK_FILE="../outputs"), dict(FR_APPROVE="yes"), dict(FR_UPLOAD="maybe"),
            dict(FR_BASE_URL="http://example.org/v1"), dict(FR_BASE_URL="https://user@host/v1"),
            dict(FR_ROLE="invalid.name"), dict(FR_MODEL=""), dict(FR_TIMEOUT="0s"), dict(FR_TIMEOUT="7h"),
        ]:
            with self.subTest(change=change):
                self.assertEqual(self.invoke(2, **change)["exit-class"], "invalid-input")
        self.assertFalse(self.calls)

    def test_install_checks_pins_before_extracting_only_the_executable(self):
        with patch.object(subprocess, "run") as curl:
            for version, digest in [("other", ""), (action.PIN, "0" * 64), ("../other", "1" * 64)]:
                with self.assertRaises(action.InvalidInput):
                    action.install(self.tmp, version, digest)
            curl.assert_not_called()
            archive = self.tmp / "release.tar.gz"
            with tarfile.open(archive, "w:gz") as package:
                for name in ("formless-v1-x86_64-unknown-linux-gnu/formless", "other"):
                    info = tarfile.TarInfo(name)
                    info.size = 4
                    package.addfile(info, io.BytesIO(b"test"))
            with self.assertRaisesRegex(ValueError, "checksum"):
                action.install(self.tmp, "v1", "0" * 64)
            self.assertFalse((self.tmp / "formless").exists())
            binary = action.install(self.tmp, "v1", hashlib.sha256(archive.read_bytes()).hexdigest())
            self.assertEqual(binary.read_bytes(), b"test")
            self.assertFalse((self.tmp / "other").exists())


if __name__ == "__main__":
    unittest.main()
