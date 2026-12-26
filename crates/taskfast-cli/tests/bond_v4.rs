// SPDX-License-Identifier: MIT
//! `bond post` against a v4 stake quote.

use std::path::PathBuf;
use std::sync::Arc;

use alloy_primitives::{keccak256, Address, B256, U256};
use alloy_signer_local::PrivateKeySigner;
use serde_json::{json, Value};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use taskfast_agent::chain::{compute_bond_id_v4, get_bond_calldata};
use taskfast_cli::cmd::bond::{run, BondStakeSource, Command, PostArgs};
use taskfast_cli::cmd::{CmdError, Ctx};
use taskfast_cli::tempo_session::{register_mock_rpc, MockTempoRpc};
use taskfast_cli::{Envelope, Environment};

const TASK_ID: &str = "00112233-4455-6677-8899-aabbccddeeff";
const NETWORK_BOND: &str = "0x0000000000000000000000000000000000000b01";
const PINNED_BOND: &str = "0x0000000000000000000000000000000000000b02";
const TOKEN: &str = "0x20C0000000000000000000000000000000000000";
const TASK_REF: &str = "0x0000000000000000000000000000000000000000000000000000000000000abc";
const CHAIN_ID: u64 = 42_431;
const REQUIRED: i64 = 5_000_000;

type Mutate = fn(&mut PostArgs);
type Probe = fn(&MockTempoRpc);

fn sel(sig: &str) -> [u8; 4] {
    keccak256(sig.as_bytes())[..4].try_into().unwrap()
}

struct Keys {
    _tmp: tempfile::TempDir,
    keystore: PathBuf,
    password: PathBuf,
    address: Address,
}

fn fresh_keys() -> Keys {
    let signer = PrivateKeySigner::random();
    let tmp = tempfile::tempdir().unwrap();
    let keystore = tmp.path().join("wallet.json");
    taskfast_agent::keystore::save_signer(&signer, &keystore, "pw").unwrap();
    let password = tmp.path().join("pw");
    std::fs::write(&password, b"pw").unwrap();
    Keys {
        address: signer.address(),
        _tmp: tmp,
        keystore,
        password,
    }
}

fn keys_without_keystore() -> Keys {
    let tmp = tempfile::tempdir().unwrap();
    Keys {
        address: PrivateKeySigner::random().address(),
        keystore: PathBuf::from("/nonexistent/wallet.json"),
        password: tmp.path().join("no-password"),
        _tmp: tmp,
    }
}

fn args(keys: &Keys) -> PostArgs {
    PostArgs {
        task_id: TASK_ID.into(),
        task_bond: None,
        token: None,
        amount: None,
        source: BondStakeSource::OperatorSelf,
        keystore: Some(keys.keystore.display().to_string()),
        wallet_password_file: Some(keys.password.clone()),
        wallet_address: None,
        rpc_url: None,
        skip_allowance_check: false,
        receipt_timeout: None,
        verify_timeout: Some(std::time::Duration::from_secs(1)),
    }
}

fn ctx(server: &MockServer, dry_run: bool) -> Ctx {
    Ctx {
        api_key: Some("k".into()),
        environment: Environment::Local,
        api_base: Some(server.uri()),
        config_path: PathBuf::from("/dev/null"),
        dry_run,
        quiet: true,
        allow_custom_endpoints: true,
        ..Default::default()
    }
}

fn v4_quote(wallets: Value) -> Value {
    json!({
        "required_amount": REQUIRED,
        "bond_status": "posting",
        "tier": "high_assurance",
        "task_ref": TASK_REF,
        "task_bond_contract": PINNED_BOND,
        "contract_generation": "v4",
        "contract_chain_id": CHAIN_ID,
        "operator_wallets": wallets,
    })
}

struct World {
    api: MockServer,
    node: Arc<MockTempoRpc>,
    keys: Keys,
}

async fn mount_quote(api: &MockServer, body: Value, times: Option<u64>) {
    let m = Mock::given(method("GET"))
        .and(path(format!("/tasks/{TASK_ID}/stake/quote")))
        .respond_with(ResponseTemplate::new(200).set_body_json(body));
    match times {
        Some(n) => m.up_to_n_times(n).mount(api).await,
        None => m.mount(api).await,
    }
}

