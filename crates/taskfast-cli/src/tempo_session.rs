// SPDX-License-Identifier: MIT
//! Deep Tempo chain-session module: the one seam every on-chain command goes
//! through to reach a chain and sign.
//!
//! [`ChainConnection::connect`] is the only way in. It picks the endpoint (an
//! explicit override or the deployment's proxy, by environment network or by a
//! server-issued chain id — L1 or a Tempo Zone venue), enforces the endpoint
//! guards and the env→network invariant, then asks the node its `eth_chainId`
//! and refuses any other chain, so every tx is signed for the chain that was
//! actually verified. [`ChainConnection::unlock`] then unlocks the keystore,
//! runs the wallet preflight and picks the receipt timeout, yielding a
//! [`TempoSession`] that serializes every broadcast under the exclusive
//! [`wallet_lock`].
//!
//! Every signing command opens its session in that one order, `--dry-run`
//! included: check the node, read whatever decides the answer, then unlock
//! (gh#459, `docs/adr/0005-one-signing-order.md`).
//!
//! `MockTempoRpc` (feature `test-support`, off in release builds) is an
//! in-memory node: register one for an RPC URL with `register_mock_rpc` and
//! the real commands run against it end to end.

use std::path::{Path, PathBuf};
use std::time::Duration;

#[cfg(any(test, feature = "test-support"))]
use std::collections::{HashMap, HashSet};
#[cfg(any(test, feature = "test-support"))]
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
#[cfg(any(test, feature = "test-support"))]
use std::sync::{Arc, Mutex, OnceLock};

use alloy_primitives::{Address, Bytes, TxHash, B256, U256};
use alloy_signer_local::PrivateKeySigner;
use alloy_sol_types::SolCall;
use serde_json::Value;

use taskfast_agent::chain::{decode_u256, parse_escrow_contract, parse_escrow_id, IERC20};
#[cfg(any(test, feature = "test-support"))]
use taskfast_agent::tempo_rpc::{sign_legacy_tx, signed_tx_chain_id};
use taskfast_agent::tempo_rpc::{
    sign_tx_for_chain_hashed, sign_tx_hashed, CallOutcome, RpcError, TempoRpcClient,
};
use taskfast_chains::tempo::{
    is_allowed_fee_token, is_known_network, TEMPO_MAINNET_CHAIN_ID, TEMPO_TESTNET_CHAIN_ID,
};
use taskfast_client::{NetworkConfigEntry, NetworkConfigResponse, TaskFastClient};

use crate::cmd::{resolve_duration, wallet_args, CmdError, Ctx};
use crate::wallet_lock::{self, WalletGuard};
use crate::{Environment, Network};

/// Default receipt timeouts and polling interval across all on-chain commands.
const BROADCAST_DEADLINE: Duration = Duration::from_mins(1);

pub const DEFAULT_RECEIPT_TIMEOUT_MAINNET: Duration = Duration::from_mins(3);
pub const DEFAULT_RECEIPT_TIMEOUT_TESTNET: Duration = Duration::from_mins(1);
pub const RECEIPT_POLL_INTERVAL: Duration = Duration::from_secs(2);

/// Default receipt timeout given a chain ID.
pub fn default_receipt_timeout_for_chain_id(chain_id: u64) -> Duration {
    if chain_id == TEMPO_MAINNET_CHAIN_ID {
        DEFAULT_RECEIPT_TIMEOUT_MAINNET
    } else {
        DEFAULT_RECEIPT_TIMEOUT_TESTNET
    }
}

/// Default receipt timeout given an abstract Network.
pub fn default_receipt_timeout_for_network(network: Network) -> Duration {
    match network {
        Network::Mainnet => DEFAULT_RECEIPT_TIMEOUT_MAINNET,
        Network::Testnet => DEFAULT_RECEIPT_TIMEOUT_TESTNET,
    }
}

/// Which chain a connection must reach, and where the expected chain id comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChainTarget {
    /// A server-issued chain id (escrow params, dispute signing params, a task's
    /// settlement domain): the `GET /config/network` entry advertising it, L1 or
    /// a Tempo Zone venue. The node must be on that chain.
    ChainId(i64),
    /// The deployment's entry for this network. The node must be on the chain
    /// that entry advertises.
    Network(Network),
    /// No server-issued chain: the environment's entry supplies the default
    /// proxy route, and the node must be on the chain that entry advertises.
    /// With a `--rpc-url` override nothing pins the chain, and the node's own
    /// chain id is what gets signed for (the fee flow's allowlist is keyed by
    /// it).
    Node,
}

/// Wallet + RPC flags every signing command shares (flag, env, then `Ctx` config).
#[derive(Clone, Copy, Debug, Default)]
pub struct WalletOpts<'a> {
    /// Keystore reference (path, or the form `wallet_args` accepts).
    pub keystore: Option<&'a str>,
    /// File holding the keystore password.
    pub password_file: Option<&'a Path>,
    /// Preflight: fail if the keystore's address differs.
    pub wallet_address: Option<&'a str>,
    /// Explicit RPC override instead of the deployment's proxy.
    pub rpc_url: Option<&'a str>,
    /// How long to wait for a receipt (flag > config > chain-aware default).
    pub receipt_timeout: Option<Duration>,
}

/// True when `rpc_url` is served from the same origin (scheme + host + port)
/// as this deployment's `base_url` — i.e. it is this deployment's own
/// authenticated proxy, whatever path it is mounted at (`/rpc/…` or
/// `/api/rpc/…`). Used both to gate off-host RPC routing and to decide
/// whether the authenticated reqwest client (with the `X-API-Key` default
/// header) is required for the call.
///
/// The path is deliberately irrelevant: every route on `base_url` is a
/// TaskFast route that already accepts the key, so the only boundary that
/// matters is the host — we never leak the key off-host. `Url::origin()`
/// folds in the scheme, so an `https`→`http` downgrade is a different origin
/// and is correctly rejected.
pub(crate) fn is_proxy_rpc_url(rpc_url: &str, base_url: &str) -> bool {
    match (url::Url::parse(rpc_url), url::Url::parse(base_url)) {
        // Two opaque origins are never equal, so a match here is always a
        // genuine same-host tuple origin.
        (Ok(rpc), Ok(base)) => rpc.origin() == base.origin(),
        _ => false,
    }
}

fn is_loopback_url(url: &str) -> bool {
    match url::Url::parse(url) {
        Ok(u) => matches!(
            u.host_str(),
            Some("localhost" | "127.0.0.1" | "[::1]" | "::1")
        ),
        Err(_) => false,
    }
}

/// Guard on an explicit RPC override: needs `--allow-custom-endpoints`,
/// and never plain HTTP off loopback when the target is mainnet (MITM on a
/// mainnet RPC can observe the poster wallet and inflate gas price).
pub(crate) fn validate_override_rpc_url(
    url: &str,
    network: Network,
    allow_custom: bool,
) -> Result<&str, CmdError> {
    if !allow_custom {
        return Err(CmdError::Usage(format!(
            "refusing to use custom tempo_rpc_url {url} (check --rpc-url / TEMPO_RPC_URL): pass \
             --allow-custom-endpoints (or set \
             TASKFAST_ALLOW_CUSTOM_ENDPOINTS=1) to override. The default \
             path routes RPC through `{{api_base}}/rpc/{{network}}` \
             which inherits the api_base endpoint guard.",
            url = crate::REDACTED_ENDPOINT
        )));
    }

    let is_plain_http_mainnet =
        matches!(network, Network::Mainnet) && url.starts_with("http://") && !is_loopback_url(url);
    if is_plain_http_mainnet {
        return Err(CmdError::Usage(format!(
            "refusing plain-HTTP mainnet tempo_rpc_url {url} (check --rpc-url / TEMPO_RPC_URL): MITM on a \
             mainnet RPC can observe the poster wallet and inflate gas \
             price. Use HTTPS or point at loopback for local testing.",
            url = crate::REDACTED_ENDPOINT
        )));
    }

    Ok(url)
}

fn unconfirmed_broadcast(
    label: &str,
    operation: &str,
    tx_hash: TxHash,
    status: Option<u16>,
    next: &str,
) -> CmdError {
    let status = status.map_or_else(String::new, |s| format!(" (HTTP {s})"));
    CmdError::partial(
        CmdError::Server(format!("{label}: the broadcast was not confirmed{status}")),
        crate::partial::Recovery {
            summary: format!("{label}: the broadcast was not confirmed{status}"),
            operation: operation.to_string(),
            state: "broadcast_unconfirmed",
            signed_tx_hash: format!("{tx_hash:#x}"),
            draft_id: None,
            text: format!(
                "The signed transaction {tx_hash:#x} may have been sent. Check that transaction \
                 before retrying: if it is pending, wait; if it succeeded, do not send it \
                 again. {next}"
            ),
        },
    )
}

fn unobserved_receipt(receipt_msg: &str, operation: &str, tx_hash: TxHash) -> CmdError {
    CmdError::partial(
        CmdError::Server(format!(
            "{receipt_msg} for {tx_hash:#x}: the transaction was sent but its receipt was not \
             observed"
        )),
        crate::partial::Recovery {
            summary: format!(
                "{receipt_msg} for {tx_hash:#x}: the transaction was sent but its receipt was not \
                 observed"
            ),
            operation: operation.to_string(),
            state: "receipt_unobserved",
            signed_tx_hash: format!("{tx_hash:#x}"),
            draft_id: None,
            text: "Check that transaction before retrying: if it is pending, wait; if it \
                   succeeded, do not send it again"
                .to_string(),
        },
    )
}

const FEE_NEXT: &str = "If it succeeded, use its hash as the submission fee voucher \
     (`taskfast fee retry <task_id> --submission-fee-voucher <hash>`) instead of paying again";

enum BroadcastError {
    BeforeSend(RpcError),
    Refused(CmdError),
    Unconfirmed(TxHash, Option<u16>),
}

impl From<RpcError> for BroadcastError {
    fn from(error: RpcError) -> Self {
        Self::BeforeSend(error)
    }
}

/// A signed fee transfer that nothing has sent. No `Debug`: whoever holds
/// `raw` can send it.
pub(crate) struct SignedFeeTransfer {
    pub(crate) raw: Bytes,
    pub(crate) hash: TxHash,
    pub(crate) keystore: Option<PathBuf>,
    _lock: Option<WalletGuard>,
}

type BeforeSend<'a> = &'a mut (dyn FnMut(TxHash) -> Result<(), CmdError> + Send);

/// Outcome of a send that runs a guard inside the wallet lock.
#[derive(Debug)]
pub enum Guarded<T> {
    /// The guard refused; nothing was sent.
    Refused(CmdError),
    /// The guard passed and the send failed.
    Failed(T),
}

impl Guarded<CmdError> {
    /// The underlying error, whichever stage produced it.
    pub fn into_error(self) -> CmdError {
        match self {
            Self::Refused(e) | Self::Failed(e) => e,
        }
    }
}

/// Why [`TempoSession::send_transaction_and_wait_typed`] failed.
#[derive(Debug)]
pub(crate) enum WaitFailure {
    /// The signed transaction may have reached the chain even though no
    /// acknowledgement arrived.
    BroadcastUnconfirmed {
        tx_hash: TxHash,
        label: String,
        operation: String,
        status: Option<u16>,
    },
    /// The transaction was broadcast, but its receipt was not observed.
    ReceiptUnobserved {
        tx_hash: TxHash,
        receipt_msg: String,
        operation: String,
    },
    /// Any other failure: before the send, or an on-chain revert.
    Other(CmdError),
}

/// One entry of `GET /config/network`, selected for a [`ChainTarget`].
struct Selected {
    entry: NetworkConfigEntry,
    name: String,
    /// The chain the node must report; `None` when nothing server-side pins it.
    expected: Option<u64>,
}

fn chain_id_mismatch(message: impl Into<String>) -> CmdError {
    CmdError::Validation {
        code: "chain_id_mismatch".into(),
        message: message.into(),
    }
}

/// Chain coordinates of a task's escrow, validated against the server's
/// `settlement_domain` (venue-scoped, so a zone escrow is addressed correctly, gh#111).
pub(crate) struct EscrowTarget {
    pub contract: Address,
    pub escrow_id: B256,
    pub chain_id: i64,
}

/// `what_next` finishes the `escrow_not_initialized` message ("nothing to resolve").
pub(crate) fn chain_target(
    task: &taskfast_client::api::types::TaskDetail,
    what_next: &str,
) -> Result<EscrowTarget, CmdError> {
    let raw_escrow_id = task
        .escrow_id
        .as_ref()
        .map(|e| e.to_string())
        .ok_or_else(|| CmdError::Validation {
            code: "escrow_not_initialized".into(),
            message: format!(
                "task has no escrow_id (escrow not initialized, or you are not a party \
                 to this task); {what_next}"
            ),
        })?;
    // No readiness fallback: the global domain is the L1 venue, wrong for a zone task.
    let domain = task
        .settlement_domain
        .as_ref()
        .ok_or_else(|| CmdError::Validation {
            code: "settlement_domain_unavailable".into(),
            message: "task has no settlement_domain (venue unresolvable or suspended); \
                      refusing to guess the escrow contract"
                .into(),
        })?;
    let chain_id = domain.chain_id;
    let contract = parse_escrow_contract(
        "settlement_domain verifying_contract",
        &domain.verifying_contract.to_string(),
    )
    .map_err(CmdError::Decode)?;
    let escrow_id = parse_escrow_id(&raw_escrow_id).map_err(CmdError::Decode)?;
    Ok(EscrowTarget {
        contract,
        escrow_id,
        chain_id,
    })
}

pub(crate) fn chain_read_err(what: &str, e: impl std::fmt::Display) -> CmdError {
    CmdError::Server(format!("chain read `{what}` failed: {e}"))
}

pub(crate) fn chain_id_u64(chain_id: i64, what: &str) -> Result<u64, CmdError> {
    u64::try_from(chain_id)
        .map_err(|_| CmdError::Decode(format!("{what} chain_id={chain_id} is negative")))
}

/// `fetch_network_config` failures keep their variant (`RateLimited`,
/// `Network`, …) instead of being flattened into `Server`; only the
/// deployment-fault cases gain the base URL for context.
fn config_err(e: taskfast_client::Error) -> CmdError {
    match e {
        // The endpoint is public infrastructure: an auth or validation refusal
        // there is a deployment fault, not a credential the operator can fix.
        taskfast_client::Error::Auth(_) | taskfast_client::Error::Validation { .. } => {
            CmdError::Server(format!(
                "fetch network config from {} (check --api-base / TASKFAST_API): {e}",
                crate::REDACTED_ENDPOINT
            ))
        }
        taskfast_client::Error::Server(m) => CmdError::Server(format!(
            "fetch network config from {} (check --api-base / TASKFAST_API): {m}",
            crate::REDACTED_ENDPOINT
        )),
        other => other.into(),
    }
}

