// SPDX-License-Identifier: MIT
use std::collections::BTreeMap;
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use alloy_primitives::{hex, Bytes, B256};
use serde_json::{json, Value};
use taskfast_client::TaskFastClient;
use uuid::Uuid;

use crate::cmd::{CmdError, Ctx};
use crate::partial::Recovery;
use crate::state_store::{LockGuard, PinnedDir, StagedWrite, StateAsset, StateStore};
use crate::tempo_session::{ChainConnection, ChainTarget};

const LEDGER_LOCK: &str = "fee_retries.lock";
const RUN_LOCK: &str = "fee_retries.run.lock";
const SERVER_REFUSED_HASH: &str = "submission_fee_hash_reused";
const LANDED_CODES: [&str; 2] = ["retry_not_needed", "fee_executed_unmatched"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FeeVoucher(Bytes);

impl FromStr for FeeVoucher {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let body = s.strip_prefix("0x").ok_or("must start with 0x")?;
        if body.is_empty() || !body.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err("must hold hex digits only, at least one byte".into());
        }
        hex::decode(body)
            .map(|bytes| Self(bytes.into()))
            .map_err(|e| e.to_string())
    }
}

impl FeeVoucher {
    fn names(&self, saved: &FeeVoucher) -> bool {
        self == saved || alloy_primitives::keccak256(&self.0).as_slice() == saved.0.as_ref()
    }
}

impl fmt::Display for FeeVoucher {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "0x{}", hex::encode(&self.0))
    }
}

impl From<B256> for FeeVoucher {
    fn from(hash: B256) -> Self {
        Self(Bytes::copy_from_slice(hash.as_slice()))
    }
}

enum Why {
    Unknown,
    Reverted,
    Unreachable,
}

fn hex_field(reply: &Value, key: &str) -> Option<FeeVoucher> {
    reply.get(key)?.as_str()?.parse().ok()
}

fn judge_transaction(hash: &FeeVoucher, reply: &Value) -> Result<bool, Why> {
    let named = hex_field(reply, "hash").as_ref() == Some(hash);
    let number = reply.get("blockNumber").and_then(Value::as_str);
    let mined = number.is_some_and(|n| n.starts_with("0x"))
        && hex_field(reply, "blockHash").is_some_and(|b| b.0.len() == 32);
    let pending = [reply.get("blockNumber"), reply.get("blockHash")] == [Some(&Value::Null); 2];
    (named && (mined || pending))
        .then_some(mined)
        .ok_or(Why::Unknown)
}

fn judge_receipt(hash: &FeeVoucher, reply: &Value) -> Result<(), Why> {
    let status = reply.get("status").and_then(Value::as_str);
    match (
        hex_field(reply, "transactionHash").as_ref() == Some(hash),
        status,
    ) {
        (true, Some("0x1")) => Ok(()),
        (true, Some("0x0")) => Err(Why::Reverted),
        _ => Err(Why::Unknown),
    }
}

fn unverified(task: Uuid, hash: &FeeVoucher, why: Why) -> CmdError {
    let reason = match why {
        Why::Unknown => "The node gave no valid record of that transaction, which it may not have seen yet; repeating the same invocation asks again",
        Why::Reverted => "That transaction reverted on chain, so it cannot pay the fee",
        Why::Unreachable => "The node could not be asked about that transaction",
    };
    let next = match why {
        Why::Unreachable => {
            "Repeat the same invocation (same --config) when the node answers".into()
        }
        _ => format!(
            "`taskfast fee retry {task} --discard-saved-voucher {hash}` (same --config) is safe \
             only after independent evidence shows the original transaction cannot settle the fee"
        ),
    };
    let summary = format!("The saved fee transfer {hash} for task {task} could not be verified");
    CmdError::partial(
        CmdError::Server(summary.clone()),
        Recovery {
            operation: "fee_transfer".to_string(),
            state: "broadcast_unconfirmed",
            signed_tx_hash: hash.to_string(),
            draft_id: None,
            text: format!(
                "{reason}. Nothing was submitted or sent and the saved hash is kept. Do not pay \
                 again. {next}"
            ),
            summary,
        },
    )
}

pub(crate) async fn verify_saved(
    ctx: &Ctx,
    client: &TaskFastClient,
    rpc_url: Option<&str>,
    task: Uuid,
    voucher: &FeeVoucher,
) -> Result<(), CmdError> {
    let check = async {
        let node = ChainConnection::connect(ctx, client, rpc_url, ChainTarget::Node)
            .await
            .map_err(|_| Why::Unreachable)?;
        let ask = |method| node.raw_call(method, json!([voucher.to_string()]));
        let found = ask("eth_getTransactionByHash")
            .await
            .ok()
            .ok_or(Why::Unreachable)?;
        if !judge_transaction(voucher, &found)? {
            return Ok(());
        }
        let receipt = ask("eth_getTransactionReceipt")
            .await
            .ok()
            .ok_or(Why::Unreachable)?;
        judge_receipt(voucher, &receipt)
    };
    check.await.map_err(|why| unverified(task, voucher, why))
}