async fn world(quote: impl FnOnce(Address) -> Value) -> World {
    world_with_token(quote, json!(TOKEN)).await
}

async fn world_with_token(quote: impl FnOnce(Address) -> Value, stablecoin: Value) -> World {
    world_with_keys(fresh_keys(), quote, stablecoin).await
}

async fn world_without_keystore(quote: impl FnOnce(Address) -> Value) -> World {
    world_with_keys(keys_without_keystore(), quote, json!(TOKEN)).await
}

async fn world_with_keys(
    keys: Keys,
    quote: impl FnOnce(Address) -> Value,
    stablecoin: Value,
) -> World {
    let api = MockServer::start().await;
    mount_quote(&api, quote(keys.address), Some(1)).await;
    Mock::given(method("POST"))
        .and(path(format!("/tasks/{TASK_ID}/stake/report")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "task_id": TASK_ID,
            "status": "posting",
            "verification": "pending",
        })))
        .mount(&api)
        .await;
    Mock::given(method("GET"))
        .and(path("/config/network"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "networks": { "testnet": {
                "chain_id": CHAIN_ID,
                "rpc_url": format!("{}/rpc/testnet", api.uri()),
                "wss_url": null,
                "explorer_url": null,
                "default_stablecoin": stablecoin,
                "task_bond_contract": NETWORK_BOND,
            }},
        })))
        .mount(&api)
        .await;
    let node = Arc::new(MockTempoRpc::new());
    node.set_chain_id(CHAIN_ID);
    node.set_balance(
        TOKEN.parse().unwrap(),
        keys.address,
        U256::from(100_000_000u64),
    );
    node.set_allowance(
        TOKEN.parse().unwrap(),
        keys.address,
        PINNED_BOND.parse().unwrap(),
        U256::from(100_000_000u64),
    );
    node.set_call_revert_data(sel("getBond(bytes32)"), sel("BondNotFound()").to_vec());
    register_mock_rpc(&format!("{}/rpc/testnet", api.uri()), node.clone());
    World { api, node, keys }
}

fn bond_return(token: Address, amount: u64, state: u8) -> Vec<u8> {
    let mut raw = vec![0u8; 160];
    raw[44..64].copy_from_slice(token.as_slice());
    raw[88..96].copy_from_slice(&amount.to_be_bytes());
    raw[159] = state;
    raw
}

fn posted_state() -> Vec<u8> {
    bond_return(TOKEN.parse().unwrap(), REQUIRED as u64, 1)
}

fn wallet_of(addr: Address) -> Value {
    json!([format!("{addr:#x}")])
}

async fn go(w: &World, a: PostArgs) -> Result<Envelope, CmdError> {
    run(&ctx(&w.api, false), Command::Post(a)).await
}

fn data(env: &Envelope) -> Value {
    serde_json::to_value(env).unwrap()["data"].clone()
}

#[tokio::test]
async fn v4_quote_posts_to_the_served_contract_with_the_served_task_ref_and_no_salt() {
    let w = world(|a| v4_quote(wallet_of(a))).await;

    let env = go(&w, args(&w.keys)).await.expect("v4 post");

    let sent = w.node.sent_transactions();
    assert_eq!(sent.len(), 1, "allowance already covers the bond");
    assert_eq!(sent[0].0, PINNED_BOND.parse::<Address>().unwrap());
    assert_eq!(sent[0].1[..4], sel("post(address,uint256,bytes32)"));
    assert_eq!(sent[0].1.len(), 4 + 3 * 32);
    assert_eq!(
        &sent[0].1[4 + 64..],
        TASK_REF.parse::<B256>().unwrap().as_slice()
    );
    let d = data(&env);
    assert_eq!(d["task_ref"], TASK_REF);
    assert!(d.get("salt").is_none(), "{d}");
}

#[tokio::test]
async fn v4_dry_run_reports_the_served_contract_and_no_salt() {
    let w = world(|a| v4_quote(wallet_of(a))).await;

    let env = run(&ctx(&w.api, true), Command::Post(args(&w.keys)))
        .await
        .expect("dry run");

    let d = data(&env);
    assert_eq!(d["action"], "would_post_bond");
    assert_eq!(d["task_bond"], PINNED_BOND);
    assert_eq!(d["task_ref"], TASK_REF);
    assert!(d.get("salt").is_none(), "{d}");
    assert_eq!(w.node.sent_transactions().len(), 0);
}

