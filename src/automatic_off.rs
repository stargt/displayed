use super::{
    ActionMode, AppResult, AutoWatchAction, ClamshellState, DISPLAY_GENERATION, Display,
    INTERNAL_RESTORE_ATTEMPTS, K_CG_DISPLAY_ADD_FLAG, K_CG_DISPLAY_DISABLED_FLAG,
    K_CG_DISPLAY_REMOVE_FLAG, MonitorTarget, ParsedDisplayplacer, TargetPresence,
    WAKE_AUTO_DISABLE_HOLD_FILE_NAME, any_target_connected, clear_wake_auto_disable_hold,
    disable_internal_from_snapshot, fresh_guard_presence, load_displayplacer, load_targets,
    log_event, normalized_persistent_identity, pending_internal_recovery, pending_wake_restore,
    periodic_guard, probe_display_active, read_clamshell_state, read_support_file,
    restore_after_display_losses, restore_internal_only_safety, safety_targets,
    same_display_identity, state_value_from_body, support_file_path, try_lock_display_mutation,
    wake_auto_disable_hold,
};
use std::{
    collections::VecDeque,
    fs::File,
    io,
    sync::{Mutex, atomic::Ordering},
    time::SystemTime,
};

pub(super) const LOCK_NAME: &str = "wake-recovery.lock";

// Only explicit additions are positive evidence after wake. General layout callbacks
// and the built-in panel's own enable cannot authorize hiding it again. Bound the
// history even on drivers that recycle IDs without sending matching remove events.
static RECENT_ADDS: Mutex<VecDeque<(u32, u64)>> = Mutex::new(VecDeque::new());

pub(super) fn observe_change(id: u32, flags: u32) {
    if flags & (K_CG_DISPLAY_ADD_FLAG | K_CG_DISPLAY_REMOVE_FLAG | K_CG_DISPLAY_DISABLED_FLAG) == 0
    {
        return;
    }
    if let Ok(mut adds) = RECENT_ADDS.lock() {
        let now = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .ok()
            .and_then(|d| u64::try_from(d.as_micros()).ok())
            .unwrap_or(0);
        record_change(&mut adds, id, flags, now);
    }
}

fn record_change(adds: &mut VecDeque<(u32, u64)>, id: u32, flags: u32, now: u64) {
    if flags & (K_CG_DISPLAY_REMOVE_FLAG | K_CG_DISPLAY_DISABLED_FLAG) != 0 {
        adds.retain(|(stored, _)| *stored != id);
    } else if flags & K_CG_DISPLAY_ADD_FLAG != 0 {
        adds.retain(|(stored, _)| *stored != id);
        if adds.len() == 32 {
            adds.pop_front();
        }
        adds.push_back((id, now));
    }
}

fn hold_start() -> AppResult<Option<u64>> {
    let Some(body) = read_support_file(WAKE_AUTO_DISABLE_HOLD_FILE_NAME)? else {
        return Ok(None);
    };
    if let Some(start) = state_value_from_body(&body, "wake_us").and_then(|v| v.parse().ok()) {
        return Ok(Some(start));
    }
    // Older hold files have only whole-second timestamps. Use the file's precise
    // modification time so an earlier addition in the same second cannot pass.
    let modified = support_file_path(WAKE_AUTO_DISABLE_HOLD_FILE_NAME)?
        .metadata()?
        .modified()?;
    Ok(Some(u64::try_from(
        modified.duration_since(SystemTime::UNIX_EPOCH)?.as_micros(),
    )?))
}

fn added_since(adds: &VecDeque<(u32, u64)>, id: u32, since: u64) -> bool {
    adds.iter()
        .any(|&(stored, time)| stored == id && time > since)
}

// A validated Thunderbolt endpoint with an unknown DP role needs both
// native identity and the original trained transport across the off commit.
enum DriveProof {
    Activity,
    Tunnel {
        link: periodic_guard::Link,
        target: MonitorTarget,
    },
}

impl DriveProof {
    fn for_target(
        display: &Display,
        id: u32,
        hold: Option<u64>,
        saved: Option<&[MonitorTarget]>,
    ) -> Option<Self> {
        if super::screens::client() {
            // A resident CG snapshot can outlive an unplug, even across a
            // missed callback. A mere ADD is never enough to authorize off.
            let target = MonitorTarget::from_display(display)?;
            if !target.matches_tunnel_identity(display)
                || saved.is_some_and(|targets| {
                    !targets.iter().any(|t| t.matches_tunnel_identity(display))
                })
            {
                return None;
            }
            let link = periodic_guard::read_link(std::slice::from_ref(&target))?;
            return Some(Self::Tunnel { link, target });
        }
        if hold.is_none_or(|since| {
            RECENT_ADDS
                .lock()
                .is_ok_and(|adds| added_since(&adds, id, since))
        }) {
            return Some(Self::Activity);
        }
        let target = MonitorTarget::from_display(display)?;
        let link = periodic_guard::read_link(std::slice::from_ref(&target))?;
        if !link.is_tunnel() {
            return Some(Self::Activity);
        }
        if saved.is_some_and(|targets| !targets.iter().any(|t| t.matches_tunnel_identity(display)))
        {
            return None;
        }
        Some(Self::Tunnel { link, target })
    }

