// SPDX-License-Identifier: MIT
//! Shared bond id vectors and the v4 `TaskBond` calldata.

use alloy_primitives::{Address, B256, U256};
use sha2::{Digest, Sha256};
use taskfast_agent::chain::{
    compute_bond_id_v4, decode_bond_state, get_bond_calldata, post_calldata_v4,
};

const VECTORS: &str = include_str!("fixtures/bond-id-vectors.json");

fn selector(sig: &str) -> [u8; 4] {
    alloy_primitives::keccak256(sig.as_bytes())[..4]
        .try_into()
        .unwrap()
}

#[test]
fn fixture_is_the_taskfast_file_at_6c3d988() {
    let sha = hex::encode(Sha256::digest(VECTORS.as_bytes()));
    assert_eq!(
        sha,
        "b445ecc7e5d8dc697988210bdd4aefabfc1949c9c4a4e28127dd3504bcdcda55",
        "refresh tests/fixtures/bond-id-vectors.json from taskfast contracts/payments/ and update this hash"
    );
}

#[test]
fn compute_bond_id_v4_reproduces_every_shared_vector() {
    let doc: serde_json::Value = serde_json::from_str(VECTORS).unwrap();
    let vectors = doc["vectors"].as_array().unwrap();
    assert_eq!(vectors.len() as u64, doc["vectorCount"].as_u64().unwrap());
    for v in vectors {
        let s = |k: &str| v[k].as_str().unwrap().to_string();
        let id = compute_bond_id_v4(
            v["chainId"].as_u64().unwrap(),
            s("verifyingContract").parse::<Address>().unwrap(),
            s("operator").parse::<Address>().unwrap(),
            s("taskRef").parse::<B256>().unwrap(),
        );
        assert_eq!(format!("{id:#x}"), s("bondId"), "vector {}", s("name"));
    }
}

#[test]
fn post_calldata_v4_has_the_three_argument_selector_and_no_salt() {
    let token = Address::with_last_byte(0x70);
    let task_ref = B256::repeat_byte(0x11);
    let data = post_calldata_v4(token, U256::from(5_000_000u64), task_ref);

    assert_eq!(data[..4], selector("post(address,uint256,bytes32)"));
    assert_eq!(data.len(), 4 + 3 * 32);
    assert_eq!(&data[4 + 12..4 + 32], token.as_slice());
    assert_eq!(
        U256::from_be_slice(&data[4 + 32..4 + 64]),
        U256::from(5_000_000u64)
    );
    assert_eq!(&data[4 + 64..], task_ref.as_slice());
}

#[test]
fn get_bond_calldata_is_the_selector_and_the_bond_id() {
    let id = B256::repeat_byte(0x22);
    let data = get_bond_calldata(id);

    assert_eq!(data[..4], selector("getBond(bytes32)"));
    assert_eq!(&data[4..], id.as_slice());
}

#[test]
fn decode_bond_state_reads_the_fifth_word() {
    let mut raw = vec![0u8; 160];
    raw[159] = 1;
    assert_eq!(decode_bond_state(&raw).unwrap(), 1);
    assert!(decode_bond_state(&raw[..128]).is_err());
}
