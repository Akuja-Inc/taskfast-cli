// SPDX-License-Identifier: MIT
//! Deep lifecycle event intake module (gh#217).
//!
//! Encapsulates:
//! - Tolerant per-item JSON decoding that surfaces schema drift as unparseable items.
//! - Bounded [`SeenIds`] ring-buffer deduplication across reconnects and poll iterations.
//! - Coordinated cursor progression and seen-id commitment after successful batch processing (integrating with [`StateStore`]).
//! - A clean seam accepting incoming event batches from both HTTP polling and WebSocket streaming transports.
//!
//! Poll and stream differ in two documented ways. Stream never reads
//! `events.cursor`. And an event whose payload fails typed decoding but carries
//! an `event_id` is printed by stream as a normal event and remembered, while
//! poll lists it under `unparseable` and does not remember it.

use std::io::{self, Write};

use serde_json::Value;
use taskfast_agent::events::{decode_event_item, TolerantEventPage, UnparseableEvent};
use taskfast_client::api::types::{AgentEvent, PaginatedMeta};

use super::seen::SeenIds;
use crate::cmd::{CmdError, Ctx};
use crate::state_store::{PinnedDir, StagedWrite, StateAsset, StateStore};

/// Sentinel passed via `--cursor -` to bypass the file completely.
pub const DISABLE_SENTINEL: &str = "-";

/// Env var that disables cursor persistence globally (read + write). Useful
/// for CI or transient debug runs that share a config dir with a real loop.
pub const DISABLE_ENV: &str = "TASKFAST_NO_CURSOR_STATE";

/// Outcome of ingesting a batch of events.
#[derive(Debug, Clone)]
pub struct IngestBatchOutcome {
    pub accepted_events: Vec<AgentEvent>,
    pub unparseable_events: Vec<UnparseableEvent>,
    pub meta: PaginatedMeta,
}

/// Outcome of ingesting a single stream payload.
#[derive(Debug, Clone)]
pub enum StreamItemOutcome {
    Accepted { event_id: String },
    Duplicate { event_id: String },
    Malformed { error: String },
}

#[derive(Debug, Clone)]
pub(super) enum StreamClass {
    Item(StreamItemOutcome),
    AwaitingAck,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
enum PendingCursor {
    #[default]
    None,
    Update(Option<String>),
}

fn persists(store: &StateStore, cursor_arg: Option<&str>, env_disabled: bool) -> bool {
    !env_disabled && cursor_arg != Some(DISABLE_SENTINEL) && !store.is_ephemeral()
}

fn unusable(e: &str) -> CmdError {
    CmdError::Usage(format!(
        "events state directory is not usable: {e}; pass `--cursor -` to run without persistence"
    ))
}

pub(super) fn ack_file_name(ws_uri: &str, api_key: &str) -> String {
    let digest = alloy_primitives::keccak256(format!("{ws_uri}\0{api_key}").as_bytes());
    format!("events.acked.{}", hex::encode(&digest[..8]))
}

fn env_disabled() -> bool {
    std::env::var(DISABLE_ENV).is_ok_and(|v| v == "1")
}

/// Unified event intake orchestrator.
#[allow(clippy::struct_excessive_bools)]
pub struct EventIntake {
    store: StateStore,
    seen: SeenIds,
    request_cursor: Option<String>,
    persistence_enabled: bool,
    replay_mode: bool,
    state_error: Option<String>,
    pending_seen: Vec<String>,
    pending_cursor: PendingCursor,
    staged_cursor: Option<StagedWrite>,
    pinned: Option<PinnedDir>,
    awaiting_ack: Option<String>,
    acked: Option<SeenIds>,
    quiet: bool,
    warned: bool,
}

impl EventIntake {
    /// Construct an intake instance from CLI context and optional `--cursor` flag.
    pub fn from_ctx(ctx: &Ctx, cursor_arg: Option<&str>) -> Self {
        let store = ctx.state_store();
        Self::new(store, cursor_arg, ctx.quiet)
    }

    pub(crate) fn for_stream(ctx: &Ctx, defer_acks: bool, ws_uri: &str) -> Self {
        Self::build(
            ctx.state_store(),
            None,
            ctx.quiet,
            env_disabled(),
            Some(defer_acks),
            ack_file_name(ws_uri, ctx.api_key.as_deref().unwrap_or_default()),
        )
    }

    /// Construct an intake instance with explicit store, cursor argument, and quiet flag.
    pub fn new(store: StateStore, cursor_arg: Option<&str>, quiet: bool) -> Self {
        Self::build(
            store,
            cursor_arg,
            quiet,
            env_disabled(),
            None,
            String::new(),
        )
    }

    pub(super) fn for_poll(ctx: &Ctx, cursor_arg: Option<&str>) -> Result<Self, CmdError> {
        let store = ctx.state_store();
        let env_disabled = env_disabled();
        let pinned = if persists(&store, cursor_arg, env_disabled) {
            store.pin().map_err(|e| unusable(&e.to_string()))?
        } else {
            None
        };
        Ok(Self::build_with(
            store,
            cursor_arg,
            ctx.quiet,
            env_disabled,
            None,
            String::new(),
            pinned,
        ))
    }

    #[cfg(all(test, unix))]
    fn pinned_before_setup(store: StateStore, pinned: Option<PinnedDir>) -> Self {
        Self::build_with(store, None, true, false, None, String::new(), pinned)
    }

    #[cfg(all(test, unix))]
    fn pinned_for_test(store: StateStore, cursor_arg: Option<&str>) -> Self {
        Self::build_with(
            store.clone(),
            cursor_arg,
            true,
            false,
            None,
            String::new(),
            store.pin().unwrap(),
        )
    }

