"""One headless Run; never relay provider or model output to the Actions log."""

import hashlib
import json
import os
from pathlib import Path
import re
import secrets
import shutil
import subprocess
import sys
import tarfile
import tempfile
from urllib.parse import urlsplit

PIN = "main-f8fe5069c4921708ed7b360eca70ebf67321a0e1"
DIGEST = "c17a0be2b8512dec2f4ba9cf3f179473bf7b6f6ef31a1c70572c58832d1f869a"
MESSAGES = {
    "completed": "Run completed.",
    "invalid-input": "Check the task, model, provider credential, timeout and release pin.",
    "failed": "Installation, Run or Session export failed. Check the pinned release and provider settings.",
    "approval-needed": "A sensitive operation was denied. Supply the needed context as input or review the task locally.",
    "timeout": "The Run exceeded its time limit.",
}


class InvalidInput(ValueError):
    pass


def require(condition):
    if not condition:
        raise InvalidInput()


def flag(value):
    require(value in ("true", "false"))
    return value == "true"


def duration(value):
    match = re.fullmatch(r"(?:(\d{1,5})h)?(?:(\d{1,5})m)?(?:(\d{1,5})s)?", value, re.ASCII)
    require(match)
    h, m, s = map(int, match.groups("0"))
    total = h * 3600 + m * 60 + s
    require(0 < total <= 21600)
    return total


def read_task(workspace, text, name):
    require(bool(text) != bool(name))
    if name:
        path = (workspace / name).resolve()
        require(not Path(name).is_absolute() and path.is_relative_to(workspace) and path.is_file())
        text = path.read_text(encoding="utf-8")
    require(text.strip())
    return text.encode()


def provider_config(base, model, role):
    url = urlsplit(base)
    require(url.hostname and url.username is None and not url.query and not url.fragment)
    require("\\" not in base and not any(c.isspace() for c in base))
    require(url.scheme == "https" or (url.scheme == "http" and url.hostname in ("127.0.0.1", "::1")))
    require(model.strip() and not model.startswith("-") and base.isprintable() and model.isprintable())
    require(not role or re.fullmatch(r"[A-Za-z][A-Za-z0-9_-]{0,63}", role))
    config = f"""[provider]
base_url = {json.dumps(base, ensure_ascii=False)}
model = {json.dumps(model, ensure_ascii=False)}
api_style = "chat"
max_retries = 0
tool_use_nudge = false
[security]
secure = true
trust_writes = false
trusted_paths = []
[naming]
enabled = false
[skills]
auto_create = false
[tools]
approval_summaries = false
"""
    if role:
        config += f'[roles.{role}]\nmodel = {json.dumps(model, ensure_ascii=False)}\n'
    return config


def install(home, version, digest):
    require(re.fullmatch(r"[a-zA-Z0-9][a-zA-Z0-9._-]{0,100}", version))
    if version == PIN:
        require(not digest or digest.lower() == DIGEST)
        digest = DIGEST
    require(re.fullmatch(r"[A-Fa-f0-9]{64}", digest))
    stem = f"formless-{version}-x86_64-unknown-linux-gnu"
    archive = home / "release.tar.gz"
    binary = home / "formless"
    subprocess.run(
        ["curl", "-q", "-fsSL", "--proto", "=https", "--proto-redir", "=https",
         "--retry", "2", "--max-time", "90", "-o", archive,
         f"https://github.com/athiwatc/formless/releases/download/{version}/{stem}.tar.gz"],
        check=True, timeout=290, capture_output=True, env={"PATH": "/usr/bin:/bin"},
    )
    with archive.open("rb") as stream:
        if hashlib.file_digest(stream, "sha256").hexdigest() != digest.lower():
            raise ValueError("release checksum mismatch")
    # Extract only the exact, regular executable. Never unpack arbitrary paths.
    with tarfile.open(archive, "r:gz") as package:
        member = package.getmember(f"{stem}/formless")
        if not member.isfile():
            raise ValueError("missing executable")
        with package.extractfile(member) as source, binary.open("xb") as target:
            shutil.copyfileobj(source, target)
    binary.chmod(0o700)
    return binary


def parse_events(raw, code, approve):
    result = {"session-id": "", "run-id": "", "cost": "", "answer": ""}
    answer, status, trace, denied = "", "", [], False
    for line in raw.splitlines():
        try:
            event = json.loads(line)
        except ValueError:
            if code == 124:  # The watchdog can interrupt a partial JSON line.
                break
            raise
        kind = event["type"]
        if kind == "run_started":
            for field in ("session_id", "run_id"):
                if not re.fullmatch(r"[a-zA-Z0-9_][a-zA-Z0-9_-]{0,127}", event[field]):
                    raise ValueError("invalid identifier")
                result[field.replace("_", "-")] = event[field]
        elif kind == "approval_requested" and not approve:
            denied = True  # Even if the model later reports success.
        elif kind == "message_complete":
            message = event["message"]
            if message["role"] == "assistant" and message["content"].strip():
                answer = message["content"]
        elif kind == "run_usage" and event["usage"].get("cost") is not None:
            result["cost"] = str(event["usage"]["cost"])
        elif kind == "run_finished":
            status = event["status"]
        trace.append({k: event[k] for k in ("type", "session_id", "run_id", "status") if k in event})

    if code == 124:
        outcome = "timeout"
    elif denied:
        outcome = "approval-needed"
    elif code or not result["session-id"] or status != "completed" or not answer:
        outcome = "failed"
    else:
        outcome, result["answer"] = "completed", answer
    return outcome, result, trace


