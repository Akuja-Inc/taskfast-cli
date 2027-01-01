// SPDX-License-Identifier: MIT
use alloy_primitives::{Address, B256, U256};
use taskfast_agent::chain::{
    decode_b256, decode_bond_v4, decode_escrow_poster, decode_escrow_state, decode_escrow_worker,
    decode_u256, dispute_timeout_calldata, disputed_at_calldata, get_bond_calldata,
    get_escrow_calldata, is_bond_not_found, obligation_escrow_calldata,
    refund_requested_at_calldata, review_window_of_calldata, submitted_at_of_calldata, BondV4,
};
use taskfast_agent::tempo_rpc::{CallOutcome, RpcError};

use super::CmdError;
use crate::tempo_session::{chain_read_err, rpc_failure, ChainConnection};

pub(super) struct Escrow {
    pub(super) state: u8,
    pub(super) poster: Address,
    pub(super) worker: Address,
}

#[derive(Clone, Copy)]
pub(super) struct ChainReads<'a>(pub(super) &'a ChainConnection, pub(super) Address);

impl ChainReads<'_> {
    async fn read<T>(
        &self,
        what: &str,
        calldata: Vec<u8>,
        decode: impl FnOnce(&[u8]) -> Result<T, String>,
    ) -> Result<T, CmdError> {
        let raw = self
            .0
            .eth_call(self.1, &calldata.into())
            .await
            .map_err(|e| chain_read_err(what, rpc_failure(&e)))?;
        decode(&raw).map_err(|e| chain_read_err(what, e))
    }

    pub(super) async fn escrow(&self, id: B256) -> Result<Escrow, CmdError> {
        self.read("getEscrow", get_escrow_calldata(id), |raw| {
            Ok(Escrow {
                state: decode_escrow_state(raw)?,
                poster: decode_escrow_poster(raw)?,
                worker: decode_escrow_worker(raw)?,
            })
        })
        .await
    }

    pub(super) async fn submitted_at(&self, id: B256) -> Result<U256, CmdError> {
        self.read("submittedAtOf", submitted_at_of_calldata(id), decode_u256)
            .await
    }

    pub(super) async fn refund_requested_at(&self, id: B256) -> Result<U256, CmdError> {
        let calldata = refund_requested_at_calldata(id);
        self.read("refundRequestedAt", calldata, decode_u256).await
    }

    pub(super) async fn refund_time_to_report(&self, id: B256) -> Option<U256> {
        let time = self.refund_requested_at(id).await.ok();
        time.filter(|t| !t.is_zero())
    }

    pub(super) async fn review_window(&self, id: B256) -> Result<U256, CmdError> {
        let calldata = review_window_of_calldata(id).into();
        match self.0.eth_call(self.1, &calldata).await {
            Ok(b) if b.is_empty() => Ok(U256::ZERO),
            Ok(b) => decode_u256(&b).map_err(|e| chain_read_err("reviewWindowOf", e)),
            Err(RpcError::Rpc { code, message })
                if code == 3 || message.to_lowercase().contains("revert") =>
            {
                Ok(U256::ZERO)
            }
            Err(e) => Err(chain_read_err("reviewWindowOf", rpc_failure(&e))),
        }
    }

    pub(super) async fn dispute_clock(&self, id: B256) -> Result<(U256, U256), CmdError> {
        let disputed_at = self
            .read("disputedAt", disputed_at_calldata(id), decode_u256)
            .await?;
        let timeout = self
            .read("DISPUTE_TIMEOUT", dispute_timeout_calldata(), decode_u256)
            .await?;
        if disputed_at.is_zero() {
            return Err(CmdError::Decode(
                "escrow is Disputed but disputedAt is 0; refusing to send".into(),
            ));
        }
        Ok((disputed_at, disputed_at.saturating_add(timeout)))
    }

    pub(super) async fn obligation_escrow(
        &self,
        poster: Address,
        task_ref: B256,
    ) -> Result<B256, CmdError> {
        let calldata = obligation_escrow_calldata(poster, task_ref);
        self.read("obligationEscrow", calldata, decode_b256).await
    }

    pub(super) async fn bond(&self, id: B256) -> Result<Option<BondV4>, CmdError> {
        match self
            .0
            .eth_call_checked(self.1, &get_bond_calldata(id).into())
            .await
        {
            Ok(CallOutcome::Returned(raw)) => {
                let bond = decode_bond_v4(&raw).map_err(|e| chain_read_err("getBond", e))?;
                if bond.state == 0 {
                    return Err(chain_read_err(
                        "getBond",
                        "returned a bond with no state; its absence is not proven",
                    ));
                }
                Ok(Some(bond))
            }
            Ok(CallOutcome::Reverted(data)) if is_bond_not_found(&data) => Ok(None),
            Ok(CallOutcome::Reverted(_)) => Err(chain_read_err(
                "getBond",
                "reverted with something other than BondNotFound",
            )),
            Err(e) => Err(chain_read_err("getBond", rpc_failure(&e))),
        }
    }
}