    fn build(
        store: StateStore,
        cursor_arg: Option<&str>,
        quiet: bool,
        env_disabled: bool,
        stream_defer_acks: Option<bool>,
        ack_file: String,
    ) -> Self {
        Self::build_with(
            store,
            cursor_arg,
            quiet,
            env_disabled,
            stream_defer_acks,
            ack_file,
            None,
        )
    }

    fn build_with(
        store: StateStore,
        cursor_arg: Option<&str>,
        quiet: bool,
        env_disabled: bool,
        stream_defer_acks: Option<bool>,
        ack_file: String,
        pinned: Option<PinnedDir>,
    ) -> Self {
        let persistence_enabled = persists(&store, cursor_arg, env_disabled);

        let replay_mode = cursor_arg.is_some();

        let mut state_error = None;
        let readable = persistence_enabled;
        let request_cursor = match cursor_arg {
            Some(s) if s == DISABLE_SENTINEL => None,
            Some(s) => {
                if readable {
                    state_error = match &pinned {
                        Some(pinned) => pinned.verify_leaf(StateAsset::EventsCursor),
                        None => store.verify_leaf(StateAsset::EventsCursor),
                    }
                    .err();
                }
                Some(s.to_string())
            }
            None if readable && stream_defer_acks.is_none() => {
                match match &pinned {
                    Some(pinned) => pinned.read_cursor_strict(),
                    None => store.read_cursor_strict(),
                } {
                    Ok(cursor) => cursor,
                    Err(e) => {
                        state_error = Some(e);
                        None
                    }
                }
            }
            None => None,
        };

        let seen_store = if persistence_enabled {
            store.clone()
        } else {
            StateStore::ephemeral()
        };
        let acked = stream_defer_acks
            .unwrap_or(false)
            .then(|| SeenIds::acked(seen_store.clone(), quiet, ack_file));
        let seen = SeenIds::with_pinned(seen_store, pinned.clone().filter(|_| readable), quiet);

        Self {
            store,
            seen,
            request_cursor,
            persistence_enabled,
            replay_mode,
            state_error: state_error.map(|e| e.to_string()),
            pending_seen: Vec::new(),
            pending_cursor: PendingCursor::None,
            staged_cursor: None,
            pinned,
            awaiting_ack: None,
            acked,
            quiet,
            warned: false,
        }
    }

    /// Refuse an unusable state directory before any request is sent.
    pub fn verify_state_dir(&self) -> Result<(), CmdError> {
        if !self.persistence_enabled {
            return Ok(());
        }
        match &self.pinned {
            Some(pinned) => pinned.recheck(),
            None => self.store.verify_dir(),
        }
        .map_err(|e| unusable(&e.to_string()))?;
        match &self.state_error {
            Some(e) => Err(unusable(e)),
            None => Ok(()),
        }
    }

    pub(super) fn reserve_state(&mut self) -> Result<(), CmdError> {
        self.verify_state_dir()?;
        if self.persistence_enabled {
            let unusable = |e: std::io::Error| unusable(&e.to_string());
            if let Some(pinned) = &self.pinned {
                self.staged_cursor = Some(
                    pinned
                        .stage_asset(StateAsset::EventsCursor)
                        .map_err(unusable)?,
                );
            }
        }
        Ok(())
    }

    /// Effective cursor to use for request pagination.
    pub fn effective_cursor(&self) -> Option<&str> {
        self.request_cursor.as_deref()
    }

    /// Whether cursor and seen persistence are active.
    pub fn persistence_enabled(&self) -> bool {
        self.persistence_enabled
    }

    /// Whether intake is operating in replay mode (explicit cursor passed).
    pub fn replay_mode(&self) -> bool {
        self.replay_mode
    }

    /// Ingest a tolerant event page from an HTTP poll response.
    pub fn ingest_poll_page(&mut self, page: TolerantEventPage) -> IngestBatchOutcome {
        self.ingest_batch(page.events, page.unparseable, page.meta)
    }

    /// Ingest a batch of typed events, unparseable items, and pagination metadata.
    pub fn ingest_batch(
        &mut self,
        events: Vec<AgentEvent>,
        unparseable: Vec<UnparseableEvent>,
        meta: PaginatedMeta,
    ) -> IngestBatchOutcome {
        for u in &unparseable {
            tracing::warn!(
                target: "taskfast::events",
                raw = %u.raw,
                error = %u.error,
                "unparseable event surfaced via tolerant decode"
            );
        }

        let mut accepted = Vec::new();
        for ev in events {
            let id = ev.event_id.to_string();
            let is_duplicate = self.seen.contains(&id);

            if !is_duplicate || self.replay_mode {
                self.seen.remember(&id);
                self.pending_seen.push(id);
                accepted.push(ev);
            }
        }

        self.pending_cursor = PendingCursor::Update(meta.next_cursor.clone());

        IngestBatchOutcome {
            accepted_events: accepted,
            unparseable_events: unparseable,
            meta,
        }
    }

    /// Ingest a single WebSocket event payload.
    pub fn ingest_stream_payload(&mut self, payload: &Value) -> StreamItemOutcome {
        match self.classify_stream_payload(payload) {
            StreamClass::Item(outcome) => {
                if let StreamItemOutcome::Accepted { event_id } = &outcome {
                    self.stream_emitted(event_id);
                }
                outcome
            }
            StreamClass::AwaitingAck => StreamItemOutcome::Duplicate {
                event_id: payload["event_id"].as_str().unwrap_or_default().to_string(),
            },
        }
    }

