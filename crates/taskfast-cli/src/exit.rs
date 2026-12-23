// SPDX-License-Identifier: MIT
//! Deterministic exit-code taxonomy — stable contract for agent orchestrators.
//!
//! Orchestrators (systemd timers, CI runners, other agents) branch on exit
//! code alone: `0` = go, `4` = sleep and retry, `3`/`7` = fix config. Changing
//! a code is a breaking change, so the numeric values are pinned and the
//! mapping from [`crate::cmd::CmdError`] is exercised by tests.
//!
//! Mirrors the plan's taxonomy:
//!
//! | Code | Class                                       |
//! |------|---------------------------------------------|
//! | 0    | success                                     |
//! | 2    | usage / argument error (clap emits this)    |
//! | 3    | auth (401/403)                              |
//! | 4    | rate-limited (429)                          |
//! | 5    | wallet / chain / signing                    |
//! | 6    | server (5xx after retries) / network        |
//! | 7    | validation (422, 4xx other)                 |
//! | 8    | work handed in, on-chain review clock unconfirmed; check a named transaction before retrying |
//! | 9    | task approved, payout approval not recorded |
//! | 10   | task cancelled, refund not requested        |
//! | 11   | artifact upload did not complete; POST submit was never sent |
//! | 70   | unimplemented (transitional, scaffold-only) |

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExitCode {
    Success = 0,
    Usage = 2,
    Auth = 3,
    RateLimited = 4,
    Wallet = 5,
    Server = 6,
    Validation = 7,
    /// `task submit`/`remedy` succeeded on the server; the on-chain review clock is
    /// unconfirmed (`submitWork` failed, or its receipt was not observed). If
    /// `error.partial.signed_tx_hash` is present, or the fixed recovery notice under
    /// `--quiet` names a hash, check only that transaction: wait if it is pending,
    /// stop if it succeeded. Use no other hash, in particular not hashes in diagnostic text.
    /// After a known pre-broadcast failure, or once it did not take effect, fix the
    /// cause and retry only `escrow submit-work`.
    HandedInClockNotStarted = 8,
    /// `task approve` succeeded on the server; the payout approval failed. Retry `escrow payout-approval`.
    ApprovedPayoutNotSigned = 9,
    /// `task cancel` succeeded on the server; the poster wallet's `refund` request is not
    /// confirmed, so the escrow may still be held. Do not cancel again. If
    /// `error.partial.signed_tx_hash` is present a transaction was signed and its outcome is
    /// unknown: check only that transaction, wait if it is pending, stop if it succeeded.
    /// Otherwise fix the cause, honour `error.retry_after_seconds` if present, and retry
    /// `escrow refund`.
    CancelledRefundNotRequested = 10,
    /// `task submit`/`remedy` stopped because an artifact upload (initiate, R2 PUT, complete,
    /// or the local multipart fallback) failed with a server or network error before POST
    /// submit or remedy was sent. Nothing was submitted, so running the same command again is
    /// safe. This code is returned only in that case: upload failures with 429, decode, auth
    /// or validation errors keep their own codes.
    UploadNotCompleted = 11,
    Unimplemented = 70,
}

impl From<ExitCode> for std::process::ExitCode {
    fn from(code: ExitCode) -> Self {
        std::process::ExitCode::from(code as u8)
    }
}

impl ExitCode {
    pub fn as_u8(self) -> u8 {
        self as u8
    }
}

#[cfg(test)]
mod check_then_retry_tests {
    const EXIT_RS: &str = include_str!("exit.rs");
    const WORKER: &str = include_str!("../skills/taskfast-agent/reference/WORKER.md");
    const TROUBLESHOOTING: &str =
        include_str!("../skills/taskfast-agent/reference/TROUBLESHOOTING.md");
    const BOOT: &str = include_str!("../skills/taskfast-agent/reference/BOOT.md");

    fn rustdoc() -> String {
        EXIT_RS
            .lines()
            .map(str::trim_start)
            .filter_map(|l| l.strip_prefix("///").or_else(|| l.strip_prefix("//!")))
            .map(str::trim)
            .collect::<Vec<_>>()
            .join(" ")
    }

    #[test]
    fn exit_8_docs_say_unconfirmed_and_check_before_retrying() {
        let docs = rustdoc();
        assert!(docs.contains("on-chain review clock unconfirmed"));
        assert!(docs.contains("If `error.partial.signed_tx_hash` is present"));
        assert!(docs.contains("wait if it is pending, stop if it succeeded"));
        assert!(docs.contains("After a known pre-broadcast failure"));
        assert!(docs.contains("retry only `escrow submit-work`"));
    }

    #[test]
    fn the_worker_guide_gives_the_check_then_report_rule_for_a_bond_receipt() {
        let guide = WORKER.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(guide.contains("if it is pending, wait; if it succeeded, report that same hash"));
        assert!(guide.contains("Do not run `bond post` again while the outcome is unknown or the transaction succeeded"));
        assert!(guide.contains("If it is confirmed reverted, fix the cause or escalate"));
        assert!(guide.contains("Never report its hash"));
        assert!(guide.contains("check the stake quote before reporting again"));
        assert!(guide.contains("#report-only-bond-recovery"));
        assert!(
            guide.contains("only if no earlier `bond post` attempt for this task is unresolved")
        );
    }

    #[test]
    fn exit_8_docs_name_only_the_partial_hash_never_diagnostic_prose() {
        let docs = rustdoc();
        assert!(docs.contains("error.partial.signed_tx_hash"), "{docs}");
        assert!(docs.contains("not hashes in diagnostic text"), "{docs}");
    }

    #[test]
    fn the_draft_recovery_row_splits_by_partial_state() {
        let row = TROUBLESHOOTING
            .lines()
            .find(|l| l.contains("`taskfast post` (draft submit)"))
            .expect("draft submit row");
        for needle in [
            "broadcast_unconfirmed",
            "check the original transfer",
            "voucher_submit_failed",
            "same draft",
            "escalate with the draft id and the hash",
            "taskfast fee submit-draft",
        ] {
            assert!(row.contains(needle), "{needle}: {row}");
        }
    }

    #[test]
    fn the_boot_retry_rows_say_check_the_signed_hash_first() {
        for needle in [
            "`taskfast task approve` / `dispute` / `cancel`",
            "| `taskfast escrow refund` |",
        ] {
            let row = BOOT
                .lines()
                .find(|l| l.contains(needle))
                .unwrap_or_else(|| panic!("row {needle}"));
            assert!(
                row.contains("error.partial.signed_tx_hash"),
                "{needle}: {row}"
            );
            assert!(
                row.contains("check that transaction first"),
                "{needle}: {row}"
            );
        }
        let refund_row = BOOT
            .lines()
            .find(|l| l.contains("| `taskfast escrow refund` |"))
            .expect("refund row");
        let check_first = refund_row
            .split('|')
            .nth(3)
            .expect("check-first cell")
            .trim();
        assert_eq!(
            check_first, "Yes, when a signed hash is present",
            "{refund_row}"
        );
    }
}