#[tokio::test]
async fn v4_refuses_overrides_before_the_wallet_opens() {
    let cases: [(&str, Mutate); 3] = [
        ("--task-bond", |a| a.task_bond = Some(PINNED_BOND.into())),
        ("--amount", |a| a.amount = Some(REQUIRED + 1)),
        ("--amount", |a| a.amount = Some(REQUIRED - 1)),
    ];
    for (flag, mutate) in cases {
        let w = world(|a| v4_quote(wallet_of(a))).await;
        let mut a = args(&w.keys);
        a.keystore = Some("/nonexistent/wallet.json".into());
        mutate(&mut a);

        let err = go(&w, a).await.expect_err(flag);

        match err {
            CmdError::Usage(m) => assert!(m.contains(flag) && m.contains("v4"), "{m}"),
            other => panic!("{flag}: expected Usage, got {other:?}"),
        }
        assert!(w.node.sent_transactions().is_empty(), "{flag}");
    }
}

#[tokio::test]
async fn v4_accepts_an_amount_equal_to_the_quote() {
    let w = world(|a| v4_quote(wallet_of(a))).await;
    let mut a = args(&w.keys);
    a.amount = Some(REQUIRED);

    go(&w, a).await.expect("equal amount posts");

    assert_eq!(w.node.sent_transactions().len(), 1);
}

#[tokio::test]
async fn v4_accepts_a_token_equal_to_the_resolved_token_case_insensitively() {
    for given in [TOKEN.to_string(), TOKEN.to_lowercase()] {
        let w = world(|a| v4_quote(wallet_of(a))).await;
        let mut a = args(&w.keys);
        a.token = Some(given.clone());

        go(&w, a).await.unwrap_or_else(|e| panic!("{given}: {e:?}"));

        let sent = w.node.sent_transactions();
        assert_eq!(sent.len(), 1, "{given}");
        assert_eq!(
            sent[0].1[..4],
            sel("post(address,uint256,bytes32)"),
            "{given}"
        );
    }
}

#[tokio::test]
async fn v4_refuses_a_token_that_differs_from_the_resolved_token_before_any_transaction() {
    let other = format!("{:#x}", Address::with_last_byte(0x77));
    let w = world(|a| v4_quote(wallet_of(a))).await;
    let mut a = args(&w.keys);
    a.keystore = Some("/nonexistent/wallet.json".into());
    a.token = Some(other);

    let err = go(&w, a).await.expect_err("token mismatch");

    match err {
        CmdError::Usage(m) => assert!(m.contains("--token") && m.contains("v4"), "{m}"),
        other => panic!("expected Usage, got {other:?}"),
    }
    assert_eq!(w.node.sent_transactions().len(), 0);
}

#[tokio::test]
async fn v4_refuses_a_wallet_that_is_not_the_served_operator_wallet() {
    let other = format!("{:#x}", Address::with_last_byte(0x99));
    for wallets in [json!([other]), Value::Null, json!([])] {
        let w = world(|_| v4_quote(wallets.clone())).await;

        let err = go(&w, args(&w.keys)).await.expect_err("wallet refusal");

        match err {
            CmdError::Validation { code, .. } => assert_eq!(code, "bond_wallet_mismatch"),
            other => panic!("expected Validation, got {other:?}"),
        }
        assert!(w.node.sent_transactions().is_empty(), "{wallets}");
    }
}

#[tokio::test]
async fn v4_matches_the_served_wallet_case_insensitively() {
    let w = world(|a| {
        v4_quote(json!([format!("{a:#x}")
            .to_uppercase()
            .replace("0X", "0x")]))
    })
    .await;

    go(&w, args(&w.keys)).await.expect("checksum-insensitive");

    assert_eq!(w.node.sent_transactions().len(), 1);
}

#[tokio::test]
async fn v4_with_an_incomplete_quote_refuses_before_sending() {
    for field in ["task_ref", "task_bond_contract", "contract_chain_id"] {
        let w = world(|a| {
            let mut q = v4_quote(wallet_of(a));
            q[field] = Value::Null;
            q
        })
        .await;

        let err = go(&w, args(&w.keys)).await.expect_err(field);

        assert!(matches!(err, CmdError::Server(_)), "{field}: {err:?}");
        assert!(w.node.sent_transactions().is_empty(), "{field}");
    }
}