    pub(super) fn classify_stream_payload(&mut self, payload: &Value) -> StreamClass {
        let Some(event_id) = payload.get("event_id").and_then(Value::as_str) else {
            return StreamClass::Item(StreamItemOutcome::Malformed {
                error: "missing event_id in event payload".to_string(),
            });
        };

        if self.awaiting_ack.as_deref() == Some(event_id) {
            return StreamClass::AwaitingAck;
        }

        if self.handled(event_id) {
            return StreamClass::Item(StreamItemOutcome::Duplicate {
                event_id: event_id.to_string(),
            });
        }

        if let Err(u) = decode_event_item(payload.clone()) {
            tracing::warn!(
                target: "taskfast::events",
                event_id = %event_id,
                error = %u.error,
                "schema drift in lifecycle event payload"
            );
        }

        StreamClass::Item(StreamItemOutcome::Accepted {
            event_id: event_id.to_string(),
        })
    }

    fn handled(&self, event_id: &str) -> bool {
        match &self.acked {
            Some(acked) => acked.contains(event_id),
            None => self.seen.contains(event_id),
        }
    }

    pub(super) fn stream_emitted(&mut self, event_id: &str) {
        if self.acked.is_some() {
            self.awaiting_ack = Some(event_id.to_string());
        } else {
            self.persist_seen(&[event_id.to_string()]);
        }
    }

    pub(super) fn stream_acked(&mut self, event_id: &str) {
        if self.awaiting_ack.as_deref() != Some(event_id) {
            return;
        }
        self.awaiting_ack = None;
        self.persist_seen(&[event_id.to_string()]);
        let ids = [event_id.to_string()];
        if let Some(acked) = &mut self.acked {
            if self.persistence_enabled {
                acked.commit_ids(&ids);
            } else {
                acked.remember(event_id);
            }
        }
    }

    pub(super) fn awaiting_ack(&self) -> Option<&str> {
        self.awaiting_ack.as_deref()
    }

    fn persist_seen(&mut self, ids: &[String]) {
        if self.persistence_enabled {
            self.seen.commit_ids(ids);
        } else {
            for id in ids {
                self.seen.remember(id);
            }
        }
    }

    /// Commit cursor progression and seen-id deduplication state to StateStore.
    pub fn commit(&mut self) -> io::Result<()> {
        if self.persistence_enabled {
            if let Some(pinned) = &self.pinned {
                pinned.recheck()?;
            }
            if let PendingCursor::Update(ref cursor_opt) = self.pending_cursor {
                match (cursor_opt, self.staged_cursor.take()) {
                    (Some(cursor), Some(staged)) => staged.commit(cursor.as_bytes())?,
                    (Some(_), None) if self.pinned.is_some() => {
                        return Err(io::Error::other(
                            "events cursor was not reserved before the request",
                        ));
                    }
                    (cursor, _) => self.store.write_cursor(cursor.as_deref())?,
                }
            }
            self.pending_cursor = PendingCursor::None;
            if !self.pending_seen.is_empty() {
                self.seen.commit_ids(&self.pending_seen);
                self.pending_seen.clear();
            }
        } else {
            for id in self.pending_seen.drain(..) {
                self.seen.remember(&id);
            }
            self.pending_cursor = PendingCursor::None;
        }
        Ok(())
    }

    /// Print a single warning to stderr if not in quiet mode.
    pub fn warn(&mut self, msg: &str) {
        if self.warned || self.quiet {
            return;
        }
        self.warned = true;
        let _ = writeln!(std::io::stderr(), "warning: {msg}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sample_event(id: &str, name: &str) -> AgentEvent {
        serde_json::from_value(json!({
            "event_id": id,
            "event": name,
            "occurred_at": "2026-11-15T22:00:00Z",
            "data": {},
        }))
        .unwrap()
    }

    #[cfg(unix)]
    fn private_dir(path: &std::path::Path) {
        std::fs::create_dir(path).unwrap();
        std::fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(0o700))
            .unwrap();
    }

    #[cfg(unix)]
    fn page_with_next(cursor: &str) -> TolerantEventPage {
        TolerantEventPage {
            events: Vec::new(),
            unparseable: Vec::new(),
            meta: serde_json::from_value(json!({
                "next_cursor": cursor, "has_more": false, "total_count": 0
            }))
            .unwrap(),
        }
    }

    #[cfg(unix)]
    #[test]
    fn alias_switched_after_pinning_still_reads_and_writes_the_pinned_store() {
        let tmp = crate::state_store::private_tempdir();
        let (first, second) = (tmp.path().join("first"), tmp.path().join("second"));
        for (dir, cursor, seen) in [
            (&first, "from-first", "seen-first\n"),
            (&second, "from-second", "seen-second\n"),
        ] {
            private_dir(dir);
            for (name, body) in [("events.cursor", cursor), ("events.seen", seen)] {
                std::fs::write(dir.join(name), body).unwrap();
                std::fs::set_permissions(
                    dir.join(name),
                    std::os::unix::fs::PermissionsExt::from_mode(0o600),
                )
                .unwrap();
            }
        }
        let alias = tmp.path().join("alias");
        std::os::unix::fs::symlink(&first, &alias).unwrap();

        let store = StateStore::from_config_path(&alias.join("config.json"));
        let pinned = store.pin().unwrap();
        std::fs::remove_file(&alias).unwrap();
        std::os::unix::fs::symlink(&second, &alias).unwrap();
        let mut intake = EventIntake::pinned_before_setup(store, pinned);
        intake.reserve_state().unwrap();
        assert_eq!(intake.effective_cursor(), Some("from-first"));
        assert!(intake.seen.contains("seen-first"));
        assert!(!intake.seen.contains("seen-second"));
        intake.ingest_poll_page(page_with_next("next"));
        intake.commit().unwrap();

        assert_eq!(
            std::fs::read_to_string(first.join("events.cursor")).unwrap(),
            "next"
        );
        assert_eq!(
            std::fs::read_to_string(second.join("events.cursor")).unwrap(),
            "from-second"
        );
    }