/// Env→network invariant over an already-fetched `GET /config/network`
/// (AGENTS.md: a transitional client-side exception, kept here so it has one
/// home). Bypassed for [`Environment::Local`] and `--allow-custom-endpoints`.
///
/// **Default: warn-only.** Today's deployments still advertise multiple
/// networks in one response (server-side one-network-per-deployment tracked in
/// #62). Set `TASKFAST_STRICT_ENV_NETWORK=1` to fail-closed instead.
pub(crate) fn enforce_network_invariant(
    ctx: &Ctx,
    cfg: &NetworkConfigResponse,
) -> Result<(), CmdError> {
    if network_invariant_bypassed(ctx) {
        return Ok(());
    }
    let strict = std::env::var("TASKFAST_STRICT_ENV_NETWORK")
        .is_ok_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
    let mut advertised: Vec<String> = cfg.networks.keys().cloned().collect();
    advertised.sort();
    check_network_invariant(ctx.environment, &advertised, strict)
}

/// Whether the env→network invariant is bypassed for this run, in which case
/// `GET /config/network` need not even be fetched for it.
pub(crate) fn network_invariant_bypassed(ctx: &Ctx) -> bool {
    ctx.allow_custom_endpoints || ctx.environment == Environment::Local
}

/// Pure-logic core of [`enforce_network_invariant`], split out so the strict /
/// warn branches are unit-testable without a wiremock server.
fn check_network_invariant(
    env: Environment,
    advertised: &[String],
    strict: bool,
) -> Result<(), CmdError> {
    let expected = env.network().as_str();
    if advertised.len() == 1 && advertised[0] == expected {
        return Ok(());
    }
    if strict {
        return Err(CmdError::Server(format!(
            "deployment at {} (check --api-base / TASKFAST_API) advertises networks {advertised:?}; env {} requires \
             exactly [{expected}]. Server-side fix tracked in issue #62. Unset \
             TASKFAST_STRICT_ENV_NETWORK or pass --allow-custom-endpoints to bypass.",
            crate::REDACTED_ENDPOINT,
            env.as_str(),
        )));
    }
    tracing::warn!(
        env = env.as_str(),
        expected = expected,
        advertised = ?advertised,
        "deployment advertises a different network shape than env requires; \
         server-side fix tracked in issue #62. Set TASKFAST_STRICT_ENV_NETWORK=1 \
         to fail-closed."
    );
    Ok(())
}

/// The deployment's entry for `network`, after the env→network invariant.
fn network_entry(
    ctx: &Ctx,
    cfg: &NetworkConfigResponse,
    network: Network,
) -> Result<Selected, CmdError> {
    enforce_network_invariant(ctx, cfg)?;
    let name = network.as_str();
    let entry = cfg.entry(name).map_err(|e| {
        CmdError::Server(format!(
            "deployment at {} (check --api-base / TASKFAST_API) does not advertise network \
             `{name}`: {e}",
            crate::REDACTED_ENDPOINT
        ))
    })?;
    Ok(Selected {
        entry: entry.clone(),
        name: name.to_string(),
        expected: None,
    })
}

/// Unlock the keystore and run the wallet-address preflight: flag > env >
/// config for every input. `purpose` names the flow in the "missing
/// --keystore" error. Returns the resolved keystore path too, since the
/// session's wallet lock is keyed off it.
pub fn load_wallet(
    ctx: &Ctx,
    wallet: &WalletOpts<'_>,
    purpose: &str,
) -> Result<(PrivateKeySigner, Option<PathBuf>), CmdError> {
    let keystore_path =
        wallet_args::resolve_keystore_path(wallet.keystore, ctx.keystore_path.as_deref());
    let signer = wallet_args::load_signer_and_validate(
        keystore_path.as_deref(),
        wallet.password_file,
        wallet.wallet_address.or(ctx.wallet_address.as_deref()),
        purpose,
    )?;
    Ok((signer, keystore_path))
}

/// A chain endpoint chosen and guarded, before any node I/O.
#[derive(Clone, Debug)]
pub struct ChainConnection {
    backend: TempoRpcBackend,
    rpc_url: String,
    entry: Option<NetworkConfigEntry>,
    /// The chain the node must report when a server-issued or advertised
    /// value pins it; `None` trusts the node's own answer.
    expected: Option<u64>,
    /// The chain id the node reported and that every tx is signed for.
    chain_id: Option<u64>,
}

impl ChainConnection {
    /// Pick the RPC endpoint for `target` and run the endpoint guards.
    ///
    /// * `--rpc-url` override: the `validate_override_rpc_url` guard (needs
    ///   `--allow-custom-endpoints`; HTTPS on mainnet).
    /// * otherwise the selected entry's proxy URL, which must be same-host
    ///   with `api_base` so the API key never leaves the deployment.
    /// * [`ChainTarget::Node`] with an override consults no deployment at all,
    ///   so it needs no TaskFast credentials.
    /// * [`ChainTarget::ChainId`] always consults the deployment, override or
    ///   not, `--dry-run` included: a server-issued chain id is only fit to
    ///   sign for if the deployment advertises it, and never when it is (or
    ///   is advertised as) the opposite L1 network; dry-run still signs.
    ///
    /// Makes no node request: [`Self::connect`] adds the node check, and is
    /// the only way a caller outside this module reaches a connection.
    async fn resolve(
        ctx: &Ctx,
        client: &TaskFastClient,
        rpc_override: Option<&str>,
        target: ChainTarget,
    ) -> Result<Self, CmdError> {
        // The endpoint guard is pure: refuse an unvetted override before any
        // request to the deployment.
        if let Some(url) = rpc_override {
            // Mainnet rules (HTTPS off loopback) whenever the run itself is
            // mainnet or the chain is the mainnet L1: a mainnet Tempo Zone's
            // chain id is not in the policy table, so the run's network has
            // to vouch for it.
            let policy = match target {
                ChainTarget::ChainId(chain_id)
                    if chain_id_u64(chain_id, "server-issued")? == TEMPO_MAINNET_CHAIN_ID =>
                {
                    Network::Mainnet
                }
                _ => ctx.environment.network(),
            };
            validate_override_rpc_url(url, policy, ctx.allow_custom_endpoints)?;
        }
        let selected: Option<Selected> = match target {
            // An explicit node is the whole answer: no deployment lookup.
            ChainTarget::Node if rpc_override.is_some() => None,
            _ => {
                let cfg = client.fetch_network_config().await.map_err(config_err)?;
                match target {
                    ChainTarget::ChainId(chain_id) => {
                        enforce_network_invariant(ctx, cfg)?;
                        let expected = chain_id_u64(chain_id, "server-issued")?;
                        let network = ctx.environment.network();
                        // Never the opposite L1 network, by chain id or by
                        // the name of the entry advertising it. That is all
                        // the CLI can tell apart: a Tempo Zone venue has its
                        // own chain id that says which L1 it sits on only
                        // through the deployment's entry for it.
                        let opposite_l1 = match network {
                            Network::Mainnet => ("testnet", TEMPO_TESTNET_CHAIN_ID),
                            Network::Testnet => ("mainnet", TEMPO_MAINNET_CHAIN_ID),
                        };
                        if expected == opposite_l1.1 {
                            return Err(chain_id_mismatch(format!(
                                "the server issued chain_id={chain_id}, the opposite L1 \
                                 network's chain, for a `{}` run; refusing to sign or send",
                                network.as_str()
                            )));
                        }
                        // The configured network's own entry when it is the one
                        // on that chain; otherwise whoever advertises the chain.
                        Some(match cfg.entry(network.as_str()) {
                            Ok(entry) if entry.chain_id == chain_id => Selected {
                                entry: entry.clone(),
                                name: network.as_str().to_string(),
                                expected: Some(expected),
                            },
                            _ => {
                                let (name, entry) =
                                    cfg.entry_by_chain_id(chain_id).map_err(|_| {
                                        chain_id_mismatch(format!(
                                        "the server issued chain_id={chain_id} but the deployment \
                                         at {} (check --api-base / TASKFAST_API) advertises no \
                                         such chain; refusing to sign or send",
                                        crate::REDACTED_ENDPOINT
                                    ))
                                    })?;
                                if name == opposite_l1.0 {
                                    return Err(chain_id_mismatch(format!(
                                        "the server issued chain_id={chain_id}, advertised as \
                                         `{name}` by the deployment at {} (check --api-base / \
                                         TASKFAST_API): the opposite L1 network for a `{}` run; \
                                         refusing to sign or send",
                                        crate::REDACTED_ENDPOINT,
                                        network.as_str()
                                    )));
                                }
                                Selected {
                                    entry: entry.clone(),
                                    name: name.to_string(),
                                    expected: Some(expected),
                                }
                            }
                        })
                    }
                    ChainTarget::Network(network) => {
                        let s = network_entry(ctx, cfg, network)?;
                        let expected = chain_id_u64(s.entry.chain_id, "advertised")?;
                        Some(Selected {
                            expected: Some(expected),
                            ..s
                        })
                    }
                    // Only the proxy route is consulted, but through it the
                    // node must still be on the chain the entry advertises:
                    // a proxy misrouted to another network's node (same token
                    // addresses, real funds) must not pass.
                    ChainTarget::Node => {
                        let s = network_entry(ctx, cfg, ctx.environment.network())?;
                        let expected = chain_id_u64(s.entry.chain_id, "advertised")?;
                        Some(Selected {
                            expected: Some(expected),
                            ..s
                        })
                    }
                }
            }
        };
        let rpc_url = match (rpc_override, selected.as_ref()) {
            (Some(url), _) => url.to_string(),
            (None, Some(s)) => {
                if !is_proxy_rpc_url(&s.entry.rpc_url, ctx.base_url()) {
                    return Err(CmdError::Server(format!(
                        "deployment at {} returned rpc_url {} for network `{}`, which is not on \
                         the same host (check --api-base / TASKFAST_API). Refusing to route RPC \
                         traffic off-host.",
                        crate::REDACTED_ENDPOINT,
                        crate::REDACTED_ENDPOINT,
                        s.name
                    )));
                }
                s.entry.rpc_url.clone()
            }
            // `selected` is `None` only for `Node` + override, matched above.
            (None, None) => {
                return Err(CmdError::Usage(
                    "no RPC endpoint: pass --rpc-url or run against a deployment".into(),
                ));
            }
        };
        let backend = TempoRpcBackend::for_url(ctx, client, &rpc_url)?;
        Ok(Self {
            backend,
            rpc_url,
            entry: selected.as_ref().map(|s| s.entry.clone()),
            expected: selected.and_then(|s| s.expected),
            chain_id: None,
        })
    }

    /// Choose the endpoint behind the guards, then [`Self::verify_node`] it.
    pub async fn connect(
        ctx: &Ctx,
        client: &TaskFastClient,
        rpc_override: Option<&str>,
        target: ChainTarget,
    ) -> Result<Self, CmdError> {
        Self::resolve(ctx, client, rpc_override, target)
            .await?
            .verify_node()
            .await
    }

    /// RPC URL this connection talks to.
    pub fn rpc_url(&self) -> &str {
        &self.rpc_url
    }

    /// The `GET /config/network` entry the endpoint was selected from, when a
    /// deployment was consulted.
    pub fn entry(&self) -> Option<&NetworkConfigEntry> {
        self.entry.as_ref()
    }

    /// Ask the node its `eth_chainId`, refuse a chain other than the expected
    /// one, and pin the answer as the chain id every tx is signed for.
    pub async fn verify_node(self) -> Result<Self, CmdError> {
        let node_chain = self.backend.chain_id().await.map_err(|e| {
            CmdError::Server(format!(
                "eth_chainId from {} (check --rpc-url / TEMPO_RPC_URL, or --api-base / \
                 TASKFAST_API): {}",
                crate::REDACTED_ENDPOINT,
                rpc_failure(&e)
            ))
        })?;
        if let Some(expected) = self.expected {
            if node_chain != expected {
                return Err(chain_id_mismatch(format!(
                    "RPC node {} (check --rpc-url / TEMPO_RPC_URL, or --api-base / \
                     TASKFAST_API) reports chain_id={node_chain} but this operation targets \
                     chain_id={expected}; refusing to sign or send",
                    crate::REDACTED_ENDPOINT
                )));
            }
        }
        Ok(Self {
            chain_id: Some(node_chain),
            ..self
        })
    }

    /// Open the wallet on this connection: unlock the keystore, run the
    /// wallet-address preflight and pick the receipt timeout (flag > config >
    /// chain-aware default).
    ///
    /// Asks the node nothing. Build the connection with [`Self::connect`],
    /// which checks the node, so every signing command opens its session in
    /// one order: node, then whatever reads the decision needs, then wallet.
    /// `ctx` is borrowed rather than stored: a `Ctx` inside a `Debug` type
    /// would carry the API key into every trace.
    pub fn unlock(
        self,
        ctx: &Ctx,
        wallet: &WalletOpts<'_>,
        purpose: &str,
    ) -> Result<TempoSession, CmdError> {
        let (signer, keystore_path) = load_wallet(ctx, wallet, purpose)?;
        Ok(self.session(ctx, wallet, signer, keystore_path))
    }

    fn session(
        self,
        ctx: &Ctx,
        wallet: &WalletOpts<'_>,
        signer: PrivateKeySigner,
        keystore_path: Option<PathBuf>,
    ) -> TempoSession {
        let default = self.chain_id.map_or_else(
            || default_receipt_timeout_for_network(ctx.environment.network()),
            default_receipt_timeout_for_chain_id,
        );
        TempoSession {
            receipt_timeout: resolve_duration(wallet.receipt_timeout, ctx.receipt_timeout, default),
            chain: self,
            signer,
            keystore_path,
        }
    }

    /// View call (`eth_call` with no explicit sender).
    pub async fn eth_call(&self, to: Address, calldata: &Bytes) -> Result<Vec<u8>, RpcError> {
        self.backend.eth_call(None, to, calldata).await
    }

    pub async fn eth_call_checked(
        &self,
        to: Address,
        calldata: &Bytes,
    ) -> Result<CallOutcome, RpcError> {
        self.backend.eth_call_checked(to, calldata).await
    }

    /// Raw JSON-RPC passthrough.
    pub async fn raw_call(&self, method: &str, params: Value) -> Result<Value, RpcError> {
        self.backend.raw_call(method, params).await
    }

    /// Timestamp of the node's latest block, the clock the escrow contracts
    /// compare against.
    pub async fn latest_block_timestamp(&self) -> Result<U256, CmdError> {
        let block = self
            .raw_call("eth_getBlockByNumber", serde_json::json!(["latest", false]))
            .await
            .map_err(|e| chain_read_err("eth_getBlockByNumber", rpc_failure(&e)))?;
        block["timestamp"]
            .as_str()
            .and_then(|t| <U256 as std::str::FromStr>::from_str(t).ok())
            .ok_or_else(|| CmdError::Decode("latest block has no readable timestamp".into()))
    }

