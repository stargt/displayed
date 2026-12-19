# displayed

`displayed` is a small macOS display CLI for replacing the specific
BetterDisplay workflow of disconnecting the MacBook built-in display when a
target external monitor is present.

With the user LaunchAgent installed, the guard owns one CoreGraphics worker
for the login session. The TUI, `watch`, `list` and the guard share its
connection. An external monitor must be verifiably driven before the watcher
can turn the built-in panel off. Native recovery can enable a panel even when
it has disappeared from the online list. Keep `displayplacer` installed for
standalone operation, explicit diagnostic snapshots and emergency recovery.

## Install

### Normal local install

For regular use, install through Cargo:

```sh
cargo install --path . --force
```

This installs `displayed` under Cargo's bin directory, normally
`~/.cargo/bin/displayed`. It does not require `sudo` when Rust is installed for
the current user.

### Development symlink

For local development, build the release binary and symlink it into a user-local
PATH directory:

```sh
cargo build --release
ln -sfn "$PWD/target/release/displayed" ~/.local/bin/displayed
```

This keeps the installed command pointed at the repo's release build, so a later
`cargo build --release` updates the command immediately. On macOS, `~/.local/bin`
is not always in PATH by default; use this option only if your shell already
includes it or you explicitly add it.

### System-wide install

For multi-user/system-wide use:

```sh
cargo build --release
sudo cp target/release/displayed /usr/local/bin/displayed
```

This changes a shared system path and should not be the default for personal
development.

After installation, run:

```sh
displayed
```

Running without arguments opens interactive mode.

Runtime state is stored in `~/Library/Application Support/displayed/`, not in
the current working directory.

## Uninstall

Remove the command according to how it was installed:

```sh
cargo uninstall displayed
rm ~/.local/bin/displayed
sudo rm /usr/local/bin/displayed
```

## Commands

```sh
cargo run --
cargo run -- list
cargo run -- snapshot --label before
cargo run -- disable-internal --when-serial s123456 --dry-run
cargo run -- enable-internal --id 37D8832A-2D66-02CA-B9F7-8F30A301B230 --dry-run
cargo run -- restore-internal --display-id 1 --dry-run
cargo run -- restore-display --display-id 2 --dry-run
cargo run -- redetect-displays --dry-run
cargo run -- safe-reset --dry-run
cargo run -- targets
cargo run -- guard --dry-run
cargo run -- install-guard --dry-run
cargo run -- uninstall-guard --dry-run
cargo run -- watch --dry-run
cargo run -- watch --target-serial s123456 --interval 60 --dry-run
```

Review the selected display before removing `--dry-run`. The installed guard
uses native configuration for verified changes. The last enabled screen is
protected even with `--force`. With the guard running, `list` uses the native
screen list. Use `snapshot` when the full `displayplacer` restore command and
raw diagnostic output are needed.
When the built-in display is already disconnected, `watch` should stay quiet
instead of treating the remaining external display as an error.

## Interactive Mode

```sh
displayed
```

Interactive mode shows the current detected displays, including whether the
built-in display is currently visible. It uses a keyboard TUI:

- `up/down` or `j/k`: select a detected display.
- `space` or `enter`: toggle the selected display. If macOS removes the disabled
  display from the live display list, `displayed` keeps it as a remembered `off`
  row and uses native restore when you toggle it back on.
- `i`: toggle the internal display. If the internal display is absent, this runs
  the native restore path.
- `a`: save/remove the selected external display as an auto target.
- `s`: safe reset.
- `r`: refresh.
- `?`: show an in-app help screen describing every key.
- `q`: quit.

Auto targets are stored under
`~/Library/Application Support/displayed/targets` using monitor identity data:
serial ID first, persistent ID and contextual display ID as fallbacks. Saved
auto targets are merged into the interactive list even when disconnected, so you
can select a disconnected target and press `a` to remove it. Display list numbers
are only for current UI selection and are not used as the watch identity.

