# Run Formless in GitHub Actions

Use [the composite action](https://github.com/athiwatc/formless/blob/b470c27829f380dad587b5ada8d515abaf140a8f/.github/actions/run/action.yml)
in a checked-out repository on a **GitHub-hosted Ubuntu 24.04 x64** runner.
It needs Python 3.11+ and curl. Pin the action to a reviewed commit, not a
moving branch. The action and the CLI have **separate pins**: the default CLI
is the published
[Linux x64 preview](https://github.com/athiwatc/formless/releases/tag/main-f8fe5069c4921708ed7b360eca70ebf67321a0e1)
with a hardcoded SHA-256. To switch releases, set both `version` (the tag)
and `sha256` (the independently verified hex digest of its
`formless-<tag>-x86_64-unknown-linux-gnu.tar.gz`). The default digest cannot
be overridden.

## Inputs and results

- Set **exactly one** of `task` (text) or `task-file` (UTF-8 file relative
  to the checkout). A file must resolve inside the checkout. Its contents go
  to `formless run -` on stdin, never into a shell command.
- Set `api-key` from a secret and `model` from a trusted model ID. The
  default Chat Completions endpoint is `https://api.openai.com/v1`. Only set
  `base-url` to a trusted HTTPS API base; it receives the key and task.
  Loopback HTTP is for local fixtures. A fresh profile has no saved Roles:
  optional `role: reviewer` binds that name to `model` and selects `--role`
  instead of `--model`. No user profile or job token is inherited by the CLI.
- `timeout` defaults to `5m`; use e.g. `90s` or `1h30m` (up to six hours).
  Set the job timeout higher for installation, startup, export and cleanup.
- `allow-approvals` defaults to `false`. Keep it that way for review tasks.
  **Setting it to `true` passes `--yes` for the whole Run.** It does not
  limit approvals to files under the checkout.
- `upload-session` defaults to `true`: a unique one-day Actions artifact
  contains `session.json` and `trace.jsonl` when a Session can be exported,
  including on Run failure. The trace only has event types, IDs and statuses.
  The Session can include task text, code, tool results and answers. **Set
  `upload-session: 'false'` for sensitive material**, particularly in public
  repositories. The key is masked and literal copies are redacted, not a
  guarantee that unrelated secrets will be removed. The profile is never
  cached or uploaded; temporary files are removed after use.
- Read `steps.<id>.outputs.answer` on success. `session-id` and `run-id` are
  available once the Run starts; `cost` is estimated USD, blank if unpriced.
  Use `env:` or files, never paste model output into shell source. Treat it
  as untrusted content, not a command. The Session ID is a reference, not a
  resumable profile on a later runner.

Only `completed` succeeds. The summary explains failures; a later step with
`if: always()` can inspect `steps.<id>.outputs.exit-class`. The codes below
refer to the action's invocation script, not GitHub's job conclusion.

| Exit class | Code | Meaning |
| --- | --- | --- |
| `completed` | 0 | Successful Run with a final answer. |
| `approval-needed` | 3 | The noninteractive CLI denied a request. Even a later answer does not override the denial. |
| `timeout` | 124 | The CLI deadline or outer watchdog fired. |
| `invalid-input` | 2 | Required input missing or invalid, or unsupported platform. |
| `failed` | 1 | Other nonzero CLI result, download/checksum failure, malformed output or failed export. |

A timeout takes precedence over a denial. An artifact service failure fails
the upload step separately; it doesn't rewrite the CLI outcome.

## Review posture: no writes outside the checkout

The action runs with `--secure`, no trusted paths and `trust_writes = false`.
Leave approvals off: the model should not be granted **any** approval-gated
write, inside or outside the checkout. Prepare context (such as `git diff`)
in a trusted step, then ask only for text. The CLI still needs its private
runner temp directory for the executable, profile and exported files.
`--cwd` selects the checkout; it is **not an OS sandbox**. Don't run this on a
shared machine with private files. Use a fresh isolated runner with filesystem
restrictions if hard confinement is required.

For these examples configure the repository variable `FORMLESS_MODEL` and
secret `FORMLESS_API_KEY` for a trusted provider. Ensure the data you send may
be shared with that provider. The PR example skips forks and Dependabot;
restrict it to trusted collaborators and protect the `formless-review`
environment with required reviewers before granting it a key. Review workflow
changes before approving. Never use `pull_request_target` to run PR code.

### 1. Diff-scoped, sticky PR review

Requires `contents: read` and `pull-requests: write`. The action receives a
prepared diff, like `git diff | formless run "Review this diff"`. Only the
final trusted publishing step exports `GH_TOKEN`. It updates one
marked bot comment instead of adding one per push.

```yaml
name: Review the PR diff
on: pull_request
permissions:
  contents: read
  pull-requests: write
concurrency:
  group: formless-review-${{ github.event.pull_request.number }}
  cancel-in-progress: true
jobs:
  review:
    if: github.event.pull_request.head.repo.full_name == github.repository && github.event.pull_request.user.login != 'dependabot[bot]'
    environment: formless-review
    runs-on: ubuntu-24.04
    steps:
      - uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1
        with:
          ref: ${{ github.event.pull_request.base.sha }}
          fetch-depth: 0
          persist-credentials: false
      - name: Prepare the review task without executing PR code
        env:
          BASE: ${{ github.event.pull_request.base.sha }}
          HEAD: ${{ github.event.pull_request.head.sha }}
        run: |
          echo 'Review the diff below. Report only actionable regressions. Do not run tools.' > review-task.txt
          git diff --no-ext-diff --no-textconv "$BASE...$HEAD" >> review-task.txt
      - uses: athiwatc/formless/.github/actions/run@b470c27829f380dad587b5ada8d515abaf140a8f
        id: review
        with:
          task-file: review-task.txt
          api-key: ${{ secrets.FORMLESS_API_KEY }}
          model: ${{ vars.FORMLESS_MODEL }}
          upload-session: 'false'
      - name: Publish the review
        env:
          GH_TOKEN: ${{ github.token }}
          PR: ${{ github.event.pull_request.number }}
          ANSWER: ${{ steps.review.outputs.answer }}
        run: |
          set -euo pipefail
          endpoint="repos/$GITHUB_REPOSITORY/issues"
          marker='<!-- formless-review -->'
          id=$(gh api --paginate "$endpoint/$PR/comments" --jq '.[] | select(.user.login == "github-actions[bot]" and (.body | startswith("<!-- formless-review -->"))) | .id' | sed -n '1p')
          body=$(printf '%s\n%s' "$marker" "$ANSWER")
          if [[ -n "$id" ]]; then
            gh api -X PATCH "$endpoint/comments/$id" -f body="$body" --silent
          else
            gh api -X POST "$endpoint/$PR/comments" -f body="$body" --silent
          fi
```

### 2. Draft a changelog on a tag

Requires only `contents: read`. The draft is an artifact, not a published
release. Use protected tags from trusted commits.

```yaml
name: Draft a changelog
on:
  push:
    tags: ['v*']
permissions:
  contents: read
jobs:
  draft:
    runs-on: ubuntu-24.04
    steps:
      - uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1
        with:
          fetch-depth: 0
          persist-credentials: false
      - run: |
          previous=$(git describe --tags --match 'v*' --abbrev=0 HEAD^ 2>/dev/null || true)
          range=HEAD
          if [[ -n "$previous" ]]; then range="$previous..HEAD"; fi
          echo 'Draft concise release notes from the commit subjects below. Do not run tools.' > notes-task.txt
          git log --format='%h %s' "$range" >> notes-task.txt
      - uses: athiwatc/formless/.github/actions/run@b470c27829f380dad587b5ada8d515abaf140a8f
        id: notes
        with:
          task-file: notes-task.txt
          api-key: ${{ secrets.FORMLESS_API_KEY }}
          model: ${{ vars.FORMLESS_MODEL }}
          upload-session: 'false'
      - env:
          ANSWER: ${{ steps.notes.outputs.answer }}
        run: printf '%s\n' "$ANSWER" > draft.md
      - uses: actions/upload-artifact@cf430e030ddbb5b0abf93d22962f4752f3646cd9
        with:
          name: changelog-draft
          path: draft.md
```

### 3. Nightly docs-drift check

Requires only `contents: read`. This example checks yesterday's source and
documentation changes at 03:17 UTC. A non-`OK` answer flags the check for a
human; inspect the uploaded Session to see the explanation. Only use default
uploads when those contents may be visible to everyone with artifact access.

```yaml
name: Check docs drift
on:
  schedule:
    - cron: '17 3 * * *'
permissions:
  contents: read
jobs:
  drift:
    runs-on: ubuntu-24.04
    steps:
      - uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1
        with:
          fetch-depth: 0
          persist-credentials: false
      - run: |
          echo 'Does this change require missing docs? Answer exactly OK if not, else list gaps. No tools.' > docs-task.txt
          git log --since='24 hours ago' --no-ext-diff --no-textconv -p -- src crates docs README.md >> docs-task.txt
      - uses: athiwatc/formless/.github/actions/run@b470c27829f380dad587b5ada8d515abaf140a8f
        id: drift
        with:
          task-file: docs-task.txt
          api-key: ${{ secrets.FORMLESS_API_KEY }}
          model: ${{ vars.FORMLESS_MODEL }}
      - env:
          ANSWER: ${{ steps.drift.outputs.answer }}
        run: test "$ANSWER" = OK
```