    fn driven(&self, id: u32) -> AppResult<bool> {
        match self {
            Self::Activity => probe_display_active(id),
            Self::Tunnel { link, target } => Ok(super::probe_active(Some(id), Some(target))?
                && periodic_guard::read_link(std::slice::from_ref(target)).as_ref() == Some(link)),
        }
    }
}

fn rescue_pending() -> AppResult<bool> {
    Ok(pending_internal_recovery()? || pending_wake_restore()?.is_some())
}

// A stuck watcher may hold the writer lock. An emergency enable is permitted to
// preempt it. Invalidate that writer's decision across processes before recovery.
pub(super) fn invalidate_pending_off() {
    let touch = || -> AppResult<()> {
        let path = support_file_path(LOCK_NAME)?;
        match File::options().write(true).open(path) {
            Ok(file) => Ok(file.set_modified(SystemTime::now())?),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.into()),
        }
    };
    if let Err(error) = touch() {
        log_event(&format!(
            "safety: could not invalidate in-flight auto-off: {error}"
        ));
    }
}

fn last_recovery(lock: Option<&File>) -> io::Result<Option<SystemTime>> {
    lock.map(|file| file.metadata()?.modified()).transpose()
}

fn try_writer(mode: ActionMode) -> AppResult<Option<File>> {
    if mode == ActionMode::DryRun {
        return Ok(None);
    }
    match try_lock_display_mutation() {
        Ok(file) => Ok(Some(file)),
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => Ok(None),
        Err(error) => Err(error.into()),
    }
}

pub(super) fn same_external_display(d: &Display, original: &Display) -> bool {
    if d.is_internal() || d.remembered_absent || !original.has_stable_identity() {
        return false;
    }
    // A conflicting UUID identifies a different monitor even if a serial is duplicated.
    match (
        normalized_persistent_identity(d.persistent_id.as_deref()),
        normalized_persistent_identity(original.persistent_id.as_deref()),
    ) {
        (Some(current), Some(previous)) => current == previous,
        _ => same_display_identity(d, original),
    }
}

fn same_external<'a>(layout: &'a ParsedDisplayplacer, original: &Display) -> Option<&'a Display> {
    layout
        .displays
        .iter()
        .find(|d| same_external_display(d, original))
}

fn target_is_driven(
    layout: &ParsedDisplayplacer,
    original: &Display,
    probe: impl FnOnce(u32) -> AppResult<bool>,
) -> AppResult<bool> {
    let Some(id) = same_external(layout, original)
        .filter(|display| display.is_enabled())
        .and_then(Display::contextual_display_id)
    else {
        return Ok(false);
    };
    probe(id)
}

fn can_commit(generation: u32, current_generation: u32, wake_pending: bool) -> bool {
    generation == current_generation && !wake_pending
}

