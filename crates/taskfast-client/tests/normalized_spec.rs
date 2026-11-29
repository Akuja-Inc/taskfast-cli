// SPDX-License-Identifier: MIT
//! Live bundled spec normalizes with the crate-owned keep-required list.

use taskfast_codegen::normalize_spec;

const SPEC: &str = include_str!("../spec/openapi.yaml");
const KEEP_REQUIRED: &[(&str, &str)] = include!("../keep_required.rs");

#[test]
fn live_spec_normalization_is_not_vacuous() {
    let (_, report) = normalize_spec(SPEC, KEEP_REQUIRED).unwrap();
    assert!(report.response_enums_stripped > 0);
    assert!(report.response_required_relaxed > 0);
}

#[test]
fn every_keep_required_pair_survives_normalization() {
    let (_, relaxed_everything) = normalize_spec(SPEC, &[]).unwrap();
    let (out, kept) = normalize_spec(SPEC, KEEP_REQUIRED).unwrap();
    assert_eq!(
        relaxed_everything.response_required_relaxed - kept.response_required_relaxed,
        KEEP_REQUIRED.len()
    );
    let (again, rerun) = normalize_spec(&out, KEEP_REQUIRED).unwrap();
    assert_eq!(again, out);
    assert_eq!(rerun.response_required_relaxed, 0);
}
