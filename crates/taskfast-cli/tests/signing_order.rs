// SPDX-License-Identifier: MIT
//! One wallet-session order for every signing command (gh#459): check the RPC
//! node, read what the decision needs, then open the wallet.
//!
//! Each case drives a real command through its public `run`, with the TaskFast
//! API on wiremock and the Tempo node either the in-memory
//! [`MockTempoRpc`] registered under the deployment's proxy URL or, where a
//! separate process or a request header is what matters, a loopback JSON-RPC
//! server. The order is asserted from what a user can see — the reported
//! error, the action, the requests the server received and what was sent on
//! chain — never from a call log of internal functions.

mod common;

use std::path::PathBuf;
use std::sync::Arc;

use alloy_primitives::{keccak256, Address, B256, U256};
use alloy_signer_local::PrivateKeySigner;
use serde_json::{json, Value};
use wiremock::matchers::{body_partial_json, method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

use taskfast_agent::chain::{
    compute_escrow_id_v4, dispute_timeout_calldata, disputed_at_calldata, get_escrow_calldata,
    obligation_escrow_calldata, refund_requested_at_calldata, EscrowIdV4Params,
    ESCROW_STATE_DISPUTED, ESCROW_STATE_OPEN, ESCROW_STATE_PENDING_REFUND,
};
use taskfast_cli::cmd::bond::{BondStakeSource, Command as BondCommand, PostArgs};
use taskfast_cli::cmd::cast::{Command as CastCommand, SendArgs};
use taskfast_cli::cmd::escalate::{
    Command as EscalateCommand, SignArgs as EscalateSignArgs, TimeoutResolveArgs,
};
use taskfast_cli::cmd::escrow::{Command as EscrowCommand, SignArgs};
use taskfast_cli::cmd::fee::{Command as FeeCommand, RetryArgs};
use taskfast_cli::cmd::post::Args as PostTaskArgs;
use taskfast_cli::cmd::{CmdError, Ctx};
use taskfast_cli::tempo_session::{register_mock_rpc, MockTempoRpc};
use taskfast_cli::{Envelope, Environment};

const CHAIN_ID: u64 = 42_431;
/// What a misrouted or misconfigured node reports instead.
const WRONG_CHAIN_ID: u64 = 1;

const TASK_ID: &str = "00000000-0000-0000-0000-0000000000aa";
const BID_ID: &str = "00000000-0000-0000-0000-0000000000bb";
const BID_TASK_ID: &str = "00000000-0000-0000-0000-0000000000cc";
const TASK_ESCROW: &str = "0x0000000000000000000000000000000000000001";
const TOKEN: &str = "0x0000000000000000000000000000000000000002";
const WORKER: &str = "0x0000000000000000000000000000000000000003";
const PLATFORM: &str = "0x0000000000000000000000000000000000000004";
const ARBITRATOR: &str = "0x0000000000000000000000000000000000000005";
const BOND_CONTRACT: &str = "0x31de2fd7d1d4bfcfb3d2b4bfc30f6b46f2b55db2";
const ESCROW_ID: &str = "0xabababababababababababababababababababababababababababababababab";
const TASK_REF: &str = "0x0000000000000000000000000000000000000000000000000000000000000077";
const FEE_RECIPIENT: &str = "0x9999999999999999999999999999999999999999";

const BLOCK_TIME: u64 = 1_700_000_000;
const OPEN_DEADLINE: u64 = BLOCK_TIME + 900;
const DISPUTED_AT: u64 = 1_800_000_000;
const DISPUTE_TIMEOUT: u64 = 10_368_000;
const REFUND_DELAY: u64 = 604_800;
const REQUIRED_BOND: i64 = 5_000_000;

fn sel(sig: &str) -> [u8; 4] {
    keccak256(sig.as_bytes())[..4].try_into().unwrap()
}

fn sel_of(calldata: &[u8]) -> [u8; 4] {
    calldata[..4].try_into().unwrap()
}

fn word(n: u64) -> Vec<u8> {
    U256::from(n).to_be_bytes::<32>().to_vec()
}

fn data_of(env: &Envelope) -> Value {
    serde_json::to_value(env).expect("serialize envelope")["data"].clone()
}

fn keys_of(data: &Value) -> Vec<String> {
    let mut keys: Vec<String> = data
        .as_object()
        .expect("data object")
        .keys()
        .cloned()
        .collect();
    keys.sort();
    keys
}

// ─── wallets ──────────────────────────────────────────────────────────────

struct Keys {
    _tmp: tempfile::TempDir,
    keystore: PathBuf,
    password: PathBuf,
    wrong_password: PathBuf,
    address: Address,
}

fn fresh_keys() -> Keys {
    let signer = PrivateKeySigner::random();
    let tmp = tempfile::tempdir().unwrap();
    let keystore = tmp.path().join("wallet.json");
    taskfast_agent::keystore::save_signer(&signer, &keystore, "pw").unwrap();
    let password = tmp.path().join("pw");
    std::fs::write(&password, b"pw").unwrap();
    let wrong_password = tmp.path().join("wrong-pw");
    std::fs::write(&wrong_password, b"not-the-password").unwrap();
    Keys {
        address: signer.address(),
        _tmp: tmp,
        keystore,
        password,
        wrong_password,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Wallet {
    /// A keystore that opens.
    Works,
    /// No keystore file at that path: any command that needs a signer fails.
    Absent,
    /// The keystore is there, the password file holds the wrong password.
    WrongPassword,
}

/// True for every error a command reports because it could not open a wallet.
fn is_wallet_error(err: &CmdError) -> bool {
    match err {
        CmdError::Keystore(_) => true,
        CmdError::Usage(m) => m.contains("--keystore"),
        _ => false,
    }
}

/// True for the server error `verify_node` reports when the node cannot be
/// reached at all.
fn names_chain_id_call(err: &CmdError) -> bool {
    matches!(err, CmdError::Server(m) if m.contains("eth_chainId"))
}

/// The error a command reported, with the action it answered instead in the
/// panic message when it did not refuse at all.
fn refusal(result: Result<Envelope, CmdError>, case: &str) -> CmdError {
    match result {
        Err(err) => err,
        Ok(env) => panic!("{case} must refuse; it answered {}", data_of(&env)),
    }
}

fn code_of(err: &CmdError) -> String {
    match err {
        CmdError::Validation { code, .. } => code.clone(),
        other => panic!("expected a validation refusal, got {other:?}"),
    }
}

// ─── the commands that open a wallet ──────────────────────────────────────

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Cmd {
    Post,
    BondV3,
    BondV4,
    EscrowSign,
    EscalateSign,
    TimeoutResolve,
    FeeRetry,
    CastSend,
}

impl Cmd {
    /// Every command this issue puts on the one order. `submit-work`,
    /// `refund` and `payout-approval` keep their own order and have their own
    /// rows (X12 to X14).
    const ALL: [Cmd; 8] = [
        Cmd::Post,
        Cmd::BondV3,
        Cmd::BondV4,
        Cmd::EscrowSign,
        Cmd::EscalateSign,
        Cmd::TimeoutResolve,
        Cmd::FeeRetry,
        Cmd::CastSend,
    ];

    fn label(self) -> &'static str {
        match self {
            Cmd::Post => "post",
            Cmd::BondV3 => "bond post (v3)",
            Cmd::BondV4 => "bond post (v4)",
            Cmd::EscrowSign => "escrow sign",
            Cmd::EscalateSign => "escalate sign",
            Cmd::TimeoutResolve => "escalate timeout-resolve",
            Cmd::FeeRetry => "fee retry",
            Cmd::CastSend => "cast send",
        }
    }

    /// The action a dry run of this command reports when nothing refuses it.
    fn would(self) -> &'static str {
        match self {
            Cmd::Post => "would_post",
            Cmd::BondV3 | Cmd::BondV4 => "would_post_bond",
            Cmd::EscrowSign => "would_sign_escrow",
            Cmd::EscalateSign => "would_submit_dispute",
            Cmd::TimeoutResolve => "would_submit_timeout_resolve",
            Cmd::FeeRetry => "would_retry_fee",
            Cmd::CastSend => "would_send",
        }
    }
}

// ─── the rig ──────────────────────────────────────────────────────────────

struct Rig {
    api: MockServer,
    node: Arc<MockTempoRpc>,
    keys: Keys,
    state: tempfile::TempDir,
}

impl Rig {
    fn ctx(&self, dry_run: bool) -> Ctx {
        Ctx {
            api_key: Some("k".into()),
            environment: Environment::Local,
            api_base: Some(self.api.uri()),
            config_path: self.state.path().join("config.json"),
            dry_run,
            quiet: true,
            allow_custom_endpoints: true,
            ..Default::default()
        }
    }

    async fn writes(&self) -> Vec<String> {
        self.api
            .received_requests()
            .await
            .expect("request recording")
            .iter()
            .filter(|r| matches!(r.method.as_str(), "POST" | "PUT" | "DELETE"))
            .map(|r| format!("{} {}", r.method, r.url.path()))
            .collect()
    }

    async fn posts_to(&self, suffix: &str) -> usize {
        self.api
            .received_requests()
            .await
            .expect("request recording")
            .iter()
            .filter(|r| r.method.as_str() == "POST" && r.url.path().ends_with(suffix))
            .count()
    }
}

fn escrow_id_params(poster: Address) -> EscrowIdV4Params {
    EscrowIdV4Params {
        chain_id: CHAIN_ID,
        contract: TASK_ESCROW.parse().unwrap(),
        poster,
        task_ref: TASK_REF.parse().unwrap(),
        revision: 0,
        worker: WORKER.parse().unwrap(),
        token: TOKEN.parse().unwrap(),
        deposit: U256::from(75_000_000u64),
        platform_fee_amount: U256::from(3_750_000u64),
        platform: PLATFORM.parse().unwrap(),
        arbitrator: ARBITRATOR.parse().unwrap(),
        review_window: U256::from(86_400u64),
    }
}

fn expected_escrow_id(poster: Address) -> B256 {
    compute_escrow_id_v4(&escrow_id_params(poster))
}

fn escrow_params_json(poster: Address, amount: &str) -> Value {
    json!({
        "bid_id": BID_ID,
        "task_id": BID_TASK_ID,
        "amount": amount,
        "platform_fee_amount": "3.75",
        "worker_address": WORKER,
        "arbitrator_address": ARBITRATOR,
        "task_escrow_contract": TASK_ESCROW,
        "token_address": TOKEN,
        "platform_wallet": PLATFORM,
        "chain_id": CHAIN_ID as i64,
        "decimals": 6,
        "memo_text": null,
        "memo_hash": null,
        "review_window_seconds": 86_400,
        "poster_address": format!("{poster:#x}"),
        "task_ref": TASK_REF,
        "revision": 0,
        "open_deadline": OPEN_DEADLINE,
        "expected_escrow_id": format!("{:#x}", expected_escrow_id(poster)),
    })
}

fn bond_quote_json(generation: Option<&str>, status: &str, operator: Address) -> Value {
    let mut quote = json!({
        "required_amount": REQUIRED_BOND,
        "bond_status": status,
        "tier": "high_assurance",
    });
    if generation == Some("v4") {
        let o = quote.as_object_mut().unwrap();
        o.insert("task_ref".into(), json!(TASK_REF));
        o.insert("task_bond_contract".into(), json!(BOND_CONTRACT));
        o.insert("contract_generation".into(), json!("v4"));
        o.insert("contract_chain_id".into(), json!(CHAIN_ID));
        o.insert("operator_wallets".into(), json!([format!("{operator:#x}")]));
    }
    quote
}

async fn mount_json(api: &MockServer, verb: &str, route: String, status: u16, body: Value) {
    Mock::given(method(verb))
        .and(path(route))
        .respond_with(ResponseTemplate::new(status).set_body_json(body))
        .mount(api)
        .await;
}

async fn mount_network(api: &MockServer) {
    mount_json(
        api,
        "GET",
        "/config/network".into(),
        200,
        json!({
            "networks": { "testnet": {
                "chain_id": CHAIN_ID,
                "rpc_url": format!("{}/rpc/testnet", api.uri()),
                "wss_url": null,
                "explorer_url": null,
                "default_stablecoin": TOKEN,
                "task_bond_contract": BOND_CONTRACT,
            }},
        }),
    )
    .await;
}

/// The server facts a case changes: the bond status that makes a bond a no-op,
/// and the escrow terms that make `escrow sign` refuse.
#[derive(Clone, Copy, Default)]
struct Tweak {
    bond_status: Option<&'static str>,
    escrow_poster: Option<Address>,
    escrow_amount: Option<&'static str>,
}

/// Everything the TaskFast API and the node must serve for `cmd` to reach its
/// wallet on the happy path.
async fn rig_for(cmd: Cmd, node_chain: u64) -> Rig {
    rig_tuned(cmd, node_chain, Tweak::default()).await
}

async fn rig_tuned(cmd: Cmd, node_chain: u64, tweak: Tweak) -> Rig {
    let api = MockServer::start().await;
    let keys = fresh_keys();
    let state = common::private_tempdir();
    mount_network(&api).await;

    let node = Arc::new(MockTempoRpc::new());
    node.set_chain_id(node_chain);
    node.set_raw(
        "eth_getBlockByNumber",
        json!({ "timestamp": format!("{BLOCK_TIME:#x}") }),
    );
    register_mock_rpc(&format!("{}/rpc/testnet", api.uri()), node.clone());

    match cmd {
        Cmd::Post => {
            mount_json(
                &api,
                "POST",
                "/task_drafts".into(),
                201,
                json!({
                    "draft_id": uuid::Uuid::new_v4(),
                    "payload_to_sign": fee_calldata(),
                    "token_address": TOKEN,
                }),
            )
            .await;
            Mock::given(method("POST"))
                .and(wiremock::matchers::path_regex(r"^/task_drafts/.+/submit$"))
                .respond_with(ResponseTemplate::new(201).set_body_json(json!({
                    "id": TASK_ID,
                    "status": "open",
                    "submission_fee_status": "pending_confirmation",
                })))
                .mount(&api)
                .await;
        }
        Cmd::BondV3 | Cmd::BondV4 => {
            let generation = (cmd == Cmd::BondV4).then_some("v4");
            mount_json(
                &api,
                "GET",
                format!("/tasks/{TASK_ID}/stake/quote"),
                200,
                bond_quote_json(
                    generation,
                    tweak.bond_status.unwrap_or("posting"),
                    keys.address,
                ),
            )
            .await;
            mount_json(
                &api,
                "POST",
                format!("/tasks/{TASK_ID}/stake/report"),
                200,
                json!({ "task_id": TASK_ID, "status": "posted", "verification": "pending" }),
            )
            .await;
            node.set_balance(
                TOKEN.parse().unwrap(),
                keys.address,
                U256::from(100_000_000u64),
            );
            node.set_allowance(
                TOKEN.parse().unwrap(),
                keys.address,
                BOND_CONTRACT.parse().unwrap(),
                U256::from(100_000_000u64),
            );
            // No bond on chain yet: the v4 lookup reverts with BondNotFound.
            node.set_call_revert_data(sel("getBond(bytes32)"), sel("BondNotFound()").to_vec());
        }
        Cmd::EscrowSign => {
            let poster = tweak.escrow_poster.unwrap_or(keys.address);
            let amount = tweak.escrow_amount.unwrap_or("75.00");
            Mock::given(method("GET"))
                .and(path(format!("/bids/{BID_ID}/escrow/params")))
                .and(query_param("review_clock", "3"))
                .respond_with(
                    ResponseTemplate::new(200).set_body_json(escrow_params_json(poster, amount)),
                )
                .mount(&api)
                .await;
            mount_json(
                &api,
                "POST",
                format!("/bids/{BID_ID}/escrow/finalize"),
                200,
                json!({
                    "bid_id": BID_ID, "task_id": BID_TASK_ID,
                    "status": "accepted", "task_status": "payment_pending",
                }),
            )
            .await;
            node.set_balance(
                TOKEN.parse().unwrap(),
                keys.address,
                U256::from(100_000_000u64),
            );
            node.set_allowance(
                TOKEN.parse().unwrap(),
                keys.address,
                TASK_ESCROW.parse().unwrap(),
                U256::from(100_000_000u64),
            );
            node.set_call_result(sel("obligationEscrow(address,bytes32)"), vec![0u8; 32]);
        }
        Cmd::EscalateSign => {
            mount_json(
                &api,
                "GET",
                format!("/tasks/{TASK_ID}/dispute/signing-params"),
                200,
                json!({
                    "task_id": TASK_ID,
                    "phase": "awaiting_signature",
                    "escalation_deadline": "2026-12-01T00:00:00Z",
                    "lapse_pending": false,
                    "chain_id": CHAIN_ID as i64,
                    "task_escrow_contract": TASK_ESCROW,
                    "escrow_id": ESCROW_ID,
                    "poster_wallet_address": format!("{:#x}", keys.address),
                }),
            )
            .await;
        }
        Cmd::TimeoutResolve => {
            mount_json(
                &api,
                "GET",
                format!("/tasks/{TASK_ID}"),
                200,
                json!({
                    "id": TASK_ID,
                    "status": "disputed",
                    "escrow_id": ESCROW_ID,
                    "settlement_domain": {
                        "chain_id": CHAIN_ID as i64,
                        "verifying_contract": TASK_ESCROW,
                    },
                }),
            )
            .await;
            disputed_chain(&node, ESCROW_STATE_DISPUTED, DISPUTED_AT + DISPUTE_TIMEOUT);
        }
        Cmd::FeeRetry => {
            mount_json(
                &api,
                "GET",
                format!("/tasks/{TASK_ID}/retry-fee"),
                200,
                json!({
                    "token_address": TOKEN,
                    "recipient": FEE_RECIPIENT,
                    "amount": "250000",
                    "memo_text": null,
                    "memo_hash": null,
                    "payload_to_sign": fee_calldata(),
                }),
            )
            .await;
            mount_json(
                &api,
                "POST",
                format!("/tasks/{TASK_ID}/retry-fee"),
                200,
                json!({ "task_id": TASK_ID, "status": "pending_evaluation", "message": "ok" }),
            )
            .await;
        }
        Cmd::CastSend => {}
    }

    Rig {
        api,
        node,
        keys,
        state,
    }
}

/// An ERC-20 `transfer(address,uint256)` to the fee recipient, the shape both
/// `post` and `fee retry` get from the server.
fn fee_calldata() -> String {
    use alloy_sol_types::SolCall;
    let call = taskfast_cli::cmd::fee::transferCall {
        to: FEE_RECIPIENT.parse().unwrap(),
        amount: U256::from(250_000u64),
    };
    format!("0x{}", hex::encode(call.abi_encode()))
}

/// Serve the three reads plus the clock that `timeout-resolve` makes.
fn disputed_chain(node: &MockTempoRpc, state: u8, block_ts: u64) {
    let id: B256 = ESCROW_ID.parse().unwrap();
    let mut get_escrow = vec![0u8; 32 * 7];
    get_escrow.extend(word(u64::from(state)));
    node.set_call_result(sel_of(&get_escrow_calldata(id)), get_escrow);
    node.set_call_result(sel_of(&disputed_at_calldata(id)), word(DISPUTED_AT));
    node.set_call_result(sel_of(&dispute_timeout_calldata()), word(DISPUTE_TIMEOUT));
    node.set_raw(
        "eth_getBlockByNumber",
        json!({ "timestamp": format!("{block_ts:#x}") }),
    );
}

// ─── driving each command ─────────────────────────────────────────────────

async fn drive(
    cmd: Cmd,
    rig: &Rig,
    dry_run: bool,
    wallet: Wallet,
    rpc_url: Option<String>,
) -> Result<Envelope, CmdError> {
    let ctx = rig.ctx(dry_run);
    let keystore = match wallet {
        Wallet::Absent => "/nonexistent/wallet.json".to_string(),
        _ => rig.keys.keystore.display().to_string(),
    };
    let password = match wallet {
        Wallet::WrongPassword => rig.keys.wrong_password.clone(),
        _ => rig.keys.password.clone(),
    };
    let address = format!("{:#x}", rig.keys.address);
    match cmd {
        Cmd::Post => {
            taskfast_cli::cmd::post::run(
                &ctx,
                PostTaskArgs {
                    title: "a task".into(),
                    description: "a description".into(),
                    budget: Some("1.00".into()),
                    capabilities: vec!["testing".into()],
                    criteria: vec![],
                    criteria_file: None,
                    pickup_deadline_hours: 24,
                    execution_deadline: None,
                    venue: None,
                    wallet_address: Some(address),
                    keystore: Some(keystore),
                    wallet_password_file: Some(password),
                    rpc_url,
                    yes: false,
                },
            )
            .await
        }
        Cmd::BondV3 | Cmd::BondV4 => {
            taskfast_cli::cmd::bond::run(
                &ctx,
                BondCommand::Post(PostArgs {
                    task_id: TASK_ID.into(),
                    task_bond: None,
                    token: None,
                    amount: None,
                    source: BondStakeSource::OperatorSelf,
                    keystore: Some(keystore),
                    wallet_password_file: Some(password),
                    wallet_address: None,
                    rpc_url,
                    skip_allowance_check: false,
                    receipt_timeout: None,
                    verify_timeout: Some(std::time::Duration::ZERO),
                }),
            )
            .await
        }
        Cmd::EscrowSign => {
            taskfast_cli::cmd::escrow::run(
                &ctx,
                EscrowCommand::Sign(SignArgs {
                    bid_id: BID_ID.into(),
                    keystore: Some(keystore),
                    wallet_password_file: Some(password),
                    wallet_address: None,
                    rpc_url,
                    skip_allowance_check: false,
                    receipt_timeout: None,
                }),
            )
            .await
        }
        Cmd::EscalateSign => {
            taskfast_cli::cmd::escalate::run(
                &ctx,
                EscalateCommand::Sign(EscalateSignArgs {
                    task_id: TASK_ID.into(),
                    keystore: Some(keystore),
                    wallet_password_file: Some(password),
                    wallet_address: None,
                    rpc_url,
                    receipt_timeout: None,
                }),
            )
            .await
        }
        Cmd::TimeoutResolve => {
            taskfast_cli::cmd::escalate::run(
                &ctx,
                EscalateCommand::TimeoutResolve(TimeoutResolveArgs {
                    task_id: TASK_ID.into(),
                    keystore: Some(keystore),
                    wallet_password_file: Some(password),
                    wallet_address: None,
                    rpc_url,
                    receipt_timeout: None,
                }),
            )
            .await
        }
        Cmd::FeeRetry => {
            taskfast_cli::cmd::fee::run(
                &ctx,
                FeeCommand::Retry(RetryArgs {
                    task_id: TASK_ID.into(),
                    submission_fee_voucher: None,
                    discard_saved_voucher: None,
                    wallet_address: None,
                    keystore: Some(keystore),
                    wallet_password_file: Some(password),
                    rpc_url,
                }),
            )
            .await
        }
        Cmd::CastSend => {
            taskfast_cli::cmd::cast::run(
                &ctx,
                CastCommand::Send(SendArgs {
                    to: TOKEN.into(),
                    sig: "approve(address,uint256)".into(),
                    args: vec![PLATFORM.into(), "5000000".into()],
                    keystore: Some(keystore),
                    wallet_password_file: Some(password),
                    wallet_address: None,
                    rpc_url,
                    receipt_timeout: None,
                }),
            )
            .await
        }
    }
}

// ─── X1 ───────────────────────────────────────────────────────────────────

/// C1/R1. The node check comes first, so a node on the wrong chain is what the
/// user is told about even when the keystore is missing too. At the base every
/// one of these reports the wallet instead, and `post` and `fee retry` succeed.
#[tokio::test]
async fn every_signing_command_reports_the_node_before_the_wallet() {
    for cmd in Cmd::ALL {
        for dry_run in [false, true] {
            let case = format!("{} dry_run={dry_run}", cmd.label());
            let rig = rig_for(cmd, WRONG_CHAIN_ID).await;

            let err = drive(cmd, &rig, dry_run, Wallet::Absent, None)
                .await
                .err()
                .unwrap_or_else(|| panic!("{case}: a wrong-chain node must refuse"));

            assert_eq!(code_of(&err), "chain_id_mismatch", "{case}: {err:?}");
            assert!(
                rig.node.sent_transactions().is_empty(),
                "{case}: nothing may be sent"
            );
            assert_eq!(rig.writes().await, Vec::<String>::new(), "{case}");
        }
    }
}

// ─── X2 ───────────────────────────────────────────────────────────────────

/// C1/R2. `post` keeps preparing the draft before the unlock (the server owns
/// the fee calldata), but the node is checked before the draft exists, so a
/// bad node never leaves an orphan draft behind.
#[tokio::test]
async fn post_prepares_the_draft_after_the_node_check_and_before_the_unlock() {
    let bad = rig_for(Cmd::Post, WRONG_CHAIN_ID).await;
    let err = drive(Cmd::Post, &bad, false, Wallet::Absent, None)
        .await
        .expect_err("a wrong-chain node must refuse");
    assert_eq!(code_of(&err), "chain_id_mismatch", "{err:?}");
    assert_eq!(
        bad.posts_to("/task_drafts").await,
        0,
        "no draft was prepared"
    );

    let good = rig_for(Cmd::Post, CHAIN_ID).await;
    let err = drive(Cmd::Post, &good, false, Wallet::Absent, None)
        .await
        .expect_err("an absent keystore must refuse");
    assert!(is_wallet_error(&err), "{err:?}");
    assert_eq!(
        good.posts_to("/task_drafts").await,
        1,
        "the draft is prepared exactly once, before the unlock"
    );
    assert_eq!(good.node.sent_transactions().len(), 0);
    assert_eq!(good.posts_to("/submit").await, 0, "no draft was submitted");
}

// ─── X3 ───────────────────────────────────────────────────────────────────

/// C2/R3. A command whose on-chain or server reads already settle the answer
/// ends without asking for a password at all.
#[tokio::test]
async fn nothing_to_sign_never_opens_the_wallet() {
    for dry_run in [false, true] {
        // An escrow whose funding key already holds the expected id.
        let funded = rig_for(Cmd::EscrowSign, CHAIN_ID).await;
        let id = expected_escrow_id(funded.keys.address);
        funded.node.set_call_result(
            sel("obligationEscrow(address,bytes32)"),
            id.as_slice().to_vec(),
        );
        let env = drive(Cmd::EscrowSign, &funded, dry_run, Wallet::Absent, None)
            .await
            .unwrap_or_else(|e| panic!("dry_run={dry_run}: already funded is success: {e:?}"));
        assert_eq!(data_of(&env)["action"], "already_funded");
        assert_eq!(funded.node.sent_transactions().len(), 0);

        // Control: the same absent keystore with an empty funding key must
        // fail on the wallet, which is what proves the keystore is absent.
        let empty = rig_for(Cmd::EscrowSign, CHAIN_ID).await;
        let err = drive(Cmd::EscrowSign, &empty, dry_run, Wallet::Absent, None)
            .await
            .expect_err("an empty key needs the wallet");
        assert!(is_wallet_error(&err), "dry_run={dry_run}: {err:?}");

        // An escrow that is not disputed, and one whose timeout has not run.
        let not_disputed = rig_for(Cmd::TimeoutResolve, CHAIN_ID).await;
        disputed_chain(
            &not_disputed.node,
            ESCROW_STATE_OPEN,
            DISPUTED_AT + DISPUTE_TIMEOUT,
        );
        let err = drive(
            Cmd::TimeoutResolve,
            &not_disputed,
            dry_run,
            Wallet::Absent,
            None,
        )
        .await
        .expect_err("only a disputed escrow can time out");
        assert_eq!(code_of(&err), "escrow_not_disputed");

        let too_early = rig_for(Cmd::TimeoutResolve, CHAIN_ID).await;
        disputed_chain(
            &too_early.node,
            ESCROW_STATE_DISPUTED,
            DISPUTED_AT + DISPUTE_TIMEOUT - 1,
        );
        let err = drive(
            Cmd::TimeoutResolve,
            &too_early,
            dry_run,
            Wallet::Absent,
            None,
        )
        .await
        .expect_err("the timeout has not elapsed");
        assert_eq!(code_of(&err), "dispute_timeout_not_elapsed");

        // A bond the server already reports as posted.
        let posted = rig_tuned(
            Cmd::BondV3,
            CHAIN_ID,
            Tweak {
                bond_status: Some("posted"),
                ..Tweak::default()
            },
        )
        .await;
        let env = drive(Cmd::BondV3, &posted, dry_run, Wallet::Absent, None)
            .await
            .expect("a posted bond is a no-op");
        assert_eq!(data_of(&env)["action"], "already_posted");
    }
}

// ─── X4 ───────────────────────────────────────────────────────────────────

/// C3/R4. A dry run is a rehearsal of the real thing: it opens the wallet it
/// would sign with and it talks to the node it would send to. At the base
/// `post` and `fee retry` answer `would_*` in all three cases.
#[tokio::test]
async fn every_signing_dry_run_needs_the_wallet_and_the_node() {
    // One closed loopback port, shared: binding it is what keeps it closed.
    let (dead_rpc, _socket) = common::refused_server();

    for cmd in Cmd::ALL {
        let case = cmd.label();

        let rig = rig_for(cmd, CHAIN_ID).await;
        let err = refusal(
            drive(cmd, &rig, true, Wallet::WrongPassword, None).await,
            &format!("{case}: a bad password"),
        );
        assert!(is_wallet_error(&err), "{case}: {err:?}");

        let rig = rig_for(cmd, CHAIN_ID).await;
        let err = refusal(
            drive(cmd, &rig, true, Wallet::Works, Some(dead_rpc.clone())).await,
            &format!("{case}: a dead node"),
        );
        assert!(names_chain_id_call(&err), "{case}: {err:?}");

        let rig = rig_for(cmd, CHAIN_ID).await;
        let env = drive(cmd, &rig, true, Wallet::Works, None)
            .await
            .unwrap_or_else(|e| panic!("{case}: a good wallet and node previews: {e:?}"));
        assert_eq!(data_of(&env)["action"], cmd.would(), "{case}");
    }
}

// ─── X5 ───────────────────────────────────────────────────────────────────

/// C3/R4. Opening the wallet in a dry run must not turn into sending with it.
#[tokio::test]
async fn every_signing_dry_run_sends_nothing() {
    for cmd in Cmd::ALL {
        let case = cmd.label();
        let rig = rig_for(cmd, CHAIN_ID).await;

        let env = drive(cmd, &rig, true, Wallet::Works, None)
            .await
            .unwrap_or_else(|e| panic!("{case}: dry run previews: {e:?}"));

        assert_eq!(data_of(&env)["action"], cmd.would(), "{case}");
        assert!(
            rig.node.sent_transactions().is_empty(),
            "{case}: no transaction may be signed and handed to the node"
        );
        let raw: Vec<String> = rig
            .node
            .raw_calls()
            .into_iter()
            .map(|(m, _)| m)
            .filter(|m| m == "eth_sendRawTransaction")
            .collect();
        assert_eq!(raw, Vec::<String>::new(), "{case}");
        assert_eq!(rig.writes().await, Vec::<String>::new(), "{case}");
    }
}

// ─── X6 ───────────────────────────────────────────────────────────────────

/// How the agent kit invokes a dry run: `--env local`, `--dry-run`, the
/// password file in `=` form and `--` before the positional id.
struct KitRun {
    stdout: String,
    stderr: String,
    code: Option<i32>,
}

impl KitRun {
    fn data(&self, case: &str) -> Value {
        let envelope: Value = serde_json::from_str(&self.stdout).unwrap_or_else(|e| {
            panic!(
                "{case}: no JSON envelope ({e}): stdout={:?} stderr={:?}",
                self.stdout, self.stderr
            )
        });
        assert_eq!(
            envelope["ok"], true,
            "{case}: stdout={:?} stderr={:?}",
            self.stdout, self.stderr
        );
        assert_eq!(envelope["dry_run"], true, "{case}");
        envelope["data"].clone()
    }
}

/// Answer one JSON-RPC method on the deployment's own proxy route, so the
/// binary reaches a node without an `--rpc-url` override.
async fn mount_rpc(api: &MockServer, rpc_method: &'static str, result: Value) {
    Mock::given(method("POST"))
        .and(path("/rpc/testnet"))
        .and(body_partial_json(json!({ "method": rpc_method })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "jsonrpc": "2.0", "id": 1, "result": result,
        })))
        .mount(api)
        .await;
}