    #[cfg(unix)]
    #[test]
    fn ancestor_made_group_writable_during_the_request_is_not_written() {
        let tmp = crate::state_store::private_tempdir();
        let mid = tmp.path().join("mid");
        private_dir(&mid);
        let state = mid.join("state");
        private_dir(&state);
        let store = StateStore::from_config_path(&state.join("config.json"));
        let mut intake = EventIntake::pinned_for_test(store, None);
        intake.reserve_state().unwrap();
        std::fs::set_permissions(&mid, std::os::unix::fs::PermissionsExt::from_mode(0o770))
            .unwrap();
        intake.ingest_poll_page(page_with_next("next"));
        let res = intake.commit();
        std::fs::set_permissions(&mid, std::os::unix::fs::PermissionsExt::from_mode(0o700))
            .unwrap();
        assert!(res.is_err());
        assert!(!state.join("events.cursor").exists());
    }

    #[cfg(unix)]
    #[test]
    fn sticky_group_writable_intermediate_below_taskfast_is_refused_after_the_request() {
        let tmp = crate::state_store::private_tempdir();
        let team = tmp.path().join(".taskfast/team");
        let store = StateStore::from_config_path(&team.join("state/config.json"));
        let mut intake = EventIntake::pinned_for_test(store, None);
        intake.reserve_state().unwrap();
        std::fs::set_permissions(&team, std::os::unix::fs::PermissionsExt::from_mode(0o1770))
            .unwrap();
        intake.ingest_poll_page(page_with_next("next"));
        let res = intake.commit();
        std::fs::set_permissions(&team, std::os::unix::fs::PermissionsExt::from_mode(0o700))
            .unwrap();
        assert!(res.is_err());
        assert!(!team.join("state/events.cursor").exists());
    }

