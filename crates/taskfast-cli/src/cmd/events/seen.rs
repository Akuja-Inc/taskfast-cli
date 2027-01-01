// SPDX-License-Identifier: MIT
//! Seen-event-id set for `events poll` / `events stream` (gh#204).
//!
//! The server delivers at least once, so the same `event_id` can arrive
//! twice. The newest 10,000 ids live in one file next to the config
//! (`events.seen`, one id per line, oldest first). The server retries for
//! about 6 minutes, so 10,000 ids covers every retry with a wide margin.
//!
//! I/O failures never drop events: warn once on stderr, keep going with
//! whatever is in memory (at-least-once beats losing an event).

use std::collections::{HashSet, VecDeque};
use std::io::Write;

use crate::state_store::{PinnedDir, StateAsset, StateStore};

const CAP: usize = 10_000;

#[derive(Clone, PartialEq, Eq)]
enum Kind {
    Seen,
    Acked(String),
}

impl Kind {
    fn persists(&self, id: &str) -> bool {
        match self {
            Self::Seen => true,
            Self::Acked(_) => uuid::Uuid::parse_str(id).is_ok(),
        }
    }
}

pub struct SeenIds {
    store: StateStore,
    pinned: Option<PinnedDir>,
    kind: Kind,
    order: VecDeque<String>,
    set: HashSet<String>,
    /// Lines currently in the file; compact once it exceeds `2 * CAP`.
    file_lines: usize,
    quiet: bool,
    warned: bool,
}

impl SeenIds {
    pub fn new(store: StateStore, quiet: bool) -> Self {
        Self::open(store, None, quiet, Kind::Seen)
    }

    pub(super) fn with_pinned(store: StateStore, pinned: Option<PinnedDir>, quiet: bool) -> Self {
        Self::open(store, pinned, quiet, Kind::Seen)
    }

    pub(super) fn acked(store: StateStore, quiet: bool, file: String) -> Self {
        Self::open(store, None, quiet, Kind::Acked(file))
    }

    fn open(store: StateStore, pinned: Option<PinnedDir>, quiet: bool, kind: Kind) -> Self {
        let mut s = Self {
            store: store.clone(),
            pinned: pinned.clone(),
            kind: kind.clone(),
            order: VecDeque::new(),
            set: HashSet::new(),
            file_lines: 0,
            quiet,
            warned: false,
        };
        let loaded = match (&kind, &pinned) {
            (Kind::Seen, Some(pinned)) => pinned.load_seen_lines(),
            (Kind::Seen, None) => store.load_seen_lines(),
            (Kind::Acked(file), _) => store.load_ack_lines(file),
        };
        match loaded {
            Ok(lines) => {
                for id in lines {
                    s.remember(&id);
                    s.file_lines += 1;
                }
            }
            Err(e) => {
                let display = s.display();
                s.warn(&format!("read {display}: {e}"));
            }
        }
        s
    }

    /// Check if `id` has already been seen.
    pub fn contains(&self, id: &str) -> bool {
        self.set.contains(id)
    }

    pub fn remember(&mut self, id: &str) {
        if self.set.insert(id.to_string()) {
            self.order.push_back(id.to_string());
        }
        while self.order.len() > CAP {
            if let Some(old) = self.order.pop_front() {
                self.set.remove(&old);
            }
        }
    }

    /// Commit a batch of seen IDs into memory and persist to StateStore.
    pub fn commit_ids(&mut self, ids: &[String]) {
        if ids.is_empty() {
            return;
        }

        for id in ids {
            self.remember(id);
        }
        let ids: Vec<String> = ids
            .iter()
            .filter(|id| self.kind.persists(id))
            .cloned()
            .collect();
        if ids.is_empty() {
            return;
        }

        let res = if self.file_lines + ids.len() >= 2 * CAP {
            let res = match (&self.kind, &self.pinned) {
                (Kind::Seen, Some(dir)) => {
                    dir.rewrite_lines(StateAsset::EventsSeen.filename(), &self.order)
                }
                (Kind::Seen, None) => self.store.rewrite_seen_lines(&self.order),
                (Kind::Acked(file), _) => self.store.rewrite_ack_lines(file, &self.order),
            };
            if res.is_ok() {
                self.file_lines = self
                    .order
                    .iter()
                    .filter(|id| self.kind.persists(id))
                    .count();
            }
            res
        } else {
            let mut write_err = Ok(());
            for id in ids {
                let appended = match (&self.kind, &self.pinned) {
                    (Kind::Seen, Some(dir)) => {
                        dir.append_line(StateAsset::EventsSeen.filename(), &id)
                    }
                    (Kind::Seen, None) => self.store.append_seen_line(&id),
                    (Kind::Acked(file), _) => self.store.append_ack_line(file, &id),
                };
                if let Err(e) = appended {
                    write_err = Err(e);
                    break;
                }
                self.file_lines += 1;
            }
            write_err
        };
        if let Err(e) = res {
            let display = self.display();
            self.warn(&format!("write {display}: {e}"));
        }
    }

    fn display(&self) -> String {
        match &self.kind {
            Kind::Seen => match &self.pinned {
                Some(pinned) => Some(pinned.path_of(StateAsset::EventsSeen.filename())),
                None => self.store.path_for(StateAsset::EventsSeen),
            },
            Kind::Acked(file) => self.store.ack_path(file),
        }
        .map_or_else(|| "in-memory".to_string(), |p| p.display().to_string())
    }

