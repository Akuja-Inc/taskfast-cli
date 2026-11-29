// SPDX-License-Identifier: MIT
//! Recovery facts for a command that already signed a transaction whose
//! outcome is unconfirmed. They ride on the failing result itself
//! ([`crate::cmd::CmdError::Partial`]) and one renderer shows them in the JSON
//! error envelope (`error.partial`) and, under `--quiet`, on stderr.

use serde::Serialize;

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Recovery {
    /// What was signed: `token_approval`, `bond_post`, `fee_transfer`,
    /// `submit_work`, or a slug of the action for other sends.
    pub operation: String,
    /// `broadcast_unconfirmed`, `receipt_unobserved`, `confirmed_report_failed`
    /// or `voucher_submit_failed`.
    pub state: &'static str,
    pub signed_tx_hash: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub draft_id: Option<String>,
    /// The fixed text for stderr under `--quiet`.
    #[serde(skip)]
    pub text: String,
}

/// A failure that carries its [`Recovery`] next to the underlying error, which
/// keeps its own code, exit code and retry delay.
#[derive(Debug)]
pub struct PartialError {
    pub source: crate::cmd::CmdError,
    pub recovery: Recovery,
}

impl PartialError {
    /// The underlying error's text, plus the recovery instruction when that
    /// text does not already contain it (a rate-limit error carries no prose).
    pub fn message(&self) -> String {
        let source = self.source.to_string();
        if source.contains(&self.recovery.text) {
            source
        } else {
            format!("{source}. {}", self.recovery.text)
        }
    }
}

/// Slug of a send's action name, for [`Recovery::operation`].
pub fn operation_slug(action: &str) -> String {
    match action {
        "" => "transaction".to_string(),
        "approve" => "token_approval".to_string(),
        "TaskBond.post" => "bond_post".to_string(),
        other => other
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() {
                    c.to_ascii_lowercase()
                } else {
                    '_'
                }
            })
            .collect(),
    }
}