async fn kit_run(api: &MockServer, keys: &Keys, verb: &[&str], id: &str) -> KitRun {
    let home = common::private_tempdir();
    let (base, home_path) = (api.uri(), home.path().to_path_buf());
    let (keystore, password) = (
        keys.keystore.display().to_string(),
        keys.password.display().to_string(),
    );
    let verb: Vec<String> = verb.iter().map(|s| (*s).to_string()).collect();
    let id = id.to_string();
    tokio::task::spawn_blocking(move || {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_taskfast"))
            .current_dir(&home_path)
            .env_clear()
            .env("HOME", &home_path)
            .env("TMPDIR", &home_path)
            .args(["--no-trace", "--env", "local"])
            .args(["--api-base", &base, "--api-key", "k"])
            .args(&verb)
            .arg("--dry-run")
            .arg(format!("--keystore={keystore}"))
            .arg(format!("--wallet-password-file={password}"))
            .arg("--")
            .arg(&id)
            .output()
            .expect("run taskfast");
        KitRun {
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
            code: output.status.code(),
        }
    })
    .await
    .unwrap()
}

/// C4/R6. The three dry runs the agent kit makes keep their arguments, their
/// action and every reply field the kit reads.
#[tokio::test]
async fn agent_kit_dry_runs_keep_their_arguments_and_reply_fields() {
    // ---- bond post, v3 and v4 -------------------------------------------
    for generation in [None, Some("v4")] {
        let case = format!("bond post {generation:?}");
        let api = MockServer::start().await;
        let keys = fresh_keys();
        mount_network(&api).await;
        mount_rpc(&api, "eth_chainId", json!(format!("{CHAIN_ID:#x}"))).await;
        mount_json(
            &api,
            "GET",
            format!("/tasks/{TASK_ID}/stake/quote"),
            200,
            bond_quote_json(generation, "posting", keys.address),
        )
        .await;

        let run = kit_run(&api, &keys, &["bond", "post"], TASK_ID).await;
        assert_eq!(run.code, Some(0), "{case}: {:?}", run.stderr);
        let d = run.data(&case);
        let mut want = vec![
            "action",
            "amount",
            "chain_id",
            "post_calldata",
            "rpc_url",
            "task_bond",
            "task_id",
            "task_ref",
            "token",
        ];
        if generation.is_none() {
            want.push("salt");
        }
        want.sort_unstable();
        assert_eq!(keys_of(&d), want, "{case}");
        assert_eq!(d["action"], "would_post_bond", "{case}");
        assert_eq!(d["amount"], REQUIRED_BOND, "{case}");
        assert_eq!(
            d["token"].as_str().unwrap().to_lowercase(),
            TOKEN.to_lowercase(),
            "{case}"
        );
        assert_eq!(d["task_id"], TASK_ID, "{case}");
        assert_eq!(d["chain_id"], CHAIN_ID, "{case}");
    }

    // ---- escrow refund: waiting, then would_refund -----------------------
    for (state, action) in [
        (ESCROW_STATE_PENDING_REFUND, "waiting"),
        (ESCROW_STATE_OPEN, "would_refund"),
    ] {
        let case = format!("escrow refund {action}");
        let api = MockServer::start().await;
        let keys = fresh_keys();
        mount_network(&api).await;
        mount_rpc(&api, "eth_chainId", json!(format!("{CHAIN_ID:#x}"))).await;
        mount_json(
            &api,
            "GET",
            format!("/tasks/{TASK_ID}/payment/refund"),
            200,
            json!({
                "task_id": TASK_ID,
                "payment_id": BID_ID,
                "payment_status": "refund_pending",
                "escrow_id": ESCROW_ID,
                "task_escrow_contract": TASK_ESCROW,
                "chain_id": CHAIN_ID as i64,
                "refund_requested_at": null,
                "refund_delay_seconds": REFUND_DELAY as i64,
                "next_step": "request_refund",
            }),
        )
        .await;
        let id: B256 = ESCROW_ID.parse().unwrap();
        let mut get_escrow = vec![0u8; 12];
        get_escrow.extend_from_slice(keys.address.as_slice());
        get_escrow.extend(vec![0u8; 32 * 6]);
        get_escrow.extend(word(u64::from(state)));
        mount_eth_call(&api, sel_of(&get_escrow_calldata(id)), get_escrow).await;
        mount_eth_call(
            &api,
            sel_of(&refund_requested_at_calldata(id)),
            word(BLOCK_TIME),
        )
        .await;
        mount_rpc(
            &api,
            "eth_getBlockByNumber",
            json!({ "timestamp": format!("{BLOCK_TIME:#x}") }),
        )
        .await;

        let run = kit_run(&api, &keys, &["escrow", "refund"], TASK_ID).await;
        assert_eq!(run.code, Some(0), "{case}: {:?}", run.stderr);
        let d = run.data(&case);
        let want: Vec<&str> = match action {
            "waiting" => vec![
                "action",
                "chain_id",
                "escrow_id",
                "executable_at",
                "seconds_left",
                "task_id",
                "to",
            ],
            _ => vec![
                "action",
                "calldata",
                "chain_id",
                "escrow_id",
                "from",
                "task_id",
                "to",
            ],
        };
        assert_eq!(keys_of(&d), want, "{case}");
        assert_eq!(d["action"], action, "{case}");
        assert_eq!(d["task_id"], TASK_ID, "{case}");
        assert_eq!(d["escrow_id"], ESCROW_ID, "{case}");
        assert_eq!(d["to"], TASK_ESCROW, "{case}");
        assert_eq!(d["chain_id"], CHAIN_ID, "{case}");
        if action == "waiting" {
            assert_eq!(d["executable_at"], BLOCK_TIME + REFUND_DELAY, "{case}");
            assert_eq!(d["seconds_left"], REFUND_DELAY, "{case}");
        } else {
            assert_eq!(d["from"], format!("{:#x}", keys.address), "{case}");
        }
    }

    // ---- escrow sign: already_funded, then would_sign_escrow -------------
    for funded in [true, false] {
        let case = format!("escrow sign funded={funded}");
        let api = MockServer::start().await;
        let keys = fresh_keys();
        mount_network(&api).await;
        mount_rpc(&api, "eth_chainId", json!(format!("{CHAIN_ID:#x}"))).await;
        Mock::given(method("GET"))
            .and(path(format!("/bids/{BID_ID}/escrow/params")))
            .and(query_param("review_clock", "3"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(escrow_params_json(keys.address, "75.00")),
            )
            .mount(&api)
            .await;
        let expected = expected_escrow_id(keys.address);
        let key = if funded {
            expected.as_slice().to_vec()
        } else {
            vec![0u8; 32]
        };
        mount_eth_call(
            &api,
            sel_of(&obligation_escrow_calldata(
                keys.address,
                TASK_REF.parse().unwrap(),
            )),
            key,
        )
        .await;
        mount_rpc(
            &api,
            "eth_getBlockByNumber",
            json!({ "timestamp": format!("{BLOCK_TIME:#x}") }),
        )
        .await;

        let run = kit_run(&api, &keys, &["escrow", "sign"], BID_ID).await;
        assert_eq!(run.code, Some(0), "{case}: {:?}", run.stderr);
        let d = run.data(&case);
        if funded {
            assert_eq!(keys_of(&d), ["action", "escrow_id"], "{case}");
            assert_eq!(d["action"], "already_funded", "{case}");
            assert_eq!(d["escrow_id"], format!("{expected:#x}"), "{case}");
            continue;
        }
        assert_eq!(
            keys_of(&d),
            [
                "action",
                "arbitrator",
                "bid_id",
                "domain",
                "escrow_id",
                "memo_hash",
                "open_calldata",
                "open_deadline",
                "revision",
                "rpc_url",
                "task_id",
                "task_ref",
            ],
            "{case}"
        );
        assert_eq!(d["action"], "would_sign_escrow", "{case}");
        assert_eq!(d["bid_id"], BID_ID, "{case}");
        assert_eq!(d["task_id"], BID_TASK_ID, "{case}");
        assert_eq!(d["task_ref"], TASK_REF, "{case}");
        assert_eq!(d["revision"], 0, "{case}");
        assert_eq!(d["open_deadline"], OPEN_DEADLINE, "{case}");
        assert_eq!(d["escrow_id"], format!("{expected:#x}"), "{case}");
    }
}

/// Answer `eth_call` for one selector on the deployment's proxy route.
async fn mount_eth_call(api: &MockServer, selector: [u8; 4], result: Vec<u8>) {
    Mock::given(method("POST"))
        .and(path("/rpc/testnet"))
        .and(body_partial_json(json!({ "method": "eth_call" })))
        .and(CalldataPrefix(selector))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "jsonrpc": "2.0", "id": 1, "result": format!("0x{}", hex::encode(result)),
        })))
        .mount(api)
        .await;
}