With a saved external monitor connected, the interactive watcher checks that the
same monitor is enabled and actively driven immediately before disabling the
built-in. Automatic writes are coordinated with the scheduled guard. After an
off request the watcher verifies the resulting layout and starts recovery if
the target disappeared during the change. The worker also checks the target after the
write and can undo it if the watcher disappears mid-transaction. An error
after applying the change still requires verification of both screens.

A burst of display notifications triggers a single evaluation. An external
loss takes priority over automatic off. The built-in panel's own disable
notification cannot trigger unplug recovery. The interactive watcher checks
again after a transition has had one second to settle. Its five-second idle
tick compares the existing CoreGraphics connection and the native DisplayPort
transport state. A changed transport can prompt a check even if CoreGraphics
missed the notification. A healthy layout needs a full recheck only after
five minutes. An inconclusive layout is rechecked after 30 seconds, or sooner
when its state changes. The UI reuses the decision's screen list where possible.
Non-interactive `watch` also groups display events and uses its requested
reconcile interval (60 seconds by default).

Interactive and executing watch modes require a macOS graphical login session.
A terminal allocated by a background job can lack access to WindowServer.

## Internal Display Guard

`displayed guard` is a one-shot, restore-only safety check. It also covers a
watcher that has stopped or become unresponsive. On a new wake the scheduled
guard checks the current lid and display state. Recovery remains pending
while the lid is closed.

The scheduled guard checks the desktop every 30 seconds by default. It
verifies the external UUID, hardware serial and a live DisplayPort transport.
A trained link must have hot-plug detect high, one sink, lanes and a link
rate. A Thunderbolt link reporting an unknown role also needs an active CIO
parent. A sleeping screen can keep its current layout with the same
physical identity, hot-plug detect high and one sink. A stale sleep flag
cannot veto recovery after the cable loses that signal. Sleep alone never
authorizes switching off the panel.
When the console is locked, a matching connected sink with hot-plug detect
high and a zero link rate can defer an unnecessary restore. A missing sink
or an unacknowledged wake still requires recovery checks.

The guard also listens for IOKit DisplayPort publication and termination.
A notification triggers an immediate link check and up to five more over
7.5 seconds while the serial and transport properties settle. The normal
30-second guard also catches missed changes. If a saved monitor connects
during wake recovery or while the desktop is locked, the guard keeps that
connection pending for the next check. Unplugging cancels the pending check.

If CoreGraphics misses the new screen, the worker can request that the
active internal panel stay on once to refresh its view. If the screen
still fails to appear, the guard waits two seconds for a late notification.
It replaces the worker only if the same trained link is still present,
the internal panel is active and recovery is clear. The watcher must verify
the active external screen and its physical link before turning the panel off.

The worker listens on its own WindowServer event port when the necessary
CoreGraphics functions are available. It processes up to 64 events at a
time and holds automatic off while catching up. Physical and wake checks
remain available if the event port cannot be registered.

A missed display notification during sleep can leave CoreGraphics reporting
the old desktop. The worker compares the kernel wake time with the last
configuration it observed. A pre-wake panel cannot suppress recovery, and
its omission from that view does not prove the panel is off.

With the lid open, the supervisor rechecks a stale view or an active
external-only list with no main display, even without a new cable event.
If the problem persists under the display lock, it replaces the reader
once for that condition until the view recovers or the Mac wakes again.
Pending connections survive the replacement. A missing main flag alone
does not require enabling the panel when a saved monitor is verified active
on its physical link. An independent check that confirms the internal panel
is active completes recovery and flags a disagreeing reader for replacement.

Restoring the built-in retires the previously verified physical link. A
reconnected monitor can acquire a new registry entry as its link trains.
If macOS still drives that same screen, the guard briefly waits for the new
entry before acting on the missing old one.

Before disabling the built-in, the worker saves the panel ID in
`guard-panel-off` and checks the displays and link again. A failed save
blocks the disable. If the external goes away, a previously active panel
row alone cannot establish recovery. The guard checks for activation on
the current desktop or obtains independent confirmation. If the lid closes
during the write, the recovery request survives until it can be checked.

