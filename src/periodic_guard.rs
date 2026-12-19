//! The launchd guard has no long-lived CoreGraphics connection. Use a live
//! physical link as a positive hint between full checks. Unknown input always
//! falls back to the regular guard, including on systems without these services.
use super::{
    ActionMode, AppResult, BUILTIN_PROBE_TIMEOUT, ClamshellState, MonitorTarget,
    ParsedDisplayplacer, check_internal_guard, display_active, load_displayplacer_with_timeout,
    pending_wake_restore, read_clamshell_state, read_support_file, remove_support_file,
    run_command_with_timeout, run_wake_recovery_once, safety_targets, unix_timestamp,
    wake_reason_output_contains_lid,
};
use std::time::Duration;

const OBSERVED_WAKE: &str = "guard-observed-wake";
const VERIFIED_LINK: &str = "guard-verified-link";
const RECHECK_SECS: u64 = 300;

// Once the laptop panel is being recovered, the previous cable's absence has
// already been acted on. A newly connected display can be active in macOS
// for several seconds before the replacement IOKit entry publishes its serial.
pub(super) fn forget_pre_restore_link() {
    if let Err(error) = remove_support_file(VERIFIED_LINK) {
        super::log_event(&format!(
            "safety: could not retire previous physical link: {error}"
        ));
    }
}

fn update_proof_if_current(previous: Option<&str>, update: impl FnOnce()) {
    if let Ok(_lock) = super::try_lock_display_mutation()
        && read_support_file(VERIFIED_LINK).is_ok_and(|current| current.as_deref() == previous)
    {
        update();
    }
}

fn registry(class: &str) -> Option<String> {
    let out = run_command_with_timeout(
        "/usr/sbin/ioreg",
        &["-r", "-c", class, "-d", "1"],
        Duration::from_secs(1),
    )
    .ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8(out.stdout).ok()
}

fn property<'a>(row: &'a str, key: &str) -> Option<&'a str> {
    row.lines()
        .filter_map(|line| line.trim().split_once(" = "))
        .find_map(|(k, v)| {
            (k.strip_prefix('"')?.strip_suffix('"')? == key).then(|| v.trim_matches('"'))
        })
}

pub(super) struct Wake {
    id: String,
    pub(super) lid: bool,
}

impl Wake {
    pub(super) fn read() -> Option<Self> {
        Self::from_registry(&registry("IOPMrootDomain")?)
    }

    fn from_registry(root: &str) -> Option<Self> {
        let uuid = property(root, "SleepWakeUUID")?;
        if uuid.len() != 36 || !uuid.bytes().all(|c| c.is_ascii_hexdigit() || c == b'-') {
            return None;
        }
        property(root, "Wake Reason")?;
        Some(Self {
            id: uuid.into(),
            lid: wake_reason_output_contains_lid(root),
        })
    }
    fn token(&self) -> String {
        format!("{}:{}", self.id, if self.lid { "lid" } else { "other" })
    }
    fn new_lid_wake(&self, previous: Option<&str>) -> bool {
        self.lid && previous.is_some_and(|old| old != self.token())
    }
    pub(super) fn was_acknowledged(&self) -> bool {
        read_support_file(OBSERVED_WAKE).ok().flatten().as_deref() == Some(&self.token())
    }

    fn should_record(&self, previous: Option<&str>) -> bool {
        // A DarkWake and subsequent full wake can share a UUID. Once this
        // cycle's lid wake was handled, keep that fact through other reasons.
        previous != Some(&self.token())
            && !(!self.lid && previous == Some(&format!("{}:lid", self.id)))
    }

    pub(super) fn acknowledge(&self) {
        // Missing optional state must never prevent a display recovery.
        let _ = super::write_support_file(OBSERVED_WAKE, &self.token());
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Link {
    pub(super) entry: u64,
    serial: String,
    tunnel_uuid: Option<String>,
}

impl Link {
    fn from_ports(ports: &[super::physical_link::Port], targets: &[MonitorTarget]) -> Option<Self> {
        ports.iter().filter(|p| p.trained_source()).find_map(|p| {
            let serial = format!("s{}", p.serial);
            targets
                .iter()
                .filter(|t| t.serial_id.as_deref() == Some(&serial))
                .find_map(|t| {
                    let tunnel_uuid = if p.source {
                        None
                    } else {
                        Some(super::normalized_persistent_identity(
                            t.persistent_id.as_deref(),
                        )?)
                    };
                    Some(Self {
                        entry: p.entry,
                        serial: serial.clone(),
                        tunnel_uuid,
                    })
                })
        })
    }

    pub(super) fn is_tunnel(&self) -> bool {
        self.tunnel_uuid.is_some()
    }

    fn target<'a>(&self, targets: &'a [MonitorTarget]) -> Option<&'a MonitorTarget> {
        targets.iter().find(|t| {
            t.serial_id.as_deref() == Some(&self.serial)
                && self.tunnel_uuid.as_ref().is_none_or(|uuid| {
                    super::normalized_persistent_identity(t.persistent_id.as_deref()).as_ref()
                        == Some(uuid)
                })
        })
    }

