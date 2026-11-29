// SPDX-License-Identifier: MIT
//! Docs that quote the API must agree with the vendored spec.

use std::path::Path;

fn read(relative: &str) -> String {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    std::fs::read_to_string(root.join(relative)).unwrap()
}

fn stake_source_enum(spec: &str) -> Vec<String> {
    let doc: serde_yaml::Value = serde_yaml::from_str(spec).unwrap();
    let values = &doc["paths"]["/tasks/{task_id}/stake/report"]["post"]["requestBody"]["content"]
        ["application/json"]["schema"]["properties"]["stake_source"]["enum"];
    values
        .as_sequence()
        .expect("stake_source enum on the stake report request body")
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect()
}

fn recovery_section(readme: &str) -> String {
    let rest = readme
        .split("### Report-only bond recovery")
        .nth(1)
        .expect("report-only recovery section");
    rest.split("\n## ").next().unwrap().to_string()
}

#[test]
fn the_report_only_recovery_uses_the_spec_stake_sources_and_a_verbatim_hash() {
    let values = stake_source_enum(&read("crates/taskfast-client/spec/openapi.yaml"));
    assert_eq!(values, ["operator_self", "external_backer"]);
    let section = recovery_section(&read("README.md"));

    for value in &values {
        assert!(section.contains(value.as_str()), "{value}");
    }
    assert!(section.contains("Content-Type: application/json"));
    assert!(!section.contains("0x0x"));
    assert!(
        !section.contains("0x<"),
        "the printed hash already starts with 0x"
    );
    for value in &values {
        assert!(
            !section.contains(&format!("\\\"stake_source\\\":\\\"{value}\\\"")),
            "the stake source must be a placeholder, not a hardcoded {value}"
        );
        assert!(
            !section.contains(&format!("\"stake_source\":\"{value}\"")),
            "the stake source must be a placeholder, not a hardcoded {value}"
        );
    }
    assert!(section.contains("$STAKE_SOURCE"));
    assert!(
        section.contains(r#"\"tx_hash\":\"$TX_HASH\""#),
        "tx_hash must be exactly $TX_HASH"
    );
    assert!(
        section.contains(r#"\"stake_source\":\"$STAKE_SOURCE\""#),
        "stake_source must be exactly $STAKE_SOURCE"
    );
    assert!(section.contains("--fail-with-body -XPOST"));
    assert!(section.contains("stake/quote?stake_source=$STAKE_SOURCE"));
    assert!(section.contains("Do not post again"));
    assert!(!section.contains("0x$TX_HASH"));
    assert!(
        !section.contains("$HOST"),
        "$HOST is the machine name in zsh"
    );
    assert!(section.contains("without a trailing slash"));
    assert!(section.contains("TASKFAST_API=") && section.contains("TASK_ID="));
    assert!(section.contains("$TASKFAST_API/tasks/$TASK_ID/stake/report"));
}
