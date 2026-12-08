// SPDX-License-Identifier: MIT
//! On-chain ABI bindings for the headless poster path (`taskfast escrow sign`).
//!
//! Mirrors the JS wagmi bindings in `assets/js/escrow_sign.js` on the platform
//! side. The two must stay byte-compatible: the Rust CLI pre-computes an
//! `escrowId` that Solidity's `TaskEscrow.computeEscrowId` re-derives post
//! transfer — any drift and the signature the poster pre-signed becomes
//! unusable.
//!
//! # Fee-on-transfer caveat
//!
//! `TaskEscrow.open` computes its on-chain `escrowId` using `actualDeposit`
//! (the post-transfer balance delta, not the supplied `deposit`). For a
//! standard ERC-20 the two are equal, so the prediction matches. A
//! fee-on-transfer token would diverge — callers rely on the platform's
//! `allowedTokens` allowlist (fee-on-transfer excluded) to keep this safe.
//!
//! # Why a separate module (not folded into `signing.rs`)
//!
//! `signing.rs` is the EIP-712 typed-data surface (hash + sign primitives).
//! These bindings are non-712: plain ABI `sol!` contract definitions used to
//! encode calldata for `approve`/`open`. Keeping them separate keeps the
//! signing module's scope tight and avoids pulling ERC-20 view calls into a
//! crate section that shouldn't care about them.

use alloy_primitives::{keccak256, Address, B256, U256};
#[cfg(test)]
use alloy_sol_types::SolCall;
use alloy_sol_types::{sol, SolValue};

sol! {
    /// TaskEscrow contract surface used by the poster flow. Only the mutating
    /// functions needed for `open` / `openWithMemo` are bound — full surface
    /// lives in the platform's Solidity source.
    #[allow(missing_docs)]
    contract TaskEscrow {
        function open(
            address token,
            uint256 deposit,
            address worker,
            uint256 platformFeeAmount,
            address platform,
            address arbitrator,
            bytes32 salt
        ) external returns (bytes32);

        function openWithMemo(
            address token,
            uint256 deposit,
            address worker,
            uint256 platformFeeAmount,
            address platform,
            address arbitrator,
            bytes32 salt,
            bytes32 memoHash
        ) external returns (bytes32);
    }

    /// Minimal ERC-20 surface needed to pre-flight the escrow deposit. Only
    /// `approve`, `allowance`, and `balanceOf` are bound; `transfer` is
    /// handled through the existing ERC-20 transfer helper in `tempo_rpc`.
    #[allow(missing_docs)]
    contract IERC20 {
        function approve(address spender, uint256 amount) external returns (bool);
        function allowance(address owner, address spender) external view returns (uint256);
        function balanceOf(address account) external view returns (uint256);
    }

    /// TaskBond contract surface used by the auction-task operator bond flow
    /// (`taskfast bond post`, gh#95). Only `post` is bound. The server verifies
    /// the resulting `BondPosted` event by matching contract/token/`taskRef`/
    /// amount — it does *not* pin `salt`, so any salt is accepted.
    #[allow(missing_docs)]
    contract TaskBond {
        function post(
            address token,
            uint256 amount,
            bytes32 taskRef,
            bytes32 salt
        ) external;
    }
}

/// Private so no new public enum appears next to `TaskEscrowCalls`
/// (cargo-semver-checks `enum_variant_added`); only the helper below is public.
mod dispute_abi {
    alloy_sol_types::sol! {
        function dispute(bytes32 escrowId) external;
    }
}

/// Calldata for `ArbitratedEscrow.dispute(escrowId)` (poster- or worker-signed
/// dispute of a held escrow). The caller sends it from its own wallet.
pub fn dispute_calldata(escrow_id: B256) -> Vec<u8> {
    alloy_sol_types::SolCall::abi_encode(&dispute_abi::disputeCall {
        escrowId: escrow_id,
    })
}

/// Private for the same reason as `dispute_abi`. `state` is bound as `uint8`
/// (ABI-identical to the contract's `EscrowState` enum) so no public enum appears.
mod timeout_abi {
    alloy_sol_types::sol! {
        struct Escrow {
            address poster;
            address worker;
            address platform;
            address arbitrator;
            address token;
            uint256 deposit;
            uint256 platformFeeAmount;
            uint8 state;
        }
        function timeoutResolveDispute(bytes32 escrowId) external;
        function getEscrow(bytes32 escrowId) external view returns (Escrow memory);
        function disputedAt(bytes32 escrowId) external view returns (uint256);
        function DISPUTE_TIMEOUT() external view returns (uint256);
        function refund(bytes32 escrowId) external;
        function executeRefund(bytes32 escrowId) external;
        function refundRequestedAt(bytes32 escrowId) external view returns (uint256);
    }
}

/// `EscrowState::Disputed` in `ArbitratedEscrow.sol`.
pub const ESCROW_STATE_DISPUTED: u8 = 5;