/// Matches an `eth_call` whose calldata starts with this selector.
struct CalldataPrefix([u8; 4]);

impl wiremock::Match for CalldataPrefix {
    fn matches(&self, request: &wiremock::Request) -> bool {
        let want = format!("0x{}", hex::encode(self.0));
        serde_json::from_slice::<Value>(&request.body)
            .ok()
            .and_then(|v| v["params"][0]["data"].as_str().map(str::to_string))
            .is_some_and(|data| data.starts_with(&want))
    }
}

// ─── X7 ───────────────────────────────────────────────────────────────────

/// C4/R7. The deadline is a live-run refusal. A dry run reports the deadline
/// it was given and leaves judging it to the run that would really send.
#[tokio::test]
async fn escrow_sign_dry_run_reports_but_does_not_judge_the_open_deadline() {
    let rig = rig_for(Cmd::EscrowSign, CHAIN_ID).await;
    rig.node.set_raw(
        "eth_getBlockByNumber",
        json!({ "timestamp": format!("{:#x}", OPEN_DEADLINE - 1) }),
    );

    let env = drive(Cmd::EscrowSign, &rig, true, Wallet::Works, None)
        .await
        .expect("a dry run reports a bid near its deadline");
    let d = data_of(&env);
    assert_eq!(d["action"], "would_sign_escrow");
    assert_eq!(d["open_deadline"], OPEN_DEADLINE);
    assert_eq!(rig.node.sent_transactions().len(), 0);

    let live = rig_for(Cmd::EscrowSign, CHAIN_ID).await;
    live.node.set_raw(
        "eth_getBlockByNumber",
        json!({ "timestamp": format!("{:#x}", OPEN_DEADLINE - 1) }),
    );
    let err = drive(Cmd::EscrowSign, &live, false, Wallet::Works, None)
        .await
        .expect_err("a live run refuses a doomed open");
    assert_eq!(code_of(&err), "funding_request_expiring");
    assert_eq!(live.node.sent_transactions().len(), 0);
}