#[tokio::test]
async fn v4_bond_already_on_chain_reports_already_posted_and_sends_nothing() {
    let w = world(|a| v4_quote(wallet_of(a))).await;
    w.node
        .set_call_result(sel("getBond(bytes32)"), posted_state());
    let mut done = v4_quote(wallet_of(w.keys.address));
    done["bond_status"] = json!("posted");
    mount_quote(&w.api, done, None).await;

    let env = go(&w, args(&w.keys)).await.expect("already posted");

    let d = data(&env);
    assert_eq!(d["action"], "already_posted");
    assert_eq!(d["bond_status"], "posted");
    assert_eq!(w.node.sent_transactions().len(), 0);
    let reports = w
        .api
        .received_requests()
        .await
        .unwrap()
        .into_iter()
        .filter(|r| r.url.path().ends_with("/stake/report"))
        .count();
    assert_eq!(reports, 0);
}

#[tokio::test]
async fn v4_looks_up_the_exact_bond_on_the_quoted_contract() {
    let w = world(|a| v4_quote(wallet_of(a))).await;
    w.node
        .set_call_result(sel("getBond(bytes32)"), posted_state());
    mount_quote(&w.api, v4_quote(wallet_of(w.keys.address)), None).await;

    go(&w, args(&w.keys)).await.expect("already posted");

    let bond_id = compute_bond_id_v4(
        CHAIN_ID,
        PINNED_BOND.parse().unwrap(),
        w.keys.address,
        TASK_REF.parse().unwrap(),
    );
    assert_eq!(
        w.node.checked_calls(),
        vec![(PINNED_BOND.parse().unwrap(), get_bond_calldata(bond_id))]
    );
}

#[tokio::test]
async fn v4_refuses_a_bond_state_that_overflows_one_byte() {
    let w = world(|a| v4_quote(wallet_of(a))).await;
    let mut posted = vec![0u8; 160];
    posted[158] = 1;
    posted[159] = 1;
    w.node.set_call_result(sel("getBond(bytes32)"), posted);

    let err = go(&w, args(&w.keys)).await.expect_err("state 257");

    assert!(!format!("{err:?}").contains("already_posted"), "{err:?}");
    assert_eq!(w.node.sent_transactions().len(), 0);
}

#[tokio::test]
async fn a_pinned_v3_quote_keeps_the_salted_four_argument_post() {
    let w = world(|_| {
        json!({
            "required_amount": REQUIRED,
            "bond_status": "posting",
            "tier": "high_assurance",
            "task_ref": TASK_REF,
            "task_bond_contract": PINNED_BOND,
            "contract_generation": "v3",
            "contract_chain_id": CHAIN_ID,
            "operator_wallets": null,
        })
    })
    .await;
    w.node.set_allowance(
        TOKEN.parse().unwrap(),
        w.keys.address,
        NETWORK_BOND.parse().unwrap(),
        U256::from(100_000_000u64),
    );

    let env = go(&w, args(&w.keys)).await.expect("v3 post");

    let sent = w.node.sent_transactions();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].0, NETWORK_BOND.parse::<Address>().unwrap());
    assert_eq!(sent[0].1[..4], sel("post(address,uint256,bytes32,bytes32)"));
    let d = data(&env);
    assert_eq!(d["salt"].as_str().unwrap().len(), 66);
    assert_ne!(d["task_ref"], TASK_REF);
}

#[tokio::test]
async fn v4_an_unproven_getbond_read_never_reaches_allowance_or_post() {
    let cases: [(&str, Probe); 5] = [
        ("generic node error", |n| {
            n.set_call_revert(sel("getBond(bytes32)"))
        }),
        ("malformed return", |n| {
            n.set_call_result(sel("getBond(bytes32)"), vec![1u8; 7])
        }),
        ("success with zero state", |n| {
            n.set_call_result(sel("getBond(bytes32)"), vec![0u8; 160])
        }),
        ("another revert", |n| {
            n.set_call_revert_data(sel("getBond(bytes32)"), sel("InvalidState()").to_vec())
        }),
        ("padded BondNotFound", |n| {
            let mut data = sel("BondNotFound()").to_vec();
            data.extend_from_slice(&[0u8; 32]);
            n.set_call_revert_data(sel("getBond(bytes32)"), data)
        }),
    ];
    for (what, probe) in cases {
        let w = world(|a| v4_quote(wallet_of(a))).await;
        probe(&w.node);
        w.node.set_allowance(
            TOKEN.parse().unwrap(),
            w.keys.address,
            PINNED_BOND.parse().unwrap(),
            U256::ZERO,
        );

        let err = go(&w, args(&w.keys)).await.expect_err(what);

        assert!(matches!(err, CmdError::Server(_)), "{what}: {err:?}");
        assert!(w.node.sent_transactions().is_empty(), "{what}");
    }
}

