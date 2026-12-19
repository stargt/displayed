//! The existing Aqua guard owns a single WindowServer client. Its supervisor and
//! watchers are ordinary socket clients, even across terminal restarts. Only the
//! display worker can block in CoreGraphics. Rescue stays in the supervisor.
use super::*;
use std::net::Shutdown;
use std::os::fd::{AsFd, AsRawFd};
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::os::unix::net::UnixListener;
use std::sync::atomic::{AtomicBool, AtomicU64};
use std::sync::{Arc, Mutex};

const SOCKET: &str = "screens-v1.sock";
const MAX_REPLY: u64 = 16384;
static CLIENT: AtomicBool = AtomicBool::new(false);
// Never carry a positive panel observation across a sleep. Even an unplug
// with no callback changes the kernel wake time. A completed display change
// or a new worker establishes a new CG view. Begin notifications do not.
static VIEW_SINCE: AtomicU64 = AtomicU64::new(0);
// A worker can retain an old positive panel row across a missed unplug.
// After an off, require an activation edge as well as a current active row.
static PANEL_ACTIVATED: AtomicU32 = AtomicU32::new(0);

pub(super) fn observe_panel_change(id: u32, flags: u32) {
    if flags & (K_CG_DISPLAY_REMOVE_FLAG | K_CG_DISPLAY_DISABLED_FLAG) != 0 {
        let _ = PANEL_ACTIVATED.compare_exchange(id, 0, Ordering::AcqRel, Ordering::Acquire);
    } else if flags & (K_CG_DISPLAY_ENABLED_FLAG | K_CG_DISPLAY_ADD_FLAG) != 0 {
        PANEL_ACTIVATED.store(id, Ordering::Release);
    }
}

