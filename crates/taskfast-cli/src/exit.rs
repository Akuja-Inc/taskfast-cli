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
//! | 8    | work handed in, on-chain review clock unconfirmed |
//! | 9    | task approved, payout approval not recorded |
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
    /// unconfirmed (`submitWork` failed, or its receipt was not observed). Check the
    /// original transaction before any retry: wait if it is pending, stop if it
    /// succeeded, and run `escrow submit-work` only once it did not take effect.
    HandedInClockNotStarted = 8,
    /// `task approve` succeeded on the server; the payout approval failed. Retry `escrow payout-approval`.
    ApprovedPayoutNotSigned = 9,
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

    #[test]
    fn exit_8_docs_say_unconfirmed_and_check_before_retrying() {
        assert!(EXIT_RS.contains("on-chain review clock unconfirmed"));
        assert!(EXIT_RS.contains("Check the"));
        assert!(EXIT_RS.contains("original transaction before any retry"));
        assert!(EXIT_RS.contains("wait if it is pending, stop if it"));
    }

    #[test]
    fn the_worker_guide_gives_the_check_then_report_rule_for_a_bond_receipt() {
        assert!(WORKER.contains(
            "if it is pending,
  wait; if it succeeded, report that same hash"
        ));
        assert!(WORKER.contains("Never run `bond post` again"));
        assert!(WORKER.contains("#raw-bond-flow-fallback"));
    }
}
