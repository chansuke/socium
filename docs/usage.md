# Using Socium

Start `socium` in a project directory and ask for something in the composer.
This guide describes what the terminal UI does; see
[configuration](configuration.md) for models and sandbox settings.

Add `.socium/` to your project's `.gitignore`. Conversation, input history,
edits, and command artifacts are stored there without encryption.

Socium is told to keep temporary scripts and other helper files in
`.socium/scratch/`, which its file tools and commands can write, and to
remove any it makes elsewhere, as Anthropic's
[prompting guide](https://platform.claude.com/docs/en/build-with-claude/prompt-engineering/claude-prompting-best-practices)
suggests.

## Composer and commands

- Type `/` to show command suggestions: Up/Down select, Tab completes, Enter
  runs, Esc closes. `/commands` lists every command; `/help` adds key
  bindings. Type `exit` or `/exit` to quit.
- The composer takes pasted text whole, newlines included. Alt+Enter or
  Shift+Enter (where the terminal reports it), or `\` before Enter, starts a
  new line; Up/Down move between the lines of a message. You can write the next
  message while a request runs and send it once the request ends.
- Typing while a task runs adds to it: Enter hands your words to the main agent,
  which reads them once the tools it is running have finished, before its next
  request; Activity shows the step. Words it has not read when the turn ends are
  sent as the next turn, or put back in the input if the task was cancelled or
  failed. Commands still wait for the task to end.
- Press Esc or Ctrl+C during a task to cancel and wait for cleanup. In normal
  mode (after Esc) `q` no longer quits; use `/exit` or Ctrl+C.
- Socium uses the color scheme of your terminal. `/theme` offers others, such as
  `solarized-dark` and `solarized-light`, which need a terminal with 24-bit
  color; `terminal` goes back. Up/Down preview, Enter keeps, Esc cancels, and
  `/theme <name>` switches directly. The choice applies to every workspace and
  is saved in `$XDG_STATE_HOME/socium/theme.json` (by default
  `~/.local/state/socium/theme.json`).
- The status line shows how much of the input budget is left, the tokens the
  conversation has used and the share read from the prompt cache, and the cost
  when every model used has a `price`.
- Conversation, Activity, and code blocks wrap by terminal cells, so CJK text,
  combining characters, and emoji sequences are not cut off.

## Approvals

Review commands, commit diffs, and protected edits in the TUI: choose with the
arrow keys and Enter, or press a choice's number, `y` to allow once, `a` to
allow for the session (when offered), or `n` to deny. While a request waits,
the whole request, diff included, replaces the conversation: PgUp/PgDn (or
Space/b) page through it and Home/End jump to its ends; these keys never
answer.

Commands can write workspace files, but cannot access the host home or
network. Existing Git metadata is read-only except during `git_commit`, which
commits a symlink named in `paths` as a link, never the file it points to;
Socium's state is hidden from all child processes, except
`.socium/scratch/`, where commands may keep temporary files. What asks and what runs
without asking is set in [`config.toml`](configuration.md#sandbox-and-approval-settings).
`socium --dangerously-skip-permissions` runs every call without asking for that
run, commits, edits to files the host runs, and MCP tools included; `deny`
rules and the sandbox still apply, and the footer shows `approvals skipped`. Use it only in a
throwaway environment.

## Files, edits, and command output

- Reads number every line and return 2,000 lines at a time, saying where to
  continue; long lines are cut. Searches that stop at their match limit say the
  result is incomplete.
- Each edit result, and the conversation, shows the edit's diff. `/undo`
  reverts Socium's last edit, and `/undo <path>` its last edit of that file;
  the history keeps the last 200 edits, up to 16 MiB.
- Patches keep each untouched line's LF or CRLF ending and refuse files with a
  stray carriage return; moves and undo keep Unix permission bits such as the
  executable bit (not owners, ACLs, or extended attributes), and undo refuses
  a file whose mode was changed since; FIFOs and other special files are
  refused rather than read.
- Command output beyond 20,000 characters keeps its start and, mostly, its end,
  where failures are reported; each stream is saved under `.socium/outputs/`
  (up to 8 MiB).

## Checks before a turn ends

When the main agent changed code and is about to end the turn, Socium looks for
a check, such as the project's tests, that passed after the last change. If
there is none, it asks the model once to run one. If the turn still ends without
one, a notice says so.

- Edits made by commands, such as `sed -i`, count like those of the file tools.
  They are found by comparing the workspace's code files before and after the
  command, in workspaces of up to 50,000 entries, and not in build output
  such as `target` and `dist`.
- Commands that only show, move, or format files, such as `cat`, `git status`,
  and `cargo fmt`, are not checks. A script run by an interpreter is one unless
  it changed code, and any other command is one.
- Socium goes by the exit status, so a failure hidden by a pipe or `|| true`
  counts as passing.
- A check you denied is not asked for again.

## Activity pane

The Activity pane shows the model's reasoning summaries and progress updates,
tool calls as their input is written, tool results and durations, and
per-round stop reason, token use, and time to first token. On terminals 140
columns or wider it sits beside the conversation, and recent activity is shown
again after a restart.

Press Ctrl+A to focus it: Up/Down select, Ctrl+L jumps to the top, Enter
expands, `r` shows the round's raw provider events, `z` fills the screen, Esc
returns to the input. Its title shows what the agent is doing (investigating,
editing, verifying), and it points out repeated calls, a change of course after
a failure, and long stretches of tool rounds without an update.

## Subagents

The model can hand a self-contained task to a subagent with the `agent` tool.
The subagent starts from an empty context and returns only its final report,
so a broad search stays out of the conversation. An `explorer` can only read,
list, and search files and inspect Git; a `worker` can also edit and run
commands, which still need your approval; the approval names the subagent that
asked. You can add your own types; see
[configuration](configuration.md#subagent-types).

- The report ends with the subagent's model requests, the tool calls it ran,
  token use, time, and its ID.
- A subagent runs on the current model unless its type or the call names
  another registered model whose API key is set, so a simple search can go to a
  smaller model.
- Subagents cannot start subagents, and the main agent waits for them. New
  subagents of types that cannot change the workspace (such as `explorer`),
  called one after another in the same response, run at the same time, tool
  calls included, up to four at once; others run one at a time.
- Each subagent's steps appear in the Activity pane under its own `agent` call,
  marked with `│`, and its repeated calls and silent rounds are counted apart
  from the other agents'.
- Each subagent's conversation is saved in the session that started it, as
  `.socium/sessions/<session>/agents/<id>.json`, before each of its tool calls.
  The model can continue a subagent of the same session with everything it saw
  by passing its ID as `resume`. `/agents` lists this session's subagents and
  `/agents <id>` shows one's conversation. The newest 100 of each session are
  kept, and deleting a session deletes them.
- When a subagent's history reaches its model's `compact_at_tokens` or no
  longer fits the window, it is
  summarized as the conversation is (by its model's `compact_model`), shown in
  the Activity pane, and the subagent goes on and still reports; a resumed
  subagent is summarized first when it needs to be. A follow-up the subagent
  fails without answering is not kept, so it can be sent again.
- A restart during a subagent still marks the `agent` call's outcome unknown;
  the reports of subagents running with it that had already finished are kept.

See [ADR 8](adr/0008-agentツールで独立した文脈のサブエージェントに作業を委ねる.md).

## Sessions

- Each start opens a new conversation. `-c` (`--continue`) continues the most
  recently saved one in the workspace, and `-r` (`--resume`) lists the saved
  ones, newest first, to choose from; `-r <ID>` opens one directly, by its full
  ID, its name, or any unique ID prefix.
- `/resume` opens the same list between turns (`/resume <ID>` switches at
  once); in the list, `d` then `y` permanently deletes the selected
  conversation and its subagents' records. `/rename <name>` names the open
  conversation. `/clear` starts a new conversation and keeps the previous one
  resumable. On exit Socium prints the command that resumes the conversation.
- Resuming loads the conversation and Activity, and the conversation shows each
  tool call with its argument, a one-line result, whether it was approved, and
  failed requests; interrupted operations with no saved result are marked
  unknown, never replayed. Only one Socium runs in a workspace at a time.
- `/rewind` lists your prompts in this conversation, newest first. Choosing one
  drops it and everything after it and puts it back in the input to edit and
  send again. When Socium edited files from that prompt on, you choose whether
  to restore the conversation, the files, or both. Files are restored only if
  they still hold what Socium wrote; otherwise nothing changes. Edits whose
  turns were dropped by a conversation-only rewind stay for `/undo`.

## Long conversations and failures

- `/compact`, automatic compaction, and budget trimming replace older turns
  with a summary. Thinking in the turns kept verbatim was produced against the
  replaced history, so it is no longer sent back; thinking produced after the
  summary is. The full history stays in `.socium/` either way, and summary
  updates keep room for the newest messages. The first request, and the latest
  one the summary covers, are kept word for word beside it, up to 8,000
  characters each, so a turn whose own request is summarized still has it.
  What you add while a turn runs is summarized like a request, but not kept
  word for word.
- Automatic compaction runs when the history reaches the
  [`compact_at_tokens`](configuration.md#models) of its model, before a turn or
  between its rounds. In the middle of a turn it waits until it can summarize
  about 20,000 tokens, so a low threshold does not compact in every round.
- One tool result holds at most 100,000 characters; when the results of a round
  would overflow the window, they are cut to fit, and if that is not enough the
  history is compacted and the turn goes on. A full window stops the turn when
  it fills again before the model answers, or when what has to be kept does
  not fit the window even after the compaction. Cancelling during a compaction
  ends the turn and leaves the summary as it was. A request for a summary is
  retried up to five times after a temporary failure; after that, or after any
  other failure, a shorter line-by-line summary is used.
- When the provider is overloaded, rate limits, or the connection fails, breaks
  off, or goes quiet for 180 seconds, Socium sends the request again. Before
  any of the answer arrives, it does so up to five times. Once part of the
  answer has arrived, what was shown stays, and Socium asks for the answer
  again after a notice, up to three times in a row. The two limits are counted
  separately: each time Socium asks again, it can also retry up to five times
  before the new answer starts. Asking again uses one of the turn's 200
  rounds, so an answer that breaks off in the last round ends the turn. An
  answer that was complete before the connection broke off is kept. A long
  answer is never cut off while data keeps arriving. An answer that stops at
  the output limit without a tool call is kept, and Socium asks the model to
  continue, up to three times in a row. Each time uses one of the turn's
  rounds. After the third time, the turn ends with a notice. An answer cut
  while it wrote a tool call fails the turn.

See the [reliability and recovery guide](daily-reliability.md) for storage
limits, editing guarantees, migration, and recovery procedures.

## Trying web pages

With `enabled = true` under `[browser]` in `config.toml`, the model can open the
web pages it makes, read them, click and type in them, and take screenshots. It
does so without asking, in a Chrome that you do not see.

- The model names a directory of the workspace, such as `dist`, and opens it at
  `http://workspace.localhost/`. No server runs and no port is open. Files that
  match `approval.sensitive`, and `.git` and `.socium`, are not served.
- The pages have no network. A page that loads a font or library from another
  host, or calls an API there, does not get it, and the model is told what was
  refused.
- This Chrome has none of your logins, history or extensions. Its profile is new
  each time and removed when Socium exits.
- A page's `confirm` and `prompt` dialogs are dismissed unless the model chose to
  accept them in that call.
- The model can give a page's file field files of the workspace, except those the
  browser does not serve.
- Looking at a page counts as the check before a turn ends when the page loaded
  every code file the turn edited, as it is now.
- The model reads a page as text, so any model can use it. Screenshots go only to
  a model with the `vision` feature, and are kept in the session's directory
  under `.socium/`.

- When a page misbehaves, the model can read its console and its requests, and run
  JavaScript in it. Values that look like tokens or passwords are left out of the
  console and the requests.

It also opens servers on `localhost`, such as `http://localhost:3000/`, on any
port and without asking. Start the server yourself: one the model starts runs in
the sandbox, where the browser cannot reach it. These pages can connect to every
server on your machine, so a local service without a login is open to the model
too. Socium's own web client never opens there. Going from the workspace's pages
to `localhost`, or back, starts the browser anew and closes its tabs.

To let these pages load from another host, list it as
[`local_connect`](configuration.md#browser).

## Using websites

With the browser enabled, `/browser` lets the model use websites until you type
`/browser off` or quit. `socium --browser` starts with it on. They open in a
second Chrome, in a window that you see, or without one where there is no
display.

- Socium asks before the model reads a site and shows the whole URL, which the
  site gets. It asks again before the model clicks or types there. Links,
  redirects, forms and new tabs that lead to another site stop until you answer,
  and nothing is sent before that. `--dangerously-skip-permissions` does not
  change this.
- "Allow once" for reading lasts until the tab goes to another site, and for
  operating until the end of that call. The session option covers that one site.
- On a site you let it operate, the model acts as you. It can send a form or buy
  something without asking again.
- Before a site gets a file, Socium asks every time and shows the page and what is
  in the file: the first 20,000 characters of text, or only the size of anything
  else. The site gets the file as you saw it, even if it changes meanwhile. Only
  files of the workspace can be sent, and none that match `approval.sensitive`.
- This Chrome has none of your usual logins. Log in yourself in its window: the
  model fills in no password. The logins last until you remove
  [the profile](configuration.md#browser). Between the model's calls, pages go
  where you lead them without a question, but the model still asks before it
  reads a new site. Tabs you open yourself stay out of its reach.
- Frames of other sites, such as payment forms, are gray in screenshots, and the
  model neither reads nor operates them. It cannot download files, run
  JavaScript, or open addresses of your own machine or network here.

`socium -p --browser` has no one to ask, so it opens only the sites in
[`allow_origins`](configuration.md#browser).

### Your own Chrome

`/browser attached`, or `socium --browser=attached`, uses the Chrome you already
run, with your logins and extensions, in place of the second one. It needs
Chrome 144 or later.

1. Open `chrome://inspect/#remote-debugging` in your Chrome and allow remote
   debugging.
2. Type `/browser attached` in Socium.
3. When the model first opens a site, Chrome asks whether to allow the
   connection. Socium waits up to two minutes for your answer.

Socium opens its tabs in a window of their own and asks about each site as
above. It does not look at your tabs, and your downloads go on as usual. Chrome
shows a banner as long as the connection lasts, which is until `/browser off`,
`/browser isolated` or the end of Socium. The tabs Socium opened stay.

- The connection itself reaches everything in that Chrome. Only Socium keeps the
  model to its own tabs, so use `/browser isolated` where you do not need your
  logins.
- Where you allow it to operate, the model acts with your accounts. Chrome may
  fill in a saved password, and the model can then send that form, though it
  does not see the password.
- `socium -p` never uses your own Chrome.

## Desktop control

With `enabled = true` under `[computer]` in `config.toml`, `/computer` lets the
model see and operate applications on your X11 desktop until you type
`/computer off` or quit. `socium --computer` starts with it on. Subagents and
`socium -p` never get it.

The model asks before it uses an application. **Allow once** covers one call,
which may hold several actions; allowing it for the session covers that
application until Socium exits or desktop control is turned off. An application
the model opens, or runs, is allowed for the session with that answer.
`--dangerously-skip-permissions` does not skip these questions.

- The model may only look at browsers. In terminals and code editors it
  left-clicks and scrolls, but cannot type.
- Every window it may not use, and your wallpaper, is gray in its screenshots.
  The result names those applications.
- The terminal Socium runs in is always gray and takes no input. When Socium
  cannot tell which it is, as inside tmux, that goes for every terminal.
- It can start a graphical program from the workspace to try it. This runs
  outside the sandbox, so it asks every time and shows the whole command. The
  program ends when desktop control does.
- Text it types arrives as written, also while an input method such as Mozc is
  on. A single key, such as `a`, goes through the input method like yours.
- Pasting asks when the clipboard comes from an application you have not
  allowed.
- OpenAI can ask for your confirmation before a call. Its reason is shown, and
  nothing runs unless you allow it.

Press Esc in any window to stop the turn. When you move the mouse or type
anything else, the remaining actions are dropped, and the model waits until you
have rested for a second. It shares the one pointer and focus with you, so it
cannot work in the background. One session on the machine can use the desktop
at a time.

While your screen is locked, the model can neither see nor operate the desktop.
Socium learns of the lock from systemd-logind, which GNOME tells. It does not
notice a screen locker that does not report there.

Screenshots are kept in the session's directory under `.socium/` and are sent
to the model provider. [Web and mobile clients](clients.md) show them too.

## MCP servers

`/mcp` lists every MCP server of `config.toml`, one line each: its name,
whether it is local (with its program, not its arguments, which may hold a
token), local in the read-only sandbox (`local (read-only sandbox)`), or remote
(with its URL), and its state. A connected server's tools
follow; a server that needs a login, failed to start, or is disabled
(`enabled = false` or an unset `${NAME}`) says why. A server that exited after
it started shows as failed, and a remote one whose token can no longer be
renewed as needing a login. While servers are still starting, it shows them as
starting rather than waiting. Socium shows no env or header value, token, or
client secret, and blanks out of a failure reason the values of 8 or more
characters it gave the server. It only reports: change the settings or log in
from a shell, then restart Socium.

## MCP login

`socium mcp login <server>` logs in to a remote MCP server of `config.toml`
that needs OAuth. It finds the server's authorization server, registers
Socium with it unless the server's `oauth` table names a client, prints the
authorization URL, and tries to open it with `xdg-open` (`open` on macOS),
found on a PATH without the current directory and started with only the
variables a desktop needs (not `BROWSER`). Put `--` before a server name that
begins with `-`: `socium mcp login -- -name`.
Agree in the browser; it comes back to a listener on 127.0.0.1, and Socium
stores the token for later runs, the TUI and `socium -p` alike. The command
waits up to five minutes and exits with status 1 and a reason when the login
fails. Like Socium itself, it refuses to run in a directory that contains
the configuration or the token store. Run it again when Socium warns that
the server needs you to log in.

`socium mcp logout <server>` removes the stored token. It does not revoke the
token at the server; revoke it there if it may have leaked. See
[configuration](configuration.md#mcp-servers) for where tokens are kept.

## Running without the TUI

`socium -p "<prompt>"` runs one turn without the terminal UI and prints the
reply text on standard output, without control characters other than tabs
and line breaks, so a reply cannot drive the terminal. Text piped into it comes before the prompt,
separated by a blank line, so `git diff | socium -p "review this"` works; the
piped text alone is also a prompt. Standard input that sends nothing for 3
seconds is skipped with a warning, because an agent's shell or a CI runner may
hand over one that never closes; once its first bytes arrive it is read to the
end. Use `< /dev/null` to skip the wait. Errors, notices, and diagnostics go to
standard error.

`--output-format` picks what standard output carries: `text` (the default),
`json` (only the final `finished` record), or `stream-json` (JSON Lines). In
JSON each line has the schema version in `v` and a `type`: `started`, then one
`activity` per Activity event, then `finished` with `ok`, the reply `text` or
the `error`, and the tokens used.

Nobody can answer an approval there, so a call that needs one is refused and
the model is told how to allow it, unless `--dangerously-skip-permissions` is
given; Ctrl+C cancels. The exit status is 0, 1 on
failure, 2 for a usage error, or 130 when cancelled. `-c` and `-r <ID>`
continue a saved conversation.