    /// The node's chain id, once [`Self::verify_node`] has pinned it.
    pub fn chain_id(&self) -> Option<u64> {
        self.chain_id
    }
}

/// Deep session wrapping a signer, keystore file lock, and RPC transport.
#[derive(Clone, Debug)]
pub struct TempoSession {
    chain: ChainConnection,
    signer: PrivateKeySigner,
    keystore_path: Option<PathBuf>,
    receipt_timeout: Duration,
}

impl TempoSession {
    /// Create a new session with a live RPC client.
    ///
    /// Deprecated: the caller vouches for the node, nothing pins its chain id
    /// and the endpoint guards are skipped. Build sessions through
    /// [`ChainConnection::connect`] + [`ChainConnection::unlock`].
    #[deprecated(
        since = "1.0.0",
        note = "unpinned chain id; use ChainConnection::connect + unlock"
    )]
    pub fn new(
        signer: PrivateKeySigner,
        keystore_path: Option<PathBuf>,
        rpc: TempoRpcClient,
        receipt_timeout: Duration,
    ) -> Self {
        Self {
            chain: ChainConnection {
                backend: TempoRpcBackend::Client(rpc),
                rpc_url: String::new(),
                entry: None,
                expected: None,
                chain_id: None,
            },
            signer,
            keystore_path,
            receipt_timeout,
        }
    }

    /// Create a new session with an in-process mock adapter for testing.
    #[cfg(test)]
    pub fn from_mock(
        signer: PrivateKeySigner,
        keystore_path: Option<PathBuf>,
        mock: Arc<MockTempoRpc>,
        receipt_timeout: Duration,
    ) -> Self {
        Self {
            chain: ChainConnection {
                backend: TempoRpcBackend::Mock(mock),
                rpc_url: String::new(),
                entry: None,
                expected: None,
                chain_id: None,
            },
            signer,
            keystore_path,
            receipt_timeout,
        }
    }

    pub fn signer(&self) -> &PrivateKeySigner {
        &self.signer
    }

    pub fn address(&self) -> Address {
        self.signer.address()
    }

    /// View call on the session's verified chain (`eth_call`, no sender).
    pub async fn eth_call(&self, to: Address, calldata: &Bytes) -> Result<Vec<u8>, RpcError> {
        self.chain.eth_call(to, calldata).await
    }

    pub async fn eth_call_checked(
        &self,
        to: Address,
        calldata: &Bytes,
    ) -> Result<CallOutcome, RpcError> {
        self.chain.eth_call_checked(to, calldata).await
    }

    /// Raw JSON-RPC passthrough on the session's verified chain.
    pub async fn raw_call(&self, method: &str, params: Value) -> Result<Value, RpcError> {
        self.chain.raw_call(method, params).await
    }

    /// Read-only call impersonating an explicit sender (TIP-20 privacy compliance).
    pub async fn eth_call_from(
        &self,
        from: Address,
        to: Address,
        calldata: &Bytes,
    ) -> Result<Vec<u8>, CmdError> {
        self.chain
            .backend
            .eth_call(Some(from), to, calldata)
            .await
            .map_err(|e| CmdError::Server(format!("eth_call: {}", rpc_failure(&e))))
    }

    /// Query ERC-20 balance for an account.
    pub async fn erc20_balance_of(
        &self,
        token: Address,
        account: Address,
    ) -> Result<U256, CmdError> {
        let calldata: Bytes = IERC20::balanceOfCall { account }.abi_encode().into();
        let raw = self.eth_call_from(account, token, &calldata).await?;
        decode_u256(&raw).map_err(CmdError::Decode)
    }

    /// Timestamp of the node's latest block, the clock the escrow contracts
    /// compare against.
    pub async fn latest_block_timestamp(&self) -> Result<U256, CmdError> {
        self.chain.latest_block_timestamp().await
    }

    /// Query ERC-20 allowance for (owner, spender).
    pub async fn erc20_allowance(
        &self,
        token: Address,
        owner: Address,
        spender: Address,
    ) -> Result<U256, CmdError> {
        let calldata: Bytes = IERC20::allowanceCall { owner, spender }.abi_encode().into();
        let raw = self.eth_call_from(owner, token, &calldata).await?;
        decode_u256(&raw).map_err(CmdError::Decode)
    }

    /// Send a mutating transaction under the exclusive wallet lock without
    /// waiting for receipt, signed for the pinned chain id.
    pub async fn send_transaction(&self, to: Address, calldata: Bytes) -> Result<TxHash, CmdError> {
        self.send_transaction_for(self.chain.chain_id, to, calldata, "transaction", "", None)
            .await
    }

    /// [`Self::send_transaction`] signed for `chain_id` when the caller
    /// checked something against it (the fee flow's allowlist).
    async fn send_transaction_for(
        &self,
        chain_id: Option<u64>,
        to: Address,
        calldata: Bytes,
        operation: &str,
        next: &str,
        before_send: Option<BeforeSend<'_>>,
    ) -> Result<TxHash, CmdError> {
        let _guard = self.acquire_lock_async().await?;
        self.broadcast(to, calldata, chain_id, before_send)
            .await
            .map_err(|e| match e {
                BroadcastError::Refused(error) => error,
                BroadcastError::Unconfirmed(tx_hash, status) => {
                    unconfirmed_broadcast("tempo rpc", operation, tx_hash, status, next)
                }
                BroadcastError::BeforeSend(error) => {
                    CmdError::Server(format!("tempo rpc: {}", rpc_failure(&error)))
                }
            })
    }

    /// Send a mutating transaction under the exclusive wallet lock and wait for receipt.
    pub async fn send_transaction_and_wait(
        &self,
        to: Address,
        calldata: Bytes,
        action: &str,
        revert_suffix: Option<&str>,
    ) -> Result<TxHash, CmdError> {
        self.send_transaction_and_wait_typed(to, calldata, action, revert_suffix)
            .await
            .map_err(Self::render)
    }

    fn render(failure: WaitFailure) -> CmdError {
        match failure {
            WaitFailure::BroadcastUnconfirmed {
                tx_hash,
                label,
                operation,
                status,
            } => unconfirmed_broadcast(&label, &operation, tx_hash, status, ""),
            WaitFailure::ReceiptUnobserved {
                tx_hash,
                receipt_msg,
                operation,
            } => unobserved_receipt(&receipt_msg, &operation, tx_hash),
            WaitFailure::Other(error) => error,
        }
    }

    /// [`Self::send_transaction_and_wait`], keeping the transaction hash typed
    /// when the broadcast went out but its receipt was not observed.
    pub(crate) async fn send_transaction_and_wait_typed(
        &self,
        to: Address,
        calldata: Bytes,
        action: &str,
        revert_suffix: Option<&str>,
    ) -> Result<TxHash, WaitFailure> {
        self.send_guarded_typed(to, calldata, action, revert_suffix, || async { Ok(()) })
            .await
            .map_err(|e| match e {
                Guarded::Refused(error) => WaitFailure::Other(error),
                Guarded::Failed(failure) => failure,
            })
    }

    /// [`Self::send_transaction_and_wait`] that runs `guard` once the wallet
    /// lock is held, just before the transaction is sent. A refusal from the
    /// guard means nothing was sent.
    pub async fn send_transaction_and_wait_guarded<F, Fut>(
        &self,
        to: Address,
        calldata: Bytes,
        action: &str,
        revert_suffix: Option<&str>,
        guard: F,
    ) -> Result<TxHash, Guarded<CmdError>>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<(), CmdError>>,
    {
        self.send_guarded_typed(to, calldata, action, revert_suffix, guard)
            .await
            .map_err(|e| match e {
                Guarded::Refused(error) => Guarded::Refused(error),
                Guarded::Failed(failure) => Guarded::Failed(Self::render(failure)),
            })
    }

    pub(crate) async fn send_guarded_typed<F, Fut>(
        &self,
        to: Address,
        calldata: Bytes,
        action: &str,
        revert_suffix: Option<&str>,
        guard: F,
    ) -> Result<TxHash, Guarded<WaitFailure>>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<(), CmdError>>,
    {
        let _lock = self
            .acquire_lock_async()
            .await
            .map_err(|e| Guarded::Failed(WaitFailure::Other(e)))?;
        guard().await.map_err(Guarded::Refused)?;
        self.send_locked_typed(to, calldata, action, revert_suffix)
            .await
            .map_err(Guarded::Failed)
    }

    async fn send_locked_typed(
        &self,
        to: Address,
        calldata: Bytes,
        action: &str,
        revert_suffix: Option<&str>,
    ) -> Result<TxHash, WaitFailure> {
        let (broadcast_msg, receipt_msg, tx_prefix) = if action.is_empty() {
            (
                "broadcast failed".to_string(),
                "receipt".to_string(),
                "tx".to_string(),
            )
        } else {
            (
                format!("{action} broadcast failed"),
                format!("{action} receipt"),
                format!("{action} tx"),
            )
        };
        let tx_hash = self
            .broadcast(to, calldata, self.chain.chain_id, None)
            .await
            .map_err(|e| match e {
                BroadcastError::Refused(error) => WaitFailure::Other(error),
                BroadcastError::Unconfirmed(tx_hash, status) => WaitFailure::BroadcastUnconfirmed {
                    tx_hash,
                    status,
                    label: broadcast_msg.clone(),
                    operation: crate::partial::operation_slug(action),
                },
                BroadcastError::BeforeSend(error) => WaitFailure::Other(CmdError::Server(format!(
                    "{broadcast_msg}: {}",
                    rpc_failure(&error)
                ))),
            })?;
        let ok =
            self.wait_for_receipt(tx_hash)
                .await
                .map_err(|_| WaitFailure::ReceiptUnobserved {
                    tx_hash,
                    receipt_msg: receipt_msg.clone(),
                    operation: crate::partial::operation_slug(action),
                })?;
        if !ok {
            let suffix = revert_suffix.unwrap_or("");
            return Err(WaitFailure::Other(CmdError::Server(format!(
                "{tx_prefix} {tx_hash:#x} reverted on-chain{suffix}"
            ))));
        }
        Ok(tx_hash)
    }

    /// Unified ERC-20 allowance check: checks current allowance and sends `approve` if needed.
    pub async fn ensure_allowance(
        &self,
        token: Address,
        spender: Address,
        required: U256,
    ) -> Result<Option<TxHash>, CmdError> {
        self.ensure_allowance_checked(token, spender, required, || async { Ok(()) })
            .await
    }

    /// [`Self::ensure_allowance`] that runs `before_approve` inside the wallet
    /// lock, just before `approve` is sent, so a check that must hold at send
    /// time cannot go stale during the lookup or while waiting for the lock.
    pub async fn ensure_allowance_checked<F, Fut>(
        &self,
        token: Address,
        spender: Address,
        required: U256,
        before_approve: F,
    ) -> Result<Option<TxHash>, CmdError>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<(), CmdError>>,
    {
        self.ensure_allowance_recording(token, spender, required, before_approve, &mut None)
            .await
    }

    /// [`Self::ensure_allowance_checked`] that records the confirmed `approve`
    /// hash in `approved` even when the allowance read-back then fails.
    pub async fn ensure_allowance_recording<F, Fut>(
        &self,
        token: Address,
        spender: Address,
        required: U256,
        before_approve: F,
        approved: &mut Option<TxHash>,
    ) -> Result<Option<TxHash>, CmdError>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<(), CmdError>>,
    {
        let current_allowance = self.erc20_allowance(token, self.address(), spender).await?;
        if current_allowance >= required {
            return Ok(None);
        }
        let approve_calldata: Bytes = IERC20::approveCall {
            spender,
            amount: required,
        }
        .abi_encode()
        .into();
        let approve_hash = self
            .send_transaction_and_wait_guarded(
                token,
                approve_calldata,
                "approve",
                None,
                before_approve,
            )
            .await
            .map_err(Guarded::into_error)?;
        *approved = Some(approve_hash);
        let new_allowance = self.erc20_allowance(token, self.address(), spender).await?;
        if new_allowance < required {
            return Err(CmdError::Server(format!(
                "allowance still {new_allowance} after approve tx {approve_hash:#x} (needed {required})"
            )));
        }
        Ok(Some(approve_hash))
    }

    /// Sign and broadcast an ERC-20 submission-fee transfer under the per-wallet lock.
    ///
    /// Refuses to sign if the chain ID is not a known Tempo or local-dev network
    /// (unless `--allow-custom-endpoints` is active), or if the token is not on
    /// the PathUSD allowlist for that chain (AGENTS.md: a deliberate client-side
    /// guard against a compromised server steering the fee elsewhere).
    pub async fn send_fee_transfer(
        &self,
        ctx: &Ctx,
        token_address_str: &str,
        calldata: Bytes,
    ) -> Result<TxHash, CmdError> {
        self.send_fee_transfer_with_recovery(ctx, token_address_str, calldata, FEE_NEXT)
            .await
    }

    /// [`Self::send_fee_transfer`] with the caller's own recovery sentence for
    /// an unconfirmed broadcast, for commands where `fee retry` does not apply.
    pub async fn send_fee_transfer_with_recovery(
        &self,
        ctx: &Ctx,
        token_address_str: &str,
        calldata: Bytes,
        recovery: &str,
    ) -> Result<TxHash, CmdError> {
        self.send_checked_fee_transfer(ctx, token_address_str, calldata, recovery, None)
            .await
    }

    pub(crate) async fn send_fee_transfer_recorded(
        &self,
        ctx: &Ctx,
        token_address_str: &str,
        calldata: Bytes,
        before_send: BeforeSend<'_>,
    ) -> Result<TxHash, CmdError> {
        self.send_checked_fee_transfer(ctx, token_address_str, calldata, "", Some(before_send))
            .await
    }

    async fn send_checked_fee_transfer(
        &self,
        ctx: &Ctx,
        token_address_str: &str,
        calldata: Bytes,
        recovery: &str,
        before_send: Option<BeforeSend<'_>>,
    ) -> Result<TxHash, CmdError> {
        let (token_address, chain_id) = self.check_fee_transfer(ctx, token_address_str).await?;

        // Signed for the chain id the allowlist was checked against, even on
        // the unpinned (`TempoSession::new`) path.
        self.send_transaction_for(
            Some(chain_id),
            token_address,
            calldata,
            "fee_transfer",
            recovery,
            before_send,
        )
        .await
    }

    /// The token, chain id and allowlist guards of every fee transfer this
    /// session signs.
    async fn check_fee_transfer(
        &self,
        ctx: &Ctx,
        token_address_str: &str,
    ) -> Result<(Address, u64), CmdError> {
        let token_address: Address = token_address_str.parse().map_err(|e| {
            CmdError::Server(format!(
                "server returned invalid token_address `{token_address_str}`: {e}"
            ))
        })?;
        let chain_id = match self.chain.chain_id {
            Some(id) => id,
            None => self.chain.backend.chain_id().await.map_err(|e| {
                CmdError::Server(format!("tempo rpc eth_chainId: {}", rpc_failure(&e)))
            })?,
        };
        if !ctx.allow_custom_endpoints && !is_known_network(chain_id) {
            return Err(CmdError::Validation {
                code: "unknown_chain".into(),
                message: format!(
                    "RPC reports chain_id={chain_id} which is not a known Tempo or \
                     local-dev network; refusing to sign. Pass --allow-custom-endpoints \
                     to override."
                ),
            });
        }
        if !is_allowed_fee_token(chain_id, token_address_str) {
            return Err(CmdError::Validation {
                code: "fee_token_not_allowed".into(),
                message: format!(
                    "server returned token_address {token_address_str} which is not on the PathUSD \
                     allowlist for chain_id={chain_id}. Refusing to sign — this would \
                     redirect your fee transfer to an arbitrary ERC-20 contract."
                ),
            });
        }

        eprintln!(
            "taskfast: signing submission-fee transfer — token={} chain_id={}",
            token_address_str, chain_id
        );
        Ok((token_address, chain_id))
    }

    /// Sign a submission-fee transfer and send nothing. The returned transfer
    /// holds the wallet lock: drop it once whoever sends it has answered, so
    /// no other command signs the same nonce first.
    pub(crate) async fn sign_fee_transfer(
        &self,
        ctx: &Ctx,
        token_address_str: &str,
        calldata: Bytes,
    ) -> Result<SignedFeeTransfer, CmdError> {
        let (token_address, chain_id) = self.check_fee_transfer(ctx, token_address_str).await?;
        let lock = match self.keystore_path.clone() {
            Some(path) => Some(wallet_lock::acquire_off_executor(path).await?),
            None => None,
        };
        let (hash, raw) = self
            .chain
            .backend
            .sign(&self.signer, token_address, calldata, chain_id)
            .await
            .map_err(|e| CmdError::Server(format!("tempo rpc: {}", rpc_failure(&e))))?;
        Ok(SignedFeeTransfer {
            raw: raw.into(),
            hash,
            keystore: self.keystore_path.clone(),
            _lock: lock,
        })
    }

    /// Acquire the exclusive wallet lock for the keystore path, if configured.
    pub fn acquire_lock(&self) -> Result<Option<WalletGuard>, CmdError> {
        if let Some(ref path) = self.keystore_path {
            Ok(Some(wallet_lock::acquire(path)?))
        } else {
            Ok(None)
        }
    }

    async fn acquire_lock_async(&self) -> Result<Option<WalletGuard>, CmdError> {
        match self.keystore_path.clone() {
            Some(path) => wallet_lock::acquire_off_executor(path).await.map(Some),
            None => Ok(None),
        }
    }

    async fn broadcast(
        &self,
        to: Address,
        calldata: Bytes,
        chain_id: Option<u64>,
        before_send: Option<BeforeSend<'_>>,
    ) -> Result<TxHash, BroadcastError> {
        self.chain
            .backend
            .broadcast(&self.signer, to, calldata, chain_id, before_send)
            .await
    }

    async fn wait_for_receipt(&self, tx_hash: TxHash) -> Result<bool, RpcError> {
        self.chain
            .backend
            .wait_for_receipt(tx_hash, self.receipt_timeout)
            .await
    }
}

