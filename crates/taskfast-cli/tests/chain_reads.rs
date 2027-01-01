// SPDX-License-Identifier: MIT
//! What `escrow`, `escalate` and `bond post` ask the chain about an escrow or a
//! bond, when they ask it relative to the wallet, and what each makes of an
//! absent or unreadable value. wiremock serves the API and a JSON-RPC node that
//! records every call and whether the wallet lock was held.

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use alloy_primitives::{keccak256, Address, B256, U256};
use alloy_signer_local::PrivateKeySigner;
use serde_json::{json, Value};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

use alloy_sol_types::SolCall;
use taskfast_agent::chain::{
    compute_bond_id_v4, compute_escrow_id_v4, dispute_timeout_calldata, disputed_at_calldata,
    execute_refund_calldata, get_bond_calldata, get_escrow_calldata, obligation_escrow_calldata,
    open_calldata_v4, post_calldata_v4, refund_calldata, refund_requested_at_calldata,
    review_window_of_calldata, submit_work_calldata, submitted_at_of_calldata, EscrowIdV4Params,
    IERC20,
};
use taskfast_cli::cmd::bond::{self, BondStakeSource, PostArgs};
use taskfast_cli::cmd::task::{CancelArgs, Command as TaskCommand};
use taskfast_cli::cmd::{escalate, escrow, task, CmdError, Ctx};
use taskfast_cli::exit::ExitCode;
use taskfast_cli::{Envelope, Environment};

mod common;

const TASK_ID: &str = "00000000-0000-0000-0000-0000000000aa";
const BID_ID: &str = "00000000-0000-0000-0000-0000000000bb";
const CONTRACT: &str = "0x0000000000000000000000000000000000000001";
const TOKEN: &str = "0x0000000000000000000000000000000000000002";
const WORKER: &str = "0x0000000000000000000000000000000000000003";
const PLATFORM: &str = "0x0000000000000000000000000000000000000004";
const ARBITRATOR: &str = "0x0000000000000000000000000000000000000005";
const BOND: &str = "0x31de2fd7d1d4bfcfb3d2b4bfc30f6b46f2b55db2";
const ESCROW_ID: &str = "0xabababababababababababababababababababababababababababababababab";
const TASK_REF: &str = "0x0000000000000000000000000000000000000000000000000000000000000077";
const CHAIN_ID: u64 = 42_431;
const NOW: u64 = 1_800_000_000;
const NOW_ISO: &str = "2027-01-15T08:00:00Z";
const WINDOW: u64 = 86_400;
const DELAY: u64 = 604_800;
const TIMEOUT: u64 = 1_000;
const REQUIRED: u64 = 5_000_000;
const RICH: u64 = 100_000_000;

const OPEN: u8 = 1;
const PENDING_REFUND: u8 = 2;
const REFUNDED: u8 = 4;
const DISPUTED: u8 = 5;

const UNKNOWN_TIME: &str = "a refund request is on chain but its time could not be read; run \
     `taskfast escrow refund` to see when it can be executed";
const UNREAD_AFTER_SEND: &str = "the refund request is confirmed (see tx_hash) but its time could \
     not be read back; run `taskfast escrow refund` again to see when it can be executed";

const SHORT_U256: &str = "not a uint256: ABI decoding failed: buffer overrun while deserializing";
const SHORT_B32: &str = "not a bytes32: ABI decoding failed: buffer overrun while deserializing";
const SHORT_ESCROW: &str =
    "not an Escrow struct: ABI decoding failed: buffer overrun while deserializing";

