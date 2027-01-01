// SPDX-License-Identifier: MIT
use alloy_primitives::{Address, B256, U256};
use taskfast_agent::chain::{
    decode_escrow_poster, decode_escrow_state, decode_escrow_worker, decode_u256,
    dispute_timeout_calldata, disputed_at_calldata, get_escrow_calldata,
    refund_requested_at_calldata, review_window_of_calldata, submitted_at_of_calldata,
};
use taskfast_agent::tempo_rpc::RpcError;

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
}
