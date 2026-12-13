#!/usr/bin/env python3
"""Offline regression tests; never use real credentials or network."""
import importlib.util
from decimal import Decimal
from email.message import Message
from io import BytesIO, StringIO
import json
from pathlib import Path
import os
import re
import unittest
from unittest.mock import mock_open, patch
from types import SimpleNamespace

spec = importlib.util.spec_from_file_location("doc_links", Path(__file__).with_name("check-doc-links.py"))
links = importlib.util.module_from_spec(spec)
spec.loader.exec_module(links)

ROOT = "https://github.com/athiwatc/formless"


class LocalNamingModelDocs(unittest.TestCase):
    def test_readme_weights_and_model_ids_match_catalogue(self):
        root = Path(__file__).resolve().parents[1]
        source = (root / "crates/formless-core/src/namer.rs").read_text(encoding="utf-8")
        readme = (root / "docs/architecture.md").read_text(encoding="utf-8")
        catalogue = re.search(r"(?m)^pub const MODELS: &\[ModelSpec\] = &\[([^\]]+)\];$", source)
        self.assertIsNotNone(catalogue, "model catalogue declaration missing")
        weights = {}
        for name in catalogue[1].split(","):
            name = name.strip()
            if not name:
                continue
            model = re.search(
                rf"(?ms)^pub const {re.escape(name)}: ModelSpec = ModelSpec \{{(.*?)^\}};",
                source,
            )
            self.assertIsNotNone(model, f"{name} declaration missing")
            model_id = re.search(r'(?m)^    id: "([^"]+)",$', model[1])
            size = re.search(r"(?m)^    gguf_bytes: ([0-9_]+),$", model[1])
            self.assertIsNotNone(model_id, f"{name} id missing")
            self.assertIsNotNone(size, f"{name} byte size missing")
            megabytes = Decimal(int(size[1])) / 1_000_000
            weights[model_id[1]] = f"{megabytes:.2f}"
        section = re.search(r"(?ms)^#### Local naming models\n(.*?)(?=^#|\Z)", readme)
        self.assertIsNotNone(section, "Architecture model table missing")
        rows = re.findall(r"(?m)^\| `([^\n`]+)` \| [^|\n]+ \| [^|\n]+ \| (\d+\.\d{2}) MB \|", section[1])
        self.assertEqual(sorted(rows), sorted(weights.items()))