#[tokio::test]
async fn v4_a_bond_not_found_revert_is_the_only_absence_that_allows_the_approve_and_post() {
    let w = world(|a| v4_quote(wallet_of(a))).await;
    w.node.set_allowance(
        TOKEN.parse().unwrap(),
        w.keys.address,
        PINNED_BOND.parse().unwrap(),
        U256::ZERO,
    );

    go(&w, args(&w.keys)).await.expect("absence proven");

    let sent = w.node.sent_transactions();
    assert_eq!(sent.len(), 2, "approve then post");
    assert_eq!(sent[0].1[..4], sel("approve(address,uint256)"));
    assert_eq!(sent[1].0, PINNED_BOND.parse::<Address>().unwrap());
    assert_eq!(sent[1].1[..4], sel("post(address,uint256,bytes32)"));
    let hashes = w.node.tx_hashes();
    let post_hash = format!("{:#x}", hashes[1]);
    assert_ne!(hashes[0], hashes[1]);
    let reports: Vec<Value> = w
        .api
        .received_requests()
        .await
        .unwrap()
        .into_iter()
        .filter(|r| r.url.path().ends_with("/stake/report"))
        .map(|r| serde_json::from_slice(&r.body).unwrap())
        .collect();
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0]["tx_hash"], post_hash);
}

#[tokio::test]
async fn v4_every_nonzero_bond_state_is_present() {
    for state in [1u8, 2, 3] {
        let w = world(|a| v4_quote(wallet_of(a))).await;
        w.node.set_call_result(
            sel("getBond(bytes32)"),
            bond_return(TOKEN.parse().unwrap(), REQUIRED as u64, state),
        );
        let mut done = v4_quote(wallet_of(w.keys.address));
        done["bond_status"] = json!("posted");
        mount_quote(&w.api, done, None).await;

        let env = go(&w, args(&w.keys)).await.expect("present");

        assert_eq!(data(&env)["action"], "already_posted", "state {state}");
        assert!(w.node.sent_transactions().is_empty(), "state {state}");
    }
}

#[tokio::test]
async fn v4_a_bond_that_appears_before_the_approve_is_already_posted_and_sends_nothing() {
    let w = world(|a| v4_quote(wallet_of(a))).await;
    w.node.set_allowance(
        TOKEN.parse().unwrap(),
        w.keys.address,
        PINNED_BOND.parse().unwrap(),
        U256::ZERO,
    );
    w.node.after_broadcast_set_call(
        sel("allowance(address,address)"),
        sel("getBond(bytes32)"),
        posted_state(),
    );
    let mut done = v4_quote(wallet_of(w.keys.address));
    done["bond_status"] = json!("posted");
    mount_quote(&w.api, done, None).await;

    let env = go(&w, args(&w.keys)).await.expect("already posted");

    assert_eq!(data(&env)["action"], "already_posted");
    assert_eq!(w.node.sent_transactions(), []);
}

#[tokio::test]
async fn v4_a_bond_that_appears_before_the_post_is_already_posted_and_sends_no_post() {
    let w = world(|a| v4_quote(wallet_of(a))).await;
    w.node.after_broadcast_set_call(
        sel("allowance(address,address)"),
        sel("getBond(bytes32)"),
        posted_state(),
    );
    let mut done = v4_quote(wallet_of(w.keys.address));
    done["bond_status"] = json!("posted");
    mount_quote(&w.api, done, None).await;

    let env = go(&w, args(&w.keys)).await.expect("already posted");

    assert_eq!(data(&env)["action"], "already_posted");
    assert_eq!(w.node.sent_transactions(), []);
}