pub(crate) enum AutoPlan {
    DryRunSaved(FeeVoucher),
    ReuseSaved { lease: Lease, voucher: FeeVoucher },
    Fresh(Option<Lease>),
}

#[derive(Clone)]
pub(crate) enum Persist {
    Saved,
    NotSaved(String),
}

pub(crate) struct Lease {
    journal: Journal,
    task: Uuid,
    stage: Option<StagedWrite>,
    _run_lock: LockGuard,
}

enum Cleared {
    Removed,
    Absent,
    Kept(String),
}

struct Journal {
    dir: PinnedDir,
}

fn file_path(dir: &PinnedDir) -> String {
    dir.path_of(StateAsset::FeeRetries.filename())
        .display()
        .to_string()
}

fn state_err(what: &str, e: io::Error) -> CmdError {
    CmdError::Usage(format!(
        "{what}: {e}; nothing was sent. Use a --config whose state directory only you can write"
    ))
}

fn journal_err(dir: &PinnedDir, e: io::Error) -> CmdError {
    CmdError::Usage(format!(
        "the fee retry journal {} cannot be used ({e}); nothing was sent. Repair the file by \
         hand and keep the other tasks' entries in it",
        file_path(dir)
    ))
}

fn run_lock(dir: &PinnedDir) -> Result<LockGuard, CmdError> {
    dir.lock(RUN_LOCK, false).map_err(|e| {
        if e.kind() == io::ErrorKind::WouldBlock {
            CmdError::Validation {
                code: "retry_in_progress".into(),
                message: format!(
                    "another fee retry is running against the state directory {}; wait for it to \
                     finish, then check `taskfast task get <task_id>`",
                    dir.path_of("").display()
                ),
            }
        } else {
            state_err("fee retry lock", e)
        }
    })
}

impl Journal {
    fn read(&self) -> io::Result<BTreeMap<String, String>> {
        match self.dir.read_asset(StateAsset::FeeRetries)? {
            None => Ok(BTreeMap::new()),
            Some(raw) => serde_json::from_slice(&raw).map_err(|e| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "invalid fee journal JSON ({:?} at {}:{})",
                        e.classify(),
                        e.line(),
                        e.column()
                    ),
                )
            }),
        }
    }

    fn update(
        &self,
        stage: Option<StagedWrite>,
        change: impl FnOnce(&mut BTreeMap<String, String>) -> bool,
    ) -> io::Result<()> {
        let _guard = self.dir.lock(LEDGER_LOCK, true)?;
        let mut map = self.read()?;
        if !change(&mut map) {
            return Ok(());
        }
        let body = serde_json::to_vec_pretty(&map)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        let stage = match stage {
            Some(stage) => stage,
            None => self.dir.stage_asset(StateAsset::FeeRetries)?,
        };
        stage.commit(&body)?;
        self.dir.sync()
    }

    fn clear_matching(&self, task: Uuid, submitted: &FeeVoucher) -> io::Result<Cleared> {
        let key = task.to_string();
        let mut outcome = Cleared::Absent;
        self.update(None, |map| match map.get(&key) {
            None => false,
            Some(saved)
                if saved
                    .parse::<FeeVoucher>()
                    .is_ok_and(|s| submitted.names(&s)) =>
            {
                map.remove(&key);
                outcome = Cleared::Removed;
                true
            }
            Some(saved) => {
                outcome = Cleared::Kept(saved.clone());
                false
            }
        })?;
        Ok(outcome)
    }

    fn confirm(&self, persist: &Persist, task: Uuid, voucher: &FeeVoucher) -> Persist {
        let Persist::Saved = persist else {
            return persist.clone();
        };
        if let Err(e) = self.dir.still_named() {
            return Persist::NotSaved(e.to_string());
        }
        match self.read() {
            Ok(map) => match map.get(&task.to_string()) {
                Some(saved) if saved.parse::<FeeVoucher>().is_ok_and(|s| s == *voucher) => {
                    Persist::Saved
                }
                _ => Persist::NotSaved(
                    "the saved voucher for this task was removed or replaced while the request \
                     was in flight"
                        .into(),
                ),
            },
            Err(e) => Persist::NotSaved(e.to_string()),
        }
    }

    fn clear_or_warn(&self, task: Uuid, submitted: &FeeVoucher) {
        if let Err(e) = self.clear_matching(task, submitted) {
            eprintln!(
                "taskfast: warning: could not clear the saved fee voucher for task {task} in {}: {e}",
                file_path(&self.dir)
            );
        }
    }
}