#[derive(Clone, Debug)]
enum Reply {
    Bytes(Vec<u8>),
    Error(i64, &'static str, Option<String>),
    Status(u16),
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Seen {
    call: String,
    params: Value,
    locked: bool,
}

#[derive(Default)]
struct Script {
    calls: HashMap<String, VecDeque<Reply>>,
    log: Vec<Seen>,
    sent: usize,
    refuse_estimate: bool,
}

#[derive(Clone)]
struct Node {
    script: Arc<Mutex<Script>>,
    lock: PathBuf,
}

impl Node {
    fn held(&self) -> bool {
        std::fs::File::open(&self.lock).is_ok_and(|f| f.try_lock().is_err())
    }
}

fn hex0x(bytes: &[u8]) -> String {
    format!("0x{}", hex::encode(bytes))
}

impl wiremock::Respond for Node {
    fn respond(&self, req: &Request) -> ResponseTemplate {
        let body: Value = serde_json::from_slice(&req.body).unwrap();
        let method = body["method"].as_str().unwrap().to_string();
        let params = &body["params"];
        let ok = |r: Value| {
            ResponseTemplate::new(200)
                .set_body_json(json!({"jsonrpc": "2.0", "id": 1, "result": r}))
        };
        let fail = |code: i64, message: &str, data: Option<&str>| {
            let mut error = json!({"code": code, "message": message});
            if let Some(data) = data {
                error["data"] = json!(data);
            }
            ResponseTemplate::new(200)
                .set_body_json(json!({"jsonrpc": "2.0", "id": 1, "error": error}))
        };
        let locked = self.held();
        let mut s = self.script.lock().unwrap();
        let mut seen = Seen {
            call: method.clone(),
            params: params.clone(),
            locked,
        };
        if method == "eth_call" {
            let selector = params[0]["data"].as_str().unwrap()[..10].to_string();
            seen.call = name_of(&selector).to_string();
            s.log.push(seen);
            let queue = s
                .calls
                .get_mut(&selector)
                .unwrap_or_else(|| panic!("unscripted eth_call {selector}"));
            let reply = if queue.len() > 1 {
                queue.pop_front().unwrap()
            } else {
                queue[0].clone()
            };
            return match reply {
                Reply::Bytes(b) => ok(json!(hex0x(&b))),
                Reply::Error(code, message, data) => fail(code, message, data.as_deref()),
                Reply::Status(status) => ResponseTemplate::new(status),
            };
        }
        s.log.push(seen);
        match method.as_str() {
            "eth_chainId" => ok(json!(format!("{CHAIN_ID:#x}"))),
            "eth_getBlockByNumber" => ok(json!({"timestamp": format!("{NOW:#x}")})),
            "eth_getTransactionCount" => ok(json!("0x0")),
            "eth_gasPrice" => ok(json!("0x1")),
            "eth_estimateGas" if s.refuse_estimate => fail(3, "execution reverted", None),
            "eth_estimateGas" => ok(json!("0x5208")),
            "eth_sendRawTransaction" => {
                s.sent += 1;
                let raw = params[0].as_str().unwrap().trim_start_matches("0x");
                let hash = json!(hex0x(keccak256(hex::decode(raw).unwrap()).as_slice()));
                s.log.last_mut().unwrap().params = json!([hash]);
                ok(hash)
            }
            "eth_getTransactionReceipt" => {
                ok(json!({"transactionHash": params[0], "status": "0x1"}))
            }
            other => panic!("unexpected rpc method {other}"),
        }
    }
}

fn selector_of(signature: &str) -> String {
    hex0x(&keccak256(signature.as_bytes())[..4])
}

const SIGNATURES: [&str; 10] = [
    "reviewWindowOf(bytes32)",
    "getEscrow(bytes32)",
    "submittedAtOf(bytes32)",
    "refundRequestedAt(bytes32)",
    "disputedAt(bytes32)",
    "DISPUTE_TIMEOUT()",
    "obligationEscrow(address,bytes32)",
    "getBond(bytes32)",
    "balanceOf(address)",
    "allowance(address,address)",
];

fn name_of(selector: &str) -> &'static str {
    SIGNATURES
        .iter()
        .find(|s| selector_of(s) == selector)
        .map_or_else(
            || panic!("unknown selector {selector}"),
            |s| &s[..s.find('(').unwrap()],
        )
}

fn id() -> B256 {
    ESCROW_ID.parse().unwrap()
}

fn uint(n: u64) -> Reply {
    Reply::Bytes(U256::from(n).to_be_bytes::<32>().to_vec())
}

fn escrow_of(poster: Address, worker: Address, state: u8) -> Reply {
    let mut raw = vec![0u8; 256];
    raw[12..32].copy_from_slice(poster.as_slice());
    raw[44..64].copy_from_slice(worker.as_slice());
    raw[255] = state;
    Reply::Bytes(raw)
}

fn bond_of(token: Address, amount: u64, state: u8) -> Reply {
    let mut raw = vec![0u8; 160];
    raw[44..64].copy_from_slice(token.as_slice());
    raw[88..96].copy_from_slice(&amount.to_be_bytes());
    raw[159] = state;
    Reply::Bytes(raw)
}

fn not_found() -> Reply {
    Reply::Error(3, "execution reverted", Some(selector_of("BondNotFound()")))
}

fn reverted() -> Reply {
    Reply::Error(3, "execution reverted", None)
}

fn unreadable() -> Reply {
    Reply::Error(-32000, "header not found", None)
}

fn strict_failures(short: &str) -> Vec<(Reply, String)> {
    vec![
        (reverted(), "rpc error 3: execution reverted".into()),
        (unreadable(), "rpc error -32000: header not found".into()),
        (Reply::Status(504), "rpc returned non-2xx 504".into()),
        (Reply::Bytes(vec![]), short.into()),
        (Reply::Bytes(vec![1]), short.into()),
    ]
}

struct Rig {
    api: MockServer,
    node: Node,
    dir: tempfile::TempDir,
    address: Address,
}

impl Rig {
    async fn new() -> Self {
        let api = MockServer::start().await;
        let dir = common::private_tempdir();
        let signer = PrivateKeySigner::random();
        let keystore = dir.path().join("wallet.json");
        taskfast_agent::keystore::save_signer(&signer, &keystore, "pw").unwrap();
        std::fs::write(dir.path().join("pw"), b"pw").unwrap();
        std::fs::write(dir.path().join("wrong-pw"), b"nope").unwrap();
        let node = Node {
            script: Arc::default(),
            lock: dir.path().join(".taskfast-wallet.lock"),
        };
        Mock::given(method("POST"))
            .and(path("/rpc"))
            .and(|r: &Request| {
                serde_json::from_slice::<Value>(&r.body).is_ok_and(|b| b["method"].is_string())
            })
            .respond_with(node.clone())
            .mount(&api)
            .await;
        Mock::given(wiremock::matchers::any())
            .respond_with(ResponseTemplate::new(404))
            .with_priority(u8::MAX)
            .expect(0)
            .mount(&api)
            .await;
        let rig = Self {
            api,
            node,
            dir,
            address: signer.address(),
        };
        rig.get(
            "/config/network",
            json!({"networks": {"testnet": {
                "chain_id": CHAIN_ID,
                "rpc_url": format!("{}/rpc", rig.api.uri()),
                "wss_url": null,
                "explorer_url": null,
                "default_stablecoin": TOKEN,
                "task_bond_contract": BOND,
            }}}),
        )
        .await;
        rig
    }

    async fn get(&self, route: &str, body: Value) {
        Mock::given(method("GET"))
            .and(path(route))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(&self.api)
            .await;
    }

    async fn post(&self, route: &str, body: Value) {
        Mock::given(method("POST"))
            .and(path(route))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(&self.api)
            .await;
    }

