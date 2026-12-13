# CI runners

Automatic CI runs the workspace and model-free core tests on Linux, plus
Windows smoke tests and a Linux relay check. The workspace and model-free
jobs run on same-repository PRs, not fork PRs. Manual dispatch adds macOS
to the workspace and desktop workflows. Documentation checks run only on
main, and the cold release baseline is manual on main.

| Workflow | GitHub-hosted runners |
| --- | --- |
| CI | `ubuntu-24.04`, `windows-latest`; manual also `macos-15` |
| docs | `ubuntu-24.04` |
| Desktop | `ubuntu-latest`, `windows-latest`; manual also `macos-latest` |
| release-baseline | `ubuntu-24.04`, `macos-15`, `macos-15-intel`, `windows-latest` |

In the release workflow, the Linux x64 CLI build and native package install
tests run in containers on GitHub-hosted `ubuntu-24.04`. The Linux ARM64 CLI
build runs on `ubuntu-24.04-arm`, and the Windows CLI build and preview desktop
packaging jobs also use hosted runners. The preview release publishing job
runs on `ubuntu-24.04`.

The release preflight and the version-tag Docker build, release publishing,
Docker publishing, and channel summary jobs still use self-hosted Linux x64.
Automatic main previews omit macOS. Manual dispatch on main adds GitHub-hosted
`macos-15` (ARM64) and `macos-15-intel` (Intel) runners. Version-tag CLI builds
retain self-hosted Apple Silicon and Intel Macs. A version-tag
release can queue if a required self-hosted runner is offline. Do not use a
personal self-hosted runner for untrusted contributions to this public repository.

## Core without the embedded naming model

The independent Linux job checks that Cargo has not enabled `embedded-llm`,
builds the core library without default features, then exercises session
naming with and without cached fixture files. Run the build and test from
the repository root with the pinned compiler:

```sh
cargo build --locked -p formless-core --no-default-features
cargo test --locked -p formless-core --no-default-features --test naming_features
```

The workspace job checks the default CLI dependency graph for Candle and
tokenizers and verifies that opting in on the CLI enables the core feature.
Developer builds (including the TUI) use heuristic Session titles by default.
Keep the no-default-features core test isolated: Cargo can unify features
from other selected packages.

The Linux workspace job and optional macOS job test the shipping feature.
To run just the naming tests through that feature locally:

```sh
cargo test --locked --workspace --features formless-bin/embedded-llm --test naming_features
```

The model test runs local inference on synthetic weights, not a downloaded
catalogue model. It checks the inference path, not the quality of the titles.

## Linux relay browser checks

The Linux CI browser step installs Playwright and its Chromium build in the job's
temporary directory. The PDF fixtures use Poppler to render pages and extract
text. The runner environment needs both `pdftoppm` and `pdftotext` on the job's
`PATH`, with runtime libraries compatible with that environment. On Debian and
Ubuntu, both commands are provided by `poppler-utils`.

Run this check from the Linux runner environment and account that CI uses.

```sh
command -v pdftoppm && command -v pdftotext && pdftoppm -v && pdftotext -v
```

The CI dependency step installs `poppler-utils` when the tools are missing.
Playwright installs Chromium and its required Linux system libraries.

## Trust boundary

No current PR workflow intentionally targets self-hosted runners. Do not
approve unreviewed changes to workflows that could target a persistent runner.
Release builds accept version tags, pushes to main, and manual main dispatches.
Main builds publish previews; stable distribution remains tag-only. Review
source and workflow changes before merging or tagging.
Runner registrations, branch protection, and host permissions are not changed.

## Pipeline behavior

- Release publication is not canceled halfway through a run.
- Build/test jobs have read-only repository tokens and checkout does not persist
  credentials. Docker client configuration is job-local; Homebrew tap access
  uses a temporary askpass helper, never a token-bearing remote URL. Only Docker
  publishing receives package-write and release
  publishing receives contents-write permissions.
- Missing native release artifacts fail instead of silently passing.
- Docker smoke checks require a successful JSON status with a positive PID and
  version, not merely absence of an error string. Smoke containers have no
  network and uniquely named images/containers are cleaned even after failure.
- Release tests use job-local Cargo and Formless configuration/data locations.
  GitHub runner temporary-directory cleanup must work; retain the existing
  storage-budget checks and provision adequate capacity. No broad cache or
  host-file deletion is performed by this migration.
- Timeout limits remain provisional until real successful cold-run timings are
  collected; YAML/static checks are not a substitute for first-run evidence.

Validate hosted runs using job logs and the exact source SHA. A baseline run is
not required for a routine code change. Do not publish a release to test runner
routing.