/// Private for the same reason as `dispute_abi`: the review-clock functions and
/// `openWithReview` must not become variants of the public `TaskEscrowCalls`.
mod review_abi {
    alloy_sol_types::sol! {
        function submitWork(bytes32 escrowId) external;
        function reviewWindowOf(bytes32 escrowId) external view returns (uint256);
        function submittedAtOf(bytes32 escrowId) external view returns (uint256);
        function openWithReview(
            address token,
            uint256 deposit,
            address worker,
            uint256 platformFeeAmount,
            address platform,
            address arbitrator,
            bytes32 salt,
            uint256 reviewWindow,
            bytes32 memoHash
        ) external returns (bytes32);
    }
}

/// `EscrowState::Open` in `ArbitratedEscrow.sol`.
pub const ESCROW_STATE_OPEN: u8 = 1;

/// `EscrowState::PendingRefund` in `ArbitratedEscrow.sol`.
pub const ESCROW_STATE_PENDING_REFUND: u8 = 2;

/// `EscrowState::Refunded` in `ArbitratedEscrow.sol`.
pub const ESCROW_STATE_REFUNDED: u8 = 4;

/// Names of the on-chain `EscrowState` values, for refusal messages.
pub const ESCROW_STATE_LEGEND: &str =
    "Open=1, PendingRefund=2, Completed=3, Refunded=4, Disputed=5";

/// Calldata for `ArbitratedEscrow.submitWork(escrowId)` (worker starts the review clock).
pub fn submit_work_calldata(escrow_id: B256) -> Vec<u8> {
    alloy_sol_types::SolCall::abi_encode(&review_abi::submitWorkCall {
        escrowId: escrow_id,
    })
}

/// Calldata for the view `reviewWindowOf(escrowId)`; decode with [`decode_u256`].
pub fn review_window_of_calldata(escrow_id: B256) -> Vec<u8> {
    alloy_sol_types::SolCall::abi_encode(&review_abi::reviewWindowOfCall {
        escrowId: escrow_id,
    })
}

/// Calldata for the view `submittedAtOf(escrowId)`; decode with [`decode_u256`].
pub fn submitted_at_of_calldata(escrow_id: B256) -> Vec<u8> {
    alloy_sol_types::SolCall::abi_encode(&review_abi::submittedAtOfCall {
        escrowId: escrow_id,
    })
}

/// Open calldata for the escrow described by `p`: `openWithReview` when a review
/// window is issued (memo word is `bytes32(0)` when there is no memo, as in the
/// browser), else `openWithMemo` / `open`. `p.poster` is `msg.sender` on chain
/// and is not part of the calldata; taking the same [`EscrowIdParams`] as
/// [`compute_escrow_id`] keeps the predicted id and the `open` arguments in step.
pub fn open_calldata(
    p: &EscrowIdParams,
    memo: Option<B256>,
    review_window: Option<U256>,
) -> Vec<u8> {
    use alloy_sol_types::SolCall;
    if let Some(window) = review_window {
        return review_abi::openWithReviewCall {
            token: p.token,
            deposit: p.deposit,
            worker: p.worker,
            platformFeeAmount: p.platform_fee_amount,
            platform: p.platform,
            arbitrator: p.arbitrator,
            salt: p.salt,
            reviewWindow: window,
            memoHash: memo.unwrap_or_default(),
        }
        .abi_encode();
    }
    match memo {
        Some(memo_hash) => TaskEscrow::openWithMemoCall {
            token: p.token,
            deposit: p.deposit,
            worker: p.worker,
            platformFeeAmount: p.platform_fee_amount,
            platform: p.platform,
            arbitrator: p.arbitrator,
            salt: p.salt,
            memoHash: memo_hash,
        }
        .abi_encode(),
        None => TaskEscrow::openCall {
            token: p.token,
            deposit: p.deposit,
            worker: p.worker,
            platformFeeAmount: p.platform_fee_amount,
            platform: p.platform,
            arbitrator: p.arbitrator,
            salt: p.salt,
        }
        .abi_encode(),
    }
}

/// Calldata for `ArbitratedEscrow.timeoutResolveDispute(escrowId)`. Anyone may
/// send it once `disputedAt + DISPUTE_TIMEOUT` has passed on a `Disputed` escrow.
pub fn timeout_resolve_calldata(escrow_id: B256) -> Vec<u8> {
    alloy_sol_types::SolCall::abi_encode(&timeout_abi::timeoutResolveDisputeCall {
        escrowId: escrow_id,
    })
}

/// Calldata for the view `getEscrow(escrowId)`; decode with [`decode_escrow_state`].
pub fn get_escrow_calldata(escrow_id: B256) -> Vec<u8> {
    alloy_sol_types::SolCall::abi_encode(&timeout_abi::getEscrowCall {
        escrowId: escrow_id,
    })
}

/// Calldata for the view `disputedAt(escrowId)`; decode with [`decode_u256`].
pub fn disputed_at_calldata(escrow_id: B256) -> Vec<u8> {
    alloy_sol_types::SolCall::abi_encode(&timeout_abi::disputedAtCall {
        escrowId: escrow_id,
    })
}

/// Calldata for the view `DISPUTE_TIMEOUT()`; decode with [`decode_u256`].
pub fn dispute_timeout_calldata() -> Vec<u8> {
    alloy_sol_types::SolCall::abi_encode(&timeout_abi::DISPUTE_TIMEOUTCall {})
}