    fn layout_target<'a>(
        &self,
        display: &super::Display,
        targets: &'a [MonitorTarget],
    ) -> Option<&'a MonitorTarget> {
        if display.remembered_absent
            || !display.is_enabled()
            || display.is_internal()
            || display.serial_id.as_deref() != Some(&self.serial)
        {
            return None;
        }
        if self.is_tunnel() {
            self.target(targets)
                .filter(|t| t.matches_tunnel_identity(display))
        } else {
            targets.iter().find(|t| t.matches_display(display))
        }
    }

    fn confirmed(&self, parsed: &ParsedDisplayplacer, targets: &[MonitorTarget]) -> bool {
        parsed.displays.iter().any(|d| {
            self.layout_target(d, targets).is_some_and(|t| {
                (!super::screens::client() && !self.is_tunnel())
                    || d.contextual_display_id().is_some_and(|id| {
                        super::current_target_active(Some(id), t).unwrap_or(false)
                    })
            })
        })
    }
    fn key(&self, wake: Option<&Wake>) -> String {
        let token = wake.map_or_else(|| "unknown".to_string(), Wake::token);
        let mut key = format!("{token} {} {}", self.entry, self.serial);
        if let Some(uuid) = &self.tunnel_uuid {
            key.push_str(&format!(" tunnel:{uuid}"));
        }
        key
    }
}

pub(super) fn read_link(targets: &[MonitorTarget]) -> Option<Link> {
    if targets.is_empty() {
        return None;
    }
    Link::from_ports(&super::physical_link::ports()?, targets)
}

pub(super) fn live_saved_link(targets: &[MonitorTarget]) -> bool {
    let Some(link) = read_link(targets) else {
        return false;
    };
    !link.is_tunnel()
        || (link
            .target(targets)
            .is_some_and(|target| super::probe_active(None, Some(target)).unwrap_or(false))
            && read_link(targets) == Some(link))
}

pub(super) fn verified_active_saved_target(targets: &[MonitorTarget]) -> bool {
    let Some(link) = read_link(targets) else {
        return false;
    };
    if super::screens::client() && !super::screens::observed_current_wake() {
        return false;
    }
    let parsed = match load_displayplacer_with_timeout(BUILTIN_PROBE_TIMEOUT) {
        Ok(parsed) => parsed,
        Err(error) => {
            super::log_event(&format!(
                "wake-recovery: could not confirm saved external: {error}"
            ));
            return false;
        }
    };
    let active = parsed.displays.iter().any(|d| {
        link.layout_target(d, targets)
            .zip(d.contextual_display_id())
            .is_some_and(|(target, id)| {
                if link.is_tunnel() || super::screens::client() {
                    super::probe_active(Some(id), Some(target)).unwrap_or(false)
                } else {
                    display_active(id)
                }
            })
    });
    active && read_link(targets) == Some(link)
}

fn fresh_match(cached: &str, key: &str, now: u64) -> bool {
    let Some((time, old_key)) = cached.split_once(' ') else {
        return false;
    };
    old_key == key
        && time
            .parse()
            .ok()
            .and_then(|t| now.checked_sub(t))
            .is_some_and(|age| age < RECHECK_SECS)
}

// On upgrade the first saved observation may be missing. Only treat a
// preexisting lid-wake reason as new if the kernel just recorded the wake.
pub(super) fn system_wake_time_us() -> Option<u64> {
    let out = run_command_with_timeout(
        "/usr/sbin/sysctl",
        &["-n", "kern.waketime"],
        Duration::from_secs(1),
    )
    .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let (seconds, rest) = text.split_once("sec = ")?.1.split_once(',')?;
    let micros = rest
        .split_once("usec = ")?
        .1
        .split_once('}')?
        .0
        .trim()
        .parse::<u64>()
        .ok()?;
    if micros >= 1_000_000 {
        return None;
    }
    seconds
        .trim()
        .parse::<u64>()
        .ok()?
        .checked_mul(1_000_000)?
        .checked_add(micros)
}

