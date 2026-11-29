// SPDX-License-Identifier: MIT
//! A process-wide note that the failing command already signed a transaction
//! whose outcome is unconfirmed, so the JSON error envelope can carry the signed
//! hash and a partial-failure marker next to the error code.

use std::sync::Mutex;

use serde::Serialize;

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct PartialFailure {
    pub state: &'static str,
    pub signed_tx_hash: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub draft_id: Option<String>,
}

static PARTIAL: Mutex<Option<PartialFailure>> = Mutex::new(None);

pub fn record(state: &'static str, signed_tx_hash: String) {
    if let Ok(mut slot) = PARTIAL.lock() {
        *slot = Some(PartialFailure {
            state,
            signed_tx_hash,
            draft_id: None,
        });
    }
}

pub fn set_draft_id(draft_id: &str) {
    if let Ok(mut slot) = PARTIAL.lock() {
        if let Some(partial) = slot.as_mut() {
            partial.draft_id = Some(draft_id.to_string());
        }
    }
}

pub fn take() -> Option<PartialFailure> {
    PARTIAL.lock().ok().and_then(|mut slot| slot.take())
}
