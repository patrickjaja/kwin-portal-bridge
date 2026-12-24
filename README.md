# kwin-portal-bridge

A Rust bridge that lets Anthropic's computer-use tooling actually *work* on
KDE Plasma 6.6+ under Wayland. Paired with a fork of `claude-desktop-bin`,
this gets you near feature parity with the Windows and macOS computer-use
experience — clicks, keystrokes, screenshots, window management, the whole
dance — without X11 fallbacks and without pretending Wayland doesn't exist.

## Status: experimental

This is a from-scratch reimplementation of the platform glue that Claude's
computer-use executor normally relies on. It talks to Plasma through KWin
scripts and the XDG desktop portal (RemoteDesktop + ScreenCast via
PipeWire).

Things to keep in mind before pointing it at anything important:

- **Policy enforcement is looser than upstream.** The stock Windows/macOS
  executors enforce a number of safety and allowlist policies at points
  this bridge can't always observe. Most of them are reimplemented here,
  but some are approximated and a few aren't enforced at all. If you
  depend on upstream's exact guarantees, don't assume they hold here.
- **The standalone MCP mode (`kwin-portal-bridge mcp`) is a proof of
  concept.** It exposes the bridge directly over stdio MCP without the
  desktop host wrapping it. It is missing a lot of features that the full
  executor integration has, and it performs **no security checks at all**
  — no allowlisting, no prompts, no hidden-window enforcement. Treat it
  as a toy for local experimentation. Do not point an untrusted model at
  it.

## What it does (the bragging part)

- **Real Wayland input via the RemoteDesktop portal.** Pointer move,
  click (with modifiers), drag, scroll, keyboard press/release, sustained
  key holds, and executor-style key sequences like `ctrl+shift+t`.
- **Real typing**, not synthetic key chords — text is sent as keysyms
  with configurable per-character delay, so IMEs and autocomplete
  behave sensibly.
- **Screenshots and region zoom** through the ScreenCast portal and
  PipeWire.
- **KWin-native window introspection**: enumerate screens and windows,
  query the frontmost app, find the topmost app under a point, set
  geometry, toggle keep-above, activate windows.
- **`excludeFromCapture` enforcement.** Before a screenshot or action,
  disallowed apps are hidden from capture via a `prepare-for-action`
  transaction and restored immediately after, so partial failures
  don't leak other windows' contents.
- **Long-lived portal session daemon.** One portal consent prompt the
  first time ("Allow restoring on future sessions" stays on); the restore
  token is stored under `$XDG_STATE_HOME/kwin-portal-bridge/` and every
  later session starts without a prompt. The session is held open by a
  background daemon and torn down cleanly on exit. Every wait is bounded:
  `session-start` waits up to 120 s for the consent dialog and reports a
  declined dialog at once, each request has a client timeout, and
  `session-end` reaps a daemon that does not answer (SIGTERM, then SIGKILL
  of its process group). The daemon's pid and stderr live next to its
  socket, in `$XDG_RUNTIME_DIR/kwin-portal-bridge/session.pid` and
  `daemon.log`. Persistence is
  requested through `RemoteDesktop.SelectDevices` only - the portal
  refuses it on `ScreenCast.SelectSources` for a remote-desktop session,
  which is why the token was never stored before.
- **Forgetting the screen-sharing choice.** `kwin-portal-bridge
  forget-session` ends any session daemon (same bounded reaping as
  `session-end`) and deletes the stored restore token, so the next session
  shows the consent dialog again; a plain `session-end` would replay the
  same selection. It prints one JSON object (`ok`, `ended`, `daemon`,
  `token_removed`, `token_path`), succeeds when nothing was there to remove,
  leaves other state such as the exclude list alone, and needs no running
  KDE session.