fn recent_system_wake() -> bool {
    system_wake_time_us()
        .map(|t| t / 1_000_000)
        .zip(unix_timestamp().ok())
        .and_then(|(wake, now)| now.checked_sub(wake))
        .is_some_and(|age| age <= 60)
}

// A successful scan that still contains the old registry entry or its serial
// is not an unplug, even when idle power management drops link training.
fn missing_verified_port(
    proof: &str,
    wake: &Wake,
    targets: &[MonitorTarget],
    now: u64,
    ports: &[super::physical_link::Port],
) -> Option<u32> {
    let mut fields = proof
        .strip_prefix("unsettled ")
        .unwrap_or(proof)
        .split_whitespace();
    let checked: u64 = fields.next()?.parse().ok()?;
    let cycle = fields.next()?;
    let missing_cycle = cycle == "unknown" && proof.starts_with("unsettled ");
    let entry: u64 = fields.next()?.parse().ok()?;
    let serial = fields.next()?;
    let number = serial.strip_prefix('s')?.parse::<u32>().ok()?;
    let tunnel_uuid = match fields.next() {
        Some(field) => Some(field.strip_prefix("tunnel:")?),
        None => None,
    };
    if fields.next().is_some()
        || (!missing_cycle && cycle != wake.token())
        || now.checked_sub(checked)? > RECHECK_SECS + 60
        || !targets.iter().any(|t| {
            t.serial_id.as_deref() == Some(serial)
                && tunnel_uuid.is_none_or(|uuid| {
                    super::normalized_persistent_identity(t.persistent_id.as_deref()).as_deref()
                        == Some(uuid)
                })
        })
        || ports.iter().any(|p| p.entry == entry || p.serial == number)
    {
        return None;
    }
    Some(number)
}

fn other_saved_output_is_driven(targets: &[MonitorTarget], lost_serial: u32) -> bool {
    let lost = format!("s{lost_serial}");
    let is_lost = |d: &super::Display| {
        d.serial_id.as_deref() == Some(&lost)
            || targets
                .iter()
                .any(|t| t.serial_id.as_deref() == Some(&lost) && t.matches_display(d))
    };
    let remaining: Vec<_> = targets
        .iter()
        .filter(|t| t.serial_id.as_deref() != Some(&lost))
        .collect();
    if remaining.is_empty() {
        return false;
    }
    if super::screens::client() {
        return remaining.iter().any(|t| {
            live_saved_link(std::slice::from_ref(*t))
                && super::probe_active(None, Some(t)).unwrap_or(false)
        });
    }
    let Ok(layout) = load_displayplacer_with_timeout(BUILTIN_PROBE_TIMEOUT) else {
        return false;
    };
    let Ok(online) = super::query_online_display_ids() else {
        return false;
    };
    layout.displays.iter().any(|d| {
        !d.is_internal()
            && !d.remembered_absent
            && d.is_enabled()
            && !is_lost(d)
            && remaining.iter().any(|t| t.matches_display(d))
            && d.contextual_display_id().is_some_and(|id| {
                if !online.contains(&id)
                    || super::display_is_builtin(id)
                    || !super::display_active_in_process(id)
                {
                    return false;
                }
                let current = super::current_external_identity(id);
                if is_lost(&current) {
                    return false;
                }
                match (
                    super::normalized_persistent_identity(d.persistent_id.as_deref()),
                    super::normalized_persistent_identity(current.persistent_id.as_deref()),
                ) {
                    (Some(first), Some(second)) => first == second,
                    _ => super::same_display_identity(d, &current),
                }
            })
    })
}

