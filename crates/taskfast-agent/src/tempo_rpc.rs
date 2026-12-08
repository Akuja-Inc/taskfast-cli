// SPDX-License-Identifier: MIT
//! Minimal Tempo JSON-RPC client for the submission-fee voucher flow.
//!
//! `taskfast post` needs to:
//!   1. turn the server-emitted ERC-20 transfer calldata into a signed,
//!      broadcast tx whose hash can be submitted as a voucher, or
//!   2. hand the server a raw RLP-encoded signed tx it can broadcast.
//!
//! Both paths need `eth_chainId` + `eth_getTransactionCount` + `eth_gasPrice`
//! + `eth_estimateGas` to build a replay-safe legacy tx with a correctly
//! sized gas limit. Path (1) additionally needs `eth_sendRawTransaction`.
//! That's it. `alloy-provider` would cover this plus subscription,
//! middleware, and batching we don't want — so this module wraps those
//! five methods over `reqwest` directly.
//!
//! # Why legacy (not EIP-1559) txs
//!
//! Tempo is a stable-fee chain fork — `eth_gasPrice` is authoritative and
//! `eth_feeHistory` isn't guaranteed to exist on every node. A legacy tx
//! with `chain_id` set (EIP-155 replay protection) is the widest-compat
//! shape and keeps the RPC surface to 4 read methods + 1 write.

use alloy_consensus::{SignableTransaction, TxEnvelope, TxLegacy};
use alloy_eips::eip2718::Encodable2718;
use alloy_primitives::{Address, Bytes, TxHash, TxKind, U256};
use alloy_signer::SignerSync;
use alloy_signer_local::PrivateKeySigner;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use taskfast_client::retry::{parse_retry_after, Retry, Step};
use thiserror::Error as ThisError;

/// Buffer applied to `eth_estimateGas` output, as numerator/denominator.
/// 13/10 = +30%. State drift between estimate and execution (cold SLOAD,
/// new storage slot, balance flip) can push actual gas above the estimate;
/// 30% matches the conservative end of the ethers/alloy-ecosystem default.
const GAS_ESTIMATE_BUFFER_NUM: u64 = 13;
const GAS_ESTIMATE_BUFFER_DEN: u64 = 10;

/// Errors surfaced by [`TempoRpcClient`] and [`sign_and_broadcast_erc20_transfer`].
#[derive(Debug, ThisError)]
pub enum RpcError {
    #[error("rpc transport: {0}")]
    Transport(#[source] reqwest::Error),
    #[error("rpc returned non-2xx {status}: {body}")]
    Http { status: u16, body: String },
    #[error("rpc error {code}: {message}")]
    Rpc { code: i64, message: String },
    #[error("rpc response shape invalid: {0}")]
    Decode(String),
    #[error("hex decode: {0}")]
    Hex(String),
    #[error("signing failed: {0}")]
    Sign(String),
}

impl From<reqwest::Error> for RpcError {
    fn from(e: reqwest::Error) -> Self {
        Self::Transport(e.without_url())
    }
}

const READ_METHODS: &[&str] = &[
    "eth_accounts",
    "eth_blobBaseFee",
    "eth_blockNumber",
    "eth_call",
    "eth_chainId",
    "eth_coinbase",
    "eth_createAccessList",
    "eth_estimateGas",
    "eth_feeHistory",
    "eth_gasPrice",
    "eth_getBalance",
    "eth_getBlockByHash",
    "eth_getBlockByNumber",
    "eth_getBlockReceipts",
    "eth_getBlockTransactionCountByHash",
    "eth_getBlockTransactionCountByNumber",
    "eth_getCode",
    "eth_getLogs",
    "eth_getProof",
    "eth_getStorageAt",
    "eth_getTransactionByBlockHashAndIndex",
    "eth_getTransactionByBlockNumberAndIndex",
    "eth_getTransactionByHash",
    "eth_getTransactionCount",
    "eth_getTransactionReceipt",
    "eth_getUncleByBlockHashAndIndex",
    "eth_getUncleByBlockNumberAndIndex",
    "eth_getUncleCountByBlockHash",
    "eth_getUncleCountByBlockNumber",
    "eth_hashrate",
    "eth_maxPriorityFeePerGas",
    "eth_mining",
    "eth_protocolVersion",
    "eth_syncing",
    "net_listening",
    "net_peerCount",
    "net_version",
    "web3_clientVersion",
    "web3_sha3",
];

fn is_read_method(method: &str) -> bool {
    READ_METHODS.contains(&method)
}

/// Thin JSON-RPC client over reqwest. One instance = one RPC endpoint.
#[derive(Debug, Clone)]
pub struct TempoRpcClient {
    http: reqwest::Client,
    read_timeout: Option<std::time::Duration>,
    send_timeout: Option<std::time::Duration>,
    url: String,
    read_error_bodies: bool,
}

#[derive(Serialize)]
struct RpcRequest<'a, P: Serialize> {
    jsonrpc: &'static str,
    id: u64,
    method: &'a str,
    params: P,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CallOutcome {
    Returned(Vec<u8>),
    Reverted(Vec<u8>),
}

fn present<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Option<Value>, D::Error> {
    Value::deserialize(deserializer).map(Some)
}

#[derive(Deserialize)]
struct RpcResponse {
    #[serde(default, deserialize_with = "present")]
    result: Option<Value>,
    #[serde(default)]
    error: Option<RpcErrorBody>,
}

#[derive(Deserialize)]
struct RpcErrorBody {
    code: i64,
    #[serde(default)]
    message: String,
    #[serde(default)]
    data: Option<serde_json::Value>,
}

impl TempoRpcClient {
    /// Build from an existing reqwest client (share connection pool with the
    /// TaskFast API client) plus the Tempo RPC URL.
    pub fn new(http: reqwest::Client, url: impl Into<String>) -> Self {
        Self {
            http,
            read_timeout: None,
            send_timeout: None,
            url: url.into(),
            read_error_bodies: true,
        }
    }

    /// Report a non-2xx response by status only: [`RpcError::Http`] then
    /// carries an empty body and the body is never read, so a peer that stalls
    /// after the headers cannot hang the call.
    #[must_use]
    pub fn without_error_bodies(mut self) -> Self {
        self.read_error_bodies = false;
        self
    }