/// Keep the signed fee transfer of a draft before anything can send it. The
/// error says why it is not on disk; the caller goes on and tells the user.
pub(crate) fn save_draft(
    store: &StateStore,
    draft: Uuid,
    raw: &Bytes,
    keystore: Option<&Path>,
) -> Result<Option<PathBuf>, String> {
    let why = |e: io::Error| e.to_string();
    let dir = store
        .pin()
        .map_err(why)?
        .ok_or("this config has no persistent state directory")?;
    let keystore = keystore
        .and_then(|path| std::path::absolute(path).ok())
        .filter(|path| path.to_str().is_some());
    Journal { dir }
        .update(None, |map| {
            map.insert(draft_key(draft), raw.to_string());
            let lock_key = draft_lock_key(draft);
            if let Some(keystore) = keystore.as_deref().and_then(Path::to_str) {
                map.insert(lock_key, keystore.to_string());
            } else {
                map.remove(&lock_key);
            }
            true
        })
        .map_err(why)?;
    Ok(keystore)
}

/// Draft entries have their own keys: no task id may read a signed transfer.
fn draft_key(draft: Uuid) -> String {
    format!("draft:{draft}")
}

/// The keystore whose wallet lock guards the nonce of a saved transfer.
fn draft_lock_key(draft: Uuid) -> String {
    format!("draft-lock:{draft}")
}

/// The signed fee transfer saved for a draft, and its keystore. An absent or
/// unsafe state directory has none; an unreadable journal refuses.
pub(crate) fn saved_draft(
    store: &StateStore,
    draft: Uuid,
) -> Result<Option<(Bytes, Option<PathBuf>)>, CmdError> {
    let Ok(Some(dir)) = store.pin_existing() else {
        return Ok(None);
    };
    let journal = Journal { dir };
    let map = journal.read().map_err(|e| journal_err(&journal.dir, e))?;
    let keystore = map.get(&draft_lock_key(draft)).map(PathBuf::from);
    map.get(&draft_key(draft))
        .map(|raw| parse_saved(&journal.dir, draft, raw).map(|voucher| (voucher.0, keystore)))
        .transpose()
}

/// Drop the saved transfer of a draft: TaskFast took it, or refused it unsent.
pub(crate) fn forget_draft(store: &StateStore, draft: Uuid, raw: &Bytes, keystore: Option<&Path>) {
    let key = draft_key(draft);
    let lock_key = draft_lock_key(draft);
    let forgotten = store.pin_existing().and_then(|dir| match dir {
        Some(dir) => Journal { dir }.update(None, |map| {
            let same_bytes = map.get(&key).is_some_and(|saved| {
                saved
                    .parse::<FeeVoucher>()
                    .is_ok_and(|saved| saved.0 == *raw)
            });
            let same_path =
                map.get(&lock_key).map(String::as_str) == keystore.and_then(Path::to_str);
            if same_bytes && same_path {
                map.remove(&lock_key);
                map.remove(&key);
                true
            } else {
                false
            }
        }),
        None => Ok(()),
    });
    if let Err(e) = forgotten {
        eprintln!(
            "taskfast: warning: could not clear the saved fee transfer of draft {draft}: {e}"
        );
    }
}

pub(crate) fn begin_auto(
    store: &StateStore,
    task: Uuid,
    dry_run: bool,
) -> Result<AutoPlan, CmdError> {
    if dry_run {
        return dry_run_plan(store, task);
    }
    let dir = store
        .pin()
        .map_err(|e| state_err("fee retry state directory", e))?
        .ok_or_else(|| {
            CmdError::Usage(
                "this config has no persistent state directory, so a new fee payment could not be \
                 saved or locked; nothing was sent. Pass a --config in a persistent directory, or \
                 pass --submission-fee-voucher with the hash of a transfer you already sent"
                    .into(),
            )
        })?;
    let run_lock = run_lock(&dir)?;
    let journal = Journal { dir };
    let saved = {
        let _guard = journal
            .dir
            .lock(LEDGER_LOCK, true)
            .map_err(|e| state_err("fee retry journal lock", e))?;
        journal.read().map_err(|e| journal_err(&journal.dir, e))?
    };
    match saved.get(&task.to_string()) {
        Some(raw) => {
            let voucher = parse_saved(&journal.dir, task, raw)?;
            Ok(AutoPlan::ReuseSaved {
                lease: Lease {
                    journal,
                    task,
                    stage: None,
                    _run_lock: run_lock,
                },
                voucher,
            })
        }
        None => {
            let stage = journal
                .dir
                .stage_asset(StateAsset::FeeRetries)
                .map_err(|e| journal_err(&journal.dir, e))?;
            Ok(AutoPlan::Fresh(Some(Lease {
                journal,
                task,
                stage: Some(stage),
                _run_lock: run_lock,
            })))
        }
    }
}

fn parse_saved(dir: &PinnedDir, task: Uuid, raw: &str) -> Result<FeeVoucher, CmdError> {
    raw.parse().map_err(|e| {
        journal_err(
            dir,
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("the saved voucher for task {task} is not 0x-hex: {e}"),
            ),
        )
    })
}

fn dry_run_plan(store: &StateStore, task: Uuid) -> Result<AutoPlan, CmdError> {
    let Some(dir) = store
        .pin_existing()
        .map_err(|e| state_err("fee retry state directory", e))?
    else {
        return Ok(AutoPlan::Fresh(None));
    };
    let journal = Journal { dir };
    let map = journal.read().map_err(|e| journal_err(&journal.dir, e))?;
    match map.get(&task.to_string()) {
        Some(raw) => parse_saved(&journal.dir, task, raw).map(AutoPlan::DryRunSaved),
        None => Ok(AutoPlan::Fresh(None)),
    }
}