fn recover_disappeared_port(
    proof: &str,
    wake: &Wake,
    targets: &[MonitorTarget],
    now: u64,
    first: &[super::physical_link::Port],
    verbose: bool,
) -> AppResult<bool> {
    let Some(serial) = missing_verified_port(proof, wake, targets, now, first) else {
        return Ok(false);
    };
    // Let a re-enumerating transport publish its replacement entry. Only the
    // disputed case waits. If CoreGraphics also lost the screen, recover now.
    let identity = format!("s{serial}");
    let same_screen = if super::screens::client() {
        super::screens::layout().ok().and_then(|layout| {
            layout
                .displays
                .iter()
                .find(|d| {
                    !d.is_internal()
                        && d.is_enabled()
                        && targets.iter().any(|target| {
                            target.serial_id.as_deref() == Some(&identity)
                                && target.matches_display(d)
                        })
                })
                .and_then(super::Display::contextual_display_id)
        })
    } else {
        super::query_online_display_ids().ok().and_then(|ids| {
            ids.into_iter().find(|&id| {
                if super::display_is_builtin(id) || !super::display_active_in_process(id) {
                    return false;
                }
                let observed = super::current_external_identity(id);
                targets.iter().any(|target| {
                    target.serial_id.as_deref() == Some(&identity)
                        && target.matches_display(&observed)
                })
            })
        })
    };
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while same_screen.is_some_and(|id| {
        if super::screens::client() {
            display_active(id)
        } else {
            super::display_active_in_process(id)
        }
    }) && std::time::Instant::now() < deadline
    {
        std::thread::sleep(Duration::from_millis(250));
        if !super::physical_link::ports().is_some_and(|ports| {
            missing_verified_port(proof, wake, targets, now, &ports) == Some(serial)
        }) || !read_support_file(VERIFIED_LINK).is_ok_and(|v| v.as_deref() == Some(proof))
        {
            return Ok(false);
        }
    }
    let _lock = super::recovery_mutation_lock(ActionMode::Execute, "verified-link-loss");
    let Some(targets) = safety_targets("verified-link-loss", ActionMode::Execute) else {
        return Ok(false);
    };
    if !read_support_file(VERIFIED_LINK).is_ok_and(|v| v.as_deref() == Some(proof))
        || read_clamshell_state(verbose) != ClamshellState::Open
        || !Wake::read().is_some_and(|current| current.token() == wake.token())
        || !super::physical_link::ports().is_some_and(|ports| {
            missing_verified_port(proof, wake, &targets, now, &ports) == Some(serial)
        })
        || other_saved_output_is_driven(&targets, serial)
    {
        return Ok(false);
    }
    // Even two independent WindowServer connections may still see the vanished target.
    // An ADD from before this loss cannot authorize switching the built-in off again.
    super::mark_external_loss_auto_disable_hold();
    super::log_event(&format!(
        "safety: verified physical link for s{serial} remained absent after checking the current desktop and transport; protecting built-in"
    ));
    if !super::builtin_display_active() && read_clamshell_state(verbose) != ClamshellState::Closed {
        super::restore_internal_only_safety(
            ActionMode::Execute,
            verbose,
            super::INTERNAL_RESTORE_ATTEMPTS,
        )?;
    }
    forget_pre_restore_link();
    Ok(true)
}

