// SPDX-License-Identifier: MIT
//! Golden fixture for the normalizer output.
use taskfast_codegen::normalize_spec;

const INPUT: &str = include_str!("golden/input.yaml");
const EXPECTED: &str = include_str!("golden/expected.yaml");
const KEEP: &[(&str, &str)] = &[("Thing", "id"), ("ThingList", "items")];

#[test]
fn normalized_fixture_matches_the_checked_in_golden() {
    let (out, _) = normalize_spec(INPUT, KEEP).unwrap();
    if std::env::var("UPDATE_GOLDEN").as_deref() == Ok("1") {
        std::fs::write(
            concat!(env!("CARGO_MANIFEST_DIR"), "/tests/golden/expected.yaml"),
            &out,
        )
        .unwrap();
        return;
    }
    assert_eq!(out, EXPECTED, "normalizer output changed; a golden diff needs a taskfast-codegen minor bump before the next release");
}

#[test]
fn golden_is_a_fixed_point() {
    let (again, report) = normalize_spec(EXPECTED, KEEP).unwrap();
    assert_eq!(again, EXPECTED);
    assert_eq!(report.response_required_relaxed, 0);
    assert_eq!(report.response_enums_stripped, 0);
}