/// Calldata for `ArbitratedEscrow.refund(escrowId)` (poster requests the refund).
pub fn refund_calldata(escrow_id: B256) -> Vec<u8> {
    alloy_sol_types::SolCall::abi_encode(&timeout_abi::refundCall {
        escrowId: escrow_id,
    })
}

/// Calldata for `ArbitratedEscrow.executeRefund(escrowId)` (any address, after the delay).
pub fn execute_refund_calldata(escrow_id: B256) -> Vec<u8> {
    alloy_sol_types::SolCall::abi_encode(&timeout_abi::executeRefundCall {
        escrowId: escrow_id,
    })
}

/// Calldata for the view `refundRequestedAt(escrowId)`; decode with [`decode_u256`].
pub fn refund_requested_at_calldata(escrow_id: B256) -> Vec<u8> {
    alloy_sol_types::SolCall::abi_encode(&timeout_abi::refundRequestedAtCall {
        escrowId: escrow_id,
    })
}

/// Decode the `poster` address out of a `getEscrow` return.
pub fn decode_escrow_poster(data: &[u8]) -> Result<Address, String> {
    let e = <timeout_abi::Escrow as alloy_sol_types::SolType>::abi_decode(data)
        .map_err(|e| format!("not an Escrow struct: {e}"))?;
    Ok(e.poster)
}

/// Decode a single `uint256` return (`disputedAt`, `DISPUTE_TIMEOUT`).
pub fn decode_u256(data: &[u8]) -> Result<U256, String> {
    <alloy_sol_types::sol_data::Uint<256> as alloy_sol_types::SolType>::abi_decode(data)
        .map_err(|e| format!("not a uint256: {e}"))
}

/// Decode the raw `EscrowState` byte (0 None … 5 Disputed) out of a `getEscrow` return.
pub fn decode_escrow_state(data: &[u8]) -> Result<u8, String> {
    let e = <timeout_abi::Escrow as alloy_sol_types::SolType>::abi_decode(data)
        .map_err(|e| format!("not an Escrow struct: {e}"))?;
    Ok(e.state)
}

/// Decode the `worker` address out of a `getEscrow` return.
pub fn decode_escrow_worker(data: &[u8]) -> Result<Address, String> {
    let e = <timeout_abi::Escrow as alloy_sol_types::SolType>::abi_decode(data)
        .map_err(|e| format!("not an Escrow struct: {e}"))?;
    Ok(e.worker)
}

/// Parse a server-issued escrow contract address. The zero address is never a
/// real escrow, so it is refused here for every caller.
pub fn parse_escrow_contract(field: &str, raw: &str) -> Result<Address, String> {
    let contract: Address = raw
        .parse()
        .map_err(|e| format!("server {field} `{raw}` not a valid EVM address: {e}"))?;
    if contract == Address::ZERO {
        return Err(format!(
            "server returned the zero address as {field}; refusing to proceed"
        ));
    }
    Ok(contract)
}

/// Parse a server-issued `bytes32` escrow id (0x-prefixed hex).
pub fn parse_escrow_id(raw: &str) -> Result<B256, String> {
    raw.parse()
        .map_err(|e| format!("server escrow_id `{raw}` not a 0x-prefixed 32-byte hex: {e}"))
}

/// Derive the `bytes32 taskRef` that `TaskBond.post` binds for a given task.
///
/// The server verifier expects `taskRef` = 16 zero bytes concatenated with the
/// task UUID's 16 raw bytes (gh#95). Kept next to [`compute_escrow_id`] because
/// it is the same class of "must byte-match the on-chain/server derivation"
/// helper: drift here silently posts a bond the verifier will never accept.
pub fn compute_task_ref(task_id: uuid::Uuid) -> B256 {
    let mut bytes = [0u8; 32];
    bytes[16..].copy_from_slice(task_id.as_bytes());
    B256::from(bytes)
}

/// Inputs to [`compute_escrow_id`] — one named field per preimage element.
///
/// Five fields are `Address` (`poster`, `worker`, `token`, `platform`,
/// `arbitrator`). A positional argument list would let a caller silently
/// transpose two of them and pre-sign a `DistributionApproval` against the
/// wrong escrow id; named fields make the call site self-checking.
pub struct EscrowIdParams {
    /// Task poster funding the escrow.
    pub poster: Address,
    /// Worker who will be paid out.
    pub worker: Address,
    /// ERC-20 deposit token.
    pub token: Address,
    /// Deposit amount (pre fee-on-transfer; see module-level caveat).
    pub deposit: U256,
    /// Platform fee taken from the deposit.
    pub platform_fee_amount: U256,
    /// Platform wallet receiving the fee.
    pub platform: Address,
    /// Pool arbitrator bound to the escrow (v2; must be non-zero on-chain).
    pub arbitrator: Address,
    /// Random 32-byte salt.
    pub salt: B256,
}

