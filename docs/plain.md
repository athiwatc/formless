# Plain terminals and screen readers

After first-run setup, use `formless --plain` for a line-oriented client
without alternate-screen redraws, spinners or box drawing. `formless chat`
opens the same client as a standalone command, useful for screen readers,
dumb terminals and SSH sessions with limited terminal support.

```sh
formless --plain
formless chat --new
formless chat --session SESSION_ID
```

The default is the most recent Session. `chat --new` starts a fresh one;
`chat --session ID` selects one. Setting `tui.screen_reader = true` also
selects the plain client when launching the TUI. Complete provider setup in
the full TUI first if the plain client reports that Formless is not set up.

Events and answers print in order. Questions show numbered choices. Answer
one prompt at a time. For a Tool approval, type `y` (always), `o` (once),
`s` (this Session), or `h` (one hour). As in earlier plain chat versions,
both `n` and `N` deny only this request. To remember a denial instead, type
`always deny`. Use `/security` to see the count and
`formless approvals denials` to list or forget individual denials.

When the prompt lists wider path choices, append an offered scope to `y`,
`s` or `h`, such as `s folder` for a Session grant. The scope must be
offered for every path. A reply without a scope keeps the requested paths.
Headless `run --yes` remains once-only: it does not widen or save grants.

## Commands

Type `/help` in the client for its current help, including any loaded
user-defined slash commands.

| Input | Existing action |
|---|---|
| `/new` | Start a Session. |
| `/sessions` | List Sessions. |
| `/switch N` | Open Session number N from the list. |
| `/stop` | Stop the Run. |
| `/files [RUN]` | Show tracked changes. |
| `/rewind [PATH]` | Attempt restoration of tracked changes and report the result. |
| `/security` | Show the security overview, including grants and remembered denials. |
| `/recap` | Show the recorded recap. |
| `/docs [topic]` | Print guide addresses. |
| `/help` | Show command help. |
| `/quit`, `/exit` | Exit this client; Runs keep going in the daemon. |
| `//text` | Send `/text` as a literal message, with one leading slash removed. |

Ordinary text sends a message, or steers a Run that is already active.
Unknown slash commands are reported locally; begin with `//` to send text
that starts with `/`. Exiting the client does not stop its Run; use `/stop`
when that is the intended action.

This reference describes the existing plain client. Full-screen keys and
commands are listed separately in [Keys and commands](keys.md); see
[SPEC §10.5](../SPEC.md#105-input-and-keys) for the interface description.
