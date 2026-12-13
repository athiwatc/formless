#!/usr/bin/env python3
"""Check exact private-repository links and public evidence links without trusting lychee's repo-wide fallback."""
import base64
import ipaddress
import json
import os
import re
import subprocess
import sys
import time
from http.client import HTTPException
from pathlib import Path
from urllib.error import HTTPError, URLError
from urllib.parse import parse_qs, quote, urlsplit
from urllib.request import HTTPRedirectHandler, Request, build_opener

REPOSITORY = "athiwatc/formless"
API = "https://api.github.com/repos/" + REPOSITORY


class AnonymousQuotaExhausted(ValueError):
    """Only the public API's confirmed, time-bounded primary limit."""


def anonymous_quota_exhausted(error):
    h = error.headers
    if (error.code not in (403, 429) or h is None or
            h.get_all("x-ratelimit-limit") != ["60"] or
            h.get_all("x-ratelimit-remaining") != ["0"] or
            h.get_all("retry-after") is not None):
        return False
    reset = h.get_all("x-ratelimit-reset", [])
    now = time.time()
    if (len(reset) != 1 or not isinstance(reset[0], str) or
            not re.fullmatch(r"[1-9][0-9]{9}", reset[0]) or
            not now < int(reset[0]) <= now + 3600):
        return False
    # Secondary throttling can also report zero remaining without Retry-After.
    # Only accept GitHub's anonymous primary-limit message. Never print the
    # body (it contains the requester IP); unknown formats remain errors.
    if len(h.get_all("content-type", [])) != 1 or h.get_content_type() != "application/json":
        return False

    def unique_fields(pairs):
        obj = dict(pairs)
        if len(obj) != len(pairs):
            raise ValueError("duplicate JSON field")
        return obj

    try:
        raw = error.read(4097)
        if len(raw) > 4096:
            return False
        data = json.loads(raw.decode("utf-8"), object_pairs_hook=unique_fields)
        if (not isinstance(data, dict) or set(data) - {"message", "status", "documentation_url"} or
                not isinstance(data.get("message"), str) or
                str(data.get("status", error.code)) != str(error.code) or
                data.get("documentation_url", "") not in (
                    "", "https://developer.github.com/v3/#rate-limiting",
                    "https://docs.github.com/rest/overview/resources-in-the-rest-api#rate-limiting",
                    "https://docs.github.com/rest/using-the-rest-api/rate-limits-for-the-rest-api")):
            return False
        match = re.fullmatch(
            r"API rate limit exceeded for ([0-9a-fA-F:.]{2,45})\."
            r"(?: \(But here's the good news: Authenticated requests get a higher rate limit\. "
            r"Check out the documentation for more details\.\))?", data["message"])
        return bool(match and ipaddress.ip_address(match[1]))
    except (ValueError, RecursionError, HTTPException, OSError):
        return False


class NoRedirects(HTTPRedirectHandler):
    def redirect_request(self, req, fp, code, msg, headers, newurl):
        return None


def api_endpoint_template(endpoint):
    if not endpoint:
        return "/repos/{owner}/{repo}"
    if endpoint == "/releases?per_page=1":
        return "/releases"
    if endpoint == "/releases/latest":
        return "/releases/latest"
    if endpoint.startswith("/contents/"):
        return "/contents/{path}?ref={ref}"
    for prefix, template in (
        ("/issues/", "/issues/{number}"),
        ("/pulls/", "/pulls/{number}"),
        ("/actions/runs/", "/actions/runs/{id}"),
        ("/releases/tags/", "/releases/tags/{tag}"),
        ("/compare/", "/compare/{base}...{head}"),
    ):
        if endpoint.startswith(prefix):
            return template
    return "unknown"