    /// Set the total timeout of each HTTP attempt of [`Self::send_raw_transaction`]
    /// (not of a raw `eth_sendRawTransaction` through [`Self::raw_call`]) to `timeout`. A 429 retry starts a fresh attempt with a fresh timeout, so
    /// rate-limit recovery is bounded by the retry count, not by this value.
    #[must_use]
    pub fn with_send_timeout(mut self, timeout: std::time::Duration) -> Self {
        self.send_timeout = Some(timeout);
        self
    }

    /// Set the total timeout of each request for a known read method to
    /// `timeout`, replacing the client's own total timeout for those requests
    /// (it can lengthen as well as shorten it). Every other method keeps the
    /// client's own total timeout unchanged; with a client that has none, a
    /// node that accepts a write and answers late is not cut off.
    #[must_use]
    pub fn with_read_timeout(mut self, timeout: std::time::Duration) -> Self {
        self.read_timeout = Some(timeout);
        self
    }

    /// Convenience: build with a fresh reqwest client. Tests use this.
    pub fn with_default_client(url: impl Into<String>) -> Self {
        Self::new(reqwest::Client::new(), url)
    }

    /// `eth_chainId` → u64. Hex-prefixed-hex decode.
    pub async fn chain_id(&self) -> Result<u64, RpcError> {
        let raw: String = self.call("eth_chainId", json!([])).await?;
        parse_hex_u64(&raw)
    }

    /// `eth_getTransactionCount(address, "pending")` → nonce.
    ///
    /// Uses `pending` not `latest` so a second tx from the same signer doesn't
    /// collide on nonce if the first hasn't been mined yet.
    pub async fn pending_nonce(&self, addr: Address) -> Result<u64, RpcError> {
        let raw: String = self
            .call(
                "eth_getTransactionCount",
                json!([format!("{addr:#x}"), "pending"]),
            )
            .await?;
        parse_hex_u64(&raw)
    }

    /// `eth_gasPrice` → u128. Wei.
    pub async fn gas_price(&self) -> Result<u128, RpcError> {
        let raw: String = self.call("eth_gasPrice", json!([])).await?;
        parse_hex_u128(&raw)
    }

    /// `eth_estimateGas({from, to, data})` → gas units.
    ///
    /// Called before every ERC-20 transfer so we size `gas_limit` to actual
    /// chain state (Tempo testnet's canonical USDC `transfer` lands around
    /// 307k; a different token or recipient-with-no-prior-balance can push
    /// higher). A revert here means the tx would fail on-chain — callers
    /// should surface the error rather than broadcast a doomed tx.
    pub async fn estimate_gas(
        &self,
        from: Address,
        to: Address,
        data: &Bytes,
    ) -> Result<u64, RpcError> {
        let raw: String = self
            .call(
                "eth_estimateGas",
                json!([{
                    "from": format!("{from:#x}"),
                    "to": format!("{to:#x}"),
                    "data": format!("0x{}", hex::encode(data)),
                }]),
            )
            .await?;
        parse_hex_u64(&raw)
    }

    /// `eth_call({to, data}, "latest")` → returned bytes.
    ///
    /// Used for view-only calls (ERC-20 `allowance` / `balanceOf`, etc.) where
    /// we need to read chain state without broadcasting a tx.
    pub async fn eth_call(&self, to: Address, data: &Bytes) -> Result<Vec<u8>, RpcError> {
        let raw: String = self
            .call(
                "eth_call",
                json!([
                    {
                        "to": format!("{to:#x}"),
                        "data": format!("0x{}", hex::encode(data)),
                    },
                    "latest",
                ]),
            )
            .await?;
        decode_0x(&raw)
    }

    pub async fn eth_call_checked(
        &self,
        to: Address,
        data: &Bytes,
    ) -> Result<CallOutcome, RpcError> {
        let params = json!([
            {
                "to": format!("{to:#x}"),
                "data": format!("0x{}", hex::encode(data)),
            },
            "latest",
        ]);
        let parsed = self.exchange("eth_call", params, None).await?;
        if parsed.error.is_some() && parsed.result.is_some() {
            return Err(RpcError::Decode(
                "rpc response carries both result and error".into(),
            ));
        }
        if let Some(err) = parsed.error {
            let revert = err
                .data
                .as_ref()
                .filter(|_| err.code == 3)
                .and_then(|d| d.as_str().or_else(|| d.get("data")?.as_str()))
                .and_then(|d| decode_0x(d).ok());
            return match revert {
                Some(bytes) => Ok(CallOutcome::Reverted(bytes)),
                None => Err(rpc_error(err)),
            };
        }
        let raw: String = serde_json::from_value(parsed.result.ok_or_else(|| {
            RpcError::Decode("rpc response missing both result and error".into())
        })?)
        .map_err(|e| RpcError::Decode(e.to_string()))?;
        decode_0x(&raw).map(CallOutcome::Returned)
    }

    /// `eth_call({from, to, data}, "latest")` → returned bytes.
    ///
    /// Like [`Self::eth_call`] but with an explicit sender. Tempo Zone TIP-20s
    /// enforce balance privacy — `balanceOf(X)`/`allowance(X, …)` revert
    /// `Unauthorized` unless `msg.sender` is a party — so self-reads must
    /// impersonate the queried address (needs no signature; a no-op on L1).
    pub async fn eth_call_from(
        &self,
        from: Address,
        to: Address,
        data: &Bytes,
    ) -> Result<Vec<u8>, RpcError> {
        let raw: String = self
            .call(
                "eth_call",
                json!([
                    {
                        "from": format!("{from:#x}"),
                        "to": format!("{to:#x}"),
                        "data": format!("0x{}", hex::encode(data)),
                    },
                    "latest",
                ]),
            )
            .await?;
        decode_0x(&raw)
    }

