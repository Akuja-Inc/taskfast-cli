// SPDX-License-Identifier: MIT
use std::path::Path;

use taskfast_client::Error as ClientError;

use super::unset_hint;
use crate::cmd::CmdError;
use crate::state_store::{endpoint_binding, FoundKey, KeyAttempt};

pub(super) struct MintError {
    pub(super) err: CmdError,
    uncertain: bool,
}

impl From<CmdError> for MintError {
    fn from(err: CmdError) -> Self {
        Self {
            err,
            uncertain: false,
        }
    }
}

impl MintError {
    pub(super) fn from_client(e: ClientError) -> Self {
        let uncertain = match &e {
            ClientError::Network(n) => !n.is_connect() && !n.is_builder(),
            ClientError::Decode(_) => true,
            _ => false,
        };
        Self {
            err: CmdError::from(e),
            uncertain,
        }
    }

    pub(super) fn no_key(message: &str) -> Self {
        Self {
            err: CmdError::Server(message.into()),
            uncertain: true,
        }
    }
}

pub(super) fn settle(
    attempt: Option<KeyAttempt>,
    base_url: &str,
    config: &Path,
    mint: &str,
    failure: MintError,
) -> CmdError {
    let MintError { err, uncertain } = failure;
    let Some(attempt) = attempt.filter(|_| uncertain) else {
        return err;
    };
    let said = "the server may have created an agent, but no key was received";
    match attempt.mark_uncertain(endpoint_binding(base_url), mint.into()) {
        Ok(Some(at)) => err.with_note(&format!(
            "{said}; the record {at} is kept, and `taskfast init` will not mint again for this config until you check your agents and retire it with {}",
            unset_hint(config)
        )),
        Ok(None) => err.with_note(said),
        Err(e) => err.with_note(&format!("{said}; {e}")),
    }
}

pub(crate) fn refusal(found: &[FoundKey], config: &Path) -> Option<CmdError> {
    let paths: Vec<&str> = found
        .iter()
        .filter(|f| f.uncertain)
        .map(|f| f.path.as_str())
        .collect();
    (!paths.is_empty()).then(|| {
        CmdError::Usage(format!(
            "an earlier `init` for this config sent a mint request and got no usable answer, so the server may have created an agent whose key was never received; check your agents, then retire the record ({}) with {} and run `taskfast init` again",
            paths.join(", "),
            unset_hint(config)
        ))
    })
}