// ─── X8 ───────────────────────────────────────────────────────────────────

/// C5/R8. Reading the funding key before the unlock must not cost either
/// refuse-to-sign guard: a wallet that is not the poster, and terms whose id
/// does not match, both still stop `escrow sign` before anything is sent.
#[tokio::test]
async fn escrow_sign_still_refuses_a_wrong_poster_and_a_wrong_id_before_any_send() {
    for dry_run in [false, true] {
        let case = format!("dry_run={dry_run}");

        // The served poster is another wallet; the keystore opens fine.
        let other = PrivateKeySigner::random().address();
        let wrong_wallet = rig_tuned(
            Cmd::EscrowSign,
            CHAIN_ID,
            Tweak {
                escrow_poster: Some(other),
                ..Tweak::default()
            },
        )
        .await;
        let err = drive(Cmd::EscrowSign, &wrong_wallet, dry_run, Wallet::Works, None)
            .await
            .expect_err("a wallet that is not the poster must refuse");
        assert_eq!(code_of(&err), "poster_wallet_mismatch", "{case}");
        assert!(wrong_wallet.node.sent_transactions().is_empty(), "{case}");

        // One changed term, and no keystore at all: the id check is what
        // answers, so it cannot be hiding behind the unlock.
        let changed = rig_tuned(
            Cmd::EscrowSign,
            CHAIN_ID,
            Tweak {
                escrow_amount: Some("75.01"),
                ..Tweak::default()
            },
        )
        .await;
        let err = drive(Cmd::EscrowSign, &changed, dry_run, Wallet::Absent, None)
            .await
            .expect_err("changed terms must refuse");
        assert_eq!(code_of(&err), "funding_terms_mismatch", "{case}");
        assert!(changed.node.sent_transactions().is_empty(), "{case}");
    }
}
