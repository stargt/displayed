# displayed

`displayed` is a small macOS display CLI for replacing the specific
BetterDisplay workflow of disconnecting the MacBook built-in display when a
target external monitor is present.

The current implementation uses `displayplacer` for visible display state and
for disabling detected displays. It uses a native private-API restore path for
bringing the built-in display back after it disappears from the normal
CoreGraphics/displayplacer online list.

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

Remove `--dry-run` only after the generated `displayplacer` command looks right.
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
the target disappeared during the change. If the command reports an error
after applying the change, the watcher checks both screens in a fresh process.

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

With the lid open, the guard identifies saved monitors from a fresh
`displayplacer list`. For a lit saved DisplayPort monitor with a reported
hardware serial, it can confirm the same physical link on later intervals
through the I/O Registry. This requires an active source, hot-plug detect high,
a single sink, a trained link and the same registry entry and serial as the
last full check. Some Thunderbolt monitors, including the LG UltraFine 5K,
report an unknown DisplayPort role. To use such a link as evidence after
wake, the watcher verifies its active Thunderbolt parent and the exact
screen that macOS is driving. It checks the link again after automatic off.
The guard repeats the full check after five minutes. A missing or
changed link, an unsupported monitor, a new wake cycle or an unreadable
snapshot uses the full guard immediately. The one-shot guard needs no resident
helper.

A failed monitor lookup leaves the target's presence unknown. If the built-in
is off and an external screen is online, the guard checks for a live, trained
link to the saved monitor. If the link cannot confirm it, it retries the list
once before choosing recovery. A confirmed loss of the last target or an empty
online screen list can start recovery immediately. A display-asleep built-in
still counts as online during an ordinary idle check.

Restoring the built-in retires the previously verified physical link. A
reconnected monitor can acquire a new registry entry as its link trains.
If macOS still drives that same screen, the guard briefly waits for the new
entry before acting on the missing old one.

The guard records an outstanding internal recovery before attempting to
enable the panel. A fresh process must see the built-in active before the
operation succeeds. A closed lid leaves recovery pending. The next guard or
watcher can finish it if the first process exits. A reconnected saved monitor
must have both a verified live physical link and an active matching screen to
satisfy pending recovery on its own.

```sh
displayed guard
```

When interactive `displayed` is open, that same process is the only long-running
watcher. It already watches CoreGraphics display changes and now also registers
for macOS system power notifications. On `SystemWillSleep`, it records a pending
wake restore under `~/Library/Application Support/displayed/` and acknowledges
sleep immediately. It does not run a synchronous private display transaction in
the sleep callback because lid-close can block that transaction for about ten
seconds and still reject it.

After `SystemHasPoweredOn`, a driven saved monitor on a freshly verified
physical link can satisfy wake recovery. Otherwise the watcher gives the
built-in a short grace period and restores it if necessary. A post-wake
auto-off request needs stronger evidence because WindowServer can retain a
pre-sleep external display. The watcher checks the saved monitor is active
and requires either a matching trained physical link or a fresh add event for
that display after wake. If neither is available, the built-in stays usable.

```sh
displayed
```

For crash/stuck recovery when the interactive process is not running or is not
responding, install the launchd one-shot guard:

```sh
displayed install-guard
```

This is optional and is never installed automatically. If `displayed` is always
kept running from a terminal, the terminal process already provides the primary
watcher and power notifications; install the guard only if the extra crash/stuck
fallback is wanted.

This writes one user LaunchAgent:

- `~/Library/LaunchAgents/com.stargt.displayed.guard.plist`

It runs `displayed guard --reason launchd --quiet` at load and every 30 seconds.
It is not a kept-alive monitoring process; each run exits after the one-shot
check. This still gives recovery coverage if the interactive TUI or `watch`
exits, crashes, or gets stuck. If a pending wake marker remains after a crash,
the first lid-open guard run follows the same active-panel recovery path.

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

The launchd guard path is restore-only, so it preserves the intended auto-target
behavior: saved external targets may still disable the internal display when they
are definitely present, but a MacBook opened without a usable external display is
forced back to an enabled internal display. This cannot cover pre-login/FileVault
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
3. `displayplacer "id:<detected-disabled-display> enabled:true"` for any
   detected disabled displays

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