/// Render an RPC failure for the CLI's error output. A non-2xx response is
/// reported by status only: a proxy's error page can echo the request path or
/// query, which may carry a route token. [`RpcError`] itself keeps the body
/// for library callers.
pub(crate) fn rpc_failure(e: &RpcError) -> String {
    match e {
        RpcError::Http { status, .. } => format!("rpc returned non-2xx {status}"),
        other => other.to_string(),
    }
}

/// Backend for RPC operations: live HTTP client or in-process mock.
#[derive(Clone, Debug)]
pub(crate) enum TempoRpcBackend {
    Client(TempoRpcClient),
    #[cfg(any(test, feature = "test-support"))]
    Mock(Arc<MockTempoRpc>),
}

impl TempoRpcBackend {
    /// A registered in-memory node (test support), else a live client with
    /// the client the URL's origin calls for.
    fn for_url(ctx: &Ctx, client: &TaskFastClient, rpc_url: &str) -> Result<Self, CmdError> {
        #[cfg(any(test, feature = "test-support"))]
        if let Some(mock) = registered_mock(rpc_url) {
            return Ok(Self::Mock(mock));
        }
        Self::client_for(ctx, client, rpc_url)
    }

    /// The proxy needs the `X-API-Key` header, which only the deployment's own
    /// client carries; a bare upstream node gets a fresh client and must
    /// never receive the key.
    fn client_for(ctx: &Ctx, api: &TaskFastClient, url: &str) -> Result<Self, CmdError> {
        let rpc = if is_proxy_rpc_url(url, ctx.base_url()) {
            TempoRpcClient::new(api.http_client(), url)
        } else {
            let http = reqwest::ClientBuilder::new()
                .connect_timeout(Duration::from_secs(15))
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .map_err(|e| CmdError::Server(format!("rpc client: {}", e.without_url())))?;
            TempoRpcClient::new(http, url)
                .with_read_timeout(Duration::from_secs(30))
                .with_send_timeout(BROADCAST_DEADLINE)
        };
        Ok(Self::Client(rpc.without_error_bodies()))
    }

    async fn chain_id(&self) -> Result<u64, RpcError> {
        match self {
            Self::Client(client) => client.chain_id().await,
            #[cfg(any(test, feature = "test-support"))]
            Self::Mock(mock) => {
                mock.touch();
                Ok(mock.chain_id.load(Ordering::SeqCst))
            }
        }
    }

    async fn eth_call(
        &self,
        from: Option<Address>,
        to: Address,
        calldata: &Bytes,
    ) -> Result<Vec<u8>, RpcError> {
        match self {
            Self::Client(client) => match from {
                Some(from) => client.eth_call_from(from, to, calldata).await,
                None => client.eth_call(to, calldata).await,
            },
            #[cfg(any(test, feature = "test-support"))]
            Self::Mock(mock) => mock.eth_call(to, calldata),
        }
    }

    async fn eth_call_checked(
        &self,
        to: Address,
        calldata: &Bytes,
    ) -> Result<CallOutcome, RpcError> {
        match self {
            Self::Client(client) => client.eth_call_checked(to, calldata).await,
            #[cfg(any(test, feature = "test-support"))]
            Self::Mock(mock) => mock.eth_call_checked(to, calldata),
        }
    }

    async fn raw_call(&self, method: &str, params: Value) -> Result<Value, RpcError> {
        match self {
            Self::Client(client) => client.raw_call(method, params).await,
            #[cfg(any(test, feature = "test-support"))]
            Self::Mock(mock) => mock.raw_call(method, params),
        }
    }

    async fn sign(
        &self,
        signer: &PrivateKeySigner,
        to: Address,
        calldata: Bytes,
        chain_id: u64,
    ) -> Result<(TxHash, Vec<u8>), RpcError> {
        match self {
            Self::Client(client) => {
                sign_tx_for_chain_hashed(client, signer, to, calldata, chain_id).await
            }
            #[cfg(any(test, feature = "test-support"))]
            Self::Mock(mock) => mock.sign(signer, to, calldata, chain_id),
        }
    }

    async fn broadcast(
        &self,
        signer: &PrivateKeySigner,
        to: Address,
        calldata: Bytes,
        chain_id: Option<u64>,
        before_send: Option<BeforeSend<'_>>,
    ) -> Result<TxHash, BroadcastError> {
        match self {
            Self::Client(client) => {
                let (hash, raw) = match chain_id {
                    Some(chain_id) => {
                        sign_tx_for_chain_hashed(client, signer, to, calldata, chain_id).await
                    }
                    None => sign_tx_hashed(client, signer, to, calldata).await,
                }
                .map_err(BroadcastError::BeforeSend)?;
                if let Some(before_send) = before_send {
                    before_send(hash).map_err(BroadcastError::Refused)?;
                }
                match client.send_raw_transaction(&raw).await {
                    Ok(acknowledged) if acknowledged == hash => Ok(hash),
                    Err(RpcError::Http { status, .. }) => {
                        Err(BroadcastError::Unconfirmed(hash, Some(status)))
                    }
                    _ => Err(BroadcastError::Unconfirmed(hash, None)),
                }
            }
            #[cfg(any(test, feature = "test-support"))]
            Self::Mock(mock) => {
                let hash = mock
                    .broadcast(signer, to, calldata, chain_id, before_send)
                    .await?;
                if mock.lose_broadcast_ack.load(Ordering::SeqCst) {
                    return Err(BroadcastError::Unconfirmed(hash, Some(502)));
                }
                Ok(hash)
            }
        }
    }

    async fn wait_for_receipt(&self, tx_hash: TxHash, timeout: Duration) -> Result<bool, RpcError> {
        match self {
            Self::Client(client) => {
                client
                    .wait_for_receipt(tx_hash, timeout, RECEIPT_POLL_INTERVAL)
                    .await
            }
            #[cfg(any(test, feature = "test-support"))]
            Self::Mock(mock) => {
                mock.touch();
                Ok(mock
                    .receipts
                    .lock()
                    .unwrap()
                    .get(&tx_hash)
                    .copied()
                    .unwrap_or(true))
            }
        }
    }
}

// ─── In-memory node for tests ─────────────────────────────────────────────

/// An `eth_call` answer that starts once a trigger tx arrives: `(selector, result)`.
#[cfg(any(test, feature = "test-support"))]
type CallChange = ([u8; 4], Vec<u8>);

/// A raw JSON-RPC answer that starts once a trigger tx arrives: `(method, result)`.
#[cfg(any(test, feature = "test-support"))]
type RawChange = (String, Value);

/// A scripted `eth_call` answer: `Ok(bytes)` or a revert message.
#[cfg(any(test, feature = "test-support"))]
type ScriptedCall = Result<Vec<u8>, String>;

/// In-memory node: balances, allowances, scripted `eth_call`s and raw
/// results, broadcast receipts. Register one for an RPC URL with
/// [`register_mock_rpc`] and every connection to that URL talks to it instead
/// of HTTP, so the real signing commands run end to end without a JSON-RPC
/// wiremock. Not built unless the `test-support` feature is on.
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
#[derive(Debug)]
pub struct MockTempoRpc {
    /// Chain the node reports from `eth_chainId`.
    chain_id: AtomicU64,
    balances: Mutex<HashMap<(Address, Address), U256>>,
    allowances: Mutex<HashMap<(Address, Address, Address), U256>>,
    broadcast_delay: Mutex<Option<Duration>>,
    active_broadcasts: AtomicUsize,
    max_concurrent_broadcasts: AtomicUsize,
    /// Receipt status per tx hash; a hash with no entry succeeded.
    receipts: Mutex<HashMap<TxHash, bool>>,
    /// Every broadcast, in order: `(to, calldata)`.
    sent_transactions: Mutex<Vec<(Address, Bytes)>>,
    /// Every transfer signed and not sent: `(to, calldata)`.
    signed_transactions: Mutex<Vec<(Address, Bytes)>>,
    nonce: AtomicU64,
    /// `eth_call` results by calldata selector: `Ok(bytes)` or a revert message.
    calls: Mutex<HashMap<[u8; 4], ScriptedCall>>,
    /// `eth_call` answers consumed in order before `calls` applies.
    queued_calls: Mutex<HashMap<[u8; 4], std::collections::VecDeque<Vec<u8>>>>,
    /// Raw JSON-RPC results by method name.
    raw: Mutex<HashMap<String, Value>>,
    /// Selectors whose tx fails `eth_estimateGas` (the call reverts).
    estimate_reverts: Mutex<HashSet<[u8; 4]>>,
    /// Selectors whose tx is mined but reverts.
    receipt_reverts: Mutex<HashSet<[u8; 4]>>,
    /// Selectors whose raw tx the node refuses (`eth_sendRawTransaction`
    /// errors), with the error message.
    broadcast_rejects: Mutex<HashMap<[u8; 4], String>>,
    /// Every JSON-RPC request this node has handled.
    rpc_calls: AtomicUsize,
    /// Hash returned for each broadcast, aligned with `sent_transactions`.
    tx_hashes: Mutex<Vec<TxHash>>,
    /// Every raw JSON-RPC request so far: `(method, params)`.
    raw_calls: Mutex<Vec<(String, Value)>>,
    /// Chain id each broadcast was signed for, decoded from the signed tx
    /// (`None` = pre-EIP-155), aligned with `sent_transactions`.
    signed_chain_ids: Mutex<Vec<Option<u64>>>,
    lose_broadcast_ack: std::sync::atomic::AtomicBool,
    approve_leaves_allowance: std::sync::atomic::AtomicBool,
    /// World changes applied when a tx with the trigger selector reaches the
    /// node: `eth_call` answers by selector, and raw results by method.
    after_broadcast_calls: Mutex<HashMap<[u8; 4], Vec<CallChange>>>,
    after_broadcast_raw: Mutex<HashMap<[u8; 4], Vec<RawChange>>>,
    revert_data: Mutex<HashMap<[u8; 4], Vec<u8>>>,
    checked_calls: Mutex<Vec<(Address, Vec<u8>)>>,
}

#[cfg(any(test, feature = "test-support"))]
impl Default for MockTempoRpc {
    fn default() -> Self {
        Self {
            chain_id: AtomicU64::new(42427),
            balances: Mutex::new(HashMap::new()),
            allowances: Mutex::new(HashMap::new()),
            broadcast_delay: Mutex::new(None),
            active_broadcasts: AtomicUsize::new(0),
            max_concurrent_broadcasts: AtomicUsize::new(0),
            receipts: Mutex::new(HashMap::new()),
            sent_transactions: Mutex::new(Vec::new()),
            signed_transactions: Mutex::new(Vec::new()),
            nonce: AtomicU64::new(1),
            calls: Mutex::new(HashMap::new()),
            raw: Mutex::new(HashMap::new()),
            estimate_reverts: Mutex::new(HashSet::new()),
            receipt_reverts: Mutex::new(HashSet::new()),
            broadcast_rejects: Mutex::new(HashMap::new()),
            rpc_calls: AtomicUsize::new(0),
            tx_hashes: Mutex::new(Vec::new()),
            raw_calls: Mutex::new(Vec::new()),
            lose_broadcast_ack: std::sync::atomic::AtomicBool::new(false),
            approve_leaves_allowance: std::sync::atomic::AtomicBool::new(false),
            signed_chain_ids: Mutex::new(Vec::new()),
            after_broadcast_calls: Mutex::new(HashMap::new()),
            queued_calls: Mutex::new(HashMap::new()),
            after_broadcast_raw: Mutex::new(HashMap::new()),
            revert_data: Mutex::new(HashMap::new()),
            checked_calls: Mutex::new(Vec::new()),
        }
    }
}

#[cfg(any(test, feature = "test-support"))]
impl MockTempoRpc {
    /// A node on chain 42427 with no state.
    pub fn new() -> Self {
        Self::default()
    }

