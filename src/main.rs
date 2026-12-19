mod automatic_off;
mod periodic_guard;
mod physical_link;
mod raw_watch;
mod screen_events;
mod screens;

use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::ffi::OsStr;
use std::fs;
use std::io::{self, Read, Write};
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crossterm::{
    cursor,
    event::{self, Event, KeyCode, KeyModifiers},
    execute, queue,
    style::{Attribute, Color, Print, ResetColor, SetAttribute, SetForegroundColor},
    terminal::{self, Clear, ClearType},
};

type AppResult<T> = Result<T, Box<dyn std::error::Error>>;
const STATE_FILE_NAME: &str = "state";
const TARGETS_FILE_NAME: &str = "targets";
#[cfg(not(test))]
const EVENT_LOG_FILE_NAME: &str = "displayed.log";
const PENDING_INTERNAL_RECOVERY: &str = "pending-internal-recovery";
const PANEL_OFF: &str = "guard-panel-off";
const PENDING_WAKE_RESTORE_FILE_NAME: &str = "pending-wake-restore";
const WAKE_AUTO_DISABLE_HOLD_FILE_NAME: &str = "wake-auto-disable-hold";
const GUARD_LABEL: &str = "com.stargt.displayed.guard";
const DEFAULT_WATCH_INTERVAL_SECS: u64 = 60;
const DEFAULT_INTERACTIVE_RECONCILE_INTERVAL_SECS: u64 = 5;
const DEFAULT_GUARD_INTERVAL_SECS: u64 = 30;
const INTERNAL_RESTORE_ATTEMPTS: u32 = 3;
const INTERNAL_RESTORE_RETRY_DELAY: Duration = Duration::from_secs(1);
const INTERNAL_RESTORE_VERIFY_TIMEOUT: Duration = Duration::from_secs(2);
const BUILTIN_PROBE_TIMEOUT: Duration = Duration::from_secs(2);
const WAKE_BUILTIN_GRACE_PERIOD: Duration = Duration::from_secs(2);
const SLEEP_CLAMSHELL_PROBE_TIMEOUT: Duration = Duration::from_millis(300);
type CGDirectDisplayID = u32;
// The built-in panel's contextual id on this machine (Apple Silicon assigns it 1). Used
// as a last-resort enable target when the disabled built-in has dropped out of the
// online display list entirely, so neither the live lookup nor the remembered id can
// name it — empirically the only thing that brings the panel back in that state.
const FALLBACK_BUILTIN_DISPLAY_ID: CGDirectDisplayID = 1;
type CGDisplayChangeSummaryFlags = u32;
type CGDisplayConfigRef = *mut std::ffi::c_void;
type CGError = i32;
type DispatchQueue = *mut std::ffi::c_void;
type IoConnect = u32;
type IoObject = u32;
type IoService = u32;
type IoNotificationPortRef = *mut std::ffi::c_void;
type IoReturn = i32;
type Natural = u32;
const K_CG_CONFIGURE_FOR_SESSION: i32 = 1;
const K_CG_DISPLAY_ADD_FLAG: CGDisplayChangeSummaryFlags = 1 << 4;
const K_CG_DISPLAY_REMOVE_FLAG: CGDisplayChangeSummaryFlags = 1 << 5;
const K_CG_DISPLAY_ENABLED_FLAG: CGDisplayChangeSummaryFlags = 1 << 8;
const K_CG_DISPLAY_DISABLED_FLAG: CGDisplayChangeSummaryFlags = 1 << 9;
const K_IO_MESSAGE_CAN_SYSTEM_SLEEP: Natural = 0xe0000270;
const K_IO_MESSAGE_SYSTEM_WILL_SLEEP: Natural = 0xe0000280;
const K_IO_MESSAGE_SYSTEM_WILL_POWER_ON: Natural = 0xe0000320;
const K_IO_MESSAGE_SYSTEM_HAS_POWERED_ON: Natural = 0xe0000300;
static DISPLAY_GENERATION: AtomicU32 = AtomicU32::new(0);
static POWER_ROOT_PORT: AtomicU32 = AtomicU32::new(0);

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGSessionCopyCurrentDictionary() -> *const std::ffi::c_void;
    fn CGBeginDisplayConfiguration(config: *mut CGDisplayConfigRef) -> CGError;
    fn CGCompleteDisplayConfiguration(config: CGDisplayConfigRef, option: i32) -> CGError;
    fn CGCancelDisplayConfiguration(config: CGDisplayConfigRef) -> CGError;
    fn CGSConfigureDisplayEnabled(
        config: CGDisplayConfigRef,
        display: CGDirectDisplayID,
        enabled: bool,
    ) -> CGError;
    fn CGDisplayRegisterReconfigurationCallback(
        callback: CGDisplayReconfigurationCallBack,
        user_info: *mut std::ffi::c_void,
    ) -> CGError;
    fn CGDisplayRemoveReconfigurationCallback(
        callback: CGDisplayReconfigurationCallBack,
        user_info: *mut std::ffi::c_void,
    ) -> CGError;
    fn CGDisplayIsBuiltin(display: CGDirectDisplayID) -> i32;
    fn CGDisplayIsActive(display: CGDirectDisplayID) -> i32;
    fn CGDisplayIsInMirrorSet(display: CGDirectDisplayID) -> u32;
    fn CGGetOnlineDisplayList(
        max_displays: u32,
        online_displays: *mut CGDirectDisplayID,
        display_count: *mut u32,
    ) -> CGError;
}

type CGDisplayReconfigurationCallBack =
    unsafe extern "C" fn(CGDirectDisplayID, CGDisplayChangeSummaryFlags, *mut std::ffi::c_void);

type IoServiceInterestCallback =
    unsafe extern "C" fn(*mut std::ffi::c_void, IoService, Natural, *mut std::ffi::c_void);

unsafe extern "C" {
    fn dispatch_queue_create(
        label: *const std::ffi::c_char,
        attr: *const std::ffi::c_void,
    ) -> DispatchQueue;
    fn dispatch_sync_f(
        queue: DispatchQueue,
        context: *mut std::ffi::c_void,
        work: extern "C" fn(*mut std::ffi::c_void),
    );
    fn dispatch_release(queue: DispatchQueue);
    fn dlclose(handle: *mut std::ffi::c_void) -> i32;
    fn dlopen(path: *const std::ffi::c_char, mode: i32) -> *mut std::ffi::c_void;
    fn dlsym(
        handle: *mut std::ffi::c_void,
        symbol: *const std::ffi::c_char,
    ) -> *mut std::ffi::c_void;
}

#[link(name = "IOKit", kind = "framework")]
unsafe extern "C" {
    fn IORegisterForSystemPower(
        refcon: *mut std::ffi::c_void,
        the_port_ref: *mut IoNotificationPortRef,
        callback: IoServiceInterestCallback,
        notifier: *mut IoObject,
    ) -> IoConnect;
    fn IOAllowPowerChange(kernel_port: IoConnect, notification_id: isize) -> IoReturn;
    fn IODeregisterForSystemPower(notifier: *mut IoObject) -> IoReturn;
    fn IOServiceClose(connect: IoConnect) -> IoReturn;
    fn IONotificationPortSetDispatchQueue(notify: IoNotificationPortRef, queue: DispatchQueue);
    fn IONotificationPortDestroy(notify: IoNotificationPortRef);
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFRelease(value: *const std::ffi::c_void);

}

const RTLD_LAZY: i32 = 0x1;

#[derive(Debug, Clone, Default)]
struct Display {
    persistent_id: Option<String>,
    contextual_id: Option<String>,
    serial_id: Option<String>,
    display_type: Option<String>,
    resolution: Option<String>,
    hertz: Option<String>,
    color_depth: Option<String>,
    scaling: Option<String>,
    origin: Option<String>,
    rotation: Option<String>,
    enabled: Option<bool>,
    is_main: bool,
    remembered_absent: bool,
}

impl Display {
    fn is_internal(&self) -> bool {
        self.display_type
            .as_deref()
            .unwrap_or_default()
            .to_ascii_lowercase()
            .contains("built in")
    }

    fn is_enabled(&self) -> bool {
        self.enabled.unwrap_or(false)
    }

    fn stable_id(&self) -> Option<&str> {
        self.persistent_id.as_deref()
    }

    fn matches(&self, needle: &str) -> bool {
        let normalized = normalize_id(needle);
        [
            self.persistent_id.as_deref(),
            self.contextual_id.as_deref(),
            self.serial_id.as_deref(),
        ]
        .into_iter()
        .flatten()
        .any(|id| normalize_id(id) == normalized)
    }

    fn brief(&self) -> String {
        format!(
            "{} {} {} enabled:{}{}",
            self.persistent_id
                .as_deref()
                .unwrap_or("<no-persistent-id>"),
            self.serial_id.as_deref().unwrap_or("<no-serial-id>"),
            self.display_type.as_deref().unwrap_or("<unknown-type>"),
            self.enabled
                .map(|value| value.to_string())
                .unwrap_or_else(|| "unknown".to_string()),
            if self.is_main { " main" } else { "" }
        )
    }

    fn label(&self) -> String {
        let display_type = self.display_type.as_deref().unwrap_or("unknown display");
        let resolution = self.resolution.as_deref().unwrap_or("unknown resolution");
        let serial = self.serial_id.as_deref().unwrap_or("no serial");
        format!("{display_type} {resolution} {serial}")
    }

    fn contextual_display_id(&self) -> Option<CGDirectDisplayID> {
        self.contextual_id.as_deref()?.parse().ok()
    }