/// Predict the `escrowId` that `ArbitratedEscrow.open` will assign to a new escrow.
///
/// Computed as `keccak256(abi.encode(poster, worker, token, deposit, fee,
/// platform, arbitrator, salt))` — must byte-match the contract's derivation in
/// `ArbitratedEscrow.computeEscrowId` (`contracts/src/ArbitratedEscrow.sol`).
/// The `arbitrator` is part of the preimage in canonical v2, so omitting it
/// yields the wrong id (and a no-arbitrator `open` reverts on the v2 contract).
/// Exposed so callers can pre-sign the EIP-712 `DistributionApproval` *before*
/// broadcasting the `open` tx.
pub fn compute_escrow_id(p: &EscrowIdParams) -> B256 {
    let encoded = (
        p.poster,
        p.worker,
        p.token,
        p.deposit,
        p.platform_fee_amount,
        p.platform,
        p.arbitrator,
        p.salt,
    )
        .abi_encode();
    keccak256(encoded)
}

/// Private for the same reason as `dispute_abi`: the `v4` open and the funding-key
/// view must not become variants of the public `TaskEscrowCalls`.
mod v4_abi {
    alloy_sol_types::sol! {
        function openWithReview(
            address token,
            uint256 deposit,
            address worker,
            uint256 platformFeeAmount,
            address platform,
            address arbitrator,
            bytes32 taskRef,
            uint256 revision,
            uint256 openDeadline,
            uint256 reviewWindow,
            bytes32 memoHash
        ) external returns (bytes32);
        function obligationEscrow(address poster, bytes32 taskRef) external view returns (bytes32);
    }
}

/// Inputs to [`compute_escrow_id_v4`]: one named field per preimage element, in
/// the contract's order. The `v4` id has no salt.
pub struct EscrowIdV4Params {
    /// Chain the escrow contract lives on.
    pub chain_id: u64,
    /// The escrow contract (`address(this)` in the preimage).
    pub contract: Address,
    /// Task poster; the wallet that sends `open`.
    pub poster: Address,
    /// 32-byte task reference served by the server.
    pub task_ref: B256,
    /// Escrow revision served by the server.
    pub revision: u64,
    /// Worker who will be paid out.
    pub worker: Address,
    /// ERC-20 deposit token.
    pub token: Address,
    /// Deposit amount.
    pub deposit: U256,
    /// Platform fee taken from the deposit.
    pub platform_fee_amount: U256,
    /// Platform wallet receiving the fee.
    pub platform: Address,
    /// Pool arbitrator bound to the escrow.
    pub arbitrator: Address,
    /// Review window in seconds.
    pub review_window: U256,
}

/// `keccak256(abi.encode(chainId, contract, poster, taskRef, revision, worker,
/// token, deposit, platformFeeAmount, platform, arbitrator, reviewWindow))`, the
/// `v4` `computeEscrowId`. Pinned by the shared `escrow-id-vectors.json`.
pub fn compute_escrow_id_v4(p: &EscrowIdV4Params) -> B256 {
    keccak256(
        (
            U256::from(p.chain_id),
            p.contract,
            p.poster,
            p.task_ref,
            U256::from(p.revision),
            p.worker,
            p.token,
            p.deposit,
            p.platform_fee_amount,
            p.platform,
            p.arbitrator,
            p.review_window,
        )
            .abi_encode(),
    )
}

/// Calldata for the `v4` `openWithReview`. `memo` is `bytes32(0)` when absent.
pub fn open_calldata_v4(p: &EscrowIdV4Params, open_deadline: u64, memo: Option<B256>) -> Vec<u8> {
    use alloy_sol_types::SolCall;
    v4_abi::openWithReviewCall {
        token: p.token,
        deposit: p.deposit,
        worker: p.worker,
        platformFeeAmount: p.platform_fee_amount,
        platform: p.platform,
        arbitrator: p.arbitrator,
        taskRef: p.task_ref,
        revision: U256::from(p.revision),
        openDeadline: U256::from(open_deadline),
        reviewWindow: p.review_window,
        memoHash: memo.unwrap_or_default(),
    }
    .abi_encode()
}

/// Calldata for the view `obligationEscrow(poster, taskRef)`; decode with [`decode_b256`].
pub fn obligation_escrow_calldata(poster: Address, task_ref: B256) -> Vec<u8> {
    alloy_sol_types::SolCall::abi_encode(&v4_abi::obligationEscrowCall {
        poster,
        taskRef: task_ref,
    })
}

mod bond_v4_abi {
    alloy_sol_types::sol! {
        function post(address token, uint256 amount, bytes32 taskRef) external returns (bytes32);
        function getBond(bytes32 bondId) external view returns (address operator, address token, uint256 amount, bytes32 taskRef, uint8 state);
        error BondNotFound();
    }
}

pub fn compute_bond_id_v4(
    chain_id: u64,
    contract: Address,
    operator: Address,
    task_ref: B256,
) -> B256 {
    keccak256((U256::from(chain_id), contract, operator, task_ref).abi_encode())
}

pub fn post_calldata_v4(token: Address, amount: U256, task_ref: B256) -> Vec<u8> {
    alloy_sol_types::SolCall::abi_encode(&bond_v4_abi::postCall {
        token,
        amount,
        taskRef: task_ref,
    })
}