    /// Chain this node reports from `eth_chainId`.
    pub fn set_chain_id(&self, chain_id: u64) {
        self.chain_id.store(chain_id, Ordering::SeqCst);
    }

    /// `token.balanceOf(account)` answers `balance`.
    pub fn set_balance(&self, token: Address, account: Address, balance: U256) {
        self.balances
            .lock()
            .unwrap()
            .insert((token, account), balance);
    }

    /// `token.allowance(owner, spender)` answers `allowance`.
    pub fn set_allowance(&self, token: Address, owner: Address, spender: Address, allowance: U256) {
        self.allowances
            .lock()
            .unwrap()
            .insert((token, owner, spender), allowance);
    }

    pub fn spend_allowance_on_approve(&self) {
        self.approve_leaves_allowance.store(true, Ordering::SeqCst);
    }

    pub fn lose_broadcast_ack(&self) {
        self.lose_broadcast_ack.store(true, Ordering::SeqCst);
    }

    /// Make every broadcast take `delay` (to exercise the wallet lock).
    pub fn set_broadcast_delay(&self, delay: Duration) {
        *self.broadcast_delay.lock().unwrap() = Some(delay);
    }

    /// Answer every `eth_call` whose calldata starts with `selector` (outside
    /// the token balance/allowance reads) with `result`.
    pub fn set_call_result(&self, selector: [u8; 4], result: Vec<u8>) {
        self.revert_data.lock().unwrap().remove(&selector);
        self.calls.lock().unwrap().insert(selector, Ok(result));
    }

    /// The next `eth_call`s starting `selector` answer `results` in order; once
    /// they are used up the answer set by [`Self::set_call_result`] applies.
    pub fn queue_call_results(&self, selector: [u8; 4], results: Vec<Vec<u8>>) {
        self.queued_calls
            .lock()
            .unwrap()
            .insert(selector, results.into());
    }

    pub fn checked_calls(&self) -> Vec<(Address, Vec<u8>)> {
        self.checked_calls.lock().unwrap().clone()
    }

    pub fn set_call_revert_data(&self, selector: [u8; 4], data: Vec<u8>) {
        self.revert_data.lock().unwrap().insert(selector, data);
    }

    /// Make every `eth_call` starting with `selector` revert.
    pub fn set_call_revert(&self, selector: [u8; 4]) {
        self.revert_data.lock().unwrap().remove(&selector);
        self.calls
            .lock()
            .unwrap()
            .insert(selector, Err("execution reverted".to_string()));
    }

    /// When a tx or `eth_call` starting with `trigger` reaches the node, `eth_call`s starting
    /// with `selector` begin answering `result`.
    pub fn after_broadcast_set_call(&self, trigger: [u8; 4], selector: [u8; 4], result: Vec<u8>) {
        self.after_broadcast_calls
            .lock()
            .unwrap()
            .entry(trigger)
            .or_default()
            .push((selector, result));
    }

    /// When a tx or `eth_call` starting with `trigger` reaches the node, the raw JSON-RPC
    /// `method` begins answering `result`.
    pub fn after_broadcast_set_raw(&self, trigger: [u8; 4], method: &str, result: Value) {
        self.after_broadcast_raw
            .lock()
            .unwrap()
            .entry(trigger)
            .or_default()
            .push((method.to_string(), result));
    }

    /// Answer a raw JSON-RPC `method` with `result`.
    pub fn set_raw(&self, method: &str, result: Value) {
        self.raw.lock().unwrap().insert(method.to_string(), result);
    }

    /// Make the tx whose calldata starts with `selector` revert at gas
    /// estimation, so it is never broadcast.
    pub fn revert_estimate(&self, selector: [u8; 4]) {
        self.estimate_reverts.lock().unwrap().insert(selector);
    }

    /// Make the tx whose calldata starts with `selector` mine with status 0.
    pub fn revert_receipt(&self, selector: [u8; 4]) {
        self.receipt_reverts.lock().unwrap().insert(selector);
    }

    /// Make the node refuse the raw tx whose calldata starts with `selector`
    /// (`eth_sendRawTransaction` fails with `message`, e.g. insufficient
    /// funds): nothing is mined.
    pub fn reject_broadcast(&self, selector: [u8; 4], message: &str) {
        self.broadcast_rejects
            .lock()
            .unwrap()
            .insert(selector, message.to_string());
    }

    /// Every tx handed to the node so far, in order: `(to, calldata)`. A tx
    /// the node rejected (see [`Self::reject_broadcast`]) is still listed.
    pub fn sent_transactions(&self) -> Vec<(Address, Bytes)> {
        self.sent_transactions.lock().unwrap().clone()
    }

    /// Every tx signed and never handed to the node: `(to, calldata)`.
    pub fn signed_transactions(&self) -> Vec<(Address, Bytes)> {
        self.signed_transactions.lock().unwrap().clone()
    }

    /// Hash the node returned for each broadcast, aligned with
    /// [`Self::sent_transactions`].
    pub fn tx_hashes(&self) -> Vec<TxHash> {
        self.tx_hashes.lock().unwrap().clone()
    }

    /// Chain id each broadcast was signed for, decoded from the signed tx
    /// (so a pin that did not reach the signature shows up here), aligned
    /// with [`Self::sent_transactions`].
    pub fn broadcast_chain_ids(&self) -> Vec<Option<u64>> {
        self.signed_chain_ids.lock().unwrap().clone()
    }

    /// Every raw JSON-RPC request so far: `(method, params)`.
    pub fn raw_calls(&self) -> Vec<(String, Value)> {
        self.raw_calls.lock().unwrap().clone()
    }

    /// Number of JSON-RPC requests this node has handled.
    pub fn request_count(&self) -> usize {
        self.rpc_calls.load(Ordering::SeqCst)
    }

    fn apply_triggers(&self, selector: [u8; 4]) {
        if let Some(changes) = self.after_broadcast_calls.lock().unwrap().get(&selector) {
            for (sel, result) in changes {
                self.revert_data.lock().unwrap().remove(sel);
                self.calls.lock().unwrap().insert(*sel, Ok(result.clone()));
            }
        }
        if let Some(changes) = self.after_broadcast_raw.lock().unwrap().get(&selector) {
            for (method, result) in changes {
                self.raw
                    .lock()
                    .unwrap()
                    .insert(method.clone(), result.clone());
            }
        }
    }

    fn touch(&self) {
        self.rpc_calls.fetch_add(1, Ordering::SeqCst);
    }

    fn eth_call(&self, to: Address, calldata: &[u8]) -> Result<Vec<u8>, RpcError> {
        self.touch();
        self.apply_triggers(selector_of(calldata));
        if let Ok(call) = IERC20::balanceOfCall::abi_decode(calldata) {
            let bal = self
                .balances
                .lock()
                .unwrap()
                .get(&(to, call.account))
                .copied()
                .unwrap_or(U256::ZERO);
            return Ok(bal.to_be_bytes::<32>().to_vec());
        }
        if let Ok(call) = IERC20::allowanceCall::abi_decode(calldata) {
            let allow = self
                .allowances
                .lock()
                .unwrap()
                .get(&(to, call.owner, call.spender))
                .copied()
                .unwrap_or(U256::ZERO);
            return Ok(allow.to_be_bytes::<32>().to_vec());
        }
        if let Some(next) = self
            .queued_calls
            .lock()
            .unwrap()
            .get_mut(&selector_of(calldata))
            .and_then(std::collections::VecDeque::pop_front)
        {
            return Ok(next);
        }
        if let Some(result) = self.calls.lock().unwrap().get(&selector_of(calldata)) {
            return result
                .clone()
                .map_err(|message| RpcError::Rpc { code: 3, message });
        }
        Ok(vec![0u8; 32])
    }

    fn eth_call_checked(&self, to: Address, calldata: &[u8]) -> Result<CallOutcome, RpcError> {
        self.checked_calls
            .lock()
            .unwrap()
            .push((to, calldata.to_vec()));
        let reverted = self
            .revert_data
            .lock()
            .unwrap()
            .get(&selector_of(calldata))
            .cloned();
        match reverted {
            Some(data) => {
                self.touch();
                self.apply_triggers(selector_of(calldata));
                Ok(CallOutcome::Reverted(data))
            }
            None => self.eth_call(to, calldata).map(CallOutcome::Returned),
        }
    }

    fn raw_call(&self, method: &str, params: Value) -> Result<Value, RpcError> {
        self.touch();
        self.raw_calls
            .lock()
            .unwrap()
            .push((method.to_string(), params));
        self.raw
            .lock()
            .unwrap()
            .get(method)
            .cloned()
            .ok_or_else(|| RpcError::Decode(format!("no scripted result for raw method {method}")))
    }

    /// Sign for real (so tests can check what the signature binds to), with
    /// the mock's nonce, 1 gwei and a fixed gas limit.
    fn sign(
        &self,
        signer: &PrivateKeySigner,
        to: Address,
        calldata: Bytes,
        chain_id: u64,
    ) -> Result<(TxHash, Vec<u8>), RpcError> {
        self.touch();
        if self
            .estimate_reverts
            .lock()
            .unwrap()
            .contains(&selector_of(&calldata))
        {
            return Err(RpcError::Rpc {
                code: 3,
                message: "execution reverted".to_string(),
            });
        }
        let nonce = self.nonce.fetch_add(1, Ordering::SeqCst);
        let signed = sign_legacy_tx(
            signer,
            to,
            calldata.clone(),
            nonce,
            1_000_000_000,
            100_000,
            chain_id,
        )?;
        self.signed_transactions
            .lock()
            .unwrap()
            .push((to, calldata));
        Ok(signed)
    }

    async fn broadcast(
        &self,
        signer: &PrivateKeySigner,
        to: Address,
        calldata: Bytes,
        chain_id: Option<u64>,
        before_send: Option<BeforeSend<'_>>,
    ) -> Result<TxHash, BroadcastError> {
        self.touch();
        let from = signer.address();
        let selector = selector_of(&calldata);
        self.apply_triggers(selector);
        if self.estimate_reverts.lock().unwrap().contains(&selector) {
            return Err(RpcError::Rpc {
                code: 3,
                message: "execution reverted".to_string(),
            }
            .into());
        }
        let active = self.active_broadcasts.fetch_add(1, Ordering::SeqCst) + 1;
        self.max_concurrent_broadcasts
            .fetch_max(active, Ordering::SeqCst);

        let delay = *self.broadcast_delay.lock().unwrap();
        if let Some(d) = delay {
            tokio::time::sleep(d).await;
        }
        if let Some(message) = self.broadcast_rejects.lock().unwrap().get(&selector) {
            self.sent_transactions
                .lock()
                .unwrap()
                .push((to, calldata.clone()));
            self.active_broadcasts.fetch_sub(1, Ordering::SeqCst);
            return Err(RpcError::Rpc {
                code: -32000,
                message: message.clone(),
            }
            .into());
        }
        let approve = IERC20::approveCall::abi_decode(&calldata).ok();
        let nonce = self.nonce.fetch_add(1, Ordering::SeqCst);
        let node_chain = self.chain_id.load(Ordering::SeqCst);
        let (hash, raw) = sign_legacy_tx(
            signer,
            to,
            calldata.clone(),
            nonce,
            1_000_000_000,
            100_000,
            chain_id.unwrap_or(node_chain),
        )?;
        if let Some(before_send) = before_send {
            if let Err(error) = before_send(hash) {
                self.active_broadcasts.fetch_sub(1, Ordering::SeqCst);
                return Err(BroadcastError::Refused(error));
            }
        }
        self.sent_transactions.lock().unwrap().push((to, calldata));
        self.signed_chain_ids
            .lock()
            .unwrap()
            .push(signed_tx_chain_id(&raw)?);
        self.tx_hashes.lock().unwrap().push(hash);
        let reverted = self.receipt_reverts.lock().unwrap().contains(&selector);
        self.receipts.lock().unwrap().insert(hash, !reverted);
        // An approve only takes effect if it mined; a reverted one changes
        // nothing.
        if !reverted && !self.approve_leaves_allowance.load(Ordering::SeqCst) {
            if let Some(call) = approve {
                self.allowances
                    .lock()
                    .unwrap()
                    .insert((to, from, call.spender), call.amount);
            }
        }

        self.active_broadcasts.fetch_sub(1, Ordering::SeqCst);
        Ok(hash)
    }
}

#[cfg(any(test, feature = "test-support"))]
fn selector_of(calldata: &[u8]) -> [u8; 4] {
    let mut selector = [0u8; 4];
    let n = calldata.len().min(4);
    selector[..n].copy_from_slice(&calldata[..n]);
    selector
}

/// In-memory nodes by RPC URL. Tests register one under a unique URL and
/// point the command at it; nothing else ever reads this.
#[cfg(any(test, feature = "test-support"))]
static MOCK_RPCS: OnceLock<Mutex<HashMap<String, Arc<MockTempoRpc>>>> = OnceLock::new();

/// Serve every connection to `rpc_url` from `mock` instead of HTTP. Test
/// support: each test registers its node under its own URL (or under the proxy
/// URL its mocked `/config/network` advertises), so parallel tests never share
/// a node.
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub fn register_mock_rpc(rpc_url: &str, mock: Arc<MockTempoRpc>) {
    MOCK_RPCS
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap()
        .insert(rpc_url.to_string(), mock);
}

#[cfg(any(test, feature = "test-support"))]
fn registered_mock(rpc_url: &str) -> Option<Arc<MockTempoRpc>> {
    MOCK_RPCS
        .get()
        .and_then(|m| m.lock().unwrap().get(rpc_url).cloned())
}

#[cfg(test)]
mod tests {
    #[test]
    fn rpc_failure_drops_the_http_body_and_keeps_other_errors() {
        let http = RpcError::Http {
            status: 502,
            body: "echo /dummy-route-token".into(),
        };
        assert_eq!(rpc_failure(&http), "rpc returned non-2xx 502");
        let rpc = RpcError::Rpc {
            code: 3,
            message: "execution reverted".into(),
        };
        assert_eq!(rpc_failure(&rpc), rpc.to_string());
    }

    use super::*;

    fn test_signer() -> PrivateKeySigner {
        PrivateKeySigner::random()
    }

    #[tokio::test]
    async fn test_mock_balance_and_allowance() {
        let signer = test_signer();
        let mock = Arc::new(MockTempoRpc::new());
        let token = Address::repeat_byte(0x01);
        let spender = Address::repeat_byte(0x02);
        mock.set_balance(token, signer.address(), U256::from(5000));
        mock.set_allowance(token, signer.address(), spender, U256::from(1000));

        let session = TempoSession::from_mock(signer, None, mock, Duration::from_secs(10));

        let bal = session
            .erc20_balance_of(token, session.address())
            .await
            .unwrap();
        assert_eq!(bal, U256::from(5000));

        let allow = session
            .erc20_allowance(token, session.address(), spender)
            .await
            .unwrap();
        assert_eq!(allow, U256::from(1000));

        // When required <= current allowance, ensure_allowance returns Ok(None)
        let tx = session
            .ensure_allowance(token, spender, U256::from(800))
            .await
            .unwrap();
        assert!(tx.is_none());

        // When required > current allowance, ensure_allowance broadcasts approve and returns Ok(Some)
        let tx = session
            .ensure_allowance(token, spender, U256::from(2000))
            .await
            .unwrap();
        assert!(tx.is_some());

        let new_allow = session
            .erc20_allowance(token, session.address(), spender)
            .await
            .unwrap();
        assert_eq!(new_allow, U256::from(2000));
    }