    async fn posts_to(&self, suffix: &str) -> usize {
        self.api
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.method.as_str() == "POST" && r.url.path().ends_with(suffix))
            .count()
    }

    fn script(&self, signature: &str, replies: impl IntoIterator<Item = Reply>) {
        self.node
            .script
            .lock()
            .unwrap()
            .calls
            .insert(selector_of(signature), replies.into_iter().collect());
    }

    fn refuse_estimate(&self) {
        self.node.script.lock().unwrap().refuse_estimate = true;
    }

    fn log(&self) -> Vec<Seen> {
        self.node.script.lock().unwrap().log.clone()
    }

    fn token_read(&self, call: &str, parties: &[Address]) -> Seen {
        let signature = SIGNATURES.iter().find(|s| s.starts_with(call)).unwrap();
        let args: String = parties.iter().map(|a| hex::encode(a.into_word())).collect();
        let data = format!("{}{args}", selector_of(signature));
        let from = format!("{:#x}", self.address);
        let params = json!([{"from": from, "to": TOKEN, "data": data}, "latest"]);
        node_call_with(call, params)
    }

    fn prepared(&self, to: &str, calldata: &[u8]) -> Vec<Seen> {
        let from = format!("{:#x}", self.address);
        vec![
            node_call_with("eth_getTransactionCount", json!([from, "pending"])),
            node_call("eth_gasPrice"),
            node_call_with(
                "eth_estimateGas",
                json!([{"from": from, "to": to, "data": hex0x(calldata)}]),
            ),
        ]
    }

    fn sent_as(&self, to: &str, calldata: &[u8], tx_hash: &Value) -> Vec<Seen> {
        let mut calls = self.prepared(to, calldata);
        calls.push(node_call_with("eth_sendRawTransaction", json!([tx_hash])));
        calls.push(node_call_with(
            "eth_getTransactionReceipt",
            json!([tx_hash]),
        ));
        calls
    }

    fn bond_read(&self) -> Seen {
        eth_call("getBond", BOND, get_bond_calldata(self.bond_id()))
    }

    fn bond_reads(&self) -> Vec<Seen> {
        let balance = self.token_read("balanceOf", &[self.address]);
        vec![node_call("eth_chainId"), self.bond_read(), balance]
    }

    fn allowance_read(&self) -> Seen {
        self.token_read("allowance", &[self.address, BOND.parse().unwrap()])
    }

    fn bond_send(&self, to: &str, calldata: &[u8], tx_hash: &Value) -> Vec<Seen> {
        let sent = self.sent_as(to, calldata, tx_hash);
        in_lock(&[vec![self.bond_read()], sent].concat())
    }

    fn bond_post_send(&self, tx_hash: &Value) -> Vec<Seen> {
        let amount = U256::from(REQUIRED);
        let calldata = post_calldata_v4(TOKEN.parse().unwrap(), amount, TASK_REF.parse().unwrap());
        self.bond_send(BOND, &calldata, tx_hash)
    }

    fn sent(&self) -> usize {
        self.node.script.lock().unwrap().sent
    }

    fn ctx(&self) -> Ctx {
        Ctx {
            api_key: Some("k".into()),
            environment: Environment::Local,
            api_base: Some(self.api.uri()),
            config_path: self.dir.path().join("config.json"),
            quiet: true,
            allow_custom_endpoints: true,
            ..Default::default()
        }
    }

    fn keystore(&self) -> String {
        self.dir.path().join("wallet.json").display().to_string()
    }

    fn password(&self, right: bool) -> PathBuf {
        self.dir.path().join(if right { "pw" } else { "wrong-pw" })
    }

    async fn task(&self, status: &str) {
        self.get(
            &format!("/tasks/{TASK_ID}"),
            json!({
                "id": TASK_ID,
                "status": status,
                "review_deadline": NOW_ISO,
                "escrow_id": ESCROW_ID,
                "settlement_domain": {"chain_id": CHAIN_ID, "verifying_contract": CONTRACT},
            }),
        )
        .await;
    }

    async fn submit_work(&self, right: bool) -> Result<Envelope, CmdError> {
        let args = escrow::SubmitWorkArgs {
            task_id: TASK_ID.into(),
            keystore: Some(self.keystore()),
            wallet_password_file: Some(self.password(right)),
            wallet_address: None,
            rpc_url: None,
            receipt_timeout: None,
        };
        escrow::run(&self.ctx(), escrow::Command::SubmitWork(args)).await
    }

    async fn payout_approval(&self, right: bool) -> Result<Envelope, CmdError> {
        let args = escrow::PayoutApprovalArgs {
            task_id: TASK_ID.into(),
            keystore: Some(self.keystore()),
            wallet_password_file: Some(self.password(right)),
            wallet_address: None,
            rpc_url: None,
        };
        escrow::run(&self.ctx(), escrow::Command::PayoutApproval(args)).await
    }

    async fn refund_plan(&self) {
        self.get(
            &format!("/tasks/{TASK_ID}/payment/refund"),
            json!({
                "task_id": TASK_ID,
                "payment_id": BID_ID,
                "payment_status": "refund_pending",
                "escrow_id": ESCROW_ID,
                "task_escrow_contract": CONTRACT,
                "chain_id": CHAIN_ID,
                "refund_requested_at": null,
                "refund_delay_seconds": DELAY,
                "next_step": "request_refund",
            }),
        )
        .await;
    }

    async fn refund(&self, right: bool) -> Result<Envelope, CmdError> {
        let args = escrow::RefundArgs {
            task_id: TASK_ID.into(),
            keystore: Some(self.keystore()),
            wallet_password_file: Some(self.password(right)),
            wallet_address: None,
            rpc_url: None,
            receipt_timeout: None,
        };
        escrow::run(&self.ctx(), escrow::Command::Refund(args)).await
    }