impl Lease {
    pub(crate) fn record(&mut self, voucher: &FeeVoucher) -> Persist {
        let key = self.task.to_string();
        let value = voucher.to_string();
        let result = self.journal.update(self.stage.take(), |map| {
            map.insert(key, value);
            true
        });
        match result {
            Ok(()) => self.journal.confirm(&Persist::Saved, self.task, voucher),
            Err(e) => Persist::NotSaved(e.to_string()),
        }
    }

    pub(crate) fn record_signed(&mut self, voucher: &FeeVoucher) -> Result<(), CmdError> {
        match self.record(voucher) {
            Persist::Saved => Ok(()),
            Persist::NotSaved(why) => Err(CmdError::Usage(format!(
                "the fee hash could not be saved before the broadcast ({why}); nothing was sent. \
                 Use a --config whose state directory only you can write"
            ))),
        }
    }

    pub(crate) fn confirmed(&self, voucher: &FeeVoucher) -> Persist {
        self.journal.confirm(&Persist::Saved, self.task, voucher)
    }

    pub(crate) fn record_unconfirmed(&mut self, error: CmdError) -> CmdError {
        let voucher = match error.recovery() {
            Some(r) if r.state == "broadcast_unconfirmed" => r.signed_tx_hash.parse::<FeeVoucher>(),
            _ => return error,
        };
        let Ok(voucher) = voucher else {
            return error;
        };
        let task = self.task;
        let note = match self.confirmed(&voucher) {
            Persist::Saved => format!(
                ". The hash is saved in this state directory. After checking the transaction, \
                 repeat `taskfast fee retry {task}` (same --config) to submit it; if it is \
                 confirmed not on chain, run `taskfast fee retry {task} --discard-saved-voucher \
                 {voucher}` (same --config) to forget it first"
            ),
            Persist::NotSaved(why) => format!(
                ". The hash is NOT saved ({why}); to submit it later pass \
                 `--submission-fee-voucher {voucher}`"
            ),
        };
        match error {
            CmdError::Partial(mut partial) => {
                let kept = partial.recovery.text.trim_end().trim_end_matches('.').len();
                partial.recovery.text.truncate(kept);
                partial.recovery.text.push_str(&note);
                CmdError::Partial(partial)
            }
            other => other,
        }
    }

    pub(crate) fn finish<T>(
        self,
        submitted: &FeeVoucher,
        persist: &Persist,
        post: Result<T, CmdError>,
    ) -> Result<T, CmdError> {
        match post {
            Ok(value) => {
                self.journal.clear_or_warn(self.task, submitted);
                Ok(value)
            }
            Err(error) => Err(self.recover(error, submitted, persist)),
        }
    }

    fn recover(&self, error: CmdError, submitted: &FeeVoucher, persist: &Persist) -> CmdError {
        let task = self.task;
        let code = match &error {
            CmdError::Validation { code, .. } => code.as_str(),
            _ => "",
        };
        let persist = &self.journal.confirm(persist, task, submitted);
        let (summary, text) = if code == SERVER_REFUSED_HASH {
            let text = match self.journal.clear_matching(task, submitted) {
                Ok(Cleared::Removed) => format!(
                    "The server already holds that hash, so it was cleared from the saved \
                     vouchers. Run the same `taskfast fee retry {task}` again for fresh payment \
                     parameters; the server decides whether another payment is needed"
                ),
                Ok(Cleared::Absent) => format!(
                    "The server already holds that hash and no voucher is saved for this task. \
                     Run the same `taskfast fee retry {task}` again for fresh payment \
                     parameters; the server decides whether another payment is needed"
                ),
                Ok(Cleared::Kept(other)) => format!(
                    "The server already holds that hash, but a different hash {other} is saved \
                     for this task and was kept: the next run will submit {other}, not fresh \
                     payment details. Check {other} on chain first; if it did not land, run \
                     `taskfast fee retry {task} --discard-saved-voucher {other}` (same --config), \
                     then retry"
                ),
                Err(why) => format!(
                    "The server already holds that hash, but it could NOT be cleared from the \
                     saved vouchers ({why}), so the next run would submit it again. Fix that, \
                     then run `taskfast fee retry {task} --discard-saved-voucher {submitted}` \
                     (same --config) and retry"
                ),
            };
            (
                format!("The server refused fee transfer {submitted} for task {task}"),
                text,
            )
        } else if LANDED_CODES.contains(&code) {
            (
                format!("Fee transfer {submitted} for task {task} was sent and the server did not accept it yet"),
                format!(
                    "Do not pay again. Check `taskfast task get {task}` and transaction \
                     {submitted} before any retry; {}",
                    saved_clause(persist, submitted)
                ),
            )
        } else {
            (
                format!(
                    "The fee transfer {submitted} for task {task} was sent, but submitting it \
                     failed or its response was lost"
                ),
                match persist {
                    Persist::Saved => format!(
                        "The hash is saved in this state directory. Repeat the same invocation \
                         (same --config) to submit it again. If the transaction is confirmed not \
                         on chain and the server keeps refusing it, run `taskfast fee retry \
                         {task} --discard-saved-voucher {submitted}` (same --config), then retry"
                    ),
                    Persist::NotSaved(why) => format!(
                        "The hash is NOT saved ({why}). Repeat the original invocation adding \
                         `--submission-fee-voucher {submitted}`"
                    ),
                },
            )
        };
        CmdError::partial(
            error,
            Recovery {
                operation: "fee_transfer".to_string(),
                state: "voucher_submit_failed",
                signed_tx_hash: submitted.to_string(),
                draft_id: None,
                text,
                summary,
            },
        )
    }
}