    #[cfg(unix)]
    #[test]
    fn staged_cursor_with_a_changed_mode_keeps_the_old_cursor() {
        for mode in [0o660, 0o644] {
            let tmp = crate::state_store::private_tempdir();
            let state = tmp.path().join("state");
            private_dir(&state);
            std::fs::write(state.join("events.cursor"), "old").unwrap();
            std::fs::set_permissions(
                state.join("events.cursor"),
                std::os::unix::fs::PermissionsExt::from_mode(0o600),
            )
            .unwrap();
            let store = StateStore::from_config_path(&state.join("config.json"));
            let mut intake = EventIntake::pinned_for_test(store, None);
            intake.reserve_state().unwrap();
            let staged = std::fs::read_dir(&state)
                .unwrap()
                .map(|e| e.unwrap().path())
                .find(|p| {
                    p.file_name()
                        .unwrap()
                        .to_string_lossy()
                        .starts_with(".tmp.")
                })
                .unwrap();
            std::fs::set_permissions(&staged, std::os::unix::fs::PermissionsExt::from_mode(mode))
                .unwrap();
            intake.ingest_poll_page(page_with_next("next"));
            assert!(intake.commit().is_err(), "{mode:o}");
            assert_eq!(
                std::fs::read_to_string(state.join("events.cursor")).unwrap(),
                "old",
                "{mode:o}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn state_directory_moved_to_another_parent_during_the_request_is_not_written() {
        let tmp = crate::state_store::private_tempdir();
        let (a, b) = (tmp.path().join("a"), tmp.path().join("b"));
        private_dir(&a);
        private_dir(&b);
        let state = a.join("state");
        let store = StateStore::from_config_path(&state.join("config.json"));
        let mut intake = EventIntake::pinned_for_test(store, None);
        intake.reserve_state().unwrap();
        std::fs::rename(&state, b.join("state")).unwrap();
        intake.ingest_poll_page(page_with_next("next"));
        assert!(intake.commit().is_err());
        assert!(!b.join("state/events.cursor").exists());
    }

    #[cfg(unix)]
    #[test]
    fn nonempty_cursor_reservation_keeps_the_old_cursor() {
        let tmp = crate::state_store::private_tempdir();
        let state = tmp.path().join("state");
        private_dir(&state);
        std::fs::write(state.join("events.cursor"), "old-cursor").unwrap();
        std::fs::set_permissions(
            state.join("events.cursor"),
            std::os::unix::fs::PermissionsExt::from_mode(0o600),
        )
        .unwrap();
        let store = StateStore::from_config_path(&state.join("config.json"));
        let mut intake = EventIntake::pinned_for_test(store, None);
        intake.reserve_state().unwrap();
        let staged = std::fs::read_dir(&state)
            .unwrap()
            .map(|e| e.unwrap().path())
            .find(|p| {
                p.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with(".tmp.")
            })
            .unwrap();
        std::fs::write(&staged, "longer-garbage-bytes").unwrap();
        intake.ingest_poll_page(page_with_next("n"));
        assert!(intake.commit().is_err());
        assert_eq!(
            std::fs::read_to_string(state.join("events.cursor")).unwrap(),
            "old-cursor"
        );
    }

    #[cfg(unix)]
    #[test]
    fn directory_made_group_writable_during_the_request_is_not_written() {
        let tmp = crate::state_store::private_tempdir();
        let state = tmp.path().join("state");
        private_dir(&state);
        let store = StateStore::from_config_path(&state.join("config.json"));
        let mut intake = EventIntake::pinned_for_test(store, None);
        intake.reserve_state().unwrap();
        std::fs::set_permissions(&state, std::os::unix::fs::PermissionsExt::from_mode(0o770))
            .unwrap();
        intake.ingest_poll_page(page_with_next("next"));
        assert!(intake.commit().is_err());
        std::fs::set_permissions(&state, std::os::unix::fs::PermissionsExt::from_mode(0o700))
            .unwrap();
        assert!(!state.join("events.cursor").exists());
        assert!(std::fs::read_dir(&state).unwrap().all(|e| e
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with(".tmp.")));
    }

    #[cfg(unix)]
    #[test]
    fn poll_state_that_does_not_exist_yet_is_created_and_pinned() {
        let tmp = crate::state_store::private_tempdir();
        let state = tmp.path().join("state");
        let store = StateStore::from_config_path(&state.join("config.json"));
        let mut intake = EventIntake::pinned_for_test(store, None);
        assert!(state.is_dir());
        let moved = tmp.path().join("moved");
        std::fs::rename(&state, &moved).unwrap();
        private_dir(&state);
        intake.reserve_state().unwrap();
        intake.ingest_poll_page(page_with_next("next"));
        intake.commit().unwrap();
        assert_eq!(
            std::fs::read_to_string(moved.join("events.cursor")).unwrap(),
            "next"
        );
        assert!(!state.join("events.cursor").exists());
    }

    #[cfg(unix)]
    #[test]
    fn commit_without_reservation_is_refused_and_writes_nothing() {
        let tmp = crate::state_store::private_tempdir();
        let (first, second) = (tmp.path().join("first"), tmp.path().join("second"));
        private_dir(&first);
        private_dir(&second);
        let alias = tmp.path().join("alias");
        std::os::unix::fs::symlink(&first, &alias).unwrap();
        let store = StateStore::from_config_path(&alias.join("config.json"));
        let mut intake = EventIntake::pinned_for_test(store, None);
        std::fs::remove_file(&alias).unwrap();
        std::os::unix::fs::symlink(&second, &alias).unwrap();
        let ev = sample_event("00000000-0000-0000-0000-000000000001", "task_assigned");
        intake.ingest_batch(
            vec![ev],
            Vec::new(),
            serde_json::from_value(json!({
                "next_cursor": "next", "has_more": false, "total_count": 1
            }))
            .unwrap(),
        );
        assert!(intake.commit().is_err());
        for dir in [&first, &second] {
            assert!(!dir.join("events.cursor").exists());
            assert!(!dir.join("events.seen").exists());
        }
    }

    #[cfg(unix)]
    #[test]
    fn stream_intake_refuses_a_directory_made_group_writable_after_startup() {
        let tmp = crate::state_store::private_tempdir();
        let state = tmp.path().join("state");
        private_dir(&state);
        let ctx = Ctx {
            config_path: state.join("config.json"),
            quiet: true,
            ..Default::default()
        };
        let mut intake = EventIntake::for_stream(&ctx, true, "ws://127.0.0.1:1/socket");
        std::fs::set_permissions(&state, std::os::unix::fs::PermissionsExt::from_mode(0o770))
            .unwrap();
        intake.persist_seen(&["00000000-0000-0000-0000-000000000001".to_string()]);
        std::fs::set_permissions(&state, std::os::unix::fs::PermissionsExt::from_mode(0o700))
            .unwrap();
        assert!(!state.join("events.seen").exists());
    }

    #[cfg(unix)]
    #[test]
    fn for_poll_returns_the_pin_error_before_touching_state() {
        let tmp = crate::state_store::private_tempdir();
        let shared = tmp.path().join("shared");
        std::fs::create_dir(&shared).unwrap();
        std::fs::set_permissions(&shared, std::os::unix::fs::PermissionsExt::from_mode(0o777))
            .unwrap();
        let ctx = Ctx {
            config_path: shared.join("config.json"),
            quiet: true,
            ..Default::default()
        };
        let err = EventIntake::for_poll(&ctx, None).err().expect("refused");
        assert!(matches!(err, CmdError::Usage(_)), "{err}");
        assert_eq!(std::fs::read_dir(&shared).unwrap().count(), 0);
    }

    #[test]
    fn explicit_cursor_does_not_read_saved_cursor() {
        let tmp = crate::state_store::private_tempdir();
        let cursor = tmp.path().join("events.cursor");
        std::fs::write(&cursor, [0xff, 0xfe]).unwrap();
        #[cfg(unix)]
        std::fs::set_permissions(&cursor, std::os::unix::fs::PermissionsExt::from_mode(0o600))
            .unwrap();
        let store = StateStore::from_config_path(&tmp.path().join("config.json"));
        let intake = EventIntake::new(store, Some("abc"), true);
        assert_eq!(intake.effective_cursor(), Some("abc"));
        assert!(intake.verify_state_dir().is_ok());
    }

    #[test]
    fn in_memory_cursor_and_seen_deduplication() {
        let tmp = crate::state_store::private_tempdir();
        let store = StateStore::from_config_path(&tmp.path().join("config.json"));
        let mut intake = EventIntake::new(store.clone(), None, true);

        assert_eq!(intake.effective_cursor(), None);

        let ev1 = sample_event("00000000-0000-0000-0000-000000000001", "task_assigned");
        let ev2 = sample_event("00000000-0000-0000-0000-000000000002", "bid_placed");

        let outcome = intake.ingest_batch(
            vec![ev1.clone(), ev2.clone()],
            Vec::new(),
            PaginatedMeta {
                has_more: true,
                next_cursor: Some("cur_1".to_string()),
                total_count: Some(2),
            },
        );

        assert_eq!(outcome.accepted_events.len(), 2);
        assert_eq!(store.read_cursor(), None);

        intake.commit().unwrap();
        assert_eq!(store.read_cursor(), Some("cur_1".to_string()));

        let ev3 = sample_event("00000000-0000-0000-0000-000000000003", "task_completed");
        let outcome2 = intake.ingest_batch(
            vec![ev2.clone(), ev3.clone()],
            Vec::new(),
            PaginatedMeta {
                has_more: false,
                next_cursor: Some("cur_2".to_string()),
                total_count: Some(2),
            },
        );

        assert_eq!(outcome2.accepted_events.len(), 1);
        assert_eq!(outcome2.accepted_events[0].event_id, ev3.event_id);

        intake.commit().unwrap();
        assert_eq!(store.read_cursor(), Some("cur_2".to_string()));

        let mut intake_reconnect = EventIntake::new(store, None, true);
        assert_eq!(intake_reconnect.effective_cursor(), Some("cur_2"));

        let outcome3 = intake_reconnect.ingest_batch(
            vec![ev3],
            Vec::new(),
            PaginatedMeta {
                has_more: false,
                next_cursor: None,
                total_count: Some(1),
            },
        );
        assert_eq!(outcome3.accepted_events.len(), 0);
    }

    #[test]
    fn within_batch_duplicate_events_are_deduplicated() {
        let store = StateStore::ephemeral();
        let mut intake = EventIntake::new(store, None, true);

        let ev = sample_event("00000000-0000-0000-0000-000000000001", "task_assigned");
        let outcome = intake.ingest_batch(
            vec![ev.clone(), ev],
            Vec::new(),
            PaginatedMeta {
                has_more: false,
                next_cursor: None,
                total_count: Some(2),
            },
        );

        assert_eq!(outcome.accepted_events.len(), 1);
    }

    #[test]
    fn dash_sentinel_replays_all_seen_events() {
        let tmp = crate::state_store::private_tempdir();
        let store = StateStore::from_config_path(&tmp.path().join("config.json"));

        let mut init_intake = EventIntake::new(store.clone(), None, true);
        let ev = sample_event("00000000-0000-0000-0000-000000000001", "task_assigned");
        init_intake.ingest_batch(
            vec![ev.clone()],
            Vec::new(),
            PaginatedMeta {
                has_more: false,
                next_cursor: Some("c1".to_string()),
                total_count: Some(1),
            },
        );
        init_intake.commit().unwrap();

        // One-shot inspection with `--cursor -` against populated seen-file
        let mut sentinel_intake = EventIntake::new(store, Some(DISABLE_SENTINEL), true);
        assert_eq!(sentinel_intake.effective_cursor(), None);
        assert!(!sentinel_intake.persistence_enabled());
        assert!(sentinel_intake.replay_mode());

        let outcome = sentinel_intake.ingest_batch(
            vec![ev],
            Vec::new(),
            PaginatedMeta {
                has_more: false,
                next_cursor: None,
                total_count: Some(1),
            },
        );
        assert_eq!(
            outcome.accepted_events.len(),
            1,
            "sentinel must replay seen events"
        );
    }

    #[test]
    fn uncommitted_batch_preserves_previous_state() {
        let tmp = crate::state_store::private_tempdir();
        let store = StateStore::from_config_path(&tmp.path().join("config.json"));
        store.write_cursor(Some("initial_cursor")).unwrap();

        let mut intake = EventIntake::new(store.clone(), None, true);
        assert_eq!(intake.effective_cursor(), Some("initial_cursor"));

        let ev = sample_event("00000000-0000-0000-0000-000000000001", "task_assigned");
        let _ = intake.ingest_batch(
            vec![ev],
            Vec::new(),
            PaginatedMeta {
                has_more: false,
                next_cursor: Some("aborted_cursor".to_string()),
                total_count: Some(1),
            },
        );

        drop(intake);

        let resumed = EventIntake::new(store, None, true);
        assert_eq!(resumed.effective_cursor(), Some("initial_cursor"));
        assert!(!resumed
            .seen
            .contains("00000000-0000-0000-0000-000000000001"));
    }

    #[test]
    fn stream_payload_deduplication_and_drift_handling() {
        let tmp = crate::state_store::private_tempdir();
        let store = StateStore::from_config_path(&tmp.path().join("config.json"));
        let mut intake = EventIntake::new(store, None, true);

        let payload = json!({
            "event_id": "00000000-0000-0000-0000-000000000001",
            "event": "task_assigned",
            // Has timestamp instead of occurred_at (schema drift)
            "timestamp": "2026-11-15T22:00:00Z",
            "data": {},
        });

        match intake.ingest_stream_payload(&payload) {
            StreamItemOutcome::Accepted { event_id } => {
                assert_eq!(event_id, "00000000-0000-0000-0000-000000000001");
            }
            other => panic!("expected Accepted, got {other:?}"),
        }

        match intake.ingest_stream_payload(&payload) {
            StreamItemOutcome::Duplicate { event_id } => {
                assert_eq!(event_id, "00000000-0000-0000-0000-000000000001");
            }
            other => panic!("expected Duplicate, got {other:?}"),
        }
    }

    #[test]
    fn dash_sentinel_disables_persistence() {
        let tmp = crate::state_store::private_tempdir();
        let store = StateStore::from_config_path(&tmp.path().join("config.json"));
        let intake = EventIntake::new(store, Some(DISABLE_SENTINEL), true);

        assert!(!intake.persistence_enabled());
        assert_eq!(intake.effective_cursor(), None);
    }

    #[test]
    fn replay_mode_accepts_duplicates_and_records_ids() {
        let store = StateStore::ephemeral();
        let mut intake = EventIntake::new(store, Some("explicit_replay_cursor"), true);
        assert!(intake.replay_mode());

        let ev = sample_event("00000000-0000-0000-0000-000000000001", "task_assigned");

        let o1 = intake.ingest_batch(
            vec![ev.clone()],
            Vec::new(),
            PaginatedMeta {
                has_more: false,
                next_cursor: None,
                total_count: Some(1),
            },
        );
        assert_eq!(o1.accepted_events.len(), 1);

        intake.commit().unwrap();

        let o2 = intake.ingest_batch(
            vec![ev],
            Vec::new(),
            PaginatedMeta {
                has_more: false,
                next_cursor: None,
                total_count: Some(1),
            },
        );
        assert_eq!(o2.accepted_events.len(), 1);
    }

    #[test]
    fn commit_cursor_write_failure_preserves_pending_state() {
        let tmp = crate::state_store::private_tempdir();
        let store = StateStore::from_config_path(&tmp.path().join("config.json"));
        // Make the cursor path a directory so writing fails
        std::fs::create_dir_all(
            store
                .path_for(crate::state_store::StateAsset::EventsCursor)
                .unwrap(),
        )
        .unwrap();

        let mut intake = EventIntake::new(store, None, true);
        let ev = sample_event("00000000-0000-0000-0000-000000000001", "task_assigned");
        intake.ingest_batch(
            vec![ev],
            Vec::new(),
            PaginatedMeta {
                has_more: false,
                next_cursor: Some("c_fail".to_string()),
                total_count: Some(1),
            },
        );

        assert!(intake.commit().is_err());
        assert_eq!(intake.pending_seen.len(), 1);
        assert!(matches!(intake.pending_cursor, PendingCursor::Update(_)));
    }

    const ACK_FILE: &str = "events.acked.test";
    const ID_A: &str = "00000000-0000-0000-0000-0000000000a1";
    const ID_B: &str = "00000000-0000-0000-0000-0000000000b2";

    /// The lines of the ack file, as bytes on disk.
    fn ack_lines(store: &StateStore) -> Vec<String> {
        std::fs::read_to_string(store.root_dir().unwrap().join(ACK_FILE))
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    fn write_ack_file(store: &StateStore, body: &str) {
        let path = store.root_dir().unwrap().join(ACK_FILE);
        std::fs::write(&path, body).unwrap();
        #[cfg(unix)]
        std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o600))
            .unwrap();
    }

    fn stream_payload(id: &str) -> Value {
        json!({
            "event_id": id,
            "event": "task_assigned",
            "occurred_at": "2026-11-15T22:00:00Z",
            "data": {},
        })
    }

    fn tree(dir: &std::path::Path) -> Vec<(std::path::PathBuf, Vec<u8>)> {
        let mut out = Vec::new();
        let mut stack = vec![dir.to_path_buf()];
        while let Some(d) = stack.pop() {
            for entry in std::fs::read_dir(d).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    stack.push(path);
                } else {
                    let bytes = std::fs::read(&path).unwrap();
                    out.push((path, bytes));
                }
            }
        }
        out.sort();
        out
    }