    fn has_stable_identity(&self) -> bool {
        has_stable_display_identity(self.persistent_id.as_deref(), self.serial_id.as_deref())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct MonitorTarget {
    contextual_id: Option<String>,
    serial_id: Option<String>,
    persistent_id: Option<String>,
    display_type: Option<String>,
    resolution: Option<String>,
    label: String,
}

impl MonitorTarget {
    fn from_display(display: &Display) -> Option<Self> {
        if display.is_internal() {
            return None;
        }
        if !display.has_stable_identity() {
            return None;
        }

        Some(Self {
            contextual_id: display.contextual_id.clone(),
            serial_id: display.serial_id.clone(),
            persistent_id: display.persistent_id.clone(),
            display_type: display.display_type.clone(),
            resolution: display.resolution.clone(),
            label: display.label(),
        })
    }

    fn matches_display(&self, display: &Display) -> bool {
        if display.is_internal() {
            return false;
        }

        if same_stable_display_identity(
            self.persistent_id.as_deref(),
            self.serial_id.as_deref(),
            display.persistent_id.as_deref(),
            display.serial_id.as_deref(),
        ) {
            return true;
        }

        if self.has_stable_identity() || display.has_stable_identity() {
            return false;
        }

        same_contextual_display_identity(
            self.contextual_id.as_deref(),
            display.contextual_id.as_deref(),
        )
    }

    fn matches_tunnel_identity(&self, display: &Display) -> bool {
        // Both the transport serial and the registered native UUID are needed.
        let uuid = normalized_persistent_identity(self.persistent_id.as_deref());
        let serial = hardware_serial(self.serial_id.as_deref());
        uuid.is_some()
            && uuid == normalized_persistent_identity(display.persistent_id.as_deref())
            && serial.is_some()
            && serial == hardware_serial(display.serial_id.as_deref())
    }

    fn same_identity(&self, other: &MonitorTarget) -> bool {
        if same_stable_display_identity(
            self.persistent_id.as_deref(),
            self.serial_id.as_deref(),
            other.persistent_id.as_deref(),
            other.serial_id.as_deref(),
        ) {
            return true;
        }

        if self.has_stable_identity() || other.has_stable_identity() {
            return false;
        }

        same_contextual_display_identity(
            self.contextual_id.as_deref(),
            other.contextual_id.as_deref(),
        )
    }

    fn summary(&self) -> String {
        format!(
            "{} ctx:{} serial:{} id:{}",
            self.label,
            self.contextual_id.as_deref().unwrap_or("-"),
            self.serial_id.as_deref().unwrap_or("-"),
            self.persistent_id.as_deref().unwrap_or("-")
        )
    }

    fn to_absent_display(&self) -> Display {
        Display {
            contextual_id: self.contextual_id.clone(),
            serial_id: self.serial_id.clone(),
            persistent_id: self.persistent_id.clone(),
            display_type: self
                .display_type
                .clone()
                .or_else(|| Some("saved external display".to_string())),
            resolution: self.resolution.clone(),
            enabled: Some(false),
            remembered_absent: true,
            ..Display::default()
        }
    }

    fn has_stable_identity(&self) -> bool {
        has_stable_display_identity(self.persistent_id.as_deref(), self.serial_id.as_deref())
    }
}

#[derive(Debug, Clone)]
struct ParsedDisplayplacer {
    displays: Vec<Display>,
    restore_command: Option<String>,
    raw: String,
}

impl ParsedDisplayplacer {
    fn still_reports_lost_display(
        &self,
        id: CGDirectDisplayID,
        flags: CGDisplayChangeSummaryFlags,
    ) -> bool {
        self.displays.iter().any(|d| {
            !d.remembered_absent
                && d.contextual_display_id() == Some(id)
                && (flags & K_CG_DISPLAY_REMOVE_FLAG != 0 || d.enabled != Some(false))
        })
    }

    fn matches_idle_layout(
        &self,
        activity: &[(CGDirectDisplayID, bool)],
        targets: &[MonitorTarget],
    ) -> bool {
        let mut live = self.displays.iter().filter(|d| !d.remembered_absent);
        // A saved, physically connected monitor can be dark in DPMS. An
        // unrelated or remembered monitor must never veto a built-in restore.
        let idle = if targets.is_empty() {
            live.clone().any(Display::is_enabled)
        } else {
            let mut connected = live
                .clone()
                .filter(|d| targets.iter().any(|t| t.matches_display(d)));
            let target_enabled = connected.clone().any(Display::is_enabled);
            match auto_watch_action_for_state(self, target_enabled, false) {
                AutoWatchAction::None => true,
                AutoWatchAction::RestoredInternal => connected.next().is_some(),
                AutoWatchAction::DisabledInternal => false,
            }
        };
        idle && live.clone().count() == activity.len()
            && live.all(|display| {
                display
                    .contextual_display_id()
                    .zip(display.enabled)
                    .is_some_and(|state| activity.contains(&state))
            })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActionMode {
    DryRun,
    Execute,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WatchEvent {
    DisplayChanged(DisplayChange),
    Reconcile,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PowerEvent {
    SystemWillPowerOn,
    SystemHasPoweredOn,
    TransportChanged,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClamshellState {
    Open,
    Closed,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GuardAction {
    None,
    Recheck,
    RestoreInternal,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PendingWakeRestore {
    sleep_clamshell: ClamshellState,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DisplayChange {
    display: CGDirectDisplayID,
    flags: CGDisplayChangeSummaryFlags,
}

impl DisplayChange {
    fn is_display_loss(self) -> bool {
        self.flags & (K_CG_DISPLAY_REMOVE_FLAG | K_CG_DISPLAY_DISABLED_FLAG) != 0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AutoWatchAction {
    None,
    DisabledInternal,
    RestoredInternal,
}

struct DisplayEventRegistration {
    sender: *mut mpsc::Sender<WatchEvent>,
    registered: bool,
}

impl Drop for DisplayEventRegistration {
    fn drop(&mut self) {
        unsafe {
            if self.registered {
                let _ = CGDisplayRemoveReconfigurationCallback(
                    display_reconfiguration_callback,
                    self.sender.cast(),
                );
            }
            if !self.sender.is_null() {
                drop(Box::from_raw(self.sender));
            }
        }
    }
}

struct PowerEventRegistration {
    sender: *mut mpsc::Sender<PowerEvent>,
    links: Vec<physical_link::IoObject>,
    notification_port: IoNotificationPortRef,
    notifier: IoObject,
    root_port: IoConnect,
    queue: DispatchQueue,
}

impl Drop for PowerEventRegistration {
    fn drop(&mut self) {
        extern "C" fn drained(_: *mut std::ffi::c_void) {}
        unsafe {
            if self.notifier != 0 {
                IODeregisterForSystemPower(&mut self.notifier);
            }
            if !self.notification_port.is_null() {
                IONotificationPortDestroy(self.notification_port);
            }
            // Finish any callback already using the sender or root connection.
            dispatch_sync_f(self.queue, std::ptr::null_mut(), drained);
            self.links.clear();
            if self.root_port != 0 {
                POWER_ROOT_PORT.store(0, Ordering::SeqCst);
                IOServiceClose(self.root_port);
            }
            drop(Box::from_raw(self.sender));
            dispatch_release(self.queue);
        }
    }
}

struct TerminalGuard;

impl TerminalGuard {
    fn enter() -> AppResult<Self> {
        terminal::enable_raw_mode()?;
        execute!(io::stdout(), terminal::EnterAlternateScreen, cursor::Hide)?;
        Ok(Self)
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = execute!(io::stdout(), cursor::Show, terminal::LeaveAlternateScreen);
        let _ = terminal::disable_raw_mode();
    }
}

fn main() {
    if let Err(error) = run() {
        eprintln!("error: {error}");
        std::process::exit(1);
    }
}

fn run() -> AppResult<()> {
    let mut args = env::args().skip(1);
    let Some(command) = args.next() else {
        screens::use_guard();
        interactive_mode()?;
        return Ok(());
    };

    if matches!(
        command.as_str(),
        "watch"
            | "guard"
            | "restore-internal"
            | "enable-internal"
            | "list"
            | "disable-internal"
            | "restore-display"
            | "safe-reset"
            | "reset-safe"
            | "redetect-displays"
    ) {
        screens::use_guard();
    }
    match command.as_str() {
        "__screens" => screens::serve()?,
        "-h" | "--help" | "help" => print_usage(),
        "list" => list_displays()?,
        "snapshot" => snapshot(args.collect())?,
        "disable-internal" => disable_internal(args.collect())?,
        "enable-internal" => enable_internal(args.collect())?,
        "restore-internal" => restore_internal(args.collect())?,
        "restore-display" => restore_display(args.collect())?,
        "redetect-displays" | "__redetect-recovery" => redetect_displays(args.collect())?,
        "safe-reset" | "reset-safe" => safe_reset(args.collect())?,
        "targets" => targets_command(args.collect())?,
        "guard" => guard(args.collect())?,
        // Internal-only: fresh-process probe of the built-in panel's live state. The
        // per-process CoreGraphics snapshot can go stale in long-lived processes (see
        // builtin_display_active), so callers spawn this instead of trusting their own.
        "__probe-builtin-active" => std::process::exit(if builtin_display_active_in_process() {
            0
        } else {
            1
        }),
        // Internal-only: query one contextual display id from a fresh process. Used only
        // while a post-wake safety hold exists, so a stale enabled target cannot immediately
        // switch the recovered built-in panel off again.
        "__probe-display-active" => {
            let selector = args.next().ok_or("missing display selector")?;
            let id = if selector == "any" {
                None
            } else {
                Some(selector.parse()?)
            };
            let target = args
                .next()
                .map(|row| parse_target_line(&row).ok_or("invalid active display identity"))
                .transpose()?;
            if args.next().is_some() {
                return Err("unexpected active display probe arguments".into());
            }
            let active = match target {
                Some(target) => current_target_active(id, &target)?,
                None => display_active_in_process(id.ok_or("missing display id")?),
            };
            std::process::exit(if active { 0 } else { 1 });
        }
        // Internal-only: fresh-process probe classifying the online display list into
        // external_present / builtin_present, reported on stdout with exit 0. Same
        // stale-snapshot rationale as __probe-builtin-active (see display_presence).
        "__probe-guard-presence" => {
            let loss_arg = args.next().ok_or("missing loss list")?;
            let lost = loss_arg
                .split(',')
                .filter(|id| !id.is_empty())
                .map(str::parse)
                .collect::<Result<Vec<u32>, _>>()?;
            let targets = args
                .map(|row| parse_target_line(&row).ok_or("invalid guard identity"))
                .collect::<Result<Vec<_>, _>>()?;
            let (external, builtin, saved) = current_guard_presence(Some(&targets), &lost)?;
            println!("{} {} {saved:?}", u8::from(external), u8::from(builtin));
        }
        "__probe-display-presence" => {
            let (external, builtin) = classify_online_presence()?;
            println!("external={} builtin={}", external as u8, builtin as u8);
        }
        "__enable-recovery-panel" => {
            let id: CGDirectDisplayID =
                args.next().ok_or("missing recovery display id")?.parse()?;
            if args.next().is_some() {
                return Err("unexpected recovery arguments".into());
            }
            // Contextual IDs can be reused. A disabled built-in may be absent
            // from this fresh list; an ID currently driving an external is unsafe.
            if online_display_ids().contains(&id) && !display_is_builtin(id) {
                return Err(format!("display {id} now belongs to an online external").into());
            }
            if !builtin_display_active_in_process() {
                set_native_display_enabled(id, true, ActionMode::Execute, false)?;
            }
        }
        "install-guard" => install_guard(args.collect())?,
        "uninstall-guard" => uninstall_guard(args.collect())?,
        "watch" => watch(args.collect())?,
        unknown => {
            return Err(format!("unknown command `{unknown}`. Run `displayed --help`.").into());
        }
    }

    Ok(())
}

fn print_usage() {
    println!(
        "\
displayed

Commands:
  displayed
  displayed list
  displayed snapshot [--label LABEL] [--out DIR]
  displayed disable-internal [--when-id ID | --when-serial SERIAL] [--dry-run] [--force]
  displayed enable-internal [--id ID] [--dry-run]
  displayed restore-internal [--display-id ID] [--dry-run] [--displayplacer-fallback]
  displayed restore-display --display-id ID [--dry-run]
  displayed redetect-displays [--dry-run]
  displayed safe-reset [--dry-run]
  displayed targets [--clear]
  displayed guard [--reason REASON] [--dry-run] [--quiet]
  displayed install-guard [--interval SECONDS] [--no-load] [--dry-run]
  displayed uninstall-guard [--no-unload] [--dry-run]
  displayed watch [--target-id ID | --target-serial SERIAL] [--interval SECONDS] [--dry-run] [--force]

Notes:
  - Running without arguments opens interactive mode.
  - `displayed watch` without a target uses monitors saved in interactive mode.
  - `displayed guard` is restore-only; it never disables the internal display.
  - `displayed install-guard` installs the Aqua recovery guard and its shared display connection.
  - Display IDs come from the contextual ID shown by `displayed list`.
  - SERIAL may be either `12345` or `s12345`.
  - `--force` cannot bypass the last-screen or physical-link checks.
"
    );
}

fn list_displays() -> AppResult<()> {
    let parsed = load_displayplacer()?;
    remember_internal(&parsed);
    print_parsed_displays(&parsed);

    if let Some(command) = parsed.restore_command {
        println!();
        println!("restore command:");
        println!("{command}");
    }

    Ok(())
}

fn require_graphics_session() -> AppResult<()> {
    if screens::client() {
        return screens::require_session();
    }
    // A PTY and a logged-in UID can both exist outside the Quartz session.
    // A GUI session with zero online screens must still be allowed to recover.
    let session = unsafe { CGSessionCopyCurrentDictionary() };
    if session.is_null() {
        return Err("no macOS graphical login session is available to this process. Run displayed from a terminal in the logged-in desktop session".into());
    }
    unsafe { CFRelease(session) };
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
struct DisplayActivity {
    layout: Vec<(CGDirectDisplayID, bool)>,
    links: Option<Vec<physical_link::ActivityHint>>,
    wake_pending: bool,
    wake_hold: bool,
}

impl DisplayActivity {
    fn read() -> Self {
        Self {
            layout: online_display_activity(),
            links: physical_link::activity_hint(),
            wake_pending: !matches!(pending_wake_restore(), Ok(None))
                || !matches!(pending_internal_recovery(), Ok(false)),
            wake_hold: !matches!(wake_auto_disable_hold(), Ok(false)),
        }
    }
    fn waiting_for_target(&self, ui: &ParsedDisplayplacer, targets: &[MonitorTarget]) -> bool {
        ui.displays
            .iter()
            .any(|d| d.is_internal() && d.is_enabled())
            && self.links.iter().flatten().any(|link| {
                targets
                    .iter()
                    .any(|t| hardware_serial(t.serial_id.as_deref()) == Some(link.serial))
                    && !ui.displays.iter().any(|d| {
                        !d.remembered_absent
                            && d.is_enabled()
                            && hardware_serial(d.serial_id.as_deref()) == Some(link.serial)
                    })
            })
    }
}

struct ReconcileDeadline {
    activity: DisplayActivity,
    next: Instant,
}

impl ReconcileDeadline {
    fn due(&self, activity: &DisplayActivity, now: Instant) -> bool {
        self.activity != *activity || now >= self.next
    }
}

// Keep the last removal or arrival for each display. A trailing mode or
// geometry notification cannot cancel a physical removal in the same burst.
fn record_display_change(
    changes: &mut BTreeMap<CGDirectDisplayID, DisplayChange>,
    change: DisplayChange,
) {
    if let Some(previous) = changes.get(&change.display) {
        let physical_remove = previous.flags & K_CG_DISPLAY_REMOVE_FLAG != 0;
        let physical_add =
            previous.flags & K_CG_DISPLAY_ADD_FLAG != 0 && !previous.is_display_loss();
        if (physical_remove && !confirms_reconnect(change, previous.flags))
            || (physical_add
                && !change.is_display_loss()
                && change.flags & K_CG_DISPLAY_ADD_FLAG == 0)
        {
            return;
        }
    }
    if change.is_display_loss()
        || change.flags & (K_CG_DISPLAY_ADD_FLAG | K_CG_DISPLAY_ENABLED_FLAG) != 0
    {
        changes.insert(change.display, change);
    } else {
        changes.entry(change.display).or_insert(change);
    }
}

fn confirms_reconnect(change: DisplayChange, lost_flags: CGDisplayChangeSummaryFlags) -> bool {
    !change.is_display_loss()
        && (change.flags & K_CG_DISPLAY_ADD_FLAG != 0
            || (lost_flags & K_CG_DISPLAY_REMOVE_FLAG == 0
                && change.flags & K_CG_DISPLAY_ENABLED_FLAG != 0))
}

fn external_losses(changes: &BTreeMap<CGDirectDisplayID, DisplayChange>) -> Vec<CGDirectDisplayID> {
    let mut losses = changes
        .values()
        .filter(|change| change.is_display_loss())
        .peekable();
    if losses.peek().is_none() {
        return Vec::new();
    }
    let builtin = remembered_internal_display_id().ok().flatten();
    losses
        .filter(|change| {
            display_loss_restore_action_for_change(
                **change,
                builtin,
                display_is_builtin(change.display),
            ) == AutoWatchAction::RestoredInternal
        })
        .map(|change| change.display)
        .collect()
}

fn interactive_mode() -> AppResult<()> {
    require_graphics_session()?;
    let _terminal = TerminalGuard::enter()?;
    let (watch_rx, _display_events, event_status) =
        start_display_event_source(DEFAULT_INTERACTIVE_RECONCILE_INTERVAL_SECS);
    let (power_rx, _power_events, power_status) = match start_power_event_source(false) {
        Ok((rx, registration)) => (rx, Some(registration), None),
        Err(error) => {
            let (_tx, rx) = mpsc::channel();
            (
                rx,
                None,
                Some(format!("power event registration failed: {error}")),
            )
        }
    };
    let mut targets = load_targets()?;
    let mut selected = 0usize;
    let mut show_help = false;
    let notifications_ready = event_status.is_none() && power_status.is_none();
    let mut last_check: Option<ReconcileDeadline> = None;
    let mut settle_at: Option<Instant> = None;
    let mut unconfirmed_losses = BTreeMap::new();
    let mut status = event_status
        .or(power_status)
        .unwrap_or_else(|| "ready".to_string());
    let mut parsed = if targets.is_empty() {
        load_display_state_for_ui(&mut selected, &mut status)
    } else {
        let result = reconcile_ui_layout(&targets, &BTreeMap::new());
        finish_ui_reconcile(result, None, &mut selected, &mut status).0
    };
    let mut width = terminal::size()
        .map(|(columns, _)| columns as usize)
        .unwrap_or(100);

    render_interactive(parsed.as_ref(), &targets, selected, &status, width)?;

    loop {
        let mut should_refresh = false;
        let mut needs_render = false;

        if event::poll(Duration::from_millis(200))? {
            match event::read()? {
                Event::Key(key) => {
                    if key.code == KeyCode::Char('c')
                        && key.modifiers.contains(KeyModifiers::CONTROL)
                    {
                        break;
                    }

                    if show_help {
                        // Any key dismisses the help screen without triggering its action.
                        show_help = false;
                        needs_render = true;
                    } else {
                        match key.code {
                            KeyCode::Char('q') | KeyCode::Esc => break,
                            KeyCode::Char('?') => {
                                show_help = true;
                                needs_render = true;
                            }
                            KeyCode::Up | KeyCode::Char('k') => {
                                selected = selected.saturating_sub(1);
                                needs_render = true;
                            }
                            KeyCode::Down | KeyCode::Char('j') => {
                                if let Some(parsed) = parsed.as_ref() {
                                    if selected + 1 < parsed.displays.len() {
                                        selected += 1;
                                        needs_render = true;
                                    }
                                }
                            }
                            KeyCode::Char('r') => {
                                should_refresh = true;
                                status = "refreshed".to_string();
                                needs_render = true;
                            }
                            KeyCode::Char('s') => {
                                match safe_reset_once_with_verbosity(ActionMode::Execute, false) {
                                    Ok(()) => status = "safe reset completed".to_string(),
                                    Err(error) => status = format!("safe reset failed: {error}"),
                                }
                                should_refresh = true;
                                needs_render = true;
                            }
                            KeyCode::Char('i') => {
                                status = match toggle_internal_for_ui() {
                                    Ok(message) => message,
                                    Err(error) => format!("internal toggle failed: {error}"),
                                };
                                should_refresh = true;
                                needs_render = true;
                            }
                            KeyCode::Enter | KeyCode::Char(' ') => {
                                status = match parsed
                                    .as_ref()
                                    .and_then(|parsed| parsed.displays.get(selected))
                                {
                                    Some(display) => match toggle_display_for_ui(display) {
                                        Ok(message) => message,
                                        Err(error) => format!("display toggle failed: {error}"),
                                    },
                                    None => "no selected display".to_string(),
                                };
                                should_refresh = true;
                                needs_render = true;
                            }
                            KeyCode::Char('a') => {
                                status = match parsed
                                    .as_ref()
                                    .and_then(|parsed| parsed.displays.get(selected))
                                {
                                    Some(display) => match toggle_target_for_display(display) {
                                        Ok(true) => {
                                            "auto target saved for selected external".to_string()
                                        }
                                        Ok(false) => {
                                            "auto target removed for selected external".to_string()
                                        }
                                        Err(error) => format!("auto target update failed: {error}"),
                                    },
                                    None => "no selected display".to_string(),
                                };
                                targets = load_targets()?;
                                match apply_interactive_display_recovery(
                                    &targets,
                                    ActionMode::Execute,
                                    false,
                                    false,
                                ) {
                                    Ok(AutoWatchAction::DisabledInternal) => {
                                        status =
                                            "auto target matched; internal disabled".to_string()
                                    }
                                    Ok(AutoWatchAction::RestoredInternal) => {
                                        status = "internal restore requested".to_string()
                                    }
                                    Ok(AutoWatchAction::None) => {}
                                    Err(error) => status = format!("auto watch failed: {error}"),
                                }
                                should_refresh = true;
                                needs_render = true;
                            }
                            _ => {}
                        }
                    }
                }
                Event::Resize(columns, _) => {
                    width = columns as usize;
                    needs_render = true;
                }
                _ => {}
            }
        }

        let mut reconcile = false;
        let mut changes = BTreeMap::new();
        for event in watch_rx.try_iter() {
            match event {
                WatchEvent::DisplayChanged(change) => record_display_change(&mut changes, change),
                WatchEvent::Reconcile => reconcile = true,
            }
        }
        for change in changes.values() {
            if change.is_display_loss() {
                *unconfirmed_losses.entry(change.display).or_default() |= change.flags;
            } else if unconfirmed_losses
                .get(&change.display)
                .is_some_and(|flags| confirms_reconnect(*change, *flags))
            {
                unconfirmed_losses.remove(&change.display);
            }
            log_event(&format!(
                "display-change: display={} flags={:#x} loss={}",
                change.display,
                change.flags,
                change.is_display_loss()
            ));
        }

        // A queued wake or layout refresh must not delay a real removal.
        let losses = external_losses(&changes);
        let loss_result = (!losses.is_empty()).then(|| {
            restore_after_display_losses(&losses, ActionMode::Execute, false, None)
                .map(|action| (action, None))
        });
        let mut woke = false;
        while let Ok(event) = power_rx.try_recv() {
            should_refresh = true;
            match event {
                PowerEvent::TransportChanged => continue, // Only the supervisor subscribes.
                PowerEvent::SystemWillPowerOn => {
                    log_event("power: system-will-power-on — waiting for powered-on state");
                    status = "power event: system-will-power-on".to_string();
                }
                PowerEvent::SystemHasPoweredOn => {
                    woke = true;
                    let reason = "system-has-powered-on";
                    match run_wake_recovery_once(reason, ActionMode::Execute, false) {
                        Ok(()) => status = format!("power event reconciled: {reason}"),
                        Err(error) => status = format!("power event recovery failed: {error}"),
                    }
                }
            }
            needs_render = true;
        }

        let now = Instant::now();
        let topology_event = !changes.is_empty() || woke;
        let short_retry = settle_at.is_some_and(|deadline| now >= deadline);
        if topology_event || short_retry || (reconcile && !should_refresh) {
            let mut activity = DisplayActivity::read();
            // A missed registry read is not a physical transition. This last
            // signature is only a scheduling hint; each safety decision still
            // verifies the live screens. An actual empty link set stays empty.
            if activity.links.is_none()
                && let Some(last) = &last_check
            {
                activity.links.clone_from(&last.activity.links);
            }
            let changed = last_check
                .as_ref()
                .is_none_or(|last| last.activity != activity);
            if topology_event
                || short_retry
                || last_check
                    .as_ref()
                    .is_none_or(|last| last.due(&activity, now))
            {
                let result = if let Some(result) = loss_result {
                    result
                } else if !woke
                    && !changes.is_empty()
                    && changes.values().all(|c| c.is_display_loss())
                {
                    // Disabling the built-in emits its own removal callback.
                    Ok((AutoWatchAction::None, None))
                } else {
                    // If a new physical entry matches this screen's serial, a
                    // missed add notification must not leave it marked removed.
                    if let (Some(previous), Some(current), Some(ui)) = (
                        last_check
                            .as_ref()
                            .and_then(|c| c.activity.links.as_deref()),
                        activity.links.as_deref(),
                        parsed.as_ref(),
                    ) {
                        unconfirmed_losses.retain(|id, _| {
                            !ui.displays.iter().any(|d| {
                                d.contextual_display_id() == Some(*id)
                                    && newly_connected(d, previous, current)
                            })
                        });
                    }
                    reconcile_ui_layout(&targets, &unconfirmed_losses)
                };
                let succeeded;
                (parsed, succeeded) =
                    finish_ui_reconcile(result, parsed, &mut selected, &mut status);
                if succeeded && let Some(ui) = &parsed {
                    unconfirmed_losses
                        .retain(|id, flags| ui.still_reports_lost_display(*id, *flags));
                }
                let settled = succeeded
                    && notifications_ready
                    && unconfirmed_losses.is_empty()
                    && !activity.wake_pending
                    && !activity.wake_hold
                    && parsed.as_ref().is_some_and(|ui| {
                        ui.matches_idle_layout(&activity.layout, &targets)
                            && !activity.waiting_for_target(ui, &targets)
                    });
                let completed = Instant::now();
                // A single short follow-up handles partially published identities
                // after an attach. Unchanged ghost IDs or failed probes back off.
                settle_at = (topology_event || changed).then(|| completed + Duration::from_secs(1));
                let interval = if settled {
                    Duration::from_secs(300)
                } else {
                    Duration::from_secs(DEFAULT_GUARD_INTERVAL_SECS)
                };
                last_check = Some(ReconcileDeadline {
                    activity,
                    next: completed + interval,
                });
                should_refresh = false;
                needs_render = true;
            }
        }
        if should_refresh {
            parsed = load_display_state_for_ui(&mut selected, &mut status);
            last_check = None;
            needs_render = true;
        }

        if needs_render {
            if show_help {
                render_help()?;
            } else {
                render_interactive(parsed.as_ref(), &targets, selected, &status, width)?;
            }
        }
    }

    Ok(())
}

fn render_help() -> AppResult<()> {
    let mut out = io::stdout();
    queue!(out, cursor::MoveTo(0, 0), Clear(ClearType::All))?;

    queue!(
        out,
        SetAttribute(Attribute::Bold),
        Print("displayed — help"),
        SetAttribute(Attribute::Reset),
        Print("\r\n\r\n")
    )?;

    for (key, description) in [
        ("up/down, k/j", "Move the selection between displays."),
        (
            "space, enter",
            "Toggle the selected display: disable it if it is on, enable it if it is off.",
        ),
        (
            "i",
            "Toggle the built-in (internal) display: disable it when it is on; when it is off or missing, enable it (native restore with redetection if needed).",
        ),
        (
            "a",
            "Save or remove the selected external display as an auto target. While an auto target is connected, the built-in display is kept disabled automatically; when it disconnects, the built-in is restored.",
        ),
        (
            "s",
            "Safe reset: redetect displays and re-enable every remembered or detected display. Recovery hammer for when the screen setup looks wrong.",
        ),
        ("r", "Refresh the display list."),
        ("?", "Show this help."),
        ("q, esc", "Quit."),
    ] {
        queue!(
            out,
            SetAttribute(Attribute::Bold),
            Print(format!("  {key:<14}")),
            SetAttribute(Attribute::Reset),
            Print(description),
            Print("\r\n")
        )?;
    }

    queue!(
        out,
        Print("\r\n"),
        SetAttribute(Attribute::Dim),
        Print("press any key to close this help"),
        SetAttribute(Attribute::Reset)
    )?;
    out.flush()?;
    Ok(())
}

fn hardware_serial(text: Option<&str>) -> Option<u32> {
    text?
        .strip_prefix('s')?
        .parse::<u32>()
        .ok()
        .filter(|n| *n != 0 && *n != u32::MAX)
}

fn newly_connected(
    display: &Display,
    previous: &[physical_link::ActivityHint],
    current: &[physical_link::ActivityHint],
) -> bool {
    hardware_serial(display.serial_id.as_deref()).is_some_and(|serial| {
        // Training makes a connected link usable, but only a new identity can
        // clear evidence of an actual removal for this contextual display ID.
        current.iter().any(|link| {
            link.serial == serial
                && !previous
                    .iter()
                    .any(|old| old.entry == link.entry && old.serial == serial)
        })
    })
}

fn reconcile_ui_layout(
    targets: &[MonitorTarget],
    losses: &BTreeMap<CGDirectDisplayID, CGDisplayChangeSummaryFlags>,
) -> AppResult<(AutoWatchAction, Option<ParsedDisplayplacer>)> {
    let raw = match load_displayplacer_for_auto_watch(ActionMode::Execute, false)? {
        Ok(parsed) => parsed,
        Err(action) => return Ok((action, None)),
    };
    remember_internal(&raw);
    // A new process can still list an external as active just after its removal.
    // Never use these rows as evidence to switch the recovered internal off.
    let stale: Vec<_> = raw
        .displays
        .iter()
        .filter(|d| !d.is_internal())
        .filter_map(|d| d.contextual_display_id())
        .filter(|id| {
            losses
                .get(id)
                .is_some_and(|flags| raw.still_reports_lost_display(*id, *flags))
        })
        .collect();
    let mut filtered;
    let layout = if stale.is_empty() {
        &raw
    } else {
        filtered = raw.clone();
        filtered.displays.retain(|d| {
            !d.contextual_display_id()
                .is_some_and(|id| stale.contains(&id))
        });
        &filtered
    };
    let action = if !stale.is_empty()
        && !any_target_connected(layout, targets)
        && !layout
            .displays
            .iter()
            .any(|d| d.is_internal() && d.is_enabled())
    {
        restore_after_display_losses(&stale, ActionMode::Execute, false, None)?
    } else if targets.is_empty() {
        match no_enabled_display_safety_action_for_state(layout) {
            AutoWatchAction::RestoredInternal => {
                restore_internal_safety(ActionMode::Execute, false)?
            }
            _ => AutoWatchAction::None,
        }
    } else {
        apply_watch_targets_from_snapshot(layout, targets, ActionMode::Execute, false, false)?
    };
    Ok((action, (action == AutoWatchAction::None).then_some(raw)))
}

fn finish_ui_reconcile(
    result: AppResult<(AutoWatchAction, Option<ParsedDisplayplacer>)>,
    previous: Option<ParsedDisplayplacer>,
    selected: &mut usize,
    status: &mut String,
) -> (Option<ParsedDisplayplacer>, bool) {
    match result {
        Ok((_, Some(raw))) => (
            Some(prepare_display_state_for_ui(raw, selected, status)),
            true,
        ),
        // The safety path spent its probe budget. Keep the previous view
        // until the scheduled recheck instead of starting another child now.
        Ok((AutoWatchAction::None, None)) => (previous, false),
        Err(error) => {
            *status = format!("display recovery failed: {error}");
            (previous, false)
        }
        Ok((action, None)) => {
            *status = match action {
                AutoWatchAction::DisabledInternal => "auto target matched; internal disabled",
                AutoWatchAction::RestoredInternal => "internal restore requested",
                AutoWatchAction::None => unreachable!(),
            }
            .into();
            let layout = load_display_state_for_ui(selected, status);
            let fresh = layout.is_some();
            (layout.or(previous), fresh)
        }
    }
}

fn load_display_state_for_ui(
    selected: &mut usize,
    status: &mut String,
) -> Option<ParsedDisplayplacer> {
    match load_displayplacer() {
        Ok(parsed) => {
            remember_internal(&parsed);
            Some(prepare_display_state_for_ui(parsed, selected, status))
        }
        Err(error) => {
            *status = format!("failed to read display state: {error}");
            None
        }
    }
}

fn prepare_display_state_for_ui(
    mut parsed: ParsedDisplayplacer,
    selected: &mut usize,
    status: &mut String,
) -> ParsedDisplayplacer {
    match merge_remembered_displays(parsed.displays.clone()) {
        Ok(displays) => parsed.displays = displays,
        Err(error) => *status = format!("failed to merge remembered displays: {error}"),
    }
    *selected = (*selected).min(parsed.displays.len().saturating_sub(1));
    parsed
}

fn render_interactive(
    parsed: Option<&ParsedDisplayplacer>,
    targets: &[MonitorTarget],
    selected: usize,
    status: &str,
    width: usize,
) -> AppResult<()> {
    let mut out = io::stdout();
    queue!(out, cursor::MoveTo(0, 0), Clear(ClearType::All))?;

    queue!(
        out,
        SetAttribute(Attribute::Bold),
        Print("displayed"),
        SetAttribute(Attribute::Reset)
    )?;
    queue!(
        out,
        Print("  auto:"),
        Print(if targets.is_empty() {
            "inactive"
        } else {
            "active"
        }),
        Print("  targets:"),
        Print(targets.len().to_string()),
        Print("\r\n\r\n")
    )?;

    match parsed {
        Some(parsed) if !parsed.displays.is_empty() => {
            for (index, display) in parsed.displays.iter().enumerate() {
                let is_selected = index == selected;
                if is_selected {
                    queue!(out, SetAttribute(Attribute::Reverse))?;
                }

                render_display_row(&mut out, index, display, targets, width)?;

                if is_selected {
                    queue!(out, SetAttribute(Attribute::Reset))?;
                }
                queue!(out, Print("\r\n"))?;

                if is_selected {
                    queue!(out, SetAttribute(Attribute::Dim))?;
                    queue!(
                        out,
                        Print("     id:"),
                        Print(display.persistent_id.as_deref().unwrap_or("-")),
                        Print("  ctx:"),
                        Print(display.contextual_id.as_deref().unwrap_or("-")),
                        Print("  serial:"),
                        Print(display.serial_id.as_deref().unwrap_or("-")),
                        Print("  origin:"),
                        Print(display.origin.as_deref().unwrap_or("-")),
                        Print(if display.remembered_absent {
                            "  remembered"
                        } else {
                            ""
                        }),
                        Print("\r\n")
                    )?;
                    queue!(out, SetAttribute(Attribute::Reset))?;
                }
            }
        }
        Some(_) => {
            queue!(out, Print("No online displays found.\r\n"))?;
        }
        None => {
            queue!(out, Print("Display state unavailable.\r\n"))?;
        }
    }

    if parsed
        .map(|parsed| !parsed.displays.iter().any(Display::is_internal))
        .unwrap_or(true)
    {
        if let Some(summary) = remembered_internal_summary()? {
            queue!(
                out,
                Print("\r\n"),
                SetAttribute(Attribute::Dim),
                Print(summary),
                SetAttribute(Attribute::Reset),
                Print("\r\n")
            )?;
        }
    }

    if !targets.is_empty() {
        queue!(out, Print("\r\nSaved auto targets:\r\n"))?;
        for target in targets {
            queue!(out, Print("  - "), Print(target.summary()), Print("\r\n"))?;
        }
    }

    queue!(out, Print("\r\n"))?;
    queue!(out, SetAttribute(Attribute::Dim))?;
    queue!(
        out,
        Print(
            "[up/down] select  [space] toggle  [i] internal  [a] auto target  [s] safe reset  [r] refresh  [?] help  [q] quit\r\n"
        )
    )?;
    queue!(
        out,
        Print("status: "),
        Print(status),
        SetAttribute(Attribute::Reset)
    )?;
    out.flush()?;
    Ok(())
}

fn render_display_row(
    out: &mut impl Write,
    index: usize,
    display: &Display,
    targets: &[MonitorTarget],
    width: usize,
) -> AppResult<()> {
    let role = if display.is_internal() {
        "internal"
    } else {
        "external"
    };
    let state = match display.enabled {
        _ if display.remembered_absent => "off",
        Some(true) => "on",
        Some(false) => "off",
        None => "unknown",
    };
    let auto = if targets.iter().any(|target| target.matches_display(display)) {
        "auto"
    } else {
        "-"
    };
    let main = if display.is_main { " main" } else { "" };
    let color = if display.remembered_absent {
        Color::DarkGrey
    } else if display.is_internal() {
        Color::Blue
    } else if display.is_enabled() {
        Color::Green
    } else {
        Color::DarkGrey
    };
    let label = trim_to_width(
        &format!(
            "{} {}{}",
            display.display_type.as_deref().unwrap_or("<unknown-type>"),
            display
                .resolution
                .as_deref()
                .unwrap_or("<unknown-resolution>"),
            main
        ),
        width.saturating_sub(28),
    );

    queue!(
        out,
        Print(format!("{index:>2} ")),
        SetForegroundColor(color),
        Print(format!("{role:<8}")),
        ResetColor,
        Print(" "),
        Print(format!("{state:<7}")),
        Print(" "),
        Print(format!("{auto:<5}")),
        Print(" "),
        Print(label)
    )?;
    Ok(())
}

fn remembered_internal_summary() -> AppResult<Option<String>> {
    let persistent_id = read_state_value("internal_id")?;
    let serial = read_state_value("internal_serial")?;
    let display_id = read_state_value("internal_display_id")?;

    if persistent_id.is_none() && serial.is_none() && display_id.is_none() {
        return Ok(None);
    }

    Ok(Some(format!(
        "remembered internal id:{} display_id:{} serial:{}",
        persistent_id.as_deref().unwrap_or("-"),
        display_id.as_deref().unwrap_or("-"),
        serial.as_deref().unwrap_or("-")
    )))
}

fn toggle_internal_for_ui() -> AppResult<String> {
    let parsed = load_displayplacer()?;
    remember_internal(&parsed);

    if let Some(internal) = parsed.displays.iter().find(|display| display.is_internal()) {
        if internal.is_enabled() {
            disable_internal_once_with_verbosity(None, ActionMode::Execute, false, false, false)?;
            Ok("internal disabled".to_string())
        } else if let Some(id) = internal.stable_id() {
            set_displayplacer_enabled(id, true, ActionMode::Execute, false)?;
            Ok("internal enabled".to_string())
        } else {
            restore_internal_once(
                None,
                ActionMode::Execute,
                false,
                false,
                INTERNAL_RESTORE_ATTEMPTS,
            )?;
            Ok("internal restore requested".to_string())
        }
    } else {
        restore_internal_once(
            None,
            ActionMode::Execute,
            false,
            false,
            INTERNAL_RESTORE_ATTEMPTS,
        )?;
        Ok("internal restore requested".to_string())
    }
}

fn toggle_display_for_ui(display: &Display) -> AppResult<String> {
    let enabled = display
        .enabled
        .ok_or_else(|| "selected display has unknown enabled state".to_string())?;

    if !enabled || display.remembered_absent {
        let display_id = display.contextual_display_id().ok_or_else(|| {
            "selected display has no remembered contextual display id".to_string()
        })?;
        restore_display_id(display_id, ActionMode::Execute, false)?;
        remember_contextual_display_id(display_id)?;
        return Ok(format!(
            "{} restore requested",
            if display.is_internal() {
                "internal"
            } else {
                "external"
            }
        ));
    }

    if enabled {
        let parsed = load_displayplacer()?;
        let enabled_count = parsed
            .displays
            .iter()
            .filter(|display| display.is_enabled())
            .count();
        if enabled_count <= 1 {
            return Err("refusing to disable the only enabled display".into());
        }
    }

    if let Some(display_id) = display.contextual_display_id() {
        remember_contextual_display_id(display_id)?;
    }
    remember_display_metadata(display)?;

    let id = display
        .stable_id()
        .ok_or_else(|| "selected display has no persistent id".to_string())?
        .to_string();
    set_displayplacer_enabled(&id, !enabled, ActionMode::Execute, false)?;
    Ok(format!(
        "{} {}",
        if display.is_internal() {
            "internal"
        } else {
            "display"
        },
        if enabled { "disabled" } else { "enabled" }
    ))
}

fn snapshot(args: Vec<String>) -> AppResult<()> {
    let mut label = "state".to_string();
    let mut out_dir = PathBuf::from("snapshots");
    let mut i = 0;

    while i < args.len() {
        match args[i].as_str() {
            "--label" => {
                i += 1;
                label = args
                    .get(i)
                    .ok_or("missing value after --label")?
                    .to_string();
            }
            "--out" => {
                i += 1;
                out_dir = PathBuf::from(args.get(i).ok_or("missing value after --out")?);
            }
            other => return Err(format!("unknown snapshot option `{other}`").into()),
        }
        i += 1;
    }

    fs::create_dir_all(&out_dir)?;
    let timestamp = unix_timestamp()?;
    let file_name = format!("{timestamp}-{}.txt", slug(&label));
    let path = out_dir.join(file_name);
    let mut body = String::new();

    body.push_str("# displayed snapshot\n");
    body.push_str(&format!("label: {label}\n"));
    body.push_str(&format!("unix_timestamp: {timestamp}\n\n"));

    match load_displayplacer() {
        Ok(parsed) => {
            remember_internal(&parsed);
            body.push_str("## parsed displayplacer summary\n");
            if parsed.displays.is_empty() {
                body.push_str("No online displays found.\n");
            } else {
                for display in &parsed.displays {
                    body.push_str(&format!("- {}\n", display.brief()));
                }
            }
            if let Some(command) = parsed.restore_command {
                body.push_str("\nrestore command:\n");
                body.push_str(&command);
                body.push('\n');
            }
            body.push('\n');
            body.push_str("## displayplacer raw\n");
            body.push_str(&parsed.raw);
            body.push('\n');
        }
        Err(error) => {
            body.push_str("## displayplacer raw\n");
            body.push_str(&format!("failed: {error}\n"));
        }
    }

    append_betterdisplay_preferences(&mut body);

    let probes: &[(&str, &[&str])] = &[
        ("system_profiler", &["SPDisplaysDataType"]),
        ("pmset", &["-g", "assertions"]),
        ("ioreg", &["-lw0", "-r", "-c", "AppleBacklightDisplay"]),
        ("ioreg", &["-lw0", "-r", "-c", "IODisplayConnect"]),
        ("ioreg", &["-lw0", "-r", "-c", "IODisplay"]),
        ("ioreg", &["-lw0", "-r", "-c", "IOFramebuffer"]),
    ];

    for (program, arguments) in probes {
        append_command_capture(&mut body, program, arguments);
    }

    fs::write(&path, body)?;
    println!("{}", path.display());
    Ok(())
}

fn disable_internal(args: Vec<String>) -> AppResult<()> {
    let mut condition: Option<String> = None;
    let mut mode = ActionMode::Execute;
    let mut force = false;
    let mut i = 0;

    while i < args.len() {
        match args[i].as_str() {
            "--when-id" | "--when-serial" => {
                i += 1;
                condition = Some(
                    args.get(i)
                        .ok_or("missing value after condition option")?
                        .to_string(),
                );
            }
            "--dry-run" => mode = ActionMode::DryRun,
            "--force" => force = true,
            other => return Err(format!("unknown disable-internal option `{other}`").into()),
        }
        i += 1;
    }

    disable_internal_once(condition.as_deref(), mode, force, true)?;
    Ok(())
}

fn enable_internal(args: Vec<String>) -> AppResult<()> {
    let mut id: Option<String> = None;
    let mut mode = ActionMode::Execute;
    let mut i = 0;

    while i < args.len() {
        match args[i].as_str() {
            "--id" => {
                i += 1;
                id = Some(args.get(i).ok_or("missing value after --id")?.to_string());
            }
            "--dry-run" => mode = ActionMode::DryRun,
            other => return Err(format!("unknown enable-internal option `{other}`").into()),
        }
        i += 1;
    }

    let id = match id {
        Some(id) => id,
        None => read_state_value("internal_id")?.ok_or_else(|| {
            "no remembered internal id in displayed state; pass --id <built-in-persistent-id>"
                .to_string()
        })?,
    };

    remember_internal_id(&id, None, None);
    run_displayplacer_enabled(&id, true, mode)
}

fn restore_internal(args: Vec<String>) -> AppResult<()> {
    let mut display_id: Option<CGDirectDisplayID> = None;
    let mut mode = ActionMode::Execute;
    let mut displayplacer_fallback = false;
    let mut i = 0;

    while i < args.len() {
        match args[i].as_str() {
            "--display-id" => {
                i += 1;
                display_id = Some(
                    args.get(i)
                        .ok_or("missing value after --display-id")?
                        .parse()?,
                );
            }
            "--dry-run" => mode = ActionMode::DryRun,
            "--displayplacer-fallback" => displayplacer_fallback = true,
            other => return Err(format!("unknown restore-internal option `{other}`").into()),
        }
        i += 1;
    }

    restore_internal_once(
        display_id,
        mode,
        displayplacer_fallback,
        true,
        INTERNAL_RESTORE_ATTEMPTS,
    )
}

fn restore_display(args: Vec<String>) -> AppResult<()> {
    let mut display_id: Option<CGDirectDisplayID> = None;
    let mut mode = ActionMode::Execute;
    let mut i = 0;

    while i < args.len() {
        match args[i].as_str() {
            "--display-id" => {
                i += 1;
                display_id = Some(
                    args.get(i)
                        .ok_or("missing value after --display-id")?
                        .parse()?,
                );
            }
            "--dry-run" => mode = ActionMode::DryRun,
            other => return Err(format!("unknown restore-display option `{other}`").into()),
        }
        i += 1;
    }

    let display_id = display_id.ok_or("restore-display requires --display-id <contextual-id>")?;
    restore_display_id(display_id, mode, true)?;
    if mode == ActionMode::Execute {
        remember_contextual_display_id(display_id)?;
    }
    Ok(())
}

fn restore_internal_once(
    display_id: Option<CGDirectDisplayID>,
    mode: ActionMode,
    displayplacer_fallback: bool,
    verbose: bool,
    attempts: u32,
) -> AppResult<()> {
    if let Err(e) = redetect_for_recovery(mode, verbose) {
        log_event(&format!(
            "restore-internal: redetection failed, still enabling: {e}"
        ));
    }
    enable_internal_with_retry(display_id, attempts, mode, verbose)?;

    if displayplacer_fallback {
        if let Some(id) = read_state_value("internal_id")? {
            set_displayplacer_enabled(&id, true, mode, verbose)?;
        } else if verbose {
            eprintln!(
                "warning: no remembered internal id in displayed state; skipped displayplacer fallback"
            );
        }
    }

    Ok(())
}

// Candidate ids to enable when bringing the built-in panel back, in trust order. An
// explicit caller id is authoritative and tried alone. Otherwise: the live online-list
// lookup (correct whenever the disabled built-in is still enumerable), the remembered
// contextual id, and finally FALLBACK_BUILTIN_DISPLAY_ID for the observed worst case
// where the panel is offline and every recorded id has gone stale.
fn internal_restore_candidates(
    explicit: Option<CGDirectDisplayID>,
    live_builtin: Option<CGDirectDisplayID>,
    remembered: Option<CGDirectDisplayID>,
) -> Vec<CGDirectDisplayID> {
    if let Some(explicit) = explicit {
        return vec![explicit];
    }

    let mut candidates = Vec::new();
    for candidate in [live_builtin, remembered, Some(FALLBACK_BUILTIN_DISPLAY_ID)]
        .into_iter()
        .flatten()
    {
        if !candidates.contains(&candidate) {
            candidates.push(candidate);
        }
    }
    candidates
}

// A cable can disappear just before the lid closes, while a native enable
// is still in flight. Stop retries and leave the durable intent for wake.
// An unknown lid state must not prevent emergency recovery.
fn check_recovery_lid() -> AppResult<()> {
    if pending_internal_recovery().unwrap_or(false)
        && read_clamshell_state(false) == ClamshellState::Closed
    {
        return Err("lid closed during internal recovery, deferring until wake".into());
    }
    Ok(())
}

// Natively enable the built-in panel and verify it actually came up, retrying across
// the wake window. Two failure modes make one shot unreliable: ids are reassigned
// across deep sleep (a stale id errors with 1001, or worse succeeds as a silent no-op),
// and right after wake macOS holds the display configuration so even a correct id gets
// a transient 1001. Re-resolving candidates and verifying with CGDisplayIsActive on
// every attempt covers both.
fn enable_internal_with_retry(
    explicit: Option<CGDirectDisplayID>,
    attempts: u32,
    mode: ActionMode,
    verbose: bool,
) -> AppResult<()> {
    if mode == ActionMode::DryRun {
        let remembered = remembered_internal_display_id()?;
        let candidates = internal_restore_candidates(explicit, None, remembered);
        return set_native_display_enabled(candidates[0], true, mode, verbose);
    }

    if !screens::client() {
        require_graphics_session()?;
    }
    let mut last_error: Option<String> = None;
    for attempt in 1..=attempts.max(1) {
        if attempt > 1 {
            thread::sleep(INTERNAL_RESTORE_RETRY_DELAY);
            check_recovery_lid()?;
            let _ = redetect_for_recovery(mode, false);
        }

        if builtin_display_active() {
            log_event(&format!(
                "restore-internal: builtin already active (attempt {attempt}/{attempts})"
            ));
            return Ok(());
        }

        let live_builtin = current_builtin_display_id();
        let remembered = remembered_internal_display_id().unwrap_or_else(|error| {
            log_event(&format!("restore-internal: cannot read remembered id: {error}; using live and fallback candidates"));
            None
        });
        let mut candidates = internal_restore_candidates(explicit, live_builtin, remembered);
        if explicit.is_none()
            && let Ok(Some(body)) = read_support_file(PANEL_OFF)
            && let Ok(off_id) = body.trim().parse::<u32>()
            && off_id != 0
            && !candidates.contains(&off_id)
        {
            candidates.insert(usize::from(live_builtin.is_some()), off_id);
        }
        log_event(&format!(
            "restore-internal: attempt {attempt}/{attempts} candidates {candidates:?} (live={live_builtin:?} remembered={remembered:?})"
        ));

        for display_id in candidates {
            check_recovery_lid()?;
            let result = if explicit.is_some() && !screens::client() {
                set_native_display_enabled(display_id, true, mode, verbose)
            } else {
                native_recovery_call(
                    &["__enable-recovery-panel", &display_id.to_string()],
                    Duration::from_secs(10),
                    verbose,
                )
            };
            match result {
                Ok(()) => {
                    if wait_for_builtin_active(INTERNAL_RESTORE_VERIFY_TIMEOUT) {
                        log_event(&format!(
                            "restore-internal: builtin active after enabling id {display_id}"
                        ));
                        if let Err(error) = remember_contextual_display_id(display_id) {
                            log_event(&format!(
                                "restore-internal: active id {display_id} could not be saved: {error}"
                            ));
                        }
                        return Ok(());
                    }
                    log_event(&format!(
                        "restore-internal: id {display_id} enabled ok but builtin not active"
                    ));
                    last_error = Some(format!(
                        "enable of display id {display_id} reported ok but built-in did not become active"
                    ));
                }
                Err(error) => last_error = Some(error.to_string()),
            }
        }
        // A rejected enable can mean the panel was already active. Check
        // once before repeating the same writes through a suspect reader.
        if attempt == 1 && attempts > 1 && screens::client() {
            check_recovery_lid()?;
            if allow_rescue_step(RescueStep::Verify) && independently_confirm_panel() {
                return Ok(());
            }
        }
    }

    Err(last_error
        .unwrap_or_else(|| "internal restore did not enable the built-in display".to_string())
        .into())
}

// Private WindowServer calls may block through a lid or sleep transition. Each
// recovery worker makes just one native call; the parent owns the deadline and
// the durable recovery intent, and checks the panel after a late completion.
fn native_recovery_call(arguments: &[&str], timeout: Duration, verbose: bool) -> AppResult<()> {
    if screens::client() {
        match screens::recover(arguments, timeout) {
            Ok(()) => return Ok(()),
            Err(e) => {
                check_recovery_lid()?;
                let client = if arguments == ["redetect-displays"] {
                    RescueStep::Detect
                } else {
                    RescueStep::Enable
                };
                if !allow_rescue_step(client) {
                    return Err(e);
                }
                log_event(&format!(
                    "emergency fallback: {} failed on screen worker: {e}",
                    arguments[0]
                ));
            }
        }
    }
    let executable = env::current_exe()?;
    let arguments = if screens::client() && arguments == ["redetect-displays"] {
        &["__redetect-recovery"][..]
    } else {
        arguments
    };
    let output = run_command_with_timeout(
        executable.to_str().ok_or("invalid executable path")?,
        arguments,
        timeout,
    )?;
    if !output.status.success() {
        return Err(format!(
            "{} failed ({}): {}",
            arguments[0],
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        )
        .into());
    }
    if verbose {
        print!("{}", String::from_utf8_lossy(&output.stdout));
    }
    Ok(())
}

fn redetect_for_recovery(mode: ActionMode, verbose: bool) -> AppResult<()> {
    if mode == ActionMode::DryRun {
        return detect_displays(mode, verbose);
    }
    native_recovery_call(&["redetect-displays"], Duration::from_secs(4), verbose)
}

fn restore_display_id(
    display_id: CGDirectDisplayID,
    mode: ActionMode,
    verbose: bool,
) -> AppResult<()> {
    detect_displays(mode, verbose)?;
    set_native_display_enabled(display_id, true, mode, verbose)
}

fn redetect_displays(args: Vec<String>) -> AppResult<()> {
    let mut mode = ActionMode::Execute;
    let mut i = 0;

    while i < args.len() {
        match args[i].as_str() {
            "--dry-run" => mode = ActionMode::DryRun,
            other => return Err(format!("unknown redetect-displays option `{other}`").into()),
        }
        i += 1;
    }

    run_sls_detect_displays(mode)
}

fn targets_command(args: Vec<String>) -> AppResult<()> {
    let mut clear = false;
    let mut i = 0;

    while i < args.len() {
        match args[i].as_str() {
            "--clear" => clear = true,
            other => return Err(format!("unknown targets option `{other}`").into()),
        }
        i += 1;
    }

    if clear {
        save_targets(&[])?;
        println!("cleared saved auto targets");
        return Ok(());
    }

    let targets = load_targets()?;
    if targets.is_empty() {
        println!("no saved auto targets");
    } else {
        for (index, target) in targets.iter().enumerate() {
            println!("[{index}] {}", target.summary());
        }
    }

    Ok(())
}

fn safe_reset(args: Vec<String>) -> AppResult<()> {
    let mut mode = ActionMode::Execute;
    let mut i = 0;

    while i < args.len() {
        match args[i].as_str() {
            "--dry-run" => mode = ActionMode::DryRun,
            other => return Err(format!("unknown safe-reset option `{other}`").into()),
        }
        i += 1;
    }

    safe_reset_once(mode)
}

fn safe_reset_once(mode: ActionMode) -> AppResult<()> {
    safe_reset_once_with_verbosity(mode, true)
}

fn safe_reset_once_with_verbosity(mode: ActionMode, verbose: bool) -> AppResult<()> {
    if verbose {
        println!("safe reset: redetect displays");
    }
    if let Err(error) = detect_displays(mode, verbose) {
        if verbose {
            eprintln!("warning: display redetection failed: {error}");
        }
    }

    let remembered_display_ids = remembered_display_ids()?;
    if remembered_display_ids.is_empty() {
        if verbose {
            eprintln!("warning: no remembered display ids; skipped native restore");
        }
    } else {
        for display_id in remembered_display_ids {
            if verbose {
                println!("safe reset: enable remembered display id {display_id}");
            }
            if let Err(error) = set_native_display_enabled(display_id, true, mode, verbose) {
                if verbose {
                    eprintln!(
                        "warning: native restore failed for display id {display_id}: {error}"
                    );
                }
            }
        }
    }

    if mode == ActionMode::Execute {
        thread::sleep(Duration::from_millis(500));
    }

    let parsed = match load_displayplacer() {
        Ok(parsed) => parsed,
        Err(error) => {
            if verbose {
                eprintln!("warning: could not reload displayplacer list after redetect: {error}");
            }
            return Ok(());
        }
    };
    remember_internal(&parsed);

    let mut enabled_any = false;
    for display in parsed
        .displays
        .iter()
        .filter(|display| !display.is_enabled())
    {
        let Some(id) = display.stable_id() else {
            if verbose {
                eprintln!("warning: skipped disabled display without persistent id");
            }
            continue;
        };
        if verbose {
            println!("safe reset: enable detected display {id}");
        }
        if let Err(error) = set_displayplacer_enabled(id, true, mode, verbose) {
            if verbose {
                eprintln!("warning: failed to enable display {id}: {error}");
            }
        } else {
            enabled_any = true;
        }
    }

    if !enabled_any && verbose {
        println!("safe reset: no detected disabled displays to enable");
    }

    Ok(())
}

// True when a saved auto-target is physically connected right now: matched by stable identity
// and IGNORING displayplacer's enabled flag. A display-asleep (DPMS) external is listed as
// enabled:false but still connected, so ignoring the flag keeps it counted; matches_display
// already excludes the built-in and every non-target panel. This is the precise "the reason
// the built-in was auto-off is still present" signal, symmetric with the auto-off trigger.
// Unlike a bare "any non-builtin online" count, it excludes virtual / dummy / KVM panels that
// were never a saved target, so a genuine unplug of the real monitor still restores the
// built-in even if some other non-builtin panel lingers online (round-2 review, I6).
fn any_target_connected(parsed: &ParsedDisplayplacer, targets: &[MonitorTarget]) -> bool {
    parsed
        .displays
        .iter()
        .any(|display| targets.iter().any(|target| target.matches_display(display)))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TargetPresence {
    Connected,
    Absent,
    Unknown,
}

fn target_presence(
    parsed: Option<&ParsedDisplayplacer>,
    targets: Option<&[MonitorTarget]>,
    lost: &[CGDirectDisplayID],
    active: impl Fn(CGDirectDisplayID) -> bool,
) -> TargetPresence {
    let (Some(parsed), Some(targets)) = (parsed, targets) else {
        return TargetPresence::Unknown;
    };
    // Remove notifications can arrive before the list drops its old rows.
    // Only a different, identified, driven display can veto an explicit loss.
    let mut unknown = parsed.displays.is_empty();
    for display in parsed
        .displays
        .iter()
        .filter(|d| !d.is_internal() && !d.remembered_absent)
    {
        if !display.has_stable_identity() && !targets.is_empty() {
            unknown = true;
        }
        if targets.iter().any(|t| t.matches_display(display))
            && (lost.is_empty()
                || (display.is_enabled()
                    && display
                        .contextual_display_id()
                        .is_some_and(|id| !lost.contains(&id) && active(id))))
        {
            return TargetPresence::Connected;
        }
    }
    if unknown {
        TargetPresence::Unknown
    } else {
        TargetPresence::Absent
    }
}

fn corroborated_target(layout: TargetPresence, native: TargetPresence) -> TargetPresence {
    match (layout, native) {
        (TargetPresence::Connected, fresh) => fresh,
        (TargetPresence::Absent, TargetPresence::Connected) => TargetPresence::Unknown,
        _ => layout,
    }
}

fn safety_targets(reason: &str, mode: ActionMode) -> Option<Vec<MonitorTarget>> {
    load_targets()
        .map(|mut targets| {
            if let Err(err) = raw_watch::add_active(&mut targets, mode) {
                log_event(&format!(
                    "safety: reason={reason} raw watch targets unavailable: {err}"
                ));
            }
            targets
        })
        .map_err(|err| {
            log_event(&format!(
                "safety: reason={reason} targets read failed: {err}"
            ))
        })
        .ok()
}

fn restore_after_display_losses(
    ids: &[CGDirectDisplayID],
    mode: ActionMode,
    verbose: bool,
    tunnel_target: Option<&Display>,
) -> AppResult<AutoWatchAction> {
    reconcile_safety("external-loss", ids, mode, verbose, None, tunnel_target)
}

fn restore_internal_safety(mode: ActionMode, verbose: bool) -> AppResult<AutoWatchAction> {
    reconcile_safety("watch", &[], mode, verbose, None, None)
}

fn reconcile_safety(
    reason: &str,
    lost: &[CGDirectDisplayID],
    mode: ActionMode,
    verbose: bool,
    failed_lookup: Option<Box<dyn std::error::Error>>,
    tunnel_target: Option<&Display>,
) -> AppResult<AutoWatchAction> {
    let lid = read_clamshell_state(verbose);
    if lid == ClamshellState::Closed {
        return Ok(AutoWatchAction::None);
    }
    let _lock = recovery_mutation_lock(mode, reason);
    let targets = safety_targets(reason, mode);
    let check = SafetyCheck {
        reason,
        mode,
        verbose,
        lid,
        targets: targets.as_deref(),
        lost,
    };
    if !lost.is_empty() {
        let presence = display_presence();
        if matches!(presence, Ok((false, _))) {
            if builtin_display_active() {
                return Ok(AutoWatchAction::None);
            }
            return check.restore();
        }
    }
    let first = match failed_lookup {
        Some(error) => Err(error),
        None => load_displayplacer_with_timeout(BUILTIN_PROBE_TIMEOUT),
    };
    check.run(first, tunnel_target).map(|(_, action)| action)
}

fn guard(args: Vec<String>) -> AppResult<()> {
    let mut mode = ActionMode::Execute;
    let mut reason = "manual".to_string();
    let mut verbose = true;
    let mut i = 0;

    while i < args.len() {
        match args[i].as_str() {
            "--dry-run" => mode = ActionMode::DryRun,
            "--quiet" => verbose = false,
            "--reason" => {
                i += 1;
                reason = args
                    .get(i)
                    .ok_or("missing value after --reason")?
                    .to_string();
            }
            other => return Err(format!("unknown guard option `{other}`").into()),
        }
        i += 1;
    }

    if reason == "launchd" && mode == ActionMode::Execute {
        if screens::launched() {
            return screens::supervise(verbose);
        }
        return periodic_guard::run(verbose);
    }
    if mode == ActionMode::Execute {
        require_graphics_session()?;
    }
    if handled_prior_restore(&reason, mode, verbose)? {
        return Ok(());
    }
    if pending_wake_restore()?.is_some() {
        run_wake_recovery_once(&reason, mode, verbose)
    } else {
        run_internal_guard_once(&reason, mode, verbose)
    }
}

fn run_internal_guard_once(reason: &str, mode: ActionMode, verbose: bool) -> AppResult<()> {
    let clamshell = read_clamshell_state(verbose);
    check_internal_guard(reason, mode, verbose, clamshell).map(|_| ())
}

fn check_internal_guard(
    reason: &str,
    mode: ActionMode,
    verbose: bool,
    lid: ClamshellState,
) -> AppResult<Option<ParsedDisplayplacer>> {
    if lid == ClamshellState::Closed {
        return Ok(None);
    }
    let _lock = recovery_mutation_lock(mode, reason);
    // An explicit watcher can start between the periodic guard's cache check
    // and this writer lock. Read its live claims at the point of decision.
    let targets = safety_targets(reason, mode);
    let (layout, action) = SafetyCheck {
        reason,
        mode,
        verbose,
        lid,
        targets: targets.as_deref(),
        lost: &[],
    }
    .run(load_displayplacer_with_timeout(BUILTIN_PROBE_TIMEOUT), None)?;
    if verbose {
        println!("guard: reason={reason} action={action:?}");
    }
    Ok(layout)
}

struct SafetyCheck<'a> {
    reason: &'a str,
    mode: ActionMode,
    verbose: bool,
    lid: ClamshellState,
    targets: Option<&'a [MonitorTarget]>,
    lost: &'a [CGDirectDisplayID],
}

impl SafetyCheck<'_> {
    fn run(
        &self,
        mut layout: AppResult<ParsedDisplayplacer>,
        tunnel_target: Option<&Display>,
    ) -> AppResult<(Option<ParsedDisplayplacer>, AutoWatchAction)> {
        let mut recovered_targets = None;
        let mut attempt = 1;
        loop {
            // A removed tunnel can still be reported as active under a new ID.
            // Never use that same monitor as the alternative to restoring the built-in.
            if let (Some(lost), Ok(parsed)) = (tunnel_target, &mut layout) {
                parsed
                    .displays
                    .retain(|d| !automatic_off::same_external_display(d, lost));
            }
            let targets = self.targets.or(recovered_targets.as_deref());
            let target = target_presence(layout.as_ref().ok(), targets, self.lost, display_active);
            if let Err(err) = &layout {
                log_event(&format!(
                    "safety: reason={} attempt={attempt} target={target:?} display lookup failed: {err}",
                    self.reason
                ));
            }
            if let Ok(parsed) = &layout {
                if target == TargetPresence::Unknown {
                    log_event(&format!(
                        "safety: reason={} attempt={attempt} target identity unavailable",
                        self.reason
                    ));
                }
                if self.mode == ActionMode::Execute {
                    remember_internal(parsed);
                }
            }
            // A saved row can outlive an unplug. The resident path must also
            // corroborate that identity against the physical transport.
            // Saved configurations support the same monitor re-enumerating with a new
            // UUID and its original serial. Corroborate the UUID in this candidate
            // snapshot, not an older UUID persisted when it was first selected.
            let candidates = if !screens::client() && target == TargetPresence::Connected {
                layout.as_ref().ok().zip(targets).map(|(parsed, targets)| {
                    parsed
                        .displays
                        .iter()
                        .filter(|d| {
                            !d.remembered_absent && targets.iter().any(|t| t.matches_display(d))
                        })
                        .filter_map(MonitorTarget::from_display)
                        .collect::<Vec<_>>()
                })
            } else {
                None
            };
            let identities = candidates.as_deref().or(targets);
            let observed = if self.reason == "launchd" {
                current_guard_presence(identities, self.lost)
            } else {
                fresh_guard_presence(identities.unwrap_or_default(), self.lost)
            };
            let (external, builtin_online, native_target) = match observed {
                Ok((external, builtin, saved)) => (Some(external), builtin, saved),
                Err(err) => {
                    log_event(&format!(
                        "safety: reason={} fresh display presence failed: {err}",
                        self.reason
                    ));
                    (None, false, TargetPresence::Unknown)
                }
            };
            let original_target = target;
            let target = corroborated_target(target, native_target);
            if target != original_target {
                log_event(&format!(
                    "safety: reason={} layout_target={original_target:?} native_target={native_target:?} external_online={external:?}",
                    self.reason
                ));
            }
            let require_active = panel_off_recorded()
                || !self.lost.is_empty()
                || (original_target == TargetPresence::Connected && target != original_target);
            let builtin = builtin_online && (!require_active || builtin_display_active());
            let presence = (external, builtin);
            match internal_guard_action_for_state(
                self.lid,
                target,
                || presence,
                !self.lost.is_empty(),
                attempt,
            ) {
                GuardAction::None => return Ok((layout.ok(), AutoWatchAction::None)),
                GuardAction::Recheck => {
                    // The physical transport identifies the saved screen even if the desktop
                    // enumerator failed. An arbitrary online screen or a cache cannot veto rescue.
                    if !screens::client()
                        && presence.0 == Some(true)
                        && targets.is_some_and(periodic_guard::live_saved_link)
                    {
                        log_event(&format!(
                            "safety: reason={} retained external-only layout; saved physical link confirmed",
                            self.reason
                        ));
                        return Ok((None, AutoWatchAction::None));
                    }
                    thread::sleep(Duration::from_millis(200));
                    if targets.is_none() {
                        recovered_targets = safety_targets(self.reason, self.mode);
                    }
                    layout = load_displayplacer_with_timeout(BUILTIN_PROBE_TIMEOUT);
                    attempt += 1;
                    continue;
                }
                GuardAction::RestoreInternal => {}
            }
            log_event(&format!(
                "safety: reason={} attempt={attempt} target={target:?} external_online={:?} lost={:?} action=RestoreInternal",
                self.reason, presence.0, self.lost
            ));
            let action = self.restore()?;
            return Ok((layout.ok(), action));
        }
    }

    fn restore(&self) -> AppResult<AutoWatchAction> {
        // The lid may have closed during state queries or while another writer finished.
        if read_clamshell_state(self.verbose) == ClamshellState::Closed {
            return Ok(AutoWatchAction::None);
        }
        if !self.lost.is_empty() && self.mode == ActionMode::Execute {
            mark_external_loss_auto_disable_hold();
        }
        restore_internal_only_safety(self.mode, self.verbose, INTERNAL_RESTORE_ATTEMPTS)?;
        Ok(AutoWatchAction::RestoredInternal)
    }
}

// A clamshell wake is different from periodic idle reconciliation: after the lid is opened,
// an inactive built-in panel is not a legitimate DPMS steady state. Restore it even if the
// pre-sleep external display is still reported as connected, because that report can remain a
// phantom until another hotplug forces WindowServer to rebuild the topology. The post-wake hold
// prevents the watcher from undoing the recovery until that saved target is active or absent.
fn wake_recovery_action_for_state(
    clamshell: ClamshellState,
    aggressive_lid_recovery: bool,
    builtin_active: bool,
) -> GuardAction {
    if clamshell == ClamshellState::Closed || builtin_active || !aggressive_lid_recovery {
        GuardAction::None
    } else {
        GuardAction::RestoreInternal
    }
}

fn try_lock_display_mutation() -> io::Result<fs::File> {
    let path =
        support_file_path(automatic_off::LOCK_NAME).map_err(|e| io::Error::other(e.to_string()))?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)?;
    file.try_lock().map_err(io::Error::from)?;
    Ok(file)
}

// The independent guard can still rescue the panel if a stuck interactive process
// holds the lock. Automatic off always requires the lock and fresh evidence.
fn recovery_mutation_lock(mode: ActionMode, reason: &str) -> Option<fs::File> {
    if mode == ActionMode::DryRun {
        return None;
    }
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match try_lock_display_mutation() {
            Ok(file) => return Some(file),
            Err(error)
                if error.kind() == io::ErrorKind::WouldBlock && Instant::now() < deadline =>
            {
                thread::sleep(Duration::from_millis(50));
            }
            Err(error) => {
                log_event(&format!(
                    "safety: reason={reason} mutation lock unavailable after bounded wait: {error}; checking for an emergency restore"
                ));
                return None;
            }
        }
    }
}

// Unplugging just before sleep can leave both recovery requests armed.
// Once the panel is verified, process the wake in this same pass.
fn handled_prior_restore(reason: &str, mode: ActionMode, verbose: bool) -> AppResult<bool> {
    Ok(
        resume_pending_internal_recovery(reason, mode, verbose)?.is_some()
            && (pending_internal_recovery()? || pending_wake_restore()?.is_none()),
    )
}

fn run_wake_recovery_once(reason: &str, mode: ActionMode, verbose: bool) -> AppResult<()> {
    // The resident guard receives the same wake and can replace a stale
    // reader. Give it first use of the writer lock. If it missed the event
    // the watcher still handles the outstanding request after the grace period.
    if reason == "system-has-powered-on" && screens::client() && pending_wake_restore()?.is_some() {
        let deadline = Instant::now() + WAKE_BUILTIN_GRACE_PERIOD;
        while Instant::now() < deadline {
            thread::sleep(Duration::from_millis(100));
            if pending_wake_restore()?.is_none() {
                return Ok(());
            }
        }
    }
    if handled_prior_restore(reason, mode, verbose)? {
        return Ok(());
    }
    let _lock = recovery_mutation_lock(mode, reason);
    let clamshell = read_clamshell_state(verbose);
    let mut pending = pending_wake_restore()?;
    let wake = periodic_guard::Wake::read();
    if reason == "launchd-lid-wake" && mode == ActionMode::Execute && pending.is_none() {
        if wake.as_ref().is_some_and(|w| w.lid && w.was_acknowledged()) {
            return Ok(());
        }
        // The watcher was absent or missed the event. Keep the repair armed
        // through a failure, a closed lid, or a later change of wake reason.
        let sleep_clamshell = ClamshellState::Unknown;
        if let Err(e) = mark_pending_wake_restore(sleep_clamshell) {
            log_event(&format!(
                "wake-recovery: could not persist inferred lid wake: {e}"
            ));
        }
        pending = Some(PendingWakeRestore { sleep_clamshell });
    }
    let wake_reason_lid = wake
        .as_ref()
        .map(|w| w.lid)
        .unwrap_or_else(|| read_wake_reason_contains_lid(verbose));
    let aggressive_lid_recovery = wake_reason_lid
        || pending
            .map(|pending| pending.sleep_clamshell != ClamshellState::Open)
            .unwrap_or(false);

    if clamshell == ClamshellState::Closed {
        if reason.starts_with("system-") {
            log_event(&format!(
                "wake-recovery: reason={reason} clamshell={clamshell:?} pending={pending:?} wake_reason_lid={wake_reason_lid} action=defer"
            ));
        }
        return Ok(());
    }

    if !aggressive_lid_recovery {
        log_event(&format!(
            "wake-recovery: reason={reason} clamshell={clamshell:?} pending={pending:?} wake_reason_lid={wake_reason_lid} action=normal-guard"
        ));
        let targets = safety_targets(reason, mode);
        SafetyCheck {
            reason,
            mode,
            verbose,
            lid: clamshell,
            targets: targets.as_deref(),
            lost: &[],
        }
        .run(load_displayplacer_with_timeout(BUILTIN_PROBE_TIMEOUT), None)?;
        if mode == ActionMode::Execute {
            clear_pending_wake_restore()?;
        }
        return Ok(());
    }

    // After sleep WindowServer can retain an active-looking row for an unplugged
    // screen. Skipping recovery requires both a freshly driven saved display and
    // live physical-link evidence for that same monitor.
    if mode == ActionMode::Execute
        && clamshell == ClamshellState::Open
        && safety_targets(reason, mode)
            .as_deref()
            .is_some_and(periodic_guard::verified_active_saved_target)
    {
        clear_wake_auto_disable_hold()?;
        clear_pending_wake_restore()?;
        if let Some(wake) = wake {
            wake.acknowledge();
        }
        log_event(&format!(
            "wake-recovery: reason={reason} saved external active on verified physical link; cleared pending restore"
        ));
        return Ok(());
    }

    let builtin_active = if mode == ActionMode::DryRun {
        false
    } else {
        wait_for_builtin_active(WAKE_BUILTIN_GRACE_PERIOD)
    };
    let action = wake_recovery_action_for_state(clamshell, true, builtin_active);
    log_event(&format!(
        "wake-recovery: reason={reason} clamshell={clamshell:?} pending={pending:?} wake_reason_lid={wake_reason_lid} builtin_active={builtin_active} action={action:?}"
    ));

    if action == GuardAction::RestoreInternal {
        if read_clamshell_state(verbose) == ClamshellState::Closed {
            return Ok(());
        }
        restore_internal_only_safety(mode, verbose, INTERNAL_RESTORE_ATTEMPTS)?;
    }

    if mode == ActionMode::Execute {
        // A completed restore already verified the panel, possibly with an
        // independent probe because the worker missed the change. That same
        // worker cannot overrule the result and restart recovery every tick.
        if action != GuardAction::RestoreInternal && !builtin_display_active() {
            return Err("wake recovery completed without an active built-in display".into());
        }
        if aggressive_lid_recovery {
            mark_wake_auto_disable_hold()?;
        }
        clear_pending_wake_restore()?;
        if let Some(wake) = wake {
            wake.acknowledge();
        }
        log_event(&format!(
            "wake-recovery: builtin active; cleared pending restore; auto_disable_hold={aggressive_lid_recovery}"
        ));
    }
    Ok(())
}

fn restore_internal_only_safety(mode: ActionMode, verbose: bool, attempts: u32) -> AppResult<()> {
    if mode == ActionMode::DryRun {
        return perform_verified_internal_restore(mode, verbose, attempts);
    }
    let recover = || {
        periodic_guard::forget_pre_restore_link();
        automatic_off::invalidate_pending_off();
        let attempts = if screens::client() && !allow_rescue_step(RescueStep::InitialBurst) {
            1
        } else {
            attempts
        };
        perform_verified_internal_restore(mode, verbose, attempts)?;
        remove_support_file(PANEL_OFF)
    };
    match support_file_path(PENDING_INTERNAL_RECOVERY) {
        Ok(path) => with_internal_recovery_intent(&path, recover),
        Err(error) => {
            log_event(&format!("safety: cannot persist recovery intent: {error}"));
            recover()
        }
    }
}

fn perform_verified_internal_restore(
    mode: ActionMode,
    verbose: bool,
    attempts: u32,
) -> AppResult<()> {
    if let Err(error) = redetect_for_recovery(mode, verbose) {
        log_event(&format!(
            "restore-internal: display redetection failed: {error}; trying native enable"
        ));
    }
    // The retry path returns success only after verification (or a dry run).
    let Err(native_error) = enable_internal_with_retry(None, attempts, mode, verbose) else {
        return Ok(());
    };
    if verbose {
        eprintln!("warning: native internal restore failed: {native_error}");
    }

    // The worker may be wedged or have missed a change. Keep the independent
    // last-resort path usable even when the socket cannot answer at all.
    check_recovery_lid()?;
    if screens::client() {
        if !allow_rescue_step(RescueStep::LastResort) {
            return Err(native_error);
        }
        log_event("emergency fallback: native restore unverified, checking independent state");
        if independently_confirm_panel() {
            return Ok(());
        }
    }
    let parsed = independent_layout(Duration::from_secs(2)).map_err(|error| {
        format!("could not verify internal restore after native result {native_error}: {error}")
    })?;
    if mode == ActionMode::Execute {
        remember_internal(&parsed);
    }

    let internal = parsed.displays.iter().find(|display| display.is_internal());
    let fallback_error = if let Some(id) = internal.and_then(Display::stable_id) {
        independent_set(id, true, mode, verbose)
            .err()
            .map(|error| error.to_string())
    } else {
        Some("displayplacer did not report the built-in display".to_string())
    };

    if mode == ActionMode::DryRun {
        return Ok(());
    }
    if wait_for_builtin_active(INTERNAL_RESTORE_VERIFY_TIMEOUT)
        || (screens::client() && independently_confirm_panel())
    {
        return Ok(());
    }

    Err(format!(
        "internal restore did not produce an active built-in display (native: {native_error}; displayplacer: {})",
        fallback_error.as_deref().unwrap_or("ok but inactive")
    )
    .into())
}

fn independently_confirm_panel() -> bool {
    if !independent_builtin_active() {
        return false;
    }
    // Replacing the reader cannot help indefinitely if every new reader
    // still disagrees. Leave the replacement able to observe a late panel.
    if allow_rescue_step(RescueStep::RefreshReader) {
        screens::report_active_panel();
    }
    true
}

// A failed identity lookup cannot prove a disconnect. Allow one same-pass recheck if
// a usable external is still possible. A verified screenless desktop or a loss event
// goes directly to recovery. A virtual screen cannot defer that recovery indefinitely.
fn internal_guard_action_for_state(
    clamshell: ClamshellState,
    target: TargetPresence,
    read_presence: impl FnOnce() -> (Option<bool>, bool),
    loss: bool,
    attempt: u8,
) -> GuardAction {
    if clamshell == ClamshellState::Closed || target == TargetPresence::Connected {
        return GuardAction::None;
    }
    let (external, builtin) = read_presence();
    if builtin {
        GuardAction::None
    } else if target == TargetPresence::Unknown && external != Some(false) && !loss && attempt == 1
    {
        GuardAction::Recheck
    } else {
        GuardAction::RestoreInternal
    }
}

fn read_clamshell_state(verbose: bool) -> ClamshellState {
    read_clamshell_state_with_timeout(Duration::from_secs(1), verbose)
}

fn read_clamshell_state_with_timeout(timeout: Duration, verbose: bool) -> ClamshellState {
    match run_command_with_timeout(
        "ioreg",
        &["-r", "-k", "AppleClamshellState", "-d", "4"],
        timeout,
    ) {
        Ok(output) => {
            let body = String::from_utf8_lossy(&output.stdout);
            if body.contains("\"AppleClamshellState\" = Yes") {
                ClamshellState::Closed
            } else if body.contains("\"AppleClamshellState\" = No") {
                ClamshellState::Open
            } else {
                ClamshellState::Unknown
            }
        }
        Err(error) => {
            if verbose {
                eprintln!("warning: clamshell state unavailable: {error}");
            }
            ClamshellState::Unknown
        }
    }
}

fn wake_reason_output_contains_lid(body: &str) -> bool {
    body.lines()
        .find(|line| line.contains("\"Wake Reason\""))
        .and_then(|line| line.split_once('=').map(|(_, value)| value))
        .map(|value| {
            value
                .split(|character: char| !character.is_ascii_alphanumeric())
                .any(|token| token.eq_ignore_ascii_case("lid"))
        })
        .unwrap_or(false)
}

fn read_wake_reason_contains_lid(verbose: bool) -> bool {
    match run_command_with_timeout(
        "ioreg",
        &["-r", "-k", "Wake Reason", "-d", "4"],
        Duration::from_secs(1),
    ) {
        Ok(output) => wake_reason_output_contains_lid(&String::from_utf8_lossy(&output.stdout)),
        Err(error) => {
            if verbose {
                eprintln!("warning: wake reason unavailable: {error}");
            }
            false
        }
    }
}

fn start_power_event_source(
    watch_links: bool,
) -> AppResult<(Receiver<PowerEvent>, PowerEventRegistration)> {
    let (tx, rx) = mpsc::channel();
    let queue =
        unsafe { dispatch_queue_create(c"com.stargt.displayed.power".as_ptr(), std::ptr::null()) };
    if queue.is_null() {
        return Err("could not create power notification queue".into());
    }
    let mut registration = PowerEventRegistration {
        sender: Box::into_raw(Box::new(tx)),
        links: Vec::new(),
        notification_port: std::ptr::null_mut(),
        notifier: 0,
        root_port: 0,
        queue,
    };
    registration.root_port = unsafe {
        IORegisterForSystemPower(
            registration.sender.cast(),
            &mut registration.notification_port,
            power_event_callback,
            &mut registration.notifier,
        )
    };
    if registration.root_port == 0 || registration.notification_port.is_null() {
        return Err("IORegisterForSystemPower failed".into());
    }
    POWER_ROOT_PORT.store(registration.root_port, Ordering::SeqCst);
    if watch_links && let Err(e) = physical_link::subscribe(&mut registration) {
        log_event(&format!("guard: {e}, keeping periodic recovery"));
    }
    unsafe {
        IONotificationPortSetDispatchQueue(registration.notification_port, queue);
    }
    Ok((rx, registration))
}

unsafe extern "C" fn power_event_callback(
    refcon: *mut std::ffi::c_void,
    _service: IoService,
    message_type: Natural,
    message_argument: *mut std::ffi::c_void,
) {
    let root_port = POWER_ROOT_PORT.load(Ordering::SeqCst);
    if message_type == K_IO_MESSAGE_CAN_SYSTEM_SLEEP {
        if root_port != 0 {
            let _ = unsafe { IOAllowPowerChange(root_port, message_argument as isize) };
        }
        return;
    }

    if matches!(
        message_type,
        K_IO_MESSAGE_SYSTEM_WILL_SLEEP
            | K_IO_MESSAGE_SYSTEM_WILL_POWER_ON
            | K_IO_MESSAGE_SYSTEM_HAS_POWERED_ON
    ) {
        DISPLAY_GENERATION.fetch_add(1, Ordering::AcqRel);
    }
    if message_type == K_IO_MESSAGE_SYSTEM_WILL_SLEEP {
        let clamshell = read_clamshell_state_with_timeout(SLEEP_CLAMSHELL_PROBE_TIMEOUT, false);
        match mark_pending_wake_restore(clamshell) {
            Ok(()) => log_event(&format!(
                "power: SystemWillSleep clamshell={clamshell:?} — armed wake restore"
            )),
            Err(error) => log_event(&format!(
                "power: SystemWillSleep clamshell={clamshell:?} — failed to arm wake restore: {error}"
            )),
        }
        // Never run display configuration synchronously from this callback. On lid close the
        // private CGS transaction can block for about ten seconds and still fail, delaying
        // sleep without improving the layout. Persist the recovery intent above, acknowledge
        // immediately, and let the powered-on path verify and restore the panel.
        if root_port != 0 {
            let _ = unsafe { IOAllowPowerChange(root_port, message_argument as isize) };
        }
        return;
    }

    if refcon.is_null() {
        return;
    }
    let sender = unsafe { &*(refcon as *const mpsc::Sender<PowerEvent>) };
    match message_type {
        K_IO_MESSAGE_SYSTEM_WILL_POWER_ON => {
            let _ = sender.send(PowerEvent::SystemWillPowerOn);
        }
        K_IO_MESSAGE_SYSTEM_HAS_POWERED_ON => {
            let _ = sender.send(PowerEvent::SystemHasPoweredOn);
        }
        _ => {}
    }
}

fn install_guard(args: Vec<String>) -> AppResult<()> {
    let mut interval = DEFAULT_GUARD_INTERVAL_SECS;
    let mut load = true;
    let mut mode = ActionMode::Execute;
    let mut i = 0;

    while i < args.len() {
        match args[i].as_str() {
            "--interval" => {
                i += 1;
                interval = args
                    .get(i)
                    .ok_or("missing value after --interval")?
                    .parse::<u64>()?
                    .max(5);
            }
            "--no-load" => load = false,
            "--dry-run" => mode = ActionMode::DryRun,
            other => return Err(format!("unknown install-guard option `{other}`").into()),
        }
        i += 1;
    }

    let exe = env::current_exe()?.canonicalize()?;
    let launch_agents = launch_agents_dir()?;
    let logs_dir = logs_dir()?;
    let guard_plist = launch_agents.join(format!("{GUARD_LABEL}.plist"));

    let guard_body = launch_agent_plist(
        GUARD_LABEL,
        &[
            exe.to_string_lossy().as_ref(),
            "guard",
            "--reason",
            "launchd",
            "--quiet",
        ],
        Some(interval),
        false,
        &logs_dir.join("displayed-guard.log"),
        &logs_dir.join("displayed-guard.err.log"),
        &guard_environment_path(),
    );

    if mode == ActionMode::DryRun {
        println!("dry-run: write {}", guard_plist.display());
        println!("{guard_body}");
    } else {
        fs::create_dir_all(&launch_agents)?;
        fs::create_dir_all(&logs_dir)?;
        fs::write(&guard_plist, guard_body)?;
        println!("installed {}", guard_plist.display());
    }

    if load {
        load_launch_agent(GUARD_LABEL, &guard_plist, mode)?;
    }

    Ok(())
}

fn uninstall_guard(args: Vec<String>) -> AppResult<()> {
    let mut unload = true;
    let mut mode = ActionMode::Execute;
    let mut i = 0;

    while i < args.len() {
        match args[i].as_str() {
            "--no-unload" => unload = false,
            "--dry-run" => mode = ActionMode::DryRun,
            other => return Err(format!("unknown uninstall-guard option `{other}`").into()),
        }
        i += 1;
    }

    let launch_agents = launch_agents_dir()?;
    let guard_plist = launch_agents.join(format!("{GUARD_LABEL}.plist"));

    if unload {
        unload_launch_agent(GUARD_LABEL, mode)?;
        if mode == ActionMode::Execute {
            screens::remove_inactive_socket()?;
        }
    }

    if mode == ActionMode::DryRun {
        println!("dry-run: remove {}", guard_plist.display());
    } else if guard_plist.exists() {
        fs::remove_file(&guard_plist)?;
        println!("removed {}", guard_plist.display());
    }

    Ok(())
}

fn guard_environment_path() -> String {
    // The guard shells out to `displayplacer` (typically under Homebrew). launchd runs
    // agents with a minimal PATH that omits /opt/homebrew/bin, so bake a usable PATH into
    // the plist: Homebrew locations, the install-time PATH, then standard system dirs.
    let mut dirs: Vec<String> = vec![
        "/opt/homebrew/bin".to_string(),
        "/usr/local/bin".to_string(),
    ];
    if let Ok(existing) = env::var("PATH") {
        for dir in existing.split(':').filter(|dir| !dir.is_empty()) {
            if !dirs.iter().any(|known| known == dir) {
                dirs.push(dir.to_string());
            }
        }
    }
    for fallback in ["/usr/bin", "/bin", "/usr/sbin", "/sbin"] {
        if !dirs.iter().any(|known| known == fallback) {
            dirs.push(fallback.to_string());
        }
    }
    dirs.join(":")
}

fn launch_agent_plist(
    label: &str,
    arguments: &[&str],
    start_interval: Option<u64>,
    keep_alive: bool,
    stdout_path: &std::path::Path,
    stderr_path: &std::path::Path,
    path_env: &str,
) -> String {
    let mut body = String::new();
    body.push_str("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n");
    body.push_str("<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n");
    body.push_str("<plist version=\"1.0\">\n<dict>\n");
    body.push_str("  <key>Label</key>\n");
    body.push_str(&format!("  <string>{}</string>\n", xml_escape(label)));
    body.push_str("  <key>ProgramArguments</key>\n  <array>\n");
    for argument in arguments {
        body.push_str(&format!("    <string>{}</string>\n", xml_escape(argument)));
    }
    body.push_str("  </array>\n");
    if !path_env.is_empty() {
        body.push_str("  <key>EnvironmentVariables</key>\n  <dict>\n");
        body.push_str("    <key>PATH</key>\n");
        body.push_str(&format!("    <string>{}</string>\n", xml_escape(path_env)));
        body.push_str("  </dict>\n");
    }
    body.push_str("  <key>RunAtLoad</key>\n  <true/>\n");
    if keep_alive {
        body.push_str("  <key>KeepAlive</key>\n  <true/>\n");
    }
    if let Some(interval) = start_interval {
        body.push_str("  <key>StartInterval</key>\n");
        body.push_str(&format!("  <integer>{interval}</integer>\n"));
    }
    body.push_str("  <key>LimitLoadToSessionType</key>\n  <string>Aqua</string>\n");
    body.push_str("  <key>StandardOutPath</key>\n");
    body.push_str(&format!(
        "  <string>{}</string>\n",
        xml_escape(&stdout_path.to_string_lossy())
    ));
    body.push_str("  <key>StandardErrorPath</key>\n");
    body.push_str(&format!(
        "  <string>{}</string>\n",
        xml_escape(&stderr_path.to_string_lossy())
    ));
    body.push_str("</dict>\n</plist>\n");
    body
}

fn xml_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

fn launch_agents_dir() -> AppResult<PathBuf> {
    Ok(home_dir()?.join("Library").join("LaunchAgents"))
}

fn logs_dir() -> AppResult<PathBuf> {
    Ok(home_dir()?.join("Library").join("Logs"))
}

fn home_dir() -> AppResult<PathBuf> {
    env::var_os("HOME")
        .map(PathBuf::from)
        .ok_or_else(|| "HOME is not set".into())
}

// Append a timestamped line to the persistent event log. Best-effort and silent on
// failure: the interactive TUI runs in raw mode and the launchd guard runs with
// --quiet, so neither can use stdout/stderr. A file is the only durable trace of what
// the watcher/guard saw and did across a sleep/wake when nobody is watching the screen.
#[cfg(test)]
fn log_event(message: &str) {
    eprintln!("{message}");
}

#[cfg(not(test))]
fn log_event(message: &str) {
    let Ok(dir) = logs_dir() else {
        return;
    };
    if fs::create_dir_all(&dir).is_err() {
        return;
    }
    let stamp = unix_timestamp().unwrap_or(0);
    if let Ok(mut file) = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join(EVENT_LOG_FILE_NAME))
    {
        let _ = file.write_all(format!("{stamp} {message}\n").as_bytes());
    }
}

fn load_launch_agent(label: &str, plist: &std::path::Path, mode: ActionMode) -> AppResult<()> {
    if mode == ActionMode::DryRun {
        println!("dry-run: launchctl bootstrap gui/<uid> {}", plist.display());
        return Ok(());
    }

    unload_launch_agent(label, mode)?;
    let domain = launchd_gui_domain()?;
    run_launchctl(&["bootstrap", &domain, &plist.to_string_lossy()])?;
    // RunAtLoad starts the resident worker. A forced kickstart here would
    // immediately retire its newly opened WindowServer connection.
    println!("loaded {domain}/{label}");
    Ok(())
}

fn unload_launch_agent(label: &str, mode: ActionMode) -> AppResult<()> {
    if mode == ActionMode::DryRun {
        println!("dry-run: launchctl bootout gui/<uid>/{label}");
        return Ok(());
    }

    let domain = launchd_gui_domain()?;
    let service = format!("{domain}/{label}");
    let _ = Command::new("launchctl")
        .args(["bootout", &service])
        .output();
    Ok(())
}

fn launchd_gui_domain() -> AppResult<String> {
    let output = run_command_with_timeout("id", &["-u"], Duration::from_secs(1))?;
    if !output.status.success() {
        return Err("id -u failed".into());
    }
    let uid = String::from_utf8_lossy(&output.stdout).trim().to_string();
    Ok(format!("gui/{uid}"))
}

fn run_launchctl(arguments: &[&str]) -> AppResult<()> {
    let output = Command::new("launchctl").args(arguments).output()?;
    if output.status.success() {
        return Ok(());
    }
    Err(format!(
        "launchctl {} failed with status {}:\n{}{}",
        arguments.join(" "),
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
    .into())
}

fn load_targets() -> AppResult<Vec<MonitorTarget>> {
    let Some(raw) = read_support_file(TARGETS_FILE_NAME)? else {
        return Ok(Vec::new());
    };

    let mut targets = Vec::new();
    for line in raw.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(target) = parse_target_line(line) {
            targets.push(target);
        }
    }
    Ok(targets)
}

fn save_targets(targets: &[MonitorTarget]) -> AppResult<()> {
    if targets.is_empty() {
        remove_support_file(TARGETS_FILE_NAME)?;
        return Ok(());
    }

    let mut body = String::new();
    for target in targets {
        body.push_str(&target_to_line(target));
        body.push('\n');
    }
    write_support_file(TARGETS_FILE_NAME, &body)?;
    Ok(())
}

fn parse_target_line(line: &str) -> Option<MonitorTarget> {
    let mut target = MonitorTarget {
        contextual_id: None,
        serial_id: None,
        persistent_id: None,
        display_type: None,
        resolution: None,
        label: "saved display".to_string(),
    };

    for field in line.split('\t') {
        let Some((key, value)) = field.split_once('=') else {
            continue;
        };
        let value = decode_field(value);
        match key {
            "contextual" => target.contextual_id = non_empty(value),
            "serial" => target.serial_id = non_empty(value),
            "persistent" => target.persistent_id = non_empty(value),
            "type" => target.display_type = non_empty(value),
            "resolution" => target.resolution = non_empty(value),
            "label" => {
                if !value.is_empty() {
                    target.label = value;
                }
            }
            _ => {}
        }
    }

    if !target.has_stable_identity() {
        None
    } else {
        Some(target)
    }
}

fn target_to_line(target: &MonitorTarget) -> String {
    let mut fields = Vec::new();
    push_target_field(&mut fields, "contextual", target.contextual_id.as_deref());
    push_target_field(&mut fields, "serial", target.serial_id.as_deref());
    push_target_field(&mut fields, "persistent", target.persistent_id.as_deref());
    push_target_field(&mut fields, "type", target.display_type.as_deref());
    push_target_field(&mut fields, "resolution", target.resolution.as_deref());
    push_target_field(&mut fields, "label", Some(&target.label));
    fields.join("\t")
}

fn push_target_field(fields: &mut Vec<String>, key: &str, value: Option<&str>) {
    if let Some(value) = value {
        fields.push(format!("{key}={}", encode_field(value)));
    }
}

fn encode_field(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('\t', "\\t")
        .replace('\n', "\\n")
}

fn decode_field(value: &str) -> String {
    let mut decoded = String::new();
    let mut escaped = false;
    for ch in value.chars() {
        if escaped {
            match ch {
                't' => decoded.push('\t'),
                'n' => decoded.push('\n'),
                '\\' => decoded.push('\\'),
                other => {
                    decoded.push('\\');
                    decoded.push(other);
                }
            }
            escaped = false;
        } else if ch == '\\' {
            escaped = true;
        } else {
            decoded.push(ch);
        }
    }
    if escaped {
        decoded.push('\\');
    }
    decoded
}

fn non_empty(value: String) -> Option<String> {
    if value.is_empty() { None } else { Some(value) }
}

fn toggle_target_for_display(display: &Display) -> AppResult<bool> {
    let target = MonitorTarget::from_display(display)
        .ok_or("selected display cannot be used as an auto target")?;
    let mut targets = load_targets()?;

    if let Some(index) = targets
        .iter()
        .position(|candidate| candidate.same_identity(&target))
    {
        targets.remove(index);
        save_targets(&targets)?;
        Ok(false)
    } else {
        targets.push(target);
        save_targets(&targets)?;
        remember_display_metadata(display)?;
        Ok(true)
    }
}

fn apply_interactive_display_recovery(
    targets: &[MonitorTarget],
    mode: ActionMode,
    force: bool,
    verbose: bool,
) -> AppResult<AutoWatchAction> {
    if targets.is_empty() {
        apply_no_enabled_display_safety(mode, verbose)
    } else {
        // Target recovery already requests a restore when neither a target
        // nor the built-in is enabled, including the all-displays-off case.
        apply_watch_targets(targets, mode, force, verbose)
    }
}

fn apply_no_enabled_display_safety(mode: ActionMode, verbose: bool) -> AppResult<AutoWatchAction> {
    let parsed = match load_displayplacer_for_auto_watch(mode, verbose)? {
        Ok(parsed) => parsed,
        Err(action) => return Ok(action),
    };
    remember_internal(&parsed);

    match no_enabled_display_safety_action_for_state(&parsed) {
        AutoWatchAction::RestoredInternal => restore_internal_safety(mode, verbose),
        AutoWatchAction::None => Ok(AutoWatchAction::None),
        AutoWatchAction::DisabledInternal => Ok(AutoWatchAction::None),
    }
}

fn apply_watch_targets(
    targets: &[MonitorTarget],
    mode: ActionMode,
    force: bool,
    verbose: bool,
) -> AppResult<AutoWatchAction> {
    if targets.is_empty() {
        return Ok(AutoWatchAction::None);
    }

    let parsed = match load_displayplacer_for_auto_watch(mode, verbose)? {
        Ok(parsed) => parsed,
        Err(action) => return Ok(action),
    };
    remember_internal(&parsed);

    apply_watch_targets_from_snapshot(&parsed, targets, mode, force, verbose)
}

fn apply_watch_targets_from_snapshot(
    parsed: &ParsedDisplayplacer,
    targets: &[MonitorTarget],
    mode: ActionMode,
    force: bool,
    verbose: bool,
) -> AppResult<AutoWatchAction> {
    if targets.is_empty() {
        return Ok(AutoWatchAction::None);
    }
    let candidates: Vec<_> = parsed
        .displays
        .iter()
        .filter(|d| {
            !d.remembered_absent && d.is_enabled() && targets.iter().any(|t| t.matches_display(d))
        })
        .collect();
    apply_auto_watch_action(parsed, &candidates, true, mode, force, verbose)
}

fn apply_auto_watch_action(
    parsed: &ParsedDisplayplacer,
    candidates: &[&Display],
    saved: bool,
    mode: ActionMode,
    force: bool,
    verbose: bool,
) -> AppResult<AutoWatchAction> {
    let action = auto_watch_action_for_state(parsed, !candidates.is_empty(), false);
    if action == AutoWatchAction::DisabledInternal {
        return automatic_off::disable(candidates, saved, mode, force, verbose);
    }
    if saved && mode == ActionMode::Execute && wake_auto_disable_hold()? {
        automatic_off::release_settled_wake_hold()?;
    }
    if action == AutoWatchAction::RestoredInternal {
        return restore_internal_safety(mode, verbose);
    }
    Ok(AutoWatchAction::None)
}

fn load_displayplacer_for_auto_watch(
    mode: ActionMode,
    verbose: bool,
) -> AppResult<Result<ParsedDisplayplacer, AutoWatchAction>> {
    if let Some(action) = resume_pending_internal_recovery("watch", mode, verbose)? {
        return Ok(Err(action));
    }
    match load_displayplacer_with_timeout(BUILTIN_PROBE_TIMEOUT) {
        Ok(parsed) => Ok(Ok(parsed)),
        Err(error) => Ok(Err(reconcile_safety(
            "watch-list",
            &[],
            mode,
            verbose,
            Some(error),
            None,
        )?)),
    }
}

fn display_is_builtin(display: CGDirectDisplayID) -> bool {
    if screens::client() {
        return current_builtin_display_id() == Some(display);
    }
    unsafe { CGDisplayIsBuiltin(display) != 0 }
}

fn online_display_ids() -> Vec<CGDirectDisplayID> {
    query_online_display_ids().unwrap_or_default()
}

fn query_online_display_ids() -> AppResult<Vec<CGDirectDisplayID>> {
    let mut ids = [0 as CGDirectDisplayID; 32];
    let mut count: u32 = 0;
    let status = unsafe { CGGetOnlineDisplayList(ids.len() as u32, ids.as_mut_ptr(), &mut count) };
    if status != 0 {
        return Err(format!("CGGetOnlineDisplayList failed: {status}").into());
    }
    Ok(ids[..count as usize].to_vec())
}

fn online_display_activity() -> Vec<(CGDirectDisplayID, bool)> {
    if screens::client() {
        let mut ids = screens::layout()
            .map(|layout| {
                layout
                    .displays
                    .iter()
                    .filter_map(|d| Some((d.contextual_display_id()?, d.is_enabled())))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        ids.sort_unstable();
        return ids;
    }
    let mut ids = online_display_ids();
    ids.sort_unstable();
    ids.into_iter()
        .map(|id| {
            // displayplacer also reports a display in a mirror set as enabled.
            let enabled =
                display_active_in_process(id) || unsafe { CGDisplayIsInMirrorSet(id) != 0 };
            (id, enabled)
        })
        .collect()
}

// Resolve the built-in display's *current* CGDirectDisplayID from the live online list.
// macOS reassigns CGDirectDisplayIDs across deep sleep / reconnect, so a remembered
// contextual id can address the wrong display or none at all, which makes the native
// enable a silent no-op and leaves the panel dark. The live id is authoritative.
fn current_builtin_display_id() -> Option<CGDirectDisplayID> {
    if screens::client() {
        return screens::builtin(false).ok().flatten();
    }
    online_display_ids()
        .into_iter()
        .find(|&id| display_is_builtin(id))
}

fn builtin_display_active_in_process() -> bool {
    current_builtin_display_id()
        .map(display_active_in_process)
        .unwrap_or(false)
}

fn display_active_in_process(display_id: CGDirectDisplayID) -> bool {
    unsafe { CGDisplayIsActive(display_id) != 0 }
}

fn probe_display_active(display_id: CGDirectDisplayID) -> AppResult<bool> {
    probe_active(Some(display_id), None)
}

// A contextual ID may point at a different display after reconfiguration. This
// probe binds identity and activity to the very same ID in one fresh process.
// A guard without a layout may look up the stable identity among all online IDs.
fn current_target_active(id: Option<CGDirectDisplayID>, target: &MonitorTarget) -> AppResult<bool> {
    if screens::client() {
        return screens::active(id, Some(target));
    }
    Ok(query_online_display_ids()?.into_iter().any(|current| {
        id.is_none_or(|wanted| wanted == current)
            && !display_is_builtin(current)
            && display_active_in_process(current)
            && target.matches_tunnel_identity(&current_external_identity(current))
    }))
}

fn probe_active(id: Option<CGDirectDisplayID>, target: Option<&MonitorTarget>) -> AppResult<bool> {
    if screens::client() {
        return screens::active(id, target);
    }
    let executable = env::current_exe()?;
    let probe = executable.to_str().ok_or("invalid display probe path")?;
    let id = id.map_or_else(|| "any".into(), |id| id.to_string());
    let serialized = target.map(target_to_line);
    let mut args = vec!["__probe-display-active", &id];
    if let Some(row) = serialized.as_deref() {
        args.push(row);
    }
    let output = run_command_with_timeout(probe, &args, BUILTIN_PROBE_TIMEOUT)?;
    match output.status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => Err(format!("active display probe for {id} failed: {}", output.status).into()),
    }
}

fn display_active(display_id: CGDirectDisplayID) -> bool {
    probe_display_active(display_id).unwrap_or(false)
}

// A missed sleep-time unplug left the old TUI's positive panel state stale
// on 2026-07-14. The worker rejects pre-wake observations. Never fall back to
// a watcher's own cached state if verification fails.
fn builtin_display_active() -> bool {
    if screens::client() {
        // A polling loop must not create a new WindowServer connection per
        // miss. Independent verification belongs to the armed rescue path.
        return screens::verified_panel().unwrap_or(false);
    }
    independent_builtin_active()
}

fn independent_builtin_active() -> bool {
    let probe = env::current_exe()
        .ok()
        .and_then(|exe| exe.to_str().map(String::from));
    let Some(probe) = probe else {
        return false;
    };
    match run_command_with_timeout(&probe, &["__probe-builtin-active"], BUILTIN_PROBE_TIMEOUT) {
        Ok(output) => output.status.success(),
        Err(_) => false,
    }
}

// Classify the fresh online display list into (external_present, builtin_present). "Online"
// is WindowServer's current desktop membership, so a display-asleep panel still counts (idle
// DPMS does not drop it) while an unplugged or disabled panel does not.
#[repr(C)]
struct DisplayUuidBytes {
    bytes: [u8; 16],
}

#[link(name = "ColorSync", kind = "framework")]
unsafe extern "C" {
    fn CGDisplayCreateUUIDFromDisplayID(id: CGDirectDisplayID) -> *const std::ffi::c_void;
}
#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFUUIDGetUUIDBytes(uuid: *const std::ffi::c_void) -> DisplayUuidBytes;
}
#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGDisplaySerialNumber(id: CGDirectDisplayID) -> u32;
}

fn current_external_identity(id: CGDirectDisplayID) -> Display {
    let uuid = unsafe { CGDisplayCreateUUIDFromDisplayID(id) };
    let persistent_id = if uuid.is_null() {
        None
    } else {
        let bytes = unsafe { CFUUIDGetUUIDBytes(uuid) }.bytes;
        unsafe { CFRelease(uuid) };
        let hex = u128::from_be_bytes(bytes);
        let s = format!("{hex:032x}");
        Some(format!(
            "{}-{}-{}-{}-{}",
            &s[..8],
            &s[8..12],
            &s[12..16],
            &s[16..20],
            &s[20..]
        ))
    };
    let serial = unsafe { CGDisplaySerialNumber(id) };
    Display {
        persistent_id,
        serial_id: (serial != 0 && serial != u32::MAX).then(|| format!("s{serial}")),
        contextual_id: Some(id.to_string()),
        ..Display::default()
    }
}

fn current_guard_presence(
    targets: Option<&[MonitorTarget]>,
    lost: &[CGDirectDisplayID],
) -> AppResult<(bool, bool, TargetPresence)> {
    if screens::client() {
        return screens::presence(targets, lost);
    }
    let screens = query_online_display_ids()?.into_iter().map(|id| {
        let mut display = current_external_identity(id);
        if display_is_builtin(id) {
            display.display_type = Some("built in".into());
        }
        (display, display_active_in_process(id))
    });
    Ok(classify_guard_presence(targets, lost, screens))
}

fn classify_guard_presence(
    targets: Option<&[MonitorTarget]>,
    lost: &[u32],
    screens: impl Iterator<Item = (Display, bool)>,
) -> (bool, bool, TargetPresence) {
    let mut builtin = false;
    let mut external = false;
    let mut matched = false;
    let mut unknown = targets.is_none();
    for (display, active) in screens {
        let Some(id) = display.contextual_display_id() else {
            continue;
        };
        if display.is_internal() {
            builtin = true;
            continue;
        }
        external = true;
        if lost.contains(&id) || (!lost.is_empty() && !active) {
            continue;
        }
        if !display.has_stable_identity() {
            unknown = true;
        }
        if let Some(targets) = targets {
            matched |= targets.iter().any(|target| {
                // Display IDs can be reused by a virtual device. Prefer a pair of
                // comparable persistent IDs; a shared serial must not override a mismatch.
                match (
                    normalized_persistent_identity(target.persistent_id.as_deref()),
                    normalized_persistent_identity(display.persistent_id.as_deref()),
                ) {
                    (Some(saved), Some(observed)) => saved == observed,
                    _ => target.matches_display(&display),
                }
            });
        }
    }
    let saved = if matched {
        TargetPresence::Connected
    } else if unknown && external {
        TargetPresence::Unknown
    } else {
        TargetPresence::Absent
    };
    (external, builtin, saved)
}

fn fresh_guard_presence(
    targets: &[MonitorTarget],
    lost: &[CGDirectDisplayID],
) -> AppResult<(bool, bool, TargetPresence)> {
    if screens::client() {
        return screens::presence(Some(targets), lost);
    }
    let executable = env::current_exe()?;
    let lost = lost
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(",");
    let identity_args: Vec<_> = targets.iter().map(target_to_line).collect();
    let mut args = vec!["__probe-guard-presence", &lost];
    args.extend(identity_args.iter().map(String::as_str));
    let result = run_command_with_timeout(
        executable.to_str().ok_or("invalid executable path")?,
        &args,
        BUILTIN_PROBE_TIMEOUT,
    )?;
    if !result.status.success() {
        return Err(format!(
            "guard display probe exited {}: {}",
            result.status,
            String::from_utf8_lossy(&result.stderr).trim()
        )
        .into());
    }
    let text = std::str::from_utf8(&result.stdout)?.trim();
    let fields: Vec<_> = text.split_whitespace().collect();
    match fields.as_slice() {
        [external @ ("1" | "0"), builtin @ ("1" | "0"), target] => {
            let target = match *target {
                "Connected" => TargetPresence::Connected,
                "Absent" => TargetPresence::Absent,
                "Unknown" => TargetPresence::Unknown,
                _ => return Err(format!("invalid guard probe result: {text:?}").into()),
            };
            Ok((*external == "1", *builtin == "1", target))
        }
        _ => Err(format!("invalid guard probe result: {text:?}").into()),
    }
}

fn classify_online_presence() -> AppResult<(bool, bool)> {
    let mut external = false;
    let mut builtin = false;
    for id in query_online_display_ids()? {
        if display_is_builtin(id) {
            builtin = true;
        } else {
            external = true;
        }
    }
    Ok((external, builtin))
}

// (external_present, builtin_present) from a freshly spawned probe of the CoreGraphics online
// list. A fresh process is mandatory: a long-lived caller's per-process snapshot can keep
// listing a panel that an unplug-during-sleep already dropped, a false positive that once
// vetoed every restore (incident of 2026-07-14). run_internal_guard_once and
// restore_internal_safety are both called from the long-lived watcher, so they must not
// trust their own snapshot.
//
// Preserve a failed or malformed probe as unknown so recovery can distinguish it from a
// verified absence of every online screen.
fn display_presence() -> AppResult<(bool, bool)> {
    if screens::client() {
        return screens::presence(None, &[]).map(|(external, builtin, _)| (external, builtin));
    }
    let probe = env::current_exe()?;
    let output = run_command_with_timeout(
        probe.to_str().ok_or("invalid probe executable path")?,
        &["__probe-display-presence"],
        BUILTIN_PROBE_TIMEOUT,
    )?;
    if !output.status.success() {
        return Err(format!(
            "display presence probe exited {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        )
        .into());
    }
    match std::str::from_utf8(&output.stdout)?.trim() {
        "external=1 builtin=1" => Ok((true, true)),
        "external=1 builtin=0" => Ok((true, false)),
        "external=0 builtin=1" => Ok((false, true)),
        "external=0 builtin=0" => Ok((false, false)),
        text => Err(format!("invalid display presence result: {text:?}").into()),
    }
}

// The enable commits asynchronously: CGCompleteDisplayConfiguration can return 0 before
// the panel is actually driven (and a stale id "succeeds" without ever driving it), so
// poll the live state briefly instead of trusting the return code.
fn wait_for_builtin_active(timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if builtin_display_active() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(250));
    }
}

fn display_loss_restore_action_for_change(
    change: DisplayChange,
    internal_display_id: Option<CGDirectDisplayID>,
    change_is_builtin: bool,
) -> AutoWatchAction {
    if !change.is_display_loss() {
        return AutoWatchAction::None;
    }

    // Never treat the built-in's own disable as an external loss. The live
    // CGDisplayIsBuiltin check covers the case where internal_display_id is a stale
    // contextual id from an earlier session that no longer matches change.display.
    if change_is_builtin || internal_display_id == Some(change.display) {
        return AutoWatchAction::None;
    }

    AutoWatchAction::RestoredInternal
}

fn auto_watch_action_for_state(
    parsed: &ParsedDisplayplacer,
    target_present: bool,
    suppress_auto_disable: bool,
) -> AutoWatchAction {
    let internal_enabled = parsed
        .displays
        .iter()
        .any(|display| display.is_internal() && display.is_enabled());

    if target_present {
        if internal_enabled && !suppress_auto_disable {
            AutoWatchAction::DisabledInternal
        } else {
            AutoWatchAction::None
        }
    } else if internal_enabled {
        AutoWatchAction::None
    } else {
        AutoWatchAction::RestoredInternal
    }
}

fn no_enabled_display_safety_action_for_state(parsed: &ParsedDisplayplacer) -> AutoWatchAction {
    if parsed.displays.iter().any(Display::is_enabled) {
        AutoWatchAction::None
    } else {
        AutoWatchAction::RestoredInternal
    }
}

// A remove callback may precede displayplacer's new layout. Keep its row
// excluded across iterations until it disappears or the display is added again.
#[derive(Default)]
struct WatchLosses {
    raw_ids: BTreeMap<CGDirectDisplayID, MonitorTarget>,
    pinned_contextual: Option<MonitorTarget>,
    serial_selector: bool,
    lease: raw_watch::Lease,
    removed: BTreeMap<CGDirectDisplayID, CGDisplayChangeSummaryFlags>,
}

impl WatchLosses {
    fn update(
        &mut self,
        changes: &BTreeMap<CGDirectDisplayID, DisplayChange>,
        raw: Option<&str>,
    ) -> Vec<CGDirectDisplayID> {
        for (&id, change) in changes {
            if self
                .removed
                .get(&id)
                .is_some_and(|flags| confirms_reconnect(*change, *flags))
            {
                self.removed.remove(&id);
            }
        }
        let losses = if raw.is_some() {
            changes
                .values()
                .filter(|c| {
                    c.flags & K_CG_DISPLAY_REMOVE_FLAG != 0 && self.raw_ids.contains_key(&c.display)
                })
                .map(|c| c.display)
                .collect()
        } else {
            external_losses(changes)
        };
        for &id in &losses {
            self.removed
                .entry(id)
                .and_modify(|f| *f |= changes[&id].flags)
                .or_insert(changes[&id].flags);
        }
        losses
    }

    fn filter_layout(&mut self, layout: &mut ParsedDisplayplacer, raw: Option<&str>) {
        self.removed
            .retain(|id, flags| layout.still_reports_lost_display(*id, *flags));
        layout.displays.retain(|d| {
            d.contextual_display_id()
                .is_none_or(|id| !self.removed.contains_key(&id))
        });
        self.raw_ids.clear();
        if let Some(raw) = raw {
            let live = layout
                .displays
                .iter()
                .filter(|d| !d.remembered_absent && !d.is_internal());
            let selected_id = (!self.serial_selector)
                .then(|| raw.trim().parse::<CGDirectDisplayID>().ok())
                .flatten();
            if self.pinned_contextual.is_none()
                && let Some(id) = selected_id
            {
                self.pinned_contextual = live
                    .clone()
                    .find(|d| d.contextual_display_id() == Some(id))
                    .and_then(raw_watch::identity);
            }
            self.raw_ids = live
                .filter(|d| {
                    if let Some(pinned) = self.pinned_contextual.as_ref() {
                        pinned.matches_display(d)
                    } else if self.serial_selector {
                        normalized_serial_identity(d.serial_id.as_deref())
                            .zip(normalized_serial_identity(Some(raw)))
                            .is_some_and(|(observed, wanted)| observed == wanted)
                    } else {
                        selected_id.is_none() && d.matches(raw)
                    }
                })
                .filter_map(|d| Some((d.contextual_display_id()?, raw_watch::identity(d)?)))
                .collect();
        }
    }

    fn reconcile(
        &mut self,
        raw: Option<&str>,
        targets: &[MonitorTarget],
        changes: &BTreeMap<CGDirectDisplayID, DisplayChange>,
        mode: ActionMode,
        force: bool,
    ) -> AppResult<AutoWatchAction> {
        let losses = self.update(changes, raw);
        if !losses.is_empty() {
            if raw.is_some() && mode == ActionMode::Execute {
                self.raw_ids.retain(|id, _| !losses.contains(id));
                // An error publishing the surviving rows cannot block the actual recovery.
                if let Err(err) = self.lease.update(self.raw_ids.values()) {
                    log_event(&format!(
                        "watch: could not update raw targets after removal: {err}"
                    ));
                }
            }
            return restore_after_display_losses(&losses, mode, true, None);
        }
        let mut layout = match load_displayplacer_for_auto_watch(mode, true)? {
            Ok(parsed) => parsed,
            Err(action) => return Ok(action),
        };
        if mode == ActionMode::Execute {
            remember_internal(&layout);
        }
        self.filter_layout(&mut layout, raw);
        if raw.is_some() && mode == ActionMode::Execute {
            self.lease.update(self.raw_ids.values())?;
        }
        let matches = |d: &Display| {
            !d.is_internal()
                && !d.remembered_absent
                && raw.map_or_else(
                    || targets.iter().any(|t| t.matches_display(d)),
                    |_| {
                        d.contextual_display_id().is_some_and(|id| {
                            self.raw_ids.get(&id).is_some_and(|t| t.matches_display(d))
                        })
                    },
                )
        };
        if !self.removed.is_empty()
            && !layout.displays.iter().any(|d| matches(d) && d.is_enabled())
            && !layout
                .displays
                .iter()
                .any(|d| d.is_internal() && d.is_enabled())
        {
            let lost: Vec<_> = self.removed.keys().copied().collect();
            return restore_after_display_losses(&lost, mode, true, None);
        }
        if raw.is_some() {
            let candidates: Vec<_> = layout
                .displays
                .iter()
                .filter(|d| matches(d) && d.is_enabled())
                .collect();
            if candidates.is_empty() && layout.displays.iter().any(matches) {
                // A still-connected explicit target can be asleep, even when it
                // is intentionally absent from the user's saved-target list.
                return Ok(AutoWatchAction::None);
            }
            apply_auto_watch_action(&layout, &candidates, false, mode, force, true)
        } else {
            apply_watch_targets_from_snapshot(&layout, targets, mode, force, true)
        }
    }
}

fn watch(args: Vec<String>) -> AppResult<()> {
    let mut target: Option<String> = None;
    let mut history = WatchLosses::default();
    let mut interval = Duration::from_secs(DEFAULT_WATCH_INTERVAL_SECS);
    let mut mode = ActionMode::Execute;
    let mut force = false;
    let mut i = 0;

    while i < args.len() {
        match args[i].as_str() {
            "--target-id" | "--target-serial" => {
                history.serial_selector = args[i] == "--target-serial";
                i += 1;
                target = Some(
                    args.get(i)
                        .ok_or("missing value after target option")?
                        .to_string(),
                );
            }
            "--interval" => {
                i += 1;
                let seconds: u64 = args
                    .get(i)
                    .ok_or("missing value after --interval")?
                    .parse()?;
                interval = Duration::from_secs(seconds.max(1));
            }
            "--dry-run" => mode = ActionMode::DryRun,
            "--force" => force = true,
            other => return Err(format!("unknown watch option `{other}`").into()),
        }
        i += 1;
    }

    if mode == ActionMode::Execute {
        require_graphics_session()?;
    }
    let saved_targets = if target.is_none() {
        load_targets()?
    } else {
        Vec::new()
    };

    if target.is_none() && saved_targets.is_empty() {
        return Err(
            "watch has no target. Run `displayed`, select an external display, press `a`, then run `displayed watch`."
                .into(),
        );
    }

    let (events, _display_events, event_status) = start_display_event_source(interval.as_secs());
    if let Some(status) = event_status {
        eprintln!("warning: {status}");
    }

    if let Some(target) = target.as_deref() {
        println!(
            "watching target `{target}`; display events plus {}s reconcile; press Ctrl-C to stop",
            interval.as_secs()
        );
    } else {
        println!(
            "watching {} saved target(s); display events plus {}s reconcile; press Ctrl-C to stop",
            saved_targets.len(),
            interval.as_secs()
        );
        for target in &saved_targets {
            println!("  - {}", target.summary());
        }
    }
    let report = |result: AppResult<AutoWatchAction>| match result {
        Ok(AutoWatchAction::DisabledInternal) => {
            println!("watch matched target; internal disabled")
        }
        Ok(AutoWatchAction::RestoredInternal) => {
            println!("watch target absent; internal restore requested")
        }
        Ok(AutoWatchAction::None) => {}
        Err(error) => eprintln!("watch iteration failed: {error}"),
    };
    report(history.reconcile(
        target.as_deref(),
        &saved_targets,
        &BTreeMap::new(),
        mode,
        force,
    ));

    // A list captured during the first callback can still show the preceding
    // layout. Retry once after the burst without waiting for the watch interval.
    let mut settle_at: Option<Instant> = None;
    loop {
        let first = match settle_at.take() {
            Some(deadline) => {
                match events.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                    Ok(event) => event,
                    Err(mpsc::RecvTimeoutError::Timeout) => WatchEvent::Reconcile,
                    Err(mpsc::RecvTimeoutError::Disconnected) => {
                        return Err("display event source disconnected".into());
                    }
                }
            }
            None => events.recv()?,
        };
        let mut changes = BTreeMap::new();
        for event in std::iter::once(first).chain(events.try_iter()) {
            if let WatchEvent::DisplayChanged(change) = event {
                record_display_change(&mut changes, change);
            }
        }
        if !changes.is_empty() {
            settle_at = Some(Instant::now() + Duration::from_secs(1));
        }
        let saved_targets = if target.is_none() {
            load_targets().unwrap_or_default()
        } else {
            Vec::new()
        };
        report(history.reconcile(target.as_deref(), &saved_targets, &changes, mode, force));
    }
}

fn start_display_event_source(
    reconcile_interval_secs: u64,
) -> (
    Receiver<WatchEvent>,
    DisplayEventRegistration,
    Option<String>,
) {
    let (tx, rx) = mpsc::channel();
    let registration = if screens::client() {
        screens::subscribe(tx.clone());
        DisplayEventRegistration {
            sender: std::ptr::null_mut(),
            registered: false,
        }
    } else {
        register_display_reconfiguration_callback(tx.clone())
    };

    thread::spawn(move || {
        loop {
            thread::sleep(Duration::from_secs(reconcile_interval_secs.max(1)));
            if tx.send(WatchEvent::Reconcile).is_err() {
                break;
            }
        }
    });

    let status = if registration.registered || screens::client() {
        None
    } else {
        Some(
            "CoreGraphics display callback registration failed; using periodic reconcile only"
                .to_string(),
        )
    };

    (rx, registration, status)
}

fn register_display_reconfiguration_callback(
    tx: mpsc::Sender<WatchEvent>,
) -> DisplayEventRegistration {
    let sender = Box::into_raw(Box::new(tx));
    let status = unsafe {
        CGDisplayRegisterReconfigurationCallback(display_reconfiguration_callback, sender.cast())
    };

    DisplayEventRegistration {
        sender,
        registered: status == 0,
    }
}

unsafe extern "C" fn display_reconfiguration_callback(
    display: CGDirectDisplayID,
    flags: CGDisplayChangeSummaryFlags,
    user_info: *mut std::ffi::c_void,
) {
    if user_info.is_null() {
        return;
    }

    DISPLAY_GENERATION.fetch_add(1, Ordering::AcqRel);
    if flags & 1 == 0 {
        screens::note_view();
        screens::observe_panel_change(display, flags);
    }
    automatic_off::observe_change(display, flags);
    let sender = unsafe { &*(user_info as *const mpsc::Sender<WatchEvent>) };
    let _ = sender.send(WatchEvent::DisplayChanged(DisplayChange { display, flags }));
}

fn disable_internal_once(
    condition: Option<&str>,
    mode: ActionMode,
    force: bool,
    print_skips: bool,
) -> AppResult<()> {
    disable_internal_once_with_verbosity(condition, mode, force, print_skips, true)
}

fn disable_internal_once_with_verbosity(
    condition: Option<&str>,
    mode: ActionMode,
    force: bool,
    print_skips: bool,
    verbose: bool,
) -> AppResult<()> {
    let parsed = load_displayplacer()?;
    remember_internal(&parsed);

    disable_internal_from_snapshot(&parsed, condition, mode, force, print_skips, verbose)
}

fn disable_internal_from_snapshot(
    parsed: &ParsedDisplayplacer,
    condition: Option<&str>,
    mode: ActionMode,
    force: bool,
    print_skips: bool,
    verbose: bool,
) -> AppResult<()> {
    if parsed.displays.is_empty() {
        if print_skips {
            println!("skip: displayplacer reported no online displays");
        }
        return Ok(());
    }

    if let Some(target) = condition {
        let target_present = parsed
            .displays
            .iter()
            .any(|display| display.matches(target) && display.is_enabled());
        if !target_present {
            if print_skips {
                println!("skip: target `{target}` is not present/enabled");
            }
            return Ok(());
        }
    }

    let Some(internal) = parsed
        .displays
        .iter()
        .find(|display| display.is_internal() && display.is_enabled())
    else {
        if print_skips {
            println!("skip: no enabled internal display reported");
        }
        return Ok(());
    };

    let enabled_count = parsed
        .displays
        .iter()
        .filter(|display| display.is_enabled())
        .count();
    if enabled_count <= 1 {
        return Err("refusing to disable the only enabled display".into());
    }
    if force && verbose {
        println!("last-screen protection remains active");
    }

    let Some(id) = internal.stable_id() else {
        return Err("internal display has no persistent id in displayplacer output".into());
    };

    set_displayplacer_enabled(id, false, mode, verbose).map(|_| ())
}

fn run_displayplacer_enabled(id: &str, enabled: bool, mode: ActionMode) -> AppResult<()> {
    set_displayplacer_enabled(id, enabled, mode, true).map(|_| ())
}

fn set_displayplacer_enabled(
    id: &str,
    enabled: bool,
    mode: ActionMode,
    verbose: bool,
) -> AppResult<String> {
    if screens::client() && mode == ActionMode::Execute {
        if let Err(error) = screens::set_selected(id, enabled) {
            if !enabled {
                return Err(error);
            }
            log_event(&format!(
                "emergency fallback: could not enable selected display: {error}"
            ));
        } else {
            return Ok(String::new());
        }
    }
    independent_set(id, enabled, mode, verbose)
}

fn independent_set(id: &str, enabled: bool, mode: ActionMode, verbose: bool) -> AppResult<String> {
    let argument = format!("id:{id} enabled:{enabled}");
    if mode == ActionMode::DryRun {
        let message = format!("dry-run: displayplacer \"{argument}\"");
        if verbose {
            println!("{message}");
        }
        return Ok(message);
    }

    if !screens::client() || !enabled {
        require_graphics_session()?;
    }
    if verbose {
        println!("running: displayplacer \"{argument}\"");
    }
    let output = run_command_with_timeout("displayplacer", &[&argument], Duration::from_secs(8))?;
    let combined_output = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    if !output.status.success() {
        return Err(format!(
            "displayplacer failed with status {}:\n{}{}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
        .into());
    }

    if verbose {
        print!("{}", String::from_utf8_lossy(&output.stdout));
        eprint!("{}", String::from_utf8_lossy(&output.stderr));
    }
    Ok(combined_output)
}

fn run_sls_detect_displays(mode: ActionMode) -> AppResult<()> {
    detect_displays(mode, true)
}

fn detect_displays(mode: ActionMode, verbose: bool) -> AppResult<()> {
    if mode == ActionMode::DryRun {
        if verbose {
            println!("dry-run: SLSDetectDisplays()");
        }
        return Ok(());
    }

    if screens::client() {
        return redetect_for_recovery(mode, verbose);
    }
    require_graphics_session()?;
    if verbose {
        println!("running: SLSDetectDisplays()");
    }
    unsafe {
        call_sls_detect_displays()?;
    }
    Ok(())
}

unsafe fn call_sls_detect_displays() -> AppResult<()> {
    type SLSDetectDisplaysFn = unsafe extern "C" fn();

    let path = c"/System/Library/PrivateFrameworks/SkyLight.framework/SkyLight";
    let handle = unsafe { dlopen(path.as_ptr(), RTLD_LAZY) };
    if handle.is_null() {
        return Err("dlopen SkyLight failed".into());
    }
    let raw = unsafe { dlsym(handle, c"SLSDetectDisplays".as_ptr()) };
    if !raw.is_null() {
        let function: SLSDetectDisplaysFn = unsafe { std::mem::transmute(raw) };
        unsafe {
            function();
        }
    }
    unsafe {
        dlclose(handle);
    }
    if raw.is_null() {
        Err("dlsym SLSDetectDisplays failed".into())
    } else {
        Ok(())
    }
}

fn set_native_display_enabled(
    display_id: CGDirectDisplayID,
    enabled: bool,
    mode: ActionMode,
    verbose: bool,
) -> AppResult<()> {
    if mode == ActionMode::DryRun {
        if verbose {
            println!(
                "dry-run: CGSConfigureDisplayEnabled(display_id:{display_id}, enabled:{enabled})"
            );
        }
        return Ok(());
    }

    if screens::client() && enabled {
        return screens::enable(display_id);
    }
    require_graphics_session()?;
    if verbose {
        println!("running: CGSConfigureDisplayEnabled(display_id:{display_id}, enabled:{enabled})");
    }
    let caller = env::args_os()
        .nth(1)
        .unwrap_or_else(|| "interactive".into());
    let source = format!(
        "pid={} command={}",
        std::process::id(),
        caller.to_string_lossy()
    );
    let mut config: CGDisplayConfigRef = std::ptr::null_mut();
    let begin = unsafe { CGBeginDisplayConfiguration(&mut config) };
    if begin != 0 {
        return Err(format!("CGBeginDisplayConfiguration failed: {begin}").into());
    }

    let configure = unsafe { CGSConfigureDisplayEnabled(config, display_id, enabled) };
    if configure != 0 {
        unsafe {
            CGCancelDisplayConfiguration(config);
        }
        log_event(&format!(
            "cgs-configure: {source} display_id={display_id} enabled={enabled} configure_err={configure}"
        ));
        return Err(format!("CGSConfigureDisplayEnabled failed: {configure}").into());
    }

    let complete = unsafe { CGCompleteDisplayConfiguration(config, K_CG_CONFIGURE_FOR_SESSION) };
    if complete != 0 {
        log_event(&format!(
            "cgs-configure: {source} display_id={display_id} enabled={enabled} complete_err={complete}"
        ));
        return Err(format!("CGCompleteDisplayConfiguration failed: {complete}").into());
    }

    log_event(&format!(
        "cgs-configure: {source} display_id={display_id} enabled={enabled} ok"
    ));
    Ok(())
}

fn remember_internal(parsed: &ParsedDisplayplacer) {
    if let Err(error) = remember_displays(&parsed.displays) {
        eprintln!("warning: failed to write displayed state: {error}");
    }
}

fn remember_displays(displays: &[Display]) -> AppResult<()> {
    let mut remembered = read_remembered_displays()?;
    for display in displays {
        upsert_remembered_display(&mut remembered, display.clone());
    }

    // Rebuild the known-id set from currently remembered displays only. Seeding from the
    // previous file union let stale CGDirectDisplayIDs (which macOS reassigns on every
    // reconnect/reboot) accumulate without bound and bloated the restore set.
    let mut known_display_ids: BTreeSet<CGDirectDisplayID> = BTreeSet::new();
    for display in &remembered {
        if let Some(display_id) = display.contextual_display_id() {
            known_display_ids.insert(display_id);
        }
    }

    let internal = displays
        .iter()
        .find(|display| display.is_internal())
        .or_else(|| remembered.iter().find(|display| display.is_internal()));

    let mut state = String::new();
    if let Some(internal) = internal {
        if let Some(id) = internal.stable_id() {
            state.push_str(&format!("internal_id={id}\n"));
        }
        if let Some(serial) = internal.serial_id.as_deref() {
            state.push_str(&format!("internal_serial={serial}\n"));
        }
        if let Some(display_id) = internal.contextual_id.as_deref() {
            state.push_str(&format!("internal_display_id={display_id}\n"));
        }
    }

    for display_id in &known_display_ids {
        state.push_str(&format!("known_display_id={display_id}\n"));
    }

    for display in &remembered {
        if let Some(line) = display_to_state_line(display) {
            state.push_str(&line);
            state.push('\n');
        }
    }

    write_support_file(STATE_FILE_NAME, &state)
}

fn remember_display_metadata(display: &Display) -> AppResult<()> {
    remember_displays(std::slice::from_ref(display))
}

fn merge_remembered_displays(live_displays: Vec<Display>) -> AppResult<Vec<Display>> {
    let mut remaining_live = live_displays;
    let mut displays = Vec::new();
    let mut remembered = read_remembered_displays()?;

    for target in load_targets()? {
        upsert_remembered_display(&mut remembered, target.to_absent_display());
    }

    for mut remembered in remembered {
        if let Some(index) = remaining_live
            .iter()
            .position(|display| same_display_identity(display, &remembered))
        {
            displays.push(remaining_live.remove(index));
            continue;
        }
        remembered.enabled = Some(false);
        remembered.remembered_absent = true;
        remembered.is_main = false;
        displays.push(remembered);
    }

    displays.extend(remaining_live);
    Ok(displays)
}

fn read_remembered_displays() -> AppResult<Vec<Display>> {
    let state = read_support_file(STATE_FILE_NAME)?.unwrap_or_default();
    let mut displays = Vec::new();

    for line in state.lines() {
        let Some(raw_display) = line.strip_prefix("display\t") else {
            continue;
        };
        if let Some(display) = parse_display_state_line(raw_display) {
            upsert_remembered_display(&mut displays, display);
        }
    }

    if let Some(internal_display_id) = state_value_from_body(&state, "internal_display_id") {
        let has_internal = displays.iter().any(Display::is_internal);
        if !has_internal {
            upsert_remembered_display(
                &mut displays,
                Display {
                    persistent_id: state_value_from_body(&state, "internal_id"),
                    contextual_id: Some(internal_display_id),
                    serial_id: state_value_from_body(&state, "internal_serial"),
                    display_type: Some("MacBook built in screen".to_string()),
                    enabled: Some(false),
                    remembered_absent: true,
                    ..Display::default()
                },
            );
        }
    }

    Ok(displays)
}

fn upsert_remembered_display(displays: &mut Vec<Display>, mut display: Display) {
    display.remembered_absent = true;
    display.enabled = Some(false);
    display.is_main = false;

    if let Some(index) = displays
        .iter()
        .position(|candidate| same_display_identity(candidate, &display))
    {
        displays[index] = display;
    } else {
        displays.push(display);
    }
}

fn same_display_identity(left: &Display, right: &Display) -> bool {
    if same_stable_display_identity(
        left.persistent_id.as_deref(),
        left.serial_id.as_deref(),
        right.persistent_id.as_deref(),
        right.serial_id.as_deref(),
    ) {
        return true;
    }

    if left.has_stable_identity() || right.has_stable_identity() {
        return false;
    }

    same_contextual_display_identity(
        left.contextual_id.as_deref(),
        right.contextual_id.as_deref(),
    )
}

fn same_stable_display_identity(
    left_persistent: Option<&str>,
    left_serial: Option<&str>,
    right_persistent: Option<&str>,
    right_serial: Option<&str>,
) -> bool {
    if let (Some(left), Some(right)) = (
        normalized_persistent_identity(left_persistent),
        normalized_persistent_identity(right_persistent),
    ) {
        if left == right {
            return true;
        }
    }

    if let (Some(left), Some(right)) = (
        normalized_serial_identity(left_serial),
        normalized_serial_identity(right_serial),
    ) {
        if left == right {
            return true;
        }
    }

    false
}

fn same_contextual_display_identity(left: Option<&str>, right: Option<&str>) -> bool {
    if let (Some(left), Some(right)) = (left, right) {
        return normalize_id(left) == normalize_id(right);
    }

    false
}

fn has_stable_display_identity(persistent_id: Option<&str>, serial_id: Option<&str>) -> bool {
    normalized_persistent_identity(persistent_id).is_some()
        || normalized_serial_identity(serial_id).is_some()
}

fn normalized_persistent_identity(value: Option<&str>) -> Option<String> {
    let normalized = value?.trim().to_ascii_lowercase();
    if normalized.is_empty() || normalized == "-" {
        None
    } else {
        Some(normalized)
    }
}

fn normalized_serial_identity(value: Option<&str>) -> Option<String> {
    let normalized = normalize_id(value?);
    if normalized.is_empty()
        || normalized == "-"
        || normalized == "0"
        || normalized == "unknown"
        || normalized == "no serial"
    {
        None
    } else {
        Some(normalized)
    }
}

fn display_to_state_line(display: &Display) -> Option<String> {
    if !display.has_stable_identity() {
        return None;
    }

    let mut fields = vec!["display".to_string()];
    push_target_field(&mut fields, "contextual", display.contextual_id.as_deref());
    push_target_field(&mut fields, "persistent", display.persistent_id.as_deref());
    push_target_field(&mut fields, "serial", display.serial_id.as_deref());
    push_target_field(&mut fields, "type", display.display_type.as_deref());
    push_target_field(&mut fields, "resolution", display.resolution.as_deref());
    fields.push(format!("internal={}", display.is_internal()));
    Some(fields.join("\t"))
}

fn parse_display_state_line(raw: &str) -> Option<Display> {
    let mut display = Display {
        enabled: Some(false),
        remembered_absent: true,
        ..Display::default()
    };
    let mut internal_hint = false;

    for field in raw.split('\t') {
        let Some((key, value)) = field.split_once('=') else {
            continue;
        };
        let value = decode_field(value);
        match key {
            "contextual" => display.contextual_id = non_empty(value),
            "persistent" => display.persistent_id = non_empty(value),
            "serial" => display.serial_id = non_empty(value),
            "type" => display.display_type = non_empty(value),
            "resolution" => display.resolution = non_empty(value),
            "internal" => internal_hint = value == "true",
            _ => {}
        }
    }

    if display.display_type.is_none() {
        display.display_type = Some(if internal_hint {
            "MacBook built in screen".to_string()
        } else {
            "remembered external display".to_string()
        });
    }

    if !display.has_stable_identity() {
        return None;
    }

    Some(display)
}

fn remember_internal_id(id: &str, serial: Option<&str>, display_id: Option<&str>) {
    let mut state = format!("internal_id={id}\n");
    if let Some(serial) = serial {
        state.push_str(&format!("internal_serial={serial}\n"));
    }
    if let Some(display_id) = display_id {
        state.push_str(&format!("internal_display_id={display_id}\n"));
        if display_id.parse::<CGDirectDisplayID>().is_ok() {
            state.push_str(&format!("known_display_id={display_id}\n"));
        }
    }

    if let Err(error) = write_support_file(STATE_FILE_NAME, &state) {
        eprintln!("warning: failed to write displayed state: {error}");
    }
}

fn remember_contextual_display_id(display_id: CGDirectDisplayID) -> AppResult<()> {
    let value = display_id.to_string();
    let existing = read_support_file(STATE_FILE_NAME)?.unwrap_or_default();
    let known_line = format!("known_display_id={value}");
    let already_known = existing.lines().any(|line| line == known_line);
    if already_known {
        return Ok(());
    }

    let mut state = existing;
    if !state.is_empty() && !state.ends_with('\n') {
        state.push('\n');
    }
    state.push_str(&format!("known_display_id={value}\n"));
    write_support_file(STATE_FILE_NAME, &state)
}

fn read_state_value(key: &str) -> AppResult<Option<String>> {
    let Some(state) = read_support_file(STATE_FILE_NAME)? else {
        return Ok(None);
    };

    for line in state.lines() {
        let Some((candidate, value)) = line.split_once('=') else {
            continue;
        };
        if candidate == key {
            return Ok(Some(value.to_string()));
        }
    }

    Ok(None)
}

fn read_state_values(key: &str) -> AppResult<Vec<String>> {
    let Some(state) = read_support_file(STATE_FILE_NAME)? else {
        return Ok(Vec::new());
    };

    let mut values = Vec::new();
    for line in state.lines() {
        let Some((candidate, value)) = line.split_once('=') else {
            continue;
        };
        if candidate == key {
            values.push(value.to_string());
        }
    }
    Ok(values)
}

fn state_value_from_body(body: &str, key: &str) -> Option<String> {
    state_values_from_body(body, key).into_iter().next()
}

fn state_values_from_body(body: &str, key: &str) -> Vec<String> {
    let mut values = Vec::new();
    for line in body.lines() {
        let Some((candidate, value)) = line.split_once('=') else {
            continue;
        };
        if candidate == key {
            values.push(value.to_string());
        }
    }
    values
}

fn remembered_display_ids() -> AppResult<Vec<CGDirectDisplayID>> {
    let mut ids = BTreeSet::new();

    if let Some(display_id) = read_state_value("internal_display_id")? {
        if let Ok(display_id) = display_id.parse::<CGDirectDisplayID>() {
            ids.insert(display_id);
        }
    }

    for value in read_state_values("known_display_id")? {
        if let Ok(display_id) = value.parse::<CGDirectDisplayID>() {
            ids.insert(display_id);
        }
    }

    Ok(ids.into_iter().collect())
}

fn remembered_internal_display_id() -> AppResult<Option<CGDirectDisplayID>> {
    read_state_value("internal_display_id")?
        .map(|value| value.parse::<CGDirectDisplayID>())
        .transpose()
        .map_err(Into::into)
}

fn clamshell_state_name(state: ClamshellState) -> &'static str {
    match state {
        ClamshellState::Open => "open",
        ClamshellState::Closed => "closed",
        ClamshellState::Unknown => "unknown",
    }
}

fn pending_wake_restore_from_body(body: &str) -> PendingWakeRestore {
    let sleep_clamshell = match state_value_from_body(body, "sleep_clamshell").as_deref() {
        Some("open") => ClamshellState::Open,
        Some("closed") => ClamshellState::Closed,
        _ => ClamshellState::Unknown,
    };
    PendingWakeRestore { sleep_clamshell }
}

fn mark_pending_wake_restore(sleep_clamshell: ClamshellState) -> AppResult<()> {
    let body = format!(
        "created_at={}\nsleep_clamshell={}\n",
        unix_timestamp()?,
        clamshell_state_name(sleep_clamshell)
    );
    write_support_file(PENDING_WAKE_RESTORE_FILE_NAME, &body)
}

fn pending_wake_restore() -> AppResult<Option<PendingWakeRestore>> {
    Ok(read_support_file(PENDING_WAKE_RESTORE_FILE_NAME)?
        .as_deref()
        .map(pending_wake_restore_from_body))
}

fn clear_pending_wake_restore() -> AppResult<()> {
    remove_support_file(PENDING_WAKE_RESTORE_FILE_NAME)
}

fn pending_internal_recovery() -> AppResult<bool> {
    Ok(support_file_path(PENDING_INTERNAL_RECOVERY)?.try_exists()?)
}

fn panel_off_recorded() -> bool {
    screens::client()
        && support_file_path(PANEL_OFF).map_or(true, |path| path.try_exists().unwrap_or(true))
}

fn arm_internal_recovery() -> AppResult<()> {
    arm_recovery_at(&support_file_path(PENDING_INTERNAL_RECOVERY)?)?;
    Ok(())
}

fn arm_recovery_at(path: &std::path::Path) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)?;
    Ok(())
}

// Keep independent rescue available if the worker blocks, but do not
// create short-lived WindowServer clients on every retry of the same
// failure. Both the guard and watcher use this same pending file. The
// resident connection can always retry. Verification retires the file.
#[derive(Clone, Copy)]
enum RescueStep {
    InitialBurst,
    Detect,
    Enable,
    Verify,
    LastResort,
    RefreshReader,
}

fn claim_rescue_step(
    path: &std::path::Path,
    wake: Option<u64>,
    step: RescueStep,
) -> io::Result<bool> {
    use std::os::unix::fs::FileExt;
    let file = fs::OpenOptions::new().read(true).write(true).open(path)?;
    if let Err(e) = file.try_lock() {
        let error = io::Error::from(e);
        return if error.kind() == io::ErrorKind::WouldBlock {
            Ok(false)
        } else {
            Err(error)
        };
    }
    // The old empty marker is an unused budget. A failed clock read cannot
    // reset an exhausted one. Keep the marker fixed-size across many wakes.
    let mut data = [0u8; 9];
    file.read_at(&mut data, 0)?;
    if !take_rescue_step(&mut data, wake, step) {
        return Ok(false);
    }
    file.write_all_at(&data, 0)?;
    Ok(true)
}

fn take_rescue_step(data: &mut [u8; 9], wake: Option<u64>, step: RescueStep) -> bool {
    if let Some(stamp) = wake
        && data[..8] != stamp.to_le_bytes()
    {
        data[..8].copy_from_slice(&stamp.to_le_bytes());
        data[8] = 0;
    }
    let bit = 1 << step as u8;
    let available = data[8] & bit == 0;
    data[8] |= bit;
    available
}

fn allow_rescue_step(step: RescueStep) -> bool {
    let wake = screens::wake_stamp();
    if let Ok(path) = support_file_path(PENDING_INTERNAL_RECOVERY)
        && let Ok(claimed) = claim_rescue_step(&path, wake, step)
    {
        return claimed;
    }
    // Even a full disk must leave a first escape route without turning
    // every subsequent poll into a new WindowServer connection.
    static LOCAL: std::sync::Mutex<[u8; 9]> = std::sync::Mutex::new([0; 9]);
    let mut data = LOCAL.lock().unwrap_or_else(|e| e.into_inner());
    take_rescue_step(&mut data, wake, step)
}

fn with_internal_recovery_intent(
    path: &std::path::Path,
    verified_restore: impl FnOnce() -> AppResult<()>,
) -> AppResult<()> {
    let arm = || arm_recovery_at(path);
    if let Err(error) = arm() {
        // A state directory failure must not prevent trying the native recovery itself.
        log_event(&format!(
            "safety: could not arm persistent internal recovery: {error}"
        ));
    }
    match verified_restore() {
        Ok(()) if screens::client() && !screens::builtin(true).is_ok_and(|id| id.is_some()) => {
            // The independent observation completed this attempt. Preserve
            // its budget across reader replacement until both views agree.
            log_event("safety: panel verified independently, awaiting resident confirmation");
            Ok(())
        }
        Ok(()) => remove_file_if_exists(path.into()),
        Err(error) => {
            // An overlapping emergency can finish while this attempt is running.
            // Keep this failed attempt armed for the standalone guard.
            if let Err(state_error) = arm() {
                log_event(&format!(
                    "safety: could not retain pending internal recovery: {state_error}"
                ));
            }
            log_event(&format!(
                "safety: internal activation unverified; recovery remains pending: {error}"
            ));
            Err(error)
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum PendingRecoveryAction {
    Defer,
    Acknowledge,
    Restore,
}

fn pending_recovery_action(
    lid: ClamshellState,
    builtin_active: impl FnOnce() -> bool,
    verified_active_external: impl FnOnce() -> bool,
) -> PendingRecoveryAction {
    if lid == ClamshellState::Closed {
        PendingRecoveryAction::Defer
    } else if builtin_active() || (lid == ClamshellState::Open && verified_active_external()) {
        PendingRecoveryAction::Acknowledge
    } else {
        PendingRecoveryAction::Restore
    }
}

fn resume_pending_internal_recovery(
    reason: &str,
    mode: ActionMode,
    verbose: bool,
) -> AppResult<Option<AutoWatchAction>> {
    let is_pending = || {
        pending_internal_recovery().unwrap_or_else(|error| {
        log_event(&format!("safety: reason={reason} recovery marker unreadable: {error}; checking usable screens"));
        true
    })
    };
    if !is_pending() {
        return Ok(None);
    }
    if screens::in_standby() {
        return Ok(Some(AutoWatchAction::None));
    }
    let _lock = recovery_mutation_lock(mode, reason);
    if !is_pending() {
        return Ok(None);
    }
    let lid = read_clamshell_state(verbose);
    match pending_recovery_action(lid, builtin_display_active, || {
        safety_targets(reason, mode)
            .as_deref()
            .is_some_and(periodic_guard::verified_active_saved_target)
    }) {
        PendingRecoveryAction::Defer => return Ok(Some(AutoWatchAction::None)),
        PendingRecoveryAction::Acknowledge => {
            if mode == ActionMode::Execute {
                remove_support_file(PENDING_INTERNAL_RECOVERY)?;
                log_event(&format!(
                    "safety: reason={reason} verified an active screen; cleared pending internal recovery"
                ));
            }
            return Ok(Some(AutoWatchAction::None));
        }
        PendingRecoveryAction::Restore => {}
    }
    if read_clamshell_state(verbose) == ClamshellState::Closed {
        return Ok(Some(AutoWatchAction::None));
    }
    log_event(&format!(
        "safety: reason={reason} retrying pending internal activation"
    ));
    restore_internal_only_safety(mode, verbose, INTERNAL_RESTORE_ATTEMPTS)?;
    Ok(Some(AutoWatchAction::RestoredInternal))
}

fn mark_wake_auto_disable_hold() -> AppResult<()> {
    let now = u64::try_from(SystemTime::now().duration_since(UNIX_EPOCH)?.as_micros())?;
    let wake_us = periodic_guard::system_wake_time_us()
        .filter(|time| *time > 0 && *time <= now)
        .unwrap_or(now);
    write_auto_disable_hold(now, wake_us)
}

fn mark_external_loss_auto_disable_hold() {
    let result = || -> AppResult<()> {
        let now = u64::try_from(SystemTime::now().duration_since(UNIX_EPOCH)?.as_micros())?;
        write_auto_disable_hold(now, now)
    };
    if let Err(err) = result() {
        log_event(&format!(
            "safety: could not arm auto-disable hold after external loss: {err}"
        ));
    }
}

fn write_auto_disable_hold(now: u64, since: u64) -> AppResult<()> {
    // A delayed wake callback cannot authorize an ADD older than a subsequent unplug.
    let previous = read_support_file(WAKE_AUTO_DISABLE_HOLD_FILE_NAME)?
        .and_then(|s| state_value_from_body(&s, "wake_us").and_then(|v| v.parse::<u64>().ok()))
        .unwrap_or_default();
    let wake_us = since.max(previous);
    write_support_file(
        WAKE_AUTO_DISABLE_HOLD_FILE_NAME,
        &format!("created_at={}\nwake_us={wake_us}\n", now / 1_000_000),
    )
}

fn wake_auto_disable_hold() -> AppResult<bool> {
    Ok(read_support_file(WAKE_AUTO_DISABLE_HOLD_FILE_NAME)?.is_some())
}

fn clear_wake_auto_disable_hold() -> AppResult<()> {
    remove_support_file(WAKE_AUTO_DISABLE_HOLD_FILE_NAME)
}

fn read_support_file(file_name: &str) -> AppResult<Option<String>> {
    let path = support_file_path(file_name)?;
    match fs::read_to_string(&path) {
        Ok(body) => Ok(Some(body)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn write_support_file(file_name: &str, body: &str) -> AppResult<()> {
    let path = support_file_path(file_name)?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    if file_name == STATE_FILE_NAME && fs::read(&path).is_ok_and(|old| old == body.as_bytes()) {
        return Ok(());
    }
    // Readers in the independent guard must always see a complete snapshot.
    // Include a per-process sequence because the power callback can write concurrently.
    static NEXT_WRITE: AtomicU32 = AtomicU32::new(0);
    let (tmp, mut file) = loop {
        let tmp = path.with_extension(format!(
            "{}.{}.tmp",
            std::process::id(),
            NEXT_WRITE.fetch_add(1, Ordering::Relaxed)
        ));
        match fs::File::create_new(&tmp) {
            Ok(file) => break (tmp, file),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error.into()),
        }
    };
    let result = (|| -> io::Result<()> {
        file.write_all(body.as_bytes())?;
        if file_name == PANEL_OFF {
            file.sync_all()?;
        }
        fs::rename(&tmp, &path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result.map_err(Into::into)
}

fn remove_support_file(file_name: &str) -> AppResult<()> {
    remove_file_if_exists(support_file_path(file_name)?)?;
    Ok(())
}

fn remove_file_if_exists(path: PathBuf) -> AppResult<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

fn support_file_path(file_name: &str) -> AppResult<PathBuf> {
    let home = env::var_os("HOME").ok_or("HOME is not set")?;
    Ok(PathBuf::from(home)
        .join("Library")
        .join("Application Support")
        .join("displayed")
        .join(file_name))
}

fn load_displayplacer() -> AppResult<ParsedDisplayplacer> {
    load_displayplacer_with_timeout(Duration::from_secs(2))
}

fn load_displayplacer_with_timeout(timeout: Duration) -> AppResult<ParsedDisplayplacer> {
    if screens::client() {
        return screens::layout();
    }
    independent_layout(timeout)
}

fn independent_layout(timeout: Duration) -> AppResult<ParsedDisplayplacer> {
    let output = run_command_with_timeout("displayplacer", &["list"], timeout)?;
    parse_displayplacer_output(output)
}

fn parse_displayplacer_output(output: Output) -> AppResult<ParsedDisplayplacer> {
    let raw = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    if !output.status.success() {
        return Err(format!("displayplacer list failed with status {}", output.status).into());
    }

    Ok(parse_displayplacer(&raw))
}

fn run_command_with_timeout(
    program: &str,
    arguments: &[&str],
    timeout: Duration,
) -> AppResult<Output> {
    // Drain both outputs as the child writes. Waiting for exit first can
    // deadlock when a mode list or I/O Registry snapshot fills a pipe.
    let (mut stdout, child_stdout) = UnixStream::pair()?;
    let (mut stderr, child_stderr) = UnixStream::pair()?;
    stdout.set_nonblocking(true)?;
    stderr.set_nonblocking(true)?;
    let mut child = Command::new(program)
        .args(arguments)
        .stdout(Stdio::from(OwnedFd::from(child_stdout)))
        .stderr(Stdio::from(OwnedFd::from(child_stderr)))
        .spawn()?;
    // Record exceptions to connection reuse without logging monitor IDs or
    // writing a heartbeat on ordinary checks.
    if program == "displayplacer" || arguments.first().is_some_and(|arg| arg.starts_with("__")) {
        let operation = if program != "displayplacer" {
            arguments[0]
        } else if arguments == ["list"] {
            "displayplacer-list"
        } else {
            "displayplacer-set"
        };
        log_event(&format!("display-client: {operation} pid={}", child.id()));
    }
    let started = Instant::now();
    let result = (|| {
        let mut out = Vec::new();
        let mut err = Vec::new();
        loop {
            let out_done = drain_command_output(&mut stdout, &mut out)?;
            let err_done = drain_command_output(&mut stderr, &mut err)?;
            if out_done
                && err_done
                && let Some(status) = child.try_wait()?
            {
                return Ok(Output {
                    status,
                    stdout: out,
                    stderr: err,
                });
            }
            if started.elapsed() >= timeout {
                return Err(format!(
                    "`{} {}` timed out after {}ms",
                    program,
                    arguments.join(" "),
                    timeout.as_millis()
                )
                .into());
            }
            thread::sleep(Duration::from_millis(10));
        }
    })();
    if result.is_err() {
        let _ = child.kill();
        child.wait()?;
    }
    result
}

fn drain_command_output(stream: &mut UnixStream, bytes: &mut Vec<u8>) -> io::Result<bool> {
    let mut buffer = [0; 16 * 1024];
    // Yield to the other descriptor and the deadline even for a noisy child.
    for _ in 0..16 {
        match stream.read(&mut buffer) {
            Ok(0) => return Ok(true),
            Ok(n) => {
                if bytes.len() + n > 8 * 1024 * 1024 {
                    return Err(io::Error::other("command output exceeded 8 MiB"));
                }
                bytes.extend_from_slice(&buffer[..n]);
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(false)
}

fn parse_displayplacer(raw: &str) -> ParsedDisplayplacer {
    let mut displays = Vec::new();
    let mut current: Option<Display> = None;
    let mut restore_lines = Vec::new();
    let mut in_restore_command = false;

    for line in raw.lines() {
        if let Some(value) = line.strip_prefix("Persistent screen id: ") {
            if let Some(display) = current.take() {
                displays.push(display);
            }
            current = Some(Display {
                persistent_id: Some(value.trim().to_string()),
                ..Display::default()
            });
            in_restore_command = false;
            continue;
        }

        if line.starts_with("displayplacer") {
            in_restore_command = true;
            restore_lines.push(line.trim_end().to_string());
            continue;
        }

        if in_restore_command {
            restore_lines.push(line.trim_end().to_string());
            continue;
        }

        let Some(display) = current.as_mut() else {
            continue;
        };

        if let Some(value) = line.strip_prefix("Contextual screen id: ") {
            display.contextual_id = Some(value.trim().to_string());
        } else if let Some(value) = line.strip_prefix("Serial screen id: ") {
            display.serial_id = Some(value.trim().to_string());
        } else if let Some(value) = line.strip_prefix("Type: ") {
            display.display_type = Some(value.trim().to_string());
        } else if let Some(value) = line.strip_prefix("Resolution: ") {
            display.resolution = Some(value.trim().to_string());
        } else if let Some(value) = line.strip_prefix("Hertz: ") {
            display.hertz = Some(value.trim().to_string());
        } else if let Some(value) = line.strip_prefix("Color Depth: ") {
            display.color_depth = Some(value.trim().to_string());
        } else if let Some(value) = line.strip_prefix("Scaling: ") {
            display.scaling = Some(value.trim().to_string());
        } else if let Some(value) = line.strip_prefix("Origin: ") {
            display.is_main = value.contains(" - main display");
            let origin = value.split(" - ").next().unwrap_or(value).trim();
            display.origin = Some(origin.to_string());
        } else if let Some(value) = line.strip_prefix("Rotation: ") {
            let rotation = value.split(" - ").next().unwrap_or(value).trim();
            display.rotation = Some(rotation.to_string());
        } else if let Some(value) = line.strip_prefix("Enabled: ") {
            display.enabled = match value.trim() {
                "true" => Some(true),
                "false" => Some(false),
                _ => None,
            };
        }
    }

    if let Some(display) = current {
        displays.push(display);
    }

    ParsedDisplayplacer {
        displays,
        restore_command: if restore_lines.is_empty() {
            None
        } else {
            Some(restore_lines.join("\n"))
        },
        raw: raw.to_string(),
    }
}

fn print_parsed_displays(parsed: &ParsedDisplayplacer) {
    if parsed.displays.is_empty() {
        println!("No online displays found.");
        return;
    }

    for (index, display) in parsed.displays.iter().enumerate() {
        println!("[{index}] {}", display.brief());
        if let Some(contextual_id) = &display.contextual_id {
            println!("    contextual: {contextual_id}");
        }
        if let Some(resolution) = &display.resolution {
            println!("    resolution: {resolution}");
        }
        if let Some(origin) = &display.origin {
            println!("    origin: {origin}");
        }
        if let Some(rotation) = &display.rotation {
            println!("    rotation: {rotation}");
        }
    }
}

fn append_command_capture(body: &mut String, program: &str, arguments: &[&str]) {
    body.push_str(&format!(
        "\n## command: {} {}\n",
        program,
        arguments.join(" ")
    ));

    match run_capture(program, arguments) {
        Ok(capture) => {
            body.push_str(&format!("status: {}\n\n", capture.status));
            if !capture.stdout.is_empty() {
                body.push_str("stdout:\n");
                body.push_str(&capture.stdout);
                if !capture.stdout.ends_with('\n') {
                    body.push('\n');
                }
            }
            if !capture.stderr.is_empty() {
                body.push_str("stderr:\n");
                body.push_str(&capture.stderr);
                if !capture.stderr.ends_with('\n') {
                    body.push('\n');
                }
            }
        }
        Err(error) => {
            body.push_str(&format!("failed: {error}\n"));
        }
    }
}

fn append_betterdisplay_preferences(body: &mut String) {
    body.push_str("\n## BetterDisplay preferences\n");
    body.push_str(
        "warning: this section can include monitor serials, EDID data, and license metadata.\n",
    );
    append_command_capture(
        body,
        "defaults",
        &["read", "pro.betterdisplay.BetterDisplay"],
    );

    if let Some(home) = env::var_os("HOME") {
        let plist = PathBuf::from(home)
            .join("Library")
            .join("Preferences")
            .join("pro.betterdisplay.BetterDisplay.plist");
        if plist.exists() {
            let plist_string = plist.to_string_lossy().to_string();
            append_command_capture(body, "plutil", &["-p", &plist_string]);
        }
    }
}

struct Capture {
    status: String,
    stdout: String,
    stderr: String,
}

fn run_capture<S>(program: &str, arguments: &[S]) -> AppResult<Capture>
where
    S: AsRef<OsStr>,
{
    let output = Command::new(program).args(arguments).output()?;
    Ok(Capture {
        status: output.status.to_string(),
        stdout: String::from_utf8_lossy(&output.stdout).to_string(),
        stderr: String::from_utf8_lossy(&output.stderr).to_string(),
    })
}

fn trim_to_width(value: &str, max_width: usize) -> String {
    if max_width == 0 {
        return String::new();
    }

    let mut trimmed = String::new();
    for ch in value.chars() {
        if trimmed.len() + ch.len_utf8() > max_width {
            break;
        }
        trimmed.push(ch);
    }

    if trimmed.len() < value.len() && max_width > 3 {
        while trimmed.len() + 3 > max_width {
            trimmed.pop();
        }
        trimmed.push_str("...");
    }

    trimmed
}

fn normalize_id(value: &str) -> String {
    value
        .trim()
        .trim_start_matches('s')
        .trim_start_matches('S')
        .to_ascii_lowercase()
}

fn unix_timestamp() -> AppResult<u64> {
    Ok(SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs())
}

fn slug(value: &str) -> String {
    let mut slug = String::new();
    for ch in value.chars() {
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
            slug.push(ch);
        } else if ch.is_whitespace() {
            slug.push('-');
        }
    }
    if slug.is_empty() {
        "state".to_string()
    } else {
        slug
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires access to the macOS power service"]
    fn power_subscription_closes_its_root_connection() {
        unsafe extern "C" {
            static mach_task_self_: u32;
            fn mach_port_type(task: u32, name: u32, kind: *mut u32) -> i32;
        }
        let (_, registration) = start_power_event_source(true).expect("subscribe to power events");
        assert_eq!(registration.links.len(), 2);
        let root = registration.root_port;
        let mut kind = 0;
        assert_eq!(
            unsafe { mach_port_type(mach_task_self_, root, &mut kind) },
            0
        );
        drop(registration);
        assert_eq!(POWER_ROOT_PORT.load(Ordering::Relaxed), 0);
        let status = unsafe { mach_port_type(mach_task_self_, root, &mut kind) };
        assert!(
            status != 0 || kind & (1 << 16) == 0,
            "root connection retained a send right after deregistration"
        );
    }

    #[test]
    fn parses_displayplacer_blocks() {
        let raw = r#"Persistent screen id: ABC
Contextual screen id: 1
Serial screen id: s123
Type: MacBook built in screen
Resolution: 1512x982
Origin: (0,0) - main display
Rotation: 0 - rotate internal screen example
Enabled: true

Persistent screen id: DEF
Contextual screen id: 2
Serial screen id: s456
Type: 27 inch external screen
Resolution: 2560x1440
Origin: (1512,0)
Rotation: 0
Enabled: true

Execute the command below to set your screens to the current arrangement.

displayplacer "id:ABC enabled:true"
"#;

        let parsed = parse_displayplacer(raw);
        assert_eq!(parsed.displays.len(), 2);
        assert!(parsed.displays[0].is_internal());
        assert!(parsed.displays[0].is_main);
        assert!(parsed.displays[1].matches("s456"));
        assert!(parsed.restore_command.unwrap().contains("displayplacer"));
    }

    #[test]
    fn normalizes_serial_prefix() {
        assert_eq!(normalize_id("s123"), normalize_id("123"));
        assert_eq!(normalize_id("SABC"), normalize_id("abc"));
    }

    #[test]
    fn internal_restore_candidates_prefers_live_then_remembered_then_fallback() {
        assert_eq!(
            internal_restore_candidates(None, Some(5), Some(2)),
            vec![5, 2, FALLBACK_BUILTIN_DISPLAY_ID]
        );
    }

    #[test]
    fn internal_restore_candidates_dedupes_overlapping_ids() {
        assert_eq!(
            internal_restore_candidates(None, Some(1), Some(1)),
            vec![FALLBACK_BUILTIN_DISPLAY_ID]
        );
        assert_eq!(
            internal_restore_candidates(None, None, Some(2)),
            vec![2, FALLBACK_BUILTIN_DISPLAY_ID]
        );
    }

    #[test]
    fn internal_restore_candidates_falls_back_to_builtin_id_when_nothing_known() {
        assert_eq!(
            internal_restore_candidates(None, None, None),
            vec![FALLBACK_BUILTIN_DISPLAY_ID]
        );
    }

    #[test]
    fn internal_restore_candidates_uses_explicit_id_alone() {
        assert_eq!(
            internal_restore_candidates(Some(7), Some(5), Some(2)),
            vec![7]
        );
    }

    #[test]
    fn serializes_and_matches_monitor_targets() {
        let display = Display {
            persistent_id: Some("ABC".to_string()),
            contextual_id: Some("2".to_string()),
            serial_id: Some("s123".to_string()),
            display_type: Some("24 inch external screen".to_string()),
            resolution: Some("1920x1080".to_string()),
            enabled: Some(true),
            ..Display::default()
        };
        let target = MonitorTarget::from_display(&display).unwrap();
        let line = target_to_line(&target);
        let parsed = parse_target_line(&line).unwrap();

        assert!(parsed.matches_display(&display));
        assert!(parsed.same_identity(&target));
        assert_eq!(parsed.contextual_id.as_deref(), Some("2"));
    }

    #[test]
    fn monitor_target_rejects_contextual_only_display() {
        let display = Display {
            contextual_id: Some("17".to_string()),
            display_type: Some("remembered external display".to_string()),
            enabled: Some(false),
            remembered_absent: true,
            ..Display::default()
        };

        assert!(MonitorTarget::from_display(&display).is_none());
        assert!(parse_target_line("contextual=17\tlabel=remembered").is_none());
    }

    #[test]
    fn monitor_target_does_not_match_stale_contextual_when_stable_identity_differs() {
        let target = MonitorTarget {
            contextual_id: Some("2".to_string()),
            persistent_id: Some("TARGET".to_string()),
            serial_id: Some("s123".to_string()),
            display_type: Some("24 inch external screen".to_string()),
            resolution: Some("1920x1080".to_string()),
            label: "target".to_string(),
        };
        let display = Display {
            contextual_id: Some("2".to_string()),
            persistent_id: Some("OTHER".to_string()),
            serial_id: Some("s456".to_string()),
            display_type: Some("24 inch external screen".to_string()),
            resolution: Some("1920x1080".to_string()),
            enabled: Some(true),
            ..Display::default()
        };

        assert!(!target.matches_display(&display));
    }

    #[test]
    fn serializes_remembered_display_rows() {
        let display = Display {
            persistent_id: Some("ABC".to_string()),
            contextual_id: Some("2".to_string()),
            serial_id: Some("s123".to_string()),
            display_type: Some("24 inch external screen".to_string()),
            resolution: Some("1920x1080".to_string()),
            enabled: Some(true),
            ..Display::default()
        };

        let line = display_to_state_line(&display).unwrap();
        let raw = line.strip_prefix("display\t").unwrap();
        let parsed = parse_display_state_line(raw).unwrap();

        assert!(same_display_identity(&display, &parsed));
        assert_eq!(parsed.contextual_display_id(), Some(2));
        assert!(parsed.remembered_absent);
        assert!(!parsed.is_enabled());
    }

    #[test]
    fn remembered_display_rows_require_stable_identity() {
        let display = Display {
            contextual_id: Some("17".to_string()),
            display_type: Some("remembered external display".to_string()),
            enabled: Some(false),
            remembered_absent: true,
            ..Display::default()
        };

        assert!(display_to_state_line(&display).is_none());
        assert!(
            parse_display_state_line(
                "contextual=17\ttype=remembered external display\tinternal=false"
            )
            .is_none()
        );
    }

    #[test]
    fn remembered_display_identity_prefers_stable_ids_over_contextual_ids() {
        let remembered = Display {
            contextual_id: Some("2".to_string()),
            persistent_id: Some("ABC".to_string()),
            serial_id: Some("s123".to_string()),
            display_type: Some("24 inch external screen".to_string()),
            resolution: Some("1920x1080".to_string()),
            enabled: Some(false),
            remembered_absent: true,
            ..Display::default()
        };
        let same_display_new_contextual = Display {
            contextual_id: Some("9".to_string()),
            persistent_id: Some("ABC".to_string()),
            serial_id: Some("s123".to_string()),
            display_type: Some("24 inch external screen".to_string()),
            resolution: Some("1920x1080".to_string()),
            enabled: Some(true),
            ..Display::default()
        };
        let different_display_same_contextual = Display {
            contextual_id: Some("2".to_string()),
            persistent_id: Some("DEF".to_string()),
            serial_id: Some("s456".to_string()),
            display_type: Some("27 inch external screen".to_string()),
            resolution: Some("2560x1440".to_string()),
            enabled: Some(true),
            ..Display::default()
        };

        assert!(same_display_identity(
            &remembered,
            &same_display_new_contextual
        ));
        assert!(!same_display_identity(
            &remembered,
            &different_display_same_contextual
        ));
    }

    #[test]
    fn auto_watch_disables_internal_when_target_is_present() {
        let parsed = parsed_with_displays(vec![internal_display(true), external_display(true)]);

        assert_eq!(
            auto_watch_action_for_state(&parsed, true, false),
            AutoWatchAction::DisabledInternal
        );
    }

    #[test]
    fn auto_watch_does_not_undo_a_held_wake_recovery() {
        let parsed = parsed_with_displays(vec![internal_display(true), external_display(true)]);

        assert_eq!(
            auto_watch_action_for_state(&parsed, true, true),
            AutoWatchAction::None
        );
    }

    #[test]
    fn auto_watch_leaves_internal_off_while_target_remains_present() {
        let parsed = parsed_with_displays(vec![external_display(true)]);

        assert_eq!(
            auto_watch_action_for_state(&parsed, true, false),
            AutoWatchAction::None
        );
    }

    #[test]
    fn auto_watch_restores_internal_when_target_is_absent_and_internal_is_off() {
        let parsed = parsed_with_displays(vec![external_display(false)]);

        assert_eq!(
            auto_watch_action_for_state(&parsed, false, false),
            AutoWatchAction::RestoredInternal
        );
    }

    #[test]
    fn auto_watch_does_not_restore_when_internal_is_already_enabled() {
        let parsed = parsed_with_displays(vec![internal_display(true)]);

        assert_eq!(
            auto_watch_action_for_state(&parsed, false, false),
            AutoWatchAction::None
        );
    }

    #[test]
    fn no_enabled_display_safety_restores_when_display_list_is_empty() {
        let parsed = parsed_with_displays(Vec::new());

        assert_eq!(
            no_enabled_display_safety_action_for_state(&parsed),
            AutoWatchAction::RestoredInternal
        );
    }

    #[test]
    fn no_enabled_display_safety_restores_when_all_displays_are_off() {
        let parsed = parsed_with_displays(vec![internal_display(false), external_display(false)]);

        assert_eq!(
            no_enabled_display_safety_action_for_state(&parsed),
            AutoWatchAction::RestoredInternal
        );
    }

    #[test]
    fn no_enabled_display_safety_stays_idle_when_external_is_enabled() {
        let parsed = parsed_with_displays(vec![external_display(true)]);

        assert_eq!(
            no_enabled_display_safety_action_for_state(&parsed),
            AutoWatchAction::None
        );
    }

    #[test]
    fn safety_keeps_a_connected_sleeping_target_and_an_enabled_builtin_idle() {
        for (lid, target) in [
            (ClamshellState::Closed, TargetPresence::Unknown),
            (ClamshellState::Open, TargetPresence::Connected),
        ] {
            assert_eq!(
                internal_guard_action_for_state(lid, target, || panic!("unneeded probe"), false, 1),
                GuardAction::None
            );
        }
        assert_eq!(
            internal_guard_action_for_state(
                ClamshellState::Open,
                TargetPresence::Absent,
                || (Some(false), true),
                false,
                1
            ),
            GuardAction::None
        );
    }

    #[test]
    fn ambiguous_lookup_rechecks_once_and_never_relies_on_a_generic_external() {
        for external in [Some(true), None] {
            let decide = |target, pass| {
                internal_guard_action_for_state(
                    ClamshellState::Open,
                    target,
                    || (external, false),
                    false,
                    pass,
                )
            };
            assert_eq!(decide(TargetPresence::Unknown, 1), GuardAction::Recheck);
            assert_eq!(
                decide(TargetPresence::Unknown, 2),
                GuardAction::RestoreInternal
            );
            assert_eq!(decide(TargetPresence::Connected, 2), GuardAction::None);
            assert_eq!(
                decide(TargetPresence::Absent, 1),
                GuardAction::RestoreInternal
            );
        }
    }

    #[test]
    fn pending_recovery_defers_with_closed_lid_and_requires_an_active_screen_on_open() {
        let unexpected = || panic!("unneeded probe");
        assert_eq!(
            pending_recovery_action(ClamshellState::Closed, unexpected, unexpected),
            PendingRecoveryAction::Defer
        );
        assert_eq!(
            pending_recovery_action(ClamshellState::Open, || false, || false),
            PendingRecoveryAction::Restore
        );
        assert_eq!(
            pending_recovery_action(ClamshellState::Unknown, || false, unexpected),
            PendingRecoveryAction::Restore
        );
        assert_eq!(
            pending_recovery_action(ClamshellState::Open, || true, unexpected),
            PendingRecoveryAction::Acknowledge
        );
        assert_eq!(
            pending_recovery_action(ClamshellState::Open, || false, || true),
            PendingRecoveryAction::Acknowledge
        );
    }

    #[test]
    fn ordinary_restore_intent_survives_failure_until_a_verified_retry() {
        let path = std::env::temp_dir().join(format!(
            "displayed-pending-test-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let failed = with_internal_recovery_intent(&path, || {
            assert!(path.exists());
            Err("API succeeded but built-in remained inactive".into())
        });
        assert!(failed.is_err());
        assert!(path.exists());
        with_internal_recovery_intent(&path, || {
            assert!(path.exists());
            Ok(())
        })
        .unwrap();
        assert!(!path.exists());
    }

    #[test]
    fn a_storage_failure_still_allows_one_escape_per_step_without_a_clock() {
        let mut local = [0; 9];
        assert!(take_rescue_step(&mut local, None, RescueStep::Enable));
        assert!(!take_rescue_step(&mut local, None, RescueStep::Enable));
        assert!(take_rescue_step(&mut local, None, RescueStep::Verify));
        assert!(take_rescue_step(&mut local, Some(8), RescueStep::Enable));
        assert!(!take_rescue_step(&mut local, None, RescueStep::Enable));
        assert!(!take_rescue_step(&mut local, Some(8), RescueStep::Enable));
    }

    #[test]
    fn repeated_recovery_cannot_fork_new_clients_until_a_new_wake_or_incident() {
        let path = std::env::temp_dir().join(format!(
            "displayed-rescue-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let claim = |wake, client| claim_rescue_step(&path, wake, client).unwrap();
        arm_recovery_at(&path).unwrap();
        for step in [
            RescueStep::InitialBurst,
            RescueStep::RefreshReader,
            RescueStep::Detect,
            RescueStep::Enable,
            RescueStep::Verify,
            RescueStep::LastResort,
        ] {
            assert!(claim(Some(10), step));
            // The watcher, worker and supervisor can all re-arm this file.
            arm_recovery_at(&path).unwrap();
            assert!(!claim(Some(10), step));
            assert!(!claim(None, step));
        }
        let _ = with_internal_recovery_intent(&path, || Err("still dark".into()));
        for _ in 0..100 {
            assert!(!claim(Some(10), RescueStep::Enable));
            assert!(!claim(Some(10), RescueStep::Verify));
        }
        assert_eq!(path.metadata().unwrap().len(), 9);
        assert!(claim(Some(11), RescueStep::Enable));
        assert!(!claim(Some(11), RescueStep::Enable));
        with_internal_recovery_intent(&path, || Ok(())).unwrap();
        with_internal_recovery_intent(&path, || {
            assert!(claim(Some(11), RescueStep::Enable));
            Ok(())
        })
        .unwrap();
        assert!(!path.exists());
    }

    #[test]
    fn a_stale_saved_row_cannot_veto_a_fresh_missing_or_replaced_display() {
        assert_eq!(
            corroborated_target(TargetPresence::Connected, TargetPresence::Absent),
            TargetPresence::Absent
        );
        assert_eq!(
            corroborated_target(TargetPresence::Connected, TargetPresence::Unknown),
            TargetPresence::Unknown
        );
        assert_eq!(
            corroborated_target(TargetPresence::Connected, TargetPresence::Connected),
            TargetPresence::Connected
        );
    }

    #[test]
    fn a_screenless_mac_and_a_real_disconnect_bypass_ambiguous_retry() {
        for (external, loss) in [(Some(false), false), (Some(true), true), (None, true)] {
            assert_eq!(
                internal_guard_action_for_state(
                    ClamshellState::Unknown,
                    TargetPresence::Unknown,
                    || (external, false),
                    loss,
                    1
                ),
                GuardAction::RestoreInternal
            );
        }
    }

    #[test]
    fn stale_removed_rows_can_only_be_superseded_by_a_different_active_saved_screen() {
        let mut first = external_display(true);
        first.contextual_id = Some("4".into());
        let mut second = external_display(true);
        second.contextual_id = Some("7".into());
        let saved = MonitorTarget::from_display(&first).unwrap();
        let layout = parsed_with_displays(vec![first, second]);
        let classify = |lost: &[u32], active_id| {
            target_presence(
                Some(&layout),
                Some(std::slice::from_ref(&saved)),
                lost,
                |id| id == active_id,
            )
        };
        assert_eq!(classify(&[4, 7], 7), TargetPresence::Absent);
        assert_eq!(classify(&[4], 7), TargetPresence::Connected);
        assert_eq!(classify(&[4], 4), TargetPresence::Absent);
        assert_eq!(
            target_presence(None, Some(&[saved]), &[], |_| unreachable!()),
            TargetPresence::Unknown
        );
        assert_eq!(
            target_presence(Some(&layout), None, &[], |_| unreachable!()),
            TargetPresence::Unknown
        );
    }

    #[test]
    fn lid_wake_restores_when_builtin_is_not_active() {
        assert_eq!(
            wake_recovery_action_for_state(ClamshellState::Open, true, false),
            GuardAction::RestoreInternal
        );
    }

    #[test]
    fn lid_wake_stays_idle_when_builtin_is_active() {
        assert_eq!(
            wake_recovery_action_for_state(ClamshellState::Open, true, true),
            GuardAction::None
        );
    }

    #[test]
    fn non_lid_wake_preserves_normal_guard_policy() {
        assert_eq!(
            wake_recovery_action_for_state(ClamshellState::Open, false, false),
            GuardAction::None
        );
    }

    #[test]
    fn pending_lid_recovery_defers_while_clamshell_is_closed() {
        assert_eq!(
            wake_recovery_action_for_state(ClamshellState::Closed, true, false),
            GuardAction::None
        );
    }

    #[test]
    fn wake_reason_parser_matches_lid_as_a_token_only() {
        assert!(wake_reason_output_contains_lid(
            r#"|   "Wake Reason" = "smc.sysState.Wake lid RTP.multi-touch""#
        ));
        assert!(!wake_reason_output_contains_lid(
            r#"|   "Wake Reason" = "rtc/Maintenance HID Activity""#
        ));
    }

    #[test]
    fn pending_wake_restore_parser_preserves_sleep_clamshell_state() {
        assert_eq!(
            pending_wake_restore_from_body("created_at=1\nsleep_clamshell=closed\n"),
            PendingWakeRestore {
                sleep_clamshell: ClamshellState::Closed,
            }
        );
        assert_eq!(
            pending_wake_restore_from_body("created_at=1\n"),
            PendingWakeRestore {
                sleep_clamshell: ClamshellState::Unknown,
            }
        );
    }

    #[test]
    fn target_connected_matches_saved_target_even_when_display_asleep() {
        // Idle DPMS: displayplacer lists the saved external as enabled:false, but identity
        // still matches, so it counts as connected -> guard/watcher stand down, no idle churn.
        let target = MonitorTarget::from_display(&external_display(true)).expect("stable target");
        let parsed = parsed_with_displays(vec![internal_display(false), external_display(false)]);
        assert!(any_target_connected(&parsed, &[target]));
    }

    #[test]
    fn target_connected_ignores_non_target_online_external() {
        // The round-2 catastrophe: the real saved monitor is unplugged, but a virtual / dummy /
        // KVM panel with a DIFFERENT identity lingers online. It must NOT count as the target,
        // so the built-in restore is not permanently vetoed (I6).
        let target = MonitorTarget::from_display(&external_display(true)).expect("stable target");
        let lingering = Display {
            persistent_id: Some("VIRTUAL-DUMMY".to_string()),
            contextual_id: Some("9".to_string()),
            serial_id: Some("s999999".to_string()),
            display_type: Some("virtual screen".to_string()),
            enabled: Some(true),
            ..Display::default()
        };
        let parsed = parsed_with_displays(vec![internal_display(false), lingering]);
        assert!(!any_target_connected(&parsed, &[target]));
    }

    #[test]
    fn target_connected_false_when_target_absent() {
        // Genuine unplug, nothing else non-builtin online -> not connected -> restore proceeds.
        let target = MonitorTarget::from_display(&external_display(true)).expect("stable target");
        let parsed = parsed_with_displays(vec![internal_display(true)]);
        assert!(!any_target_connected(&parsed, &[target]));
    }

    #[test]
    fn display_change_detects_remove_or_disable_flags_as_display_loss() {
        assert!(
            DisplayChange {
                display: 2,
                flags: K_CG_DISPLAY_REMOVE_FLAG,
            }
            .is_display_loss()
        );
        assert!(
            DisplayChange {
                display: 2,
                flags: K_CG_DISPLAY_DISABLED_FLAG,
            }
            .is_display_loss()
        );
        assert!(
            !DisplayChange {
                display: 2,
                flags: 0,
            }
            .is_display_loss()
        );
    }

    #[test]
    fn display_loss_restore_ignores_remembered_internal_disable() {
        let change = DisplayChange {
            display: 1,
            flags: K_CG_DISPLAY_DISABLED_FLAG,
        };

        assert_eq!(
            display_loss_restore_action_for_change(change, Some(1), false),
            AutoWatchAction::None
        );
    }

    #[test]
    fn display_loss_restore_runs_for_external_remove() {
        let change = DisplayChange {
            display: 2,
            flags: K_CG_DISPLAY_REMOVE_FLAG,
        };

        assert_eq!(
            display_loss_restore_action_for_change(change, Some(1), false),
            AutoWatchAction::RestoredInternal
        );
    }

    #[test]
    fn display_loss_restore_stays_idle_for_non_loss_event() {
        let change = DisplayChange {
            display: 2,
            flags: 0,
        };

        assert_eq!(
            display_loss_restore_action_for_change(change, Some(1), false),
            AutoWatchAction::None
        );
    }

    #[test]
    fn display_loss_restore_ignores_builtin_even_when_remembered_id_is_stale() {
        // Built-in disabled, but the remembered internal_display_id is a stale
        // contextual id (1) that no longer matches the live id (7). The live builtin
        // check must still suppress the restore so the watcher does not loop.
        let change = DisplayChange {
            display: 7,
            flags: K_CG_DISPLAY_DISABLED_FLAG,
        };

        assert_eq!(
            display_loss_restore_action_for_change(change, Some(1), true),
            AutoWatchAction::None
        );
    }

    fn parsed_with_displays(displays: Vec<Display>) -> ParsedDisplayplacer {
        ParsedDisplayplacer {
            displays,
            restore_command: None,
            raw: String::new(),
        }
    }

    fn link_hint(entry: u64, serial: u32, trained: bool) -> physical_link::ActivityHint {
        physical_link::ActivityHint {
            entry,
            serial,
            trained,
        }
    }

    #[test]
    fn reconcile_retries_on_change_or_deadline() {
        let activity = |layout| DisplayActivity {
            layout,
            links: Some(vec![link_hint(42, 7, false)]),
            wake_pending: false,
            wake_hold: false,
        };
        let now = Instant::now();
        let last = ReconcileDeadline {
            activity: activity(vec![(1, false)]),
            next: now + Duration::from_secs(30),
        };
        assert!(!last.due(&activity(vec![(1, false)]), now + Duration::from_secs(5)));
        assert!(last.due(&activity(vec![(1, true)]), now));
        assert!(last.due(
            &DisplayActivity {
                links: Some(vec![link_hint(42, 7, true)]),
                ..activity(vec![(1, false)])
            },
            now
        ));
        assert!(last.due(
            &DisplayActivity {
                links: Some(vec![]),
                ..activity(vec![(1, false)])
            },
            now
        ));
        assert!(last.due(&activity(vec![(1, false)]), now + Duration::from_secs(30)));
    }

    #[test]
    fn coalescing_preserves_the_last_physical_transition_per_display() {
        let mut changes = BTreeMap::new();
        for (display, flags) in [
            (5, K_CG_DISPLAY_REMOVE_FLAG),
            (1, K_CG_DISPLAY_DISABLED_FLAG),
            (5, 1),
            (5, K_CG_DISPLAY_DISABLED_FLAG),
            (5, K_CG_DISPLAY_ENABLED_FLAG),
        ] {
            record_display_change(&mut changes, DisplayChange { display, flags });
        }
        assert!(changes[&5].is_display_loss());
        assert_ne!(changes[&5].flags & K_CG_DISPLAY_REMOVE_FLAG, 0);
        record_display_change(
            &mut changes,
            DisplayChange {
                display: 5,
                flags: K_CG_DISPLAY_ADD_FLAG,
            },
        );
        record_display_change(
            &mut changes,
            DisplayChange {
                display: 5,
                flags: K_CG_DISPLAY_ENABLED_FLAG,
            },
        );
        assert_ne!(changes[&5].flags & K_CG_DISPLAY_ADD_FLAG, 0);
        assert!(!changes[&5].is_display_loss());
        assert!(changes[&1].is_display_loss());
    }

    #[test]
    fn active_saved_link_missing_from_the_os_layout_uses_the_shorter_fallback() {
        let activity = DisplayActivity {
            layout: vec![(1, true)],
            links: Some(vec![link_hint(1, 42, true)]),
            wake_pending: false,
            wake_hold: false,
        };
        let mut external = external_display(true);
        external.serial_id = Some("s42".into());
        let targets = [MonitorTarget::from_display(&external).unwrap()];
        let builtin = internal_display(true);
        assert!(
            activity.waiting_for_target(&parsed_with_displays(vec![builtin.clone()]), &targets)
        );
        assert!(
            !activity.waiting_for_target(&parsed_with_displays(vec![builtin, external]), &targets)
        );
    }

    #[test]
    fn missed_reconnect_needs_a_new_physical_link_with_the_same_serial() {
        let mut display = external_display(true);
        display.serial_id = Some("s42".to_owned());
        let untrained = [link_hint(1, 42, false)];
        assert!(!newly_connected(
            &display,
            &untrained,
            &[link_hint(1, 42, true), link_hint(2, 7, true)]
        ));
        assert!(newly_connected(
            &display,
            &untrained,
            &[link_hint(2, 42, true)]
        ));
        display.serial_id = Some("s0".to_owned());
        assert!(!newly_connected(&display, &[], &[link_hint(2, 0, true)]));
    }

    #[test]
    fn command_capture_drains_large_stdout_and_stderr_and_times_out() {
        let result = run_command_with_timeout(
            "/bin/sh",
            &[
                "-c",
                "head -c 512000 /dev/zero; head -c 512000 /dev/zero >&2",
            ],
            Duration::from_secs(5),
        )
        .unwrap();
        assert!(result.status.success());
        assert_eq!(result.stdout.len(), 512000);
        assert_eq!(result.stderr.len(), 512000);
        let error =
            run_command_with_timeout("/bin/sleep", &["30"], Duration::from_millis(30)).unwrap_err();
        assert!(error.to_string().contains("timed out"));
    }

    #[test]
    fn idle_check_requires_a_matching_live_display_set() {
        let mut absent = external_display(false);
        absent.remembered_absent = true;
        let ui = parsed_with_displays(vec![absent, internal_display(true)]);
        assert!(ui.matches_idle_layout(&[(1, true)], &[]));
        assert!(!ui.matches_idle_layout(&[(2, true)], &[]));
        assert!(!ui.matches_idle_layout(&[(1, true), (2, false)], &[]));
        assert!(!ui.matches_idle_layout(&[], &[]));

        let dark = parsed_with_displays(vec![internal_display(false)]);
        assert!(!dark.matches_idle_layout(&[(1, false)], &[]));
        assert!(!dark.matches_idle_layout(&[(1, true)], &[]));
    }

    #[test]
    fn idle_check_accepts_a_sleeping_target_only_while_it_is_connected() {
        let external = external_display(false);
        let targets = [MonitorTarget::from_display(&external).unwrap()];
        let asleep = parsed_with_displays(vec![external.clone()]);
        assert!(asleep.matches_idle_layout(&[(2, false)], &targets));
        assert!(!asleep.matches_idle_layout(&[(2, false)], &[]));

        let mut remembered = external;
        remembered.remembered_absent = true;
        let unplugged = parsed_with_displays(vec![remembered]);
        assert!(!unplugged.matches_idle_layout(&[], &targets));
        let both_on = parsed_with_displays(vec![internal_display(true), external_display(true)]);
        assert!(!both_on.matches_idle_layout(&[(1, true), (2, true)], &targets));
    }

    #[test]
    fn raw_watch_rejects_a_removed_target_through_stale_lists_until_an_actual_add() {
        for selector in ["2", "EXTERNAL", "s456"] {
            let mut history = WatchLosses::default();
            let original =
                || parsed_with_displays(vec![internal_display(true), external_display(true)]);
            let event = |id, flags| BTreeMap::from([(id, DisplayChange { display: id, flags })]);
            history.filter_layout(&mut original(), Some(selector));
            assert!(
                history
                    .update(&event(1, K_CG_DISPLAY_REMOVE_FLAG), Some(selector))
                    .is_empty()
            );
            assert_eq!(
                history.update(&event(2, K_CG_DISPLAY_REMOVE_FLAG), Some(selector)),
                [2]
            );
            for flags in [0, K_CG_DISPLAY_ENABLED_FLAG] {
                history.update(&event(2, flags), Some(selector));
                let mut stale = original();
                history.filter_layout(&mut stale, Some(selector));
                assert!(stale.displays.iter().all(Display::is_internal));
            }
            history.update(&event(2, K_CG_DISPLAY_ADD_FLAG), Some(selector));
            let mut reattached = original();
            history.filter_layout(&mut reattached, Some(selector));
            assert_eq!(reattached.displays.len(), 2);
        }
    }

    #[test]
    fn raw_watch_pins_contextual_selector_across_a_reused_id_and_follows_its_stable_target() {
        let mut history = WatchLosses::default();
        let mut first = parsed_with_displays(vec![external_display(true)]);
        history.filter_layout(&mut first, Some("2"));
        let event = DisplayChange {
            display: 2,
            flags: K_CG_DISPLAY_REMOVE_FLAG,
        };
        history.update(&BTreeMap::from([(2, event)]), Some("2"));
        history.filter_layout(
            &mut parsed_with_displays(vec![internal_display(true)]),
            Some("2"),
        );
        let mut replacement = external_display(true);
        replacement.persistent_id = Some("REPLACEMENT".into());
        let mut second = parsed_with_displays(vec![replacement]);
        history.filter_layout(&mut second, Some("2"));
        assert_eq!(second.displays.len(), 1);
        assert!(history.raw_ids.is_empty());
        let mut original = external_display(true);
        original.contextual_id = Some("7".into());
        let mut reattached = parsed_with_displays(vec![original]);
        history.filter_layout(&mut reattached, Some("2"));
        assert!(history.raw_ids.contains_key(&7));
    }

    #[test]
    fn raw_watch_numeric_serial_selects_the_serial_and_never_the_contextual_id() {
        let mut history = WatchLosses {
            serial_selector: true,
            ..Default::default()
        };
        let mut other = external_display(true);
        other.persistent_id = Some("other".into());
        other.contextual_id = Some("7".into());
        other.serial_id = Some("s2".into());
        let mut layout = parsed_with_displays(vec![external_display(true), other]);
        history.filter_layout(&mut layout, Some("2"));
        assert_eq!(history.raw_ids.keys().copied().collect::<Vec<_>>(), [7]);
        assert!(history.pinned_contextual.is_none());
    }

    #[test]
    fn a_loss_callback_requires_confirmation_from_the_live_list() {
        let live = parsed_with_displays(vec![external_display(true)]);
        assert!(live.still_reports_lost_display(2, K_CG_DISPLAY_DISABLED_FLAG));
        let dark = parsed_with_displays(vec![external_display(false)]);
        assert!(!dark.still_reports_lost_display(2, K_CG_DISPLAY_DISABLED_FLAG));
        assert!(dark.still_reports_lost_display(2, K_CG_DISPLAY_REMOVE_FLAG));
        let mut absent = external_display(false);
        absent.remembered_absent = true;
        let unplugged = parsed_with_displays(vec![absent]);
        assert!(!unplugged.still_reports_lost_display(2, K_CG_DISPLAY_REMOVE_FLAG));
    }

    fn internal_display(enabled: bool) -> Display {
        Display {
            persistent_id: Some("INTERNAL".to_string()),
            contextual_id: Some("1".to_string()),
            display_type: Some("MacBook built in screen".to_string()),
            enabled: Some(enabled),
            ..Display::default()
        }
    }

    fn external_display(enabled: bool) -> Display {
        Display {
            persistent_id: Some("EXTERNAL".to_string()),
            contextual_id: Some("2".to_string()),
            serial_id: Some("s456".to_string()),
            display_type: Some("27 inch external screen".to_string()),
            enabled: Some(enabled),
            ..Display::default()
        }
    }
}