def api_http_diagnostic(endpoint, scoped, error):
    message = "GitHub API check failed: HTTP " + str(error.code)
    if error.code not in (403, 429):
        return message
    details = ["endpoint=" + api_endpoint_template(endpoint),
               "mode=" + ("scoped" if scoped else "anonymous")]
    if error.headers is not None:
        # Header values are external input too. Reject duplicate or folded
        # fields rather than printing arbitrary response text in CI.
        decimal = r"0|[1-9][0-9]{0,9}"
        for name, pattern in (
            ("x-ratelimit-limit", decimal),
            ("x-ratelimit-remaining", decimal),
            ("x-ratelimit-reset", decimal),
            ("retry-after", decimal),
            ("x-github-request-id", r"(?:[0-9A-Fa-f]{1,16}:){3,4}[0-9A-Fa-f]{1,16}"),
        ):
            values = error.headers.get_all(name, [])
            if (len(values) == 1 and isinstance(values[0], str) and
                    re.fullmatch(pattern, values[0])):
                details.append(name + "=" + values[0])
    return message + " (" + ", ".join(details) + ")"


def api_get(endpoint, token):
    # Endpoints are constructed below, never taken as arbitrary input URLs.
    if not endpoint.startswith("/") and endpoint != "":
        raise ValueError("invalid API endpoint")
    headers = {
        "Accept": "application/vnd.github+json",
        "X-GitHub-Api-Version": "2022-11-28",
    }
    if token:
        headers["Authorization"] = "Bearer " + token
    request = Request(API + endpoint, headers=headers)
    try:
        with build_opener(NoRedirects()).open(request, timeout=20) as response:
            return json.load(response)
    except HTTPError as error:
        message = api_http_diagnostic(endpoint, bool(token), error)
        if not token and anonymous_quota_exhausted(error):
            raise AnonymousQuotaExhausted(message) from None
        raise ValueError(message) from None
    except (URLError, TimeoutError):
        raise ValueError("GitHub API check failed: network error") from None


def is_repository_url(url):
    parsed = urlsplit(url)
    return (parsed.hostname == "github.com" and
            (parsed.path == "/" + REPOSITORY or
             parsed.path.startswith("/" + REPOSITORY + "/")))


def validate_repository_url(url, get):
    parsed = urlsplit(url)
    if (parsed.scheme != "https" or parsed.netloc != "github.com" or parsed.fragment):
        raise ValueError("unsupported private-repository URL form")
    root = "/" + REPOSITORY
    if parsed.path != root and not parsed.path.startswith(root + "/"):
        raise ValueError("wrong private repository")
    raw_path = parsed.path[len(root):]
    path = raw_path.rstrip("/")
    query = parse_qs(parsed.query, keep_blank_values=True)
    if path == "" and not query:
        get("")
    elif path in ("/issues", "/issues/new"):
        if path == "/issues" and query:
            raise ValueError("unsupported issues query")
        if path == "/issues/new" and (set(query) - {"labels"}):
            raise ValueError("unsupported issue form query")
        if not get("").get("has_issues"):
            raise ValueError("repository issues are disabled")
        # These are navigation/form routes, not claims that an issue exists.
    elif path.startswith("/issues/"):
        # A numbered issue is an object claim, unlike the index/new form.
        # Accept only canonical ASCII decimal paths; never normalize an
        # arbitrary suffix into an authenticated API endpoint.
        match = re.fullmatch(r"/issues/([1-9][0-9]*)", raw_path)
        if not match or query:
            raise ValueError("unsupported numbered issue URL")
        number = match.group(1)
        endpoint = "/issues/" + number
        data = get(endpoint)
        if (not isinstance(data, dict) or type(data.get("number")) is not int or
                str(data["number"]) != number or data.get("url") != API + endpoint or
                data.get("repository_url") != API or
                data.get("html_url") != "https://github.com/" + REPOSITORY + endpoint or
                "pull_request" in data):
            # The issues API also returns PR objects. A PR is not evidence
            # that the exact /issues/N link names an issue in this repo.
            raise ValueError("numbered issue identity mismatch or pull request")
    elif path == "/releases" and not query:
        get("/releases?per_page=1")  # An empty list is a valid releases index.
    elif path == "/releases/latest" and not query:
        get("/releases/latest")  # Must actually exist; never accept repo alone.
    elif path.startswith("/releases/tag/") and not query:
        tag = path[len("/releases/tag/"):]
        if not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9._-]*", tag):
            raise ValueError("unsupported release tag")
        get("/releases/tags/" + quote(tag, safe=""))
    elif path.startswith("/compare/") and not query:
        comparison = path[len("/compare/"):]
        if not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9._-]*\.\.\.[A-Za-z0-9][A-Za-z0-9._-]*", comparison):
            raise ValueError("unsupported comparison")
        base, head = comparison.split("...", 1)
        if ".." in base or ".." in head or base.endswith(".") or head.startswith("."):
            raise ValueError("invalid comparison refs")
        get("/compare/" + quote(base, safe="") + "..." + quote(head, safe=""))
    elif path.startswith("/blob/main/") and not query:
        file_path = path[len("/blob/main/"):]
        if not file_path or any(p in (".", "..", "") for p in file_path.split("/")):
            raise ValueError("invalid repository file path")
        data = get("/contents/" + quote(file_path, safe="/") + "?ref=main")
        if not isinstance(data, dict) or data.get("type") != "file":
            raise ValueError("repository file does not exist")
    else:
        raise ValueError("unsupported private-repository path; add an exact validator")
    return "^" + re.escape(url) + "$"