pub(super) fn wake_stamp() -> Option<u64> {
    let mut value = libc::timeval {
        tv_sec: 0,
        tv_usec: 0,
    };
    let mut size = std::mem::size_of_val(&value);
    if unsafe {
        libc::sysctlbyname(
            c"kern.waketime".as_ptr(),
            (&raw mut value).cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    } != 0
        || size != std::mem::size_of_val(&value)
    {
        return None;
    }
    u64::try_from(value.tv_sec)
        .ok()?
        .checked_mul(1_000_000)?
        .checked_add(u64::try_from(value.tv_usec).ok()?)
}

pub(super) fn note_view() {
    if let Some(stamp) = wake_stamp() {
        let view = stamp.saturating_add(1);
        if VIEW_SINCE.load(Ordering::Acquire) != view {
            PANEL_ACTIVATED.store(0, Ordering::Release);
        }
        VIEW_SINCE.store(view, Ordering::Release);
    }
}

fn same_wake(view: u64, now: Option<u64>) -> bool {
    view.checked_sub(1).is_some_and(|stamp| Some(stamp) == now)
}

fn view_is_current() -> bool {
    same_wake(VIEW_SINCE.load(Ordering::Acquire), wake_stamp())
}

// A missing main flag calls for refreshing the reader, but does not by
// itself disprove a driven, physically verified external. A pre-wake row
// cannot satisfy recovery even if it still has its old main flag.
pub(super) fn observed_current_wake() -> bool {
    matches!(view_issue(), Ok(None | Some(ViewIssue::MissingMain)))
}

pub(super) fn report_active_panel() {
    if let Err(e) = request("panel-confirmed", BUILTIN_PROBE_TIMEOUT) {
        log_event(&format!(
            "guard: could not report independent panel observation: {e}"
        ));
    }
}

pub(super) fn client() -> bool {
    CLIENT.load(Ordering::Acquire)
}

pub(super) fn use_guard() {
    if support_file_path(SOCKET)
        .is_ok_and(|path| path.exists() && UnixStream::connect(path).is_ok())
    {
        CLIENT.store(true, Ordering::Release);
    }
}

#[link(name = "Security", kind = "framework")]
unsafe extern "C" {
    fn SessionGetInfo(session: u32, id: *mut u32, attributes: *mut u32) -> i32;
}

pub(super) fn require_session() -> AppResult<()> {
    // Security/AuthSession.h: callerSecuritySession, sessionHasGraphicAccess.
    // A socket owned by our UID alone doesn't establish an Aqua login.
    let mut attributes = 0;
    if unsafe { SessionGetInfo(u32::MAX, std::ptr::null_mut(), &mut attributes) } != 0
        || attributes & 0x10 == 0
    {
        return Err("no macOS graphical login session is available to this process".into());
    }
    check()
}

fn same_user(socket: &UnixStream) -> io::Result<()> {
    let (mut uid, mut gid) = (0, 0);
    if unsafe { libc::getpeereid(socket.as_raw_fd(), &mut uid, &mut gid) } != 0 {
        return Err(io::Error::last_os_error());
    }
    if uid != unsafe { libc::geteuid() } {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(())
}

fn open(message: &str, timeout: Duration) -> AppResult<UnixStream> {
    let mut stream = UnixStream::connect(support_file_path(SOCKET)?)?;
    same_user(&stream)?;
    stream.set_write_timeout(Some(BUILTIN_PROBE_TIMEOUT))?;
    stream.set_read_timeout(Some(timeout))?;
    stream.write_all(message.as_bytes())?;
    stream.shutdown(Shutdown::Write)?;
    Ok(stream)
}

fn request(message: &str, timeout: Duration) -> AppResult<String> {
    let mut reply = String::new();
    open(message, timeout)?
        .take(MAX_REPLY)
        .read_to_string(&mut reply)?;
    let body = reply
        .strip_prefix("ok\n")
        .ok_or_else(|| format!("screen worker failed: {reply}"))?;
    if reply.len() >= MAX_REPLY as usize || !body.ends_with('\n') {
        return Err("truncated screen reply".into());
    }
    Ok(body.to_string())
}

pub(super) fn check() -> AppResult<()> {
    request("ready", BUILTIN_PROBE_TIMEOUT).map(drop)
}

pub(super) fn recover(arguments: &[&str], timeout: Duration) -> AppResult<()> {
    let cmd = match arguments {
        ["redetect-displays"] => "detect".to_string(),
        ["__enable-recovery-panel", id] => format!("on {}", id.parse::<u32>()?),
        _ => return Err("invalid recovery request".into()),
    };
    request(&cmd, timeout).map(drop)
}

#[repr(C)]
struct Bounds {
    x: f64,
    y: f64,
    width: f64,
    height: f64,
}

unsafe extern "C" {
    fn CGDisplayBounds(id: u32) -> Bounds;
    fn CGDisplayIsAsleep(id: u32) -> u32;
    fn CGDisplayIsMain(id: u32) -> u32;
}

fn native_layout() -> AppResult<String> {
    let generation = DISPLAY_GENERATION.load(Ordering::Acquire);
    let current = view_is_current();
    let mut out = String::new();
    for id in query_online_display_ids()? {
        if !current && display_is_builtin(id) {
            continue;
        }
        let info = current_external_identity(id);
        let rect = unsafe { CGDisplayBounds(id) };
        let main = unsafe { CGDisplayIsMain(id) != 0 };
        let mirror = unsafe { CGDisplayIsInMirrorSet(id) != 0 };
        let asleep = current && unsafe { CGDisplayIsAsleep(id) != 0 };
        out.push_str(&format!(
            "{id} {} {} {mirror} {main} {asleep} {}x{} {} {}\n",
            display_is_builtin(id),
            display_active_in_process(id),
            rect.width as u32,
            rect.height as u32,
            info.persistent_id.as_deref().unwrap_or("-"),
            info.serial_id.as_deref().unwrap_or("-")
        ));
    }
    if DISPLAY_GENERATION.load(Ordering::Acquire) != generation || current != view_is_current() {
        return Err("layout changed during enumeration".into());
    }
    Ok(format!("{generation}\n{out}"))
}

struct Row {
    display: Display,
    active: bool,
    asleep: bool,
}

fn parse_layout(body: &str) -> AppResult<(u32, Vec<Row>)> {
    let mut lines = body.lines();
    let generation = lines.next().ok_or("missing display generation")?.parse()?;
    let mut rows = Vec::new();
    let mut ids = BTreeSet::new();
    for line in lines {
        let fields = line.split_whitespace().collect::<Vec<_>>();
        let [
            id,
            builtin,
            active,
            mirror,
            main,
            asleep,
            resolution,
            uuid,
            serial,
        ] = fields.as_slice()
        else {
            return Err("invalid screen record".into());
        };
        let id = id.parse::<u32>()?;
        if id == 0 || !ids.insert(id) || ids.len() > 32 {
            return Err("invalid display list".into());
        }
        let active = active.parse::<bool>()?;
        let mirror = mirror.parse::<bool>()?;
        let builtin = builtin.parse::<bool>()?;
        let display = Display {
            contextual_id: Some(id.to_string()),
            persistent_id: (*uuid != "-").then(|| uuid.to_ascii_uppercase()),
            serial_id: (*serial != "-").then(|| serial.to_string()),
            resolution: Some(resolution.to_string()),
            display_type: Some(
                if builtin {
                    "MacBook built in screen"
                } else {
                    "external screen"
                }
                .into(),
            ),
            is_main: main.parse()?,
            enabled: Some(active || mirror),
            ..Display::default()
        };
        rows.push(Row {
            display,
            active,
            asleep: asleep.parse()?,
        });
    }
    Ok((generation, rows))
}

fn rows() -> AppResult<(u32, Vec<Row>)> {
    parse_layout(&request("layout", BUILTIN_PROBE_TIMEOUT)?)
}

pub(super) fn layout() -> AppResult<ParsedDisplayplacer> {
    let (_, rows) = rows()?;
    let known = read_remembered_displays().unwrap_or_default();
    let displays = rows
        .into_iter()
        .map(|row| {
            let mut d = row.display;
            if let Some(previous) = known
                .iter()
                .find(|p| p.is_internal() == d.is_internal() && same_display_identity(p, &d))
                && previous.display_type.is_some()
            {
                d.display_type = previous.display_type.clone();
            }
            d
        })
        .collect();
    Ok(ParsedDisplayplacer {
        displays,
        raw: String::new(),
        restore_command: None,
    })
}

pub(super) fn active(id: Option<u32>, target: Option<&MonitorTarget>) -> AppResult<bool> {
    Ok(rows()?.1.iter().any(|row| {
        row.active
            && id.is_none_or(|id| row.display.contextual_display_id() == Some(id))
            && target.is_none_or(|t| {
                !row.display.is_internal() && t.matches_tunnel_identity(&row.display)
            })
    }))
}

pub(super) fn builtin(active: bool) -> AppResult<Option<u32>> {
    Ok(rows()?
        .1
        .iter()
        .find(|r| r.display.is_internal() && (!active || r.active))
        .and_then(|r| r.display.contextual_display_id()))
}

pub(super) fn verified_panel() -> AppResult<bool> {
    if !panel_off_recorded() {
        return Ok(builtin(true)?.is_some());
    }
    Ok(request("panel-active", BUILTIN_PROBE_TIMEOUT)? == "yes\n")
}

fn enable_panel(id: u32) -> AppResult<()> {
    let absent = view_is_current()
        && query_online_display_ids().is_ok_and(|ids| {
            !ids.into_iter()
                .any(|display| display_is_builtin(display) && display_active_in_process(display))
        });
    set_native_display_enabled(id, true, ActionMode::Execute, false)?;
    if absent {
        // Some drivers omit ENABLE. A transition from absent to active
        // after a successful enable also counts, for this exact panel only.
        PANEL_ACTIVATED.store(id, Ordering::Release);
    }
    Ok(())
}

pub(super) fn presence(
    targets: Option<&[MonitorTarget]>,
    lost: &[u32],
) -> AppResult<(bool, bool, TargetPresence)> {
    let (_, rows) = rows()?;
    let ports = physical_link::ports();
    let physically_present = rows.iter().any(|row| {
        row.display
            .contextual_display_id()
            .is_some_and(|id| !lost.contains(&id))
            && targets.is_some_and(|ts| ts.iter().any(|t| matches_link_identity(t, &row.display)))
            && corroborated(row, ports.as_deref(), lost.is_empty())
    });
    let (external, builtin, mut target) = classify_guard_presence(
        targets,
        lost,
        rows.into_iter()
            .filter(|row| !row.display.is_internal() || row.active || row.asleep)
            .map(|row| (row.display, row.active)),
    );
    if target == TargetPresence::Connected && !physically_present {
        target = TargetPresence::Unknown;
    }
    Ok((external, builtin, target))
}

// Raw watch leases intentionally retain just the persistent ID. The
// transport serial still has to be read from that same active screen.
fn matches_link_identity(t: &MonitorTarget, d: &Display) -> bool {
    let Some(id) = normalized_persistent_identity(d.persistent_id.as_deref()) else {
        return false;
    };
    normalized_persistent_identity(t.persistent_id.as_deref()) == Some(id)
        && hardware_serial(d.serial_id.as_deref()).is_some()
        && (t.serial_id.is_none() || t.matches_tunnel_identity(d))
}

// On a locked Mac the desktop can keep an active-looking CG row with
// CGDisplayIsAsleep == false after powerd switched the display off. The
// sink still asserts HPD and publishes its serial, with a zero link rate.
// This only defers a redundant restore. Never use it as proof for off.
fn standby_sink(port: &physical_link::Port, serial: u32) -> bool {
    port.serial == serial && port.active && port.high && port.sinks == 1 && port.rate == 0
}

fn locked() -> bool {
    run_command_with_timeout(
        "/usr/sbin/ioreg",
        &["-n", "Root", "-d", "1"],
        Duration::from_secs(1),
    )
    .is_ok_and(|out| {
        out.status.success()
            && String::from_utf8_lossy(&out.stdout)
                .lines()
                .any(|line| line.trim() == "\"IOConsoleLocked\" = Yes")
    })
}

pub(super) fn in_standby() -> bool {
    if !client()
        || !matches!(pending_wake_restore(), Ok(None))
        || !periodic_guard::Wake::read().is_some_and(|w| w.was_acknowledged())
    {
        return false;
    }
    let Some(ports) = physical_link::ports() else {
        return false;
    };
    let Some(targets) = safety_targets("idle-check", ActionMode::Execute) else {
        return false;
    };
    targets.iter().any(|t| {
        hardware_serial(t.serial_id.as_deref())
            .is_some_and(|serial| ports.iter().any(|port| standby_sink(port, serial)))
    }) && locked()
        && rows().is_ok_and(|(_, rows)| {
            rows.iter().any(|row| {
                !row.display.is_internal()
                    && targets.iter().any(|t| {
                        t.matches_tunnel_identity(&row.display)
                            && hardware_serial(t.serial_id.as_deref()).is_some_and(|serial| {
                                ports.iter().any(|port| standby_sink(port, serial))
                            })
                    })
            })
        })
}

fn corroborated(row: &Row, ports: Option<&[physical_link::Port]>, allow_sleep: bool) -> bool {
    let Some(serial) = hardware_serial(row.display.serial_id.as_deref()) else {
        return false;
    };
    !row.display.is_internal()
        && ports.is_some_and(|ports| {
            ports.iter().any(|p| {
                p.serial == serial
                    && ((row.active && p.trained_source())
                        || (allow_sleep
                            && p.high
                            && p.sinks == 1
                            && (row.asleep || (standby_sink(p, serial) && locked()))))
            })
        })
}

pub(super) fn enable(id: u32) -> AppResult<()> {
    request(&format!("enable {id}"), Duration::from_secs(10)).map(drop)
}

pub(super) fn set_selected(stable_id: &str, enabled: bool) -> AppResult<()> {
    let (generation, rows) = rows()?;
    let Some(selected) = rows.iter().find(|r| r.display.matches(stable_id)) else {
        if enabled
            && read_state_value("internal_id")?.is_some_and(|v| v.eq_ignore_ascii_case(stable_id))
        {
            return restore_internal_only_safety(
                ActionMode::Execute,
                false,
                INTERNAL_RESTORE_ATTEMPTS,
            );
        }
        return Err("selected display is no longer online".into());
    };
    let id = selected
        .display
        .contextual_display_id()
        .ok_or("missing display id")?;
    if enabled {
        return enable(id);
    }
    if selected.display.is_internal() {
        let candidates = rows
            .iter()
            .filter(|r| r.active && !r.display.is_internal())
            .map(|r| &r.display)
            .collect::<Vec<_>>();
        let action = automatic_off::disable(&candidates, true, ActionMode::Execute, false, false)?;
        if action != AutoWatchAction::DisabledInternal {
            return Err("cannot verify a saved external monitor, keeping the panel on".into());
        }
        return Ok(());
    }
    request(
        &format!("hide-external {generation} {id} {}", unix_timestamp()?),
        Duration::from_secs(10),
    )
    .map(drop)
}

pub(super) fn disable_for(target: &Display) -> AppResult<()> {
    let (generation, rows) = rows()?;
    let external = target.contextual_display_id().ok_or("missing target id")?;
    if !rows.iter().any(|r| {
        r.active
            && r.display.contextual_display_id() == Some(external)
            && automatic_off::same_external_display(&r.display, target)
    }) {
        return Err("target disappeared before automatic disable".into());
    }
    request(
        &format!("off {generation} {external} {}", unix_timestamp()?),
        Duration::from_secs(10),
    )
    .map(drop)
}

// Recheck in the process that actually commits. A queued request must never
// outlive its caller's deadline, a wake, or a change of display identity.
fn commit_off(generation: u32, id: u32, issued: u64) -> AppResult<()> {
    let targets =
        safety_targets("screen-worker", ActionMode::Execute).ok_or("targets unavailable")?;
    let identity = current_external_identity(id);
    if !targets.iter().any(|t| matches_link_identity(t, &identity)) {
        return Err("unverified external identity".into());
    }
    let target = &MonitorTarget::from_display(&identity).ok_or("missing external identity")?;
    let link = || periodic_guard::read_link(std::slice::from_ref(target));
    let before = link().ok_or("no trained physical transport")?;
    let builtin = current_builtin_display_id().ok_or("no online internal display")?;
    let check = || -> AppResult<()> {
        if builtin == id
            || screen_events::backlogged()
            || !view_is_current()
            || !display_active_in_process(builtin)
            || !current_target_active(Some(id), target)?
            || unsafe { CGDisplayIsAsleep(id) != 0 }
            || pending_internal_recovery()?
            || pending_wake_restore()?.is_some()
            || read_clamshell_state(false) != ClamshellState::Open
            || link().as_ref() != Some(&before)
            || unix_timestamp()?
                .checked_sub(issued)
                .is_none_or(|age| age > 2)
            || DISPLAY_GENERATION.load(Ordering::Acquire) != generation
        {
            return Err("automatic off invalidated".into());
        }
        Ok(())
    };
    check()?;
    // A crash after the native write must leave enough information to
    // recover even if neither a REMOVE nor a sleep notification arrives.
    write_support_file(PANEL_OFF, &builtin.to_string())?;
    check()?;
    PANEL_ACTIVATED.store(0, Ordering::Release);
    let result = set_native_display_enabled(builtin, false, ActionMode::Execute, false);
    // A watcher may die or time out while the server is applying the change.
    // Do not rely exclusively on that watcher to undo a raced disconnect.
    if !current_target_active(Some(id), target).unwrap_or(false)
        || link().as_ref() != Some(&before)
        || !matches!(pending_internal_recovery(), Ok(false))
        || !matches!(pending_wake_restore(), Ok(None))
        || !view_is_current()
    {
        mark_external_loss_auto_disable_hold();
        // An unwritable state file must never prevent the undo.
        if let Err(error) = arm_internal_recovery() {
            log_event(&format!("safety: could not arm worker recovery: {error}"));
        }
        automatic_off::invalidate_pending_off();
        if read_clamshell_state(false) != ClamshellState::Closed {
            enable_panel(builtin)?;
        }
        return Err("external lost during configuration".into());
    }
    result
}

fn refresh_blocked() -> AppResult<bool> {
    Ok(pending_internal_recovery()?
        || pending_wake_restore()?.is_some()
        || read_clamshell_state(false) != ClamshellState::Open
        || locked())
}

// A hardware ADD can be missing from the worker's CG view even after
// SLSDetectDisplays. Request one refresh of the already active panel. Only
// the normal watcher can subsequently authorize off, after verification.
fn reconcile_add(serial: u32, entry: u64) -> AppResult<&'static str> {
    let targets =
        safety_targets("physical-add", ActionMode::Execute).ok_or("targets unavailable")?;
    let Some(target) = targets
        .iter()
        .find(|t| hardware_serial(t.serial_id.as_deref()) == Some(serial))
    else {
        return Ok("done\n");
    };
    let _writer = match try_lock_display_mutation() {
        Ok(lock) => lock,
        Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok("defer\n"),
        Err(e) => return Err(e.into()),
    };
    if refresh_blocked()? || !view_is_current() {
        return Ok("defer\n");
    }
    if current_target_active(None, target)? {
        return Ok("done\n");
    }
    let Some(panel) = current_builtin_display_id().filter(|id| display_active_in_process(*id))
    else {
        return Ok("defer\n");
    };
    let link = || periodic_guard::read_link(std::slice::from_ref(target));
    let Some(before) = link().filter(|p| p.entry == entry) else {
        return Ok("defer\n");
    };
    if pending_internal_recovery()?
        || pending_wake_restore()?.is_some()
        || link().as_ref() != Some(&before)
        || current_target_active(None, target)?
    {
        return Ok("defer\n");
    }
    // No probe subprocess and no retry on a timer. A stale transaction can
    // return an error while delivering the missing notifications.
    let result = set_native_display_enabled(panel, true, ActionMode::Execute, false);
    if current_target_active(None, target).unwrap_or(false) && link().as_ref() == Some(&before) {
        log_event("physical-add: refreshed a stale desktop after link training");
        return Ok("done\n");
    }
    log_event(&format!(
        "physical-add: target still missing after refresh ({result:?}), waiting for notification"
    ));
    Ok("verify\n")
}

fn handle(message: &str) -> AppResult<String> {
    match message.split_whitespace().collect::<Vec<_>>().as_slice() {
        ["ready"] => (),
        ["panel-active"] => {
            let active = current_builtin_display_id().is_some_and(|id| {
                id != 0
                    && id == PANEL_ACTIVATED.load(Ordering::Acquire)
                    && display_active_in_process(id)
                    && view_is_current()
            });
            return Ok(if active { "yes\n" } else { "no\n" }.into());
        }
        ["view"] => {
            if !view_is_current() {
                return Ok("stale\n".into());
            }
            let layout = native_layout()?;
            return Ok(if view_is_current() {
                layout
            } else {
                "stale\n".into()
            });
        }
        ["panel-confirmed"] => {
            // The independent rescue probe succeeded. Never manufacture a
            // positive row from it. Retire a reader that still disagrees.
            if !builtin_display_active_in_process() {
                VIEW_SINCE.store(0, Ordering::Release);
            }
        }
        ["physical-add", serial, entry] => {
            return Ok(reconcile_add(serial.parse()?, entry.parse()?)?.into());
        }
        ["layout"] => return native_layout(),
        ["detect"] => detect_displays(ActionMode::Execute, false)?,
        ["enable", id] => {
            let id = id.parse::<u32>()?;
            if id == 0
                || !(query_online_display_ids()?.contains(&id)
                    || remembered_display_ids()?.contains(&id))
            {
                return Err("unknown display id".into());
            }
            set_native_display_enabled(id, true, ActionMode::Execute, false)?;
        }
        ["hide-external", generation, id, issued] => {
            let id = id.parse::<u32>()?;
            let _lock = try_lock_display_mutation()?;
            if read_clamshell_state(false) != ClamshellState::Open
                || !view_is_current()
                || !builtin_display_active_in_process()
                || !query_online_display_ids()?.contains(&id)
                || display_is_builtin(id)
                || pending_wake_restore()?.is_some()
                || pending_internal_recovery()?
                || unix_timestamp()?
                    .checked_sub(issued.parse()?)
                    .is_none_or(|age| age > 2)
                || DISPLAY_GENERATION.load(Ordering::Acquire) != generation.parse::<u32>()?
            {
                return Err("no verified internal screen for this change".into());
            }
            set_native_display_enabled(id, false, ActionMode::Execute, false)?;
        }
        ["on", id] => {
            let id = id.parse::<u32>()?;
            if id == 0 || (query_online_display_ids()?.contains(&id) && !display_is_builtin(id)) {
                return Err("refusing external recovery ID".into());
            }
            enable_panel(id)?;
        }
        ["off", generation, id, issued] => {
            commit_off(generation.parse()?, id.parse()?, issued.parse()?)?
        }
        _ => return Err("unknown screen request".into()),
    }
    Ok("\n".into())
}

pub(super) fn serve() -> AppResult<()> {
    // Only the supervisor binds the file. A worker cannot replace another
    // instance's socket, even if launched by hand.
    let listener = UnixListener::from(io::stdin().as_fd().try_clone_to_owned()?);
    if listener.local_addr()?.as_pathname() != Some(support_file_path(SOCKET)?.as_path()) {
        return Err("missing guard listener".into());
    }
    note_view();
    require_graphics_session()?;
    let (tx, rx) = mpsc::channel();
    let registration = register_display_reconfiguration_callback(tx);
    if !registration.registered {
        return Err("could not monitor display reconfiguration".into());
    }
    if screen_events::install() {
        log_event("screen worker: listening for WindowServer display notifications");
    } else {
        log_event("screen worker: event port unavailable, retaining physical and wake checks");
    }
    let clients = Arc::new(Mutex::new(Vec::<UnixStream>::new()));
    let subscribers = Arc::clone(&clients);
    let parent = unsafe { libc::getppid() };
    thread::spawn(move || {
        loop {
            let (id, flags) = match rx.recv_timeout(Duration::from_secs(5)) {
                Ok(WatchEvent::DisplayChanged(change)) => (change.display, change.flags),
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
                _ => (0, 0),
            };
            if unsafe { libc::getppid() } != parent {
                std::process::exit(0);
            }
            let packet = ((u64::from(id) << 32) | u64::from(flags)).to_be_bytes();
            subscribers
                .lock()
                .unwrap()
                .retain_mut(|socket| socket.write_all(&packet).is_ok());
        }
    });
    // A synchronous accept on the main thread starves the notification
    // source. In particular an external ADD can remain invisible until
    // the next local configuration transaction, even after SLSDetectDisplays.
    thread::spawn(move || {
        if let Err(error) = serve_requests(listener, clients) {
            log_event(&format!("screen worker: request loop failed: {error}"));
        }
        std::process::exit(1);
    });
    unsafe extern "C" {
        fn CFRunLoopRun();
        fn dispatch_main() -> !;
    }
    unsafe {
        CFRunLoopRun();
        // A run loop without installed sources can return immediately.
        dispatch_main()
    }
}

fn serve_requests(listener: UnixListener, clients: Arc<Mutex<Vec<UnixStream>>>) -> AppResult<()> {
    for stream in listener.incoming() {
        let mut socket = stream?;
        if same_user(&socket).is_err() {
            continue;
        }
        let _ = socket.set_read_timeout(Some(Duration::from_millis(500)));
        let _ = socket.set_write_timeout(Some(Duration::from_millis(500)));
        let mut command = String::new();
        if (&socket).take(128).read_to_string(&mut command).is_err() || command.len() >= 128 {
            continue;
        }
        if command == "events" {
            socket.set_nonblocking(true)?;
            clients.lock().unwrap().push(socket);
            continue;
        }
        match handle(&command) {
            Ok(body) => {
                let _ = write!(socket, "ok\n{body}");
            }
            Err(e) => {
                let _ = writeln!(socket, "{e}");
            }
        }
    }
    Ok(())
}

pub(super) fn subscribe(tx: mpsc::Sender<WatchEvent>) {
    thread::spawn(move || {
        loop {
            if let Ok(mut stream) = open("events", Duration::from_secs(15)) {
                let mut bytes = [0u8; 8];
                while stream.read_exact(&mut bytes).is_ok() {
                    let packed = u64::from_be_bytes(bytes);
                    if packed == 0 {
                        continue;
                    }
                    let display = (packed >> 32) as u32;
                    let flags = packed as u32;
                    DISPLAY_GENERATION.fetch_add(1, Ordering::AcqRel);
                    automatic_off::observe_change(display, flags);
                    if tx
                        .send(WatchEvent::DisplayChanged(DisplayChange { display, flags }))
                        .is_err()
                    {
                        return;
                    }
                }
            }
            DISPLAY_GENERATION.fetch_add(1, Ordering::AcqRel);
            // Give the supervisor time to bind the replacement socket before
            // an immediate reconcile starts a separate emergency client.
            thread::sleep(Duration::from_millis(250));
            if tx.send(WatchEvent::Reconcile).is_err() {
                return;
            }
            thread::sleep(Duration::from_millis(750));
        }
    });
}

pub(super) fn remove_inactive_socket() -> AppResult<()> {
    let path = support_file_path(SOCKET)?;
    if let Ok(meta) = path.symlink_metadata() {
        if !meta.file_type().is_socket() || meta.uid() != unsafe { libc::geteuid() } {
            return Err("unsafe screen socket path".into());
        }
        if matches!(UnixStream::connect(&path), Err(e) if e.kind() == io::ErrorKind::ConnectionRefused)
        {
            fs::remove_file(&path)?;
        }
    }
    Ok(())
}

fn bind() -> AppResult<UnixListener> {
    let path = support_file_path(SOCKET)?;
    fs::create_dir_all(path.parent().ok_or("no socket directory")?)?;
    remove_inactive_socket()?;
    let listener = UnixListener::bind(&path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    Ok(listener)
}

pub(super) fn launched() -> bool {
    (unsafe { libc::getppid() == 1 }) && env::var("XPC_SERVICE_NAME").as_deref() == Ok(GUARD_LABEL)
}

fn guard_interval() -> Duration {
    let seconds = launch_agents_dir()
        .ok()
        .and_then(|dir| fs::read_to_string(dir.join(format!("{GUARD_LABEL}.plist"))).ok())
        .and_then(|plist| {
            plist
                .split_once("<key>StartInterval</key>")?
                .1
                .trim_start()
                .strip_prefix("<integer>")?
                .split_once("</integer>")?
                .0
                .trim()
                .parse::<u64>()
                .ok()
        })
        .unwrap_or(DEFAULT_GUARD_INTERVAL_SECS);
    Duration::from_secs(seconds.max(5))
}

pub(super) fn supervise(verbose: bool) -> AppResult<()> {
    let err = match supervise_worker(verbose) {
        Ok(()) => return Ok(()),
        Err(e) => e,
    };
    // A full disk, a bad socket path or a failed exec must not disable the
    // existing launchd safety check. StartInterval will try again next tick.
    CLIENT.store(false, Ordering::Release);
    log_event(&format!("emergency fallback: worker unavailable: {err}"));
    // Without the worker there may be neither a prior transport observation
    // nor a reliable wake record. A stale CG row cannot cancel this rescue.
    // The pending path requires an active panel or a trained, verified target.
    automatic_off::invalidate_pending_off();
    mark_external_loss_auto_disable_hold();
    if let Err(error) = arm_internal_recovery() {
        log_event(&format!("safety: could not persist worker loss: {error}"));
        if read_clamshell_state(verbose) != ClamshellState::Closed && !builtin_display_active() {
            return restore_internal_only_safety(
                ActionMode::Execute,
                verbose,
                INTERNAL_RESTORE_ATTEMPTS,
            );
        }
        return Ok(());
    }
    periodic_guard::run(verbose)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AddPhase {
    Refresh,
    Verify(Instant),
}

struct LinkChanges {
    observed: Vec<physical_link::ActivityHint>,
    pending: BTreeMap<physical_link::ActivityHint, AddPhase>,
}

impl LinkChanges {
    // A deferred addition must still count as present for loss detection.
    // Never carry its work across a different registry entry or an unplug.
    fn observe(
        &mut self,
        current: Vec<physical_link::ActivityHint>,
        saved: impl Fn(u32) -> bool,
    ) -> bool {
        self.pending
            .retain(|p, _| current.contains(p) && saved(p.serial));
        for p in &current {
            if p.trained && saved(p.serial) && !self.observed.contains(p) {
                self.pending.insert(*p, AddPhase::Refresh);
            }
        }
        let lost = self
            .observed
            .iter()
            .any(|p| saved(p.serial) && !current.iter().any(|q| q.serial == p.serial));
        self.observed = current;
        lost
    }
}

// A refresh can fail to deliver any notification at all. Retire only the
// stale reader, under the writer lock, after checking the same live link.
// The replacement starts with the current links as its baseline, so this
// attachment cannot cause a restart loop. No off request is issued here.
fn verify_refresh(
    added: physical_link::ActivityHint,
    child: &mut std::process::Child,
) -> AppResult<bool> {
    let _writer = match try_lock_display_mutation() {
        Ok(lock) => lock,
        Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(false),
        Err(e) => return Err(e.into()),
    };
    if refresh_blocked()? {
        return Ok(false);
    }
    let (_, rows) = rows()?;
    if rows.iter().any(|r| {
        !r.display.is_internal()
            && hardware_serial(r.display.serial_id.as_deref()) == Some(added.serial)
    }) {
        return Ok(true);
    }
    if !rows
        .iter()
        .any(|r| r.display.is_internal() && r.active && !r.asleep)
        || !physical_link::activity_hint().is_some_and(|ports| ports.contains(&added))
        || pending_wake_restore()?.is_some()
        || pending_internal_recovery()?
    {
        return Ok(false);
    }
    log_event("physical-add: trained target still missing, replacing stale screen worker");
    child.kill()?;
    child.wait()?;
    Ok(true)
}

fn check_link_change(
    links: &mut LinkChanges,
    child: &mut std::process::Child,
    last_replacement: &mut BTreeMap<ViewIssue, u64>,
    checks: &mut std::collections::VecDeque<Instant>,
    verbose: bool,
) -> AppResult<()> {
    let Some(current) = physical_link::activity_hint() else {
        return Ok(());
    };
    if current == links.observed && links.pending.is_empty() {
        return Ok(());
    }
    let Some(targets) = safety_targets("physical-change", ActionMode::Execute) else {
        return Ok(());
    };
    let saved = |serial| {
        targets
            .iter()
            .any(|t| hardware_serial(t.serial_id.as_deref()) == Some(serial))
    };
    if links.observe(current, saved) {
        // Wake recovery may just have independently verified the panel and
        // invalidated this worker. Recheck the loss with its replacement.
        if matches!(retire_stale_reader(child, last_replacement), Ok(true)) {
            return Ok(());
        }
        // Do not wait 30 seconds for the full guard when CG missed REMOVE.
        // The normal rescue decision still checks the lid and other outputs.
        run_internal_guard_once("physical-loss", ActionMode::Execute, verbose)?;
    }
    for (added, phase) in links.pending.clone() {
        match phase {
            AddPhase::Refresh => {
                let reply = request(
                    &format!("physical-add {} {}", added.serial, added.entry),
                    Duration::from_secs(12),
                );
                match reply.as_deref() {
                    Ok("defer\n") => continue,
                    Ok("done\n") => {
                        links.pending.remove(&added);
                        continue;
                    }
                    Ok("verify\n") => {}
                    other => log_event(&format!("physical-add: uncertain refresh: {other:?}")),
                }
                // A timed out request may have committed. Only check its
                // result, never replay the native transaction on a timer.
                let at = Instant::now() + Duration::from_secs(2);
                links.pending.insert(added, AddPhase::Verify(at));
                checks.insert(checks.partition_point(|&t| t < at), at);
            }
            AddPhase::Verify(at) => {
                if Instant::now() < at || !verify_refresh(added, child)? {
                    continue;
                }
                links.pending.remove(&added);
                if child.try_wait()?.is_some() {
                    break;
                }
            }
        }
    }
    Ok(())
}

// A service may be published before the monitor has an identity or a trained
// link. Recheck only during this bounded window following an actual event.
// A burst replaces the deadlines instead of starting competing timers.
fn link_checks(now: Instant) -> std::collections::VecDeque<Instant> {
    [0, 350, 1_200, 2_500, 4_500, 7_500]
        .map(|ms| now + Duration::from_millis(ms))
        .into()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum ViewIssue {
    Stale,
    MissingMain,
}

fn classify_view(reply: &str) -> AppResult<Option<ViewIssue>> {
    if reply == "stale\n" {
        return Ok(Some(ViewIssue::Stale));
    }
    let (_, rows) = parse_layout(reply)?;
    if rows
        .iter()
        .any(|r| !r.display.is_internal() && r.active && !r.asleep)
        && !rows
            .iter()
            .any(|r| r.display.is_main || r.display.is_internal())
    {
        Ok(Some(ViewIssue::MissingMain))
    } else {
        Ok(None)
    }
}

fn view_issue() -> AppResult<Option<ViewIssue>> {
    classify_view(&request("view", BUILTIN_PROBE_TIMEOUT)?)
}

// A healthy socket is not evidence of a complete desktop. Check independently
// of ADD: the saved monitor can already be present, even on the same link.
// A bad wake clock or a persistently incomplete desktop must not cause a
// worker restart loop. A new wake permits a fresh attempt.
fn retire_stale_reader(
    child: &mut std::process::Child,
    last: &mut BTreeMap<ViewIssue, u64>,
) -> AppResult<bool> {
    let Some(wake) = wake_stamp() else {
        return Ok(false);
    };
    let Some(issue) = view_issue()? else {
        last.clear();
        return Ok(false);
    };
    if last.get(&issue) == Some(&wake) || read_clamshell_state(false) != ClamshellState::Open {
        return Ok(false);
    }
    // A late completed callback can make the existing worker usable.
    thread::sleep(Duration::from_millis(250));
    let _lock = match try_lock_display_mutation() {
        Ok(lock) => lock,
        Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(false),
        Err(e) => return Err(e.into()),
    };
    if wake_stamp() != Some(wake)
        || read_clamshell_state(false) != ClamshellState::Open
        || view_issue()? != Some(issue)
    {
        return Ok(false);
    }
    log_event(&format!(
        "guard: replacing screen worker after repeated {issue:?} view, wake={wake}"
    ));
    child.kill()?;
    child.wait()?;
    last.insert(issue, wake);
    Ok(true)
}

fn supervise_worker(verbose: bool) -> AppResult<()> {
    let interval = guard_interval();
    let exe = env::current_exe()?;
    // The interactive process may be absent or stopped while the lid is
    // closed. Keep sleep intent and wake-up delivery independent of it.
    let power = start_power_event_source(true)
        .map_err(|e| {
            log_event(&format!(
                "guard: power notifications unavailable, keeping periodic recovery: {e}"
            ));
            e
        })
        .ok();
    CLIENT.store(true, Ordering::Release);
    let mut last_replacement = BTreeMap::new();
    // Do not absorb an ADD that arrived during a reader replacement into
    // the new worker's baseline. Only completed checks leave the queue.
    let mut links = LinkChanges {
        observed: physical_link::activity_hint().unwrap_or_default(),
        pending: BTreeMap::new(),
    };
    let mut checks = std::collections::VecDeque::<Instant>::new();
    loop {
        // Rebinding discards any writes queued for a previous worker.
        let socket = OwnedFd::from(bind()?);
        let mut child = Command::new(&exe).arg("__screens").stdin(socket).spawn()?;
        log_event(&format!(
            "guard: screen worker pid={} interval={}s",
            child.id(),
            interval.as_secs()
        ));
        let mut ready = false;
        loop {
            let started = Instant::now();
            if check().is_err() && request("ready", Duration::from_secs(10)).is_err() {
                let _ = child.kill();
                let _ = child.wait();
                break;
            }
            ready = true;
            match retire_stale_reader(&mut child, &mut last_replacement) {
                Ok(true) => break,
                Err(e) => log_event(&format!("guard: could not verify screen view: {e}")),
                Ok(false) => {}
            }
            if let Err(e) = periodic_guard::run(verbose) {
                log_event(&format!("guard: periodic recovery failed: {e}"));
            }
            if child.try_wait()?.is_some() {
                break;
            }
            // Also notice a missed notification at the existing guard tick.
            if let Err(e) = check_link_change(
                &mut links,
                &mut child,
                &mut last_replacement,
                &mut checks,
                verbose,
            ) {
                log_event(&format!("guard: physical change: {e}"));
            }
            while started.elapsed() < interval {
                if child.try_wait()?.is_some() {
                    break;
                }
                let now = Instant::now();
                if checks.front().is_some_and(|&when| when <= now) {
                    checks.retain(|&when| when > now);
                    if matches!(
                        retire_stale_reader(&mut child, &mut last_replacement),
                        Ok(true)
                    ) {
                        break;
                    }
                    if let Err(e) = check_link_change(
                        &mut links,
                        &mut child,
                        &mut last_replacement,
                        &mut checks,
                        verbose,
                    ) {
                        log_event(&format!("guard: physical change: {e}"));
                    }
                    continue;
                }
                // A child status check reads no display or registry state.
                let mut delay = interval
                    .saturating_sub(started.elapsed())
                    .min(Duration::from_secs(5));
                if let Some(&when) = checks.front() {
                    delay = delay.min(when.saturating_duration_since(now));
                }
                if let Some((events, _)) = &power {
                    match events.recv_timeout(delay) {
                        Ok(PowerEvent::SystemHasPoweredOn) => {
                            checks = link_checks(Instant::now());
                            break;
                        }
                        Ok(PowerEvent::TransportChanged) => {
                            if checks.is_empty() {
                                log_event("guard: physical display notification");
                            }
                            checks = link_checks(Instant::now());
                        }
                        Err(mpsc::RecvTimeoutError::Disconnected) => thread::sleep(delay),
                        _ => {}
                    }
                } else {
                    thread::sleep(delay);
                }
            }
            if child.try_wait()?.is_some() {
                break;
            }
        }
        if !ready {
            return Err("screen worker failed to start".into());
        }
        // There may have been a committed off just before the worker died.
        // Force a full recovery check, even with a recent cached link.
        log_event("guard: screen worker lost, checking recovery after replacement");
        automatic_off::invalidate_pending_off();
        periodic_guard::forget_pre_restore_link();
        let _ = arm_internal_recovery();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PANEL: &str = "1 true true false true false 1512x982 panel s300";
    const EXTERNAL: &str = "5 false true false false false 2560x1440 abc s42";
    const LINK: physical_link::ActivityHint = physical_link::ActivityHint {
        entry: 1,
        serial: 42,
        trained: true,
    };

    #[test]
    fn a_deferred_add_survives_unchanged_scans_but_a_completed_add_does_not_repeat() {
        let mut links = LinkChanges {
            observed: vec![],
            pending: BTreeMap::new(),
        };
        let saved = |serial| serial == 42;
        for _ in 0..8 {
            assert!(!links.observe(vec![LINK], saved));
            assert_eq!(links.pending.get(&LINK), Some(&AddPhase::Refresh));
        }
        let verify = AddPhase::Verify(Instant::now());
        links.pending.insert(LINK, verify);
        assert!(!links.observe(vec![LINK], saved));
        assert_eq!(links.pending.get(&LINK), Some(&verify));
        links.pending.remove(&LINK);
        assert!(!links.observe(vec![LINK], saved));
        assert!(links.pending.is_empty());
    }

    #[test]
    fn unplug_cancels_the_deferred_refresh_or_verification_and_still_reports_loss() {
        for phase in [AddPhase::Refresh, AddPhase::Verify(Instant::now())] {
            let mut links = LinkChanges {
                observed: vec![LINK],
                pending: BTreeMap::from([(LINK, phase)]),
            };
            assert!(links.observe(vec![], |_| true));
            assert!(links.pending.is_empty());
            assert!(!links.observe(vec![], |_| true));
        }
    }

    #[test]
    fn retraining_retires_the_previous_check_and_requires_a_saved_trained_link() {
        let mut links = LinkChanges {
            observed: vec![LINK],
            pending: BTreeMap::from([(LINK, AddPhase::Verify(Instant::now()))]),
        };
        let new = physical_link::ActivityHint { entry: 2, ..LINK };
        let idle = physical_link::ActivityHint {
            trained: false,
            ..new
        };
        assert!(!links.observe(vec![idle], |_| true));
        assert!(links.pending.is_empty());
        assert!(!links.observe(vec![new], |_| true));
        assert_eq!(links.pending, BTreeMap::from([(new, AddPhase::Refresh)]));
        assert!(!links.observe(vec![new], |_| false));
        assert!(links.pending.is_empty());
    }

    #[test]
    fn physical_checks_end_after_one_short_settling_window() {
        let now = Instant::now();
        let mut checks = link_checks(now);
        assert_eq!(checks.pop_front(), Some(now));
        assert!(checks.iter().is_sorted());
        assert_eq!(checks.len(), 5);
        checks.retain(|&when| when > now + Duration::from_secs(8));
        assert!(checks.is_empty());
    }

    #[test]
    fn a_missed_wake_cannot_reuse_a_positive_panel_observation() {
        assert!(same_wake(11, Some(10)));
        assert!(!same_wake(11, Some(11)));
        assert!(!same_wake(11, None));
        assert!(!same_wake(0, None));
        assert!(!same_wake(0, Some(0)));
    }

    #[test]
    fn activation_evidence_is_for_one_panel_and_ends_at_disable_or_wake() {
        note_view();
        observe_panel_change(1, K_CG_DISPLAY_ENABLED_FLAG);
        observe_panel_change(5, K_CG_DISPLAY_REMOVE_FLAG);
        assert_eq!(PANEL_ACTIVATED.load(Ordering::Acquire), 1);
        observe_panel_change(1, K_CG_DISPLAY_DISABLED_FLAG | K_CG_DISPLAY_ADD_FLAG);
        assert_eq!(PANEL_ACTIVATED.load(Ordering::Acquire), 0);
        observe_panel_change(1, K_CG_DISPLAY_ADD_FLAG);
        VIEW_SINCE.store(0, Ordering::Release);
        note_view();
        assert_eq!(PANEL_ACTIVATED.load(Ordering::Acquire), 0);
    }

    #[test]
    fn a_saved_active_external_cannot_hide_an_incomplete_wake_view() {
        assert_eq!(classify_view("stale\n").unwrap(), Some(ViewIssue::Stale));
        let missing_panel = format!("12\n{EXTERNAL}\n");
        assert_eq!(
            classify_view(&missing_panel).unwrap(),
            Some(ViewIssue::MissingMain)
        );
        let complete = format!("{missing_panel}{PANEL}\n");
        assert_eq!(classify_view(&complete).unwrap(), None);
        let layout = ParsedDisplayplacer {
            displays: parse_layout(&complete)
                .unwrap()
                .1
                .into_iter()
                .map(|r| r.display)
                .collect(),
            raw: String::new(),
            restore_command: None,
        };
        assert_eq!(
            auto_watch_action_for_state(&layout, true, false),
            AutoWatchAction::DisabledInternal
        );
        assert!(classify_view("12\nmalformed\n").is_err());
    }

    #[test]
    fn healthy_external_only_sleep_and_screenless_recovery_do_not_restart_the_reader() {
        for body in [
            "7\n5 false true false true false 2560x1440 abc s42\n",
            "7\n5 false true false false true 2560x1440 abc s42\n",
            "7\n5 false false false false false 2560x1440 abc s42\n",
            "7\n",
        ] {
            assert_eq!(classify_view(body).unwrap(), None);
        }
    }

    #[test]
    fn kernel_wake_time_is_readable_without_a_windowserver_connection() {
        assert!(wake_stamp().is_some());
    }

    #[test]
    fn layout_preserves_native_roles_and_distinguishes_mirroring_from_activity() {
        let (epoch, rows) = parse_layout(&format!(
            "123\n{PANEL}\n{EXTERNAL}\n9 false false true false false 1920x1080 - -\n"
        ))
        .unwrap();
        assert_eq!(epoch, 123);
        assert!(rows[0].display.is_internal() && rows[0].display.is_main);
        assert!(!rows[1].display.is_internal() && rows[1].active);
        assert_eq!(rows[1].display.contextual_display_id(), Some(5));
        assert_eq!(rows[1].display.stable_id(), Some("ABC"));
        assert!(rows[2].display.is_enabled() && !rows[2].active);
        assert!(!rows[2].display.has_stable_identity());
    }

    #[test]
    fn ambiguous_or_duplicated_screen_ids_cannot_authorize_off() {
        assert!(parse_layout(&format!("0\n{PANEL}\n{PANEL}\n")).is_err());
        assert!(parse_layout("4\n1 true true\n").is_err());
        assert!(parse_layout("").is_err());
        assert_eq!(parse_layout("5\n").unwrap().1.len(), 0);
        assert!(handle("off 12").is_err());
        assert!(handle("on 0").is_err());
        assert!(handle("off 12 1 22 extra").is_err());
    }

    #[test]
    fn an_online_ghost_cannot_veto_recovery_without_physical_evidence() {
        let mut rows = parse_layout(&format!("0\n{EXTERNAL}\n")).unwrap().1;
        let row = &mut rows[0];
        let port = physical_link::Port {
            serial: 42,
            source: true,
            high: true,
            active: true,
            sinks: 1,
            lanes: 4,
            rate: 5400,
            ..Default::default()
        };
        assert!(corroborated(row, Some(&[port]), false));
        assert!(!corroborated(row, None, true));
        assert!(!corroborated(row, Some(&[]), true));
        assert!(!corroborated(
            row,
            Some(&[physical_link::Port { serial: 43, ..port }]),
            true
        ));
        let idle = physical_link::Port {
            lanes: 0,
            active: false,
            ..port
        };
        assert!(!corroborated(row, Some(&[idle]), true));
        row.asleep = true;
        assert!(corroborated(row, Some(&[idle]), true));
        assert!(!corroborated(
            row,
            Some(&[physical_link::Port {
                high: false,
                ..idle
            }]),
            true
        ));
        assert!(!corroborated(
            row,
            Some(&[physical_link::Port { sinks: 0, ..idle }]),
            true
        ));
        assert!(!corroborated(row, Some(&[idle]), false));
    }

    #[test]
    fn a_raw_uuid_lease_only_accepts_the_original_live_monitor() {
        let mut d = parse_layout(&format!("0\n{EXTERNAL}\n"))
            .unwrap()
            .1
            .remove(0)
            .display;
        let claim = raw_watch::identity(&d).unwrap();
        assert!(matches_link_identity(&claim, &d));
        d.persistent_id = Some("reused-id".into());
        assert!(!matches_link_identity(&claim, &d));
    }

    #[test]
    fn standby_needs_the_same_live_sink_even_when_the_link_is_idle() {
        let port = physical_link::Port {
            serial: 42,
            active: true,
            high: true,
            sinks: 1,
            rate: 0,
            ..Default::default()
        };
        assert!(standby_sink(&port, 42));
        assert!(!port.trained_source());
        assert!(!standby_sink(&port, 43));
        assert!(!standby_sink(
            &physical_link::Port {
                high: false,
                ..port
            },
            42
        ));
        assert!(!standby_sink(
            &physical_link::Port {
                active: false,
                ..port
            },
            42
        ));
        assert!(!standby_sink(&physical_link::Port { sinks: 0, ..port }, 42));
        assert!(!standby_sink(&physical_link::Port { rate: 3, ..port }, 42));
    }

    #[test]
    fn local_socket_peers_share_a_uid() {
        let (a, b) = UnixStream::pair().unwrap();
        same_user(&a).unwrap();
        same_user(&b).unwrap();
    }
}