pub(super) fn disable(
    candidates: &[&Display],
    saved: bool,
    mode: ActionMode,
    force: bool,
    verbose: bool,
) -> AppResult<AutoWatchAction> {
    let generation = DISPLAY_GENERATION.load(Ordering::Acquire);
    let lock = try_writer(mode)?;
    if mode == ActionMode::Execute && (lock.is_none() || rescue_pending()?) {
        return Ok(AutoWatchAction::None);
    }

    let recovery = last_recovery(lock.as_ref())?;
    let fresh = load_displayplacer()?;
    if !fresh
        .displays
        .iter()
        .any(|d| d.is_internal() && d.is_enabled())
    {
        return Ok(AutoWatchAction::None);
    }
    let hold = hold_start()?;
    let configured = if saved { Some(load_targets()?) } else { None };
    let mut driven = None;
    for original in candidates {
        let Some(target) = same_external(&fresh, original).filter(|d| d.is_enabled()) else {
            continue;
        };
        if configured
            .as_ref()
            .is_some_and(|targets| !targets.iter().any(|t| t.matches_display(target)))
        {
            continue;
        }
        if let Some(id) = target.contextual_display_id()
            && original.contextual_display_id() == Some(id)
            && let Some(proof) = DriveProof::for_target(target, id, hold, configured.as_deref())
            && proof.driven(id)?
        {
            driven = Some((target, id, proof));
            break;
        }
    }
    let Some((target, id, proof)) = driven else {
        return Ok(AutoWatchAction::None);
    };
    let wake_pending = rescue_pending()?;
    if last_recovery(lock.as_ref())? != recovery
        || !can_commit(
            generation,
            DISPLAY_GENERATION.load(Ordering::Acquire),
            wake_pending,
        )
    {
        return Ok(AutoWatchAction::None);
    }

    let result = if super::screens::client() && mode == ActionMode::Execute {
        super::screens::disable_for(target)
    } else {
        disable_internal_from_snapshot(&fresh, None, mode, force, false, verbose)
    };
    if mode == ActionMode::DryRun {
        result?;
        return Ok(AutoWatchAction::DisabledInternal);
    }
    // A physical disconnect can still race the OS configuration call. Even an error
    // (such as a timed-out client) can follow a committed write. Verify both panels
    // before releasing the writer, then route a lost screen through urgent recovery.
    let tunnel_target = matches!(proof, DriveProof::Tunnel { .. }).then_some(target);
    let mut observed_ids = vec![id];
    let mut verify = || -> AppResult<(bool, bool)> {
        let layout = load_displayplacer()?;
        let external_driven = target_is_driven(&layout, target, |current| {
            if tunnel_target.is_some() && !observed_ids.contains(&current) {
                observed_ids.push(current);
            }
            proof.driven(current)
        })?;
        let internal_enabled = layout
            .displays
            .iter()
            .any(|d| d.is_internal() && d.is_enabled());
        if result.is_err() && external_driven && !internal_enabled {
            // A displayplacer configuration can take effect even when the client
            // exits nonzero. Independently confirm the exact target and the
            // built-in's absence before accepting this apparent success.
            let identity =
                MonitorTarget::from_display(target).ok_or("external identity unavailable")?;
            let (external, builtin, matched) = fresh_guard_presence(&[identity], &[])?;
            return Ok((external && matched == TargetPresence::Connected, builtin));
        }
        Ok((external_driven, internal_enabled))
    };
    let verified = verify().or_else(|error| {
        log_event(&format!(
            "auto-off: post-write verification failed; rechecking once: {error}"
        ));
        verify()
    });
    // Once off may have committed, an unreadable recovery marker must also fail
    // toward an enabled screen. Before the write the same read error vetoes off.
    let uninterrupted = last_recovery(lock.as_ref()).is_ok_and(|latest| latest == recovery)
        && matches!(rescue_pending(), Ok(false));
    if !uninterrupted {
        // Another process requested an emergency enable while this writer was
        // stalled. It may already have completed before our off reached the OS.
        if read_clamshell_state(verbose) == ClamshellState::Closed {
            return Ok(AutoWatchAction::None);
        }
        restore_internal_only_safety(mode, verbose, INTERNAL_RESTORE_ATTEMPTS)?;
        return Ok(AutoWatchAction::RestoredInternal);
    }
    match verified {
        Ok((true, internal_enabled)) => {
            if internal_enabled {
                result?;
                return Ok(AutoWatchAction::None);
            }
            if let Err(error) = result {
                log_event(&format!(
                    "auto-off: displayplacer reported an error after verified commit for display {id}: {error}"
                ));
            }
            if wake_auto_disable_hold()? {
                clear_wake_auto_disable_hold()?;
            }
            log_event(&format!(
                "auto-off: verified internal disabled for external display {id}"
            ));
            Ok(AutoWatchAction::DisabledInternal)
        }
        lost => {
            if let Err(error) = lost {
                log_event(&format!(
                    "auto-off: external still unverified after write: {error}"
                ));
            }
            drop(lock);
            let action = restore_after_display_losses(&observed_ids, mode, verbose, tunnel_target)?;
            result?;
            Ok(action)
        }
    }
}

