#!/usr/bin/env python3
"""Fail publication when required release assets or checksum sidecars are missing."""

import argparse
import hashlib
import json
from pathlib import Path


CLI_ARCHIVES = (
    ("aarch64-apple-darwin", "tar.gz"),
    ("x86_64-apple-darwin", "tar.gz"),
    ("aarch64-unknown-linux-gnu", "tar.gz"),
    ("x86_64-unknown-linux-gnu", "tar.gz"),
    ("x86_64-pc-windows-msvc", "zip"),
)


def tag_package_assets(release_id):
    version = release_id.removeprefix("v")
    if "-" in version:
        return (
            f"formless_{version}_amd64.deb",
            f"formless-{version}.x86_64.rpm",
        )
    return (
        f"formless_{version}-1_amd64.deb",
        f"formless-{version}-1.x86_64.rpm",
    )


def expected_release_assets(release_id, channel, *, include_macos=True):
    if not include_macos and channel != "main":
        raise ValueError("macOS assets are required for tagged releases")
    required = [f"formless-{release_id}-sbom.cdx.json"]
    required.extend(
        f"formless-{release_id}-{target}.{archive}"
        for target, archive in CLI_ARCHIVES
        if include_macos or not target.endswith("-apple-darwin")
    )
    if channel == "main":
        if include_macos:
            required.extend(
                (
                    f"formless-desktop-{release_id}-aarch64-apple-darwin.dmg",
                    f"formless-desktop-{release_id}-x86_64-apple-darwin.dmg",
                )
            )
        required.extend(
            (
                f"formless-desktop-{release_id}-x86_64-pc-windows-msvc.exe",
                f"formless-desktop-{release_id}-x86_64-unknown-linux-gnu.deb",
                f"formless_{release_id}_amd64.deb",
                f"formless-{release_id}.x86_64.rpm",
            )
        )
    else:
        required.extend(tag_package_assets(release_id))
    return required


def _sha256(path):
    digest = hashlib.sha256()
    with path.open("rb") as asset:
        for chunk in iter(lambda: asset.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def check_release_assets(release_id, channel, assets, *, include_macos=True):
    assets = Path(assets)
    if not assets.is_dir():
        raise ValueError(f"release asset directory is missing: {assets}")
    required = expected_release_assets(release_id, channel, include_macos=include_macos)
    missing = []
    invalid_sboms = []
    invalid_checksums = []
    for name in required:
        path = assets / name
        if not path.is_file() or path.stat().st_size == 0:
            missing.append(name)
            continue
        if name.endswith("-sbom.cdx.json"):
            try:
                sbom = json.loads(path.read_text(encoding="utf-8"))
            except (UnicodeDecodeError, json.JSONDecodeError):
                invalid_sboms.append(name)
            else:
                if (
                    not isinstance(sbom, dict)
                    or sbom.get("bomFormat") != "CycloneDX"
                    or not isinstance(sbom.get("specVersion"), str)
                    or not isinstance(sbom.get("components"), list)
                    or not sbom["components"]
                ):
                    invalid_sboms.append(name)
        checksum = assets / f"{name}.sha256"
        if not checksum.is_file():
            missing.append(checksum.name)
            continue
        fields = checksum.read_text(encoding="ascii").split()
        if len(fields) != 2 or fields[0] != _sha256(path) or fields[1] != name:
            invalid_checksums.append(checksum.name)
    if missing or invalid_sboms or invalid_checksums:
        details = []
        if missing:
            details.append("missing: " + ", ".join(sorted(missing)))
        if invalid_sboms:
            details.append("invalid SBOMs: " + ", ".join(sorted(invalid_sboms)))
        if invalid_checksums:
            details.append("invalid checksums: " + ", ".join(sorted(invalid_checksums)))
        raise ValueError("release asset verification failed (" + "; ".join(details) + ")")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("release_id")
    parser.add_argument("channel", choices=("main", "tag"))
    parser.add_argument("assets", type=Path)
    parser.add_argument("--without-macos", action="store_true", help="Verify an automatic Windows/Linux preview")
    args = parser.parse_args()
    try:
        check_release_assets(
            args.release_id, args.channel, args.assets, include_macos=not args.without_macos
        )
    except ValueError as error:
        parser.error(str(error))


if __name__ == "__main__":
    main()
