# teams-cli

Microsoft Teams from your terminal—human-first and agent-first.

`teams-cli` is a Rust CLI and TUI for everyday Microsoft Teams work through supported Microsoft Graph APIs, with an optional experimental desktop backend that reads chats from, and can send chat messages through, a running Teams client on macOS, Windows or WSL. A dedicated browser client also provides an experimental route on native Linux; see [browser setup](#dedicated-browser-client-experimental). It is designed as two equally first-class experiences over one typed core: a fast, calm terminal interface for people and a deterministic, introspectable command contract for agents. The default Graph backend signs in as you with delegated OAuth and protects refresh credentials in your operating system's credential store. Output is readable text on a TTY and structured JSON when piped.

For humans, no arguments open guided onboarding on first use and the TUI afterward. For agents, no command ever waits for an undeclared prompt: `teams schema` works offline, collection sizes are caller-bounded, writes declare their effects, errors have stable kinds and exit codes, and stdout contains data only.

## Install

### Homebrew

```sh
brew install rvben/tap/teams-cli
```

Homebrew installs native binaries on macOS and builds from source on Linux.

### Other installation methods

```console
pipx install teams-cli
# or
cargo install teams-cli --locked
# or run from PyPI without installing
uvx teams-cli --help
```

The PyPI distribution provides both `teams` and `teams-cli` as executable names.

To work from source:

```console
cargo install --path .
# or build a local wheel
maturin build
```

Development checks (`make check` or `cargo test --all-targets`) also need Python 3
and Node.js 20 or newer for release-smoke and synthetic desktop-script fixtures.

## Explore before configuring Microsoft 365

```console
teams tui --demo
teams tui --demo --snapshot
teams capabilities
teams schema --command "messages send"
```

## Onboarding

Run `teams` in a terminal on first use, or start explicitly:

```console
teams init
```

Choose **Work or school** or **Personal**, choose whether to enable sending, and
follow sign-in. Setup checks this machine first and gives unavailable connections
no selectable number, with an explanation of what they need. It chooses a separate
browser port and opens your inbox once chats are readable. After that, just run:

```console
teams
```

On macOS, Linux and WSL2, work/school setup prefers a dedicated browser; personal
setup prefers on-demand chats in the CLI and live chats in Teams Companion. Missing display support, missing executables,
invalid browser overrides and unavailable matching downloads are checked before
selection. Personal can use a full browser or Teams Desktop when lightweight mode
is unavailable. Work/school can use Teams Desktop or Microsoft Graph when needed.
When no lightweight runtime is installed, these checks query public Chrome for
Testing version metadata at `googlechromelabs.github.io`; no browser download or
Teams sign-in happens before consent.
On a Linux terminal without a display, Graph uses device-code sign-in on another device.
You explicitly approve reopening a dedicated browser
when you start the inbox. The saved sign-in is reused, and expired work/school
sign-in offers to reopen the sign-in window. Some organisations require keeping
the browser visible; minimise it instead of closing it. WSL2 needs WSLg for sign-in.
On native Windows, browser options are unavailable; use Teams Desktop or run inside
WSL2 for browser mode.

Guided setup for Graph, native Teams and regular browser profiles verifies a chat read before saving. On-demand and live profiles are saved before their dedicated first sign-in. If sending was requested, desktop/browser setup also probes the
send interface without sending a message. If that fails, you can explicitly continue
read-only; setup never silently downgrades your choice. A successful probe establishes
that the interface is available, while delivery and organisation policies are checked
when you actually send. Teams build compatibility and sign-in still need live validation.

Running setup again asks whether to connect another account or update an existing
connection. Updates preserve Graph application/tenant settings and previously granted
channel-history access. Failed Graph verification preserves the previous credential;
if saving settings fails, the credential change is rolled back. Browser setup can resume
an unfinished sign-in on the same port, or start a separate account without touching it.
Recovery errors include the exact command to close that browser.
You can forget an unfinished setup after confirmation; its browser data and saved
sign-in remain on disk, and the old browser's close command is shown. Reusing that
forgotten browser data requires explicit setup with its original `--desktop-port`.
Setup offers unfinished connections under other names when you connect another account.

Cold work-browser startup opens the inbox once chats are readable and checks sign-in
renewal in the background. A sign-out pauses sending and offers sign-in in the inbox.
Other startup-check failures keep chats readable and pause sending until you reopen
the inbox to check again. Drafts stay in memory through the sign-in detour.
Guided Graph setup disables conflicting token or permission environment overrides;
explicit flags keep their automation behavior.

**Other connection options** keeps Microsoft Graph and the running Teams Desktop
available. Microsoft Graph includes a maintained Entra public-client registration,
so normal API setup needs no app registration or copied client ID.

Scripts and explicit connection flags keep their existing behaviour. For example:

```console
teams init --backend graph
# Or configure an automatically reopened work browser explicitly:
teams init --profile work --backend desktop --desktop-client browser \
  --desktop-account work-school --desktop-port 9224 --auto-start
```

Browser profiles default to read-only; add `--allow-send` to enable sending.
Regular browser profiles can opt into automatic startup. On-demand profiles open Teams for an explicit read or reply. See [on-demand and live browser chats](#on-demand-and-live-browser-chats).

For Microsoft Graph profiles, browser PKCE is the default when a local browser is available. The browser talks directly to Microsoft, and the CLI never receives or stores your password. Normal Graph sign-in requests these delegated scopes:

```text
openid profile offline_access User.Read User.ReadBasic.All
Team.ReadBasic.All Channel.ReadBasic.All Chat.Read Chat.Create ChatMessage.Send
ChannelMessage.Send
```

## Terminal interface

`teams` (or `teams tui`) opens a keyboard-first chat reader: recent chats on the
left with unread markers, last-message previews and times, and the selected
conversation on the right, grouped by day and sender. Reads run in the
background and are cached per chat, so moving through the list never blocks, and
chats refresh on their own without losing your place: on the desktop backend the open
chat every 3 seconds and the list every 15, on Graph every 15 seconds and every minute. The header always shows the profile and account,
whether it can send (`✎ can send` or `read-only`), a status dot (`● live`, or
`● stale since` the last good read while refreshes fail), and your chat and unread
counts. Narrow terminals show one
pane at a time, and `NO_COLOR` is respected. A `▶` heading marks the focused pane
even without color.

| Key | Action |
| --- | --- |
| `↑`/`↓`, `j`/`k` | Move through chats or search results, or select whole message entries in the open conversation |
| `enter`, `→` / `esc`, `←` | Open a chat / return to the list |
| `tab` | Switch between the list and the conversation |
| `pgup`/`pgdn`, `g`/`G` | Page, or jump to the oldest/newest message |
| `o` | Load older messages in the open chat |
| `/` | Filter chats by name or last message |
| `s` | Search all chat messages with live results; `tab` switches between query and results focus, `j`/`k` insert text in the query or navigate results, other text or backspace in results returns to query editing, and `enter` searches immediately or opens the exact matching message |
| `c` | Write a message in the open chat (`enter` to send, `ctrl-j` or `alt-enter` for a new line, `esc` or `ctrl-c` to close and keep the draft) |
| `R` | Quote a message: `j`/`k` select older/newer messages, `enter` opens the reply composer, `esc` cancels |
| `ctrl-r` | Remove the quote target while editing, keeping the draft text |
| `ctrl-w`, `alt-backspace` | Delete the previous word and adjacent whitespace on the current composer line |
| `ctrl-u`, `ctrl-k` | Delete from the cursor to the start/end of the current composer line |
| `ctrl-x` | Ask for confirmation, then discard the draft and its reply target and close the composer; any other key cancels |
| `r` | Refresh now |
| `?` | Show every key; in help, `j`/`k` or arrows scroll, `pgup`/`pgdn` page, `g`/`G` or `home`/`end` jump, and `esc`, `?`, `q` or `enter` closes |
| `q`, `ctrl-c` outside the composer | Quit immediately with no unsent work; otherwise ask for confirmation (`y` quits, any other key cancels) |

Within a conversation, `j`/`k` and the arrow keys move by whole message entries and reveal each entry without splitting it across navigation steps. `pgup`/`pgdn` and the mouse wheel remain line-oriented reading controls and do not change the current entry.

The mouse works too: the wheel scrolls whichever pane is under the pointer (older
messages load when you scroll past the top of a chat), and a click opens a chat or
focuses the conversation. Because the reader captures the mouse, hold `shift` while
dragging to select text in most terminals.

The TUI works with both the Graph and desktop backends. It sends only on a profile
that allows writes (Graph without `read_only`, or desktop created with `--allow-send`),
and pressing `enter` sends directly; writability is checked again before every send.
Use `ctrl-j` or `alt-enter` for a new line. Multiline pastes stay in the draft until
you press `enter` (in terminals supporting bracketed paste). Unicode emoji and ASCII
emoticons are preserved, and cursor movement, deletion, wrapping and previews keep
compound emoji graphemes intact. When more than five visual rows are present, moving
the cursor scrolls the composer implicitly and `↑ N more` / `↓ N more` show how many
rows are hidden. `R` selects any loaded message, including a non-latest
one, for a native quoted reply; moving past the oldest loaded message requests older
history. The target is shown in the composer and stays with the draft through closing,
reauthentication and uncertain sends. `ctrl-r` removes only the quote target.

Like `messages send`, a send is never retried: if it fails, the draft and any reply
target are kept, the chat reloads so you can see whether it arrived, and nothing is
resent until you explicitly confirm it. Graph quoted replies do not have a client
correlation ID, so inspect the conversation before resending an uncertain result.
Desktop delivery checks match both the original client ID and quote target. Drafts live
in memory only. Quitting with a nonblank draft, reply target, or pending send first
shows how many chats are affected and warns that those memory-only drafts will be lost;
`y` confirms and `esc`, `n`, or any other ordinary key cancels. Pending sends are never
automatically retried or resolved by quitting.

The TUI is also the recovery path: an unconfigured profile, missing credential,
expired refresh session, or Microsoft `401` opens a focused connection screen.
Press `Enter` or `a` to restore the normal terminal, complete Microsoft sign-in,
and return directly to the inbox; `q` exits without changing anything.

Reading channel history is intentionally separate because `ChannelMessage.Read.All` requires administrator consent. Request it only when needed:

```console
teams auth login --channel-history
```

The CLI surfaces missing consent as a stable `permission_denied` error instead of silently reaching for undocumented Teams APIs. Tenant policy can still require an administrator to approve otherwise user-consentable permissions.

Headless setup is explicit and never prompts:

```console
teams init --no-login
teams auth login --device-code
teams whoami --output json
```

Organizations that prefer their own Entra registration can override the bundled application:

```console
teams init --client-id "$TEAMS_CLIENT_ID" --tenant organizations --no-login
```

The custom app must be a public client with `http://localhost` registered for browser login, public-client flows enabled for device-code login, and the baseline delegated permissions listed above.

For short-lived automation, `TEAMS_ACCESS_TOKEN` overrides the stored credential. Refresh credentials are never written to the config file.

Under WSL, Graph credentials use Windows DPAPI encryption for the current Windows
user through `powershell.exe`; no D-Bus or Linux Secret Service is required. Windows
executable interop must be enabled. Encrypted files live under
`%LOCALAPPDATA%\teams-cli\credentials` and are shared by WSL distributions using
the same Windows account and profile name. Existing WSL Secret Service sign-ins
require `teams auth login` again after upgrading; their old entries are not migrated
or removed. Native Linux uses Secret Service by default.

### Using pass for Graph credentials

On Linux, WSL and macOS, interactive Graph setup offers `pass` when it is installed
and the selected password store has a readable `.gpg-id`. The OS store is recommended
when available; if it is unavailable, setup recommends the configured pass store.
Existing profiles keep their saved credential store without prompting again.

To select it explicitly, initialize your GPG password store first, then run:

```console
pass init GPG_KEY_ID
teams --profile work-pass init --credential-store pass --device-code
# To use a different existing store:
teams --profile other-work init --credential-store pass --pass-store-dir /path/to/password-store --device-code
```

Before opening Microsoft sign-in for a new pass credential, the CLI checks encryption
and decryption using synthetic data in a private temporary store. The check leaves
no probe entries or Git commits in your password store. GPG may ask you to unlock
your key; configure `gpg-agent` and a suitable pinentry for your terminal or desktop.
Terminal pinentry may need `export GPG_TTY="$(tty)"`. Helper operations time out after
60 seconds if unlocking or another operation stalls.

Tokens are passed to `pass` through stdin, and stored under
`teams-cli/<SHA-256 of profile name>`. The CLI saves `credential_store = "pass"` and
the absolute `pass_store_dir` in the profile. Changing `PASSWORD_STORE_DIR` later
will not redirect that profile's credentials. Sign-in, refresh, status and logout
use the same saved store; failures report the store or GPG problem without falling
back to another backend. Failed replacements restore the previous encrypted file.
As usual, pass manages its own local Git history if enabled; logout removes the
current entry, while older encrypted versions may remain in that history.

Use a new profile name to change credential stores or pass directories. After
verifying the new connection, sign out the old profile if you no longer need it.
`--no-login` validates the pass installation and recipient configuration without
unlocking a key or running the encryption/decryption check.

## Everyday commands

```console
teams list
teams channels list TEAM_ID
teams chats list --limit 25
teams people search "Alex" --limit 20
teams chats create --recipient PERSON_ID --yes  # no message is sent
teams messages list --chat CHAT_ID
teams messages search "release" --limit 25
teams messages recordings --chat CHAT_ID  # recording and transcript links posted in a meeting chat
teams auth login --channel-history  # once, with administrator approval
teams messages list --team TEAM_ID --channel CHANNEL_ID
teams messages send --chat CHAT_ID --body "On it."
teams messages send --chat CHAT_ID --reply-to MESSAGE_ID --body "On it 🙂 <3"
printf 'Status update' | teams messages send --chat CHAT_ID --body -
teams auth status
teams auth status --offline
teams profile list
teams profile use work
teams profile remove old --yes
teams config show
teams config path
teams doctor --offline
```

Chat, message, team and channel collections expose `--limit` and `--fields`; Graph-native collections use `--cursor`, while joined teams and channels use `--offset` because those endpoints do not accept `$top`. With a terminal they render concise text; when stdout is piped they emit JSON envelopes with continuation metadata and `truncated`.

`messages search` finds literal plain text in chat messages, not people or channel messages. Graph performs the search through Microsoft Search with the existing `Chat.Read` scope and returns at most 25 results per page. Cache-backed desktop profiles search only the selected account's synchronized local Teams cache, with bounded scans; a `partial` result means the scan limit was reached and no continuation is available. On-demand and dedicated rendered-row profiles do not support global search. In the TUI, `s` opens the same search, and selecting a result opens the exact matching message, loading older history when needed. Closing and reopening search preserves its query, results, selection and scroll position.

`messages send --reply-to MESSAGE_ID` creates a single-message quoted reply in a chat, not a channel-thread reply. Graph validates the target and uses `replyWithQuote` with the existing `ChatMessage.Send` scope. Cache-backed desktop profiles validate the account, chat and target before one native Teams mutation and require quote identity in the receipt. On-demand and dedicated rendered-row browser profiles reject quoted replies before prompting, reading stdin or opening a browser. Unicode emoji and ASCII emoticons are sent literally; `<3` is escaped as text, not markup.

To message someone for the first time, use `people search` to find their verified
identity in the active profile. Search accepts a name or email prefix of 2–256
characters and returns at most 50 people; refine the query if `truncated` is true.
Pass the exact returned ID to `chats create`, then pass the resulting chat ID to
`messages send`. Creating a conversation reuses an existing one-to-one chat when
available and sends no message. It requires a writable profile and confirmation
(`--yes` for automation). Recipient IDs belong to their selected account/backend.
If creation is unconfirmed, inspect your chats before trying again.

`messages recordings` reads one page of a meeting chat's messages and lists each
recording found there with its sharing link, and on a desktop profile that reads
the Teams cache also its transcript content URL. A Graph profile returns the
recording link only, because Graph does not expose the transcript. A dedicated
browser profile reads rendered rows, which carry neither link, so the command
returns `unsupported` there. Nothing is downloaded: pass `transcript_url` or
`recording_url` to a SharePoint client such as
`sharepoint files download "$URL" --path -`. For a transcript, add
`--format json` to get speaker names; the default WebVTT has none. Use
`--cursor` to look further back, or `--pages N` (up to 20) to read several
pages in one call, with `--stop-after COUNT` to stop at the first page that
brings the total to that many recordings. The output counts the recording
messages it skipped: `skipped.without_link` for a recording still being
processed or failed, and `skipped.unreadable` for a message that holds a URL
but no link where this version reads one, so a recording may be missing. When
a later page fails with throttling or a service or transport error, the
recordings found so far are still returned, with the failure under
`interrupted` and a `next_cursor` that resumes at the failed page. Any other
failure, such as an expired sign-in, is an error.

Graph recipient search needs delegated `User.ReadBasic.All` consent. Existing
sign-ins can keep reading chats; run `teams auth login` again to enable directory
search. Your organization may restrict consent, directory guest access, external
recipients or chat creation. Personal accounts use the desktop backend.

Profiles can block every remote write while keeping reads, sign-in, diagnostics, and the TUI available:

```console
teams init --no-login --read-only
# or for one invocation/environment
TEAMS_READ_ONLY=true teams messages send --chat CHAT_ID --body "Blocked"
```

Like the other tools in the suite, the config file is selected with `--profile`, overridden by `TEAMS_*` environment variables, and inspectable without exposing credentials through `teams config show` and `teams config path`.

## Experimental desktop backend

Use a desktop profile to inspect an existing Teams debugging endpoint on macOS,
Windows, or WSL, and to read chats (and, if you opt in, send chat messages) on
all three platforms with a signed-in personal Microsoft account or a work/school account:

```console
teams init --profile local --backend desktop --read-only --no-login
teams --profile local doctor --offline
teams --profile local doctor
teams --profile local auth status
# Match a separately enabled endpoint on another port:
teams init --profile local --backend desktop --desktop-port 19222 --no-login
# If Teams exposes personal and work/school pages, choose the intended surface:
teams init --profile local --backend desktop --desktop-port 19222 --desktop-account personal --no-login
# macOS/Windows/WSL: read chats and chat messages
teams --profile local chats list --limit 20
teams --profile local messages list --chat '19:...@thread.v2'
# macOS/Windows/WSL: opt in to sending plain-text chat messages and quoted replies
teams init --profile local --backend desktop --desktop-port 19222 --desktop-account personal --allow-send --no-login
teams --profile local messages send --chat '19:...@thread.v2' --body 'On my way'
teams --profile local messages send --chat '19:...@thread.v2' --reply-to MESSAGE_ID --body 'On my way 🙂'
```

Personal-account read, send and readback have been tested with released binaries
on Apple Silicon macOS, native Windows and WSL2. Work/school read, send and
readback have also been reported working by a WSL2 user; macOS work/school cache
reads were tested separately. See the [release validation scope](docs/releases.md#desktop-validation-scope)
for coverage and remaining limits.

On macOS, Windows and WSL, `chats list` and `messages list --chat` read from the running
Teams client's local cache: the backend evaluates one fixed, read-only script in the
Teams page and returns projected fields (ids, topics, members, last-message previews,
read state, timestamps, senders, bodies), never tokens or raw records. Member and sender
names come from the matching account's cached profiles. The signed-in user's identity
is resolved from that same cache; if a personal profile is missing or conflicting,
the viewer stays unknown rather than guessing. Personal and legacy Skype user ids
retain their `8:live:` or `8:` prefixes. Pages use the same shape and opaque `--cursor` as Graph
and add `"source": "desktop_cache"`. The cache only holds what Teams has synced, so
older history in a chat you never scrolled back through can be missing. Use the chat
ids returned by `chats list`; personal chats are accessed through the desktop backend.
The chat with yourself is listed too, with the id `48:notes`, so
you can try sending there first.

Desktop chat results may also include optional `avatarData` raster data URIs on
members and one-to-one chats. Photos come only from image resources already loaded
by that account's Teams page; the CLI never fetches a photo URL. Missing, stale,
ambiguous, or unsupported photos leave the fields absent, so clients should show
initials as a fallback. Reads allow at most 16 photos, 256 KiB per photo, 1 MiB of
avatar data in total, and a one-second budget. A photo failure never fails a chat
read. Personal photo reads have been checked on macOS; work/school and other
platforms still need photo-specific runtime validation.

Desktop profiles are read-only unless created with `init --allow-send`;
`TEAMS_READ_ONLY=true` still blocks sending, but `TEAMS_READ_ONLY=false` cannot unlock a
desktop profile. With the opt-in, `messages send --chat` sends one plain-text message,
and `--reply-to` sends a native quoted reply, through the running Teams window, the same
way its Send button does: Teams performs the
request with its own sign-in, and nothing is shown or clicked in its window. Each send
asks for confirmation on a terminal and requires `--yes` otherwise. The listener is
verified again and a fresh connection to the Teams main window is used for every send,
and a send is never retried: if Teams does not answer, the command reports that the
message may still be delivered (error kind `unconfirmed`, exit code 8), so check the chat
before sending again. Teams queues
the message like any other, so a send made just before Teams closes goes out when Teams
next starts. The result has the Graph send shape plus `"source": "desktop"`,
`clientMessageId`, Teams' own `status` and a normalized `delivery_state`:
`submitted`, `queued`, `delivered`, `failed` or `unknown`. Quoted replies also carry
`quotedMessageId`; the TUI accepts a delivery check only when both the original client
ID and intended quote target match. A successful submission is not proof of delivery.
`doctor` checks that the send path is still recognised
without sending anything. On a read-only profile the `desktop_send` check never fails;
its detail says whether the send interface is recognised, so you know before re-running
`init` with `--allow-send`.

An uncertain desktop send also returns `chatId` and `clientMessageId` in its JSON
error. Check the exact ID with:

```sh
teams --profile local messages status --chat CHAT_ID --client-message-id CLIENT_MESSAGE_ID
```

This checks the newest 50 cached messages and returns metadata only. Missing cache
records remain `unknown`, not failed or safe to retry. The ID is a correlation ID,
not an idempotency key. In the TUI, a possibly-sent draft blocks ordinary Enter and
paste; `r` checks delivery, `s` offers an explicit second-copy confirmation, and
`esc` keeps the draft and uncertainty together in memory. Reopening it does not
unlock ordinary sending. Queued results are labelled queued rather than sent.

Desktop supports people search and one-to-one chat creation through the selected
Teams client's own session. Creation requires a profile with `--allow-send` and
sends no message. Teams, channels, identity commands, subscriptions, channel replies,
mentions, attachments and edits return `unsupported` on desktop. On-demand and dedicated
rendered-row profiles also reject quoted replies. The TUI
reads chats from the same cache and sends through the same path as `messages send`.
Existing profiles without a backend field
continue to use Graph; Graph remains the default for `init`.

Use a managed debugging session on macOS, Windows or WSL:

```sh
teams --profile local desktop connect
teams --profile local desktop status
teams --profile local desktop disconnect
```

Connect and disconnect ask before restarting Teams because a restart ends active
calls; pass `--yes` for a scripted restart. `--port` overrides the selected profile's
port. An existing verified endpoint is inspected without being adopted; disconnect
only restarts recorded Teams processes that still own the debugging listener.
Added auxiliary processes are left alone. If Teams was
restarted independently, quit and relaunch it normally, then disconnect again to
clear the old record. No command automatically restarts Teams on exit.

Debugging flags apply only to the managed Teams launch; other apps and the user
environment are left unchanged. On Windows/WSL, Teams starts through its
`ms-teams.exe` app execution alias, which must be enabled (Settings > Apps >
Advanced app settings > App execution aliases). Connect refuses a user-wide
`WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS` that already has debugging flags: such a
setting opens the port in every WebView2 app, for example Outlook, and the
listener is then refused because Teams does not own it. Errors name those apps.
`teams desktop clear-flags` removes only the debugging flags from that setting
after confirmation (`--yes` when scripted); quit and reopen the named apps
afterwards. The TUI offers the same cleanup.
Windows and WSL share a recovery record and lock. WSL finds PowerShell in its normal
Windows system directory even when Windows PATH entries are disabled; Windows
executable interop must still be enabled.

If setup is interrupted, run `teams --profile local desktop recover`. It clears the
interrupted record (and restores settings left by older versions) without restarting Teams or requiring the Windows helper; it does
not claim ownership of an unrecorded Teams process. Use `desktop status` to inspect
the endpoint and saved session. Recovery cannot close an already-running debugging
endpoint: quit Teams and relaunch it normally if its ownership was not recorded.

While the port is open, any program running as you can read chats and send as you.
The WSL TUI offers the same managed connect after explicit restart confirmation.
`teams init --backend desktop` sets the connection up end to end. When no endpoint
listens it runs the same managed connect after the same restart confirmation (`--yes`
when scripted), then reads one chat page. It saves the profile only when that read
succeeds, so `session_verified: true` means reads work, and a declined restart or a
failed read leaves Teams and any existing profile of that name untouched. If the read
fails after a restart, the error says the debugging port is still open and how to close
it. `init --no-login` saves configuration without contacting Teams. `doctor` prints the
managed opening and closing commands when no endpoint is found; it does not launch
Teams or verify sign-in. A normal Teams launch
usually has no endpoint, which `doctor` reports as `no_listener`.

macOS checks listener binding and installed Teams process ancestry before accessing
loopback metadata or the Teams page. On Windows, `teams.exe` checks the listener itself through the
Windows APIs: every listener on the port must be loopback-only and descend from an
`ms-teams.exe` that belongs to the installed MSTeams package and runs as the invoking
Windows user. Under WSL, the Linux CLI starts the Windows build as a helper
(`teams.exe desktop-helper`) and keeps it running for the session, talking JSON over
its stdin and stdout, so NAT mode needs no networking changes. Diagnostics are
limited to `GET /json/version` and `GET /json/list`, and their results omit titles,
full URLs, target IDs, WebSocket URLs and private origins. Chat reads then attach to
the first Teams-origin page over the same verified loopback port and keep that
connection open; if it drops, the listener is verified again before the next read.
Related cache databases are selected for the same account. If a window exposes
several conversation-account caches, reads and sends refuse with a desktop error;
selecting among those accounts is not supported yet. `--desktop-account auto` is
the default and refuses an endpoint exposing both personal and work/school pages.
Set `--desktop-account personal` or `--desktop-account work-school` when creating
the profile to select that surface explicitly. The choice applies to reads, sends
and `doctor`'s send check, and never falls back to the other surface. Multiple
cached accounts within the selected surface remain unsupported.

On first use under WSL, the helper is downloaded from the matching GitHub release,
checked against the release's `SHA256SUMS`, and cached in
`~/.cache/teams-cli/windows-helper/<version>/`. `doctor --offline` reports whether
it is installed without downloading it. Online probes install a compatible release
helper when needed. Set `TEAMS_DESKTOP_HELPER` to use another
`teams.exe` speaking protocol 3 (including account selection), or run `make windows-helper` (needs
[cargo-xwin](https://github.com/rust-cross/cargo-xwin)) to build one for a
development checkout. If the download is blocked, fetch the
`x86_64-pc-windows-msvc` archive from the release page, unpack `teams.exe` and point
`TEAMS_DESKTOP_HELPER` at it.
For older source checkouts still carrying `0.1.9-alpha.1`, use `make windows-helper`
or an explicit compatible helper: that published binary predates protocol 3 and
cannot serve as the helper for current source.

The CLI and the helper agree on a protocol number, and any helper that speaks the CLI's
protocol is accepted, whatever its version. When they differ, the error names both
sides' version, build and protocol, along with the fix for how the helper was
installed. `teams --version` shows the commit a binary was built from, with `-dirty`
for uncommitted changes.

Endpoint discovery does not verify sign-in: `signed_in` stays `null`, `verified`
and `session_verified` stay `false`, and `endpoint_available` describes metadata
access only. `doctor.healthy` means the requested diagnostic checks passed; it does
not read chats. When any check fails, `doctor` still prints
the full report and then exits with code 7 (`unhealthy`). Offline commands do not contact the
endpoint. Desktop profiles ignore Graph OAuth environment settings and credentials;
`auth login`/`logout` return `unsupported` because Teams owns its session.
A CLI profile selects connection configuration, not a Teams account. There is no
automatic fallback to Graph.

Each read is bounded to 45 seconds. The WSL helper exits when the CLI does, though
Windows can keep it alive until an in-flight read completes.
Microsoft treats [WebView2 flags](https://learn.microsoft.com/en-us/microsoft-edge/webview2/concepts/webview-features-flags)
as development diagnostics and advises against relying on them in production.
This backend is experimental: chat reading depends on the Teams client's internal
cache layout and sending on its internal send interface, and an unrecognised layout
fails with `desktop_error` rather than guessing.

### Dedicated browser client (experimental)

On native Linux, macOS, or WSL2, the desktop backend can use an installed Chrome,
Chromium, or Edge browser instead of the native Teams app. WSL2 uses a Linux browser;
visible sign-in requires WSLg or another graphical display. The existing Windows
helper route remains the default for native desktop profiles.

Create a separate read-only profile and sign in in the window that opens:

```console
teams init --profile browser --backend desktop --desktop-client browser --desktop-account work-school --auto-start --yes
# The window closes automatically after a successful chat read.
# Teams then runs headless with the same saved sign-in:
teams --profile browser
# To renew sign-in or complete MFA later:
teams --profile browser desktop login --yes
```

Login waits up to five minutes for a readable chat cache, then restarts headless
and verifies another read before reporting success. An empty chat list is valid.
A sign-in timeout leaves the visible window open; finish signing in and retry
`desktop login`. Interrupting login preserves the browser and its saved profile.
On WSL2, the visible step needs WSLg or another graphical display.

Some organisations sign in through their own identity provider (for example AD FS
with Windows sign-in) and do not let Teams renew its sign-in in a headless browser.
For work/school accounts, login therefore watches the headless browser for up to a
minute; when Teams is sent back to sign-in, the visible browser is reopened and stays
open instead. Minimise that window, but keep it open. When a headless session is sent
back to sign-in later, reads report it; run `desktop login` again.

Use `--desktop-account personal` for a personal Microsoft account. Sending still
requires an explicit `init --allow-send` and the existing send confirmation.
`init --no-login` only saves configuration. Re-running `init` on a port whose browser
is already signed in and reading chats keeps that browser as it is, for example to add
`--allow-send`; a failed send check then leaves the session and the saved profile
unchanged. `desktop connect --visible` remains
available for manually managed sign-in; `desktop connect` starts headless.

The browser uses its own profile under the local data directory at
`teams-cli/browser/<port>/profile`; it never copies or opens your normal browser
profile. Different ports use different browser profiles. Disconnect closes this
browser and keeps its sign-in data. To switch between visible and headless operation,
disconnect first. `desktop recover` closes a verified managed browser or clears a
stale record when no listener remains. A verified browser that does not exit after
closing its debugging port is stopped. Verified helpers are recorded before shutdown
and closed individually if they outlive it; unverifiable processes are left untouched.

Standalone CLI browser sessions persist until `desktop disconnect`. Applications can
instead use `desktop supervise`: keep its stdin pipe open, read its protocol-1 JSON
handshake, and pass the returned `client` token as `TEAMS_DESKTOP_BROWSER_CLIENT` to
CLI commands and sign-in terminals. Browsers those commands start close when their
last application user exits, including after a parent-process crash, with a 15-second
grace period so a reloaded application can reclaim its session. Existing
persistent sessions are left running, and in-flight CLI commands finish before
cleanup. The supervisor must run in its own process group, with its stdin pipe held
only by the application. Sign-in data is retained. `--keep-alive` opts newly started
sessions into persistent operation; `TEAMS_DESKTOP_BROWSER_KEEP_ALIVE=1` or `0` can
override that policy for subsequent launches without restarting the supervisor.
Explicit `desktop connect` outside supervision makes a shared session persistent.
Only macOS and Linux support this integration protocol.

The CLI checks that every listener is loopback-only and belongs to the recorded
browser process, running as you with the expected executable, debugging port and
dedicated profile. Only HTTPS Teams pages are used for reads or sends. While the
port is open, other programs running as you can access that browser session.

Browser discovery supports common system installations. For another installation,
set `TEAMS_DESKTOP_BROWSER` to the absolute path of the actual browser executable,
not a shell launcher. Snap/Flatpak installations are not automatically supported.
The optional `TEAMS_DESKTOP_BROWSER_DATA_DIR` sets an absolute browser data directory
(each port gets a separate subdirectory). Keep the same browser executable and data
directory settings while managing a session. Headless mode removes the visible window; Teams still consumes browser CPU and RAM.

This route is experimental. Browser lifecycle and ownership checks can be tested
without signing in, but live Teams Web reads, sends, session persistence and MFA
recovery still require validation on a signed-in machine. Existing native Teams
validation does not establish browser-client compatibility.

### Browser chat sessions for editor integrations

On macOS, Linux and WSL2, an editor can open the official Teams web app in a dedicated browser. Choose the `dedicated` client. Use `desktop personal-session` for a personal profile or `desktop work-session` for a work or school profile. Each account type has a separate sign-in directory. Ask the user to connect before starting a session. Teams can reopen the last conversation and mark messages read while it is open.


```sh
teams --profile personal init --backend desktop --desktop-client dedicated --desktop-account personal
teams --json --profile personal --yes desktop personal-session
```

For an existing full Chromium installation, set `TEAMS_DESKTOP_BROWSER` to its absolute executable path. The editor session uses that executable for both visible and hidden operation, including on WSL2.

Add `--visible` for interactive sign-in. This opens the Teams website directly. Close the session and reconnect headlessly to read conversations. Closing stdin closes the browser and retains the dedicated sign-in. A headless session uses the same profile. The CLI writes a protocol version on the first line of stdout, then accepts one JSON request per line. `chats` lists the currently rendered rows. `open` selects a chat by its returned ID. `history` reads the selected conversation. A writable profile also accepts `send` with the selected chat ID and a plain-text body. An unconfirmed send needs review in Teams before retrying. Run `teams schema --command "desktop personal-session"` for the command contract.

Personal and work or school profiles configured with `--desktop-client dedicated` use the same saved sign-in for ordinary CLI chat commands. `teams --profile work --yes chats list` lists the rendered rows. Use `messages list --chat` for a selected conversation. Opening Teams can mark the last chat read. Disconnect that profile in the editor before using it from another process. History covers the visible messages and has no continuation cursor.

The dedicated browser renders the Teams web interface even when its window is
hidden. History covers the messages Teams has rendered in the selected chat.
In one macOS Apple Silicon session with a personal self-chat open, the browser
and its child processes used about 1.0 to 1.2 GiB of combined physical memory
across three samples in the first minute. Closing the session ends those
processes. Account size, platform, and time since startup can affect the result.

### Authenticated local chat port

On macOS or Linux (including WSL2), sign in to an on-demand profile first. Start the service in a terminal using that profile’s saved port:

```sh
teams --profile work --yes desktop chat-port
```

From a second terminal in the same OS account and WSL distribution, read chats with:

```sh
teams --profile work --yes --via-chat-port chats list --limit 10
```

Use the same flags with `messages list --chat CHAT_ID`. To enable replies, explicitly start the service with `--allow-replies` on a writable profile. The service uses TLS on IPv4 loopback and rotates its profile credential every time it starts. Each request opens a separate Teams browser operation and closes it after use. Closing stdin or terminating the foreground process stops the listener. Teams Companion also supports its private browser pipe.

The managed preview binaries provide Microsoft Graph and these separately signed-in browser profiles. Use WSL2 for browser chats on Windows. General Chromium debugger clients cannot connect to the authenticated chat port.

### On-demand and live browser chats

Choose **On-demand chats** in guided setup to open the official Teams web app only when you load conversations, read a chat or send a reply. Each operation closes its browser. Refresh to see incoming messages. Choose **Live chats** to keep a dedicated browser open while connected in Teams Companion. Both options support personal and work or school profiles on macOS and Linux, including WSL2. Tenant policies can affect work sign-in.

```console
teams init --profile personal --backend desktop --desktop-client on-demand --desktop-account personal
teams --profile personal --yes chats list
```

For first sign-in, run `teams --profile personal desktop login`, or select the profile in Teams Companion and choose **Sign in to browser chats**. Teams may reopen the last conversation and mark it read. Linux and WSL2 need a graphical display for this step. After sign-in the CLI uses a hidden full browser and a private pipe. The profile stores sign-in separately for each account and CLI profile. Sending requires a writable profile and explicit confirmation.

Existing personal `browser-core` profiles use on-demand chats after upgrading and need one sign-in to their dedicated browser. Stop any running legacy browser before upgrading, or use `desktop recover --desktop-client browser-core --port <previous-port>` to recover it. The regular `browser` client retains its separate debugging-port connection.

## Graph boundaries

- The Graph backend supports Microsoft 365 work or school accounts only. Use the experimental desktop backend on macOS, Windows or WSL for personal Microsoft accounts; the relevant Teams Graph endpoints do not support them.
- A work account can authenticate successfully before Microsoft Teams is licensed or provisioned; `teams doctor` distinguishes identity access from Teams availability.
- Calling and screen sharing are not available as a delegated user CLI; Graph calling is built around bot/application scenarios.
- No extracted desktop tokens or direct calls to private Teams services; the experimental desktop backend reads the local client cache and sends only through the Teams window's own client.
- Tenant policy and admin consent can restrict delegated capabilities.

## CLI Spec

`teams schema` is offline, unauthenticated, and follows [CLI Spec v0.3](https://clispec.dev/): flat invocable command paths, declared effects and cardinality, bounded collections, stable error kinds and exit codes, stdout/stderr separation, and safe noninteractive behavior. Its backend capabilities and per-command backend extensions distinguish Graph operations from the experimental desktop backend.

For agents, each command declares the error kinds it can return, an example invocation, its output fields (nested where useful), argument defaults and limits, and the environment variables that affect it; `teams schema` validates against the official v0.3 JSON Schema in the test suite. Two error kinds matter most for writes:

| Kind | Exit | Meaning |
| --- | --- | --- |
| `confirmation_required` | 2 | The command needs confirmation; it prompts on a terminal, otherwise pass `--yes`. Nothing was done. |
| `unconfirmed` | 8 | A send may have been delivered but was not confirmed (Graph server fault or lost answer, or Teams did not answer). Read the conversation before sending again; never retry blindly. |

`rate_limit` errors include `retry_after_seconds` when Microsoft provides it. Sends cannot be made idempotent, because neither Graph nor Teams accepts a caller-supplied key.

## Releasing

Vership owns versioning, changelog generation, release commits, and tags. See
[the release runbook](docs/releases.md) for the verified workflow and recovery policy.