// The wake hold is consulted by the idle scheduler. Once the target is absent or
// already driving an external-only layout, release it without racing another wake.
pub(super) fn release_settled_wake_hold() -> AppResult<()> {
    let Some(_lock) = try_writer(ActionMode::Execute)? else {
        return Ok(());
    };
    let hold = hold_start()?;
    if hold.is_none() || rescue_pending()? {
        return Ok(());
    }
    let Some(targets) = safety_targets("wake-hold", ActionMode::Execute) else {
        return Ok(());
    };
    let fresh = load_displayplacer()?;
    if !any_target_connected(&fresh, &targets)
        || fresh.displays.iter().any(|d| {
            !d.remembered_absent
                && d.is_enabled()
                && targets.iter().any(|t| t.matches_display(d))
                && d.contextual_display_id().is_some_and(|id| {
                    DriveProof::for_target(d, id, hold, Some(&targets))
                        .is_some_and(|proof| proof.driven(id).unwrap_or(false))
                })
        })
    {
        clear_wake_auto_disable_hold()?;
        log_event("wake-recovery: released auto-disable hold; saved target active or absent");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn external(persistent: &str) -> Display {
        Display {
            persistent_id: Some(persistent.into()),
            contextual_id: Some("5".into()),
            enabled: Some(true),
            ..Default::default()
        }
    }

    #[test]
    fn tunneled_endpoint_requires_matching_native_uuid_and_transport_serial() {
        let mut display = external("lg-uuid");
        display.serial_id = Some("s4242".into());
        let target = MonitorTarget::from_display(&display).unwrap();
        display.persistent_id = Some("LG-UUID".into());
        assert!(target.matches_tunnel_identity(&display));
        display.persistent_id = Some("dummy-reusing-the-id-and-serial".into());
        assert!(!target.matches_tunnel_identity(&display));
        display.persistent_id = Some("lg-uuid".into());
        display.serial_id = Some("s4243".into());
        assert!(!target.matches_tunnel_identity(&display));
        display.serial_id = None;
        assert!(!target.matches_tunnel_identity(&display));
    }

    #[test]
    fn unrelated_display_reusing_the_removed_targets_id_cannot_authorize_auto_off() {
        let original = external("real-monitor");
        let layout = ParsedDisplayplacer {
            displays: vec![
                Display {
                    display_type: Some("MacBook built in screen".into()),
                    ..external("internal")
                },
                external("dummy"),
                MonitorTarget::from_display(&original)
                    .unwrap()
                    .to_absent_display(),
            ],
            restore_command: None,
            raw: String::new(),
        };
        assert!(same_external(&layout, &original).is_none());
    }

    #[test]
    fn post_write_requires_the_same_live_external_to_be_enabled_and_driven() {
        let mut original = external("real");
        original.serial_id = Some("s111".into());
        let mut current = original.clone();
        current.contextual_id = Some("9".into());
        let mut layout = ParsedDisplayplacer {
            displays: vec![current],
            restore_command: None,
            raw: String::new(),
        };
        assert!(target_is_driven(&layout, &original, |id| Ok(id == 9)).unwrap());
        assert!(!target_is_driven(&layout, &original, |_| Ok(false)).unwrap());
        assert!(target_is_driven(&layout, &original, |_| Err("deadline".into())).is_err());
        layout.displays[0].enabled = Some(false);
        assert!(!target_is_driven(&layout, &original, |_| panic!("inactive target")).unwrap());
        layout.displays[0].enabled = Some(true);
        layout.displays[0].persistent_id = Some("other-monitor-with-same-serial".into());
        assert!(!target_is_driven(&layout, &original, |_| panic!("reused serial")).unwrap());
    }

    #[test]
    fn emergency_enable_invalidates_an_existing_writer_without_waiting_for_its_lock() {
        let path = std::env::temp_dir().join(format!("displayed-mutation-{}", std::process::id()));
        let writer = File::options()
            .create_new(true)
            .write(true)
            .open(&path)
            .unwrap();
        writer.try_lock().unwrap();
        writer.set_modified(SystemTime::UNIX_EPOCH).unwrap();
        let before = last_recovery(Some(&writer)).unwrap();
        let emergency = File::options().write(true).open(&path).unwrap();
        let err: io::Error = emergency.try_lock().unwrap_err().into();
        assert_eq!(err.kind(), io::ErrorKind::WouldBlock);
        emergency.set_modified(SystemTime::now()).unwrap();
        assert_ne!(last_recovery(Some(&writer)).unwrap(), before);
        drop(writer);
        emergency.try_lock().unwrap();
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn wake_hold_accepts_only_new_additions_for_that_target_and_revokes_them_on_loss() {
        let mut adds = VecDeque::new();
        record_change(&mut adds, 5, K_CG_DISPLAY_ADD_FLAG, 80);
        record_change(&mut adds, 1, K_CG_DISPLAY_ADD_FLAG, 110);
        record_change(&mut adds, 5, crate::K_CG_DISPLAY_ENABLED_FLAG, 111);
        assert!(!added_since(&adds, 5, 100));
        record_change(&mut adds, 5, K_CG_DISPLAY_ADD_FLAG, 120);
        assert!(added_since(&adds, 5, 100));
        record_change(&mut adds, 5, K_CG_DISPLAY_REMOVE_FLAG, 130);
        assert!(!added_since(&adds, 5, 100));
        for id in 0..64 {
            record_change(&mut adds, id, K_CG_DISPLAY_ADD_FLAG, 140);
        }
        assert_eq!(adds.len(), 32);
    }

    #[test]
    fn only_a_current_decision_outside_wake_recovery_can_commit() {
        assert!(can_commit(7, 7, false));
        assert!(!can_commit(7, 8, false));
        assert!(!can_commit(7, 7, true));
    }
}
