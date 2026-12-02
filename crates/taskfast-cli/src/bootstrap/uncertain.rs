// SPDX-License-Identifier: MIT
use std::path::Path;

use super::run::unset_hint;
use crate::bootstrap::MintError;
use crate::cmd::CmdError;
use crate::state_store::{endpoint_binding, FoundKey, KeyAttempt};

const RETRY: &str =
    "a retry may mint a second agent, so check your agents before you run `taskfast init` again";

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
        Ok(None) => err.with_note(&format!("{said}; {RETRY}")),
        Err(e) => err.with_note(&format!("{said}; {e}; {RETRY}")),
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