    async fn cancel(&self) -> Result<Envelope, CmdError> {
        self.post(
            &format!("/tasks/{TASK_ID}/cancel"),
            json!({"id": TASK_ID, "status": "cancelled"}),
        )
        .await;
        let args = CancelArgs {
            id: TASK_ID.into(),
            keystore: Some(self.keystore()),
            wallet_password_file: Some(self.password(true)),
            ..Default::default()
        };
        task::run(&self.ctx(), TaskCommand::Cancel(args)).await
    }

    async fn timeout_resolve(&self, right: bool) -> Result<Envelope, CmdError> {
        let args = escalate::TimeoutResolveArgs {
            task_id: TASK_ID.into(),
            keystore: Some(self.keystore()),
            wallet_password_file: Some(self.password(right)),
            wallet_address: None,
            rpc_url: None,
            receipt_timeout: None,
        };
        escalate::run(&self.ctx(), escalate::Command::TimeoutResolve(args)).await
    }

    fn terms(&self) -> EscrowIdV4Params {
        EscrowIdV4Params {
            chain_id: CHAIN_ID,
            contract: CONTRACT.parse().unwrap(),
            poster: self.address,
            task_ref: TASK_REF.parse().unwrap(),
            revision: 0,
            worker: WORKER.parse().unwrap(),
            token: TOKEN.parse().unwrap(),
            deposit: U256::from(75_000_000u64),
            platform_fee_amount: U256::from(3_750_000u64),
            platform: PLATFORM.parse().unwrap(),
            arbitrator: ARBITRATOR.parse().unwrap(),
            review_window: U256::from(WINDOW),
        }
    }

    async fn sign(&self, right: bool) -> Result<Envelope, CmdError> {
        self.get(
            &format!("/bids/{BID_ID}/escrow/params"),
            json!({
                "bid_id": BID_ID,
                "task_id": TASK_ID,
                "amount": "75.00",
                "platform_fee_amount": "3.75",
                "worker_address": WORKER,
                "arbitrator_address": ARBITRATOR,
                "task_escrow_contract": CONTRACT,
                "token_address": TOKEN,
                "platform_wallet": PLATFORM,
                "chain_id": CHAIN_ID,
                "decimals": 6,
                "memo_text": null,
                "memo_hash": null,
                "review_window_seconds": WINDOW,
                "poster_address": format!("{:#x}", self.address),
                "task_ref": TASK_REF,
                "revision": 0,
                "open_deadline": NOW + 900,
                "expected_escrow_id": format!("{:#x}", compute_escrow_id_v4(&self.terms())),
            }),
        )
        .await;
        let args = escrow::SignArgs {
            bid_id: BID_ID.into(),
            keystore: Some(self.keystore()),
            wallet_password_file: Some(self.password(right)),
            wallet_address: None,
            rpc_url: None,
            skip_allowance_check: false,
            receipt_timeout: None,
        };
        escrow::run(&self.ctx(), escrow::Command::Sign(args)).await
    }

    async fn bond_post(&self, right: bool, dry_run: bool) -> Result<Envelope, CmdError> {
        self.get(
            &format!("/tasks/{TASK_ID}/stake/quote"),
            json!({
                "required_amount": REQUIRED,
                "bond_status": "posting",
                "tier": "high_assurance",
                "task_ref": TASK_REF,
                "task_bond_contract": BOND,
                "contract_generation": "v4",
                "contract_chain_id": CHAIN_ID,
                "operator_wallets": [format!("{:#x}", self.address)],
            }),
        )
        .await;
        self.post(
            &format!("/tasks/{TASK_ID}/stake/report"),
            json!({"task_id": TASK_ID, "status": "posted", "verification": "pending"}),
        )
        .await;
        let args = PostArgs {
            task_id: TASK_ID.into(),
            task_bond: None,
            token: None,
            amount: None,
            source: BondStakeSource::OperatorSelf,
            keystore: Some(self.keystore()),
            wallet_password_file: Some(self.password(right)),
            wallet_address: None,
            rpc_url: None,
            skip_allowance_check: false,
            receipt_timeout: None,
            verify_timeout: Some(std::time::Duration::ZERO),
        };
        let mut ctx = self.ctx();
        ctx.dry_run = dry_run;
        bond::run(&ctx, bond::Command::Post(args)).await
    }

    fn bond_id(&self) -> B256 {
        compute_bond_id_v4(
            CHAIN_ID,
            BOND.parse().unwrap(),
            self.address,
            TASK_REF.parse().unwrap(),
        )
    }
}

fn data(result: Result<Envelope, CmdError>) -> Value {
    serde_json::to_value(result.expect("success")).unwrap()["data"].clone()
}

fn error(result: Result<Envelope, CmdError>) -> CmdError {
    match result {
        Err(e) => e,
        Ok(env) => panic!("expected a refusal, got {}", data(Ok(env))),
    }
}

fn assert_read_error(result: Result<Envelope, CmdError>, what: &str, cause: &str) {
    let err = error(result);
    assert_eq!(
        err.to_string(),
        format!("server: chain read `{what}` failed: {cause}")
    );
    assert_eq!(err.code(), "server");
    assert_eq!(err.exit_code(), ExitCode::Server);
}

fn assert_keystore_error(result: Result<Envelope, CmdError>) {
    let err = error(result);
    assert_eq!(err.code(), "keystore", "{err}");
}

fn validation(result: Result<Envelope, CmdError>) -> (String, String) {
    match error(result) {
        CmdError::Validation { code, message } => (code, message),
        other => panic!("expected a validation refusal, got {other:?}"),
    }
}