class LinkChecks(unittest.TestCase):
    def test_public_evidence_uses_exact_endpoints_and_line(self):
        for suffix, endpoint, extra in [
            ("/actions/runs/123", "/actions/runs/123", {}),
            ("/pull/2081", "/pulls/2081", {}),
            ("/blob/6372d587/file.rs#L2", "/contents/file.rs?ref=6372d587",
             {"type": "file", "encoding": "base64", "content": "b25lCnR3bw=="}),
        ]:
            with self.subTest(suffix=suffix):
                url = ROOT + suffix
                seen = []
                data = {"html_url": url.split("#")[0], **extra}
                route = links.public_repository_route(url)
                self.assertIsNotNone(route)
                pattern = links.validate_public_repository_url(
                    url, route, lambda ep: seen.append(ep) or data)
                self.assertEqual(seen, [endpoint])
                self.assertIsNotNone(re.fullmatch(pattern, url))
                with self.assertRaisesRegex(ValueError, "identity mismatch"):
                    links.validate_public_repository_url(url, route, lambda ep: {"html_url": ROOT})

    def test_public_evidence_rejects_unsafe_routes_and_missing_lines(self):
        for suffix in ["/actions/runs/123?x=1", "/pull/0", "/pull/2081#invalid",
                       "/blob/6372d587/../file.rs#L1", "/blob/main/file.rs#L1",
                       "/blob/6372d587/file.rs#L0"]:
            self.assertIsNone(links.public_repository_route(ROOT + suffix))
        url = ROOT + "/blob/6372d587/file.rs#L2"
        data = {"html_url": url.split("#")[0], "type": "file",
                "encoding": "base64", "content": "b25lCg=="}
        with self.assertRaisesRegex(ValueError, "out of range"):
            links.validate_public_repository_url(url, links.public_repository_route(url),
                                                 lambda ep: data)

    def test_public_evidence_uses_no_token_and_must_pass_before_exclusion(self):
        url = ROOT + "/actions/runs/123"
        with patch.dict(os.environ, {"FORMLESS_LINK_GITHUB_TOKEN": "dummy"}), \
             patch.object(links.subprocess, "run", return_value=SimpleNamespace(stdout=url)) as run, \
             patch.object(links, "api_get", side_effect=ValueError("HTTP 404")) as api:
            with self.assertRaisesRegex(ValueError, "HTTP 404"):
                links.main(["script", "lychee", "README.md"])
        api.assert_called_once_with("/actions/runs/123", None)
        self.assertEqual(run.call_count, 1)

    def test_403_keeps_public_evidence_anonymous_and_fails_before_exclusion(self):
        url = ROOT + "/blob/6372d587/private-file.rs#L1"
        found = []
        headers = Message()
        for key, value in [
            ("x-ratelimit-limit", "60"),
            ("X-RateLimit-Remaining", "0"),
            ("x-ratelimit-reset", "1795478400"),
            ("Retry-After", "42"),
            ("X-GitHub-Request-Id", "ABCD:0123:BEEF:DEAD:87654321"),
            ("Location", "https://private.example/do-not-log"),
        ]:
            headers[key] = value

        class Unreadable:
            def read(self, *args):
                raise AssertionError("HTTP error body must not be read")

            def close(self):
                pass

        class Opener:
            def open(self, request, timeout):
                found.append(request)
                raise links.HTTPError(request.full_url, 403, "do-not-log", headers, Unreadable())

        with patch.dict(os.environ, {"FORMLESS_LINK_GITHUB_TOKEN": "fixture-secret"}), \
             patch.object(links.subprocess, "run", return_value=SimpleNamespace(stdout=url)) as run, \
             patch.object(links, "build_opener", return_value=Opener()):
            with self.assertRaises(ValueError) as caught:
                links.main(["script", "lychee", "README.md"])
        self.assertEqual(str(caught.exception),
                         "GitHub API check failed: HTTP 403 (endpoint=/contents/{path}?ref={ref}, "
                         "mode=anonymous, x-ratelimit-limit=60, x-ratelimit-remaining=0, "
                         "x-ratelimit-reset=1795478400, retry-after=42, "
                         "x-github-request-id=ABCD:0123:BEEF:DEAD:87654321)")
        self.assertEqual(len(found), 1)
        self.assertIsNone(found[0].get_header("Authorization"))
        self.assertEqual(run.call_count, 1)
        self.assertNotIn("FORMLESS_LINK_GITHUB_TOKEN", run.call_args.kwargs["env"])

    def test_403_scoped_drops_malformed_oversized_and_duplicate_headers(self):
        headers = Message()
        for key, value in [
            ("x-ratelimit-limit", "100"),
            ("X-RateLimit-Limit", "200"),
            ("x-ratelimit-remaining", "１２"),
            ("x-ratelimit-reset", "12345678901"),
            ("retry-after", "10\n::warning::fixture-secret"),
            ("x-github-request-id", "AB:CD:EF:00\nfixture-secret"),
        ]:
            headers[key] = value
        found = []

        class Opener:
            def open(self, request, timeout):
                found.append(request.get_header("Authorization"))
                raise links.HTTPError(request.full_url, 403, "fixture-secret", headers, None)

        with patch.object(links, "build_opener", return_value=Opener()):
            with self.assertRaises(ValueError) as caught:
                links.api_get("/issues/1406", "fixture-secret")
        self.assertEqual(found, ["Bearer fixture-secret"])
        self.assertEqual(str(caught.exception),
                         "GitHub API check failed: HTTP 403 (endpoint=/issues/{number}, mode=scoped)")

    def test_429_without_headers_still_names_fixed_endpoint(self):
        error = links.HTTPError("https://example.test/not-printed", 429, "not printed", None, None)
        self.assertEqual(links.api_http_diagnostic("/releases?per_page=1", False, error),
                         "GitHub API check failed: HTTP 429 (endpoint=/releases, mode=anonymous)")

    primary = b'{"message":"API rate limit exceeded for 192.0.2.10."}'

    def test_public_quota_requires_unique_valid_headers_and_live_reset(self):
        def check(code=403, limit="60", remaining="0", reset="1800000500", extra=None):
            headers = Message()
            for name, value in [("limit", limit), ("remaining", remaining), ("reset", reset)]:
                if value is not None:
                    headers["X-RateLimit-" + name] = value
            if extra:
                headers[extra] = "0"
            headers["Content-Type"] = "application/json"
            error = links.HTTPError(links.API, code, "unused", headers, BytesIO(self.primary))
            with patch.object(links.time, "time", return_value=1800000000):
                return links.anonymous_quota_exhausted(error)
        self.assertTrue(check())
        self.assertTrue(check(429))
        for args in (dict(code=404), dict(code=500), dict(limit="5000"), dict(limit=None),
                     dict(remaining="1"), dict(remaining="０"), dict(remaining=None),
                     dict(reset=None), dict(reset="1799999999"), dict(reset="1800003601"),
                     dict(reset="1800000500\n"), dict(extra="retry-after"),
                     *(dict(extra="x-ratelimit-" + key) for key in ("limit", "remaining", "reset"))):
            with self.subTest(args=args):
                self.assertFalse(check(**args))

    def test_only_confirmed_anonymous_quota_can_defer_not_scoped_or_missing(self):
        for code, token in [(403, None), (429, None), (403, "fixture"), (404, None)]:
            headers = Message()
            headers["X-RateLimit-Limit"] = "60"
            headers["X-RateLimit-Remaining"] = "0"
            headers["X-RateLimit-Reset"] = "1800000500"
            headers["Content-Type"] = "application/json; charset=utf-8"
            error = links.HTTPError(links.API, code, "unused", headers, BytesIO(self.primary))
            with self.subTest(code=code, token=token), patch.object(links, "build_opener") as opener, \
                 patch.object(links.time, "time", return_value=1800000000):
                opener.return_value.open.side_effect = error
                with self.assertRaises(ValueError) as caught:
                    links.api_get("/actions/runs/1", token)
                self.assertEqual(isinstance(caught.exception, links.AnonymousQuotaExhausted),
                                 code in (403, 429) and not token)
                self.assertNotIn("192.0.2.10", str(caught.exception))

    def test_secondary_ambiguous_or_unreadable_errors_are_never_deferred(self):
        suffix = (" (But here's the good news: Authenticated requests get a higher rate limit. "
                  "Check out the documentation for more details.)")
        example = json.dumps({"message": "API rate limit exceeded for 2001:db8::1." + suffix,
                              "status": "403", "documentation_url":
                              "https://docs.github.com/rest/overview/resources-in-the-rest-api#rate-limiting"}).encode()
        secondary = b'{"message":"You have exceeded a secondary rate limit."}'
        for payload, media, allowed in [
            (example, "application/json", True), (secondary, "application/json", False),
            (self.primary, "text/plain", False), (self.primary, None, False),
            (b'{"message":"Resource not accessible"}', "application/json", False),
            (b'{"message":"API rate limit exceeded"}', "application/json", False),
            (b'{"message":123}', "application/json", False), (b'{}', "application/json", False),
            (b"\xff", "application/json", False), (b"{", "application/json", False),
            (secondary[:-1] + b"," + self.primary[1:], "application/json", False),
            (self.primary.replace(b'192.0.2.10', b'999.0.2.10'), "application/json", False),
            (example.replace(b'rate-limiting', b'secondary-rate-limits'), "application/json", False),
            (example.replace(b'403', b'404'), "application/json", False),
            (example + b" " * 8192, "application/json", False),
        ]:
            headers = Message()
            headers["X-RateLimit-Limit"] = "60"
            headers["X-RateLimit-Remaining"] = "0"
            headers["X-RateLimit-Reset"] = "1800000500"
            if media:
                headers["Content-Type"] = media
            stream = BytesIO(payload)
            error = links.HTTPError(links.API, 403, "unused", headers, stream)
            with self.subTest(size=len(payload), media=media), patch.object(links.time, "time", return_value=1800000000):
                self.assertEqual(links.anonymous_quota_exhausted(error), allowed)
                self.assertLessEqual(stream.tell(), 4097)

    push = {"GITHUB_REPOSITORY": "athiwatc/formless", "GITHUB_REF": "refs/heads/main",
            "GITHUB_EVENT_NAME": "push", "GITHUB_SHA": "a" * 40, "GITHUB_OUTPUT": "fixture",
            "FORMLESS_DOCS_PUSH_BASE": "b" * 40}

    def test_only_main_push_with_verified_parent_and_unchanged_evidence(self):
        for override in (dict(GITHUB_EVENT_NAME="schedule"), dict(GITHUB_EVENT_NAME="workflow_dispatch"),
                         dict(GITHUB_EVENT_NAME="pull_request"), dict(GITHUB_REF="refs/heads/test"),
                         dict(GITHUB_REPOSITORY="other/formless"), dict(FORMLESS_DOCS_PUSH_BASE=""),
                         dict(GITHUB_OUTPUT="")):
            with self.subTest(override=override), patch.object(links.subprocess, "run") as run:
                self.assertFalse(links.unchanged_evidence_push("lychee", {**self.push, **override}))
                run.assert_not_called()
        revisions = self.push["GITHUB_SHA"] + "\n" + self.push["FORMLESS_DOCS_PUSH_BASE"] + "\n"
        for revs, changed, dumped, expected in [
            (revisions.replace("b", "c"), "", "", False),
            (revisions.replace("a", "d"), "", "", False),
            (revisions, "scripts/check-doc-links.py\0", "", False),
            (revisions, ".github/workflows/docs.yml\0", "", False),
            (revisions, "docs/architecture.md\0", ROOT + "/actions/runs/42", False),
            (revisions, "docs/architecture.md\0", ROOT + "/blob/6372d587/file.rs#L20", False),
            (revisions, "docs/architecture.md\0", ROOT + "/pull/3", False),
            (revisions, "docs/architecture.md\0", ROOT + "/issues/1", True),
            (revisions, "docs/bad*.md\0", "", False),
            (revisions, "src/file.rs\0", "", True),
        ]:
            with self.subTest(changed=changed, dumped=dumped), patch.object(
                    links.subprocess, "run", side_effect=[SimpleNamespace(stdout=s)
                                                         for s in (revs, changed, dumped)]) as run:
                self.assertEqual(links.unchanged_evidence_push("lychee", self.push), expected)
                if dumped:
                    self.assertEqual(run.call_args.args[0],
                                     ["lychee", "--dump", "--include-fragments", "./docs/architecture.md"])

    def test_quota_deferral_counts_only_unchecked_urls_and_propagates_failures(self):
        urls = [ROOT + "/actions/runs/42", ROOT + "/blob/6372d587/file.rs#L2", ROOT + "/issues/1",
                ROOT + "/pull/3"]
        issue = {"number": 1, "url": links.API + "/issues/1", "repository_url": links.API,
                 "html_url": urls[2]}
        for allowed, private, exit_code in [(True, issue, 7), (False, issue, 0), (True, {}, 0)]:
            with self.subTest(allowed=allowed, private=private), \
                 patch.dict(os.environ, {**self.push, "FORMLESS_LINK_GITHUB_TOKEN": "fixture"}, clear=True), \
                 patch.object(links, "unchanged_evidence_push", return_value=allowed), \
                 patch.object(links, "api_get", side_effect=[{"html_url": urls[0]},
                              links.AnonymousQuotaExhausted("quota"), private]) as api, \
                 patch.object(links.subprocess, "run", side_effect=[SimpleNamespace(stdout="\n".join(urls)),
                              SimpleNamespace(returncode=exit_code)]) as run, \
                 patch("builtins.open", mock_open()) as output, patch.object(links.sys, "stdout", StringIO()) as log, \
                 patch.object(links.sys, "stderr", StringIO()):
                if not allowed or not private:
                    with self.assertRaises(ValueError):
                        links.main(["script", "lychee", "README.md"])
                    self.assertEqual(run.call_count, 1)
                    output.assert_not_called()
                    continue
                self.assertEqual(links.main(["script", "lychee", "README.md"]), exit_code)
                self.assertEqual([call.args[1] for call in api.call_args_list], [None, None, "fixture"])
                self.assertEqual(run.call_count, 2)
                self.assertNotIn("FORMLESS_LINK_GITHUB_TOKEN", run.call_args.kwargs["env"])
                patterns = [arg for arg in run.call_args.args[0] if arg.startswith("^")]
                self.assertEqual(patterns, ["^" + re.escape(url) + "$" for url in urls])
                self.assertIn("Validated 2 exact repository GitHub URLs.", log.getvalue())
                self.assertIn("Deferred: 2 historical evidence URLs NOT verified.", log.getvalue())
                output().write.assert_any_call("deferred=2")

    def test_private_root(self):
        calls = []
        self.assertEqual(links.validate_repository_url(ROOT, lambda p: calls.append(p) or {}), "^https://github\\.com/athiwatc/formless$")
        self.assertEqual(calls, [""])

    def test_file_checked_not_just_repository(self):
        calls = []
        links.validate_repository_url(ROOT + "/blob/main/Cargo.toml",
            lambda p: calls.append(p) or {"type": "file"})
        self.assertEqual(calls, ["/contents/Cargo.toml?ref=main"])

    def test_directory_not_file(self):
        with self.assertRaises(ValueError):
            links.validate_repository_url(ROOT + "/blob/main/missing", lambda p: {"type": "dir"})

    def test_latest_release_missing_still_fails(self):
        def missing(path):
            self.assertEqual(path, "/releases/latest")
            raise ValueError("HTTP 404")
        with self.assertRaises(ValueError):
            links.validate_repository_url(ROOT + "/releases/latest", missing)

    def test_empty_releases_index_valid(self):
        links.validate_repository_url(ROOT + "/releases", lambda p: [])

    def test_changelog_release_and_comparison(self):
        for suffix, expected in [
            ("/releases/tag/v0.1.0", "/releases/tags/v0.1.0"),
            ("/compare/v0.1.0...HEAD", "/compare/v0.1.0...HEAD"),
        ]:
            calls = []
            links.validate_repository_url(ROOT + suffix, lambda p: calls.append(p) or {})
            self.assertEqual(calls, [expected])

    def test_missing_changelog_targets_fail(self):
        def missing(path):
            raise ValueError("HTTP 404")
        for suffix in ["/releases/tag/missing", "/compare/missing...HEAD"]:
            with self.subTest(suffix=suffix), self.assertRaises(ValueError):
                links.validate_repository_url(ROOT + suffix, missing)

    def test_unsafe_changelog_forms_fail_before_api(self):
        def unexpected(path):
            self.fail("unexpected API request: " + path)
        for suffix in ["/releases/tag/../secret", "/releases/tag/v1?x=1",
                       "/releases/tag/v1%2fother", "/compare/...HEAD",
                       "/compare/base...", "/compare/base....HEAD",
                       "/compare/base...HEAD?x=1", "/compare/base...HEAD#unknown",
                       "/compare/base...other/repo", "/compare/base%2f..%2f...HEAD"]:
            with self.subTest(suffix=suffix), self.assertRaises(ValueError):
                links.validate_repository_url(ROOT + suffix, unexpected)

    def test_issue_navigation(self):
        for suffix in ["/issues", "/issues/new?labels=bug", "/issues/new?labels=enhancement"]:
            links.validate_repository_url(ROOT + suffix, lambda p: {"has_issues": True})

    def issue(self, number=1406):
        return {"number": number, "url": links.API + "/issues/" + str(number),
                "html_url": ROOT + "/issues/" + str(number), "repository_url": links.API}

    def test_numbered_issue_checks_exact_endpoint_and_identity(self):
        calls = []
        url = ROOT + "/issues/1406"
        exclusion = links.validate_repository_url(url, lambda path: calls.append(path) or self.issue())
        self.assertEqual(calls, ["/issues/1406"])
        self.assertEqual(exclusion, "^https://github\\.com/athiwatc/formless/issues/1406$")

    def test_numbered_issue_missing_does_not_fall_back_to_repository(self):
        def missing(path):
            self.assertEqual(path, "/issues/1406")
            raise ValueError("GitHub API check failed: HTTP 404")
        with self.assertRaisesRegex(ValueError, "HTTP 404"):
            links.validate_repository_url(ROOT + "/issues/1406", missing)

    def test_numbered_issue_rejects_wrong_identity_and_pr_objects(self):
        wrong = [None, [], {}, {"has_issues": True}, self.issue(1407)]
        for field, value in [("number", True), ("number", "1406"),
                             ("url", links.API + "/issues/1407"),
                             ("html_url", ROOT + "/pull/1406"),
                             ("html_url", "https://github.com/other/repo/issues/1406"),
                             ("repository_url", "https://api.github.com/repos/other/repo"),
                             ("pull_request", {}), ("pull_request", None)]:
            data = self.issue(); data[field] = value; wrong.append(data)
        for data in wrong:
            with self.subTest(data=data), self.assertRaises(ValueError):
                links.validate_repository_url(ROOT + "/issues/1406", lambda path: data)

    def test_numbered_issue_malformed_paths_fail_before_request(self):
        def unexpected(path): self.fail("unexpected API request: " + path)
        for path in ["/issues/0", "/issues/01406", "/issues/-1", "/issues/+1", "/issues/1.0",
                     "/issues/١", "/issues/%31", "/issues//1406", "/issues/1406/",
                     "/issues/1406//", "/issues/1406/comments", "/issues/1406/../2",
                     "/issues/1406?labels=bug", "/issues/1406#issuecomment-1", "/pull/1406"]:
            with self.subTest(path=path), self.assertRaises(ValueError):
                links.validate_repository_url(ROOT + path, unexpected)

    def test_numbered_issue_transport_is_fixed_host_and_refuses_redirects(self):
        captured = []
        class Opener:
            def open(self, request, timeout):
                captured.append((request.full_url, request.get_header("Authorization"), timeout))
                raise links.HTTPError(request.full_url, 302, "redirect", {"Location": "https://evil.example"}, None)
        with patch.object(links, "build_opener", return_value=Opener()) as build:
            with self.assertRaisesRegex(ValueError, "HTTP 302"):
                links.api_get("/issues/1406", "dummy")
        self.assertEqual(captured, [(links.API + "/issues/1406", "Bearer dummy", 20)])
        self.assertIsInstance(build.call_args.args[0], links.NoRedirects)

    def test_numbered_issue_wrong_repository_form_fails_before_request(self):
        def unexpected(path): self.fail("unexpected API request: " + path)
        for url in ["https://github.com/other/repo/issues/1406", ROOT + "-other/issues/1406",
                    ROOT.replace("github.com", "user@github.com") + "/issues/1406",
                    ROOT.replace("github.com", "github.com:443") + "/issues/1406"]:
            with self.subTest(url=url), self.assertRaises(ValueError):
                links.validate_repository_url(url, unexpected)

    def test_numbered_issue_exact_exclusion_and_credential_isolation(self):
        calls = []
        def run(command, **kwargs):
            for key in ["FORMLESS_LINK_GITHUB_TOKEN", "GITHUB_TOKEN", "GH_TOKEN"]:
                self.assertNotIn(key, kwargs["env"])
            calls.append(command)
            return SimpleNamespace(stdout=(ROOT + "/issues/1406\n") * 2, returncode=0)
        with patch.dict(os.environ, {"FORMLESS_LINK_GITHUB_TOKEN": "dummy", "GITHUB_TOKEN": "dummy", "GH_TOKEN": "dummy"}), patch.object(links.subprocess, "run", side_effect=run), patch.object(links, "api_get", return_value=self.issue()) as api:
            self.assertEqual(links.main(["script", "lychee", "README.md", "SPEC.md"]), 0)
        api.assert_called_once_with("/issues/1406", "dummy")
        expected = "^https://github\\.com/athiwatc/formless/issues/1406$"
        self.assertEqual(calls[-1][calls[-1].index("--exclude") + 1], expected)
        self.assertNotIn("dummy", " ".join(calls[-1]))

    def test_disabled_issues_fail(self):
        with self.assertRaises(ValueError):
            links.validate_repository_url(ROOT + "/issues", lambda p: {"has_issues": False})

    def test_unknown_private_path_fails(self):
        with self.assertRaises(ValueError):
            links.validate_repository_url(ROOT + "/definitely-missing", lambda p: {})

    def test_unsafe_or_unchecked_forms_fail(self):
        for url in [ROOT + "#unknown", ROOT + "/blob/main/../secret",
                    ROOT + "/blob/main/file?raw=1", ROOT.replace("https:", "http:"),
                    ROOT.replace("github.com", "github.com:443")]:
            with self.subTest(url=url), self.assertRaises(ValueError):
                links.validate_repository_url(url, lambda p: {"type": "file"})

    def test_host_matching(self):
        self.assertFalse(links.is_repository_url(ROOT.replace("github.com", "github.com.evil.example")))
        self.assertFalse(links.is_repository_url(ROOT + "-other"))
        self.assertTrue(links.is_repository_url(ROOT + "/issues"))

    def test_no_redirects(self):
        self.assertIsNone(links.NoRedirects().redirect_request(None, None, 302, "", {}, "https://evil.example"))

    def test_api_token_only_fixed_host(self):
        captured = []
        class Response:
            def __enter__(self): return self
            def __exit__(self, *args): pass
            def read(self): return b'{"has_issues": true}'
        class Opener:
            def open(self, request, timeout):
                captured.append((request.full_url, request.get_header("Authorization"), timeout))
                return Response()
        with patch.object(links, "build_opener", return_value=Opener()):
            links.api_get("", "dummy")
        self.assertEqual(captured, [("https://api.github.com/repos/athiwatc/formless", "Bearer dummy", 20)])

    def assert_docs_workflow_contract(self, workflow):
        # Fail-closed checks for this workflow's literal block mappings. This
        # deliberately adds no YAML dependency to the native offline checks.
        def permissions(source, indent):
            pattern = r"(?m)^" + " " * indent + r"permissions:\n((?:" + " " * (indent + 2) + r"[^\n]*\n)+)"
            matches = re.findall(pattern, source)
            self.assertEqual(len(matches), 1, "one literal permissions mapping required")
            entries = [tuple(part.strip() for part in line.strip().split(":", 1))
                       for line in matches[0].splitlines()]
            self.assertTrue(all(len(entry) == 2 for entry in entries))
            self.assertEqual(len(entries), len(dict(entries)), "duplicate permission key")
            return dict(entries)
        self.assertEqual(permissions(workflow, 0), {"contents": "read"})
        self.assertEqual(workflow.count("\njobs:\n"), 1)
        jobs = workflow.split("\njobs:\n", 1)[1]
        links_jobs = re.findall(r"(?ms)^  links:\n(.*?)(?=^  [A-Za-z0-9_-]+:|\Z)", jobs)
        self.assertEqual(len(links_jobs), 1)
        job = links_jobs[0]
        self.assertEqual(permissions(job, 4), {"contents": "read", "issues": "read"})
        self.assertEqual(len(re.findall(r"(?m)^[ \t]*permissions:", workflow)), 2,
                         "no additional workflow/job permission grants")
        self.assertEqual(re.findall(r"(?m)^[ \t]*issues:\s*(.*)$", workflow), ["read"])
        self.assertIn("    if: github.ref == 'refs/heads/main'\n", job)
        self.assertIn("          persist-credentials: false\n", job)
        self.assertIn("          fetch-depth: 2\n", job)
        self.assertIn("FORMLESS_DOCS_PUSH_BASE: ${{ github.event_name == 'push' && github.event.before || '' }}", job)
        self.assertIn("if: always() && steps.check.outputs.deferred != ''", job)
        self.assertIn('echo "::warning::$note"', job)
        self.assertIn('>> "$GITHUB_STEP_SUMMARY"', job)
        self.assertEqual(workflow.count("FORMLESS_LINK_GITHUB_TOKEN:"), 1)
        self.assertIn("          FORMLESS_LINK_GITHUB_TOKEN: ${{ github.token }}\n", job)
        self.assertIn('env -u FORMLESS_LINK_GITHUB_TOKEN "$binary" --version', job)
        self.assertIn('python3 scripts/check-doc-links.py "$binary"', job)

    def test_docs_workflow_limits_issue_read_to_links_job(self):
        workflow = Path(__file__).resolve().parents[1] / ".github/workflows/docs.yml"
        self.assert_docs_workflow_contract(workflow.read_text())

    def test_docs_workflow_guard_rejects_expansion_and_isolation_regressions(self):
        workflow = (Path(__file__).resolve().parents[1] / ".github/workflows/docs.yml").read_text()
        mutations = [
            workflow.replace("      issues: read\n", ""),
            workflow.replace("      issues: read", "      issues: write"),
            workflow.replace("\npermissions:\n  contents: read", "\npermissions:\n  contents: read\n  issues: read"),
            workflow.replace("      contents: read\n", ""),
            workflow + "\n  other:\n    permissions:\n      issues: read\n",
            workflow.replace("persist-credentials: false", "persist-credentials: true"),
            workflow.replace('env -u FORMLESS_LINK_GITHUB_TOKEN "$binary" --version', '"$binary" --version'),
        ]
        for mutated in mutations:
            with self.subTest(workflow=mutated), self.assertRaises(AssertionError):
                self.assert_docs_workflow_contract(mutated)

    def test_child_process_has_no_tokens(self):
        calls = []
        def run(command, **kwargs):
            self.assertNotIn("FORMLESS_LINK_GITHUB_TOKEN", kwargs["env"])
            self.assertNotIn("GITHUB_TOKEN", kwargs["env"])
            self.assertNotIn("GH_TOKEN", kwargs["env"])
            calls.append(command)
            return SimpleNamespace(stdout=ROOT + "\n", returncode=0)
        with patch.dict(os.environ, {"FORMLESS_LINK_GITHUB_TOKEN": "dummy", "GITHUB_TOKEN": "dummy", "GH_TOKEN": "dummy"}), patch.object(links.subprocess, "run", side_effect=run), patch.object(links, "api_get", return_value={}):
            self.assertEqual(links.main(["script", "lychee", "README.md"]), 0)
        self.assertNotIn("dummy", " ".join(calls[-1]))