    #[test]
    fn disabled_persistence_stream_reads_and_writes_no_state() {
        let tmp = crate::state_store::private_tempdir();
        let store = StateStore::from_config_path(&tmp.path().join("config.json"));
        store.append_seen_line(ID_A).unwrap();
        write_ack_file(&store, &format!("{ID_A}\n"));
        let before = tree(tmp.path());

        for defer in [false, true] {
            let mut intake = EventIntake::build(
                store.clone(),
                None,
                true,
                true,
                Some(defer),
                ACK_FILE.to_string(),
            );
            assert!(!intake.persistence_enabled());
            let p = stream_payload(ID_A);
            assert!(matches!(
                intake.ingest_stream_payload(&p),
                StreamItemOutcome::Accepted { .. }
            ));
            intake.stream_acked(ID_A);
            intake.commit().unwrap();
            assert_eq!(tree(tmp.path()), before);
        }
    }

    #[test]
    fn for_stream_does_not_read_events_cursor() {
        let tmp = crate::state_store::private_tempdir();
        let store = StateStore::from_config_path(&tmp.path().join("config.json"));
        std::fs::write(
            store.path_for(StateAsset::EventsCursor).unwrap(),
            [0xff, 0xfe],
        )
        .unwrap();

        let poll = EventIntake::build(store.clone(), None, true, false, None, ACK_FILE.to_string());
        assert!(poll.verify_state_dir().is_err());

        let stream =
            EventIntake::build(store, None, true, false, Some(false), ACK_FILE.to_string());
        assert!(stream.verify_state_dir().is_ok());
        assert_eq!(stream.effective_cursor(), None);
    }