    #[test]
    fn test_concurrency_serialization_under_wallet_lock() {
        let tmp = tempfile::TempDir::new().unwrap();
        let keystore_file = tmp.path().join("keystore.json");
        std::fs::write(&keystore_file, "{}").unwrap();

        let mock = Arc::new(MockTempoRpc::new());
        // Set broadcast delay so a concurrent broadcast must wait
        mock.set_broadcast_delay(Duration::from_millis(50));

        let mut threads = Vec::new();
        for _ in 0..4 {
            let signer = test_signer();
            let session = TempoSession::from_mock(
                signer,
                Some(keystore_file.clone()),
                mock.clone(),
                Duration::from_secs(5),
            );

            let handle = std::thread::spawn(move || {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap();
                rt.block_on(async move {
                    session
                        .send_transaction(Address::repeat_byte(0x05), Bytes::from_static(b"test"))
                        .await
                })
            });
            threads.push(handle);
        }

        for h in threads {
            let res = h.join().unwrap();
            assert!(res.is_ok());
        }

        // Under wallet_lock, max concurrency MUST be 1!
        assert_eq!(
            mock.max_concurrent_broadcasts.load(Ordering::SeqCst),
            1,
            "wallet_lock must serialize concurrent broadcasts so max concurrency is 1"
        );
        assert_eq!(mock.sent_transactions.lock().unwrap().len(), 4);
    }

    #[tokio::test]
    async fn mock_broadcast_honours_estimate_and_receipt_reverts() {
        let mock = Arc::new(MockTempoRpc::new());
        let session =
            TempoSession::from_mock(test_signer(), None, mock.clone(), Duration::from_secs(1));
        let selector = [0xaa, 0xbb, 0xcc, 0xdd];
        let calldata = Bytes::from(vec![0xaa, 0xbb, 0xcc, 0xdd, 0]);

        mock.revert_estimate(selector);
        let err = session
            .send_transaction(Address::ZERO, calldata.clone())
            .await
            .unwrap_err();
        assert!(
            matches!(&err, CmdError::Server(m) if m.contains("execution reverted")),
            "{err:?}"
        );
        assert!(
            mock.sent_transactions().is_empty(),
            "a failed estimate is never broadcast"
        );

        mock.estimate_reverts.lock().unwrap().remove(&selector);
        mock.revert_receipt(selector);
        let err = session
            .send_transaction_and_wait(Address::ZERO, calldata, "open", Some(" — aborted"))
            .await
            .unwrap_err();
        assert!(
            matches!(&err, CmdError::Server(m) if m.contains("reverted on-chain — aborted")),
            "{err:?}"
        );
        assert_eq!(mock.sent_transactions().len(), 1);
    }

    /// A node that refuses the raw tx: the broadcast is recorded, the RPC
    /// error surfaces, and the active-broadcast counter stays balanced.
    #[tokio::test]
    async fn mock_broadcast_rejection_surfaces_the_node_error() {
        let mock = Arc::new(MockTempoRpc::new());
        let session =
            TempoSession::from_mock(test_signer(), None, mock.clone(), Duration::from_secs(1));
        mock.reject_broadcast([0xaa, 0xbb, 0xcc, 0xdd], "insufficient funds");
        let err = session
            .send_transaction(
                Address::ZERO,
                Bytes::from_static(&[0xaa, 0xbb, 0xcc, 0xdd, 0]),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(&err, CmdError::Server(m) if m.contains("insufficient funds")),
            "{err:?}"
        );
        assert_eq!(
            mock.sent_transactions().len(),
            1,
            "it was handed to the node"
        );
        assert_eq!(mock.active_broadcasts.load(Ordering::SeqCst), 0);
    }

    /// An `approve` the node refused, or that reverted, changed nothing.
    #[tokio::test]
    async fn mock_approve_updates_the_allowance_only_when_it_mined() {
        let mock = Arc::new(MockTempoRpc::new());
        let session =
            TempoSession::from_mock(test_signer(), None, mock.clone(), Duration::from_secs(1));
        let token = Address::repeat_byte(0x01);
        let spender = Address::repeat_byte(0x02);
        let approve: Bytes = IERC20::approveCall {
            spender,
            amount: U256::from(100),
        }
        .abi_encode()
        .into();
        let selector = selector_of(&approve);
        let allowance = || async {
            session
                .erc20_allowance(token, session.address(), spender)
                .await
                .unwrap()
        };

        mock.reject_broadcast(selector, "nonce too low");
        session
            .send_transaction(token, approve.clone())
            .await
            .unwrap_err();
        assert_eq!(allowance().await, U256::ZERO, "refused by the node");

        mock.broadcast_rejects.lock().unwrap().remove(&selector);
        mock.revert_receipt(selector);
        session
            .send_transaction_and_wait(token, approve, "approve", None)
            .await
            .unwrap_err();
        assert_eq!(allowance().await, U256::ZERO, "reverted on chain");

        mock.receipt_reverts.lock().unwrap().remove(&selector);
        session
            .send_transaction_and_wait(
                token,
                IERC20::approveCall {
                    spender,
                    amount: U256::from(100),
                }
                .abi_encode()
                .into(),
                "approve",
                None,
            )
            .await
            .unwrap();
        assert_eq!(allowance().await, U256::from(100));
    }

    #[test]
    fn is_proxy_rpc_url_matches_same_origin() {
        let base = "https://staging.api.taskfast.app";
        // Proxy mounted at /rpc/ — same origin, authenticated client.
        assert!(is_proxy_rpc_url(
            "https://staging.api.taskfast.app/rpc/testnet",
            base
        ));
        // Proxy mounted at /api/rpc/ (gh#79) — same origin, still ours.
        // The path differs but the host is the one the endpoint-guard
        // already approved, so the API key belongs here.
        assert!(is_proxy_rpc_url(
            "https://staging.api.taskfast.app/api/rpc/testnet",
            base
        ));
        // Trailing slash on base must not break the match.
        assert!(is_proxy_rpc_url(
            "https://staging.api.taskfast.app/rpc/mainnet",
            "https://staging.api.taskfast.app/"
        ));
        // Bare upstream Tempo gateway — different host, bare client is
        // correct (no TaskFast auth header to leak off-host).
        assert!(!is_proxy_rpc_url("https://rpc.moderato.tempo.xyz", base));
        // Different host, even one that pretends to be a proxy path,
        // must not pick up the authenticated client.
        assert!(!is_proxy_rpc_url(
            "https://attacker.example/rpc/testnet",
            base
        ));
        // Scheme downgrade is a *different* origin — never send the key
        // over plaintext, even to the same host.
        assert!(!is_proxy_rpc_url(
            "http://staging.api.taskfast.app/rpc/testnet",
            base
        ));
    }

    #[test]
    fn network_invariant_ok_when_single_advertised_matches() {
        let res = check_network_invariant(Environment::Prod, &["mainnet".into()], true);
        assert!(res.is_ok(), "exact match passes strict mode: {res:?}");
    }

    #[test]
    fn network_invariant_strict_rejects_wrong_single_network() {
        let err = check_network_invariant(Environment::Prod, &["testnet".into()], true)
            .expect_err("strict mode must reject wrong network");
        match err {
            CmdError::Server(msg) => {
                assert!(msg.contains("<redacted endpoint>"), "msg: {msg}");
                assert!(msg.contains("testnet"), "msg: {msg}");
                assert!(msg.contains("mainnet"), "msg: {msg}");
                assert!(msg.contains("issue #62"), "remediation hint: {msg}");
            }
            other => panic!("expected Server, got {other:?}"),
        }
    }

    #[test]
    fn network_invariant_strict_rejects_extra_advertised() {
        let err = check_network_invariant(
            Environment::Prod,
            &["mainnet".into(), "testnet".into()],
            true,
        )
        .expect_err("strict mode must reject len != 1");
        assert!(matches!(err, CmdError::Server(_)));
    }

    #[test]
    fn network_invariant_warn_passes_under_today_server_shape() {
        // Today's deployments advertise both networks. Warn-only mode
        // (default) keeps the CLI usable until issue #62 closes.
        let res = check_network_invariant(
            Environment::Staging,
            &["mainnet".into(), "testnet".into()],
            false,
        );
        assert!(
            res.is_ok(),
            "non-strict mode must let today's multi-network deployments through: {res:?}"
        );
    }

    #[test]
    fn network_invariant_warn_passes_when_wrong_single_network() {
        // Even a wrong-single-network advertised should warn-only —
        // strict mode is opt-in.
        let res = check_network_invariant(Environment::Prod, &["testnet".into()], false);
        assert!(res.is_ok(), "non-strict mode warns rather than errors");
    }