pub(super) fn run(verbose: bool) -> AppResult<()> {
    let mode = ActionMode::Execute;
    if super::handled_prior_restore("launchd", mode, verbose)? {
        return Ok(());
    }
    let previous = read_support_file(OBSERVED_WAKE).ok().flatten();
    let wake = Wake::read();
    if pending_wake_restore()?.is_some() {
        return run_wake_recovery_once("launchd", mode, verbose);
    }
    if wake.as_ref().is_some_and(|w| {
        w.new_lid_wake(previous.as_deref()) || (previous.is_none() && w.lid && recent_system_wake())
    }) {
        return run_wake_recovery_once("launchd-lid-wake", mode, verbose);
    }
    let lid = read_clamshell_state(verbose);
    if lid == ClamshellState::Closed {
        let _ = remove_support_file(VERIFIED_LINK);
        if let Some(wake) = wake
            && wake.should_record(previous.as_deref())
        {
            wake.acknowledge();
        }
        return Ok(());
    }

    let targets = safety_targets("launchd", mode);
    // A one-shot check may have no prior evidence if its first power query
    // fails. Keep a confirmed physical identity for loss detection only. A
    // missing wake or lid reading can never enable the cached fast path.
    let settled = lid == ClamshellState::Open && wake.is_some();
    let ports = if (settled || !super::screens::client())
        && targets.as_ref().is_some_and(|t| !t.is_empty())
    {
        super::physical_link::ports()
    } else {
        None
    };
    let link = ports
        .as_deref()
        .zip(targets.as_deref())
        .and_then(|(ports, targets)| Link::from_ports(ports, targets));
    let key = link.as_ref().map(|l| l.key(wake.as_ref()));
    let now = unix_timestamp()?;
    let cached = read_support_file(VERIFIED_LINK).ok().flatten();
    // The shared worker can cheaply re-check the actual desktop every tick.
    // Its continued existence is never evidence that the target is driven.
    if settled
        && !super::screens::client()
        && key
            .as_ref()
            .zip(cached.as_deref())
            .is_some_and(|(key, saved)| fresh_match(saved, key, now))
    {
        if verbose {
            println!("guard: saved display is on the verified physical link");
        }
        return Ok(());
    }
    if let (Some(proof), Some(wake), Some(targets), Some(ports)) = (
        cached.as_deref(),
        wake.as_ref(),
        targets.as_deref(),
        ports.as_deref(),
    ) && recover_disappeared_port(proof, wake, targets, now, ports, verbose)?
    {
        return Ok(());
    }
    // An inconclusive read invalidates fast-path eligibility. Keep the prior
    // identity briefly as a loss witness if a later successful scan loses it.
    if let Some(record) = cached.as_deref() {
        let prior = record.strip_prefix("unsettled ").unwrap_or(record);
        if prior
            .split_whitespace()
            .next()
            .and_then(|s| s.parse::<u64>().ok())
            .and_then(|t| now.checked_sub(t))
            .is_some_and(|age| age <= RECHECK_SECS + 60)
        {
            if record == prior {
                update_proof_if_current(Some(record), || {
                    let _ = super::write_support_file(VERIFIED_LINK, &format!("unsettled {prior}"));
                });
            }
        } else {
            update_proof_if_current(Some(record), forget_pre_restore_link);
        }
    }
    let parsed = check_internal_guard("launchd", mode, verbose, lid)?;
    if let (Some(key), Some(link), Some(parsed)) = (key, link, parsed)
        && targets
            .as_deref()
            .is_some_and(|targets| link.confirmed(&parsed, targets))
    {
        // A recovery can consume this record during the full WindowServer check.
        // Publish fresh physical proof only while the same transport still exists.
        let expected = read_support_file(VERIFIED_LINK).ok().flatten();
        update_proof_if_current(expected.as_deref(), || {
            if targets
                .as_deref()
                .is_some_and(|targets| read_link(targets) == Some(link))
            {
                let prefix = if settled { "" } else { "unsettled " };
                let _ = super::write_support_file(VERIFIED_LINK, &format!("{prefix}{now} {key}"));
            }
        });
    }
    if let Some(wake) = wake
        && wake.should_record(previous.as_deref())
    {
        wake.acknowledge();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Display, parse_displayplacer};

    use crate::physical_link::Port;
    const PORT: Port = Port {
        entry: 35,
        serial: 4242,
        active: true,
        high: true,
        source: true,
        tunneled: false,
        sinks: 1,
        lanes: 4,
        rate: 3,
    };

    fn saved() -> MonitorTarget {
        MonitorTarget::from_display(&Display {
            persistent_id: Some("external-uuid".into()),
            serial_id: Some("s4242".into()),
            display_type: Some("27 inch external screen".into()),
            ..Display::default()
        })
        .unwrap()
    }

    #[test]
    fn link_requires_live_signals_on_the_same_saved_single_sink() {
        assert_eq!(
            Link::from_ports(&[PORT], &[saved()]),
            Some(Link {
                entry: 35,
                serial: "s4242".into(),
                tunnel_uuid: None,
            })
        );
        for invalid in [
            Port {
                active: false,
                ..PORT
            },
            Port {
                high: false,
                ..PORT
            },
            Port {
                source: false,
                ..PORT
            },
            Port { sinks: 2, ..PORT },
            Port { lanes: 0, ..PORT },
            Port { rate: 0, ..PORT },
            Port { serial: 0, ..PORT },
            Port {
                serial: u32::MAX,
                ..PORT
            },
            Port {
                serial: 4243,
                ..PORT
            },
        ] {
            assert!(Link::from_ports(&[invalid], &[saved()]).is_none());
        }
        assert!(
            Link::from_ports(
                &[
                    Port { serial: 2, ..PORT },
                    Port {
                        active: false,
                        ..PORT
                    }
                ],
                &[saved()]
            )
            .is_none()
        );
        assert!(Link::from_ports(&[PORT], &[]).is_none());
    }

    #[test]
    fn a_full_check_must_confirm_the_same_live_enabled_monitor() {
        let target = saved();
        let link = Link::from_ports(&[PORT], std::slice::from_ref(&target)).unwrap();
        let mut layout = parse_displayplacer(
            "Persistent screen id: external-uuid\nSerial screen id: s4242\nType: 27 inch external screen\nEnabled: true\n",
        );
        let targets = [target];
        assert!(link.confirmed(&layout, &targets));
        layout.displays[0].enabled = Some(false);
        assert!(!link.confirmed(&layout, &targets));
        layout.displays[0].enabled = Some(true);
        layout.displays[0].remembered_absent = true;
        assert!(!link.confirmed(&layout, &targets));
    }

    #[test]
    fn missing_port_requires_recent_same_wake_proof_and_complete_disappearance() {
        let wake = Wake {
            id: "A".into(),
            lid: false,
        };
        let target = [saved()];
        let proof = "100 A:other 35 s4242";
        let missing = |stamp: &str, when, ports: &[Port]| {
            missing_verified_port(stamp, &wake, &target, when, ports)
        };
        assert_eq!(missing(proof, 101, &[]), Some(4242));
        assert_eq!(
            missing("100 A:other 35 s4242 tunnel:external-uuid", 101, &[]),
            Some(4242)
        );
        assert_eq!(
            missing(
                "unsettled 100 A:other 35 s4242 tunnel:external-uuid",
                101,
                &[]
            ),
            Some(4242)
        );
        assert_eq!(
            missing("100 A:other 35 s4242 tunnel:replaced-uuid", 101, &[]),
            None
        );
        assert_eq!(
            missing("unsettled 100 A:other 35 s4242", 103, &[]),
            Some(4242)
        );
        assert_eq!(
            missing(
                proof,
                101,
                &[Port {
                    active: false,
                    high: false,
                    ..PORT
                }]
            ),
            None
        );
        assert_eq!(missing(proof, 101, &[Port { entry: 36, ..PORT }]), None);
        assert_eq!(missing("100 B:other 35 s4242", 101, &[]), None);
        assert_eq!(missing("100 unknown 35 s4242", 101, &[]), None);
        assert_eq!(
            missing("unsettled 100 unknown 35 s4242", 101, &[]),
            Some(4242)
        );
        assert_eq!(missing("unsettled 100 B:other 35 s4242", 101, &[]), None);
        assert!(!fresh_match(
            "unsettled 100 unknown 35 s4242",
            "unknown 35 s4242",
            101
        ));
        assert_eq!(missing(proof, 101 + RECHECK_SECS + 60, &[]), None);
        assert_eq!(missing_verified_port(proof, &wake, &[], 101, &[]), None);
    }

    #[test]
    fn physical_link_validation_expires_and_cannot_cross_sleep_or_reconnect() {
        let saved = "100 wakeA:other 35 s4242";
        assert!(fresh_match(saved, "wakeA:other 35 s4242", 399));
        assert!(!fresh_match(saved, "wakeA:other 35 s4242", 400));
        assert!(!fresh_match(saved, "wakeA:other 35 s4242", 99));
        assert!(!fresh_match(saved, "wakeB:other 35 s4242", 103));
        assert!(!fresh_match(saved, "wakeA:other 36 s4242", 103));
        assert!(!fresh_match("partial write", "wakeA:other 35 s4242", 103));
    }

    #[test]
    fn power_observation_needs_a_wake_reason_and_cycle_id() {
        let raw = r#""SleepWakeUUID" = "12345678-0000-0000-0000-000000000001"
                      "Wake Reason" = "smc.sysState.Wake lid SMC.OutboxNotEmpty""#;
        let wake = Wake::from_registry(raw).unwrap();
        assert!(wake.lid);
        assert!(Wake::from_registry(&raw.replace("SleepWakeUUID", "Other")).is_none());
        assert!(Wake::from_registry(&raw.replace("Wake Reason", "Other")).is_none());
        let later = Wake::from_registry(&raw.replace(" lid ", " RTC ")).unwrap();
        assert!(!later.should_record(Some(&wake.token())));
        assert!(wake.should_record(Some(&later.token())));
    }

    #[test]
    fn periodic_guard_recognizes_a_lid_wake_with_or_without_a_preceding_darkwake() {
        let lid = Wake {
            id: "cycle-b".into(),
            lid: true,
        };
        assert!(lid.new_lid_wake(Some("cycle-a:lid")));
        assert!(lid.new_lid_wake(Some("cycle-b:other")));
        assert!(!lid.new_lid_wake(Some("cycle-b:lid")));
        assert!(!lid.new_lid_wake(None));
        assert!(
            !Wake {
                id: "cycle-b".into(),
                lid: false
            }
            .new_lid_wake(Some("cycle-a:lid"))
        );
    }
}