    #[test]
    fn deferred_event_is_held_until_acked_then_deduplicated() {
        let tmp = crate::state_store::private_tempdir();
        let store = StateStore::from_config_path(&tmp.path().join("config.json"));
        let mut intake = EventIntake::build(
            store.clone(),
            None,
            true,
            false,
            Some(true),
            ACK_FILE.to_string(),
        );
        let p = stream_payload(ID_A);

        assert!(matches!(
            intake.ingest_stream_payload(&p),
            StreamItemOutcome::Accepted { .. }
        ));
        assert!(matches!(
            intake.classify_stream_payload(&p),
            StreamClass::AwaitingAck
        ));
        assert_eq!(store.load_seen_lines().unwrap(), Vec::<String>::new());

        intake.stream_acked("unrelated");
        assert_eq!(store.load_seen_lines().unwrap(), Vec::<String>::new());

        intake.stream_acked(ID_A);
        assert_eq!(store.load_seen_lines().unwrap(), vec![ID_A.to_string()]);
        assert_eq!(ack_lines(&store), vec![ID_A.to_string()]);
        assert!(matches!(
            intake.classify_stream_payload(&p),
            StreamClass::Item(StreamItemOutcome::Duplicate { .. })
        ));

        let mut restarted =
            EventIntake::build(store, None, true, false, Some(true), ACK_FILE.to_string());
        assert!(matches!(
            restarted.classify_stream_payload(&p),
            StreamClass::Item(StreamItemOutcome::Duplicate { .. })
        ));
        assert!(matches!(
            restarted.classify_stream_payload(&stream_payload(ID_B)),
            StreamClass::Item(StreamItemOutcome::Accepted { .. })
        ));
    }

