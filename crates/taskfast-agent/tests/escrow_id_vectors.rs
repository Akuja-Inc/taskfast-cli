// SPDX-License-Identifier: MIT
//! The Rust reader of the shared escrow id vectors (taskfast
//! `contracts/payments/escrow-id-vectors.json`, commit 3f2f00cee).

use alloy_primitives::{Address, B256, U256};
use sha2::{Digest, Sha256};
use taskfast_agent::chain::{compute_escrow_id_v4, EscrowIdV4Params};

const VECTORS: &str = include_str!("fixtures/escrow-id-vectors.json");

#[test]
fn fixture_is_the_taskfast_file_at_3f2f00cee() {
    let sha = hex::encode(Sha256::digest(VECTORS.as_bytes()));
    assert_eq!(
        sha,
        "db9d28d4757aba511b3f3edaec478668d2e0d36b8ca3e525b35bfd61808de414",
        "refresh tests/fixtures/escrow-id-vectors.json from taskfast contracts/payments/ and update this hash"
    );
}

#[test]
fn s6_a1_compute_escrow_id_v4_reproduces_every_shared_vector() {
    let doc: serde_json::Value = serde_json::from_str(VECTORS).unwrap();
    let vectors = doc["vectors"].as_array().unwrap();
    assert_eq!(vectors.len() as u64, doc["vectorCount"].as_u64().unwrap());
    for v in vectors {
        let s = |k: &str| v[k].as_str().unwrap().to_string();
        let addr = |k: &str| s(k).parse::<Address>().unwrap();
        let params = EscrowIdV4Params {
            chain_id: v["chainId"].as_u64().unwrap(),
            contract: addr("verifyingContract"),
            poster: addr("poster"),
            task_ref: s("taskRef").parse::<B256>().unwrap(),
            revision: v["revision"].as_u64().unwrap(),
            worker: addr("worker"),
            token: addr("token"),
            deposit: U256::from_str_radix(&s("deposit"), 10).unwrap(),
            platform_fee_amount: U256::from_str_radix(&s("platformFeeAmount"), 10).unwrap(),
            platform: addr("platform"),
            arbitrator: addr("arbitrator"),
            review_window: U256::from_str_radix(&s("reviewWindow"), 10).unwrap(),
        };
        assert_eq!(
            format!("{:#x}", compute_escrow_id_v4(&params)),
            s("escrowId"),
            "vector {}",
            s("name")
        );
    }
}