#[tokio::test]
async fn v4_a_bond_that_appears_after_the_approve_sends_no_post() {
    let w = world(|a| v4_quote(wallet_of(a))).await;
    w.node.set_allowance(
        TOKEN.parse().unwrap(),
        w.keys.address,
        PINNED_BOND.parse().unwrap(),
        U256::ZERO,
    );
    w.node.after_broadcast_set_call(
        sel("approve(address,uint256)"),
        sel("getBond(bytes32)"),
        posted_state(),
    );
    let mut done = v4_quote(wallet_of(w.keys.address));
    done["bond_status"] = json!("posted");
    mount_quote(&w.api, done, None).await;

    let env = go(&w, args(&w.keys)).await.expect("already posted");

    let d = data(&env);
    assert_eq!(d["action"], "already_posted");
    let sent = w.node.sent_transactions();
    assert_eq!(sent.len(), 1, "only the approve");
    assert_eq!(sent[0].1[..4], sel("approve(address,uint256)"));
    assert!(
        d["approval_tx_hash"]
            .as_str()
            .is_some_and(|h| h.len() == 66),
        "{d}"
    );
}

#[tokio::test]
async fn v4_a_bond_posted_by_another_worker_after_the_approve_is_already_posted_not_a_funding_error(
) {
    let w = world(|a| v4_quote(wallet_of(a))).await;
    w.node.set_allowance(
        TOKEN.parse().unwrap(),
        w.keys.address,
        PINNED_BOND.parse().unwrap(),
        U256::ZERO,
    );
    w.node.spend_allowance_on_approve();
    w.node.after_broadcast_set_call(
        sel("approve(address,uint256)"),
        sel("getBond(bytes32)"),
        posted_state(),
    );
    let mut done = v4_quote(wallet_of(w.keys.address));
    done["bond_status"] = json!("posted");
    mount_quote(&w.api, done, None).await;

    let env = go(&w, args(&w.keys)).await.expect("already posted");

    let d = data(&env);
    assert_eq!(d["action"], "already_posted");
    let sent = w.node.sent_transactions();
    assert_eq!(sent.len(), 1, "only the approve");
    assert_eq!(
        d["approval_tx_hash"],
        format!("{:#x}", w.node.tx_hashes()[0])
    );
}

#[tokio::test]
async fn v4_a_spent_allowance_with_no_bond_is_the_allowance_error_and_sends_no_post_or_report() {
    let w = world(|a| v4_quote(wallet_of(a))).await;
    w.node.set_allowance(
        TOKEN.parse().unwrap(),
        w.keys.address,
        PINNED_BOND.parse().unwrap(),
        U256::ZERO,
    );
    w.node.spend_allowance_on_approve();

    let err = go(&w, args(&w.keys)).await.expect_err("allowance spent");

    let message = format!("{err:?}");
    assert!(
        message.contains("allowance still 0 after approve tx"),
        "{message}"
    );
    let sent = w.node.sent_transactions();
    assert_eq!(sent.len(), 1, "only the approve");
    assert_eq!(sent[0].1[..4], sel("approve(address,uint256)"));
    let reports = w
        .api
        .received_requests()
        .await
        .unwrap()
        .into_iter()
        .filter(|r| r.url.path().ends_with("/stake/report"))
        .count();
    assert_eq!(reports, 0);
}

#[tokio::test]
async fn v4_an_approve_without_a_receipt_is_not_hidden_by_a_bond_that_appears() {
    let w = world(|a| v4_quote(wallet_of(a))).await;
    w.node.set_allowance(
        TOKEN.parse().unwrap(),
        w.keys.address,
        PINNED_BOND.parse().unwrap(),
        U256::ZERO,
    );
    w.node.lose_broadcast_ack();
    w.node.after_broadcast_set_call(
        sel("approve(address,uint256)"),
        sel("getBond(bytes32)"),
        posted_state(),
    );

    let err = go(&w, args(&w.keys)).await.expect_err("unresolved approve");

    let approve_hash = format!("{:#x}", w.node.tx_hashes()[0]);
    assert!(format!("{err:?}").contains(&approve_hash), "{err:?}");
    assert_eq!(w.node.sent_transactions().len(), 1);
}