The guard records an outstanding internal recovery before attempting to
enable the panel. A successful call still requires active-panel verification.
If the lid closes mid-recovery, the guard stops retrying and keeps the
request for the next wake. The next guard or watcher can finish it even
if the first process exits. A reconnected saved monitor
must have both a verified live physical link and an active matching screen to
satisfy pending recovery on its own.

```sh
displayed guard
```

The interactive watcher and guard independently subscribe to macOS power
notifications. On `SystemWillSleep`, they record a pending wake restore under
`~/Library/Application Support/displayed/` and acknowledge sleep. The callback
never waits for a private display transaction, which can stall on lid close.

After `SystemHasPoweredOn`, a driven saved monitor on a freshly verified
physical link can satisfy wake recovery. Otherwise the watcher gives the
built-in a short grace period and restores it if necessary. With the worker
running, every automatic off requires a matching active display and a trained physical link. Neither a pre-sleep record nor
an add notification alone can authorize it.

```sh
displayed
```

Install the guard to keep recovery available after the terminal closes.

```sh
displayed install-guard
```

This optional command installs one Aqua LaunchAgent at
`~/Library/LaunchAgents/com.stargt.displayed.guard.plist`. The existing
`guard --reason launchd --quiet` job supervises the worker and handles
power notifications. The plist interval controls its periodic checks and
allows launchd to start the job again if it exits. A direct `displayed guard`
invocation still runs once. Restart the guard through `install-guard` when
updating a running resident version.

The local socket in `~/Library/Application Support/displayed` is restricted
to the owner. Its requests check the peer UID. The supervisor retains the
recovery intent if the worker stops responding and replaces that worker.
The TUI can exit and reconnect without closing the WindowServer client.
If the worker cannot start, the guard blocks automatic off and checks for a
usable panel or a verified external before accepting an external-only
layout. In a standalone check, a link observed without reliable wake or
lid information can help detect a later unplug. It cannot skip verification.

Short-lived display queries have left retained dead-name rights in
WindowServer on the affected Mac. Routine checks through the shared
worker avoid launching those clients. During an unresolved rescue the
guard and watcher share a record in `pending-internal-recovery`. While
that file is writable they can each use the same resident connection for
retries, but together can trigger each independent rescue stage only once
per wake. An independent success leaves the same limits in place until
the resident connection confirms a usable screen. If the file is
unwritable, each process keeps its own limit until the next wake.

A worker crash or replacement, standalone operation, an explicit
`snapshot` and emergency verification can still create separate
connections. Check the worker's task-name right and actual panel
recovery separately from the system-wide port count.
Existing dead-names are outside this program's control.

The plist bakes a `PATH` into `EnvironmentVariables` covering Homebrew
(`/opt/homebrew/bin`, `/usr/local/bin`), the install-time `PATH`, and standard
system directories. launchd otherwise runs agents with a minimal `PATH` that omits
Homebrew, so the guard could not find `displayplacer` and would misread display
state. Reinstall with `install-guard` after moving `displayplacer` or changing
shells so the baked-in `PATH` stays correct.

This is a plain user LaunchAgent, not a packaged macOS Login Item. It may not
appear in System Settings -> Login Items & Extensions. Manage it with the
`install-guard` and `uninstall-guard` commands, or by inspecting
`~/Library/LaunchAgents/com.stargt.displayed.guard.plist` directly.

Uninstall the launchd guard with:

```sh
displayed uninstall-guard
```

The scheduled policy only restores screens. A watcher must request automatic
off and the worker rechecks the target before committing.
This cannot cover pre-login/FileVault
or OS/hardware failures before the user's LaunchAgents are allowed to run.

## Auto Targets

From interactive mode, select an external display and press `a`. Interactive
mode starts watching saved targets immediately. To run the same behavior without
the TUI, use:

```sh
displayed watch
```

While `watch --target-id` or `watch --target-serial` is running, the guard
also recognizes the external display the watcher has identified. A numeric
contextual ID binds to the first monitor seen at that ID for the duration of
the watch. The guard stops honoring this temporary selection when the watcher
exits, including after a crash. Dry runs do not register a selection.

Saved targets can be inspected or cleared:

```sh
displayed targets
displayed targets --clear
```

## Safe Reset

```sh
displayed safe-reset
```