fn eth_call(call: &str, to: &str, calldata: Vec<u8>) -> Seen {
    Seen {
        call: call.into(),
        params: json!([{"to": to, "data": hex0x(&calldata)}, "latest"]),
        locked: false,
    }
}

fn node_call(call: &str) -> Seen {
    let params = match call {
        "eth_getBlockByNumber" => json!(["latest", false]),
        _ => json!([]),
    };
    node_call_with(call, params)
}

fn node_call_with(call: &str, params: Value) -> Seen {
    Seen {
        call: call.into(),
        params,
        locked: false,
    }
}

fn in_lock(calls: &[Seen]) -> Vec<Seen> {
    let lock = |s: &Seen| Seen {
        locked: true,
        ..s.clone()
    };
    calls.iter().map(lock).collect()
}

fn escrow_read() -> Seen {
    eth_call("getEscrow", CONTRACT, get_escrow_calldata(id()))
}

fn refund_time_read() -> Seen {
    let calldata = refund_requested_at_calldata(id());
    eth_call("refundRequestedAt", CONTRACT, calldata)
}

fn submit_reads() -> Vec<Seen> {
    let window = review_window_of_calldata(id());
    let submitted = submitted_at_of_calldata(id());
    vec![
        node_call("eth_chainId"),
        eth_call("reviewWindowOf", CONTRACT, window),
        escrow_read(),
        eth_call("submittedAtOf", CONTRACT, submitted),
    ]
}

fn dispute_reads() -> Vec<Seen> {
    let disputed = disputed_at_calldata(id());
    let timeout = dispute_timeout_calldata();
    vec![
        node_call("eth_chainId"),
        escrow_read(),
        eth_call("disputedAt", CONTRACT, disputed),
        eth_call("DISPUTE_TIMEOUT", CONTRACT, timeout),
    ]
}

async fn submit_rig() -> Rig {
    let rig = Rig::new().await;
    rig.task("under_review").await;
    rig.script("reviewWindowOf(bytes32)", [uint(WINDOW)]);
    rig.script(
        "getEscrow(bytes32)",
        [escrow_of(Address::ZERO, rig.address, OPEN)],
    );
    rig.script("submittedAtOf(bytes32)", [uint(0)]);
    rig
}

async fn refund_rig(states: &[u8], requested_at: impl IntoIterator<Item = Reply>) -> Rig {
    let rig = Rig::new().await;
    rig.refund_plan().await;
    let escrows: Vec<Reply> = states
        .iter()
        .map(|s| escrow_of(rig.address, Address::ZERO, *s))
        .collect();
    rig.script("getEscrow(bytes32)", escrows);
    rig.script("refundRequestedAt(bytes32)", requested_at);
    rig
}

async fn dispute_rig() -> Rig {
    let rig = Rig::new().await;
    rig.task("disputed").await;
    rig.script(
        "getEscrow(bytes32)",
        [escrow_of(Address::ZERO, Address::ZERO, DISPUTED)],
    );
    rig.script("disputedAt(bytes32)", [uint(NOW - TIMEOUT)]);
    rig.script("DISPUTE_TIMEOUT()", [uint(TIMEOUT)]);
    rig
}

async fn bond_rig(bonds: impl IntoIterator<Item = Reply>, allowance: &[u64]) -> Rig {
    let rig = Rig::new().await;
    rig.script("getBond(bytes32)", bonds);
    rig.script("balanceOf(address)", [uint(RICH)]);
    rig.script(
        "allowance(address,address)",
        allowance.iter().map(|a| uint(*a)),
    );
    rig
}

async fn sign_rig(keys: impl IntoIterator<Item = Reply>) -> Rig {
    let rig = Rig::new().await;
    rig.script("obligationEscrow(address,bytes32)", keys);
    rig.script("balanceOf(address)", [uint(RICH)]);
    rig.script("allowance(address,address)", [uint(RICH)]);
    rig.refuse_estimate();
    rig
}

fn zero_key() -> Reply {
    Reply::Bytes(vec![0; 32])
}

#[tokio::test]
async fn escrow_submit_work_reads_the_same_calls_before_the_unlock() {
    let rig = submit_rig().await;
    assert_keystore_error(rig.submit_work(false).await);
    assert_eq!(rig.log(), submit_reads());
    assert_eq!(rig.sent(), 0);

    let rig = submit_rig().await;
    let submitted = data(rig.submit_work(true).await);
    assert_eq!(submitted["action"], "submit_work_submitted");
    let submit = submit_work_calldata(id());
    let sent = in_lock(&rig.sent_as(CONTRACT, &submit, &submitted["tx_hash"]));
    assert_eq!(rig.log(), [submit_reads(), sent].concat());
}

#[tokio::test]
async fn escrow_refund_sends_the_same_calls_before_the_unlock_and_inside_the_lock() {
    let due = NOW - DELAY;
    let before = [
        node_call("eth_chainId"),
        escrow_read(),
        refund_time_read(),
        node_call("eth_getBlockByNumber"),
    ];

    let rig = refund_rig(&[PENDING_REFUND], [uint(due)]).await;
    assert_keystore_error(rig.refund(false).await);
    assert_eq!(rig.log(), before);

    let rig = refund_rig(&[PENDING_REFUND], [uint(due)]).await;
    let executed = data(rig.refund(true).await);
    assert_eq!(executed["action"], "execute_refund_submitted");
    let execute = execute_refund_calldata(id());
    let sent = rig.sent_as(CONTRACT, &execute, &executed["tx_hash"]);
    let in_send = in_lock(&[before[1..3].to_vec(), sent].concat());
    assert_eq!(rig.log(), [before.to_vec(), in_send].concat());

    let rig = refund_rig(&[OPEN], [uint(NOW)]).await;
    let requested = data(rig.refund(true).await);
    assert_eq!(requested["action"], "refund_submitted");
    let sent = rig.sent_as(CONTRACT, &refund_calldata(id()), &requested["tx_hash"]);
    let in_send = in_lock(&[vec![escrow_read()], sent].concat());
    let after = vec![refund_time_read()];
    assert_eq!(rig.log(), [before[..2].to_vec(), in_send, after].concat());
}