    /// `eth_getTransactionReceipt(tx_hash)` → `Some(status_ok)` once mined,
    /// `None` if still pending.
    ///
    /// Returns `Ok(Some(true))` when the receipt's `status` field is `0x1`,
    /// `Ok(Some(false))` on `0x0` (reverted), `Ok(None)` if the receipt is
    /// not yet available.
    pub async fn transaction_receipt_status(
        &self,
        tx_hash: TxHash,
    ) -> Result<Option<bool>, RpcError> {
        let hash_hex = format!("{tx_hash:#x}");
        let value: Value = match self
            .call("eth_getTransactionReceipt", json!([hash_hex]))
            .await
        {
            Ok(v) => v,
            // Moderato public RPC occasionally returns {"jsonrpc":"2.0","id":1}
            // with neither `result` nor `error`. Treat identically to
            // `result: null` (pending) so `wait_for_receipt` keeps polling.
            Err(RpcError::Decode(ref m)) if m.contains("missing both result and error") => {
                return Ok(None);
            }
            Err(e) => return Err(e),
        };
        if value.is_null() {
            return Ok(None);
        }
        let reported = value
            .get("transactionHash")
            .and_then(Value::as_str)
            .ok_or_else(|| RpcError::Decode("receipt missing transactionHash field".into()))?;
        if decode_0x(reported)? != tx_hash.as_slice() {
            return Err(RpcError::Decode(
                "receipt is for another transaction".into(),
            ));
        }
        let status = value
            .get("status")
            .and_then(Value::as_str)
            .ok_or_else(|| RpcError::Decode("receipt missing status field".into()))?;
        match status {
            "0x1" => Ok(Some(true)),
            "0x0" => Ok(Some(false)),
            _ => Err(RpcError::Decode("receipt status must be 0x0 or 0x1".into())),
        }
    }

    /// Poll `eth_getTransactionReceipt` until mined or `timeout` elapses.
    ///
    /// Returns `Ok(true)` on `status == 0x1`, `Ok(false)` on revert, and
    /// `Err(RpcError::Decode)` on timeout. Caller maps the timeout to the
    /// command-level error variant (poster path wants `CmdError::Server`).
    pub async fn wait_for_receipt(
        &self,
        tx_hash: TxHash,
        timeout: std::time::Duration,
        interval: std::time::Duration,
    ) -> Result<bool, RpcError> {
        let poll = async {
            loop {
                match self.transaction_receipt_status(tx_hash).await {
                    Ok(Some(ok)) => return Ok(ok),
                    Ok(None) => {}
                    Err(RpcError::Transport(e)) if e.is_timeout() => {}
                    Err(e) => return Err(e),
                }
                tokio::time::sleep(interval).await;
            }
        };
        match tokio::time::Instant::now().checked_add(timeout) {
            Some(deadline) => tokio::time::timeout_at(deadline, poll)
                .await
                .unwrap_or_else(|_| {
                    Err(RpcError::Decode(format!(
                        "receipt for {tx_hash:#x} not observed before the {timeout:?} deadline; check the transaction before retrying"
                    )))
                }),
            None => Err(RpcError::Decode(format!(
                "receipt timeout {timeout:?} is too large to wait for {tx_hash:#x}; check the transaction before retrying"
            ))),
        }
    }

    /// `eth_sendRawTransaction(0x<rlp>)` → tx hash.
    pub async fn send_raw_transaction(&self, raw_tx: &[u8]) -> Result<TxHash, RpcError> {
        let hex_str = format!("0x{}", hex::encode(raw_tx));
        let raw: String = self
            .call_timed(
                "eth_sendRawTransaction",
                json!([hex_str]),
                self.send_timeout,
            )
            .await?;
        let bytes = decode_0x(&raw)?;
        if bytes.len() != 32 {
            return Err(RpcError::Decode(format!(
                "tx hash must be 32 bytes, got {}",
                bytes.len()
            )));
        }
        Ok(TxHash::from_slice(&bytes))
    }

    /// Raw JSON-RPC passthrough: `method` + `params` in, untyped `result` out.
    ///
    /// Backs `taskfast cast rpc` (gh#101) — arbitrary methods (`tempo_*`
    /// faucets, debug namespaces) that the typed wrappers above don't cover.
    /// Deliberately non-generic so the public surface stays a single stable
    /// signature; typed decoding remains internal via the private `call`.
    pub async fn raw_call(&self, method: &str, params: Value) -> Result<Value, RpcError> {
        self.call(method, params).await
    }

    async fn call<R>(&self, method: &str, params: Value) -> Result<R, RpcError>
    where
        R: for<'de> Deserialize<'de>,
    {
        self.call_timed(method, params, None).await
    }

    async fn call_timed<R>(
        &self,
        method: &str,
        params: Value,
        attempt_timeout: Option<std::time::Duration>,
    ) -> Result<R, RpcError>
    where
        R: for<'de> Deserialize<'de>,
    {
        let parsed = self.exchange(method, params, attempt_timeout).await?;
        if let Some(err) = parsed.error {
            return Err(rpc_error(err));
        }
        let result = parsed
            .result
            .ok_or_else(|| RpcError::Decode("rpc response missing both result and error".into()))?;
        serde_json::from_value(result).map_err(|e| RpcError::Decode(e.to_string()))
    }