    fn warn(&mut self, msg: &str) {
        if self.warned || self.quiet {
            return;
        }
        self.warned = true;
        let _ = writeln!(
            std::io::stderr(),
            "warning: events seen-id file unusable ({msg}); duplicates may be printed"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store_in(dir: &std::path::Path) -> StateStore {
        StateStore::from_config_path(&dir.join("config.json"))
    }

    fn record_id(s: &mut SeenIds, id: &str) -> bool {
        if s.contains(id) {
            return false;
        }
        s.commit_ids(&[id.to_string()]);
        true
    }

    #[test]
    fn duplicate_is_dropped_and_survives_restart() {
        let dir = crate::state_store::private_tempdir();
        let store = store_in(dir.path());
        let mut a = SeenIds::new(store.clone(), true);
        assert!(record_id(&mut a, "e1"));
        assert!(!record_id(&mut a, "e1"));
        let mut b = SeenIds::new(store, true);
        assert!(!record_id(&mut b, "e1"));
        assert!(record_id(&mut b, "e2"));
    }

    #[test]
    fn keeps_only_newest_cap_ids() {
        let dir = crate::state_store::private_tempdir();
        let store = store_in(dir.path());
        let mut s = SeenIds::new(store.clone(), true);
        for i in 0..CAP + 5 {
            assert!(record_id(&mut s, &format!("id{i}")));
        }
        assert!(record_id(&mut s, "id0"), "oldest evicted");
        assert!(!record_id(&mut s, &format!("id{}", CAP + 4)));
        assert!(SeenIds::new(store, true).set.len() <= CAP);
    }

    #[test]
    fn unwritable_file_warns_once_and_still_reports_first_time() {
        let dir = crate::state_store::private_tempdir();
        let store = store_in(dir.path());
        // A directory where the file should be makes read and write fail.
        std::fs::create_dir(dir.path().join(StateAsset::EventsSeen.filename())).unwrap();
        let mut s = SeenIds::new(store, true);
        assert!(s.warned || s.quiet);
        assert!(record_id(&mut s, "e1"));
        assert!(!record_id(&mut s, "e1"));
    }

    #[test]
    fn memory_only_ack_ids_are_not_counted_or_written() {
        let dir = crate::state_store::private_tempdir();
        let store = store_in(dir.path());
        let mut s = SeenIds::acked(store, true, "events.acked.t".to_string());
        let odd: Vec<String> = (0..=2 * CAP).map(|i| format!("odd{i}")).collect();
        s.commit_ids(&odd);
        assert!(s.contains(&format!("odd{}", 2 * CAP)));
        assert_eq!(s.file_lines, 0);
        assert!(!dir.path().join("events.acked.t").exists());
    }

    #[test]
    fn compaction_keeps_the_newest_valid_ids_in_the_ack_file() {
        let dir = crate::state_store::private_tempdir();
        let mut s = SeenIds::acked(store_in(dir.path()), true, "events.acked.t".to_string());
        let uuids: Vec<String> = (0..2 * CAP)
            .map(|i| uuid::Uuid::from_u128(i as u128).to_string())
            .collect();
        let mut ids = vec!["odd".to_string()];
        ids.extend(uuids.iter().cloned());
        s.commit_ids(&ids);
        let raw = std::fs::read_to_string(dir.path().join("events.acked.t")).unwrap();
        let newest: String = uuids[CAP..].iter().map(|id| format!("{id}\n")).collect();
        assert_eq!(raw, newest);
    }

    #[cfg(unix)]
    #[test]
    fn unsafe_directory_warns_once_and_writes_nothing() {
        let dir = crate::state_store::private_tempdir();
        let store = store_in(dir.path());
        let mut s = SeenIds::new(store, false);
        std::fs::set_permissions(
            dir.path(),
            std::os::unix::fs::PermissionsExt::from_mode(0o770),
        )
        .unwrap();
        s.commit_ids(&["e1".to_string()]);
        std::fs::set_permissions(
            dir.path(),
            std::os::unix::fs::PermissionsExt::from_mode(0o700),
        )
        .unwrap();
        assert!(s.warned);
        assert!(!dir.path().join("events.seen").exists());
    }

    #[cfg(unix)]
    #[test]
    fn pinned_compaction_rewrites_the_pinned_store_only() {
        let tmp = crate::state_store::private_tempdir();
        let (first, second) = (tmp.path().join("first"), tmp.path().join("second"));
        for dir in [&first, &second] {
            std::fs::create_dir(dir).unwrap();
            std::fs::set_permissions(dir, std::os::unix::fs::PermissionsExt::from_mode(0o700))
                .unwrap();
        }
        std::fs::write(second.join("events.seen"), "keep-second\n").unwrap();
        std::fs::set_permissions(
            second.join("events.seen"),
            std::os::unix::fs::PermissionsExt::from_mode(0o600),
        )
        .unwrap();
        let alias = tmp.path().join("alias");
        std::os::unix::fs::symlink(&first, &alias).unwrap();
        let store = store_in(&alias);
        let pinned = store.pin().unwrap();
        std::fs::remove_file(&alias).unwrap();
        std::os::unix::fs::symlink(&second, &alias).unwrap();

        let mut s = SeenIds::with_pinned(store, pinned, true);
        let ids: Vec<String> = (0..=2 * CAP).map(|i| format!("id{i}")).collect();
        s.commit_ids(&ids);

        let written = std::fs::read_to_string(first.join("events.seen")).unwrap();
        assert_eq!(written.lines().count(), CAP);
        assert_eq!(
            std::fs::read_to_string(second.join("events.seen")).unwrap(),
            "keep-second\n"
        );
    }
}