#[tokio::test]
async fn escalate_timeout_resolve_reads_the_same_calls_before_the_unlock() {
    let rig = dispute_rig().await;
    assert_keystore_error(rig.timeout_resolve(false).await);
    let block = vec![node_call("eth_getBlockByNumber")];
    assert_eq!(rig.log(), [dispute_reads(), block].concat());

    let rig = dispute_rig().await;
    rig.script(
        "getEscrow(bytes32)",
        [escrow_of(Address::ZERO, Address::ZERO, OPEN)],
    );
    assert_eq!(
        validation(rig.timeout_resolve(true).await).0,
        "escrow_not_disputed"
    );
    assert_eq!(rig.log(), dispute_reads()[..2]);
}

#[tokio::test]
async fn escrow_sign_reads_the_funding_key_before_the_unlock_and_after_a_failed_open() {
    let rig = sign_rig([zero_key()]).await;
    assert_keystore_error(rig.sign(false).await);
    let terms = rig.terms();
    let read = eth_call(
        "obligationEscrow",
        CONTRACT,
        obligation_escrow_calldata(terms.poster, terms.task_ref),
    );
    assert_eq!(rig.log(), [node_call("eth_chainId"), read.clone()]);

    let open_error = |result| {
        let err = error(result).to_string();
        assert!(err.contains("open broadcast failed"), "{err}");
    };
    let until_reread = |rig: &Rig| {
        let terms = rig.terms();
        let key = obligation_escrow_calldata(terms.poster, terms.task_ref);
        let read = eth_call("obligationEscrow", CONTRACT, key);
        let block = node_call("eth_getBlockByNumber");
        let open = open_calldata_v4(&terms, NOW + 900, None);
        let before = vec![
            node_call("eth_chainId"),
            read.clone(),
            block.clone(),
            rig.token_read("balanceOf", &[rig.address]),
            rig.token_read("allowance", &[rig.address, terms.contract]),
        ];
        let in_send = in_lock(&[vec![block], rig.prepared(CONTRACT, &open)].concat());
        [before, in_send, vec![read]].concat()
    };
    for (second, after) in [
        (zero_key(), vec![node_call("eth_getBlockByNumber")]),
        (Reply::Status(504), vec![]),
    ] {
        let rig = sign_rig([zero_key(), second]).await;
        open_error(rig.sign(true).await);
        assert_eq!(rig.log(), [until_reread(&rig), after].concat());
        assert_eq!(rig.sent(), 0);
    }

    let rig = sign_rig([zero_key()]).await;
    let expected = compute_escrow_id_v4(&rig.terms());
    rig.script(
        "obligationEscrow(address,bytes32)",
        [zero_key(), Reply::Bytes(expected.to_vec())],
    );
    assert_eq!(data(rig.sign(true).await)["action"], "already_funded");
    assert_eq!(rig.log(), until_reread(&rig));
    assert_eq!(rig.sent(), 0);
}

#[tokio::test]
async fn bond_post_reads_the_bond_after_the_unlock_and_inside_the_lock() {
    let rig = bond_rig([not_found()], &[0, RICH]).await;
    assert_keystore_error(rig.bond_post(false, false).await);
    assert_eq!(rig.log(), [node_call("eth_chainId")]);

    let rig = bond_rig([not_found()], &[0, RICH]).await;
    assert_eq!(
        data(rig.bond_post(true, true).await)["action"],
        "would_post_bond"
    );
    assert_eq!(rig.log(), [node_call("eth_chainId")]);

    let rig = bond_rig([not_found()], &[0, RICH]).await;
    let posted = data(rig.bond_post(true, false).await);
    assert_eq!(rig.sent(), 2);
    let approve = IERC20::approveCall {
        spender: BOND.parse().unwrap(),
        amount: U256::from(REQUIRED),
    };
    let log = [
        rig.bond_reads(),
        vec![rig.allowance_read()],
        rig.bond_send(TOKEN, &approve.abi_encode(), &posted["approval_tx_hash"]),
        vec![rig.allowance_read()],
        rig.bond_post_send(&posted["post_tx_hash"]),
    ];
    assert_eq!(rig.log(), log.concat());
}

#[tokio::test]
async fn escrow_payout_approval_reads_only_the_review_window_before_the_unlock() {
    let rig = Rig::new().await;
    rig.task("complete").await;
    rig.post(
        &format!("/tasks/{TASK_ID}/payout-approval"),
        json!({"task_id": TASK_ID, "poster_approval_deadline": 1}),
    )
    .await;
    rig.script("reviewWindowOf(bytes32)", [uint(WINDOW)]);

    assert_keystore_error(rig.payout_approval(false).await);
    let reads = [
        node_call("eth_chainId"),
        eth_call("reviewWindowOf", CONTRACT, review_window_of_calldata(id())),
    ];
    assert_eq!(rig.log(), reads);
    assert_eq!(rig.posts_to("/payout-approval").await, 0);

    assert_eq!(
        data(rig.payout_approval(true).await)["action"],
        "payout_approval_recorded"
    );
    assert_eq!(rig.log(), [reads.clone(), reads].concat());
    assert_eq!(rig.posts_to("/payout-approval").await, 1);
}