    async fn exchange(
        &self,
        method: &str,
        params: Value,
        attempt_timeout: Option<std::time::Duration>,
    ) -> Result<RpcResponse, RpcError> {
        taskfast_client::clear_last_corr();
        let req = RpcRequest {
            jsonrpc: "2.0",
            id: 1,
            method,
            params,
        };
        let req = &req;
        RPC_RETRY
            .run_noting(
                None,
                || false,
                |_, retry, delay| {
                    tracing::debug!(retry = retry + 1, ?delay, "rpc throttled (429); retrying");
                },
                |retry| async move {
                    let mut request = self.http.post(&self.url).json(&req);
                    if let Some(timeout) = self.read_timeout.filter(|_| is_read_method(method)) {
                        request = request.timeout(timeout);
                    }
                    if let Some(timeout) = attempt_timeout {
                        request = request.timeout(timeout);
                    }
                    let resp = match request.send().await {
                        Ok(resp) => resp,
                        Err(e) => return Step::Done(Err(e.into())),
                    };
                    let status = resp.status();
                    if status.is_success() {
                        return Step::Done(resp.json().await.map_err(RpcError::from));
                    }
                    let hint = parse_retry_after(resp.headers());
                    let throttled = status.as_u16() == 429 && !RPC_RETRY.exhausted(retry);
                    let body = if throttled || !self.read_error_bodies {
                        String::new()
                    } else {
                        resp.text().await.unwrap_or_default()
                    };
                    let err = RpcError::Http {
                        status: status.as_u16(),
                        body,
                    };
                    if throttled {
                        Step::Retry { err, hint }
                    } else {
                        Step::Done(Err(err))
                    }
                },
            )
            .await
    }
}

fn rpc_error(err: RpcErrorBody) -> RpcError {
    let message = match err.data {
        Some(d) => format!("{} (data: {})", err.message, d),
        None => err.message,
    };
    RpcError::Rpc {
        code: err.code,
        message,
    }
}

fn acknowledged_as(hash: TxHash, acknowledged: TxHash) -> Result<TxHash, RpcError> {
    if acknowledged == hash {
        Ok(hash)
    } else {
        Err(RpcError::Decode(format!(
            "node acknowledged {acknowledged:#x} for the signed transaction {hash:#x}"
        )))
    }
}

/// Sign `calldata` as a legacy tx targeting `to`, broadcast it, return tx hash.
/// A node acknowledgement for a different hash is an error naming both.
///
/// Generalization of `sign_and_broadcast_erc20_transfer`: used by the poster's
/// `taskfast escrow sign` flow for both `IERC20.approve` (target = token) and
/// `TaskEscrow.open(...)` (target = escrow contract).
///
/// Fetches chain_id + nonce + gas_price + gas_limit (`eth_estimateGas` with a
/// 30% buffer) from the RPC.
pub async fn sign_and_broadcast_tx(
    rpc: &TempoRpcClient,
    signer: &PrivateKeySigner,
    to: Address,
    calldata: Bytes,
) -> Result<TxHash, RpcError> {
    let (hash, raw) = sign_tx_hashed(rpc, signer, to, calldata).await?;
    acknowledged_as(hash, rpc.send_raw_transaction(&raw).await?)
}

/// Sign `calldata` as a legacy tx for a chain id the caller has already
/// verified against the node (e.g. `TempoSession`'s `eth_chainId` guard), so
/// the EIP-155 replay protection binds to the verified chain even if the node
/// re-routes or re-orgs to another chain before the tx is built.
pub async fn sign_and_broadcast_tx_for_chain(
    rpc: &TempoRpcClient,
    signer: &PrivateKeySigner,
    to: Address,
    calldata: Bytes,
    chain_id: u64,
) -> Result<TxHash, RpcError> {
    let (hash, raw) = sign_tx_for_chain_hashed(rpc, signer, to, calldata, chain_id).await?;
    acknowledged_as(hash, rpc.send_raw_transaction(&raw).await?)
}

/// Build + sign a legacy tx targeting `to` without broadcasting. Returns the
/// raw RLP-encoded signed tx — suitable for dry-runs or server-broadcast flows.
pub async fn sign_tx(
    rpc: &TempoRpcClient,
    signer: &PrivateKeySigner,
    to: Address,
    calldata: Bytes,
) -> Result<Vec<u8>, RpcError> {
    sign_tx_hashed(rpc, signer, to, calldata)
        .await
        .map(|(_, raw)| raw)
}

/// [`sign_tx`] that also returns the signed transaction's canonical hash.
pub async fn sign_tx_hashed(
    rpc: &TempoRpcClient,
    signer: &PrivateKeySigner,
    to: Address,
    calldata: Bytes,
) -> Result<(TxHash, Vec<u8>), RpcError> {
    let chain_id = rpc.chain_id().await?;
    sign_tx_for_chain_hashed(rpc, signer, to, calldata, chain_id).await
}

/// [`sign_tx`] pinned to a caller-verified `chain_id` instead of a second
/// `eth_chainId` round-trip.
pub async fn sign_tx_for_chain(
    rpc: &TempoRpcClient,
    signer: &PrivateKeySigner,
    to: Address,
    calldata: Bytes,
    chain_id: u64,
) -> Result<Vec<u8>, RpcError> {
    sign_tx_for_chain_hashed(rpc, signer, to, calldata, chain_id)
        .await
        .map(|(_, raw)| raw)
}

/// [`sign_tx_for_chain`] that also returns the signed transaction's canonical hash.
pub async fn sign_tx_for_chain_hashed(
    rpc: &TempoRpcClient,
    signer: &PrivateKeySigner,
    to: Address,
    calldata: Bytes,
    chain_id: u64,
) -> Result<(TxHash, Vec<u8>), RpcError> {
    let nonce = rpc.pending_nonce(signer.address()).await?;
    let gas_price = rpc.gas_price().await?;
    let estimate = rpc.estimate_gas(signer.address(), to, &calldata).await?;
    let gas_limit = estimate.saturating_mul(GAS_ESTIMATE_BUFFER_NUM) / GAS_ESTIMATE_BUFFER_DEN;
    sign_legacy_tx(signer, to, calldata, nonce, gas_price, gas_limit, chain_id)
}

/// Build + sign a legacy tx for `chain_id` (EIP-155) with caller-supplied
/// nonce and fees; no RPC. Returns the signed tx's hash and its RLP.
pub fn sign_legacy_tx(
    signer: &PrivateKeySigner,
    to: Address,
    calldata: Bytes,
    nonce: u64,
    gas_price: u128,
    gas_limit: u64,
    chain_id: u64,
) -> Result<(TxHash, Vec<u8>), RpcError> {
    let tx = TxLegacy {
        chain_id: Some(chain_id),
        nonce,
        gas_price,
        gas_limit,
        to: TxKind::Call(to),
        value: U256::ZERO,
        input: calldata,
    };
    let sig_hash = tx.signature_hash();
    let sig = signer
        .sign_hash_sync(&sig_hash)
        .map_err(|e| RpcError::Sign(e.to_string()))?;
    let signed = tx.into_signed(sig);
    let hash = *signed.hash();
    let envelope = TxEnvelope::Legacy(signed);
    Ok((hash, envelope.encoded_2718()))
}

/// The chain id a raw signed tx is bound to, decoded from its signature:
/// `None` for a pre-EIP-155 tx.
pub fn signed_tx_chain_id(raw: &[u8]) -> Result<Option<u64>, RpcError> {
    use alloy_consensus::Transaction;
    use alloy_eips::eip2718::Decodable2718;
    let mut raw = raw;
    let envelope = TxEnvelope::decode_2718(&mut raw)
        .map_err(|e| RpcError::Decode(format!("signed tx: {e}")))?;
    Ok(envelope.chain_id())
}

#[cfg(test)]
mod pinned_chain_tests {
    use super::*;

