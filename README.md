# AI C-Station

**Sessions, agents and terminals for Claude Code.**

> **Unofficial; not affiliated with or endorsed by Anthropic. Claude and Claude
> Code are trademarks of Anthropic.**

[![ci](https://github.com/cafercan/aicstation/actions/workflows/ci.yml/badge.svg)](https://github.com/cafercan/aicstation/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)
![Platform: Windows 10/11 x64 | Linux x64](https://img.shields.io/badge/platform-Windows%2010%2F11%20%7C%20Linux-lightgrey.svg)

[Türkçe özet](#türkçe)

AI C-Station is a desktop app for Windows and Linux that shows every local
Claude Code session in one window: what each one is doing, its subagents,
context usage and token usage (with an estimated cost). It also runs real
terminals (PowerShell, bash, zsh, fish, ...) right next to them.
It is built with Tauri 2, a Rust core and a React/TypeScript UI.

**Ultra light, no ads.**

- **Small:** a 4 MB installer, about 15 MB installed. The window is drawn by
  the system's WebView2, so the app does not ship a browser engine of its own.
- **Low memory:** the app process itself uses about 16 MB of RAM; together
  with the WebView2 processes that draw its window, about 200 MB when idle
  (private bytes, measured on Windows 11 with v1.11.0).
- **No ads, no account, no telemetry:** the app makes no network requests at
  all (see [Privacy and security](#privacy-and-security)). Free and open
  source under the MIT license.

| Dashboard | Terminal | History |
|---|---|---|
| ![Dashboard](docs/images/dashboard.png) | ![Embedded terminal](docs/images/terminal.png) | ![History](docs/images/history.png) |

*Screenshots are produced with demo data (made-up sessions, folders and
costs), not from a real machine.*

## Contents

- [Why](#why)
- [Features](#features)
- [Privacy and security](#privacy-and-security)
- [Requirements](#requirements)
- [Installation](#installation)
- [Usage tips](#usage-tips)
- [Building from source](#building-from-source)
- [Project layout](#project-layout)
- [Roadmap](#roadmap)
- [Contributing](#contributing)
- [Security](#security)
- [License](#license)
- [Acknowledgements](#acknowledgements)
- [Türkçe](#türkçe)

## Why

If you use Claude Code a lot, you probably have several sessions open at once,
in different project folders, spread over Windows Terminal tabs, VS Code and
other windows. It gets hard to tell which one is waiting for your approval,
which one has finished, how many subagents are running and what the day has
cost. AI C-Station reads Claude Code's local files and puts all of that on
one dashboard. It can also take you to the tab a session runs in, or resume a
closed session in its own folder.

## Features

### Live dashboard

- One card per running Claude Code session. Each card has a status badge and a
  colored edge: **running** (green), **running command** (green),
  **ready** (orange), **waiting for approval** (coral red), **closed** (grey).
- An agents donut shows running and finished subagents, next to the tool
  success rate over the session's recent tool calls.
- A context bar shows how much of the model's context window is used. If a
  model's window size is not known, it shows "?" instead of guessing.
- Token usage (exact) and elapsed time for each session, with the estimated
  dollar cost shown smaller next to it, and summary figures at the top.
- The git branch of each session as a small badge on its card.
- Search by name, folder, model or git branch (case- and accent-insensitive,
  including Turkish İ/ı), plus status filter chips.

### Session detail

- The subagent tree and the most recent tool calls.
- **Conversation tab** (Terminal | Conversation | Info): the session's
  conversation read from its transcript, in steps like claude.ai ("Ran a
  command, read a file"), for live and closed sessions. Images Claude showed
  appear as thumbnails on their step and open larger in a popup (close with
  Esc, a click outside or the button). In the popup Ctrl+mouse wheel (or +,
  - and 0) zooms in and out around the pointer, up to 8x; drag a zoomed
  image to move it. Only the current branch is shown:
  messages abandoned by a rewind or edit are hidden. History before a
  `/compact` stays, with a "Conversation compacted" divider. Messages typed
  while Claude works and `!` shell commands show as your messages; a finished
  background task shows as a short muted note. Tables in Claude's replies
  show as tables. Claude's thinking, when Claude Code kept its text, shows as
  a "∴ Thought" line with the text open under it (a click hides it); a long pasted message
  shows as plain text. The end of each turn shows how long it took and when
  it ended (`✻ Worked for 5 min · 16:31`). Scrolled up, a round ↓ button
  goes back to the newest message.
- **Message box**: for a session that runs in an app terminal, text typed in
  the box is sent to the session. Enter sends, Shift+Enter adds a new line;
  multi-line text arrives as one message. The box is disabled while Claude
  waits for approval or an answer. Text already typed in the terminal's own
  input is sent together with it. If the session starts waiting (or leaves
  the terminal) between the paste and the Enter, the text stays unsent in the
  terminal's input and the box says so. Text sent while Claude works or runs a
  shell command (also a background one) is queued in the session. ↑ in the
  empty box brings back the messages sent before (↓ goes back to newer ones);
  unsent text stays in the box when you switch tabs. Outside the
  app, the Move to app / Go to tab placeholder shows instead; a closed session
  shows Resume.
- **Status line**: above the message box, one line says what a live session
  is doing. For a session in an app terminal it shows Claude's own spinner
  (`* Fermenting… (33s · ↓ 2.8k tokens)`) and mode line (`⏵⏵ auto mode on ·
  1 shell`) as on its screen; otherwise its state, for how long, the turn's
  tokens, the permission mode and running background commands. Messages
  queued while Claude works and running agents are counted too.
- **Font size**: Settings → Conversation appearance sets the Conversation
  tab's text size (10–24 px, 13 by default); everything in the tab scales
  with it.
- **Commands**: typing `/` at the start of the message box lists Claude Code's
  built-in commands and the session's skills (this machine's own, plugins
  included; a skill added during the session shows up too); typing narrows
  the list. ↑/↓ choose, Enter runs, Tab puts the name in the box to add
  arguments, Esc closes. Commands that open a picker in the terminal
  (`/model`, `/config`, `/usage`…) switch to the Terminal tab.
- **Files**: typing `@` in the message box lists the session folder's files
  and folders (git's tracked and untracked, not ignored, files in a
  repository); typing narrows the list. ↑/↓ choose, Tab or Enter writes the
  path (quoted when it has spaces, as Claude Code writes it), a folder goes
  on listing inside it, Esc closes. The files a sent message named show
  under it, as the terminal's "Read" line does.
- **Images**: paste an image into the message box (Ctrl+V, Ctrl+Shift+V) or
  press Alt+V, as in the terminal: Claude Code takes the clipboard's image
  into its input. Each image waiting there shows above the box as a card with
  a small preview and its `[Image #n]`; the × in its corner drops only that
  image. The next message (also an empty one) sends them along.
- **Quote**: select text in the conversation and right-click it: Quote adds it
  to the message box as a Markdown quote (`> ...`) with the caret below it, to
  answer under; Copy copies it. Without a selection the usual menu stays.
- **Remote Control mark**: a live session that has Remote Control on shows a
  small mark on its dashboard card and tab row. Clicking it opens the session
  on claude.ai in your system browser.
- **Changed files**: every file the session and its subagents changed with a
  successful Edit, Write, MultiEdit or NotebookEdit call, with the number of
  edits, newest first. Paths inside the session folder are shown relative to
  it. Changes made by shell commands (`rm`, `mv`, `sed -i`, ...) are not
  listed.
- **Go to tab**: switches to the embedded terminal that hosts the session, or
  brings the hosting Windows Terminal window forward and selects the tab whose
  title matches the session name. This is best-effort: if several tabs share
  the name, only the window is focused. The button is hidden for sessions in
  other hosts (for example VS Code).
- **Resume** for a closed session (see History).

### History

- A background indexer builds a summary of past sessions and caches it, so
  later starts are fast.
- Usage charts: daily tokens for the last 7, 30 or 90 days, the top
  projects, and the split by model. All three include the sessions that are
  still running; the dollar amounts next to the token counts are labeled as
  estimates. The page refreshes
  them every 30 seconds while it is open.
- Filter by text (name, folder, model, git branch) and date range, and sort
  by date or tokens.
- Content search inside the transcripts of both live and past sessions. It
  streams the files and returns short snippets. It stops at 50 hits, after
  8 seconds or 2 GiB read, or when you cancel it (Clear, or leaving the page);
  a result cut short is marked as such.
- **Resume**: opens a new embedded terminal in the session's project folder and
  runs `claude --resume <session id>`. The app looks up the folder from the
  transcript itself; the UI only sends the session id. A session that is
  still live is not resumed a second time.

### Embedded terminals

- Real terminals through [portable-pty] (ConPTY on Windows), rendered by
  [xterm.js] with its WebGL renderer, so the box-drawing and block characters
  in Claude Code's interface line up. If WebGL is not available, it falls back
  to the default renderer.
- **Shell:** PowerShell on Windows and your login shell (`$SHELL`) on Linux by
  default. Settings lists the other shells installed (bash, zsh, fish,
  PowerShell 7, Nushell; Git Bash on Windows).
- **Appearance:** 18 color schemes (Ubuntu by default), font, size, cursor,
  spacing and scrollback, with a live preview in Settings. The color scheme
  can follow the app theme. Unicode 11 character widths.
- **Prompt (optional):** a [butaglyph] prompt with one of its presets. It is
  loaded after your own shell configuration, which is never edited. The
  presets are shown without their language version modules (Node, Rust,
  Python, ...); the rest of each preset is unchanged.
  butaglyph comes with the installer and the Linux packages; a butaglyph you
  installed yourself is used instead.
- Split view: two terminals side by side with a draggable divider.
- **Claude bar:** a terminal running Claude Code gets one line under it (each
  split pane its own): model and effort, folder and branch (`*` for
  uncommitted changes), context, tokens and estimated cost, and with **Show
  Claude usage limits** (on by default) the 5-hour and weekly limits with
  their reset time, the effort and the lines added/removed. Claude Code
  passes the limits only to its status line command, so that option sets
  `aicstation statusline` as `statusLine` in `~/.claude/settings.json`. It is
  turned on once, at the first start; after that it stays as you leave it.
  Your own status line keeps running and showing (the bridge runs it with
  the same input), and turning the option off puts the previous setting back
  exactly. If the app is removed, your status line keeps working: on Linux
  the command runs it by itself when the program is gone, and the Windows
  uninstaller puts the previous setting back.
- Clipboard like Windows Terminal: Ctrl+C copies when text is selected and
  otherwise sends ^C; Ctrl+V and right-click paste; Ctrl+Shift+C/V always
  copy/paste.
- Programs may set the clipboard with OSC 52 (Claude Code's fullscreen TUI
  copies its own mouse selection this way); they can never read it.
- Shift+Enter adds a new line in Claude Code's input (it sends Alt+Enter).
- Search with Ctrl+F. Change the font size with Ctrl+mouse wheel or
  Ctrl+= / Ctrl+-, and reset it with Ctrl+0.
- **Open in Windows Terminal**: opens a new PowerShell tab in your home folder
  in Windows Terminal. Sessions started there still appear on the dashboard.
  On Linux, **Open system terminal** opens `$TERMINAL` or the first known
  terminal emulator installed.
- **Open folder** opens a session's project folder in Explorer (the file
  manager on Linux). Next to it, **Open in terminal** opens the folder in a new
  app terminal tab and **Open in system terminal** in Windows Terminal (your
  terminal emulator on Linux).
- **Delete conversation** (a closed session's page) moves its transcript, with
  its subagent transcripts and tool results, to the Recycle Bin (Trash on
  Linux) after asking, and returns to History; it can be restored from there.
- **Right-click a History row** (or press the Menu key / Shift+F10 on it) for
  the same actions: Resume, Open folder, Open in terminal, Open in system
  terminal and Delete conversation.

<p align="center"><img src="docs/images/terminal-settings.png" alt="Settings: shell, butaglyph prompt and terminal appearance with a live preview" width="560"></p>

### Notifications and tray

- Desktop notifications (Windows toasts; the notification service on Linux)
  when a session starts waiting for approval, when
  a session finishes after working for at least 10 seconds, and (optional,
  off by default) when a subagent finishes. Each has its own switch in
  Settings.
- Threshold alerts, also in Settings:
  - **Context** (on, 85% by default): once when a session's context use
    reaches the chosen percent, and again only after it dropped below it
    (for example after a compaction).
  - **Quiet session** (off by default, 10 minutes): a session that shows
    "running" but has written nothing to its transcript and used no tokens
    (its subagents included) for the chosen time. Sessions running a shell
    command are not counted, since a long build or test run is quiet too.
  - **Daily budget** (off by default, $20): once a day, when today's
    estimated cost across all sessions reaches the limit. It is only as good
    as the built-in price table (see [Usage tips](#usage-tips)).
- All but the daily budget are per session: a session gets at most one
  notification every 15 seconds (one that comes sooner is shown when the 15
  seconds are up, if it still applies).
  While the app window is focused, there is no notification for the session
  shown in the detail view or in either visible pane of a split terminal.
- While the app is running, clicking one of its recent notifications opens
  that session's detail. Notifications left in the Action Center from before
  the app was restarted do not.
- A tray icon whose tooltip counts open and waiting sessions. It shows an
  attention dot while any session is waiting, and its menu lists up to 5
  waiting sessions.
- Closing the window can minimize it to the tray (on by default), so terminals
  and monitoring keep running.
- Only one copy runs at a time. Launching it again brings the existing window
  forward; on Windows, if that copy does not respond within 3 seconds, a
  message says so instead.

### Keyboard shortcuts

App shortcuts use chords that do not collide with PowerShell/PSReadLine or
Claude Code. Every other key goes to the terminal.

Keys are physical positions on a US layout: the letters work the same on any
keyboard layout (Cyrillic, Turkish F, ...), and `/` and `\` mean the keys at
those positions (on ISO keyboards the extra key next to left Shift also works
for `\`). The in-app shortcut help (Ctrl+Shift+/) shows the key your layout
has there, for example `.` and `,` on Turkish Q.

| Shortcut | Action |
|---|---|
| Ctrl+Shift+T | New terminal |
| Ctrl+Shift+W | Close the current terminal (asks first if needed) |
| Ctrl+Alt+1 … 9 | Switch to terminal 1 … 9 (the left Ctrl and Alt; AltGr still types its character, as in Windows Terminal) |
| Ctrl+Tab / Ctrl+Shift+Tab | Next / previous terminal |
| Ctrl+Shift+\\ | Toggle split view |
| Ctrl+Shift+D | Dashboard |
| Ctrl+Shift+H | History |
| Ctrl+Shift+F | Focus the search box of the current page |
| Ctrl+Shift+P | Command palette (actions, open sessions, terminals) |
| Ctrl+Shift+/ | Shortcut help |

Inside a terminal: Ctrl+C / Ctrl+V, Ctrl+Shift+C / Ctrl+Shift+V, Shift+Enter,
Ctrl+F and Ctrl+= / Ctrl+- / Ctrl+0 work as described above.

### Languages and themes

- 8 UI languages: Türkçe (default), Azərbaycan dili, English, Deutsch,
  Русский, Español, Français, 简体中文. The language changes instantly.
- 6 themes: Pano Dark (default), Obsidian Dark, Nord Frost, Classic Light,
  GitHub Light, Sepia. The embedded terminal has its own color schemes (see
  above).

## Privacy and security

These are guarantees of the code in this repository:

- **Read-only access to Claude Code's files.** AI C-Station reads
  `~/.claude` (or `CLAUDE_CONFIG_DIR` if it is set) and never writes there,
  except for one setting, Show Claude usage limits (below), and Delete
  conversation, which you start and confirm yourself: it moves a closed
  session's files to the Recycle Bin, never deletes them outright. It never
  opens `sessions/*.key` files.
- **The app makes no network requests.** It has no telemetry, no analytics, no
  auto-updater and no listening ports. The WebView2 runtime and Windows may
  make their own connections, outside the app's control. Programs you run in
  an embedded terminal, such as `claude` itself, use the network as they
  normally would.
- **Remote Control opens only on a click.** Only clicking a session's Remote
  Control mark opens `claude.ai/code/<session>`, in your system browser; the
  app itself still makes no network request.
- **No hooks; one setting, reversible.** It does not install Claude Code
  hooks. It changes one key of Claude Code's `settings.json`, `statusLine`,
  for **Show Claude usage limits**: once at the first start (the option is on
  by default) and when you turn the option on again. Turning it off restores
  the previous value. A `settings.json` that does not
  parse is never written. The status line bridge reads the status line JSON
  with a size cap, keeps only a few checked fields and never runs anything
  from it; the only command it runs is your own previous status line.
- **Locked-down UI.** A strict Content Security Policy allows no remote
  scripts, styles, fonts or connections. The UI talks to the Rust core only
  through Tauri IPC commands. Capabilities are narrowed to exactly the
  commands the UI uses, and the core validates every argument: session ids
  must be UUIDs, and folders and resume paths are resolved on the Rust side,
  never taken from the UI.
- **What it writes:**
  - In its own app data folder (`%APPDATA%\com.cafercan.sessionstation`,
    on Linux `~/.local/share/com.cafercan.sessionstation`): the history
    cache (`history-cache.json`), `settings.json`, a copy of the app icon
    used by notifications, the small startup scripts of the embedded shells,
    the butaglyph presets you pick and, while Show Claude usage limits is on,
    `claude-status.json` (the limits) and `statusline-bridge.json` (your
    previous status line).
  - On Windows, one registry key,
    `HKCU\Software\Classes\AppUserModelId\com.cafercan.sessionstation`, which
    Windows needs to show the app's notifications. The uninstaller does not
    remove it.
  - Your language, theme and terminal appearance choices are kept in the
    WebView's local storage.

> **Note:** AI C-Station relies on Claude Code's **undocumented** local file
> formats (session transcripts, `sessions/*.json`, subagent metadata). These
> can change with any Claude Code update. Unknown fields are skipped, but some
> information may be missing or wrong until AI C-Station is updated.

## Requirements

- Windows 10 or 11, x64
- Microsoft Edge WebView2 Runtime (preinstalled on Windows 11 and on current
  Windows 10 installs)
- Claude Code, installed and used on the same machine
- Optional: Windows Terminal, for "Open in Windows Terminal" and "Go to tab"

On Linux (x64): WebKitGTK 4.1, a notification service (any desktop has one)
and, for the tray icon, libayatana-appindicator.

## Installation

Download `AICStation-v*-windows-x64-setup.exe` from the
[Releases](../../releases) page and run it.

- The install is per user and needs no administrator rights.
- The installer is not code-signed yet, so Windows SmartScreen may warn you.
  Choose "More info", then "Run anyway".
- `LICENSE`, `THIRD_PARTY_NOTICES.md` and butaglyph (`buta.exe`) are
  installed next to the app.

On Linux (x64, glibc 2.34+: Ubuntu 22.04, Debian 12, Fedora 35 or newer;
rolling distros such as Arch and openSUSE Tumbleweed), download one of these
from the same page:

- `AICStation-v*-linux-amd64.deb` (Debian, Ubuntu):
  `sudo apt install ./AICStation-v*-linux-amd64.deb`
- `AICStation-v*-linux-x86_64.rpm` (Fedora, openSUSE):
  `sudo dnf install ./AICStation-v*-linux-x86_64.rpm`, or on openSUSE
  `sudo zypper install ./AICStation-v*-linux-x86_64.rpm`. Its dependencies
  are named by library, so both find them.
- `AICStation-v*-linux-x86_64.pkg.tar.zst` (Arch, Manjaro, EndeavourOS):
  `sudo pacman -U ./AICStation-v*-linux-x86_64.pkg.tar.zst`. The `PKGBUILD`
  it was built with is attached too (package `aicstation-bin`, for the AUR or
  `makepkg -si`). It ships butaglyph as `/usr/bin/buta`, so it replaces a
  separately installed `butaglyph` package.
- `AICStation-v*-linux-x86_64.AppImage` (any distro): make it executable
  (`chmod +x`) and run it.

`SHA256SUMS-linux.txt` and `SHA256SUMS-arch.txt` list their checksums. The .deb and .rpm also install
butaglyph as `/usr/bin/buta`, so the `buta` command works in any terminal.

## Usage tips

- Start Claude Code anywhere (Windows Terminal, an embedded terminal, VS
  Code). The dashboard picks sessions up on its own; there is nothing to
  configure.
- Check the notification switches in **Settings** (gear button at the bottom
  of the sidebar) and leave the app in the tray. It will then tell you when a
  session needs approval.
- Press Ctrl+Shift+P to jump to any session or terminal by name.
- Use **Resume** on the History page to continue a closed session in its own
  folder, inside an embedded terminal.
- Token counts are exact: they come straight from the transcripts. Dollar
  amounts are only an estimate from a price table built into the app, which
  can be out of date when prices change or a new model ships (models it does
  not know show tokens only). Your actual bill or plan usage may differ.

## Building from source

Prerequisites:

- Rust with the MSVC toolchain (`x86_64-pc-windows-msvc`; CI pins 1.99.1)
- Visual Studio 2022 Build Tools with the "Desktop development with C++"
  workload
- Node.js 22
- Inno Setup 6 (only for the installer)

```powershell
npm ci
npm --prefix ui ci

npm run tauri dev        # development mode with hot reload
npm run debug-preview    # fast debug build, no installer
npm run installer        # release build + Inno Setup installer in dist/ (needs Inno Setup 6)
```

On Linux, install Rust, Node.js 22 and the WebKitGTK development packages
(on Debian/Ubuntu: `libwebkit2gtk-4.1-dev libayatana-appindicator3-dev
librsvg2-dev libxdo-dev libssl-dev`), then:

```sh
npm ci && npm --prefix ui ci
npm run tauri dev        # development mode
npm run bundle:linux     # dist/AICStation-v<version>-linux-*: .deb, .rpm, AppImage
npm run bundle:arch      # then, on Arch: .pkg.tar.zst and PKGBUILD from that .deb
```

Tests and checks:

```powershell
cargo test --workspace
npm --prefix ui test
cargo clippy --workspace -- -D warnings
```

### Demo data

`scripts/demo-data.ps1` builds a fake Claude config dir (5 live sessions with
dummy processes, ~25 closed sessions, subagents and a workflow, all made up)
for screenshots and demos. It also creates folders under `C:\Demo`.

```powershell
.\scripts\demo-data.ps1                 # default dir: %TEMP%\aicstation-demo
$env:CLAUDE_CONFIG_DIR="$env:TEMP\aicstation-demo"; & .\target\debug\aicstation.exe   # or <your cargo target-dir>\debug
.\scripts\demo-data.ps1 -Stop           # kill the dummy processes, remove the demo dir and C:\Demo folders
```

Third-party notices are generated offline from `Cargo.lock`, the local cargo
registry and `ui/node_modules`:

```powershell
node scripts/gen-notices.mjs            # regenerate THIRD_PARTY_NOTICES.md (also: npm run notices)
node scripts/gen-notices.mjs --check    # verify it is up to date (CI runs this)
```

CI ([`.github/workflows/ci.yml`](.github/workflows/ci.yml)) runs the tests,
the notices check, `cargo audit`, `npm audit` and gitleaks on Windows, and
the tests and a release build on Linux.

## Project layout

| Path | Contents |
|---|---|
| `core/` | `station-core`: Rust library that locates and parses Claude Code's local files, tracks live sessions, builds the agent tree, and computes context usage and cost |
| `src-tauri/` | `aicstation`: the Tauri app with IPC commands, terminals (PTY), history index, notifications, tray and platform integration (Windows, Linux) |
| `ui/` | React + TypeScript front end (Vite), xterm.js terminals, i18n dictionaries, themes |
| `scripts/` | `gen-notices.mjs`, which generates the third-party notices; the Windows and Linux package builds |
| `packaging/arch/` | `PKGBUILD.in`, the Arch package recipe that `scripts/build-arch.sh` fills in |
| `assets/` | Logo source |

## Roadmap

- More polish across the UI and terminals
- Native-speaker review of the translations

## Contributing

Issues and pull requests are welcome. Please run the tests above before
opening a PR, and keep the privacy guarantees intact: no network access, no
writes under `~/.claude`, and every IPC argument treated as untrusted.

Translations are especially welcome. Turkish is the original language. The
other seven dictionaries in `ui/src/i18n/` (Azerbaijani, English, German,
Russian, Spanish, French, Chinese) were translated with AI help and would
benefit from review by native speakers.

## Security

Please report vulnerabilities privately as described in
[SECURITY.md](SECURITY.md). Do not open a public issue for them.

## License

[MIT](LICENSE). Third-party components and their licenses are listed in
[THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).

## Acknowledgements

AI C-Station is built on [Tauri], [xterm.js], [portable-pty] and [React],
along with the other open-source projects listed in the third-party notices.

[Tauri]: https://tauri.app
[xterm.js]: https://xtermjs.org
[portable-pty]: https://crates.io/crates/portable-pty
[React]: https://react.dev
[butaglyph]: https://github.com/Huseynteymurzade28/butaglyph

---

## Türkçe

**AI C-Station**, Claude Code oturumlarını, alt ajanlarını ve terminallerini
tek pencerede gösteren bir Windows ve Linux masaüstü uygulamasıdır. Resmî değildir;
Anthropic ile bağlantılı değildir ve Anthropic tarafından onaylanmamıştır.
Claude ve Claude Code, Anthropic'in ticari markalarıdır.

**Çok hafif, reklamsız.**

- **Küçük:** 4 MB kurulum dosyası, kurulunca yaklaşık 15 MB. Pencereyi
  sistemin WebView2'si çizer; uygulama kendi tarayıcı motorunu taşımaz.
- **Az bellek:** uygulamanın kendi süreci yaklaşık 16 MB RAM kullanır;
  penceresini çizen WebView2 süreçleriyle birlikte boştayken yaklaşık 200 MB
  (özel bellek, Windows 11'de v1.11.0 ile ölçüldü).
- **Reklam yok, hesap yok, telemetri yok:** uygulama hiçbir ağ isteği yapmaz.
  Ücretsiz ve açık kaynaktır (MIT lisansı).

- **Canlı pano:** her oturum için durum (çalışıyor, hazır, onay bekliyor,
  kapandı), alt ajan halkası, bağlam yüzdesi ve token kullanımı (tahmini maliyet ikincil), git
  branch rozeti; arama (branch dahil) ve durum filtresi.
- **Oturum ayrıntısı:** alt ajan ağacı, son tool çağrıları, oturumun ve alt
  ajanlarının değiştirdiği dosyalar, "Sekmeye git"
  (gömülü terminal ya da Windows Terminal sekmesi), kapanmış oturumu sürdürme;
  "Klasörü aç", "Terminalde aç" (uygulamada yeni terminal sekmesi), "Dış
  terminalde aç" (Windows Terminal) ve kapanmış oturumda "Sohbeti sil" (onay
  sorulur; dosyalar Geri Dönüşüm Kutusu'na taşınır, oradan geri alınabilir).
- **Konuşma sekmesi:** oturumun konuşması transkriptten okunur (Terminal |
  Konuşma | Bilgi); Claude'un gösterdiği görseller küçük resim olarak görünür
  ve açılır pencerede büyür; orada Ctrl+fare tekerleği (ya da +, - ve 0)
  imlecin olduğu yeri 8 kata kadar yakınlaştırır, uzaklaştırır; yakınlaşmış
  resim sürüklenerek kaydırılır. Yalnızca geçerli dal gösterilir (geri sarma ile
  terk edilenler gizli); `/compact` öncesi geçmiş "Konuşma sıkıştırıldı"
  ayracıyla kalır. Claude'un düşünmesi, Claude Code metnini sakladıysa,
  "∴ Düşündü" satırının altında açık görünür, satıra tıklayınca gizlenir. Her
  turun sonunda ne kadar sürdüğü ve ne zaman bittiği yazar (`✻ 5 dk çalıştı ·
  16:31`); yukarı kaydırılmışken yuvarlak ↓ düğmesi en yeni mesaja iner. Boş
  mesaj kutusunda ↑ önceki gönderilen mesajları getirir (↓ yenilere döner);
  gönderilmemiş metin sekme değiştirince kutuda kalır. Uygulama
  terminalinde çalışan oturuma mesaj kutusundan
  metin gönderilir (Enter gönderir, Shift+Enter yeni satır; Claude onay
  beklerken kapalı; Claude çalışırken ya da arka planda komut çalışırken
  mesaj kuyruğa girer); uygulama dışındaki oturumda "Uygulamaya taşı" / "Sekmeye
  git", kapanmışta "Devam et" görünür. Konuşmada metin seçip sağ tıklayınca
  "Alıntıla" onu mesaj kutusuna `> ...` alıntısı olarak ekler, altına cevap
  yazılır; "Kopyala" panoya kopyalar. Mesaj kutusunun üstündeki durum satırı
  oturumun ne yaptığını gösterir: uygulama terminalinde Claude'un kendi
  spinner'ı ve mod satırı ekrandaki gibi, değilse durum, süre, turun
  tokenları, mod ve arka plan komutları; kuyruktaki mesajlar ve çalışan
  ajanlar da sayılır. Mesaj kutusuna `/` yazınca Claude Code'un yerleşik
  komutları ve oturumun skill'leri (bu bilgisayardakiler, eklentiler dahil)
  listelenir; ↑/↓ seçer, Enter çalıştırır, Tab argüman için ada yazar, Esc
  kapatır; terminalde seçici açan komutlar Terminal sekmesine geçer. `@` yazınca
  oturum klasörünün dosya ve klasörleri listelenir (git deposunda git'in
  izlediği ve yok sayılmayan dosyalar); yazdıkça daralır, ↑/↓ seçer, Tab ya
  da Enter yolu yazar (boşluklu yol Claude Code'daki gibi tırnak içinde),
  klasör seçilince içi listelenir, Esc kapatır. Gönderilen mesajın eklediği
  dosyalar mesajın altında görünür. Mesaj kutusuna resim yapıştırınca
  (Ctrl+V, Ctrl+Shift+V) ya da Alt+V'ye basınca resim terminaldeki gibi
  Claude'un girişine eklenir; her resim kutunun üstünde küçük önizlemeli bir
  kart olarak `[Image #n]` ile görünür, köşesindeki × yalnız o resmi kaldırır;
  sonraki mesajla (boş da olsa) gider. Sohbetin yazı boyutu Ayarlar → Sohbet görünümü'nden değişir (10–24 px). Remote
  Control açık canlı oturumlarda
  kart ve sekme satırında küçük bir işaret, tıklayınca claude.ai'de açar.
- **Geçmiş:** önbellekli dizin, kullanım grafikleri (token, tahmini $; 7/30/90 gün, projeler,
  modeller; çalışan oturumlar dahil), canlı ve geçmiş oturumlarda içerikte
  arama (50 sonuç, 8 sn, 2 GiB ya da iptalde durur), "Devam et" ile
  `claude --resume`. Satıra sağ tıklayınca (ya da Menü tuşu / Shift+F10) aynı
  işlemler: Devam et, Klasörü aç, Terminalde aç, Dış terminalde aç, Sohbeti sil.
- **Gömülü terminal:** gerçek kabuk (Windows'ta PowerShell, Linux'ta `$SHELL`;
  ayarlardan bash, zsh, fish, pwsh...), WebGL ile çizim, 18 renk şeması,
  yazı tipi ve imleç ayarları (canlı önizlemeli), isteğe bağlı [butaglyph]
  prompt'u (kurulumla birlikte gelir), bölünmüş görünüm, kopyala/yapıştır, arama, "Windows Terminal'de
  aç" (Linux'ta "Sistem terminalinde aç"). Claude Code çalışan terminalin
  altında tek satırlık Claude çubuğu: model ve efor, klasör ve branch (`*`:
  kaydedilmemiş değişiklik), bağlam, token ve tahmini maliyet; "Claude
  kullanım limitlerini göster" (varsayılan açık) ile 5 saatlik ve haftalık
  limitler (sıfırlanma süresiyle), efor ve eklenen/silinen satırlar.
- **Bildirimler ve tepsi:** onay bekleyen ve biten oturumlar için Windows
  bildirimi (pencere odaktayken ayrıntıda ya da bölünmüş görünümün iki
  bölmesinde görünen oturum için bildirim yok; bildirime tıklamak uygulama
  çalışırken son bildirimlerde oturumu açar); eşik uyarıları: bağlam belirli
  bir orana ulaşınca, çalışan bir oturum belirli bir süre hiç ilerlemeyince
  ve günün tahmini maliyeti bir sınıra ulaşınca; tepsi simgesi, tek kopya çalışma.
- **Klavye kısayolları** (fiziksel tuş konumları; her klavye düzeninde
  çalışır), 8 arayüz dili ve 6 tema.

**Gizlilik:** `~/.claude` yalnızca okunur (`sessions/*.key` hiç açılmaz); tek
istisnalar "Claude kullanım limitlerini göster" ayarı ve sizin başlatıp
onayladığınız "Sohbeti sil" (dosyalar silinmez, Geri Dönüşüm Kutusu'na taşınır).
Uygulamanın kendisi ağ isteği yapmaz; telemetri ve otomatik güncelleme yoktur.
Yalnızca bir oturumun Remote Control işaretine tıklayınca `claude.ai/code/<oturum>`
sistem tarayıcısında açılır; uygulama yine kendisi istek yapmaz.
Hook kurmaz. Claude Code ayarlarından yalnızca `statusLine`'ı, "Claude
kullanım limitlerini göster" için değiştirir (ilk açılışta bir kez, varsayılan
açık); kendi status line'ın çalışmaya devam eder, kapatınca ya da uygulama
kaldırılınca önceki ayar geri gelir. Yalnızca kendi uygulama veri
klasörüne (geçmiş önbelleği, ayarlar) ve bildirimler için bir HKCU kayıt
anahtarına yazar. Claude Code'un belgelenmemiş dosya biçimlerine dayanır; bu
biçimler değişebilir.

**Kurulum:** [Releases](../../releases) sayfasından
`AICStation-v*-windows-x64-setup.exe` dosyasını indirip çalıştırın. Kurulum
kullanıcı bazlıdır, yönetici yetkisi gerekmez; kurulum dosyası henüz imzalı
değildir. Gereksinimler: Windows 10/11 x64,
WebView2, Claude Code. Linux (x64, glibc 2.34+) için aynı sayfada `.deb`
(Debian, Ubuntu), `.rpm` (Fedora, openSUSE), `.pkg.tar.zst` (Arch:
`sudo pacman -U ./AICStation-v*-linux-x86_64.pkg.tar.zst`) ve AppImage paketleri var.

Kaynaktan derleme, testler ve katkı için yukarıdaki İngilizce bölümlere
bakın. Lisans: [MIT](LICENSE).