def redact(obj, key):
    if isinstance(obj, str):
        return obj.replace(key, "[redacted]")
    if isinstance(obj, list):
        return [redact(item, key) for item in obj]
    if isinstance(obj, dict):
        return {redact(k, key): redact(v, key) for k, v in obj.items()}
    return obj


def run(home, tmp, key):
    env = os.environ
    require(env["RUNNER_OS"] == "Linux" and env["RUNNER_ARCH"] == "X64")
    workspace = Path(env["GITHUB_WORKSPACE"]).resolve(strict=True)
    task = read_task(workspace, env["FR_TASK"], env["FR_TASK_FILE"])
    seconds = duration(env["FR_TIMEOUT"])
    approve, upload = flag(env["FR_APPROVE"]), flag(env["FR_UPLOAD"])
    model, role = env["FR_MODEL"], env["FR_ROLE"]
    config = provider_config(env["FR_BASE_URL"], model, role)
    binary = install(home, env["FR_VERSION"], env["FR_SHA256"])
    cfg = home / "cfg"
    cfg.mkdir()
    (cfg / "config.toml").write_text(config, encoding="utf-8")
    # Do not inherit unrelated provider credentials, job tokens, or profile overrides.
    child = dict(PATH="/usr/bin:/bin", HOME=str(home), TMPDIR=str(home), LANG="C.UTF-8",
                 FORMLESS_CONFIG_DIR=str(cfg), FORMLESS_DATA_DIR=str(home / "data"),
                 FORMLESS_API_KEY=key, FORMLESS_SECURE="1", FORMLESS_IDLE_GRACE_SECS="3")

    def cli(*args, data=b"", timeout=15):
        return subprocess.run([binary, "--secure", *args], env=child, input=data,
                              cwd=workspace, capture_output=True, timeout=timeout)

    pick = ["--role", role] if role else ["--model", model]
    try:
        try:
            proc = cli("run", "--output", "jsonl-events", "--timeout", f"{seconds}s",
                       "--cwd", workspace, *pick, *(["--yes"] if approve else []), "-",
                       data=task, timeout=seconds + 15)
            raw, code = proc.stdout, proc.returncode
        except subprocess.TimeoutExpired as exc:
            raw, code = exc.stdout or b"", 124
        outcome, result, trace = parse_events(raw, code, approve)
        result["answer"] = result["answer"].replace(key, "[redacted]")
        if upload and result["session-id"]:
            try:
                export = cli("sessions", "export", result["session-id"], "--format", "json")
                export.check_returncode()
                session = json.dumps(redact(json.loads(export.stdout), key), ensure_ascii=False)
                folder = Path(tempfile.mkdtemp(dir=tmp, prefix="formless-export-"))
                try:
                    (folder / "session.json").write_text(session, encoding="utf-8")
                    lines = "".join(json.dumps(row) + "\n" for row in redact(trace, key))
                    (folder / "trace.jsonl").write_text(lines, encoding="utf-8")
                    result["export-dir"] = folder.name
                except Exception:
                    shutil.rmtree(folder)
                    raise
            except (OSError, subprocess.SubprocessError, ValueError):
                if outcome == "completed":
                    outcome, result["answer"] = "failed", ""
                print("::warning::Formless Session export was unavailable.")
        return outcome, result
    finally:
        try:
            cli("daemon", "stop")
        except (OSError, subprocess.SubprocessError):
            print("::warning::Could not confirm Formless daemon shutdown.")


def main():
    os.umask(0o077)
    tmp = Path(os.environ["RUNNER_TEMP"]).resolve(strict=True)
    if sys.argv[1:] == ["cleanup"]:
        name = os.environ["EXPORT_DIR"]
        require(re.fullmatch(r"formless-export-[a-z0-9_]+", name))
        shutil.rmtree(tmp / name)
        return 0

    outputs = {}
    try:
        key = os.environ["FR_API_KEY"]
        require(key and key.isascii() and key.isprintable() and not any(c.isspace() for c in key))
        print("::add-mask::" + key.replace("%", "%25"), flush=True)
        with tempfile.TemporaryDirectory(dir=tmp, prefix="formless-ci-") as home:
            outcome, outputs = run(Path(home), tmp, key)
    except InvalidInput:
        outcome = "invalid-input"
    except (OSError, subprocess.SubprocessError, tarfile.TarError, ValueError, KeyError, TypeError):
        outcome = "failed"
    outputs["exit-class"] = outcome
    with open(os.environ["GITHUB_OUTPUT"], "a", encoding="utf-8") as stream:
        for name, value in outputs.items():
            delimiter = secrets.token_hex(24)
            stream.write(f"{name}<<{delimiter}\n{value}\n{delimiter}\n")
    with open(os.environ["GITHUB_STEP_SUMMARY"], "a", encoding="utf-8") as summary:
        summary.write(f"**Formless: {outcome}.** {MESSAGES[outcome]}\n")
    if outcome != "completed":
        print(f"::error::Formless {outcome}: {MESSAGES[outcome]}")
    return {"completed": 0, "timeout": 124, "approval-needed": 3, "invalid-input": 2}.get(outcome, 1)


if __name__ == "__main__":
    sys.exit(main())