def public_repository_route(url):
    """Return exact public API checks for pinned evidence links."""
    parsed = urlsplit(url)
    if parsed.scheme != "https" or parsed.netloc != "github.com" or parsed.query:
        return None
    prefix = "/" + REPOSITORY
    if not parsed.path.startswith(prefix + "/"):
        return None
    path = parsed.path[len(prefix):]
    if not parsed.fragment:
        run = re.fullmatch(r"/actions/runs/([1-9][0-9]*)", path)
        pull = re.fullmatch(r"/pull/([1-9][0-9]*)", path)
        if run:
            return path, None
        if pull:
            return "/pulls/" + pull[1], None
    blob = re.fullmatch(r"/blob/([0-9a-f]{7,40})/([A-Za-z0-9._/-]+)", path)
    line = re.fullmatch(r"L([1-9][0-9]{0,8})", parsed.fragment)
    if blob and (line or not parsed.fragment) and all(
            p not in ("", ".", "..") for p in blob[2].split("/")):
        return "/contents/" + quote(blob[2], safe="/") + "?ref=" + blob[1], (int(line[1]) if line else 0)
    return None


def validate_public_repository_url(url, route, get):
    endpoint, line = route
    data = get(endpoint)
    if not isinstance(data, dict) or data.get("html_url") != url.split("#", 1)[0]:
        raise ValueError("public repository link identity mismatch")
    if line is not None and data.get("type") != "file":
        raise ValueError("public repository link must name a file")
    if line:
        if data.get("encoding") != "base64":
            raise ValueError("public repository link must name a readable file")
        try:
            contents = base64.b64decode("".join(data["content"].split()), validate=True)
        except (KeyError, ValueError, AttributeError):
            raise ValueError("public repository file content unavailable") from None
        lines = contents.count(b"\n") + bool(contents and not contents.endswith(b"\n"))
        if line > lines:
            raise ValueError("public repository link line is out of range")
    return "^" + re.escape(url) + "$"


def clean_environment():
    env = os.environ.copy()
    # Never pass authentication to the general URL checker or child processes.
    env.pop("FORMLESS_LINK_GITHUB_TOKEN", None)
    env.pop("GITHUB_TOKEN", None)
    env.pop("GH_TOKEN", None)
    return env


