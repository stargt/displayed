use crate::{
    ActionMode, AppResult, Display, MonitorTarget, normalized_persistent_identity,
    parse_target_line, support_file_path, target_to_line,
};
use std::{
    fs::{self, File},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

// A raw selector may be a short-lived contextual ID. Share only a stable
// identity seen in the actual layout, and prefer the UUID when available.
pub(super) fn identity(display: &Display) -> Option<MonitorTarget> {
    let mut target = MonitorTarget::from_display(display)?;
    target.contextual_id = None;
    if normalized_persistent_identity(target.persistent_id.as_deref()).is_some() {
        target.serial_id = None;
    }
    target.display_type = None;
    target.resolution = None;
    target.label = "watched display".into();
    Some(target)
}

struct Published {
    path: PathBuf,
    file: File,
}

impl Drop for Published {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

#[derive(Default)]
pub(super) struct Lease {
    published: Option<Published>,
    contents: String,
}

impl Lease {
    pub(super) fn update<'a>(
        &mut self,
        targets: impl Iterator<Item = &'a MonitorTarget>,
    ) -> AppResult<()> {
        self.publish(&support_file_path("raw-watches")?, targets)
    }

    fn publish<'a>(
        &mut self,
        dir: &Path,
        targets: impl Iterator<Item = &'a MonitorTarget>,
    ) -> AppResult<()> {
        let contents = targets.map(target_to_line).collect::<Vec<_>>().join("\n");
        if contents == self.contents {
            return Ok(());
        }
        // Withdraw the old decision first. If publication fails, enable-side
        // safety must never keep honoring a previous target.
        self.published = None;
        self.contents.clear();
        if contents.is_empty() {
            return Ok(());
        }
        static SEQUENCE: AtomicU64 = AtomicU64::new(0);
        let sequence = SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let stamp = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
        let key = format!("{}-{stamp}-{sequence}", std::process::id());
        fs::create_dir_all(dir)?;
        let path = dir.join(format!("{key}.pending"));
        let file = File::create_new(&path)?;
        let mut record = Published { path, file };
        record.file.try_lock()?;
        record.file.write_all(contents.as_bytes())?;
        let active = dir.join(format!("{key}.watch"));
        fs::rename(&record.path, &active)?;
        record.path = active;
        self.published = Some(record);
        self.contents = contents;
        Ok(())
    }
}

pub(super) fn add_active(targets: &mut Vec<MonitorTarget>, mode: ActionMode) -> AppResult<()> {
    collect(&support_file_path("raw-watches")?, targets, mode)
}

fn collect(dir: &Path, targets: &mut Vec<MonitorTarget>, mode: ActionMode) -> AppResult<()> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err.into()),
    };
    for entry in entries {
        let path = entry?.path();
        let active = path.extension().is_some_and(|ext| ext == "watch");
        if !active {
            // Ignore a newly created inode until its writer has taken the
            // lock and published it. Reap abandoned staging files later.
            if mode == ActionMode::DryRun
                || !path.extension().is_some_and(|ext| ext == "pending")
                || !path
                    .metadata()
                    .and_then(|m| m.modified())
                    .ok()
                    .and_then(|t| t.elapsed().ok())
                    .is_some_and(|d| d > Duration::from_secs(60))
            {
                continue;
            }
        }
        let Ok(mut file) = File::open(&path) else {
            continue;
        };
        // Shared readers cannot make another reader mistake a dead owner for
        // a live watcher. Only its exclusive process-held lock is a veto.
        match file.try_lock_shared() {
            Ok(()) => {
                if mode == ActionMode::Execute {
                    let _ = fs::remove_file(path);
                }
            }
            Err(std::fs::TryLockError::WouldBlock) if active => {
                let mut contents = String::new();
                file.read_to_string(&mut contents)?;
                for target in contents.lines().filter_map(parse_target_line) {
                    if !targets.iter().any(|t| t == &target) {
                        targets.push(target);
                    }
                }
            }
            Err(_) => {}
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{env, process::Command, thread, time::Instant};

    fn monitor(id: &str) -> Display {
        Display {
            persistent_id: Some(id.into()),
            serial_id: Some("s4".into()),
            contextual_id: Some("7".into()),
            ..Display::default()
        }
    }

    #[test]
    fn only_live_watches_contribute_their_observed_identities() {
        const FIXTURE: &str = "DISPLAYED_RAW_WATCH_TEST_DIRECTORY";
        let watched = identity(&monitor("watched")).unwrap();
        if let Some(dir) = env::var_os(FIXTURE) {
            let mut lease = Lease::default();
            lease
                .publish(&PathBuf::from(dir), std::iter::once(&watched))
                .unwrap();
            thread::sleep(Duration::from_secs(15));
            return;
        }
        let dir = env::temp_dir().join(format!("displayed-raw-watch-{}", std::process::id()));
        let mut child = Command::new(env::current_exe().unwrap())
            .args([
                "--exact",
                "raw_watch::tests::only_live_watches_contribute_their_observed_identities",
            ])
            .env(FIXTURE, &dir)
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let saved = identity(&monitor("saved")).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let mut targets = vec![saved.clone()];
            collect(&dir, &mut targets, ActionMode::DryRun).unwrap();
            if targets.contains(&watched) {
                assert_eq!(targets.len(), 2);
                assert!(!targets.iter().any(|t| t.matches_display(&monitor("dummy"))));
                break;
            }
            assert!(Instant::now() < deadline && child.try_wait().unwrap().is_none());
            thread::sleep(Duration::from_millis(10));
        }
        child.kill().unwrap();
        child.wait().unwrap();
        let mut targets = vec![saved.clone()];
        collect(&dir, &mut targets, ActionMode::DryRun).unwrap();
        assert_eq!(targets, [saved]);
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        collect(&dir, &mut targets, ActionMode::Execute).unwrap();
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);
        let mut lease = Lease::default();
        lease.publish(&dir, std::iter::once(&watched)).unwrap();
        drop(lease);
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);
        fs::remove_dir(&dir).unwrap();
    }
}
