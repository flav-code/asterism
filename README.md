<p align="center"><img src="crates/app/assets/icon-512.png" width="128" alt=""></p>

# Asterism

See every AI coding agent session on your machine at once: how they talk to each other, what each one is doing,
what it costs in tokens, and what it runs in RAM and CPU.

When a dozen agent sessions run at once, the machine slows down and the OS can't tell you why: Activity Monitor
shows one big "VM Helper" and twenty identical `claude` processes. Asterism puts every process and container
back under the session that started it, and draws the sessions as a map: who started whom, who messaged whom.

![The map: sessions as bubbles, lines for who started or messaged whom](docs/map.png)

![The timeline: one row per session over the last 24 hours](docs/timeline.png)

![The Usage tab: how much of its limits each account has used](docs/accounts.png)

The screenshots come from demo mode: real sessions, with every title, project, message, command and container replaced by made-up ones. The
accounts and the usage above them are made up too.

**Status:** early. Works on macOS; Windows builds but is not tested yet.

## Install

**macOS** (13 or later), with [Homebrew](https://brew.sh):

```sh
brew trust --cask flav-code/tap/asterism
brew install --cask flav-code/tap/asterism
```

**Windows**, with [Scoop](https://scoop.sh):

```powershell
scoop bucket add flav-code https://github.com/flav-code/scoop-bucket
scoop install flav-code/asterism
```

Or download it from [Releases](https://github.com/flav-code/asterism/releases): a `.dmg` for Apple silicon or Intel
Macs, an installer for Windows. Asterism updates itself: when a newer version is out, a green arrow shows at the top
right; click it and say yes to restart on the new version. The first launch of a new version shows what changed,
and Settings keeps it under What's new. Installed with Scoop, it leaves updates to `scoop update`. To check
right away: the arrow next to the version at the bottom of Settings, or Check for Updates… in the Asterism menu of the menu bar or the Dock icon's menu on macOS, and on Windows
in the window's own menu (its icon in the title bar, or Alt+Space) or the taskbar icon's menu. A check that finds a
newer version asks at once whether to restart on it.

The builds are not signed yet. On macOS, the first time you open it, macOS blocks it: go to System Settings → Privacy
& Security and click Open Anyway. On Windows, SmartScreen asks once: More info → Run anyway.

## Languages

English and French. Asterism follows the system's language; Settings (the gear at the top right, or ⌘, on macOS) picks
another one, and the choice is kept. The texts live in `locales/`, one JSON file per language (`en.json` is the reference). To add one, copy
`en.json` to `<code>.json`, translate the values (keep each `%{…}` as it is), and add the code to `LANGUAGES` in
`crates/core/src/i18n.rs`; `cargo test -p asterism-core i18n` checks that no key is missing.

## Other machines

Sessions on your VMs, VPSs and dedicated servers show on the map too, next to this computer's. Add one in Settings >
Other machines: a name, and what you type after `ssh` to reach it (`me@host`, or a `Host` from `~/.ssh/config`). Its
SSH port and the path of a private key can be given too; left empty, your SSH configuration and agent decide. A dot on
the gear says when one is on its way (amber) or failed (red).

- Asterism runs the system's `ssh`, so your keys, `~/.ssh/config` and SSH agent apply. It never asks for a password:
  the machine must accept your key, and its host key must be known (connect once from a terminal to accept it).
- The first time, and after each update, it copies a small agent to `~/.cache/asterism` there (`asterism-cli serve`,
  Linux x64 or arm64, from this version's release, checked against its SHA-256). The agent reads that machine's
  `~/.claude` and sends back only the result; it stops when the connection does. Nothing else changes there.
- Its sessions, open or closed, get the machine's name (in the panel, the list of open sessions and the map's tooltips), and
  its token usage counts in the Usage tab. The Machine tab still shows this computer only.
- Every session says where it runs, with an icon: a laptop for this computer, a server for another machine (added
  here, or one the Claude desktop app reaches over SSH: same session, shown once), a cloud for a session only known by
  a message from elsewhere.

## Try it

```sh
cargo run --release -p asterism            # the app
cargo run -p asterism-cli -- top           # a summary in the terminal
cargo run -p asterism-cli -- top --json    # everything, as JSON
scripts/package-macos.sh                   # Asterism.app and a .dmg in dist/
```

To save the window as a PNG without screen-recording permission (GPUI renders the frame itself):

```sh
MDB_SNAPSHOT=window.png MDB_TAB=map cargo run --release -p asterism --features snapshot
```

It shows:

- **How many sessions run now**, next to the tabs: every agent session of this computer, whatever the range, the
  project and the search. A click splits them by what started them (a terminal, the desktop app, print mode with `-p`,
  something else), lists them, and says how many run on each other machine.
- **The machine:** CPU, memory used (as Activity Monitor counts it), compressed memory, swap and its traffic,
  memory pressure.
- **Who uses it:** each agent session with everything it started (containers included), the Docker VM, each app,
  the system.
- **Each session:** its current call (the last tool call without a result, linked to the process running it), then
  its commands, one block each: what the agent said the command was for, the command itself, what it started (the
  containers of its `docker` command included), since when it runs, and a mark that turns while it works and
  stands still while it waits. Under them, the containers found by their folder and what else the session keeps
  open (the agent itself, its tool servers).
- **Docker:** containers grouped by Compose project and local cluster, flagged when they have no CPU or memory
  limit, and attached to a session when its `docker` command names them or its folder holds their mounts.
- **Accounts**, in the Usage tab, when [`cswap`](https://github.com/realiti4/claude-swap) is installed: one row per account
  it switches between, with the limits `cswap` gives for it (5 hours, 7 days, a model's own, spend), the share used of each
  and when it resets. A limit that an account does not have is not shown, and "—" is one whose figure is not known. These
  limits are the whole account's: they count what its sessions in the cloud and on other computers use. An account that is
  signed out, that has no limit to show or whose usage could not be read says so.

## How it finds things

- **Sessions** come from the files Claude Code keeps: the live-session registry (`~/.claude/sessions`), the desktop
  app's session files, and each transcript (a closed terminal session is only there: its first prompt titles it). These formats are internal and undocumented: they are only
  read, unknown fields are ignored and missing files are fine.
- **Projects** are named after the session's folder. In a git worktree, it is the repository's name, read from the
  worktree's `.git` file and kept once the worktree is deleted. For a session the desktop app reaches over SSH, that
  machine says it when it is added in the settings, and the name is kept once the session ends; else its path does.
- **Pieces of work:** on the map, the sessions of one project that work on the same issue share a bubble, which says
  how many they are; a click unfolds it, another folds it. The issue comes from the session's name, as in
  `pitwall #12 Builder · …`; a session whose name gives none goes with those of its worktree. The project menu turns
  this off.
- **What runs now** comes from the processes: each agent process counts once, with or without a file in the registry,
  a print mode run started by another session too. The desktop app's windows, helpers and launchers do not count, nor
  do subagents, which run inside their session. What started it is the `entrypoint` in its registry file or transcript;
  `-p` or `--print` on its command line comes first.
- **Processes** are matched to a session by the registry's process id, else by `--resume <id>`, else by folder and
  start time. Everything under a session's process counts for it; a process that detached from it (its parent is
  now `launchd` or `init`) is matched by its folder.
- **Memory** on macOS is the physical footprint (Activity Monitor's "Memory" column), not the resident size.
- **Docker** is read through the engine's API, on the socket of the current Docker context. A container goes to the
  one session whose `docker` command names it, else to the session whose folder most specifically holds its mounts
  or its Compose folder. When several sessions tie, it stays unattached.

## Privacy

Everything stays on the machine. The requests that leave it: now and then, the installed app asks GitHub for
the latest Asterism release, to offer an update (`ASTERISM_NO_UPDATES=1` turns that off), and for the notes of the
version that runs, after an update or when you open What's new. Once a day, the app fetches the
[public price list](https://github.com/BerriAI/litellm/blob/main/model_prices_and_context_window.json) LiteLLM keeps on
GitHub, to value your tokens. That request carries the app's name and version and nothing else, and the prices read are
kept in `prices.json` next to the settings. `ASTERISM_NO_PRICES=1` turns it off: the prices last read stay in use, or
the built-in ones. When `cswap` is installed, Asterism runs `cswap list --json` every five minutes to show its accounts'
limits. It runs no other `cswap` command and reads no credential itself, but `cswap` may ask the provider for each
account's usage, and renew a sign-in that expired to do so. `ASTERISM_NO_ACCOUNTS=1` turns it off.
What Asterism read of your history (totals per
day and model, what each reply spent, each session's title and latest move, each worktree's repository, the project and worktree of the sessions reached over SSH) is kept in `history.json` next to its settings, so the next
launch reads only what is new, and transcripts deleted since still count, also when a price changes: delete it and the history is read again,
without them. An update that waits for your click is kept
there too, in `updates`, and removed by a later launch. Other machines you add
are reached over SSH, and only what their agent reads comes back. It never reads process environments, masks anything in a command line that looks
like a secret (tokens, keys, passwords, `Authorization` headers, credentials in URLs), shows your home folder as
`~`, and changes nothing.

## Layout

- `crates/core`: the detection, with no UI dependency. Tests run on recorded data (`tests/fixtures`).
- `crates/cli`: the `asterism-cli` command, and the agent other machines run (`serve`).
- `locales`: the app's texts, one JSON file per language.
- `crates/app`: the app (tabs Map, Timeline, Usage, Machine), built with [GPUI](https://www.gpui.rs) and [gpui-component](https://github.com/longbridge/gpui-kit).
  Sampling runs on its own thread; the window only reads the latest report.

## License

MIT, see [LICENSE](LICENSE). Asterism is not affiliated with Anthropic; it only reads the files Claude Code keeps on
your machine.