fn saved_clause(persist: &Persist, submitted: &FeeVoucher) -> String {
    match persist {
        Persist::Saved => "the hash stays saved".to_string(),
        Persist::NotSaved(why) => format!(
            "the hash is NOT saved ({why}), so note {submitted} before you do anything else"
        ),
    }
}

pub(crate) fn hold_for_explicit(store: &StateStore) -> Result<Option<LockGuard>, CmdError> {
    let Ok(Some(dir)) = store.pin_existing() else {
        return Ok(None);
    };
    match run_lock(&dir) {
        Ok(guard) => Ok(Some(guard)),
        Err(e @ CmdError::Validation { .. }) => Err(e),
        Err(_) => Ok(None),
    }
}

pub(crate) fn finish_explicit<T>(
    store: &StateStore,
    task: Uuid,
    submitted: &FeeVoucher,
    post: &Result<T, CmdError>,
) {
    let clear = match post {
        Ok(_) => true,
        Err(CmdError::Validation { code, .. }) => code == SERVER_REFUSED_HASH,
        Err(_) => false,
    };
    if !clear {
        return;
    }
    let dir = match store.pin_existing() {
        Ok(Some(dir)) => dir,
        Ok(None) => return,
        Err(e) => {
            eprintln!("taskfast: warning: could not open the fee retry state directory: {e}");
            return;
        }
    };
    let journal = Journal { dir };
    match journal.read() {
        Ok(map) if !map.contains_key(&task.to_string()) => {}
        _ => journal.clear_or_warn(task, submitted),
    }
}

pub(crate) fn discard(
    store: &StateStore,
    task: Uuid,
    checked: &FeeVoucher,
    dry_run: bool,
) -> Result<Option<String>, CmdError> {
    let Some(dir) = store
        .pin_existing()
        .map_err(|e| state_err("fee retry state directory", e))?
    else {
        return Ok(None);
    };
    let key = task.to_string();
    let matches = |saved: &str| saved.parse::<FeeVoucher>().ok().as_ref() == Some(checked);
    let changed = |saved: &str| CmdError::Validation {
        code: "saved_voucher_changed".into(),
        message: format!(
            "the saved voucher for task {task} is {saved}, not the {checked} you checked; \
             nothing was discarded. Check {saved} on chain first"
        ),
    };
    if dry_run {
        let journal = Journal { dir };
        let map = journal.read().map_err(|e| journal_err(&journal.dir, e))?;
        return match map.get(&key) {
            Some(saved) if matches(saved) => Ok(Some(saved.clone())),
            Some(saved) => Err(changed(saved)),
            None => Ok(None),
        };
    }
    let _run_lock = run_lock(&dir)?;
    let journal = Journal { dir };
    let mut removed = None;
    let mut found = None;
    journal
        .update(None, |map| match map.get(&key) {
            Some(saved) if matches(saved) => {
                removed = map.remove(&key);
                true
            }
            Some(saved) => {
                found = Some(saved.clone());
                false
            }
            None => false,
        })
        .map_err(|e| journal_err(&journal.dir, e))?;
    match found {
        Some(saved) => Err(changed(&saved)),
        None => Ok(removed),
    }
}

pub(crate) fn peek(store: &StateStore, task: &Uuid) -> Option<String> {
    let dir = store.pin_existing().ok()??;
    Journal { dir }.read().ok()?.remove(&task.to_string())
}

pub(crate) fn record_raw(store: &StateStore, task: &Uuid, hash: &str) -> io::Result<()> {
    let Some(dir) = store.pin()? else {
        return Ok(());
    };
    Journal { dir }.update(None, |map| {
        map.insert(task.to_string(), hash.to_string());
        true
    })
}