Safe reset only performs enabling/re-detection work:

1. `SLSDetectDisplays()`
2. `CGSConfigureDisplayEnabled(display_id:<remembered-display-id>, enabled:true)`
   for every remembered contextual display ID
3. Enable detected disabled displays through the worker or `displayplacer`.

It does not intentionally disable or rearrange displays.

## Investigation Protocol

The useful comparison is not just display brightness. We need the before/after
state of CoreGraphics, IOKit, `displayplacer`, and BetterDisplay preferences.

1. Start with BetterDisplay running and the external monitor connected.
2. Capture the pre-change state:

   ```sh
   cargo run -- snapshot --label before-internal-disconnect
   ```

3. In BetterDisplay, apply the setting that disconnects only the built-in
   MacBook display.
4. Capture the post-change state:

   ```sh
   cargo run -- snapshot --label after-internal-disconnect
   ```

5. If you re-enable the built-in display, capture that too:

   ```sh
   cargo run -- snapshot --label after-internal-reconnect
   ```

6. Compare the files:

   ```sh
   diff -u snapshots/<before>.txt snapshots/<after>.txt
   ```

## Privacy

Snapshot files can include monitor serial numbers, EDID data, and BetterDisplay
license metadata. `snapshots/` is intentionally gitignored.

## Current Finding

User-run captures from the visible terminal confirmed the BetterDisplay state
transition:

- Before disconnecting the built-in display:
  - Built-in `Color LCD` was present in `displayplacer list` as a MacBook built
    in screen, enabled, and main at `origin:(0,0)`.
  - External `LG FHD` was present, enabled, and positioned at `origin:(-66,-1080)`.
- After BetterDisplay disconnected the built-in display:
  - Built-in `Color LCD` disappeared from the CoreGraphics/displayplacer online
    list.
  - External `LG FHD` remained enabled and became the main display at
    `origin:(0,0)`.
  - BetterDisplay preferences changed `appDisconnected@Display:2` from false to
    true and `connected@Display:2` from true to false.

This means disabling the built-in display can use the same surface that
`displayplacer` already exposes:

```sh
displayplacer "id:<built-in-persistent-id> enabled:false"
```

For the captured setup, the external serial was `s673744`. The direct watch
form remains available:

```sh
cargo run -- watch --target-serial s673744 --interval 60 --dry-run
```

The preferred flow is to run `displayed`, select the external display, press
`a`, then use `displayed watch` or press `w` inside the TUI. That stores monitor
identity information instead of relying on the current display list index.

## Restore Built-In Display

The BetterDisplay-free restore candidate is a native private-API sequence:

```sh
SLSDetectDisplays()
CGSConfigureDisplayEnabled(display_id:<built-in-display-id>, enabled:true)
```

For the captured setup, the built-in display's display ID/contextual ID was `1`:

```sh
cargo run -- restore-internal --display-id 1
```

The same native restore primitive can restore any remembered display ID. For the
captured external display, the contextual display ID was `2`:

```sh
cargo run -- restore-display --display-id 2
```

If the built-in display is currently visible, running `list` first records its
contextual display ID in `~/Library/Application Support/displayed/state`:

```sh
cargo run -- list
cargo run -- restore-internal
```

`redetect-displays` runs only the SkyLight rediscovery call:

```sh
cargo run -- redetect-displays
```

The older `displayplacer` restore attempt is still available via
`enable-internal`, but it can fail with `Unable to find screen ...` once the
built-in display is fully absent from the CoreGraphics/displayplacer online
list:

```sh
cargo run -- enable-internal --id 37D8832A-2D66-02CA-B9F7-8F30A301B230
```

This native restore path is experimental. It is based on BetterDisplay's local
binary imports and disassembly: BetterDisplay imports `SLSDetectDisplays`,
`CGSConfigureDisplayEnabled`, and calls `SLSDetectDisplays()` with no arguments
inside its reconnect flow.

One caveat: Codex-run processes in this environment still saw an empty
CoreGraphics display list, while user-run terminal commands saw the real display
state. Do final validation from the interactive terminal that is visibly attached
to the monitor.