def dump_repository_urls(binary, sources, env):
    dumped = subprocess.run([binary, "--dump", "--include-fragments", *sources], env=env,
                            text=True, capture_output=True, check=True)
    return sorted({line.strip() for line in dumped.stdout.splitlines()
                   if is_repository_url(line.strip())})


def unchanged_evidence_push(binary, env):
    # A single reviewed main commit only. Re-scan touched Markdown with the
    # same parser as the actual check. Never guess from old URL text or globs.
    before = env.get("FORMLESS_DOCS_PUSH_BASE", "")
    if (env.get("GITHUB_EVENT_NAME") != "push" or env.get("GITHUB_REF") != "refs/heads/main" or
            env.get("GITHUB_REPOSITORY") != REPOSITORY or not env.get("GITHUB_OUTPUT") or
            not re.fullmatch(r"[0-9a-f]{40}", before)):
        return False

    def git(*args):
        return subprocess.run(["git", *args], env=env, check=True, text=True,
                              capture_output=True).stdout

    if git("rev-parse", "HEAD", "HEAD^").splitlines() != [env.get("GITHUB_SHA"), before]:
        return False
    changed = git("diff", "--no-renames", "--name-only", "-z", before, "HEAD", "--").split("\0")
    markdown = []
    for path in changed:
        if path in (".github/workflows/docs.yml", "scripts/check-doc-links.py", "scripts/test-doc-links.py"):
            return False
        if path.endswith(".md"):
            if (not re.fullmatch(r"[A-Za-z0-9_./-]+", path) or
                    Path(path).is_symlink() or not Path(path).is_file()):
                return False
            markdown.append("./" + path)
    return not markdown or not any(public_repository_route(url)
                                   for url in dump_repository_urls(binary, markdown, env))


def main(argv):
    if len(argv) < 3:
        raise ValueError("usage: check-doc-links.py LYCHEE SOURCE...")
    binary, sources = argv[1], argv[2:]
    token = os.environ.get("FORMLESS_LINK_GITHUB_TOKEN")
    if not token:
        raise ValueError("missing scoped GitHub token")
    env = clean_environment()
    private_urls = dump_repository_urls(binary, sources, env)
    cache = {}
    def get(endpoint):
        if endpoint not in cache:
            cache[endpoint] = api_get(endpoint, token)
        return cache[endpoint]
    public_cache = {}
    deferred = 0
    def get_public(endpoint):
        if endpoint not in public_cache:
            if deferred:
                raise AnonymousQuotaExhausted("anonymous quota exhausted")
            public_cache[endpoint] = api_get(endpoint, None)
        return public_cache[endpoint]
    exclusions = []
    for url in private_urls:
        route = public_repository_route(url)
        try:
            pattern = (validate_public_repository_url(url, route, get_public) if route
                       else validate_repository_url(url, get))
        except AnonymousQuotaExhausted as error:
            if not route or (not deferred and not unchanged_evidence_push(binary, env)):
                raise
            if not deferred:
                print(str(error), file=sys.stderr)
            deferred += 1
            pattern = "^" + re.escape(url) + "$"
        exclusions.extend(["--exclude", pattern])
    print("Validated " + str(len(private_urls) - deferred) + " exact repository GitHub URLs.")
    if deferred:
        print(f"Deferred: {deferred} historical evidence URLs NOT verified.")
        with open(env["GITHUB_OUTPUT"], "a", encoding="utf-8") as output:
            print(f"deferred={deferred}", file=output)
    command = [binary, "--no-progress", "--include-fragments",
               "--accept", "200,206,429", "--max-retries", "2", "--timeout", "20",
               *exclusions, *sources]
    return subprocess.run(command, env=env).returncode


if __name__ == "__main__":
    try:
        sys.exit(main(sys.argv))
    except (ValueError, subprocess.CalledProcessError) as error:
        print("Documentation link check failed: " + str(error), file=sys.stderr)
        sys.exit(1)