pub(crate) fn clear_raw(store: &StateStore, task: &Uuid) -> io::Result<()> {
    let Some(dir) = store.pin_existing()? else {
        return Ok(());
    };
    Journal { dir }.update(None, |map| map.remove(&task.to_string()).is_some())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn voucher_equality_is_by_bytes_and_display_is_lowercase() {
        let upper: FeeVoucher = "0xABCD".parse().unwrap();
        let lower: FeeVoucher = "0xabcd".parse().unwrap();
        assert_eq!(upper, lower);
        assert_eq!(upper.to_string(), "0xabcd");
    }

    #[test]
    fn voucher_follows_the_spec_pattern() {
        for bad in ["", "0x", "abcd", "0xabc", "0xzz", "0x0xab"] {
            assert!(bad.parse::<FeeVoucher>().is_err(), "{bad}");
        }
        let raw = format!("0x02f8{}", "ab".repeat(120));
        assert_eq!(raw.parse::<FeeVoucher>().unwrap().to_string(), raw);
    }

    #[test]
    fn a_hash_converts_to_its_lowercase_hex() {
        let hash = B256::repeat_byte(0xAB);
        assert_eq!(
            FeeVoucher::from(hash).to_string(),
            format!("0x{}", "ab".repeat(32))
        );
    }

    fn store_in(dir: &std::path::Path) -> StateStore {
        StateStore::from_config_path(&dir.join("config.json"))
    }

    #[cfg(unix)]
    #[test]
    fn a_draft_entry_is_never_read_as_a_task_entry() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        std::fs::set_permissions(tmp.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let store = store_in(&tmp.path().join("state"));
        let id = Uuid::new_v4();
        let raw = Bytes::from_static(&[0xf8; 40]);
        save_draft(&store, id, &raw, None).expect("saved");

        let plan = begin_auto(&store, id, true).expect("a dry run plan");

        assert!(matches!(plan, AutoPlan::Fresh(None)));
    }

    fn fresh_lease(store: &StateStore, task: Uuid) -> Lease {
        match begin_auto(store, task, false) {
            Ok(AutoPlan::Fresh(Some(lease))) => lease,
            Ok(_) => panic!("expected a fresh lease"),
            Err(e) => panic!("{e}"),
        }
    }

    fn outcomes() -> Vec<(&'static str, Result<(), CmdError>)> {
        let validation = |code: &str| {
            Err(CmdError::Validation {
                code: code.into(),
                message: "server text".into(),
            })
        };
        vec![
            ("ok", Ok(())),
            ("hash_reused", validation("submission_fee_hash_reused")),
            ("retry_not_needed", validation("retry_not_needed")),
            (
                "fee_executed_unmatched",
                validation("fee_executed_unmatched"),
            ),
            ("retry_in_progress", validation("retry_in_progress")),
            ("503", Err(CmdError::Server("HTTP 503: server text".into()))),
            ("network", Err(CmdError::Network("server text".into()))),
        ]
    }

    fn voucher_of(byte: u8) -> FeeVoucher {
        format!("0x{}", format!("{byte:02x}").repeat(32))
            .parse()
            .unwrap()
    }

    #[test]
    fn a_lookup_is_judged_by_hash_and_explicit_block_fields() {
        let hash = voucher_of(0x11);
        let name = hash.to_string();
        let block = voucher_of(0x22).to_string();
        let pending = json!({ "hash": name, "blockNumber": null, "blockHash": null });
        let mined = json!({ "hash": name, "blockNumber": "0x1a2b3", "blockHash": block });
        assert!(matches!(judge_transaction(&hash, &pending), Ok(false)));
        assert!(matches!(judge_transaction(&hash, &mined), Ok(true)));
        let upper = json!({ "hash": name.to_uppercase().replace("0X", "0x"), "blockNumber": null, "blockHash": null });
        assert!(matches!(judge_transaction(&hash, &upper), Ok(false)));
        let unusable = [
            Value::Null,
            json!("0x11"),
            json!({ "hash": name }),
            json!({ "hash": name, "blockNumber": null }),
            json!({ "hash": name, "blockNumber": "0x1", "blockHash": null }),
            json!({ "hash": name, "blockNumber": 1, "blockHash": block }),
            json!({ "hash": name, "blockNumber": "0x1", "blockHash": "0xab" }),
            json!({ "hash": voucher_of(0x33).to_string(), "blockNumber": null, "blockHash": null }),
        ];
        for reply in unusable {
            assert!(
                matches!(judge_transaction(&hash, &reply), Err(Why::Unknown)),
                "{reply}"
            );
        }
    }

    #[test]
    fn a_receipt_is_judged_by_hash_and_status() {
        let hash = voucher_of(0x11);
        let name = hash.to_string();
        let receipt = |status: Value| json!({ "transactionHash": name, "status": status });
        assert!(judge_receipt(&hash, &receipt(json!("0x1"))).is_ok());
        assert!(matches!(
            judge_receipt(&hash, &receipt(json!("0x0"))),
            Err(Why::Reverted)
        ));
        for status in [json!("0x2"), json!(1), Value::Null] {
            assert!(matches!(
                judge_receipt(&hash, &receipt(status)),
                Err(Why::Unknown)
            ));
        }
        let other = json!({ "transactionHash": voucher_of(0x33).to_string(), "status": "0x1" });
        for reply in [Value::Null, json!({}), other] {
            assert!(matches!(judge_receipt(&hash, &reply), Err(Why::Unknown)));
        }
    }

    #[test]
    fn the_reconcile_matrix_holds_for_every_source_persist_and_outcome() {
        let voucher: FeeVoucher = format!("0x{}", "ab".repeat(32)).parse().unwrap();
        let hash = voucher.to_string();
        for reuse in [false, true] {
            for saved in [true, false] {
                for (name, outcome) in outcomes() {
                    let case = format!("reuse={reuse} saved={saved} {name}");
                    let dir = crate::state_store::private_tempdir();
                    let store = store_in(dir.path());
                    let task = Uuid::new_v4();
                    let mut lease = if reuse {
                        store.record_pending_fee_retry(&task, &hash).unwrap();
                        match begin_auto(&store, task, false).unwrap() {
                            AutoPlan::ReuseSaved { lease, .. } => lease,
                            _ => panic!("{case}: expected reuse"),
                        }
                    } else {
                        fresh_lease(&store, task)
                    };
                    let persist = if saved {
                        if !reuse {
                            assert!(matches!(lease.record(&voucher), Persist::Saved), "{case}");
                        }
                        Persist::Saved
                    } else {
                        Persist::NotSaved("disk full".into())
                    };
                    let source_code = outcome.as_ref().err().map(CmdError::code);
                    let after = lease.finish(&voucher, &persist, outcome);
                    let kept = store.get_pending_fee_retry(&task);

                    let Err(error) = after else {
                        assert_eq!(name, "ok", "{case}");
                        assert_eq!(kept, None, "{case}");
                        continue;
                    };
                    let recovery = error.recovery().expect(&case).clone();
                    assert_eq!(Some(error.code()), source_code, "{case}");
                    assert_eq!(recovery.state, "voucher_submit_failed", "{case}");
                    assert_eq!(recovery.signed_tx_hash, hash, "{case}");
                    let notice = recovery.notice();
                    assert!(notice.contains(&hash), "{case}: {notice}");
                    assert!(!notice.contains("server text"), "{case}: {notice}");
                    let entry_exists = saved || reuse;
                    match name {
                        "hash_reused" => {
                            assert_eq!(kept, None, "{case}");
                            assert!(notice.contains("fresh payment parameters"), "{case}");
                        }
                        "retry_not_needed" | "fee_executed_unmatched" => {
                            assert_eq!(kept.is_some(), entry_exists, "{case}");
                            assert!(notice.contains("Do not pay again"), "{case}: {notice}");
                            assert!(!notice.contains("taskfast fee retry"), "{case}: {notice}");
                        }
                        _ => {
                            assert_eq!(kept.is_some(), entry_exists, "{case}");
                            if saved {
                                assert!(notice.contains("is saved"), "{case}: {notice}");
                                assert!(!notice.contains("NOT saved"), "{case}: {notice}");
                                assert!(
                                    notice.contains("--discard-saved-voucher"),
                                    "{case}: {notice}"
                                );
                            } else {
                                assert!(notice.contains("NOT saved"), "{case}: {notice}");
                                assert!(
                                    notice.contains(&format!("--submission-fee-voucher {hash}")),
                                    "{case}: {notice}"
                                );
                                assert!(!notice.contains("is saved"), "{case}: {notice}");
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn a_failed_clear_after_hash_reused_does_not_promise_fresh_details() {
        let dir = crate::state_store::private_tempdir();
        let store = store_in(dir.path());
        let task = Uuid::new_v4();
        let voucher: FeeVoucher = format!("0x{}", "ab".repeat(32)).parse().unwrap();
        let mut lease = fresh_lease(&store, task);
        assert!(matches!(lease.record(&voucher), Persist::Saved));
        let journal = dir.path().join("fee_retries.json");
        std::fs::remove_file(&journal).unwrap();
        std::fs::create_dir(&journal).unwrap();

        let refused = Err::<(), _>(CmdError::Validation {
            code: "submission_fee_hash_reused".into(),
            message: "held elsewhere".into(),
        });
        let error = lease
            .finish(&voucher, &Persist::Saved, refused)
            .unwrap_err();
        let notice = error.recovery().unwrap().notice();
        assert!(notice.contains("could NOT be cleared"), "{notice}");
        assert!(
            notice.contains(&format!("--discard-saved-voucher {voucher}")),
            "{notice}"
        );
        assert!(!notice.contains("fresh payment parameters"), "{notice}");
        assert!(!notice.contains("was cleared"), "{notice}");
    }

    #[test]
    fn hash_reused_reports_a_different_saved_hash_as_kept_and_an_absent_one_as_absent() {
        let dir = crate::state_store::private_tempdir();
        let store = store_in(dir.path());
        let task = Uuid::new_v4();
        let a: FeeVoucher = format!("0x{}", "aa".repeat(32)).parse().unwrap();
        let b = format!("0x{}", "bb".repeat(32));
        let mut lease = fresh_lease(&store, task);
        assert!(matches!(lease.record(&a), Persist::Saved));
        store.record_pending_fee_retry(&task, &b).unwrap();

        let refused = || {
            Err::<(), _>(CmdError::Validation {
                code: "submission_fee_hash_reused".into(),
                message: "held elsewhere".into(),
            })
        };
        let error = lease.finish(&a, &Persist::Saved, refused()).unwrap_err();
        let notice = error.recovery().unwrap().notice();
        assert!(
            notice.contains(&format!("a different hash {b} is saved")),
            "{notice}"
        );
        assert!(notice.contains("was kept"), "{notice}");
        assert!(
            notice.contains(&format!("--discard-saved-voucher {b}")),
            "{notice}"
        );
        assert!(!notice.contains("was cleared"), "{notice}");
        assert_eq!(store.get_pending_fee_retry(&task), Some(b));

        store.clear_pending_fee_retry(&task).unwrap();
        let lease = fresh_lease(&store, task);
        let error = lease.finish(&a, &Persist::Saved, refused()).unwrap_err();
        let notice = error.recovery().unwrap().notice();
        assert!(
            notice.contains("no voucher is saved for this task"),
            "{notice}"
        );
        assert!(notice.contains("fresh payment parameters"), "{notice}");
    }

    #[test]
    fn signed_bytes_name_the_saved_hash_they_hash_to() {
        let raw: FeeVoucher = format!("0x02f8{}", "ab".repeat(100)).parse().unwrap();
        let hash = FeeVoucher::from(alloy_primitives::keccak256(&raw.0));
        let other: FeeVoucher = format!("0x{}", "cd".repeat(32)).parse().unwrap();
        assert!(raw.names(&hash));
        assert!(raw.names(&raw));
        assert!(hash.names(&hash));
        assert!(!raw.names(&other));
        assert!(!hash.names(&other));
    }

    #[test]
    fn a_hash_that_left_the_journal_is_not_reported_as_saved() {
        for replace_with in [None, Some(format!("0x{}", "bb".repeat(32)))] {
            let dir = crate::state_store::private_tempdir();
            let store = store_in(dir.path());
            let task = Uuid::new_v4();
            let a: FeeVoucher = format!("0x{}", "aa".repeat(32)).parse().unwrap();
            let mut lease = fresh_lease(&store, task);
            assert!(matches!(lease.record(&a), Persist::Saved));
            store.clear_pending_fee_retry(&task).unwrap();
            if let Some(other) = &replace_with {
                store.record_pending_fee_retry(&task, other).unwrap();
            }

            let failed = Err::<(), _>(CmdError::Server("HTTP 500".into()));
            let error = lease.finish(&a, &Persist::Saved, failed).unwrap_err();
            let notice = error.recovery().unwrap().notice();
            assert!(notice.contains("NOT saved"), "{notice}");
            assert!(
                notice.contains(&format!("--submission-fee-voucher {a}")),
                "{notice}"
            );
            assert!(!notice.contains("is saved"), "{notice}");
        }
    }

    #[test]
    fn success_keeps_a_different_saved_voucher() {
        let dir = crate::state_store::private_tempdir();
        let store = store_in(dir.path());
        let task = Uuid::new_v4();
        let a: FeeVoucher = format!("0x{}", "aa".repeat(32)).parse().unwrap();
        let b = format!("0x{}", "bb".repeat(32));
        store
            .record_pending_fee_retry(&task, &a.to_string())
            .unwrap();
        let AutoPlan::ReuseSaved { lease, .. } = begin_auto(&store, task, false).unwrap() else {
            panic!("expected reuse");
        };
        store.record_pending_fee_retry(&task, &b).unwrap();
        lease.finish(&a, &Persist::Saved, Ok(())).unwrap();
        assert_eq!(store.get_pending_fee_retry(&task), Some(b));
    }

    #[test]
    fn a_second_lease_on_the_state_directory_is_refused_for_any_task() {
        let dir = crate::state_store::private_tempdir();
        let store = store_in(dir.path());
        let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
        let first = fresh_lease(&store, a);
        for task in [a, b] {
            match begin_auto(&store, task, false) {
                Err(CmdError::Validation { code, .. }) => assert_eq!(code, "retry_in_progress"),
                Err(other) => panic!("{other:?}"),
                Ok(_) => panic!("a second run on the state directory must be refused"),
            }
        }
        drop(first);
        let _again = fresh_lease(&store, b);
    }

    #[test]
    fn a_dry_run_plan_creates_nothing() {
        let dir = crate::state_store::private_tempdir();
        let store = store_in(dir.path());
        assert!(matches!(
            begin_auto(&store, Uuid::new_v4(), true),
            Ok(AutoPlan::Fresh(None))
        ));
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn an_ephemeral_store_refuses_a_live_plan_and_previews_a_dry_one() {
        let store = StateStore::ephemeral();
        assert!(matches!(
            begin_auto(&store, Uuid::new_v4(), false),
            Err(CmdError::Usage(_))
        ));
        assert!(matches!(
            begin_auto(&store, Uuid::new_v4(), true),
            Ok(AutoPlan::Fresh(None))
        ));
    }
}