#[tokio::test]
async fn v4_a_bond_posted_by_another_worker_during_the_balance_read_is_already_posted() {
    let w = world(|a| v4_quote(wallet_of(a))).await;
    w.node.set_balance(
        TOKEN.parse().unwrap(),
        w.keys.address,
        U256::from(REQUIRED as u64 - 1),
    );
    w.node.after_broadcast_set_call(
        sel("balanceOf(address)"),
        sel("getBond(bytes32)"),
        posted_state(),
    );
    let mut done = v4_quote(wallet_of(w.keys.address));
    done["bond_status"] = json!("posted");
    mount_quote(&w.api, done, None).await;

    let env = go(&w, args(&w.keys)).await.expect("already posted");

    assert_eq!(data(&env)["action"], "already_posted");
    assert_eq!(w.node.sent_transactions(), []);
}

#[tokio::test]
async fn v4_already_posted_keeps_the_quoted_status_when_the_follow_up_poll_yields_none() {
    let w = world(|a| {
        let mut q = v4_quote(wallet_of(a));
        q["bond_status"] = json!("posting");
        q
    })
    .await;
    w.node
        .set_call_result(sel("getBond(bytes32)"), posted_state());
    let mut a = args(&w.keys);
    a.verify_timeout = Some(std::time::Duration::ZERO);

    let env = go(&w, a).await.expect("already posted");

    let d = data(&env);
    assert_eq!(d["action"], "already_posted");
    assert_eq!(d["bond_status"], "posting");
}

const RECORDED: i64 = 6_000_000;

fn v4_quote_with_recorded_amount(wallets: Value) -> Value {
    let mut q = v4_quote(wallets);
    q["amount"] = json!(RECORDED);
    q
}

#[tokio::test]
async fn v4_signs_the_recorded_amount_when_it_exceeds_the_required_amount() {
    let w = world(|a| v4_quote_with_recorded_amount(wallet_of(a))).await;

    let env = go(&w, args(&w.keys)).await.expect("v4 post");

    let sent = w.node.sent_transactions();
    assert_eq!(sent.len(), 1);
    assert_eq!(
        U256::from_be_slice(&sent[0].1[4 + 32..4 + 64]),
        U256::from(RECORDED as u64)
    );
    assert_eq!(data(&env)["amount"], RECORDED);
}

#[tokio::test]
async fn v4_accepts_an_amount_equal_to_the_recorded_amount_and_refuses_the_required_one() {
    let w = world(|a| v4_quote_with_recorded_amount(wallet_of(a))).await;
    let mut a = args(&w.keys);
    a.amount = Some(RECORDED);
    go(&w, a).await.expect("recorded amount accepted");
    assert_eq!(w.node.sent_transactions().len(), 1);

    let w = world(|a| v4_quote_with_recorded_amount(wallet_of(a))).await;
    let mut a = args(&w.keys);
    a.keystore = Some("/nonexistent/wallet.json".into());
    a.amount = Some(REQUIRED);
    let err = go(&w, a).await.expect_err("required amount refused");
    assert!(matches!(err, CmdError::Usage(_)), "{err:?}");
    assert_eq!(w.node.sent_transactions(), []);
}

#[tokio::test]
async fn v4_without_a_default_stablecoin_names_the_network_config_and_sends_nothing() {
    let w = world_with_token(|a| v4_quote(wallet_of(a)), Value::Null).await;

    let err = go(&w, args(&w.keys)).await.expect_err("no stablecoin");

    match err {
        CmdError::Server(m) => {
            assert!(m.contains("/config/network"), "{m}");
            assert!(!m.contains("stake quote"), "{m}");
        }
        other => panic!("expected Server, got {other:?}"),
    }
    assert_eq!(w.node.sent_transactions(), []);
}

#[tokio::test]
async fn v4_an_existing_underfunded_deposit_is_not_already_posted_and_sends_nothing() {
    let w = world(|a| v4_quote(wallet_of(a))).await;
    w.node.set_call_result(
        sel("getBond(bytes32)"),
        bond_return(TOKEN.parse().unwrap(), REQUIRED as u64 - 1, 1),
    );

    let err = go(&w, args(&w.keys)).await.expect_err("underfunded");

    match err {
        CmdError::Validation { code, message } => {
            assert_eq!(code, "bond_deposit_unverifiable");
            assert!(message.contains(&(REQUIRED - 1).to_string()), "{message}");
            assert!(message.contains(&REQUIRED.to_string()), "{message}");
        }
        other => panic!("expected Validation, got {other:?}"),
    }
    assert_eq!(w.node.sent_transactions(), []);
}