- **Noticing when the user stops sharing.** Plasma shows a screen-sharing
  indicator while the session runs, and the user can end it there. The
  daemon watches the portal session's `Session.Closed` signal; when it
  fires it writes `$XDG_RUNTIME_DIR/kwin-portal-bridge/stopped-by-user`,
  removes its socket and pidfile, restores hidden windows and exits. A
  request in flight at that moment fails with exit 5, and while the marker
  exists every input and capture command (pointer, keyboard, typing,
  screenshot, zoom, clipboard) exits 5 at once without opening a portal
  session. `screens`, `windows`, `doctor` and the other non-portal commands
  keep working; `session-start`, `session-end` and `forget-session` remove
  the marker.
- **Clipboard integration** via `wl-clipboard-rs`, gated on the session
  lock.
- **Desktop application integration**: enumerate installed `.desktop`
  entries, resolve icons to data URLs, launch apps by bundle id /
  desktop id / name / path (via `kioclient` for proper KDE activation).
- **Teach overlays.** An `iced` + `layer-shell` overlay for manual
  teaching bubbles, plus a session-edge overlay that indicates an
  active computer-use session without obscuring content.
- **Computer Use edge indicator and drawn cursor** (`overlay`, cu-overlay
  protocol 1), kept out of every capture through KWin's `excludeFromCapture`.
- **Standalone MCP server** mode for wiring the bridge directly into
  any MCP-capable client (see caveats above).

## Requirements

- KDE Plasma 6.6 or newer, running on Wayland.
- `xdg-desktop-portal-kde` with RemoteDesktop and ScreenCast support.
- PipeWire.
- A Rust toolchain matching `edition = "2024"` (recent stable).

## Build

```sh
cargo build --release
```

The binary lands at `target/release/kwin-portal-bridge`.

## Usage

The full executor integration expects this binary to be invoked by a
fork of `claude-desktop-bin` that routes computer-use calls to it.
That's the supported path.

For quick local tinkering:

```sh
kwin-portal-bridge screens         # enumerate displays
kwin-portal-bridge windows         # enumerate windows
kwin-portal-bridge screenshot      # capture the current screen
kwin-portal-bridge mcp             # run as a standalone MCP server (PoC!)
```

`kwin-portal-bridge --help` lists every subcommand.

## CLI contract v1

