#!/usr/bin/env python3
"""Nonpublishing regression fixtures for image identity and channel verdicts."""
import ast
from email.message import Message
import hashlib
import importlib.util
import io
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tarfile
import tempfile
from textwrap import dedent
import unittest
from unittest.mock import Mock, patch
from urllib.error import HTTPError
import zipfile

ROOT = Path(__file__).resolve().parents[1]
spec = importlib.util.spec_from_file_location("release_image", ROOT / "scripts/push-release-image.py")
image = importlib.util.module_from_spec(spec)
spec.loader.exec_module(image)
assets_spec = importlib.util.spec_from_file_location(
    "release_assets", ROOT / "scripts/check-release-assets.py"
)
assets_check = importlib.util.module_from_spec(assets_spec)
assets_spec.loader.exec_module(assets_check)
smoke_spec = importlib.util.spec_from_file_location(
    "release_archive_smoke", ROOT / "scripts/smoke-release-archive.py"
)
smoke = importlib.util.module_from_spec(smoke_spec)
smoke_spec.loader.exec_module(smoke)
TESTED = "sha256:" + "a" * 64
MANIFEST = "sha256:" + "b" * 64
REF = "ghcr.io/athiwatc/formless"


class ReleasePublication(unittest.TestCase):
    def test_preflight_checks_tag_before_reading_registry_credentials(self):
        for version, code in (("v0.1.0", 0), ("v0.1.0-rc.1", 0), ("v0.1.0+metadata", 1)):
            with self.subTest(version=version):
                result = subprocess.run(
                    [image.sys.executable, str(ROOT / "scripts/push-release-image.py"), "--check-version"],
                    env={"GITHUB_REF_NAME": version}, capture_output=True, text=True, timeout=5,
                )
                self.assertEqual(result.returncode, code, result.stderr)

    def test_summary_outcomes(self):
        for outcomes, latest, code, expected in [
            (["success"] * 5, "promoted", 0,
             ["| GitHub Release | published |", "| AUR | published |",
              "| Docker (ghcr.io) | published (latest promoted) |"]),
            (["failure", "skipped", "skipped", "skipped", "skipped"], "", 1,
             ["| GitHub Release | FAILED |", "| AUR | not run (earlier step failed or cancelled) |",
              "| Docker (ghcr.io) | not run (required publication steps did not complete) |"]),
            (["success", "skipped", "success", "skipped", "success"],
             "skipped (not the highest stable tag)", 0,
             ["| Homebrew tap | skipped (no secret) |", "| winget | published |",
              "| Docker (ghcr.io) | published (latest skipped: not the highest stable tag) |"]),
            (["success", "failure", "success", "cancelled", "failure"], "", 1,
             ["| Homebrew tap | FAILED |", "| AUR | cancelled |", "| Docker (ghcr.io) | FAILED |"]),
        ]:
            with self.subTest(outcomes=outcomes), tempfile.TemporaryDirectory() as directory:
                summary = Path(directory) / "summary"
                result = subprocess.run(
                    ["bash", str(ROOT / "scripts/release-channel-summary.sh"), *outcomes],
                    env={**os.environ, "GITHUB_STEP_SUMMARY": str(summary), "DOCKER_LATEST": latest},
                    capture_output=True, text=True, timeout=5,
                )
                self.assertEqual(result.returncode, code, result.stderr)
                text = summary.read_text()
                for row in expected:
                    self.assertIn(row, text)

    def test_summary_preserves_partial_docker_publication(self):
        with tempfile.TemporaryDirectory() as directory:
            summary = Path(directory) / "summary"
            result = subprocess.run(
                ["bash", str(ROOT / "scripts/release-channel-summary.sh"),
                 "success", "skipped", "skipped", "skipped", "failure"],
                env={**os.environ, "GITHUB_STEP_SUMMARY": str(summary),
                     "DOCKER_VERSION": "published", "DOCKER_LATEST": ""},
                capture_output=True, text=True, timeout=5,
            )
            self.assertEqual(result.returncode, 1, result.stderr)
            self.assertIn("| Docker (ghcr.io) | version published (job failure, latest unverified) |",
                          summary.read_text())

    def test_summary_distinguishes_prerelease_from_missing_channel_secrets(self):
        with tempfile.TemporaryDirectory() as directory:
            summary = Path(directory) / "summary"
            subprocess.run(
                ["bash", str(ROOT / "scripts/release-channel-summary.sh"),
                 "success", "skipped", "skipped", "skipped", "success"],
                env={"PATH": os.environ["PATH"], "GITHUB_STEP_SUMMARY": str(summary), "PRERELEASE": "true"},
                check=True, timeout=5,
            )
            for channel in ("Homebrew tap", "winget", "AUR"):
                self.assertIn(f"| {channel} | skipped (prerelease) |", summary.read_text())

    def test_prerelease_cannot_render_stable_channel_manifests(self):
        with tempfile.TemporaryDirectory() as directory:
            out = Path(directory) / "manifests"
            manifest = Path(directory) / "Cargo.toml"
            manifest.write_text('[workspace.package]\nversion = "0.2.0-rc.1"\n')
            result = subprocess.run(
                ["bash", str(ROOT / "scripts/render-packaging.sh"), "0.2.0-rc.1", directory, str(out)],
                env={**os.environ, "MANIFEST": str(manifest)}, capture_output=True, text=True, timeout=5,
            )
            self.assertEqual(result.returncode, 1)
            self.assertIn("stable channel manifests cannot be rendered for prerelease", result.stderr)
            self.assertFalse(out.exists())

    def test_workflow_classifies_tags_before_publication(self):
        workflow = (ROOT / ".github/workflows/release.yml").read_text()
        preflight = workflow.split("\n  version-check:\n", 1)[1].split("\n  build:\n", 1)[0]
        classify = re.search(r"(?m)^        id: tag-kind\n[^\n]+\n        run: \|\n((?:          [^\n]+\n)+)", preflight)
        self.assertIsNotNone(classify)
        self.assertIn("prerelease: ${{ steps.tag-kind.outputs.prerelease }}", preflight)
        with tempfile.TemporaryDirectory() as directory:
            output = Path(directory) / "output"
            for version, expected in (("v0.2.0-rc.1", "true"), ("v0.2.0", "false"), ("v0.2.0+build", None)):
                with self.subTest(version=version):
                    output.write_text("")
                    result = subprocess.run(
                        ["bash", "-e", "-c", dedent(classify[1])], cwd=ROOT,
                        env={"PATH": os.environ["PATH"], "GITHUB_REF_NAME": version,
                             "GITHUB_OUTPUT": str(output)},
                        capture_output=True, text=True, timeout=5,
                    )
                    self.assertEqual(result.returncode, int(expected is None), result.stderr)
                    self.assertEqual(output.read_text(), f"prerelease={expected}\n" if expected else "")

        release = workflow.split("\n  publish:\n", 1)[1].split("\n  docker-publish:\n", 1)[0]
        stable = "needs.version-check.outputs.prerelease == 'false'"
        self.assertIn("prerelease: ${{ needs.version-check.outputs.prerelease }}", release)
        self.assertIn("make_latest: ${{ needs.version-check.outputs.prerelease == 'true' && 'false' || '' }}", release)
        self.assertIn(f"name: Render Homebrew, AUR and winget files\n        if: {stable}", release)
        for secret in ("TAP_TOKEN", "WINGET_TOKEN", "AUR_KEY"):
            self.assertIn(f"if: {stable} && env.{secret} != ''", release)
        for path in ("packaging-out/aur/PKGBUILD", "packaging-out/homebrew/formless.rb", "packaging-out/winget/*.yaml"):
            self.assertIn("${{ " + stable + f" && '{path}' || ''" + " }}", release)

    def test_prerelease_binary_packages_use_versions_that_sort_before_stable(self):
        workflow = (ROOT / ".github/workflows/release.yml").read_text()
        packages = re.split(r"(?m)^      - ", workflow.split("      - name: Packages\n", 1)[1], maxsplit=1)[0]
        run = dedent(packages.split("        run: |\n", 1)[1])
        checksum = re.split(r"(?m)^      - ", workflow.split("      - name: Checksum release files\n", 1)[1], maxsplit=1)[0]
        self.assertIn("working-directory: dist", checksum)
        checksum_run = checksum.split("        run: ", 1)[1].strip()
        run += f"\n(cd dist && {checksum_run})\n"
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            for subdir in ("target/debian", "target/generate-rpm", "dist", "bin"):
                (root / subdir).mkdir(parents=True)
            (root / "target/debian/formless_0.2.0-1_amd64.deb").touch()
            (root / "target/generate-rpm/formless-0.2.0-1.x86_64.rpm").touch()
            (root / "bin/dpkg").write_text("#!/bin/sh\nexit 0\n")
            (root / "bin/sha256sum").write_text('#!/bin/sh\nprintf "digest  %s\\n" "$1"\n')
            (root / "bin/cargo").write_text(
                '#!/bin/sh\nif [ "$1" = pkgid ]; then echo "path+file:///repo#formless-bin@0.2.0"; '
                'else printf "%s\\n" "$@" >> args; fi\n'
            )
            for command in (root / "bin").iterdir():
                command.chmod(0o755)
            for kind, tag, run_number in (("", "main", "9"), ("", "main", "10"),
                                          ("false", "v0.2.0", ""), ("true", "v0.2.0-rc.1-hotfix", "")):
                with self.subTest(tag=tag, run_number=run_number):
                    dist = root / "dist"
                    for file in dist.iterdir():
                        file.unlink()
                    args = root / "args"
                    args.write_text("")
                    subprocess.run(
                        ["bash", "-e", "-c", run], cwd=root,
                        env={"PATH": f'{root / "bin"}:{os.environ["PATH"]}', "PRERELEASE": kind,
                             "GITHUB_REF_NAME": tag, "GITHUB_RUN_NUMBER": run_number,
                             "GITHUB_REF": f"refs/{'heads' if tag == 'main' else 'tags'}/{tag}",
                             "RELEASE_ID": "main-preview"}, check=True, timeout=5,
                    )
                    actual = args.read_text().splitlines()
                    if tag == "main":
                        self.assertIn("--deb-version", actual)
                        self.assertIn(f"0.2.0~main.{run_number}-1", actual)
                        self.assertIn("--set-metadata", actual)
                        self.assertIn(f'version="0.2.0~main.{run_number}"', actual)
                        names = ["formless_main-preview_amd64.deb", "formless-main-preview.x86_64.rpm"]
                    elif kind == "true":
                        self.assertIn("--deb-version", actual)
                        self.assertIn("0.2.0~rc.1+hotfix-1", actual)
                        self.assertIn("--set-metadata", actual)
                        self.assertIn('version="0.2.0~rc.1+hotfix"', actual)
                        names = ["formless_0.2.0-rc.1-hotfix_amd64.deb", "formless-0.2.0-rc.1-hotfix.x86_64.rpm"]
                    else:
                        self.assertNotIn("--deb-version", actual)
                        self.assertNotIn("--set-metadata", actual)
                        names = [
                            "formless_0.2.0-1_amd64.deb",
                            "formless-0.2.0-1.x86_64.rpm",
                        ]
                    for name in names:
                        self.assertTrue((dist / name).is_file())
                        self.assertEqual((dist / (name + ".sha256")).read_text(), f"digest  {name}\n")

    def test_new_version_push_and_latest_uses_the_verified_manifest(self):
        registry = Mock()
        registry.manifest.side_effect = [None, (TESTED, MANIFEST), (TESTED, MANIFEST)]
        with patch.object(image, "docker", return_value=TESTED) as docker, patch.object(
            image, "newest_stable_tag", return_value="v9.8.7"
        ):
            output = io.StringIO()
            self.assertEqual(image.publish(registry, "v9.8.7", "local-test", TESTED, output), "promoted")
        self.assertEqual(output.getvalue(), "version=published\n")
        commands = [call.args for call in docker.call_args_list]
        self.assertIn(("image", "tag", TESTED, REF + ":v9.8.7"), commands)
        self.assertIn(("image", "push", REF + ":v9.8.7"), commands)
        self.assertIn(("image", "rm", REF + ":v9.8.7"), commands)
        self.assertEqual(commands[-1], ("buildx", "imagetools", "create", "--prefer-index=false",
                                        "--tag", REF + ":latest", REF + "@" + MANIFEST))
        self.assertEqual([call.args for call in registry.manifest.call_args_list],
                         [("v9.8.7",), ("v9.8.7",), ("latest",)])

    def test_old_and_prerelease_reruns_preserve_version_and_latest(self):
        for version in ("v9.8.6", "v10.0.0-rc.1"):
            registry = Mock()
            registry.manifest.return_value = (TESTED, MANIFEST)
            with self.subTest(version=version), patch.object(image, "docker", return_value=TESTED) as docker, patch.object(
                image, "newest_stable_tag", return_value="v9.8.7"
            ):
                self.assertEqual(image.publish(registry, version, "local-test", TESTED, io.StringIO()),
                                 "skipped (not the highest stable tag)")
                docker.assert_called_once_with("image", "inspect", "--format", "{{.Id}}", "local-test")
                registry.manifest.assert_called_once_with(version)

    def test_mismatched_local_or_registry_image_refuses_mutation(self):
        for local_id in (TESTED, MANIFEST):
            registry = Mock()
            registry.manifest.return_value = (MANIFEST, TESTED)
            with self.subTest(local_id=local_id), patch.object(image, "docker", return_value=local_id) as docker:
                with self.assertRaisesRegex(ValueError, "different image|smoke-tested image"):
                    image.publish(registry, "v9.8.7", "local-test", TESTED, io.StringIO())
                docker.assert_called_once_with("image", "inspect", "--format", "{{.Id}}", "local-test")
                if local_id == MANIFEST:
                    registry.manifest.assert_not_called()

    def test_failed_version_push_does_not_promote_and_cleans_local_tag(self):
        registry = Mock()
        registry.manifest.return_value = None

        def docker_fixture(*args):
            if args[:2] == ("image", "push"):
                raise subprocess.CalledProcessError(1, args)
            return TESTED

        with patch.object(image, "docker", side_effect=docker_fixture) as docker:
            with self.assertRaises(subprocess.CalledProcessError):
                image.publish(registry, "v9.8.7", "local-test", TESTED, io.StringIO())
        self.assertEqual(docker.call_args.args, ("image", "rm", REF + ":v9.8.7"))
        self.assertFalse(any(call.args[0] == "buildx" for call in docker.call_args_list))

    def test_registry_absence_and_failure_are_distinct(self):
        for status, code, absence in [(404, "MANIFEST_UNKNOWN", True),
                                      (404, "NAME_UNKNOWN", True),
                                      (404, "DENIED", False),
                                      (401, "UNAUTHORIZED", False),
                                      (503, "UNAVAILABLE", False)]:
            with self.subTest(status=status, code=code), patch.object(image, "registry_response") as request:
                request.return_value = (b'{"token":"fixture"}', Message())
                registry = image.Registry("fixture", "fixture")
                request.side_effect = HTTPError("https://ghcr.io/fixture", status, code, {},
                                                io.BytesIO(json.dumps({"errors": [{"code": code}]}).encode()))
                if absence:
                    self.assertIsNone(registry.manifest("v0.1.0"))
                else:
                    with self.assertRaises(HTTPError):
                        registry.manifest("v0.1.0")

    def test_registry_refreshes_a_pull_token_once_after_expiry(self):
        body = json.dumps({"schemaVersion": 2, "mediaType": image.MANIFEST_TYPES[0],
                           "config": {"digest": TESTED}}).encode()
        digest = "sha256:" + hashlib.sha256(body).hexdigest()
        headers = Message()
        headers["Docker-Content-Digest"] = digest

        def expired():
            return HTTPError("https://ghcr.io/fixture", 401, "expired", {}, io.BytesIO(b""))

        for last_result in ((body, headers), expired()):
            with self.subTest(last_result=type(last_result)), patch.object(image, "registry_response") as request:
                request.side_effect = [
                    (b'{"token":"initial"}', Message()), expired(),
                    (b'{"token":"fresh"}', Message()), last_result,
                ]
                registry = image.Registry("fixture", "fixture")
                if isinstance(last_result, HTTPError):
                    with self.assertRaises(HTTPError):
                        registry.manifest("v0.1.0")
                else:
                    self.assertEqual(registry.manifest("v0.1.0"), (TESTED, digest))
                self.assertEqual(request.call_count, 4)
                self.assertEqual(request.call_args_list[1].args[2], "Bearer initial")
                self.assertEqual(request.call_args_list[3].args[2], "Bearer fresh")

    def test_failed_latest_still_records_the_verified_version(self):
        registry = Mock()
        registry.manifest.return_value = (TESTED, MANIFEST)

        def docker_fixture(*args):
            if args[0] == "buildx":
                raise subprocess.CalledProcessError(1, args)
            return TESTED

        output = io.StringIO()
        with patch.object(image, "docker", side_effect=docker_fixture), patch.object(
            image, "newest_stable_tag", return_value="v9.8.7"
        ):
            with self.assertRaises(subprocess.CalledProcessError):
                image.publish(registry, "v9.8.7", "local-test", TESTED, output)
        self.assertEqual(output.getvalue(), "version=published\n")

    def test_registry_manifest_requires_supported_format_and_matching_digest(self):
        body = json.dumps({"schemaVersion": 2, "mediaType": image.MANIFEST_TYPES[0],
                           "config": {"digest": TESTED}}).encode()
        expected = "sha256:" + hashlib.sha256(body).hexdigest()
        headers = Message()
        headers["Docker-Content-Digest"] = expected
        with patch.object(image, "registry_response") as request:
            request.return_value = (b'{"token":"fixture"}', Message())
            registry = image.Registry("fixture", "fixture")
            request.return_value = (body, headers)
            self.assertEqual(registry.manifest("v0.1.0"), (TESTED, expected))
            headers.replace_header("Docker-Content-Digest", TESTED)
            with self.assertRaisesRegex(ValueError, "unverified"):
                registry.manifest("v0.1.0")

    def test_version_order_ignores_prereleases_and_nonversion_tags(self):
        with tempfile.TemporaryDirectory() as directory:
            def git(*args):
                return subprocess.run(
                    ["git", "-C", directory, *args], stdout=subprocess.PIPE,
                    stderr=subprocess.PIPE, text=True, check=True,
                )

            git("init")
            git("-c", "user.name=Fixture", "-c", "user.email=fixture@example.invalid",
                "-c", "commit.gpgsign=false", "commit", "--allow-empty", "-m", "Fixture")
            for tag in ("v2.0.0-rc.1", "v1.9.0", "v1.10.0", "v99", "v0002.0.0"):
                git("tag", tag)
            with patch.object(image.subprocess, "check_output", side_effect=lambda args, **_: git(*args[1:]).stdout):
                self.assertEqual(image.newest_stable_tag(), "v1.10.0")

    def test_workflow_keeps_public_images_behind_smoke_and_github_assets(self):
        workflow = (ROOT / ".github/workflows/release.yml").read_text()
        build = workflow.split("\n  docker:\n", 1)[1].split("\n  publish:\n", 1)[0]
        release = workflow.split("\n  publish:\n", 1)[1].split("\n  docker-publish:\n", 1)[0]
        docker = workflow.split("\n  docker-publish:\n", 1)[1].split("\n  channel-summary:\n", 1)[0]
        dependencies = re.search(r"^    needs: \[(.+)\]$", build, re.M).group(1)
        self.assertEqual(set(dependencies.split(", ")), {"version-check", "build", "linux", "linux-install-test"})
        self.assertEqual(build.count("uses: docker/build-push-action@"), 1)
        self.assertIn("load: true", build)
        self.assertNotIn("packages: write", build)
        self.assertNotIn("push: true", build)
        self.assertLess(build.index("Smoke private container"), build.index("docker image save"))
        self.assertIn("needs: [version-check, build, linux, linux-install-test, docker]", release)
        self.assertIn("fail_on_unmatched_files: true", release)
        self.assertRegex(release, r"uses: softprops/action-gh-release@[0-9a-f]{40} #[^\n]+\n        id: release")
        self.assertIn("release: ${{ steps.release.outcome }}", release)
        self.assertIn("needs: [docker, publish]", docker)
        self.assertIn("needs.publish.outputs.release == 'success'", docker)
        self.assertIn("artifact-ids: ${{ env.IMAGE_ARTIFACT_ID }}", docker)
        self.assertIn("merge-multiple: true", docker)
        self.assertIn("fetch-depth: 0", docker)
        self.assertIn("queue: max", docker)
        self.assertIn("version: v0.31.0", docker)
        self.assertNotIn("contents: write", docker)
        self.assertIn("DOCKER: ${{ needs.docker-publish.result }}", workflow)
        self.assertIn("DOCKER_VERSION: ${{ needs.docker-publish.outputs.version }}", workflow)

    def test_release_and_baseline_build_and_check_oci_identity(self):
        dockerfile = (ROOT / "Dockerfile").read_text()
        self.assertIn('org.opencontainers.image.source="https://github.com/athiwatc/formless"', dockerfile)
        self.assertIn('org.opencontainers.image.licenses="Apache-2.0"', dockerfile)
        for workflow in ("release.yml", "release-baseline.yml"):
            text = (ROOT / ".github/workflows" / workflow).read_text()
            for label, field in (("version", "ref_name"), ("revision", "sha")):
                self.assertIn(f"org.opencontainers.image.{label}=${{{{ github.{field} }}}}", text)
                self.assertIn(f'index .Config.Labels "org.opencontainers.image.{label}"', text)

    def test_release_cli_builds_always_enable_embedded_naming(self):
        for file in (".github/workflows/ci.yml", ".github/workflows/release.yml",
                     ".github/workflows/release-baseline.yml", "Dockerfile"):
            with self.subTest(file=file):
                commands = [line for line in (ROOT / file).read_text().splitlines()
                            if "--release" in line and any(command in line for command in
                                                          ("cargo build ", "cargo run ", "cargo chef cook "))]
                self.assertTrue(commands)
                for command in commands:
                    self.assertIn("--features formless-bin/embedded-llm", command)
        formula = (ROOT / "packaging/homebrew/formless.rb").read_text()
        self.assertIn('"--features", "formless-core/embedded-llm"', formula)

    def test_source_installer_enables_naming_for_checkout_git_and_older_tags(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            checkout = ROOT / "scripts/install.sh"
            standalone = root / "scripts/install.sh"
            standalone.parent.mkdir()
            shutil.copyfile(checkout, standalone)
            cargo = root / "cargo"
            cargo.write_text('#!/bin/sh\nprintf "%s\\n" "$@" > "$HOME/args"\n')
            cargo.chmod(0o755)
            for script, version, feature in (
                (checkout, "", "embedded-llm"),
                (standalone, "", "embedded-llm"),
                (standalone, "0.1.0", "formless-core/embedded-llm"),
            ):
                with self.subTest(script=script, version=version):
                    env = {"HOME": tmp, "PATH": f"{tmp}:{os.environ['PATH']}",
                           "PREFIX": str(root / "prefix"), "FORMLESS_FROM_SOURCE": "1",
                           "FORMLESS_VERSION": version}
                    subprocess.run(["sh", str(script)], capture_output=True, text=True,
                                   check=True, timeout=10, env=env)
                    args = (root / "args").read_text().splitlines()
                    (root / "args").unlink()
                    self.assertEqual(args[0], "install")
                    self.assertIn("--locked", args)
                    self.assertEqual(args[args.index("--features") + 1], feature)
                    self.assertIn("--path" if script == checkout else "--git", args)
                    if version:
                        self.assertEqual(args[args.index("--tag") + 1], "v" + version)

    def test_release_uses_immutable_action_revisions(self):
        workflow = (ROOT / ".github/workflows/release.yml").read_text()
        actions = re.findall(r"^\s*(?:- )?uses:\s+(\S+)", workflow, re.M)
        self.assertTrue(actions)
        for action in actions:
            with self.subTest(action=action):
                self.assertRegex(action, r"^[^@]+@[0-9a-f]{40}$")

    def test_linux_release_uses_hosted_containers_and_limits_gemm_override_to_arm_tests(self):
        workflow = (ROOT / ".github/workflows/release.yml").read_text()
        linux = workflow.split("\n  linux:\n", 1)[1].split("\n  linux-install-test:\n", 1)[0]
        install = workflow.split("\n  linux-install-test:\n", 1)[1].split("\n  docker:", 1)[0]
        self.assertIn("os: ubuntu-24.04\n            target: x86_64-unknown-linux-gnu", linux)
        self.assertIn("os: ubuntu-24.04-arm\n            target: aarch64-unknown-linux-gnu", linux)
        self.assertIn("container: rust:1-bullseye", linux)
        self.assertIn("runs-on: ubuntu-24.04\n    container: ${{ matrix.image }}", install)

        step = linux.split("      - name: Workspace tests\n", 1)[1].split("\n      - ", 1)[0]
        run = dedent(step.split("        run: |\n", 1)[1])
        for arch, options in (("X64", []), ("ARM64", ["--config", "profile.test.package.gemm-f16.opt-level=3"])):
            with self.subTest(arch=arch):
                args = subprocess.check_output(
                    ["bash", "-e", "-c", "cargo() { printf '%s\\n' \"$@\"; }\n" + run],
                    env={**os.environ, "RUNNER_ARCH": arch},
                    text=True,
                    timeout=5,
                ).splitlines()
                self.assertEqual(
                    args,
                    ["test", "--workspace", "--locked", "--features", "formless-bin/embedded-llm", *options],
                )

    def test_rpm_install_smoke_test_includes_documentation(self):
        for filename, step in (
            ("release.yml", "Install and run"),
            ("release-baseline.yml", "Verify, install and smoke (disposable container only)"),
        ):
            with self.subTest(workflow=filename):
                workflow = (ROOT / ".github/workflows" / filename).read_text()
                install = workflow.split(f"      - name: {step}\n", 1)[1].split("\n      - name:", 1)[0]
                self.assertIn("dnf --setopt=tsflags= install -y ./*.rpm", install)
                self.assertIn("test -f /usr/share/licenses/formless/LICENSE", install)

    def test_publication_verifies_required_assets_and_checksums(self):
        workflow = (ROOT / ".github/workflows/release.yml").read_text()
        stable = workflow.split("\n  publish:\n", 1)[1].split("\n  docker-publish:\n", 1)[0]
        main = workflow.split("\n  publish-main:\n", 1)[1]
        linux = workflow.split("\n  linux:\n", 1)[1].split("\n  linux-install-test:\n", 1)[0]
        self.assertIn('run: python3 scripts/check-release-assets.py "$RELEASE_ID" tag assets', stable)
        self.assertIn('run: python3 scripts/check-release-assets.py "$RELEASE_ID" main assets', main)
        self.assertLess(stable.index("Verify release assets and checksums"), stable.index("softprops/action-gh-release"))
        self.assertLess(main.index("Verify release assets and checksums"), main.index("softprops/action-gh-release"))
        self.assertIn('asset_version="$RELEASE_ID"', linux)
        self.assertIn('cp target/debian/*.deb "dist/formless_${asset_version}_amd64.deb"', linux)
        self.assertIn('cp target/generate-rpm/*.rpm "dist/formless-${asset_version}.x86_64.rpm"', linux)
        self.assertIn("assets/formless_*.deb", main)
        self.assertIn("assets/*.sha256", main)

    def test_manual_main_dispatch_creates_a_draft_without_replacing_main_prereleases(self):
        workflow = (ROOT / ".github/workflows/release.yml").read_text()
        stable = workflow.split("\n  publish:\n", 1)[1].split("\n  docker-publish:\n", 1)[0]
        main = workflow.split("\n  publish-main:\n", 1)[1]
        self.assertIn("if: github.event_name == 'push' && startsWith(github.ref, 'refs/tags/v')", stable)
        self.assertIn("if: github.event_name == 'push'", main)
        self.assertIn("\n  workflow_dispatch:\n", workflow)
        self.assertIn("format('dry-run-{0}-{1}', github.run_id, github.run_attempt)", main)
        self.assertIn("draft: ${{ github.event_name == 'workflow_dispatch' }}", main)
        self.assertIn("generate_release_notes: ${{ github.event_name == 'workflow_dispatch' }}", main)
        self.assertIn("target_commitish: ${{ github.sha }}", main)
        self.assertIn("prerelease: true", main)
        self.assertIn("make_latest: false", main)

    def test_dispatch_ref_routing_never_runs_stable_distribution_or_registry_writes(self):
        workflow = (ROOT / ".github/workflows/release.yml").read_text()
        docs = (ROOT / "packaging/README.md").read_text()
        parts = re.split(r"(?m)^  ([\w-]+):\n", workflow.split("\njobs:\n", 1)[1])
        jobs = dict(zip(parts[1::2], parts[2::2]))
        self.assertIn("if: github.event_name == 'push' && startsWith(github.ref, 'refs/tags/v')", jobs["publish"])
        self.assertIn("if: github.event_name == 'push' && startsWith(github.ref, 'refs/tags/v')", jobs["docker"])
        self.assertIn(
            "if: github.event_name == 'push' && startsWith(github.ref, 'refs/tags/v') && needs.publish.outputs.release == 'success'",
            jobs["docker-publish"],
        )
        self.assertIn(
            "if: always() && github.event_name == 'push' && startsWith(github.ref, 'refs/tags/v')",
            jobs["channel-summary"],
        )
        self.assertIn("Only `main` is supported for a manual release dry-run", docs)
        self.assertIn("Dispatches on other refs are unsupported and publish nothing.", docs)
        self.assertIn("does not update Homebrew, AUR, winget or Docker registries.", " ".join(docs.split()))

    def test_event_routes_and_draft_payloads_from_workflow_expressions(self):
        workflow = (ROOT / ".github/workflows/release.yml").read_text()
        parts = re.split(r"(?m)^  ([\w-]+):\n", workflow.split("\njobs:\n", 1)[1])
        jobs = dict(zip(parts[1::2], parts[2::2]))

        def evaluate_condition(expression, context):
            expression = re.sub(
                r"startsWith\(([\w.]+),\s*('[^']*')\)",
                lambda match: str(
                    context[match.group(1)].startswith(ast.literal_eval(match.group(2)))
                ),
                expression.strip(),
            )
            expression = expression.replace("always()", "True")
            for name, value in sorted(context.items(), key=lambda item: len(item[0]), reverse=True):
                expression = expression.replace(name, repr(value))
            expression = expression.replace("&&", " and ").replace("||", " or ")
            tree = ast.parse(expression, mode="eval")

            def visit(node):
                if isinstance(node, ast.Expression):
                    return visit(node.body)
                if isinstance(node, ast.Constant):
                    return node.value
                if isinstance(node, ast.BoolOp):
                    values = [visit(value) for value in node.values]
                    if isinstance(node.op, ast.And):
                        return all(values)
                    if isinstance(node.op, ast.Or):
                        return any(values)
                if isinstance(node, ast.Compare):
                    left = visit(node.left)
                    for operator, comparator in zip(node.ops, node.comparators):
                        right = visit(comparator)
                        if isinstance(operator, ast.Eq):
                            matched = left == right
                        elif isinstance(operator, ast.NotEq):
                            matched = left != right
                        else:
                            raise AssertionError(f"unsupported workflow operator: {operator}")
                        if not matched:
                            return False
                        left = right
                    return True
                raise AssertionError(f"unsupported workflow expression: {ast.dump(node)}")

            return bool(visit(tree))

        def evaluate_value(expression, context):
            expression = expression.strip()
            if expression.startswith("${{"):
                expression = expression.removeprefix("${{").removesuffix("}}").strip()
            formatted = re.fullmatch(
                r"(.+?)\s*&&\s*format\('([^']*)'(?:,\s*(.+?))?\)\s*\|\|\s*([\w.]+)",
                expression,
            )
            if formatted:
                if evaluate_condition(formatted.group(1), context):
                    arguments = [
                        context[name.strip()]
                        for name in (formatted.group(3) or "").split(",")
                        if name.strip()
                    ]
                    return formatted.group(2).format(*arguments)
                return context[formatted.group(4)]
            if expression in context:
                return context[expression]
            return evaluate_condition(expression, context)

        def job_condition(name):
            match = re.search(r"(?m)^    if:\s*(.+)$", jobs[name])
            self.assertIsNotNone(match, name)
            return match.group(1)

        def release_input(name, main_job):
            release_step = main_job.split("      - uses: softprops/action-gh-release@", 1)[1]
            match = re.search(rf"(?m)^\s+{re.escape(name)}:\s*(.+)$", release_step)
            self.assertIsNotNone(match, name)
            return match.group(1)

        release_id_match = re.search(r"(?m)^  RELEASE_ID:\s*(.+)$", workflow)
        self.assertIsNotNone(release_id_match)
        main_job = jobs["publish-main"]
        tag_step = main_job.split("- name: Tag the built commit without moving existing tags\n", 1)[1]
        tag_step_guard = re.search(r"(?m)^        if:\s*(.+)$", tag_step)
        self.assertIsNotNone(tag_step_guard)
        main_attestation_step = main_job.split(
            "- name: Attest main release assets\n", 1
        )[1].split(
            "\n      - name: Tag the built commit without moving existing tags", 1
        )[0]
        main_attestation_guard = re.search(r"(?m)^        if:\s*(.+)$", main_attestation_step)
        self.assertIsNotNone(main_attestation_guard)
        tag_payload = {
            name: release_input(name, main_job)
            for name in ("tag_name", "target_commitish", "draft", "generate_release_notes")
        }

        sha = "a" * 40
        expected_routes = {
            "push main": {
                "publish": False, "docker": False, "docker-publish": False,
                "channel-summary": False, "publish-main": True,
            },
            "dispatch main": {
                "publish": False, "docker": False, "docker-publish": False,
                "channel-summary": False, "publish-main": True,
            },
            "push tag": {
                "publish": True, "docker": True, "docker-publish": True,
                "channel-summary": True, "publish-main": False,
            },
            "dispatch tag": {
                "publish": False, "docker": False, "docker-publish": False,
                "channel-summary": False, "publish-main": False,
            },
        }
        scenarios = (
            ("push main", "push", "refs/heads/main", "false"),
            ("dispatch main", "workflow_dispatch", "refs/heads/main", "false"),
            ("push tag", "push", "refs/tags/v0.2.0", "false"),
            ("dispatch tag", "workflow_dispatch", "refs/tags/v0.2.0", "false"),
        )
        for name, event, ref, prerelease in scenarios:
            with self.subTest(event=name):
                ref_name = ref.rsplit("/", 1)[-1]
                context = {
                    "github.event_name": event,
                    "github.ref": ref,
                    "github.ref_name": ref_name,
                    "github.sha": sha,
                    "github.run_id": "4242",
                    "github.run_attempt": "2",
                    "needs.version-check.outputs.prerelease": prerelease,
                    "needs.publish.outputs.release": "success",
                }
                context["env.RELEASE_ID"] = evaluate_value(release_id_match.group(1), context)
                self.assertEqual(
                    context["env.RELEASE_ID"],
                    f"main-{sha}" if ref == "refs/heads/main" else ref_name,
                )
                actual_routes = {
                    job: evaluate_condition(job_condition(job), context)
                    for job in expected_routes[name]
                }
                self.assertEqual(actual_routes, expected_routes[name])
                tag_step_runnable = actual_routes["publish-main"] and evaluate_condition(
                    tag_step_guard.group(1), context
                )
                self.assertEqual(tag_step_runnable, name == "push main")
                main_attestation_runs = actual_routes["publish-main"] and evaluate_condition(
                    main_attestation_guard.group(1), context
                )
                self.assertEqual(main_attestation_runs, name == "push main")

                if ref == "refs/heads/main":
                    payload = {
                        key: evaluate_value(expression, context)
                        for key, expression in tag_payload.items()
                    }
                    self.assertEqual(
                        payload,
                        {
                            "tag_name": f"dry-run-4242-2" if event == "workflow_dispatch" else f"main-{sha}",
                            "target_commitish": sha,
                            "draft": event == "workflow_dispatch",
                            "generate_release_notes": event == "workflow_dispatch",
                        },
                    )

    def test_native_release_archives_are_smoked_before_upload(self):
        workflow = (ROOT / ".github/workflows/release.yml").read_text()
        build = workflow.split("\n  build:\n", 1)[1].split("\n  linux:\n", 1)[0]
        linux = workflow.split("\n  linux:\n", 1)[1].split("\n  linux-install-test:\n", 1)[0]
        self.assertLess(build.index("Package (unix)"), build.index("Smoke packaged CLI archive (Unix)"))
        self.assertLess(build.index("Package (windows)"), build.index("Smoke packaged CLI archive (Windows)"))
        self.assertLess(build.index("Smoke packaged CLI archive (Unix)"), build.index("actions/upload-artifact"))
        self.assertLess(build.index("Smoke packaged CLI archive (Windows)"), build.index("actions/upload-artifact"))
        self.assertIn(
            'run: python3 scripts/smoke-release-archive.py "formless-${RELEASE_ID}-${{ matrix.target }}.tar.gz"',
            build,
        )
        self.assertIn(
            'run: python scripts/smoke-release-archive.py "formless-$env:RELEASE_ID-${{ matrix.target }}.zip"',
            build,
        )
        self.assertLess(linux.index("- name: Archive"), linux.index("- name: Smoke packaged CLI archive"))
        self.assertLess(linux.index("- name: Smoke packaged CLI archive"), linux.index("- name: Install package-building tools"))
        self.assertIn(
            'run: python3 scripts/smoke-release-archive.py "dist/formless-${RELEASE_ID}-${FORMLESS_RELEASE_TARGET}.tar.gz"',
            linux,
        )
        self.assertIn("pkg-config python3", linux)

    def test_main_prerelease_waits_for_selected_platforms_without_publishing_stable_channels(self):
        workflow = (ROOT / ".github/workflows/release.yml").read_text()
        self.assertIn('  push:\n    branches: [main]\n    tags: ["v*"]', workflow)
        self.assertIn("format('main-{0}', github.sha)", workflow)
        self.assertIn("group: release-${{ github.ref == 'refs/heads/main' && github.sha || github.ref }}", workflow)
        parts = re.split(r"(?m)^  ([\w-]+):\n", workflow.split("\njobs:\n", 1)[1])
        jobs = dict(zip(parts[1::2], parts[2::2]))
        build = jobs["build"]
        self.assertIn(
            "runs-on: ${{ github.ref == 'refs/heads/main' && matrix.main_os || matrix.os }}",
            build,
        )
        def include_matrices(job):
            full, automatic = re.findall(r"(?:&&|\|\|) '(\[.*\])'", job)
            return json.loads(full), json.loads(automatic)

        full_build, automatic_build = include_matrices(build)
        self.assertIn("(github.event_name != 'push' || github.ref != 'refs/heads/main')", build)
        self.assertEqual([row["target"] for row in full_build], [
            "aarch64-apple-darwin", "x86_64-apple-darwin", "x86_64-pc-windows-msvc",
        ])
        self.assertEqual([row["main_os"] for row in full_build[:2]], ["macos-15", "macos-15-intel"])
        self.assertEqual(automatic_build, full_build[2:])

        desktop = jobs["desktop"]
        self.assertIn("if: github.ref == 'refs/heads/main'", desktop)
        self.assertIn("needs: [build, linux]", desktop)
        self.assertIn("github.event_name == 'workflow_dispatch'", desktop)
        full_desktop, automatic_desktop = include_matrices(desktop)
        self.assertEqual(
            [tuple(row[k] for k in ("target", "cli-artifact", "archive", "installer")) for row in full_desktop],
            [
                ("aarch64-apple-darwin", "formless-aarch64-apple-darwin", "tar.gz", "dmg"),
                ("x86_64-apple-darwin", "formless-x86_64-apple-darwin", "tar.gz", "dmg"),
                ("x86_64-unknown-linux-gnu", "formless-linux", "tar.gz", "deb"),
                ("x86_64-pc-windows-msvc", "formless-x86_64-pc-windows-msvc", "zip", "exe"),
            ],
        )
        self.assertEqual(automatic_desktop, full_desktop[2:])
        publish = jobs["publish-main"]
        self.assertIn("if: github.ref == 'refs/heads/main'", publish)
        self.assertIn("needs: [build, linux, linux-install-test, desktop]", publish)
        self.assertIn('git push origin "HEAD:refs/tags/$RELEASE_ID"', publish)
        self.assertIn(
            "tag_name: ${{ github.event_name == 'workflow_dispatch' && format('dry-run-{0}-{1}', github.run_id, github.run_attempt) || env.RELEASE_ID }}",
            publish,
        )
        self.assertIn("prerelease: true", publish)
        self.assertIn("make_latest: false", publish)
        self.assertIn("fail_on_unmatched_files: true", publish)
        for glob in ("*.tar.gz", "*.zip", "*.deb", "*.rpm", "formless-desktop-*.exe"):
            self.assertRegex(publish, r"assets/(?:formless-)?" + re.escape(glob) + r"\n")
        self.assertIn("github.event_name == 'workflow_dispatch' && 'assets/formless-desktop-*.dmg'", publish)
        self.assertIn("github.event_name == 'push' && '--without-macos'", publish)
        self.assertIn(
            "if: github.event_name == 'push' && startsWith(github.ref, 'refs/tags/v')",
            jobs["publish"],
        )
        self.assertIn("if: github.event_name == 'push' && startsWith(github.ref, 'refs/tags/v')", jobs["docker"])


class PreviewPackaging(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        path = ROOT / "crates/formless-desktop/scripts/package-preview.py"
        preview = importlib.util.spec_from_file_location("package_preview", path)
        cls.packager = importlib.util.module_from_spec(preview)
        preview.loader.exec_module(cls.packager)

    def test_extracts_matching_cli_from_each_archive_layout(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory)
            for archive_name, binary in (("formless-main-fixture-x64.zip", "formless.exe"),
                                         ("formless-main-fixture-arm64.tar.gz", "formless")):
                with self.subTest(binary=binary):
                    archive = path / archive_name
                    if binary.endswith(".exe"):
                        with zipfile.ZipFile(archive, "w") as package:
                            package.writestr(archive.stem + "/" + binary, "matching CLI")
                    else:
                        with tarfile.open(archive, "w:gz") as package:
                            payload = io.BytesIO(b"matching CLI")
                            member = tarfile.TarInfo(archive_name.removesuffix(".tar.gz") + "/" + binary)
                            member.size = payload.getbuffer().nbytes
                            package.addfile(member, payload)
                    destination = path / binary
                    self.packager.extract_cli(archive, destination)
                    self.assertEqual(destination.read_bytes(), b"matching CLI")
                    if os.name == "posix" and binary == "formless":
                        self.assertEqual(destination.stat().st_mode & 0o777, 0o755)

    @unittest.skipUnless(sys.platform == "linux" and shutil.which("dpkg-shlibdeps") and shutil.which("dpkg-deb"),
                         "requires Debian packaging tools")
    def test_deb_includes_cli_and_a_daemon_starting_launcher(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory)
            bundle = path / "bundle"
            bundle.mkdir()
            for binary in ("formless-desktop", "formless"):
                shutil.copy2("/bin/true", bundle / binary)
            output = path / "release" / "fixture.deb"
            output.parent.mkdir()
            self.packager.linux(bundle, output, "0.1.0~main.42")
            version = subprocess.check_output(["dpkg-deb", "-f", output, "Version"], text=True).strip()
            self.assertEqual(version, "0.1.0~main.42")
            extracted = path / "extracted"
            subprocess.run(["dpkg-deb", "-x", output, extracted], check=True)
            for binary in ("formless-desktop", "formless"):
                self.assertTrue(os.access(extracted / "usr/lib/formless-desktop" / binary, os.X_OK))
            launcher = extracted / "usr/share/applications/formless-desktop.desktop"
            self.assertIn("Exec=/usr/lib/formless-desktop/formless-desktop --start-daemon\n", launcher.read_text())


class ReleaseArchiveSmoke(unittest.TestCase):
    def test_extracts_the_windows_binary_from_the_packaged_zip_layout(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            archive = root / "formless-main-fixture-x86_64-pc-windows-msvc.zip"
            member = f"{archive.name.removesuffix('.zip')}/formless.exe"
            contents = b"Windows executable fixture"
            with zipfile.ZipFile(archive, "w") as package:
                package.writestr(member, contents)

            extracted = smoke.extract_binary(archive, root / "formless.exe")
            self.assertEqual(extracted.read_bytes(), contents)

    @unittest.skipUnless(os.name == "posix", "fixture uses a native executable script")
    def test_smokes_cli_commands_from_a_temporary_tar_archive(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            archive = root / "formless-main-fixture-x86_64-unknown-linux-gnu.tar.gz"
            package = root / archive.name.removesuffix(".tar.gz")
            package.mkdir()
            binary = package / "formless"
            binary.write_text(
                "#!/usr/bin/env python3\n"
                "import json, os, sys\n"
                "args = sys.argv[1:]\n"
                "if args == ['--version']: print('formless 0.2.0')\n"
                "elif args == ['man']: print('.TH FORMLESS 1')\n"
                "elif args == ['completions', 'zsh']: print('#compdef formless')\n"
                "elif args == ['doctor', '--json']:\n"
                " assert os.path.isdir(os.environ['FORMLESS_DATA_DIR'])\n"
                " assert os.path.isdir(os.environ['FORMLESS_CONFIG_DIR'])\n"
                " print(json.dumps({'problems': [{'what': 'unconfigured'}]}))\n"
                " sys.exit(1)\n"
                "else: sys.exit(2)\n",
                encoding="utf-8",
            )
            binary.chmod(0o755)
            with tarfile.open(archive, "w:gz") as package_archive:
                package_archive.add(package, arcname=package.name)
            smoke.smoke_archive(archive)

    @unittest.skipUnless(os.name == "posix", "fixture uses a native executable script")
    def test_smoke_rejects_a_nonzero_cli_command(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            archive = root / "formless-main-fixture-x86_64-unknown-linux-gnu.tar.gz"
            package = root / archive.name.removesuffix(".tar.gz")
            package.mkdir()
            binary = package / "formless"
            binary.write_text("#!/usr/bin/env python3\nraise SystemExit(7)\n", encoding="utf-8")
            binary.chmod(0o755)
            with tarfile.open(archive, "w:gz") as package_archive:
                package_archive.add(package, arcname=package.name)
            with self.assertRaisesRegex(RuntimeError, "formless --version"):
                smoke.smoke_archive(archive)


class ReleaseAssetInventory(unittest.TestCase):
    @staticmethod
    def main_required_assets(release_id):
        return [
            f"formless-{release_id}-sbom.cdx.json",
            f"formless-{release_id}-aarch64-apple-darwin.tar.gz",
            f"formless-{release_id}-x86_64-apple-darwin.tar.gz",
            f"formless-{release_id}-aarch64-unknown-linux-gnu.tar.gz",
            f"formless-{release_id}-x86_64-unknown-linux-gnu.tar.gz",
            f"formless-{release_id}-x86_64-pc-windows-msvc.zip",
            f"formless-desktop-{release_id}-aarch64-apple-darwin.dmg",
            f"formless-desktop-{release_id}-x86_64-apple-darwin.dmg",
            f"formless-desktop-{release_id}-x86_64-pc-windows-msvc.exe",
            f"formless-desktop-{release_id}-x86_64-unknown-linux-gnu.deb",
            f"formless_{release_id}_amd64.deb",
            f"formless-{release_id}.x86_64.rpm",
        ]

    def write_assets(self, directory, names):
        for name in names:
            content = (
                json.dumps({
                    "bomFormat": "CycloneDX",
                    "specVersion": "1.6",
                    "components": [{"type": "library", "name": "formless-fixture"}],
                }).encode("utf-8")
                if name.endswith("-sbom.cdx.json")
                else name.encode("utf-8")
            )
            (directory / name).write_bytes(content)
            digest = hashlib.sha256(content).hexdigest()
            (directory / f"{name}.sha256").write_text(f"{digest}  {name}\n", encoding="ascii")

    def test_automatic_main_needs_all_non_mac_assets_and_their_checksums(self):
        release_id = "main-fixture"
        required = [
            name for name in self.main_required_assets(release_id)
            if "apple-darwin" not in name
        ]
        with tempfile.TemporaryDirectory() as directory:
            assets = Path(directory)
            self.write_assets(assets, required)
            assets_check.check_release_assets(release_id, "main", assets, include_macos=False)
            with self.assertRaisesRegex(ValueError, "apple-darwin"):
                assets_check.check_release_assets(release_id, "main", assets)
            with self.assertRaisesRegex(ValueError, "macOS assets are required"):
                assets_check.check_release_assets("v0.2.0", "tag", assets, include_macos=False)
            (assets / f"{required[0]}.sha256").unlink()
            with self.assertRaisesRegex(ValueError, "missing:"):
                assets_check.check_release_assets(release_id, "main", assets, include_macos=False)

    def test_main_release_requires_all_cli_and_desktop_assets(self):
        release_id = "main-fixture"
        required = self.main_required_assets(release_id)
        with tempfile.TemporaryDirectory() as directory:
            assets_dir = Path(directory)
            self.write_assets(assets_dir, required)
            assets_check.check_release_assets(release_id, "main", assets_dir)
            missing = assets_dir / f"formless-desktop-{release_id}-x86_64-apple-darwin.dmg"
            missing.unlink()
            with self.assertRaisesRegex(ValueError, missing.name):
                assets_check.check_release_assets(release_id, "main", assets_dir)

    def test_main_inventory_does_not_accept_similarly_named_cli_packages(self):
        release_id = "main-fixture"
        required = self.main_required_assets(release_id)
        for missing, decoy in (
            (f"formless_{release_id}_amd64.deb", f"formless_{release_id}_arm64.deb"),
            (f"formless-{release_id}.x86_64.rpm", f"formless-{release_id}.aarch64.rpm"),
        ):
            with self.subTest(missing=missing), tempfile.TemporaryDirectory() as directory:
                assets_dir = Path(directory)
                self.write_assets(assets_dir, required)
                (assets_dir / missing).unlink()
                (assets_dir / f"{missing}.sha256").unlink()
                self.write_assets(assets_dir, [decoy])
                with self.assertRaisesRegex(ValueError, re.escape(missing)):
                    assets_check.check_release_assets(release_id, "main", assets_dir)

    def test_main_release_rejects_a_malformed_sbom_even_with_a_matching_checksum(self):
        release_id = "main-fixture"
        required = self.main_required_assets(release_id)
        with tempfile.TemporaryDirectory() as directory:
            assets_dir = Path(directory)
            self.write_assets(assets_dir, required)
            sbom = assets_dir / required[0]
            content = b"[]"
            sbom.write_bytes(content)
            digest = hashlib.sha256(content).hexdigest()
            (assets_dir / f"{sbom.name}.sha256").write_text(f"{digest}  {sbom.name}\n", encoding="ascii")
            with self.assertRaisesRegex(ValueError, sbom.name):
                assets_check.check_release_assets(release_id, "main", assets_dir)

    def test_main_release_rejects_a_checksum_mismatch(self):
        release_id = "main-fixture"
        required = self.main_required_assets(release_id)
        with tempfile.TemporaryDirectory() as directory:
            assets_dir = Path(directory)
            self.write_assets(assets_dir, required)
            asset = assets_dir / required[1]
            checksum = assets_dir / f"{asset.name}.sha256"
            checksum.write_text(f"{'0' * 64}  {asset.name}\n", encoding="ascii")
            with self.assertRaisesRegex(ValueError, re.escape(checksum.name)):
                assets_check.check_release_assets(release_id, "main", assets_dir)

    def test_tag_release_requires_each_cli_archive_linux_packages_and_checksums(self):
        for release_id in ("v0.2.0", "v0.2.0-rc.1"):
            with self.subTest(release_id=release_id), tempfile.TemporaryDirectory() as directory:
                assets_dir = Path(directory)
                required = assets_check.expected_release_assets(release_id, "tag")
                self.write_assets(assets_dir, required)
                assets_check.check_release_assets(release_id, "tag", assets_dir)
                checksum = assets_dir / f"{required[0]}.sha256"
                checksum.unlink()
                with self.assertRaisesRegex(ValueError, checksum.name):
                    assets_check.check_release_assets(release_id, "tag", assets_dir)

    def test_tag_inventory_rejects_missing_packages_even_with_decoys(self):
        cases = (
            ("v0.2.0", "formless_0.2.0-1_amd64.deb", "formless_0.2.0_amd64.deb"),
            ("v0.2.0", "formless-0.2.0-1.x86_64.rpm", "formless-0.2.0-2.x86_64.rpm"),
            ("v0.2.0-rc.1", "formless_0.2.0-rc.1_amd64.deb", "formless_0.2.0~rc.1-1_amd64.deb"),
            ("v0.2.0-rc.1", "formless-0.2.0-rc.1.x86_64.rpm", "formless-0.2.0~rc.1-1.x86_64.rpm"),
        )
        for release_id, missing, decoy in cases:
            with self.subTest(release_id=release_id, missing=missing), tempfile.TemporaryDirectory() as directory:
                assets_dir = Path(directory)
                required = assets_check.expected_release_assets(release_id, "tag")
                self.write_assets(assets_dir, required)
                (assets_dir / missing).unlink()
                (assets_dir / f"{missing}.sha256").unlink()
                self.write_assets(assets_dir, [decoy])
                with self.assertRaisesRegex(ValueError, re.escape(missing)):
                    assets_check.check_release_assets(release_id, "tag", assets_dir)

    def test_publication_generates_cyclonedx_and_attests_release_assets(self):
        workflow = (ROOT / ".github/workflows/release.yml").read_text()
        self.assertEqual(workflow.count("uses: anchore/sbom-action@dfcb83b97731532d72be422cbc51ee64adb6fd56"), 2)
        self.assertEqual(workflow.count("uses: actions/attest-build-provenance@4d101475d8b20a2381f78447822ac1eab6504dd8"), 3)
        self.assertEqual(workflow.count("format: cyclonedx-json"), 2)
        self.assertEqual(workflow.count("subject-path: assets/*"), 2)
        self.assertEqual(workflow.count("subject-path: |"), 1)
        self.assertEqual(workflow.count("output-file: assets/formless-${{ env.RELEASE_ID }}-sbom.cdx.json"), 2)
        self.assertEqual(workflow.count("attestations: write"), 2)
        self.assertEqual(workflow.count("id-token: write"), 2)
        self.assertEqual(workflow.count("assets/formless-*-sbom.cdx.json"), 2)
        self.assertEqual(workflow.count("create-storage-record: false"), 3)
        self.assertIn("packaging-out/aur/PKGBUILD", workflow)
        self.assertIn("packaging-out/homebrew/formless.rb", workflow)
        self.assertIn("packaging-out/winget/*.yaml", workflow)
        self.assertIn("assets/formless_*.deb", workflow)
        self.assertIn("assets/*.sha256", workflow)
        self.assertEqual(workflow.count("push-to-registry: false"), 3)
        self.assertEqual(workflow.count("upload-artifact: false"), 2)
        self.assertEqual(workflow.count("upload-release-assets: false"), 2)
        self.assertEqual(workflow.count("syft-version: v1.57.2"), 2)
        self.assertEqual(
            workflow.count(
                'run: sha256sum "formless-$RELEASE_ID-sbom.cdx.json" > "formless-$RELEASE_ID-sbom.cdx.json.sha256"'
            ),
            2,
        )


if __name__ == "__main__":
    unittest.main()