    /// `eth_chainId` answers 1 both times; a tx signed "for chain 42431" must
    /// still carry 42431, proving the pinned id wins over the node's answer.
    #[tokio::test]
    async fn sign_tx_for_chain_pins_the_verified_chain_id() {
        let server = wiremock::MockServer::start().await;
        let ok = |r: Value| {
            wiremock::ResponseTemplate::new(200)
                .set_body_json(json!({"jsonrpc":"2.0","id":1,"result":r}))
        };
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/"))
            .respond_with(move |req: &wiremock::Request| {
                let body: Value = serde_json::from_slice(&req.body).unwrap();
                let result = match body["method"].as_str().unwrap() {
                    "eth_chainId" => json!("0x1"),
                    "eth_getTransactionCount" => json!("0x0"),
                    "eth_gasPrice" => json!("0x1"),
                    "eth_estimateGas" => json!("0x5208"),
                    m => panic!("unexpected method {m}"),
                };
                ok(result)
            })
            .mount(&server)
            .await;
        let rpc = TempoRpcClient::with_default_client(server.uri());
        let raw = sign_tx_for_chain(
            &rpc,
            &PrivateKeySigner::random(),
            Address::ZERO,
            Bytes::new(),
            42_431,
        )
        .await
        .unwrap();
        use alloy_eips::eip2718::Decodable2718;
        let TxEnvelope::Legacy(signed) = TxEnvelope::decode_2718(&mut raw.as_slice()).unwrap()
        else {
            panic!("legacy expected")
        };
        assert_eq!(signed.tx().chain_id, Some(42_431));
    }
}

/// Thin ERC-20 wrapper around [`sign_and_broadcast_tx`]. The returned hash is
/// the `submission_fee_voucher` for `POST /task_drafts/{id}/submit`.
pub async fn sign_and_broadcast_erc20_transfer(
    rpc: &TempoRpcClient,
    signer: &PrivateKeySigner,
    token_address: Address,
    calldata: Bytes,
) -> Result<TxHash, RpcError> {
    sign_and_broadcast_tx(rpc, signer, token_address, calldata).await
}

/// Thin ERC-20 wrapper around [`sign_tx`]. Returns raw RLP bytes for the
/// "raw-signed-tx" voucher form.
pub async fn sign_erc20_transfer(
    rpc: &TempoRpcClient,
    signer: &PrivateKeySigner,
    token_address: Address,
    calldata: Bytes,
) -> Result<Vec<u8>, RpcError> {
    sign_tx(rpc, signer, token_address, calldata).await
}

fn parse_hex_u64(s: &str) -> Result<u64, RpcError> {
    let stripped = s.strip_prefix("0x").unwrap_or(s);
    u64::from_str_radix(stripped, 16).map_err(|e| RpcError::Hex(format!("u64 from {s}: {e}")))
}

fn parse_hex_u128(s: &str) -> Result<u128, RpcError> {
    let stripped = s.strip_prefix("0x").unwrap_or(s);
    u128::from_str_radix(stripped, 16).map_err(|e| RpcError::Hex(format!("u128 from {s}: {e}")))
}

fn decode_0x(s: &str) -> Result<Vec<u8>, RpcError> {
    let stripped = s.strip_prefix("0x").unwrap_or(s);
    hex::decode(stripped).map_err(|e| RpcError::Hex(e.to_string()))
}

/// Throttled RPC endpoint (429 only; every other non-2xx, incl. 5xx, surfaces
/// immediately): 250 ms doubling to 4 s, 5 retries, `Retry-After` capped at 30 s.
const RPC_RETRY: Retry = Retry {
    base: std::time::Duration::from_millis(250),
    cap: std::time::Duration::from_secs(4),
    max_retries: Some(5),
    max_hint: std::time::Duration::from_secs(30),
};

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{body_partial_json, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[tokio::test]
    async fn transport_errors_do_not_carry_the_rpc_url() {
        let held = tokio::net::TcpSocket::new_v4().unwrap();
        held.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let port = held.local_addr().unwrap().port();
        let client = TempoRpcClient::new(
            reqwest::Client::new(),
            format!("http://127.0.0.1:{port}/dummy-route-token"),
        );

        let err = client.chain_id().await.expect_err("nothing is listening");

        assert!(matches!(err, RpcError::Transport(_)), "{err:?}");
        assert!(std::error::Error::source(&err).is_some());
        assert!(!err.to_string().contains("dummy-route-token"), "{err}");
        assert!(!format!("{err:?}").contains("dummy-route-token"), "{err:?}");
    }

    #[tokio::test]
    async fn status_only_client_does_not_wait_for_a_stalled_error_body() {
        use std::io::Write;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let (mut tcp, _) = listener.accept().unwrap();
            let mut buf = [0u8; 4096];
            let _ = std::io::Read::read(&mut tcp, &mut buf);
            tcp.write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 100\r\n\r\npartial")
                .unwrap();
            std::thread::sleep(std::time::Duration::from_secs(10));
        });
        let client =
            TempoRpcClient::new(reqwest::Client::new(), format!("http://127.0.0.1:{port}"))
                .without_error_bodies();

        let err = tokio::time::timeout(std::time::Duration::from_secs(3), client.chain_id())
            .await
            .expect("call waited for the error body")
            .expect_err("502 is an error");