pub fn get_bond_calldata(bond_id: B256) -> Vec<u8> {
    alloy_sol_types::SolCall::abi_encode(&bond_v4_abi::getBondCall { bondId: bond_id })
}

pub fn is_bond_not_found(revert: &[u8]) -> bool {
    use alloy_sol_types::SolError;
    revert == bond_v4_abi::BondNotFound::SELECTOR
}

pub struct BondV4 {
    pub token: Address,
    pub amount: U256,
    pub state: u8,
}

pub fn decode_bond_v4(data: &[u8]) -> Result<BondV4, String> {
    use alloy_sol_types::SolCall;
    bond_v4_abi::getBondCall::abi_decode_returns_validate(data)
        .map(|b| BondV4 {
            token: b.token,
            amount: b.amount,
            state: b.state,
        })
        .map_err(|e| format!("not a TaskBond.getBond return: {e}"))
}

pub fn decode_bond_state(data: &[u8]) -> Result<u8, String> {
    decode_bond_v4(data).map(|b| b.state)
}

/// Decode a single `bytes32` return word.
pub fn decode_b256(data: &[u8]) -> Result<B256, String> {
    <B256 as alloy_sol_types::SolValue>::abi_decode(data).map_err(|e| format!("not a bytes32: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Known-answer test pinning the `escrowId` preimage byte-layout.
    ///
    /// The expected digest is a frozen constant, NOT re-derived in-test — any
    /// change to the field order / types / count inside [`compute_escrow_id`]
    /// (e.g. moving `arbitrator`) flips it and fails CI. Regenerate ONLY from
    /// the canonical contract/JS derivation (`ArbitratedEscrow.computeEscrowId`
    /// / `assets/js/escrow_sign.js`) when the on-chain preimage intentionally
    /// changes; pasting fresh Rust output back in would silently re-tautologize
    /// the test and lose the cross-impl guarantee.
    #[test]
    fn compute_escrow_id_matches_known_vector() {
        let mut salt_bytes = [0u8; 32];
        salt_bytes[31] = 0x42;
        let params = EscrowIdParams {
            poster: "0x0000000000000000000000000000000000000001"
                .parse()
                .unwrap(),
            worker: "0x0000000000000000000000000000000000000002"
                .parse()
                .unwrap(),
            token: "0x0000000000000000000000000000000000000003"
                .parse()
                .unwrap(),
            deposit: U256::from(1_000_000_000u64),
            platform_fee_amount: U256::from(50_000_000u64),
            platform: "0x0000000000000000000000000000000000000004"
                .parse()
                .unwrap(),
            arbitrator: "0x0000000000000000000000000000000000000005"
                .parse()
                .unwrap(),
            salt: B256::from(salt_bytes),
        };

        // Frozen digest for the 8-field preimage in canonical order
        // (poster, worker, token, deposit, fee, platform, arbitrator, salt).
        let expected: B256 = "0x1fada0b25ef1b0a435fd6b8ef78d4a068b13e77c95bb29635397ab0106835363"
            .parse()
            .expect("pinned escrow-id vector");
        assert_eq!(compute_escrow_id(&params), expected);
    }

    #[test]
    fn compute_escrow_id_is_salt_sensitive() {
        let base = |salt: B256| EscrowIdParams {
            poster: Address::ZERO,
            worker: Address::ZERO,
            token: Address::ZERO,
            deposit: U256::from(1u64),
            platform_fee_amount: U256::from(0u64),
            platform: Address::ZERO,
            arbitrator: Address::ZERO,
            salt,
        };

        let mut salt_a = [0u8; 32];
        salt_a[31] = 0x01;
        let mut salt_b = [0u8; 32];
        salt_b[31] = 0x02;

        let a = compute_escrow_id(&base(B256::from(salt_a)));
        let b = compute_escrow_id(&base(B256::from(salt_b)));
        assert_ne!(a, b, "distinct salts must produce distinct escrow ids");
    }

    #[test]
    fn approve_calldata_has_expected_selector() {
        // ERC-20 `approve(address,uint256)` selector is 0x095ea7b3.
        let call = IERC20::approveCall {
            spender: Address::ZERO,
            amount: U256::from(1u64),
        };
        let data = call.abi_encode();
        assert_eq!(&data[0..4], &[0x09, 0x5e, 0xa7, 0xb3]);
    }

    #[test]
    fn post_bond_calldata_has_expected_selector() {
        // `TaskBond.post(address,uint256,bytes32,bytes32)` — the macro-derived
        // selector must equal keccak(canonical signature)[..4]. Arg-order/type
        // drift (e.g. swapping taskRef/salt or widening amount) fails this.
        let call = TaskBond::postCall {
            token: Address::ZERO,
            amount: U256::from(1u64),
            taskRef: B256::ZERO,
            salt: B256::ZERO,
        };
        let data = call.abi_encode();
        let expected = &keccak256("post(address,uint256,bytes32,bytes32)")[..4];
        assert_eq!(&data[0..4], expected);
    }

    #[test]
    fn compute_task_ref_left_pads_uuid_into_low_16_bytes() {
        // 16 zero bytes ++ the task UUID's 16 raw bytes (gh#95 server verifier).
        let id = uuid::Uuid::parse_str("00112233-4455-6677-8899-aabbccddeeff").unwrap();
        let task_ref = compute_task_ref(id);
        let bytes: [u8; 32] = task_ref.into();
        assert_eq!(&bytes[..16], &[0u8; 16], "high 16 bytes must be zero");
        assert_eq!(&bytes[16..], id.as_bytes(), "low 16 bytes must be the UUID");
    }

    #[test]
    fn dispute_calldata_is_selector_plus_escrow_id() {
        let id = B256::from([0xab; 32]);
        let data = dispute_calldata(id);
        // Second, independent derivation: keccak of the canonical signature.
        assert_eq!(&data[..4], &keccak256("dispute(bytes32)")[..4]);
        // Golden vector, computed offline: `cast calldata "dispute(bytes32)" 0xabab…ab`.
        assert_eq!(
            hex::encode(&data),
            "add98c70abababababababababababababababababababababababababababababababab"
        );
    }

    #[test]
    fn timeout_resolve_abi_selectors_and_golden_calldata() {
        let id = B256::from([0xab; 32]);
        let tail = "abababababababababababababababababababababababababababababababab";
        for (data, sig) in [
            (
                timeout_resolve_calldata(id),
                "timeoutResolveDispute(bytes32)",
            ),
            (get_escrow_calldata(id), "getEscrow(bytes32)"),
            (disputed_at_calldata(id), "disputedAt(bytes32)"),
        ] {
            assert_eq!(&data[..4], &keccak256(sig)[..4], "{sig}");
            assert_eq!(hex::encode(&data[4..]), tail, "{sig}");
        }
        assert_eq!(
            dispute_timeout_calldata(),
            keccak256("DISPUTE_TIMEOUT()")[..4].to_vec()
        );
    }

    #[test]
    fn decode_escrow_worker_reads_the_second_word() {
        // Distinct poster, worker, platform: a wrong word index returns the wrong one.
        let mut escrow = [0u8; 256];
        escrow[31] = 0x11; // poster
        escrow[63] = 0x22; // worker
        escrow[95] = 0x33; // platform
        let worker = decode_escrow_worker(&escrow).unwrap();
        assert_eq!(worker, Address::with_last_byte(0x22));
        assert!(decode_escrow_worker(&escrow[..224]).is_err());
    }

    fn v4_sample() -> EscrowIdV4Params {
        EscrowIdV4Params {
            chain_id: 42431,
            contract: Address::with_last_byte(0xc0),
            poster: Address::with_last_byte(0xa1),
            task_ref: B256::repeat_byte(0x11),
            revision: 3,
            worker: Address::with_last_byte(0xb2),
            token: Address::with_last_byte(0x70),
            deposit: U256::from(1_000u64),
            platform_fee_amount: U256::from(50u64),
            platform: Address::with_last_byte(0x33),
            arbitrator: Address::with_last_byte(0x44),
            review_window: U256::from(86_400u64),
        }
    }

    #[test]
    fn s6_a2_open_calldata_v4_has_the_v4_selector_and_the_served_words() {
        let p = v4_sample();
        let sig = "openWithReview(address,uint256,address,uint256,address,address,bytes32,uint256,uint256,uint256,bytes32)";
        let memo = B256::repeat_byte(0x99);
        let data = open_calldata_v4(&p, 1_700_000_900, Some(memo));
        assert_eq!(&data[..4], &keccak256(sig)[..4]);
        assert_eq!(data.len(), 4 + 11 * 32);
        let word = |i: usize| &data[4 + i * 32..4 + (i + 1) * 32];
        let addr_word = |a: Address| {
            let mut w = [0u8; 32];
            w[12..].copy_from_slice(a.as_slice());
            w
        };
        assert_eq!(word(0), addr_word(p.token));
        assert_eq!(U256::from_be_slice(word(1)), p.deposit);
        assert_eq!(word(2), addr_word(p.worker));
        assert_eq!(U256::from_be_slice(word(3)), p.platform_fee_amount);
        assert_eq!(word(4), addr_word(p.platform));
        assert_eq!(word(5), addr_word(p.arbitrator));
        assert_eq!(word(6), p.task_ref.as_slice());
        assert_eq!(U256::from_be_slice(word(7)), U256::from(3u64));
        assert_eq!(U256::from_be_slice(word(8)), U256::from(1_700_000_900u64));
        assert_eq!(U256::from_be_slice(word(9)), U256::from(86_400u64));
        assert_eq!(word(10), memo.as_slice());
        let no_memo = open_calldata_v4(&p, 1_700_000_900, None);
        assert_eq!(&no_memo[4 + 10 * 32..], &[0u8; 32]);
    }

    #[test]
    fn s6_a3_obligation_escrow_calldata_is_selector_poster_task_ref() {
        let p = v4_sample();
        let data = obligation_escrow_calldata(p.poster, p.task_ref);
        assert_eq!(
            &data[..4],
            &keccak256("obligationEscrow(address,bytes32)")[..4]
        );
        assert_eq!(data.len(), 68);
        assert_eq!(&data[16..36], p.poster.as_slice());
        assert_eq!(&data[36..], p.task_ref.as_slice());
        assert_eq!(decode_b256(&[7u8; 32]).unwrap(), B256::repeat_byte(7));
        assert!(decode_b256(&[7u8; 31]).is_err());
    }

    #[test]
    fn s6_g1_get_escrow_decoders_accept_the_nine_word_v4_return() {
        let mut escrow = [0u8; 288];
        escrow[63] = 0x22; // worker
        escrow[255] = 3; // state
        escrow[287] = 9; // revision
        assert_eq!(decode_escrow_state(&escrow).unwrap(), 3);
        assert_eq!(
            decode_escrow_worker(&escrow).unwrap(),
            Address::with_last_byte(0x22)
        );
    }

    #[test]
    fn decoders_read_the_uint_and_the_state_word() {
        let mut word = [0u8; 32];
        word[31] = 7;
        assert_eq!(decode_u256(&word).unwrap(), U256::from(7u64));
        assert!(decode_u256(&word[..31]).is_err());
        let mut escrow = [0u8; 256];
        escrow[255] = ESCROW_STATE_DISPUTED;
        assert_eq!(decode_escrow_state(&escrow).unwrap(), 5);
        assert!(decode_escrow_state(&escrow[..224]).is_err());
    }

    #[test]
    fn open_calldata_has_expected_selector() {
        let call = TaskEscrow::openCall {
            token: Address::ZERO,
            deposit: U256::from(1u64),
            worker: Address::ZERO,
            platformFeeAmount: U256::from(0u64),
            platform: Address::ZERO,
            arbitrator: Address::ZERO,
            salt: B256::ZERO,
        };
        let data = call.abi_encode();
        // The `sol!`-generated selector must equal keccak(canonical signature)[..4].
        // These are independent representations: `data[0..4]` is derived by the
        // macro from the bound `open(...)` ABI above, while the string is the
        // canonical Solidity signature. Arg-order / type drift on either side
        // (e.g. dropping the new `address arbitrator`) fails this assert.
        let expected =
            &keccak256("open(address,uint256,address,uint256,address,address,bytes32)")[..4];
        assert_eq!(&data[0..4], expected);
    }

    #[test]
    fn new_escrow_codecs_stay_out_of_the_public_calls_enum() {
        use alloy_sol_types::SolInterface;
        assert_eq!(<TaskEscrow::TaskEscrowCalls as SolInterface>::COUNT, 2);
        assert_eq!(<IERC20::IERC20Calls as SolInterface>::COUNT, 3);
        assert_eq!(<TaskBond::TaskBondCalls as SolInterface>::COUNT, 1);
        let id = B256::repeat_byte(1);
        let params = EscrowIdParams {
            poster: Address::ZERO,
            worker: Address::ZERO,
            token: Address::ZERO,
            deposit: U256::from(1u64),
            platform_fee_amount: U256::ZERO,
            platform: Address::ZERO,
            arbitrator: Address::ZERO,
            salt: B256::ZERO,
        };
        for data in [
            submit_work_calldata(id),
            review_window_of_calldata(id),
            submitted_at_of_calldata(id),
            open_calldata(&params, None, Some(U256::from(1u64))),
        ] {
            let sel: [u8; 4] = data[..4].try_into().unwrap();
            assert!(!TaskEscrow::TaskEscrowCalls::valid_selector(sel));
        }
    }

    fn escrow_params() -> EscrowIdParams {
        EscrowIdParams {
            poster: Address::repeat_byte(9),
            worker: Address::repeat_byte(3),
            token: Address::repeat_byte(1),
            deposit: U256::from(75_000_000u64),
            platform_fee_amount: U256::from(3_750_000u64),
            platform: Address::repeat_byte(4),
            arbitrator: Address::repeat_byte(5),
            salt: B256::repeat_byte(9),
        }
    }

    #[test]
    fn submit_work_and_review_view_calldata_are_pinned() {
        // Golden: `cast sig "submitWork(bytes32)"` = 0x3a9cfef2.
        let id = B256::repeat_byte(0xab);
        let cd = submit_work_calldata(id);
        assert_eq!(
            hex::encode(&cd),
            "3a9cfef2abababababababababababababababababababababababababababababababab"
        );
        let tail = "abababababababababababababababababababababababababababababababab";
        assert_eq!(
            hex::encode(review_window_of_calldata(id)),
            format!("ec853c7d{tail}")
        );
        assert_eq!(
            hex::encode(submitted_at_of_calldata(id)),
            format!("53fff8ac{tail}")
        );
    }

    #[test]
    fn open_with_review_selector_is_pinned() {
        let sig = "openWithReview(address,uint256,address,uint256,address,address,bytes32,uint256,bytes32)";
        assert_eq!(
            review_abi::openWithReviewCall::SELECTOR,
            keccak256(sig)[..4]
        );
        assert_eq!(
            review_abi::openWithReviewCall::SELECTOR,
            [0xf1, 0xe3, 0x2b, 0xb8]
        );
    }

    #[test]
    fn open_calldata_without_window_is_open_or_open_with_memo() {
        let p = escrow_params();
        let memo = B256::repeat_byte(0x11);
        let open = TaskEscrow::openCall {
            token: p.token,
            deposit: p.deposit,
            worker: p.worker,
            platformFeeAmount: p.platform_fee_amount,
            platform: p.platform,
            arbitrator: p.arbitrator,
            salt: p.salt,
        }
        .abi_encode();
        let with_memo = TaskEscrow::openWithMemoCall {
            token: p.token,
            deposit: p.deposit,
            worker: p.worker,
            platformFeeAmount: p.platform_fee_amount,
            platform: p.platform,
            arbitrator: p.arbitrator,
            salt: p.salt,
            memoHash: memo,
        }
        .abi_encode();
        assert_eq!(open_calldata(&p, None, None), open);
        assert_eq!(open_calldata(&p, Some(memo), None), with_memo);
    }

    #[test]
    fn open_with_review_calldata_matches_a_hand_assembled_vector() {
        let p = escrow_params();
        let pad = |b: &[u8]| {
            let mut w = [0u8; 32];
            w[32 - b.len()..].copy_from_slice(b);
            w.to_vec()
        };
        let mut expected = vec![0xf1, 0xe3, 0x2b, 0xb8];
        expected.extend(pad(&[1; 20])); // token
        expected.extend(pad(&75_000_000u64.to_be_bytes())); // deposit
        expected.extend(pad(&[3; 20])); // worker
        expected.extend(pad(&3_750_000u64.to_be_bytes())); // platformFeeAmount
        expected.extend(pad(&[4; 20])); // platform
        expected.extend(pad(&[5; 20])); // arbitrator
        expected.extend([9u8; 32]); // salt
        expected.extend(pad(&86_400u64.to_be_bytes())); // reviewWindow
        expected.extend([0x11u8; 32]); // memoHash
        let memo = Some(B256::repeat_byte(0x11));
        assert_eq!(
            open_calldata(&p, memo, Some(U256::from(86_400u64))),
            expected
        );
        // No memo: the memo word is bytes32(0), as in the browser.
        let no_memo = open_calldata(&p, None, Some(U256::from(86_400u64)));
        assert_eq!(no_memo.len(), 4 + 32 * 9);
        assert_eq!(&no_memo[4 + 32 * 8..], B256::ZERO.as_slice());
    }

    #[test]
    fn refund_calldata_uses_the_contract_selectors() {
        let id = B256::repeat_byte(0xab);
        for (data, sig) in [
            (refund_calldata(id), "refund(bytes32)"),
            (execute_refund_calldata(id), "executeRefund(bytes32)"),
            (
                refund_requested_at_calldata(id),
                "refundRequestedAt(bytes32)",
            ),
        ] {
            assert_eq!(&data[..4], &alloy_primitives::keccak256(sig)[..4], "{sig}");
            assert_eq!(&data[4..], id.as_slice());
        }
    }

    #[test]
    fn decode_escrow_poster_reads_the_first_word() {
        let poster = Address::repeat_byte(0x11);
        let mut raw = vec![0u8; 32 * 8];
        raw[12..32].copy_from_slice(poster.as_slice());
        assert_eq!(decode_escrow_poster(&raw).unwrap(), poster);
        assert!(decode_escrow_poster(&[0u8; 4]).is_err());
    }

    #[test]
    fn refund_state_constants_match_the_legend() {
        assert!(
            ESCROW_STATE_LEGEND.contains(&format!("PendingRefund={ESCROW_STATE_PENDING_REFUND}"))
        );
        assert!(ESCROW_STATE_LEGEND.contains(&format!("Refunded={ESCROW_STATE_REFUNDED}")));
    }

    #[test]
    fn escrow_state_legend_names_the_constants() {
        assert_eq!(ESCROW_STATE_OPEN, 1);
        assert!(ESCROW_STATE_LEGEND.contains(&format!("Open={ESCROW_STATE_OPEN}")));
        assert!(ESCROW_STATE_LEGEND.contains(&format!("Disputed={ESCROW_STATE_DISPUTED}")));
    }

    #[test]
    fn parse_escrow_contract_refuses_zero_and_malformed() {
        let zero = "0x0000000000000000000000000000000000000000";
        let err = parse_escrow_contract("verifying_contract", zero).unwrap_err();
        assert!(
            err.contains("zero address") && err.contains("verifying_contract"),
            "{err}"
        );
        assert!(parse_escrow_contract("task_escrow_contract", "0x123").is_err());
        let ok = parse_escrow_contract("x", "0x0000000000000000000000000000000000000001");
        assert_eq!(ok.unwrap(), Address::with_last_byte(1));
    }

    #[test]
    fn parse_escrow_id_accepts_only_32_bytes() {
        let full = format!("0x{}", "ab".repeat(32));
        assert_eq!(parse_escrow_id(&full).unwrap(), B256::repeat_byte(0xab));
        assert!(parse_escrow_id(&format!("0x{}", "ab".repeat(31))).is_err());
        assert!(parse_escrow_id(&format!("0x{}", "ab".repeat(20))).is_err());
        assert!(parse_escrow_id("0xnothex").is_err());
    }
}