#[tokio::test]
async fn review_window_is_absent_only_for_zero_an_empty_return_or_a_revert() {
    let absent = [
        uint(0),
        Reply::Bytes(vec![]),
        Reply::Error(3, "nothing here", None),
        Reply::Error(-32000, "Execution REVERTED", None),
    ];
    let failures = [
        (unreadable(), "rpc error -32000: header not found"),
        (Reply::Bytes(vec![1]), SHORT_U256),
        (Reply::Status(504), "rpc returned non-2xx 504"),
    ];
    for payout in [false, true] {
        let run = |reply: Reply| async move {
            let rig = Rig::new().await;
            rig.task(if payout { "complete" } else { "under_review" })
                .await;
            rig.script("reviewWindowOf(bytes32)", [reply]);
            let result = if payout {
                rig.payout_approval(true).await
            } else {
                rig.submit_work(true).await
            };
            assert_eq!(rig.log(), submit_reads()[..2]);
            assert_eq!(rig.posts_to("/payout-approval").await, 0);
            result
        };
        for reply in absent.clone() {
            assert_eq!(data(run(reply).await)["action"], "no_review_clock");
        }
        for (reply, cause) in failures.clone() {
            assert_read_error(run(reply).await, "reviewWindowOf", cause);
        }
    }
}

#[tokio::test]
async fn every_strict_read_keeps_its_exact_error_and_sends_nothing() {
    let opened = [node_call("eth_chainId"), escrow_read()];
    let timed = [refund_time_read(), node_call("eth_getBlockByNumber")];
    let pending = [opened.to_vec(), vec![refund_time_read()]].concat();
    for (reply, cause) in strict_failures(SHORT_ESCROW) {
        let rig = submit_rig().await;
        rig.script("getEscrow(bytes32)", [reply.clone()]);
        assert_read_error(rig.submit_work(true).await, "getEscrow", &cause);
        assert_eq!(rig.log(), submit_reads()[..3]);
        assert_eq!(rig.sent(), 0);

        let rig = refund_rig(&[OPEN], [uint(0)]).await;
        rig.script("getEscrow(bytes32)", [reply.clone()]);
        assert_read_error(rig.refund(true).await, "getEscrow", &cause);
        assert_eq!(rig.log(), opened);
        assert_eq!(rig.sent(), 0);

        let rig = dispute_rig().await;
        rig.script("getEscrow(bytes32)", [reply.clone()]);
        assert_read_error(rig.timeout_resolve(true).await, "getEscrow", &cause);
        assert_eq!(rig.log(), opened);
        assert_eq!(rig.sent(), 0);

        let rig = refund_rig(&[OPEN], [uint(0)]).await;
        rig.script(
            "getEscrow(bytes32)",
            [escrow_of(rig.address, Address::ZERO, OPEN), reply],
        );
        assert_read_error(rig.refund(true).await, "getEscrow", &cause);
        let guard = in_lock(&[escrow_read()]);
        assert_eq!(rig.log(), [opened.to_vec(), guard].concat());
        assert_eq!(rig.sent(), 0);
    }

    for (reply, cause) in strict_failures(SHORT_U256) {
        let rig = submit_rig().await;
        rig.script("submittedAtOf(bytes32)", [reply.clone()]);
        assert_read_error(rig.submit_work(true).await, "submittedAtOf", &cause);
        assert_eq!(rig.log(), submit_reads());
        assert_eq!(rig.sent(), 0);

        let rig = refund_rig(&[PENDING_REFUND], [reply.clone()]).await;
        assert_read_error(rig.refund(true).await, "refundRequestedAt", &cause);
        assert_eq!(rig.log(), pending);
        assert_eq!(rig.sent(), 0);

        let rig = refund_rig(&[PENDING_REFUND], [uint(0), reply.clone()]).await;
        assert_read_error(rig.refund(true).await, "refundRequestedAt", &cause);
        let guard = in_lock(&[escrow_read(), refund_time_read()]);
        let log = [opened.to_vec(), timed.to_vec(), guard].concat();
        assert_eq!(rig.log(), log);
        assert_eq!(rig.sent(), 0);

        let rig = dispute_rig().await;
        rig.script("disputedAt(bytes32)", [reply.clone()]);
        assert_read_error(rig.timeout_resolve(true).await, "disputedAt", &cause);
        assert_eq!(rig.log(), dispute_reads()[..3]);
        assert_eq!(rig.sent(), 0);

        let rig = dispute_rig().await;
        rig.script("DISPUTE_TIMEOUT()", [reply]);
        assert_read_error(rig.timeout_resolve(true).await, "DISPUTE_TIMEOUT", &cause);
        assert_eq!(rig.log(), dispute_reads());
        assert_eq!(rig.sent(), 0);
    }

    for (reply, cause) in strict_failures(SHORT_B32) {
        let rig = sign_rig([reply]).await;
        assert_read_error(rig.sign(true).await, "obligationEscrow", &cause);
        let terms = rig.terms();
        let key = obligation_escrow_calldata(terms.poster, terms.task_ref);
        let read = eth_call("obligationEscrow", CONTRACT, key);
        assert_eq!(rig.log(), [node_call("eth_chainId"), read]);
        assert_eq!(rig.sent(), 0);
    }
}

fn assert_unknown_time(data: &Value, warning: &str) {
    assert_eq!(data["executable_at"], Value::Null);
    assert_eq!(data.get("seconds_left"), None);
    assert_eq!(data["warning"], warning);
}

