# Schedule a task

Want a recurring briefing? Ask Formless: “Every weekday at 9am, summarize
this project's open work.” A Job runs a prompt later using your configured
agent and model. Each firing can use Tools and incur provider costs like an
ordinary Run.

This guide covers scheduling and checking results. Exact timing, approval
and overlap rules are in [SPEC §9.7](../SPEC.md#97-scheduled-jobs).

## Pick a schedule

For a one-shot task:

```sh
formless jobs add "Check the build and summarize failures" --at "in 30m"
```

One-shot times accept relative minutes, hours or days, a local
`YYYY-MM-DD HH:MM` time, or RFC 3339. The time must be in the future.
Relative offsets are limited to 366 days.

Preview a recurring schedule before adding a Job. Use supported plain English
or five-field cron:

```sh
formless jobs preview "every weekday at 9am"
formless jobs preview "0 9 * * 1-5" --json
```

The daemon interprets the schedule and projects up to three times from its
current local time. Projected timestamps use RFC3339 with the daemon's local
offset. `jobs preview` checks only the schedule. It does not create a Job,
validate the prompt or Session, or test delivery. A recurring schedule
with no next occurrence returns `cron never matches`, the same error as
`jobs add`. Use `jobs add --at` for one-shot times.

To create a recurring Job:

```sh
formless jobs add "Summarize this project's open work" --every "every weekday at 9am"
formless jobs add "Summarize this project's open work" --cron "0 9 * * 1-5"
formless jobs add "Check the build" --at "in 30m" --json
```

These are alternatives: create the one you want. Recurring schedules use
the daemon host's local time. Check the next firings printed before the
schedule is stored. After saving, check the next run returned with the Job.

Plain-English defaults are explicit: `weekly` means Monday at 00:00,
`monthly` means day 1 at 00:00, `yearly`/`annually` means January 1 at
00:00, an omitted time means 00:00, `morning` means 09:00, `evening` means
18:00, and `night` means 00:00. The cron alias `@weekly` remains Sunday at
00:00. When a schedule uses a default, `jobs add` echoes the original phrase,
the assumption, its cron expression and projected times before saving, then
asks for confirmation. `--yes` confirms non-interactively while still
printing that interpretation. With `--json`, the interpretation and any
confirmation prompt go to stderr, leaving stdout for the created Job only.

Desktop and browser recurring-job forms also show the daemon's resolved cron,
assumptions and next runs before storing a Job. Canceling that confirmation
does not create a Job. Agent-created recurring Jobs show the original phrase,
resolved cron and assumptions in the approval request.

Intervals of 60 minutes and 24 hours mean hourly and daily. Sixty minutes
means minute 0 of each hour; 24 hours means 00:00 unless a time is stated.
Other minute intervals restart at minute 0 each hour, and other hour
intervals shorter than 24 hours are anchored at 00:00. Other minute and
hour intervals must divide their respective clock cycles evenly. An interval
such as every 2 days or every 2 weeks is rejected with an interval-specific
error rather than silently changed into a calendar schedule. Invalid times
and weekdays identify the failing component.

The original schedule text is retained and shown alongside cron by
`formless jobs list`. To change a recurring schedule:

```sh
formless jobs edit-schedule JOB_ID "every weekday at 9am"
```

If the replacement uses a default, the command shows the interpretation and
asks before saving it. `--yes` confirms explicitly without prompting.

CLI-created Jobs are approved by your explicit command. When the agent
proposes a recurring Job, Formless asks for approval; if nobody is connected,
it waits for you to enable it in Jobs. Review its prompt, schedule and target:

```sh
formless jobs list
formless jobs enable JOB_ID
```

Replace `JOB_ID` with the ID from the list. Enabling also approves a pending
Job. A disabled recurring Job resumes at its next future schedule slot.

## Choose where the answer goes

By default each firing starts a new Session. Use `--session SESSION_ID` to
pin an existing Session, taking its full ID from `formless sessions list`.
If that Session is busy, its prompt is queued. A deleted target pauses the
Job and is reported in history.

To append a one-shot result to a file, for example:

```sh
formless jobs add "Summarize project work" --at "in 1h" --to-file /absolute/path/to/briefing.md
```

Delivery options can be added when creating a Job:

- `--notify` requests a notification through a supported desktop service.
- `--to-file PATH` appends to a regular file on the daemon host. The CLI
  resolves relative paths from its working directory and sends the daemon
  an absolute path.
- `--webhook URL` posts the prompt, answer, status, Job ID and firing Session
  ID as JSON. Use an HTTPS endpoint that resolves only to public addresses.
  The daemon rejects JSON bodies larger than 64 KiB. It does not follow
  redirects or use a proxy.

When you create a Job or edit its delivery settings, the daemon checks all
resulting targets together. One invalid target rejects the whole change.
If an older Job still has an unsupported target, the daemon reports it in
history when the Job runs and still tries the other valid targets. For
example, replace an old HTTP webhook with HTTPS or remove it with
`--clear-webhook` as part of your next delivery edit.

The daemon resolves webhook hostnames before sending. It waits up to 15
seconds each for file and notification delivery. A timeout does not stop
an OS operation already in progress.

Check each destination before saving. Inspect Job history for failures.
Webhook receipts show the host rather than the full URL. Older delivery
details may be redacted. `jobs options JOB_ID --json` still shows the
exact destination.

## Inspect or edit job options

View the stored overlap and delivery options, including exact targets in JSON:

```sh
formless jobs options JOB_ID
formless jobs options JOB_ID --json
```

Change options after creation. Delivery flags update only their named target,
preserving other targets; concurrent edits are merged against the latest saved
targets using an atomic patch request. A daemon that does not support this
request returns an explicit unsupported error instead of applying a replacement.
`--clear-delivery` removes all delivery targets.

```sh
formless jobs options JOB_ID --overlap queue
formless jobs options JOB_ID --notify --to-file /absolute/path/to/briefing.md
formless jobs options JOB_ID --clear-webhook
formless jobs options JOB_ID --clear-delivery
```

Use `--no-notify`, `--clear-file` and `--clear-webhook` to remove individual
targets. `--overlap` accepts `skip` or `queue`. `jobs options --json` prints
the complete stored Job after a change, including exact delivery targets.

## Keep the daemon available

Jobs need a running daemon and an awake host. By default the daemon can
idle-close while a future Job waits. If you want enabled Jobs to keep it up:

```sh
formless config set daemon.keep_alive_for_jobs true
formless daemon status
```

This setting handles idle shutdown; arrange normal service startup separately
if you need it after reboot or logout. A stopped or sleeping host can make
Jobs late. On restart, missed recurring firings are coalesced into one late
firing instead of replaying every missed slot. See
[troubleshooting](troubleshooting.md) for daemon and service diagnostics.

## Inspect, pause or remove

```sh
formless jobs history JOB_ID
formless jobs disable JOB_ID
formless jobs run JOB_ID
formless jobs run JOB_ID --json
formless jobs rm JOB_ID
```

History shows recent firing outcomes and their Sessions. `disable` pauses future
firings. `run` explicitly fires once now without enabling a paused schedule
or changing it. A manual firing succeeds when its Run starts or its message is
accepted into the Session queue; skipped, paused, or error results exit with
status 1 (including with `--json`, which prints the result before exiting).
`jobs add --json` prints the created Job, with any keep-alive warning,
as one JSON object. `rm` removes the schedule. The TUI's `/jobs` and the web
Settings Jobs section also let you inspect, approve and manage Jobs.