        assert!(
            matches!(&err, RpcError::Http { status: 502, body } if body.is_empty()),
            "{err:?}"
        );
    }

    fn rpc_ok(result: Value) -> ResponseTemplate {
        ResponseTemplate::new(200).set_body_json(json!({
            "jsonrpc": "2.0",
            "id": 1,
            "result": result,
        }))
    }

    #[tokio::test]
    async fn chain_id_decodes_hex() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/"))
            .and(body_partial_json(json!({"method": "eth_chainId"})))
            .respond_with(rpc_ok(json!("0xa5bf")))
            .mount(&server)
            .await;
        let rpc = TempoRpcClient::with_default_client(server.uri());
        assert_eq!(rpc.chain_id().await.unwrap(), 42_431);
    }

    #[tokio::test]
    async fn an_explicit_null_result_is_returned_as_null() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/"))
            .respond_with(rpc_ok(serde_json::Value::Null))
            .mount(&server)
            .await;
        let rpc = TempoRpcClient::with_default_client(server.uri());
        let found = rpc
            .raw_call("eth_getTransactionByHash", json!(["0x01"]))
            .await;
        assert_eq!(found.unwrap(), serde_json::Value::Null);
        assert_eq!(
            rpc.transaction_receipt_status(TxHash::ZERO).await.unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn a_response_with_neither_result_nor_error_is_still_a_decode_error() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"jsonrpc": "2.0", "id": 1})),
            )
            .mount(&server)
            .await;
        let rpc = TempoRpcClient::with_default_client(server.uri());
        match rpc
            .raw_call("eth_getTransactionByHash", json!(["0x01"]))
            .await
        {
            Err(RpcError::Decode(message)) => {
                assert!(message.contains("missing both"), "{message}")
            }
            other => panic!("expected a decode error, got {other:?}"),
        }
        assert_eq!(
            rpc.transaction_receipt_status(TxHash::ZERO).await.unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn nonce_sends_pending_tag() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/"))
            .and(body_partial_json(json!({
                "method": "eth_getTransactionCount",
                "params": ["0x0000000000000000000000000000000000000001", "pending"],
            })))
            .respond_with(rpc_ok(json!("0x7")))
            .mount(&server)
            .await;
        let rpc = TempoRpcClient::with_default_client(server.uri());
        let addr: Address = "0x0000000000000000000000000000000000000001"
            .parse()
            .unwrap();
        assert_eq!(rpc.pending_nonce(addr).await.unwrap(), 7);
    }

    #[tokio::test]
    async fn gas_price_decodes_u128() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/"))
            .and(body_partial_json(json!({"method": "eth_gasPrice"})))
            .respond_with(rpc_ok(json!("0x3b9aca00"))) // 1 gwei
            .mount(&server)
            .await;
        let rpc = TempoRpcClient::with_default_client(server.uri());
        assert_eq!(rpc.gas_price().await.unwrap(), 1_000_000_000u128);
    }

    #[tokio::test]
    async fn send_raw_transaction_rejects_an_acknowledgement_that_is_not_a_hash() {
        for ack in [json!(true), json!({"hash": "0x1"}), json!("0x1234")] {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path("/"))
                .respond_with(rpc_ok(ack.clone()))
                .mount(&server)
                .await;
            let rpc = TempoRpcClient::with_default_client(server.uri());

            let err = rpc
                .send_raw_transaction(&[1u8, 2, 3])
                .await
                .expect_err("a malformed acknowledgement is an error");

            assert!(matches!(err, RpcError::Decode(_)), "{ack}: {err:?}");
        }
    }

    async fn signing_helper_node(
        ack: Option<String>,
    ) -> (MockServer, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        let server = MockServer::start().await;
        let sent = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let seen = sent.clone();
        Mock::given(method("POST"))
            .and(path("/"))
            .respond_with(move |req: &wiremock::Request| {
                let body: Value = serde_json::from_slice(&req.body).unwrap();
                let result = match body["method"].as_str().unwrap() {
                    "eth_chainId" => json!("0x1"),
                    "eth_getTransactionCount" => json!("0x0"),
                    "eth_gasPrice" => json!("0x1"),
                    "eth_estimateGas" => json!("0x5208"),
                    "eth_sendRawTransaction" => {
                        let raw = body["params"][0].as_str().unwrap().to_string();
                        seen.lock().unwrap().push(raw.clone());
                        match &ack {
                            Some(ack) => json!(ack),
                            None => json!(format!(
                                "{:#x}",
                                alloy_primitives::keccak256(
                                    hex::decode(raw.trim_start_matches("0x")).unwrap()
                                )
                            )),
                        }
                    }
                    m => panic!("unexpected method {m}"),
                };
                rpc_ok(result)
            })
            .mount(&server)
            .await;
        (server, sent)
    }

    #[tokio::test]
    async fn signing_helpers_return_the_canonical_hash_when_the_ack_matches() {
        let (server, sent) = signing_helper_node(None).await;
        let rpc = TempoRpcClient::with_default_client(server.uri());

        let hash = sign_and_broadcast_tx(
            &rpc,
            &PrivateKeySigner::random(),
            Address::ZERO,
            Bytes::new(),
        )
        .await
        .unwrap();

        let raw = hex::decode(sent.lock().unwrap()[0].trim_start_matches("0x")).unwrap();
        assert_eq!(hash, alloy_primitives::keccak256(&raw));
    }

    #[tokio::test]
    async fn signing_helpers_reject_an_ack_for_another_transaction_naming_both_hashes() {
        let other = format!("0x{}", "aa".repeat(32));
        let (server, sent) = signing_helper_node(Some(other.clone())).await;
        let rpc = TempoRpcClient::with_default_client(server.uri());

        let err = sign_and_broadcast_tx(
            &rpc,
            &PrivateKeySigner::random(),
            Address::ZERO,
            Bytes::new(),
        )
        .await
        .expect_err("a mismatched acknowledgement is not a success");

        let raw = hex::decode(sent.lock().unwrap()[0].trim_start_matches("0x")).unwrap();
        let message = err.to_string();
        assert!(matches!(err, RpcError::Decode(_)), "{message}");
        assert!(message.contains(&other), "{message}");
        assert!(
            message.contains(&format!("{:#x}", alloy_primitives::keccak256(&raw))),
            "{message}"
        );
    }

    #[tokio::test]
    async fn a_receipt_must_match_the_transaction_and_carry_a_valid_status() {
        let hash = TxHash::repeat_byte(0x11);
        let other = format!("0x{}", "22".repeat(32));
        let mine = format!("{hash:#x}");
        let cases = [
            (json!({"transactionHash": other, "status": "0x1"}), false),
            (json!({"transactionHash": mine, "status": "0x2"}), false),
            (json!({"transactionHash": mine, "status": "0x00"}), false),
            (json!({"status": "0x1"}), false),
            (json!({"transactionHash": mine, "status": "0x1"}), true),
            (json!({"transactionHash": mine, "status": "0x0"}), true),
        ];
        for (receipt, valid) in cases {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path("/"))
                .respond_with(rpc_ok(receipt.clone()))
                .mount(&server)
                .await;
            let rpc = TempoRpcClient::with_default_client(server.uri());

            let result = rpc.transaction_receipt_status(hash).await;

            assert_eq!(result.is_ok(), valid, "{receipt}: {result:?}");
            if valid {
                let expected = receipt["status"] == "0x1";
                assert_eq!(result.unwrap(), Some(expected), "{receipt}");
            }
        }
    }

    #[tokio::test]
    async fn an_overflowing_receipt_timeout_is_a_receipt_error_not_a_hang() {
        let hash = TxHash::repeat_byte(0x11);
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/"))
            .respond_with(rpc_ok(Value::Null))
            .mount(&server)
            .await;
        let rpc = TempoRpcClient::with_default_client(server.uri());

        let waited = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            rpc.wait_for_receipt(
                hash,
                std::time::Duration::MAX,
                std::time::Duration::from_millis(10),
            ),
        )
        .await
        .expect("the waiter must not loop forever");

        let err = waited.unwrap_err().to_string();
        assert!(err.contains("too large"), "{err}");
        assert!(
            err.contains("check the transaction before retrying"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn raw_call_passes_method_params_and_returns_untyped_result() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/"))
            .and(body_partial_json(json!({
                "method": "tempo_fundAddress",
                "params": ["0x0000000000000000000000000000000000000001"],
            })))
            .respond_with(rpc_ok(json!({"funded": true})))
            .mount(&server)
            .await;
        let rpc = TempoRpcClient::with_default_client(server.uri());
        let out = rpc
            .raw_call(
                "tempo_fundAddress",
                json!(["0x0000000000000000000000000000000000000001"]),
            )
            .await
            .unwrap();
        assert_eq!(out, json!({"funded": true}));
    }

    #[tokio::test]
    async fn rpc_error_body_surfaces_as_rpc_variant() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "jsonrpc": "2.0",
                "id": 1,
                "error": { "code": -32000, "message": "nonce too low" },
            })))
            .mount(&server)
            .await;
        let rpc = TempoRpcClient::with_default_client(server.uri());
        let err = rpc.gas_price().await.expect_err("must fail");
        match err {
            RpcError::Rpc { code, message } => {
                assert_eq!(code, -32000);
                assert!(message.contains("nonce too low"));
            }
            other => panic!("expected Rpc, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn http_5xx_surfaces_as_http_variant() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/"))
            .respond_with(ResponseTemplate::new(502).set_body_string("upstream"))
            .mount(&server)
            .await;
        let rpc = TempoRpcClient::with_default_client(server.uri());
        let err = rpc.chain_id().await.expect_err("must fail");
        assert!(
            matches!(&err, RpcError::Http { status: 502, body } if body == "upstream"),
            "got {err:?}"
        );
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn eth_call_from_sets_the_sender() {
        // Zone TIP-20 balance privacy: the self-read must carry `from` == owner.
        let server = MockServer::start().await;
        let from: Address = "0x00000000000000000000000000000000000000aa"
            .parse()
            .unwrap();
        Mock::given(method("POST"))
            .and(path("/"))
            .and(body_partial_json(json!({
                "method": "eth_call",
                "params": [{ "from": format!("{from:#x}") }, "latest"],
            })))
            .respond_with(rpc_ok(json!("0x1234")))
            .mount(&server)
            .await;
        let rpc = TempoRpcClient::with_default_client(server.uri());
        let to: Address = "0x00000000000000000000000000000000000000bb"
            .parse()
            .unwrap();
        let out = rpc
            .eth_call_from(from, to, &Bytes::from(vec![0xab]))
            .await
            .unwrap();
        assert_eq!(out, vec![0x12, 0x34]);
    }

    async fn drive<F: std::future::Future>(fut: F) -> F::Output {
        tokio::pin!(fut);
        loop {
            tokio::select! {
                out = &mut fut => return out,
                () = async {
                    tokio::time::advance(std::time::Duration::from_millis(10)).await;
                    tokio::task::yield_now().await;
                } => {}
            }
        }
    }

    /// `n` throttles (with an optional `Retry-After`), then a normal answer.
    async fn throttled_then_ok(n: u64, retry_after: Option<&str>) -> MockServer {
        let server = MockServer::start().await;
        let mut throttle = ResponseTemplate::new(429);
        if let Some(v) = retry_after {
            throttle = throttle.insert_header("Retry-After", v);
        }
        Mock::given(method("POST"))
            .and(path("/"))
            .respond_with(throttle)
            .up_to_n_times(n)
            .with_priority(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/"))
            .respond_with(rpc_ok(json!("0xa5bf")))
            .with_priority(2)
            .mount(&server)
            .await;
        server
    }

    /// Result of `chain_id` on a paused clock. Real sockets are in flight while
    /// the clock advances, so socket tests check results and request counts
    /// only; exact waits are checked on `RPC_RETRY` without a socket.
    async fn chain_id_of(server: &MockServer) -> Result<u64, RpcError> {
        let rpc = TempoRpcClient::with_default_client(server.uri());
        drive(rpc.chain_id()).await
    }

    /// Virtual time `RPC_RETRY` spends on `sends` throttled answers carrying
    /// `hint`, then a success; no socket, so the clock is exact.
    async fn rpc_policy_wait(sends: u32, hint: Option<std::time::Duration>) -> std::time::Duration {
        let start = tokio::time::Instant::now();
        let out: Result<u32, ()> = RPC_RETRY
            .run(
                None,
                || false,
                |n| async move {
                    if n < sends {
                        Step::Retry { err: (), hint }
                    } else {
                        Step::Done(Ok(n))
                    }
                },
            )
            .await;
        assert_eq!(out, Ok(sends));
        start.elapsed()
    }

    #[tokio::test(start_paused = true)]
    async fn rpc_retries_on_429_then_succeeds() {
        let server = throttled_then_ok(1, None).await;
        assert_eq!(chain_id_of(&server).await.unwrap(), 42_431);
        assert_eq!(server.received_requests().await.unwrap().len(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn rpc_gives_up_after_five_retries_with_the_last_429() {
        let server = throttled_then_ok(100, None).await;
        let out = chain_id_of(&server).await;
        assert!(
            matches!(out, Err(RpcError::Http { status: 429, .. })),
            "{out:?}"
        );
        assert_eq!(server.received_requests().await.unwrap().len(), 6);
    }

    /// The server must run on the test's own paused runtime so its timestamps
    /// are on the same clock as the client's wait (wiremock runs elsewhere).
    #[tokio::test(start_paused = true)]
    async fn rpc_waits_the_retry_after_hint_between_requests() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let log = seen.clone();
        tokio::spawn(async move {
            loop {
                let (mut tcp, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 8192];
                let _ = tcp.read(&mut buf).await;
                let n = {
                    let mut at = log.lock().unwrap();
                    at.push(tokio::time::Instant::now());
                    at.len()
                };
                let reply = if n == 1 {
                    "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 1\r\nConnection: close\r\nContent-Length: 0\r\n\r\n".to_string()
                } else {
                    let body = r#"{"jsonrpc":"2.0","id":1,"result":"0xa5bf"}"#;
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
                        body.len()
                    )
                };
                let _ = tcp.write_all(reply.as_bytes()).await;
            }
        });
        let rpc = TempoRpcClient::with_default_client(url);
        assert_eq!(drive(rpc.chain_id()).await.unwrap(), 42_431);
        let at = seen.lock().unwrap();
        assert_eq!(at.len(), 2);
        assert!(
            at[1] - at[0] >= std::time::Duration::from_secs(1),
            "{:?}",
            at[1] - at[0]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn rpc_policy_waits_follow_the_schedule_exactly() {
        use std::time::Duration;
        assert_eq!(rpc_policy_wait(1, None).await, Duration::from_millis(250));
        assert_eq!(
            rpc_policy_wait(5, None).await,
            Duration::from_millis(250 + 500 + 1000 + 2000 + 4000)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn rpc_policy_hint_is_waited_and_capped_at_30s() {
        use std::time::Duration;
        assert_eq!(
            rpc_policy_wait(1, Some(Duration::from_secs(7))).await,
            Duration::from_secs(7)
        );
        assert_eq!(
            rpc_policy_wait(1, Some(Duration::from_hours(1))).await,
            Duration::from_secs(30)
        );
    }

    #[tokio::test]
    async fn estimate_gas_parses_hex_u64() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/"))
            .and(body_partial_json(json!({"method": "eth_estimateGas"})))
            .respond_with(rpc_ok(json!("0x4b094"))) // 307_348 — observed Tempo testnet USDC transfer
            .mount(&server)
            .await;
        let rpc = TempoRpcClient::with_default_client(server.uri());
        let from: Address = "0x0000000000000000000000000000000000000001"
            .parse()
            .unwrap();
        let to: Address = "0x0000000000000000000000000000000000000002"
            .parse()
            .unwrap();
        let gas = rpc
            .estimate_gas(from, to, &Bytes::from_static(&[0xa9u8, 0x05, 0x9c, 0xbb]))
            .await
            .unwrap();
        assert_eq!(gas, 307_348);
    }

    #[tokio::test]
    async fn estimate_gas_rpc_error_propagates() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/"))
            .and(body_partial_json(json!({"method": "eth_estimateGas"})))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "jsonrpc": "2.0",
                "id": 1,
                "error": { "code": 3, "message": "execution reverted: ERC20: insufficient balance" },
            })))
            .mount(&server)
            .await;
        let rpc = TempoRpcClient::with_default_client(server.uri());
        let from: Address = "0x0000000000000000000000000000000000000001"
            .parse()
            .unwrap();
        let to: Address = "0x0000000000000000000000000000000000000002"
            .parse()
            .unwrap();
        let err = rpc
            .estimate_gas(from, to, &Bytes::new())
            .await
            .expect_err("revert must propagate");
        assert!(
            matches!(err, RpcError::Rpc { code: 3, .. }),
            "expected Rpc variant, got {err:?}"
        );
    }

    #[tokio::test]
    async fn sign_erc20_transfer_roundtrips_through_rpc() {
        use alloy_eips::eip2718::Decodable2718;

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(body_partial_json(json!({"method": "eth_chainId"})))
            .respond_with(rpc_ok(json!("0xa5bf"))) // 42431 testnet
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(body_partial_json(
                json!({"method": "eth_getTransactionCount"}),
            ))
            .respond_with(rpc_ok(json!("0x0")))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(body_partial_json(json!({"method": "eth_gasPrice"})))
            .respond_with(rpc_ok(json!("0x3b9aca00")))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(body_partial_json(json!({"method": "eth_estimateGas"})))
            .respond_with(rpc_ok(json!("0x4b094"))) // 307_348
            .mount(&server)
            .await;
        let signer = PrivateKeySigner::random();
        let rpc = TempoRpcClient::with_default_client(server.uri());
        let token: Address = "0x00000000000000000000000000000000000000aa"
            .parse()
            .unwrap();
        // Real-looking ERC-20 transfer calldata: selector 0xa9059cbb + 32b addr + 32b amount.
        let calldata: Bytes = [0xa9u8, 0x05, 0x9c, 0xbb]
            .into_iter()
            .chain(vec![0u8; 32 + 32])
            .collect();
        let raw = sign_erc20_transfer(&rpc, &signer, token, calldata)
            .await
            .expect("sign");
        assert!(!raw.is_empty(), "raw tx must encode to non-empty bytes");
        // Legacy tx RLP starts with list prefix 0xc0..0xf7 or 0xf8..0xff.
        assert!(
            raw[0] >= 0xc0,
            "legacy tx must be an RLP list, got first byte {:#x}",
            raw[0]
        );

        // Decode the signed envelope and assert the buffered gas limit:
        // floor(307_348 * 13 / 10) = 399_552.
        let envelope = TxEnvelope::decode_2718(&mut raw.as_slice()).expect("decode envelope");
        let TxEnvelope::Legacy(signed) = envelope else {
            panic!("expected legacy envelope");
        };
        assert_eq!(signed.tx().gas_limit, 399_552);
    }
}