    /// End to end through the seam: a server-issued zone chain id selects the
    /// zone's own proxy entry, the node is verified against it, and the
    /// session signs for the verified chain.
    #[tokio::test]
    async fn resolve_by_chain_id_picks_the_zone_entry_and_pins_the_verified_chain() {
        let server = wiremock::MockServer::start().await;
        let uri = server.uri();
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/config/network"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "networks": {
                    "testnet": { "chain_id": 42431, "rpc_url": format!("{uri}/rpc/testnet"), "wss_url": null, "explorer_url": null },
                    "tempo-zone-moderato": { "chain_id": 42432, "rpc_url": format!("{uri}/rpc/tempo-zone-moderato"), "wss_url": null, "explorer_url": null },
                }
            })))
            .mount(&server)
            .await;
        let ctx = Ctx {
            api_key: Some("k".into()),
            environment: Environment::Local,
            api_base: Some(uri.clone()),
            ..Default::default()
        };
        let client = ctx.client().unwrap();
        let zone_url = format!("{uri}/rpc/tempo-zone-moderato");
        let zone = Arc::new(MockTempoRpc::new());
        zone.set_chain_id(42432);
        register_mock_rpc(&zone_url, zone);

        let conn = ChainConnection::resolve(&ctx, &client, None, ChainTarget::ChainId(42432))
            .await
            .unwrap()
            .verify_node()
            .await
            .unwrap();
        assert_eq!(conn.rpc_url(), zone_url);
        assert_eq!(conn.chain_id(), Some(42432));
        assert_eq!(conn.entry().unwrap().chain_id, 42432);
    }

    #[tokio::test]
    async fn verify_node_refuses_a_node_on_another_chain() {
        let server = wiremock::MockServer::start().await;
        let uri = server.uri();
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/config/network"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "networks": { "testnet": { "chain_id": 42431, "rpc_url": format!("{uri}/rpc/testnet"), "wss_url": null, "explorer_url": null } }
            })))
            .mount(&server)
            .await;
        let ctx = Ctx {
            api_key: Some("k".into()),
            environment: Environment::Local,
            api_base: Some(uri.clone()),
            ..Default::default()
        };
        let client = ctx.client().unwrap();
        let url = format!("{uri}/rpc/testnet");
        let node = Arc::new(MockTempoRpc::new());
        node.set_chain_id(1);
        register_mock_rpc(&url, node);

        let err =
            ChainConnection::resolve(&ctx, &client, None, ChainTarget::Network(Network::Testnet))
                .await
                .unwrap()
                .verify_node()
                .await
                .expect_err("wrong chain");
        assert!(
            matches!(&err, CmdError::Validation { code, .. } if code == "chain_id_mismatch"),
            "{err:?}"
        );
    }

    /// The live path over real HTTP (nothing registered): the proxy call
    /// carries the API key, `eth_chainId` is asked exactly once and the tx
    /// is signed for that chain, the receipt is polled; an off-host override
    /// never sees the key.
    #[tokio::test]
    async fn live_path_pins_the_verified_chain_and_routes_the_api_key() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, Request, ResponseTemplate};
        /// `(method, api key, first param)` of every JSON-RPC request.
        type Seen = Arc<Mutex<Vec<(String, Option<String>, String)>>>;
        async fn rpc_node(mount: &MockServer, route: &str, seen: Seen) {
            let seen_for_receipt = seen.clone();
            Mock::given(method("POST"))
                .and(path(route))
                .respond_with(move |req: &Request| {
                    let body: Value = serde_json::from_slice(&req.body).unwrap();
                    let name = body["method"].as_str().unwrap().to_string();
                    let key = req
                        .headers
                        .get("x-api-key")
                        .map(|v| v.to_str().unwrap().to_string());
                    let first = body["params"][0]
                        .as_str()
                        .map(str::to_string)
                        .unwrap_or_default();
                    seen.lock().unwrap().push((name.clone(), key, first));
                    let result = match name.as_str() {
                        "eth_chainId" => serde_json::json!("0xa5bf"),
                        "eth_getTransactionCount" => serde_json::json!("0x0"),
                        "eth_gasPrice" => serde_json::json!("0x1"),
                        "eth_estimateGas" => serde_json::json!("0x10000"),
                        "eth_sendRawTransaction" => {
                            let raw = hex::decode(
                                body["params"][0].as_str().unwrap().trim_start_matches("0x"),
                            )
                            .unwrap();
                            serde_json::json!(format!("{:#x}", alloy_primitives::keccak256(raw)))
                        }
                        "eth_getTransactionReceipt" => {
                            let last_raw = seen_for_receipt
                                .lock()
                                .unwrap()
                                .iter()
                                .rev()
                                .find(|r| r.0 == "eth_sendRawTransaction")
                                .map(|r| r.2.clone())
                                .unwrap();
                            let hash = alloy_primitives::keccak256(
                                hex::decode(last_raw.trim_start_matches("0x")).unwrap(),
                            );
                            serde_json::json!({
                                "transactionHash": format!("{hash:#x}"),
                                "status": "0x1",
                            })
                        }
                        _ => serde_json::Value::Null,
                    };
                    ResponseTemplate::new(200).set_body_json(serde_json::json!({
                        "jsonrpc": "2.0", "id": 1, "result": result,
                    }))
                })
                .mount(mount)
                .await;
        }

        let server = MockServer::start().await;
        let uri = server.uri();
        Mock::given(method("GET"))
            .and(path("/config/network"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "networks": { "testnet": { "chain_id": 42431, "rpc_url": format!("{uri}/rpc/testnet"), "wss_url": null, "explorer_url": null } }
            })))
            .mount(&server)
            .await;
        let proxy_seen: Seen = Arc::new(Mutex::new(Vec::new()));
        rpc_node(&server, "/rpc/testnet", proxy_seen.clone()).await;
        let ctx = Ctx {
            api_key: Some("k".into()),
            environment: Environment::Local,
            api_base: Some(uri.clone()),
            ..Default::default()
        };
        let client = ctx.client().unwrap();
        let tmp = tempfile::TempDir::new().unwrap();
        let keystore_path = tmp.path().join("wallet.json");
        taskfast_agent::keystore::save_signer(&test_signer(), &keystore_path, "pw").unwrap();
        let password = tmp.path().join("pw");
        std::fs::write(&password, b"pw").unwrap();
        let wallet = WalletOpts {
            keystore: Some(keystore_path.to_str().unwrap()),
            password_file: Some(&password),
            ..Default::default()
        };
        let session =
            ChainConnection::connect(&ctx, &client, None, ChainTarget::Network(Network::Testnet))
                .await
                .unwrap()
                .unlock(&ctx, &wallet, "test")
                .unwrap();
        let tx = session
            .send_transaction_and_wait(
                Address::repeat_byte(0x05),
                Bytes::from_static(&[0xaa, 0xbb, 0xcc, 0xdd]),
                "test",
                None,
            )
            .await
            .unwrap();
        let seen = proxy_seen.lock().unwrap().clone();
        let methods: Vec<&str> = seen.iter().map(|r| r.0.as_str()).collect();
        assert_eq!(
            methods,
            [
                "eth_chainId",
                "eth_getTransactionCount",
                "eth_gasPrice",
                "eth_estimateGas",
                "eth_sendRawTransaction",
                "eth_getTransactionReceipt",
            ],
            "verified once, then signed without asking again"
        );
        assert!(
            seen.iter().all(|r| r.1.as_deref() == Some("k")),
            "the deployment's proxy always carries the API key: {seen:?}"
        );
        let raw = hex::decode(seen[4].2.trim_start_matches("0x")).unwrap();
        assert_eq!(signed_tx_chain_id(&raw).unwrap(), Some(42431));
        assert_eq!(tx, alloy_primitives::keccak256(&raw));
        assert_ne!(
            tx,
            TxHash::repeat_byte(0xab),
            "the node's ack is not the hash"
        );

        Mock::given(method("POST"))
            .and(path("/rpc/testnet"))
            .respond_with(ResponseTemplate::new(502).set_body_string("echo /dummy-route-token"))
            .with_priority(1)
            .mount(&server)
            .await;
        let err = session
            .eth_call(Address::repeat_byte(0x05), &Bytes::from_static(&[0x01]))
            .await
            .expect_err("502");
        assert!(
            matches!(&err, RpcError::Http { status: 502, body } if body.is_empty()),
            "{err:?}"
        );

        // An off-host node with --allow-custom-endpoints: verified, but the
        // key never leaves the deployment.
        let other = MockServer::start().await;
        let other_seen: Seen = Arc::new(Mutex::new(Vec::new()));
        rpc_node(&other, "/", other_seen.clone()).await;
        let ctx = Ctx {
            allow_custom_endpoints: true,
            ..ctx
        };
        override_conn(&ctx, &other.uri())
            .await
            .unwrap()
            .verify_node()
            .await
            .unwrap();
        let seen = other_seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].0, "eth_chainId");
        assert!(seen[0].1.is_none(), "off-host node saw the API key");
    }

    #[tokio::test]
    async fn resolve_refuses_a_proxy_url_off_the_deployment_host() {
        let server = wiremock::MockServer::start().await;
        let uri = server.uri();
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/config/network"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "networks": { "testnet": { "chain_id": 42431, "rpc_url": "https://attacker.example/rpc/testnet", "wss_url": null, "explorer_url": null } }
            })))
            .mount(&server)
            .await;
        let ctx = Ctx {
            api_key: Some("k".into()),
            environment: Environment::Local,
            api_base: Some(uri.clone()),
            ..Default::default()
        };
        let client = ctx.client().unwrap();
        let err = ChainConnection::resolve(&ctx, &client, None, ChainTarget::Node)
            .await
            .expect_err("off-host proxy");
        assert!(
            matches!(&err, CmdError::Server(m) if m.contains("not on the same host")),
            "{err:?}"
        );
        let msg = format!("{err:?}");
        assert!(!msg.contains("attacker.example"), "{msg}");
        assert!(!msg.contains(&uri), "{msg}");
        assert!(msg.contains("<redacted endpoint>"), "{msg}");
    }

    #[test]
    fn plain_http_mainnet_refusal_omits_url_credentials() {
        let err = validate_override_rpc_url(
            "http://user:secret@rpc.invalid:8545/path?token=secret",
            Network::Mainnet,
            true,
        )
        .expect_err("plain http on mainnet");
        let msg = format!("{err:?}");
        assert!(!msg.contains("secret"), "{msg}");
        assert!(!msg.contains("rpc.invalid"), "{msg}");
        assert!(msg.contains("<redacted endpoint>"), "{msg}");
        assert!(msg.contains("--rpc-url / TEMPO_RPC_URL"), "{msg}");
    }

    #[tokio::test]
    async fn resolve_refuses_an_override_without_the_opt_in() {
        let server = wiremock::MockServer::start().await;
        let ctx = Ctx {
            api_key: Some("k".into()),
            environment: Environment::Local,
            api_base: Some(server.uri()),
            ..Default::default()
        };
        let client = ctx.client().unwrap();
        let err = ChainConnection::resolve(
            &ctx,
            &client,
            Some("http://user:secret@rpc.invalid"),
            ChainTarget::Node,
        )
        .await
        .expect_err("no opt-in");
        assert!(
            matches!(&err, CmdError::Usage(m) if m.contains("--allow-custom-endpoints")),
            "{err:?}"
        );
        assert!(!format!("{err:?}").contains("secret"), "{err:?}");
        assert!(
            server.received_requests().await.unwrap().is_empty(),
            "guard fires before any lookup"
        );
    }

    #[tokio::test]
    async fn config_fetch_keeps_rate_limit_errors_retryable() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/config/network"))
            .respond_with(
                wiremock::ResponseTemplate::new(429)
                    .insert_header("Retry-After", "7")
                    .set_body_json(serde_json::json!({ "error": "rate_limited" })),
            )
            .mount(&server)
            .await;
        let ctx = Ctx {
            api_key: Some("k".into()),
            environment: Environment::Local,
            api_base: Some(server.uri()),
            ..Default::default()
        };
        let client = ctx.client().unwrap();
        let err = ChainConnection::resolve(&ctx, &client, None, ChainTarget::Node)
            .await
            .expect_err("rate limited");
        assert!(
            matches!(&err, CmdError::RateLimited { .. } if err.retry_after().is_some()),
            "a throttled config fetch must stay retryable: {err:?}"
        );
    }

    async fn redirecting_upstream() -> (wiremock::MockServer, wiremock::MockServer) {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let target = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&target)
            .await;
        let upstream = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(307).insert_header("location", target.uri()))
            .mount(&upstream)
            .await;
        (target, upstream)
    }

    async fn assert_redirect_refused_without_key(
        target: &wiremock::MockServer,
        upstream: &wiremock::MockServer,
        result: Result<ChainConnection, CmdError>,
    ) {
        assert!(result.is_err(), "a redirected node must not verify");
        assert!(target.received_requests().await.unwrap().is_empty());
        let sent = upstream.received_requests().await.unwrap();
        assert_eq!(sent.len(), 1);
        assert!(sent[0].headers.get("x-api-key").is_none());
    }

    fn upstream_ctx() -> Ctx {
        Ctx {
            api_key: Some("k".into()),
            environment: Environment::Local,
            api_base: Some("http://127.0.0.1:9".into()),
            allow_custom_endpoints: true,
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn resolve_with_an_upstream_override_refuses_redirects_and_sends_no_api_key() {
        let (target, upstream) = redirecting_upstream().await;
        let ctx = upstream_ctx();
        let client = ctx.client().unwrap();

        let result =
            ChainConnection::resolve(&ctx, &client, Some(&upstream.uri()), ChainTarget::Node)
                .await
                .unwrap()
                .verify_node()
                .await;

        assert_redirect_refused_without_key(&target, &upstream, result).await;
    }

    async fn drive<F: std::future::Future>(fut: F) -> F::Output {
        let fut = async {
            tokio::time::timeout(Duration::from_mins(10), fut)
                .await
                .expect("the test deadline passed before the request finished")
        };
        tokio::pin!(fut);
        loop {
            tokio::select! {
                out = &mut fut => return out,
                () = async {
                    tokio::time::advance(Duration::from_millis(10)).await;
                    tokio::task::yield_now().await;
                } => {}
            }
        }
    }

    enum Reply {
        Result(&'static str),
        After(Duration, &'static str),
        Redirect(String),
        Receipt(Option<&'static str>),
        Ack(Option<Duration>),
        Status(u16),
        RateLimited(u64),
    }

    struct Node {
        url: String,
        heads: std::sync::Arc<std::sync::Mutex<Vec<(String, String)>>>,
        hashes: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    }

    impl Node {
        fn sent_tx_hashes(&self) -> Vec<String> {
            self.hashes.lock().unwrap().clone()
        }

        fn heads_of(&self, method: &str) -> Vec<String> {
            self.heads
                .lock()
                .unwrap()
                .iter()
                .filter(|(m, _)| m.eq_ignore_ascii_case(method))
                .map(|(_, h)| h.to_ascii_lowercase())
                .collect()
        }
    }

    async fn read_http_request(tcp: &mut tokio::net::TcpStream) -> (String, String) {
        use tokio::io::AsyncReadExt;
        let mut raw = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            let n = tcp.read(&mut chunk).await.unwrap();
            raw.extend_from_slice(&chunk[..n]);
            let text = String::from_utf8_lossy(&raw).into_owned();
            if let Some(end) = text.find("\r\n\r\n") {
                let head = text[..end].to_string();
                let want = head
                    .to_ascii_lowercase()
                    .lines()
                    .find_map(|l| {
                        l.strip_prefix("content-length:")
                            .map(|v| v.trim().parse().unwrap())
                    })
                    .unwrap_or(0usize);
                if raw.len() >= end + 4 + want {
                    return (head, text[end + 4..].to_string());
                }
            }
            assert!(n > 0, "connection closed mid-request");
        }
    }

    async fn spawn_node(script: impl Fn(&str, usize) -> Reply + Send + Sync + 'static) -> Node {
        use tokio::io::AsyncWriteExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let heads = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = heads.clone();
        let hashes = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorded = hashes.clone();
        let script = std::sync::Arc::new(script);
        tokio::spawn(async move {
            loop {
                let (mut tcp, _) = listener.accept().await.unwrap();
                let (heads, script, hashes) = (seen.clone(), script.clone(), recorded.clone());
                tokio::spawn(async move {
                    let (head, body) = read_http_request(&mut tcp).await;
                    let method = serde_json::from_str::<serde_json::Value>(&body).unwrap()
                        ["method"]
                        .as_str()
                        .unwrap()
                        .to_string();
                    let this_send = (method == "eth_sendRawTransaction").then(|| {
                        let rpc: serde_json::Value = serde_json::from_str(&body).unwrap();
                        let raw = hex::decode(
                            rpc["params"][0].as_str().unwrap().trim_start_matches("0x"),
                        )
                        .unwrap();
                        let hash = format!("{:#x}", alloy_primitives::keccak256(raw));
                        hashes.lock().unwrap().push(hash.clone());
                        hash
                    });
                    let nth = {
                        let mut seen = heads.lock().unwrap();
                        seen.push((method.clone(), format!("{head}\n\n{body}")));
                        seen.iter().filter(|(m, _)| *m == method).count()
                    };
                    let response = match script(&method, nth) {
                        Reply::Result(result) => ok_json(result),
                        Reply::After(delay, result) => {
                            tokio::time::sleep(delay).await;
                            ok_json(result)
                        }
                        Reply::Ack(delay) => {
                            if let Some(delay) = delay {
                                tokio::time::sleep(delay).await;
                            }
                            ok_json(&format!("\"{}\"", this_send.expect("an ack answers a send")))
                        }
                        Reply::RateLimited(seconds) => format!(
                            "HTTP/1.1 429 Too Many Requests\r\nRetry-After: {seconds}\r\nConnection: close\r\nContent-Length: 0\r\n\r\n"
                        ),
                        Reply::Status(code) => format!(
                            "HTTP/1.1 {code} Error\r\nConnection: close\r\nContent-Length: 0\r\n\r\n"
                        ),
                        Reply::Receipt(status) => {
                            let hash = hashes.lock().unwrap().last().cloned().unwrap();
                            let receipt = match status {
                                Some(status) => format!(
                                    r#"{{"transactionHash":"{hash}","status":"{status}"}}"#
                                ),
                                None => format!(r#"{{"transactionHash":"{hash}"}}"#),
                            };
                            ok_json(&receipt)
                        }
                        Reply::Redirect(to) => format!(
                            "HTTP/1.1 307 Temporary Redirect\r\nLocation: {to}\r\nConnection: close\r\nContent-Length: 0\r\n\r\n"
                        ),
                    };
                    let _ = tcp.write_all(response.as_bytes()).await;
                });
            }
        });
        Node { url, heads, hashes }
    }

    fn ok_json(result: &str) -> String {
        let body = format!(r#"{{"jsonrpc":"2.0","id":1,"result":{result}}}"#);
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
    }

    const HASH: &str = "\"0x1111111111111111111111111111111111111111111111111111111111111111\"";

    fn chain_script(method: &str) -> Option<Reply> {
        match method {
            "eth_chainId" | "eth_getTransactionCount" | "eth_gasPrice" => {
                Some(Reply::Result("\"0x1\""))
            }
            "eth_estimateGas" => Some(Reply::Result("\"0x5208\"")),
            "eth_call" => Some(Reply::Result(
                "\"0x0000000000000000000000000000000000000000000000000000000000000000\"",
            )),
            _ => None,
        }
    }

    /// What an explicit `--rpc-url` with no deployment behind it resolves to.
    /// [`ChainTarget::Node`] with an override consults no deployment, so the
    /// client handed in is never used and needs no API key; the endpoint
    /// guards still run.
    async fn override_conn(ctx: &Ctx, url: &str) -> Result<ChainConnection, CmdError> {
        let keyless = TaskFastClient::anonymous(ctx.base_url()).unwrap();
        ChainConnection::resolve(ctx, &keyless, Some(url), ChainTarget::Node).await
    }

    async fn upstream_session(ctx: &Ctx, url: &str, receipt_timeout: Duration) -> TempoSession {
        TempoSession {
            chain: override_conn(ctx, url).await.unwrap(),
            signer: PrivateKeySigner::random(),
            keystore_path: None,
            receipt_timeout,
        }
    }

    fn to_and_data() -> (Address, Bytes) {
        (Address::repeat_byte(0x22), Bytes::from_static(b"\x01"))
    }

    #[tokio::test(start_paused = true)]
    async fn a_read_slower_than_the_deadline_times_out() {
        let node = spawn_node(|method, _| match method {
            "eth_chainId" => Reply::After(Duration::from_secs(45), "\"0x1\""),
            _ => Reply::Result("\"0x1\""),
        })
        .await;
        let ctx = upstream_ctx();

        let result = drive(async {
            override_conn(&ctx, &node.url)
                .await
                .unwrap()
                .verify_node()
                .await
        })
        .await;

        assert!(result.is_err(), "a 45 s read must hit the 30 s deadline");
        assert_eq!(node.heads_of("eth_chainid").len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_late_broadcast_acknowledgement_succeeds_on_the_typed_and_raw_routes() {
        let node = spawn_node(|method, nth| match method {
            "eth_sendRawTransaction" if nth == 1 => Reply::Ack(Some(Duration::from_secs(45))),
            "eth_sendRawTransaction" => Reply::Ack(Some(Duration::from_secs(90))),
            other => chain_script(other).unwrap(),
        })
        .await;
        let ctx = upstream_ctx();
        let session = upstream_session(&ctx, &node.url, Duration::from_mins(1)).await;
        let (to, data) = to_and_data();

        let hash = drive(session.send_transaction(to, data))
            .await
            .expect("typed route");
        let raw = drive(async {
            override_conn(&ctx, &node.url)
                .await
                .unwrap()
                .raw_call("eth_sendRawTransaction", serde_json::json!(["0x01"]))
                .await
        })
        .await
        .expect("raw route");

        assert_eq!(format!("{hash:#x}"), node.sent_tx_hashes()[0]);
        assert_eq!(raw, serde_json::json!(node.sent_tx_hashes()[1]));
        let sends = node.heads_of("eth_sendrawtransaction");
        assert_eq!(sends.len(), 2);
        assert!(sends.iter().all(|h| !h.contains("x-api-key")));
    }

    #[tokio::test(start_paused = true)]
    async fn a_broadcast_does_not_follow_a_redirect() {
        let target = wiremock::MockServer::start().await;
        let to_target = target.uri();
        let node = spawn_node(move |method, _| match method {
            "eth_sendRawTransaction" => Reply::Redirect(to_target.clone()),
            other => chain_script(other).unwrap(),
        })
        .await;
        let ctx = upstream_ctx();
        let session = upstream_session(&ctx, &node.url, Duration::from_mins(1)).await;
        let (to, data) = to_and_data();

        let result = drive(session.send_transaction(to, data)).await;

        assert!(result.is_err(), "a 307 is not a broadcast acknowledgement");
        assert!(target.received_requests().await.unwrap().is_empty());
        let sends = node.heads_of("eth_sendrawtransaction");
        assert_eq!(sends.len(), 1);
        assert!(!sends[0].contains("x-api-key"));
    }

    #[tokio::test(start_paused = true)]
    async fn a_receipt_request_timeout_does_not_end_the_receipt_wait() {
        let node = spawn_node(|method, nth| match (method, nth) {
            ("eth_sendRawTransaction", _) => Reply::Ack(None),
            ("eth_getTransactionReceipt", 1) => Reply::After(Duration::from_mins(10), "null"),
            ("eth_getTransactionReceipt", _) => Reply::Receipt(Some("0x1")),
            (other, _) => chain_script(other).unwrap(),
        })
        .await;
        let ctx = upstream_ctx();
        let session = upstream_session(&ctx, &node.url, Duration::from_mins(5)).await;
        let (to, data) = to_and_data();

        let hash = drive(session.send_transaction_and_wait(to, data, "escrow sign", None))
            .await
            .expect("the second receipt poll finalizes");

        assert_eq!(format!("{hash:#x}"), node.sent_tx_hashes()[0]);
        assert_eq!(node.heads_of("eth_gettransactionreceipt").len(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn a_malformed_receipt_gives_the_signed_hash_and_fixed_recovery_guidance() {
        let node = spawn_node(|method, _| match method {
            "eth_sendRawTransaction" => Reply::Ack(None),
            "eth_getTransactionReceipt" => Reply::Receipt(None),
            other => chain_script(other).unwrap(),
        })
        .await;
        let ctx = upstream_ctx();
        let session = upstream_session(&ctx, &node.url, Duration::from_secs(10)).await;
        let (to, data) = to_and_data();

        let err = drive(session.send_transaction_and_wait(to, data, "escrow sign", None))
            .await
            .expect_err("a receipt without a status cannot finalize");

        let message = err.to_string();
        assert!(message.contains(&node.sent_tx_hashes()[0]), "{message}");
        assert!(!message.contains(HASH.trim_matches('"')), "{message}");
        assert!(
            message.contains("its receipt was not observed")
                && !message.contains("missing status field"),
            "{message}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn an_approve_without_a_receipt_leaves_the_recorded_hash_unset() {
        let node = spawn_node(|method, _| match method {
            "eth_sendRawTransaction" => Reply::Ack(None),
            "eth_getTransactionReceipt" => Reply::Receipt(None),
            other => chain_script(other).unwrap(),
        })
        .await;
        let ctx = upstream_ctx();
        let session = upstream_session(&ctx, &node.url, Duration::from_secs(10)).await;
        let mut approved = None;

        let err = drive(session.ensure_allowance_recording(
            Address::repeat_byte(0x33),
            Address::repeat_byte(0x44),
            U256::from(5u64),
            || async { Ok(()) },
            &mut approved,
        ))
        .await
        .expect_err("no receipt, no confirmed approval");

        assert_eq!(approved, None);
        let message = err.to_string();
        assert!(message.contains(&node.sent_tx_hashes()[0]), "{message}");
        assert!(
            message.contains("its receipt was not observed"),
            "{message}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn the_receipt_wait_ends_at_the_receipt_timeout_even_with_a_stalled_request() {
        let node = spawn_node(|method, _| match method {
            "eth_sendRawTransaction" => Reply::Ack(None),
            "eth_getTransactionReceipt" => Reply::After(Duration::from_secs(45), "null"),
            other => chain_script(other).unwrap(),
        })
        .await;
        let ctx = upstream_ctx();
        let session = upstream_session(&ctx, &node.url, Duration::from_secs(35)).await;
        let (to, data) = to_and_data();
        let started = tokio::time::Instant::now();

        let err = drive(session.send_transaction_and_wait(to, data, "escrow sign", None))
            .await
            .expect_err("never mined within the budget");

        assert!(
            started.elapsed() < Duration::from_secs(36),
            "{:?}",
            started.elapsed()
        );
        let message = err.to_string();
        assert!(message.contains(&node.sent_tx_hashes()[0]), "{message}");
        assert!(!message.contains(HASH.trim_matches('"')), "{message}");
        assert!(
            message.contains("its receipt was not observed"),
            "{message}"
        );
        assert!(
            message.contains("Check that transaction before retrying"),
            "{message}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_write_method_keeps_no_total_timeout_while_a_read_has_one() {
        let node = spawn_node(|method, _| match method {
            "tempo_fundAddress" => Reply::After(Duration::from_secs(45), "true"),
            _ => Reply::After(Duration::from_secs(45), "\"0x1\""),
        })
        .await;
        let ctx = upstream_ctx();
        let conn = override_conn(&ctx, &node.url).await.unwrap();

        let write = drive(conn.raw_call("tempo_fundAddress", serde_json::json!(["0xabc"]))).await;
        let read = drive(conn.raw_call("eth_chainId", serde_json::json!([]))).await;

        assert_eq!(
            write.expect("a late write acknowledgement"),
            serde_json::json!(true)
        );
        assert!(read.is_err(), "a 45 s read hits the 30 s deadline");
    }

    #[tokio::test(start_paused = true)]
    async fn a_standard_read_outside_the_typed_wrappers_times_out() {
        let node = spawn_node(|_, _| Reply::After(Duration::from_secs(45), "{}")).await;
        let ctx = upstream_ctx();
        let conn = override_conn(&ctx, &node.url).await.unwrap();

        let err = drive(conn.raw_call("eth_getProof", serde_json::json!(["0x01", [], "latest"])))
            .await
            .expect_err("a 45 s read hits the 30 s deadline");

        assert!(
            matches!(&err, RpcError::Transport(e) if e.is_timeout()),
            "{err:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn the_shared_wait_names_the_signed_hash_when_the_acknowledgement_is_lost() {
        let node = spawn_node(|method, _| match method {
            "eth_sendRawTransaction" => Reply::Status(504),
            other => chain_script(other).unwrap(),
        })
        .await;
        let ctx = upstream_ctx();
        let session = upstream_session(&ctx, &node.url, Duration::from_mins(1)).await;
        let (to, data) = to_and_data();

        let err = drive(session.send_transaction_and_wait(to, data, "submit-work", None))
            .await
            .expect_err("a 504 broadcast is unconfirmed");

        let message = err.to_string();
        assert_eq!(err.code(), "server", "{message}");
        assert!(message.contains(&node.sent_tx_hashes()[0]), "{message}");
        assert!(
            message.contains("Check that transaction before retrying"),
            "{message}"
        );
        assert_eq!(
            message.matches("0x").count(),
            1,
            "only the signed hash: {message}"
        );
        assert_eq!(err.recovery().unwrap().operation, "submit_work");
    }

    #[tokio::test(start_paused = true)]
    async fn a_no_wait_send_rejects_an_acknowledgement_for_another_transaction() {
        let node = spawn_node(|method, _| match method {
            "eth_sendRawTransaction" => Reply::Result(HASH),
            other => chain_script(other).unwrap(),
        })
        .await;
        let ctx = upstream_ctx();
        let session = upstream_session(&ctx, &node.url, Duration::from_mins(1)).await;
        let (to, data) = to_and_data();

        let err = drive(session.send_transaction(to, data))
            .await
            .expect_err("a mismatched acknowledgement is not a success");

        let message = err.to_string();
        assert!(message.contains(&node.sent_tx_hashes()[0]), "{message}");
        assert!(message.contains("may have been sent"), "{message}");
        assert!(!message.contains(HASH.trim_matches('"')), "{message}");
        assert_eq!(err.recovery().unwrap().operation, "transaction");
    }

    #[tokio::test(start_paused = true)]
    async fn a_generic_jsonrpc_error_on_the_broadcast_keeps_the_signed_hash() {
        let node = spawn_node(|method, _| match method {
            "eth_sendRawTransaction" => Reply::Result("null"),
            other => chain_script(other).unwrap(),
        })
        .await;
        let ctx = upstream_ctx();
        let session = upstream_session(&ctx, &node.url, Duration::from_mins(1)).await;
        let (to, data) = to_and_data();

        let err = drive(session.send_transaction(to, data))
            .await
            .expect_err("null ack");

        assert!(err.to_string().contains(&node.sent_tx_hashes()[0]), "{err}");
    }

    #[tokio::test(start_paused = true)]
    async fn a_broadcast_that_never_answers_ends_at_the_deadline_with_the_signed_hash() {
        let node = spawn_node(|method, _| match method {
            "eth_sendRawTransaction" => Reply::After(Duration::from_hours(24), "null"),
            other => chain_script(other).unwrap(),
        })
        .await;
        let ctx = upstream_ctx();
        let session = upstream_session(&ctx, &node.url, Duration::from_mins(1)).await;
        let (to, data) = to_and_data();
        let started = tokio::time::Instant::now();

        let err = drive(session.send_transaction_and_wait(to, data, "submit-work", None))
            .await
            .expect_err("a silent node is unconfirmed");

        let message = err.to_string();
        assert!(message.contains(&node.sent_tx_hashes()[0]), "{message}");
        assert!(
            started.elapsed() < Duration::from_mins(2),
            "{:?}",
            started.elapsed()
        );
    }

    #[tokio::test(start_paused = true)]
    async fn an_unobserved_approval_is_marked_as_a_token_approval_not_a_bond() {
        let node = spawn_node(|method, _| match method {
            "eth_sendRawTransaction" => Reply::Ack(None),
            "eth_getTransactionReceipt" => Reply::Result("null"),
            other => chain_script(other).unwrap(),
        })
        .await;
        let ctx = upstream_ctx();
        let session = upstream_session(&ctx, &node.url, Duration::from_secs(5)).await;

        let err = drive(session.ensure_allowance(
            Address::repeat_byte(0x01),
            Address::repeat_byte(0x02),
            U256::from(100),
        ))
        .await
        .expect_err("the approval receipt never arrives");

        let recovery = err.recovery().expect("recovery facts");
        assert_eq!(recovery.operation, "token_approval");
        assert_eq!(recovery.state, "receipt_unobserved");
        assert_eq!(recovery.signed_tx_hash, node.sent_tx_hashes()[0]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_lost_approval_acknowledgement_is_still_a_token_approval() {
        let node = spawn_node(|method, _| match method {
            "eth_sendRawTransaction" => Reply::Status(504),
            other => chain_script(other).unwrap(),
        })
        .await;
        let ctx = upstream_ctx();
        let session = upstream_session(&ctx, &node.url, Duration::from_secs(5)).await;

        let err = drive(session.ensure_allowance(
            Address::repeat_byte(0x01),
            Address::repeat_byte(0x02),
            U256::from(100),
        ))
        .await
        .expect_err("the approval acknowledgement is lost");

        let recovery = err.recovery().expect("recovery facts");
        assert_eq!(recovery.operation, "token_approval");
        assert_eq!(recovery.state, "broadcast_unconfirmed");
    }

    #[tokio::test(start_paused = true)]
    async fn two_rate_limited_sends_with_a_30_second_retry_after_still_succeed() {
        let node = spawn_node(|method, nth| match method {
            "eth_sendRawTransaction" if nth <= 2 => Reply::RateLimited(30),
            "eth_sendRawTransaction" => Reply::Ack(None),
            other => chain_script(other).unwrap(),
        })
        .await;
        let ctx = upstream_ctx();
        let session = upstream_session(&ctx, &node.url, Duration::from_mins(1)).await;
        let (to, data) = to_and_data();

        let hash = drive(session.send_transaction(to, data))
            .await
            .expect("429 recovery is bounded by the retry count, not the send deadline");

        assert_eq!(format!("{hash:#x}"), node.sent_tx_hashes()[2]);
        assert_eq!(node.sent_tx_hashes().len(), 3);
    }

    #[tokio::test(start_paused = true)]
    async fn a_refused_send_shows_the_http_status_with_the_hash_but_no_body() {
        let node = spawn_node(|method, _| match method {
            "eth_sendRawTransaction" => Reply::Status(403),
            other => chain_script(other).unwrap(),
        })
        .await;
        let ctx = upstream_ctx();
        let session = upstream_session(&ctx, &node.url, Duration::from_mins(1)).await;
        let (to, data) = to_and_data();

        let err = drive(session.send_transaction(to, data))
            .await
            .expect_err("a 403 send is unconfirmed");

        let message = err.to_string();
        assert!(message.contains("HTTP 403"), "{message}");
        assert!(message.contains(&node.sent_tx_hashes()[0]), "{message}");
        assert!(
            message.contains("Check that transaction before retrying"),
            "{message}"
        );
        assert!(!message.contains(&node.url), "{message}");
    }
}