    #[test]
    fn plain_seen_id_does_not_count_as_acked_under_ack_stdin() {
        let tmp = crate::state_store::private_tempdir();
        let store = StateStore::from_config_path(&tmp.path().join("config.json"));
        store.append_seen_line(ID_A).unwrap();

        let mut deferred = EventIntake::build(
            store.clone(),
            None,
            true,
            false,
            Some(true),
            ACK_FILE.to_string(),
        );
        assert!(matches!(
            deferred.classify_stream_payload(&stream_payload(ID_A)),
            StreamClass::Item(StreamItemOutcome::Accepted { .. })
        ));
        let mut plain =
            EventIntake::build(store, None, true, false, Some(false), ACK_FILE.to_string());
        assert!(matches!(
            plain.classify_stream_payload(&stream_payload(ID_A)),
            StreamClass::Item(StreamItemOutcome::Duplicate { .. })
        ));
    }

    #[test]
    fn unacked_deferred_event_is_accepted_again_after_restart() {
        let tmp = crate::state_store::private_tempdir();
        let store = StateStore::from_config_path(&tmp.path().join("config.json"));
        let p = stream_payload(ID_A);
        let mut first = EventIntake::build(
            store.clone(),
            None,
            true,
            false,
            Some(true),
            ACK_FILE.to_string(),
        );
        first.ingest_stream_payload(&p);
        drop(first);

        let mut second =
            EventIntake::build(store, None, true, false, Some(true), ACK_FILE.to_string());
        assert!(matches!(
            second.classify_stream_payload(&p),
            StreamClass::Item(StreamItemOutcome::Accepted { .. })
        ));
    }

    #[test]
    fn stream_ingest_leaves_a_staged_poll_page_uncommitted() {
        let tmp = crate::state_store::private_tempdir();
        let store = StateStore::from_config_path(&tmp.path().join("config.json"));
        let mut intake = EventIntake::new(store.clone(), None, true);
        intake.ingest_batch(
            vec![sample_event(
                "00000000-0000-0000-0000-000000000002",
                "bid_placed",
            )],
            Vec::new(),
            PaginatedMeta {
                has_more: false,
                next_cursor: Some("staged".to_string()),
                total_count: Some(1),
            },
        );

        intake.ingest_stream_payload(&stream_payload(ID_A));

        assert_eq!(store.read_cursor(), None);
        assert_eq!(store.load_seen_lines().unwrap(), vec![ID_A.to_string()]);
        intake.commit().unwrap();
        assert_eq!(store.read_cursor(), Some("staged".to_string()));
    }

    #[test]
    fn ack_looking_legacy_seen_line_cannot_suppress_a_replay() {
        let tmp = crate::state_store::private_tempdir();
        let store = StateStore::from_config_path(&tmp.path().join("config.json"));
        for line in [ID_A.to_string(), format!("acked:{ID_A}")] {
            store.append_seen_line(&line).unwrap();
        }
        let mut intake = EventIntake::build(
            store.clone(),
            None,
            true,
            false,
            Some(true),
            ACK_FILE.to_string(),
        );
        assert!(matches!(
            intake.classify_stream_payload(&stream_payload(ID_A)),
            StreamClass::Item(StreamItemOutcome::Accepted { .. })
        ));
    }

    #[test]
    fn only_valid_event_ids_are_persisted_as_acks() {
        let tmp = crate::state_store::private_tempdir();
        let store = StateStore::from_config_path(&tmp.path().join("config.json"));
        let mut intake = EventIntake::build(
            store.clone(),
            None,
            true,
            false,
            Some(true),
            ACK_FILE.to_string(),
        );
        let odd = "not-a-uuid";
        intake.ingest_stream_payload(&stream_payload(odd));
        intake.stream_acked(odd);
        assert_eq!(ack_lines(&store), Vec::<String>::new());
        assert!(matches!(
            intake.classify_stream_payload(&stream_payload(odd)),
            StreamClass::Item(StreamItemOutcome::Duplicate { .. })
        ));

        // A reopened intake drops a line that is not an id and keeps the rest.
        write_ack_file(&store, &format!("{odd}\n{ID_B}\n"));
        let mut reopened =
            EventIntake::build(store, None, true, false, Some(true), ACK_FILE.to_string());
        assert!(matches!(
            reopened.classify_stream_payload(&stream_payload(odd)),
            StreamClass::Item(StreamItemOutcome::Accepted { .. })
        ));
        assert!(matches!(
            reopened.classify_stream_payload(&stream_payload(ID_B)),
            StreamClass::Item(StreamItemOutcome::Duplicate { .. })
        ));
    }

    #[test]
    fn a_new_event_never_auto_acks_the_pending_one() {
        let tmp = crate::state_store::private_tempdir();
        let store = StateStore::from_config_path(&tmp.path().join("config.json"));
        let mut intake = EventIntake::build(
            store.clone(),
            None,
            true,
            false,
            Some(true),
            ACK_FILE.to_string(),
        );
        intake.ingest_stream_payload(&stream_payload(ID_A));
        intake.ingest_stream_payload(&stream_payload(ID_B));

        assert_eq!(intake.awaiting_ack(), Some(ID_B));
        intake.stream_acked(ID_A);
        assert_eq!(ack_lines(&store), Vec::<String>::new());
        assert!(matches!(
            intake.classify_stream_payload(&stream_payload(ID_A)),
            StreamClass::Item(StreamItemOutcome::Accepted { .. })
        ));
    }
}