The bridge implements the
[Computer Use bridge CLI contract v1](https://github.com/patrickjaja/claude-desktop-extra/blob/master/docs/computer-use-bridge-contract.md)
that claude-desktop-extra uses for every bridge:

- `doctor` reports `contract: 1`, the version, whether this is a KDE Plasma
  Wayland session, whether KWin and the portal are on the session bus, the
  restore-token and socket paths, whether the session daemon answers and
  `stopped_by_user` (the user ended screen sharing). It exits 0 even with no
  session bus, and never opens a portal session.
- `session-start` prints `{"ok":true,"session":"daemon"}` (the restore token
  never reaches stdout), `session-end` prints `ok`, `ended` and `daemon`,
  `forget-session` adds `token_removed` and `token_path`.
- Errors go to stderr with nothing on stdout. Exit codes: 1 runtime error,
  2 bad usage, 3 the target monitor is not shared in the portal session,
  4 no live session (the daemon is gone), 5 the user stopped screen sharing.
  The daemon sends the error class with its reply, so 3, 4 and 5 hold for
  errors raised inside it.
- Coordinate flags take negative values (`pointer-move --x -1920 --y 0`),
  for monitors left of or above the origin.

`cargo test` runs `tests/contract.rs` against the built binary in an
isolated environment.

## `abort-watch`: Escape stops Computer Use (optional contract addition)

`kwin-portal-bridge abort-watch` is a long-running watcher that tells Claude
Desktop when the user presses Escape. The protocol, signal and parent-death
handling come from the shared
[`cu-abort-watch`](https://github.com/patrickjaja/cu-abort-watch) crate:

- stdout, one JSON object per line:
  `{"event":"ready","mechanism":"kglobalaccel","syntheticSafe":false}` once
  armed, `{"event":"abort"}` per Escape press,
  `{"event":"ack","cmd":"suspend"|"resume"}`, `{"event":"error","message":...}`.
- stdin: `suspend` / `resume`, each acknowledged.
- Exit 0 on stdin EOF, SIGTERM/SIGINT/SIGHUP or parent death (after removing
  the shortcut); 1 after an `error` line when kglobalaccel or the session bus
  goes away, a `resume` fails, or a `suspend` lasts longer than 5 s; 2 when it
  cannot arm (nothing registered).

It only needs `org.kde.kglobalaccel` on the session bus, so it works on any
KWin, X11 or Wayland, also below Plasma 6.6 where the rest of the bridge is not
used. It never starts kglobalaccel (calls are sent without D-Bus auto-start).

### What the user notices while it is armed

kglobalaccel global shortcuts take a key before almost everything else in
KWin's input chain (the global shortcut filter runs before effects,
interactive move/resize, popups and the focused application). While Computer
Use runs with the watcher armed, **every Escape press stops Computer Use and
does nothing else**: it does not close Overview or other effects, does not
cancel a window move or resize, does not close popup menus, and does not reach
any application. The lock screen and Alt+Tab are not affected. The grab is
released as soon as the watcher exits.

The watcher arms but never fires where global shortcuts are not delivered:
under a kiosk setup that restricts global shortcuts (`useAllowList`), and
while a client inhibits shortcuts (for example a remote-desktop or VM viewer
with keyboard grab). `doctor` only checks that kglobalaccel is running; it
reports `available` even when Escape is already taken by another shortcut
(then `abort-watch` refuses with exit 2).

### How it works

D-Bus `org.kde.KGlobalAccel` on `/kglobalaccel`:

- Component `claude-cu-abort` ("Claude: stop Computer Use"), action
  `_k_session:claude-cu-abort-escape`.
- Arming: if a previous watcher of this session was killed and left its
  registration (no live holder), it is removed first. Then
  `globalShortcutsByKey` for bare Escape with match types Equal (exactly
  Escape) and Shadows (every sequence that contains Escape, such as `Esc, X`
  or `Ctrl+X, Esc`). If another component that is active owns one, the watcher
  refuses with an `error` line naming it and exit 2, and changes nothing (see
  [Entries of programs that are gone](#entries-of-programs-that-are-gone)). Otherwise
  `doRegister` and `setShortcutKeys([Escape], SetPresent | NoAutoloading)`,
  then it listens for the component's `globalShortcutPressed` signal. Before
  Plasma 6.7 kglobalaccel itself drops a key that another shortcut uses; that
  is also reported and exits 2.
- kglobalaccel cannot tell a physical key from one injected through the
  RemoteDesktop portal or ydotool, so `syntheticSafe` is false: send
  `suspend` before injecting Escape and `resume` after. `suspend` releases
  the grab (`setInactive`), so the injected Escape reaches the app. `resume`
  keeps it released for another 150 ms (`RESUME_SETTLE` in
  `src/abort_watch.rs`): portal key delivery is asynchronous, and this delay
  is what keeps a late injected Escape from being grabbed and reported. Then
  it re-grabs Escape and, before acknowledging, drains the press signals
  kglobalaccel queued before the re-grab (a ping round trip to its own
  listening connection); no `abort` is reported in between.
- A suspension is bounded: a watcher suspended for more than 5 s
  (`SUSPEND_LIMIT`) fails with exit 1, so a caller that never resumes cannot
  leave Escape released. Wrap only the Escape key event itself in
  `suspend` / `resume`, not a long `type` or `holdKey`.
- The shortcut is per session bus and shared by every Claude profile on that
  bus (holder set in `$XDG_RUNTIME_DIR/claude-cu-esc/kglobalaccel-<bus id>/`,
  so two graphical sessions of one user stay separate): the first watcher
  registers it, the last one removes the action and the component
  (`setInactive` + `cleanUp`). Each watcher reports the press itself, so one
  Escape stops Computer Use in every armed profile. A suspension releases
  Escape for all profiles while it lasts; suspensions are counted
  (`kglobalaccel-<bus id>-suspended/`), so Escape is grabbed again only when
  no profile is suspended, and a suspended watcher that died is pruned within
  about 0.5 s by the others, which grab Escape again.
- `claude-cu-esc/` must be a real directory owned by the user without
  group/other access (a looser mode is tightened to 0700; a symlink or another
  owner refuses to arm with exit 2). The holder directories are created only
  once kglobalaccel is found, and a failed arm removes them again unless
  another watcher uses them.
- A watcher killed with SIGKILL leaves the grab in kglobalaccel's memory
  until the next watcher in that session arms (it removes the leftover first,
  even when it then refuses to arm) or the session ends.

### `kglobalshortcutsrc`

The Escape binding itself is never written to disk: kglobalaccel does not
save `_k_session:` actions. kglobalaccel does save its settings 500 ms after
registration (and on any other shortcut change while armed), and that write
includes the component group without any key:

```ini
[claude-cu-abort]
_k_friendly_name=Claude: stop Computer Use
```

A normal exit removes it at once (`cleanUp` writes immediately). After a
SIGKILL, or when kglobalaccel exits while the watcher is armed, the empty
group stays in `~/.config/kglobalshortcutsrc` until the next watcher arms and
exits, or until kglobalaccel's next settings write after a restart (an empty
component is dropped then). Until then System Settings may list "Claude: stop
Computer Use" with no shortcut.

`doctor` reports `abortWatch`: available when `org.kde.kglobalaccel` is
running on the session bus and `XDG_RUNTIME_DIR` is set. It never registers
anything. `abortWatch.consumes` is `true` when available (kglobalaccel takes
Escape from applications while armed), `null` otherwise.

Tests: `tests/abort_watch.rs` drives the binary against a mock kglobalaccel
(Equal/Shadows matching as in kglobalacceld) on private `dbus-daemon`s (CI
sets `KPB_REQUIRE_DBUS_TESTS=1`). `scripts/kglobalaccel-smoke/run.sh` runs the
same flow against the real kglobalaccel daemon library on a private bus and
checks the real `kglobalshortcutsrc` (see the script header).

### Entries of programs that are gone

kglobalaccel keeps a shortcut in its list, and in `kglobalshortcutsrc`, after its
program has let go of it (Claude's own Quick write leaves Escape, Ctrl+Escape and
Ctrl+Shift+Escape there). Such an entry gets no key: only present shortcuts do,
and `isActive` of `/component/<name>` is false when a component has none. So
`abort-watch` and `quick-write` ask that, for Escape, the other card keys and
function keys alike:

- Not active: the key is taken, with a line on stderr. The entry stays as it is.
- Active: refused. kglobalaccel does not say which shortcut of an active
  component is present, so each of them counts. It does not notice either when a
  program crashes: the entries of a native KDE program stay active then, and are
  refused until kglobalaccel restarts.
- A sequence such as `Esc, X` or `Meta+K, F8`: always refused. KDE looks for the
  last key alone first, so beside ours the sequence would be dead when its
  program comes back.
- The program comes back while the key is ours: KDE sends the key to the older
  entry, so to that program, until it lets go. `abort-watch` stays armed and logs
  both moments. A function key of `quick-write` becomes `refused` (`owned`), and
  a hold in progress ends. Escape during a card is looked at again with the next
  card.
- Before Plasma 6.7 KDE gives a listed key to nobody else, whether the entry is
  active or not, and on X11 such an entry can still catch the key. There it stays
  a refusal: remove the entry in System Settings > Keyboard > Shortcuts.

## `overlay`: edge indicator and drawn cursor (optional contract addition)

`kwin-portal-bridge overlay` draws Claude's Computer Use edge indicator and drawn
cursor on a click-through wlr-layer-shell surface on the overlay layer (namespace
`claude-cu-overlay`, exclusive zone -1, no keyboard interactivity, empty input
region). The edge indicator is Claude Desktop 19.9903.0's: one static 4 px rim
in rgb(198,97,63) for both `look` values, no blur and no pulse (`look: "rim"`
adds the arrow and press ring). The renderer, the JSON-lines protocol (protocol 1: commands on stdin,
events on stdout) and the exit codes are the shared
[cu-overlay](https://github.com/patrickjaja/cu-overlay) crate's; the same
subcommand exists in wlroots-bridge. It needs no portal session and no daemon,
and it runs before the bridge's tokio runtime and logging exist: stdout
carries protocol lines only, whatever `RUST_LOG` says, diagnostics go to
stderr. Exit 0 on stdin EOF or the parent's death (`CLAUDE_CU_PARENT_PID`,
else the direct parent), 1 when the display or stdout is lost, 2 without
layer-shell or when `show` names an unknown output.

The overlay never shows up in this bridge's screenshots or the portal's
ScreenCast stream. KWin shows the layer surface to scripts with an empty
caption, the client executable's basename as `resourceClass` /
`resourceName`, the overlay's own `pid` and `layer` 9; the namespace is not
visible to scripts. For as long as the process lives it keeps a KWin script
loaded (plugin `kwin-portal-bridge-cu-overlay-<pid>-<start time>`) that sets
`excludeFromCapture` on every existing and newly added window whose `pid` is
the overlay's and whose `layer` is 9 or whose class is the bridge's
executable name, and it unloads the script on exit. A run killed by a signal
cannot unload it; the next `overlay` start unloads the scripts whose process
is gone (records in `$XDG_RUNTIME_DIR/kwin-portal-bridge/cu-overlay/`). Without
KWin scripting the overlay still runs and leaves one stderr line. The
`windows`-based lazy exclusion and the window filters of `frontmost-app`,
`app-under-point` and the occlusion checks already treat every window of the
bridge's executable as the bridge's own, so the overlay is never taken for an
application window there.

`KWIN_PORTAL_BRIDGE_SESSION_OVERLAY=0` in the environment of `session-start`
(the daemon it spawns inherits it) leaves out the daemon's own iced session
glow, for a caller that draws its indicator through `overlay` instead.
`set-overlay-display` then still succeeds with the same output, as a no-op.
The teach overlay is not affected. Unset or any other value: the session glow
runs as before. A daemon already running keeps the setting it started with.

`doctor` reports `capabilities` (same keys and meaning as wlroots-bridge,
from one Wayland registry round trip bounded to 1 s; all false without a
compositor):

```json
"capabilities": {
  "overlay": true,
  "overlay_alpha_modifier": true,
  "overlay_fractional_scale": true,
  "session_overlay_opt_out": true
}
```

`overlay`: `zwlr_layer_shell_v1` is advertised. `overlay_alpha_modifier`: also
`wp_alpha_modifier_v1` (fades, capture hide without redrawing).
`overlay_fractional_scale`: also `wp_fractional_scale_manager_v1` and
`wp_viewporter` (crisp at fractional scales). `session_overlay_opt_out`: this
build honors `KWIN_PORTAL_BRIDGE_SESSION_OVERLAY=0`.

## `quick-write`: dictation into any app (optional contract addition)

`kwin-portal-bridge quick-write --own-pid <pid> --hud-title <title> --app-id <id> --x11-bridge <path> [--ax-lease]`
is the desktop side of Claude Desktop's Quick write on Plasma 6.6+ Wayland: one
process per app run, JSON lines both ways (protocol 1, shared with
wlroots-bridge). It needs no Computer Use session and never captures the screen.

A child that was only started looks and touches nothing: the app asks "is Quick
write available?" with it each time its settings open. Nothing is loaded into
KWin then, so `probe` answers `unreadable` without window data. `activate` brings
up everything in the table, `deactivate` takes it down again.

| Part | How |
|---|---|
| Hold keys: Ctrl, Shift, Alt, left or right, alone or two of them | `x11-bridge hold-watch` on XWayland, which only listens. KWin's own setting "Legacy X11 App Support" decides what it sees: with "never" there is no hold key, with the default a letter typed under Right Shift or AltGr is not seen. The setting is changed only when the user asks for it (`setup-run`) |
| Hold keys: F1 to F12, Pause, Scroll Lock, Insert, Menu | kglobalaccel session shortcuts, component `claude-quick-write-hold-<app id>`, one action per role. No app gets the key while Quick write is on, and KDE's X11 setting does not matter. A key that somebody else has is refused with the owner's name. See [Function keys](#function-keys-as-hold-keys) |
| Escape, Return, Tab, page keys while a card is up | kglobalaccel session shortcuts, component `claude-quick-write-<app id>`; Escape also together with the hold keys. A key the user already bound stays theirs, unless its program is gone ([details](#entries-of-programs-that-are-gone)) |
| Hold keys and the lock | a hold key that is released while the screen is locked stays pressed for XWayland: the first hold after unlocking does nothing, the second works |
| Windows and the card | one KWin script loaded while the process runs, plus short ones per request that unload themselves. The card is kept above, out of the task bar, bottom centre, and has the keyboard only when `focus` asked for it: when the window under it closes, the one used before gets it (on the same desktop and activity). It is not visible above a fullscreen window until it has the focus |
| Focused field | AT-SPI (`cu-atspi`). `--ax-lease` keeps KDE's accessibility switch on while the process runs, because Qt apps answer only then. When another program turned it off, the next hold turns it on again |
| Clipboard | data-control, all formats; the text carries `x-kde-passwordManagerHint`, so Klipper does not record it. A saved copy is put back with that mark only if it had it. Klipper's own notes (`application/x-kde-onlyReplaceEmpty`, `application/x-kde-syncselection`, `x-kde-force-image-copy`) are neither saved nor offered: KWin refuses a source with the first one |
| Paste | a RemoteDesktop portal session for the keyboard only, with its own remembered permission (`quick-write-token-<app id>.json`). Plasma asks once and then shows a short notice at each start; a "no" is remembered and asked again only on request. Ctrl+V is pressed on the key that is V on the active layout; a layout without Latin letters (Russian, Greek) uses the key that is V on the user's other layouts, or Shift+Insert when all layouts are like that. Nothing is pressed when the keymap cannot be read, a Latin layout has no V, those other layouts disagree, or the active layout is unknown and the layouts would need different keys |
| Lock | logind `LockedHint`, else `org.freedesktop.ScreenSaver`: ends a hold. For each `paste` both are asked at that moment; "locked" from one of them or no answer from both refuses it |

Right before the keys, after the portal session is ready, `paste` looks once more:
the window, the lock, then the focused field. When a password field has the
keyboard by then (the user moved on inside the same window) nothing is pressed.
A field that cannot be read within 300 ms does not stop the paste; after a read
of more than 100 ms everything is looked at once more. The field costs 4 ms in
GTK, 13 ms in KWrite and 3 ms in an app without accessibility (medians, Plasma
6.7.2 VM).

`paste` answers `{"pasted":false,"reason":"..."}` when no key was pressed. A request
that is older than 2.5 s is refused (`PASTE_MAX_AGE` in `src/quick_write/mod.rs`),
because the app gives up after 3 s and may have put the old clipboard back. A
portal session that failed to open or was lost (the portal was restarted) is
opened again by the next `paste` or `recheck`; a `paste` does that only with a
remembered permission and waits for it until it is 1.9 s old. Until then
`caps.paste` is `failed` and the step `kde-allow-paste` is open. When KDE's part of the
portal does not answer, no key is pressed: it would arrive later, in any window.

On every exit (stdin EOF, `quit`, signals, the app's end) all of it is removed. Keys
that the app does not ask for again within 30 s go back to the other apps.
kglobalaccel keeps shortcuts of a killed program, which would leave Escape and
Return, or a hold key like F8, dead in every app, so a small guard process
(`quick-write-guard`) waits for the end of `quick-write` and removes what is
left: first the keys, then the KWin scripts and the accessibility lease. It runs from a copy in memory, because an
AppImage's file system goes away with the app. Should both be killed, the loaded KWin
script notices it, within 2 s while a card is up and else when another window gets
the keyboard, and unregisters the keys. The next `activate` does it as well. The accessibility switch
then stays on: a `quick-write` that is only started leaves it alone, the next
`activate` takes the lease over, and the switch goes off when that one ends (a
`doctor` call also puts it back). Both processes hold
`$XDG_RUNTIME_DIR/claude-quick-write/<app id>.lock`, and a new `quick-write`
waits for it.

### Function keys as hold keys

`set-keys` takes the names of wlroots-bridge's `hold.rs` (`f8`, `left-control`,
`right-control+right-shift`, `pause`, ...). The answer has `detail` per role: the
`cost` of a key that works (`shared`: apps get it too, `taken`: they do not) or
the `code` of a refusal (`owned` with `owner`, `same-key`, `unsupported`).
`caps.holdKeys.classes` says which kinds can be used right now. `pause-keys` with
`on: true` gives every key back for a recording, until `on: false`, the next
`set-keys` or 60 s have passed; `recheck` and `setup-run` do not end it.

A role is `bound` only when kglobalaccel confirmed this very key. What becomes of
a key later (a retry, the end of a recording, a restarted kglobalaccel or key
watcher) is told in a `caps` event, whose `keys` is the `set-keys` answer as of
then.

Holds of both sources go through one arbiter (`src/quick_write/hold_keys.rs`): a
key of the one source is just another key for a hold of the other. The watcher is
told when a function key is down (`taken`) and reports other keys then.

What KWin says about a held F8, measured:

- Press and release come within 2 ms. A press shorter than the hold delay is no
  event. The end of a hold is reported 20 ms after the release: before 6.8.4
  another shortcut (Escape) ends ours first and reports itself right after.
- **A letter during the hold.** Up to Plasma 6.8.3 kglobalaccel reports the
  release when *any* key comes up. Nothing tells that apart from the real one, so
  a letter ends the hold as if the user had let go, and the text is written
  (`caps.notes` says so). From 6.8.4 on the release is the key's own, and the
  letter shows in the repeat signals: the keyboard repeats only the key pressed
  last, so a hold key that was silent for more than 400 ms before its release was
  not the last one, and the hold ends with `stray`. Not seen: a letter within
  about 0.7 s of the press or 0.4 s of the release, and any letter when the user
  turned key repetition off.
- **The release can be missing.** While the window with the keyboard inhibits
  global shortcuts (a virtual machine, a remote desktop viewer) KWin reports
  neither repeat signals nor the release. So a key without any signal for 2 s
  (longer with a slow repetition) is looked at: KWin has to answer 7 times in a
  row, each within 150 ms, and the key must be one that repeats (`wl_keyboard`
  says whether KWin does, earlier signals whether the key does). If there
  is still no signal the hold ends, 2.7 s after the last one: as a release when
  another window got the keyboard in that moment, else with `stray`. "In that
  moment" is judged like a release: a window that came when the key had been silent
  for more than 400 ms already came after a letter. A busy KWin,
  a slow or a disabled repetition never end a hold. The limits: a key that is
  really still held in such a window ends there too, because nothing tells the
  two apart (`caps.notes` says so); a window that inhibits shortcuts later than
  0.5 s after it got the keyboard ends the hold with `stray`; and with key
  repetition off only the 125 s limit ends it.
- The lost release comes at the next press of the key, in the same moment
  (6.8.4). When it is reported after the press, the hold starts after 600 ms, as
  below.
- Ctrl, Shift, Alt, arrows and other function keys do cancel, as far as KDE
  passes them to X11 apps; Escape always does.
- Up to 6.8.3 the release of a key that was pressed before F8 looks like the end
  of a tap. The first repeat signal corrects that: the hold then starts after the
  keyboard's repeat delay (600 ms) instead of 400 ms.
- F13 to F24 are refused: keymaps give them other names.

`doctor` reports `quickWrite`: `available`, `reason`, the capabilities, `notes`
(limits, for users) and `setup` (steps that are open for the user).

## License

TBD.