class NamingModelDocs(unittest.TestCase):
    def test_readme_weights_match_naming_catalogue(self):
        root = Path(__file__).resolve().parents[1]
        source = (root / "crates/formless-core/src/namer.rs").read_text(encoding="utf-8")
        readme = (root / "docs/architecture.md").read_text(encoding="utf-8")
        catalogue = re.search(r"^pub const MODELS: &\[ModelSpec\] = &\[([^\]]+)\];$", source, re.M)
        self.assertIsNotNone(catalogue, "No naming model catalogue found")
        expected = {}
        for name in catalogue.group(1).split(","):
            name = name.strip()
            if not name:
                continue
            model = re.search(
                rf"^pub const {re.escape(name)}: ModelSpec = ModelSpec \{{\n(.*?)^\}};",
                source, re.M | re.S,
            )
            self.assertIsNotNone(model, f"Unknown model constant: {name}")
            model_id = re.search(r'\bid: "([^"]+)"', model.group(1)).group(1)
            byte_count = re.search(r"\bgguf_bytes: ([\d_]+)", model.group(1)).group(1)
            self.assertNotIn(model_id, expected)
            expected[model_id] = int(byte_count.replace("_", ""))
        section = re.search(r"^### Naming model catalogue\n(.*?)(?=^## |\Z)", readme, re.M | re.S)
        self.assertIsNotNone(section, "No architecture naming model table found")
        rows = re.findall(
            r"^\| `([^`]+)` \| [^|]+ \| [^|]+ \| ([\d,]+) \|", section.group(1), re.M,
        )
        actual = {model_id: int(byte_count.replace(",", "")) for model_id, byte_count in rows}
        self.assertEqual(len(rows), len(actual), "Duplicate model IDs in architecture")
        self.assertTrue(expected, "Expected at least one model")
        self.assertEqual(actual, expected)

if __name__ == "__main__":
    unittest.main()