#[tokio::test]
async fn v4_an_existing_wrong_token_deposit_is_not_already_posted_and_sends_nothing() {
    let other = Address::with_last_byte(0x77);
    let w = world(|a| v4_quote(wallet_of(a))).await;
    w.node.set_call_result(
        sel("getBond(bytes32)"),
        bond_return(other, REQUIRED as u64, 1),
    );

    let err = go(&w, args(&w.keys)).await.expect_err("wrong token");

    match err {
        CmdError::Validation { code, message } => {
            assert_eq!(code, "bond_deposit_unverifiable");
            assert!(message.contains(&format!("{other:#x}")), "{message}");
            assert!(message.contains(&TOKEN.to_lowercase()), "{message}");
        }
        other => panic!("expected Validation, got {other:?}"),
    }
    assert_eq!(w.node.sent_transactions(), []);
}

#[tokio::test]
async fn v4_an_existing_larger_deposit_is_still_already_posted() {
    let w = world(|a| v4_quote(wallet_of(a))).await;
    w.node.set_call_result(
        sel("getBond(bytes32)"),
        bond_return(TOKEN.parse().unwrap(), REQUIRED as u64 + 1, 1),
    );

    let env = go(&w, args(&w.keys)).await.expect("larger deposit");

    assert_eq!(data(&env)["action"], "already_posted");
    assert_eq!(w.node.sent_transactions(), []);
}

async fn only_the_quote_was_requested(w: &World, context: &str) {
    let seen: Vec<String> = w
        .api
        .received_requests()
        .await
        .unwrap()
        .iter()
        .map(|r| format!("{} {}", r.method, r.url.path()))
        .collect();
    assert_eq!(
        seen,
        vec![format!("GET /tasks/{TASK_ID}/stake/quote")],
        "{context}"
    );
    assert_eq!(w.node.sent_transactions().len(), 0, "{context}");
}

#[tokio::test]
async fn gc4_v4_not_posting_is_refused_before_wallet_network_and_transactions() {
    for status in [
        json!(null),
        json!("none"),
        json!("released"),
        json!("slashed"),
        json!("failed"),
        json!("unheard-of"),
    ] {
        for dry_run in [false, true] {
            for task_bond in [None, Some(PINNED_BOND)] {
                let context = format!("status={status} dry_run={dry_run} task_bond={task_bond:?}");
                let w = world_without_keystore(|a| {
                    let mut q = v4_quote(wallet_of(a));
                    q["bond_status"] = status.clone();
                    q
                })
                .await;
                let mut a = args(&w.keys);
                a.task_bond = task_bond.map(String::from);

                let err = run(&ctx(&w.api, dry_run), Command::Post(a))
                    .await
                    .expect_err(&context);

                match err {
                    CmdError::Validation { code, message } => {
                        assert_eq!(code, "bond_not_posting", "{context}");
                        assert!(message.contains("nothing was sent"), "{context}: {message}");
                        let reported = match status.as_str() {
                            Some(s) => format!("{s:?}"),
                            None => "null".to_string(),
                        };
                        assert!(
                            message.contains(&format!("bond_status {reported}, not `posting`")),
                            "{context}: {message}"
                        );
                    }
                    other => panic!("{context}: expected Validation, got {other:?}"),
                }
                only_the_quote_was_requested(&w, &context).await;
            }
        }
    }
}

#[tokio::test]
async fn gc5_v4_posted_stays_the_no_op_without_a_wallet_with_and_without_an_override() {
    for task_bond in [None, Some(PINNED_BOND)] {
        let context = format!("task_bond={task_bond:?}");
        let w = world_without_keystore(|a| {
            let mut q = v4_quote(wallet_of(a));
            q["bond_status"] = json!("posted");
            q
        })
        .await;
        let mut a = args(&w.keys);
        a.task_bond = task_bond.map(String::from);

        let env = go(&w, a).await.expect("posted is a no-op");

        assert_eq!(data(&env)["action"], "already_posted", "{context}");
        only_the_quote_was_requested(&w, &context).await;
    }
}
