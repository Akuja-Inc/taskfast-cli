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
    /// `broadcast_unconfirmed`, `receipt_unobserved`, `confirmed_report_failed`,
    /// `voucher_submit_failed`, `open_not_sent` or `confirmed_finalize_failed`.
    pub state: &'static str,
    pub signed_tx_hash: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub draft_id: Option<String>,
    /// The fixed recovery instruction, appended to the underlying error's text.
    #[serde(skip)]
    pub text: String,
    /// A one-line, locally generated description of what failed. Only this and
    /// `text` (never the underlying error) reach stderr under `--quiet`.
    #[serde(skip)]
    pub summary: String,
}

/// A failure that carries its [`Recovery`] next to the underlying error, which
/// keeps its own code, exit code and retry delay.
#[derive(Debug)]
pub struct PartialError {
    pub source: crate::cmd::CmdError,
    pub recovery: Recovery,
}

impl Recovery {
    /// The locally generated stderr notice for `--quiet`.
    pub fn notice(&self) -> String {
        if self.text.is_empty() {
            self.summary.clone()
        } else {
            format!("{}. {}", self.summary, self.text)
        }
    }
}

impl PartialError {
    /// The underlying error's text followed by the recovery instruction.
    pub fn message(&self) -> String {
        if self.recovery.text.is_empty() {
            self.source.to_string()
        } else {
            format!("{}. {}", self.source, self.recovery.text)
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