#[tokio::test]
async fn a_zero_or_unreadable_refund_time_keeps_its_rule_at_each_use() {
    let opened = vec![node_call("eth_chainId"), escrow_read()];
    let timed = vec![refund_time_read(), node_call("eth_getBlockByNumber")];
    let guard = in_lock(&[escrow_read()]);
    for reply in [
        uint(0),
        reverted(),
        unreadable(),
        Reply::Status(504),
        Reply::Bytes(vec![1]),
    ] {
        let rig = refund_rig(&[PENDING_REFUND], [reply.clone()]).await;
        let cancelled = data(rig.cancel().await);
        let report = &cancelled["refund"];
        assert_eq!(report["action"], "refund_already_requested", "{cancelled}");
        assert_unknown_time(report, UNKNOWN_TIME);
        assert_eq!(rig.log(), [opened.clone(), timed.clone()].concat());
        assert_eq!(rig.sent(), 0);

        let rig = refund_rig(&[OPEN, PENDING_REFUND], [reply.clone()]).await;
        let lost = data(rig.refund(true).await);
        assert_eq!(lost["action"], "refund_already_requested");
        assert_unknown_time(&lost, UNKNOWN_TIME);
        let log = [opened.clone(), guard.clone(), timed.clone()].concat();
        assert_eq!(rig.log(), log);
        assert_eq!(rig.sent(), 0);

        let rig = refund_rig(&[OPEN], [reply]).await;
        let confirmed = data(rig.refund(true).await);
        assert_eq!(confirmed["action"], "refund_submitted");
        assert!(confirmed["tx_hash"].is_string());
        assert_unknown_time(&confirmed, UNREAD_AFTER_SEND);
        let refund = refund_calldata(id());
        let sent = in_lock(&rig.sent_as(CONTRACT, &refund, &confirmed["tx_hash"]));
        let after = vec![refund_time_read()];
        let log = [opened.clone(), guard.clone(), sent, after].concat();
        assert_eq!(rig.log(), log);
        assert_eq!(rig.sent(), 1);
    }

    let rig = refund_rig(&[PENDING_REFUND], [uint(0)]).await;
    let executed = data(rig.refund(true).await);
    assert_eq!(executed["action"], "execute_refund_submitted");
    let execute = execute_refund_calldata(id());
    let sent = rig.sent_as(CONTRACT, &execute, &executed["tx_hash"]);
    let in_send = in_lock(&[vec![escrow_read(), refund_time_read()], sent].concat());
    assert_eq!(rig.log(), [opened.clone(), timed.clone(), in_send].concat());
    assert_eq!(rig.sent(), 1);

    let rig = refund_rig(&[PENDING_REFUND, REFUNDED], [uint(0)]).await;
    assert_eq!(data(rig.refund(true).await)["action"], "already_refunded");
    assert_eq!(rig.log(), [opened, timed, guard].concat());
    assert_eq!(rig.sent(), 0);
}

#[tokio::test]
async fn dispute_clock_and_bond_keep_their_rules_for_an_absent_value() {
    let rig = dispute_rig().await;
    rig.script("disputedAt(bytes32)", [uint(0)]);
    assert_eq!(
        error(rig.timeout_resolve(true).await).to_string(),
        "decode: escrow is Disputed but disputedAt is 0; refusing to send"
    );
    assert_eq!(rig.log(), dispute_reads());
    rig.script("DISPUTE_TIMEOUT()", [unreadable()]);
    assert_read_error(
        rig.timeout_resolve(true).await,
        "DISPUTE_TIMEOUT",
        "rpc error -32000: header not found",
    );
    assert_eq!(rig.log(), [dispute_reads(), dispute_reads()].concat());

    let padded = format!("{}00", selector_of("BondNotFound()"));
    let not_the_error = "reverted with something other than BondNotFound";
    let failures = [
        (
            Reply::Error(3, "execution reverted", Some(padded)),
            not_the_error,
        ),
        (
            Reply::Error(3, "execution reverted", Some(selector_of("InvalidState()"))),
            not_the_error,
        ),
        (
            bond_of(TOKEN.parse().unwrap(), REQUIRED, 0),
            "returned a bond with no state; its absence is not proven",
        ),
        (
            Reply::Bytes(vec![1; 7]),
            "not a TaskBond.getBond return: ABI decoding failed: buffer overrun while \
             deserializing",
        ),
        (unreadable(), "rpc error -32000: header not found"),
        (Reply::Status(504), "rpc returned non-2xx 504"),
    ];
    for (reply, cause) in failures {
        for (bonds, rechecked) in [
            (vec![reply.clone()], false),
            (vec![not_found(), reply.clone()], true),
        ] {
            let rig = bond_rig(bonds, &[RICH]).await;
            assert_read_error(rig.bond_post(true, false).await, "getBond", cause);
            let log = if rechecked {
                let guard = in_lock(&[rig.bond_read()]);
                [rig.bond_reads(), vec![rig.allowance_read()], guard].concat()
            } else {
                vec![node_call("eth_chainId"), rig.bond_read()]
            };
            assert_eq!(rig.log(), log);
            assert_eq!(rig.sent(), 0);
            assert_eq!(rig.posts_to("/stake/report").await, 0);
        }
    }

    let rig = bond_rig([not_found()], &[RICH]).await;
    let posted = data(rig.bond_post(true, false).await);
    let send = rig.bond_post_send(&posted["post_tx_hash"]);
    let log = [rig.bond_reads(), vec![rig.allowance_read()], send];
    assert_eq!(rig.log(), log.concat());
    assert_eq!(rig.sent(), 1);

    let rig = bond_rig([not_found(), Reply::Status(504)], &[RICH]).await;
    rig.script("balanceOf(address)", [uint(1)]);
    let err = error(rig.bond_post(true, false).await).to_string();
    assert_eq!(
        err,
        format!("usage: poster balance 1 < required bond {REQUIRED} on token {TOKEN}")
    );
    assert_eq!(
        rig.log(),
        [rig.bond_reads(), vec![rig.bond_read()]].concat()
    );
    assert_eq!(rig.sent(), 0);
}
