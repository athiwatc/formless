#!/usr/bin/env python3
"""Run native CLI smoke checks from an extracted release archive."""

import argparse
import json
import os
from pathlib import Path
import shutil
import stat
import subprocess
import tarfile
import tempfile
import zipfile


def extract_binary(archive, destination):
    windows = archive.suffix == ".zip"
    binary = "formless.exe" if windows else "formless"
    suffix = ".zip" if windows else ".tar.gz"
    member = f"{archive.name.removesuffix(suffix)}/{binary}"
    if windows:
        with zipfile.ZipFile(archive) as package:
            info = package.getinfo(member)
            if info.is_dir() or stat.S_ISLNK(info.external_attr >> 16):
                raise ValueError("CLI archive member must be a regular file")
            with package.open(info) as source, destination.open("xb") as target:
                shutil.copyfileobj(source, target)
    else:
        with tarfile.open(archive, "r:gz") as package:
            info = package.getmember(member)
            if not info.isfile():
                raise ValueError("CLI archive member must be a regular file")
            with package.extractfile(info) as source, destination.open("xb") as target:
                shutil.copyfileobj(source, target)
        destination.chmod(0o755)
    return destination


def _run(binary, args, env, cwd):
    result = subprocess.run(
        [str(binary), *args],
        cwd=cwd,
        env=env,
        stdin=subprocess.DEVNULL,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        encoding="utf-8",
        errors="replace",
        timeout=30,
    )
    if args == ["doctor", "--json"]:
        try:
            report = json.loads(result.stdout)
        except json.JSONDecodeError as error:
            raise RuntimeError("formless doctor --json did not emit JSON") from error
        if not isinstance(report, dict) or not isinstance(report.get("problems"), list):
            raise RuntimeError("formless doctor --json returned an invalid report")
        expected_status = 0 if not report["problems"] else 1
        if result.returncode != expected_status:
            raise RuntimeError("formless doctor --json returned an unexpected status")
        return
    if result.returncode != 0 or not result.stdout.strip():
        command = "formless " + " ".join(args)
        raise RuntimeError(f"{command} failed or returned empty output")


def smoke_archive(archive):
    archive = Path(archive)
    if not archive.is_file() or archive.suffix not in {".zip", ".gz"}:
        raise ValueError(f"not a release archive: {archive}")
    with tempfile.TemporaryDirectory(prefix="formless-release-smoke-") as directory:
        root = Path(directory)
        binary_name = "formless.exe" if archive.suffix == ".zip" else "formless"
        binary = extract_binary(archive, root / binary_name)
        data_dir = root / "data"
        config_dir = root / "config"
        data_dir.mkdir()
        config_dir.mkdir()
        env = os.environ.copy()
        env["FORMLESS_DATA_DIR"] = str(data_dir)
        env["FORMLESS_CONFIG_DIR"] = str(config_dir)
        for args in (["--version"], ["man"], ["completions", "zsh"], ["doctor", "--json"]):
            _run(binary, args, env, root)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("archive", type=Path)
    args = parser.parse_args()
    smoke_archive(args.archive)


if __name__ == "__main__":
    main()
