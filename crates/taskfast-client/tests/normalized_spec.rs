// SPDX-License-Identifier: MIT
//! Live bundled spec normalizes with the crate-owned keep-required list.
use std::collections::BTreeSet;

use serde_yaml::{Mapping, Value};
use taskfast_codegen::normalize_spec;

const SPEC: &str = include_str!("../spec/openapi.yaml");
const KEEP_REQUIRED: &[(&str, &str)] = include!("../keep_required.rs");

fn check_enum_inventory(src: &str) -> (usize, usize, usize) {
    // Independent inventory of the vendored spec, including transitive refs.
    // Counts are measured here, not used as limits by the production pass.
    fn enum_count(node: &Value) -> usize {
        match node {
            Value::Mapping(map) => {
                usize::from(
                    map.get("type").and_then(Value::as_str) == Some("string")
                        && map.contains_key("enum"),
                ) + map.values().map(enum_count).sum::<usize>()
            }
            Value::Sequence(seq) => seq.iter().map(enum_count).sum(),
            _ => 0,
        }
    }
    fn refs(node: &Value, schemas: &Mapping, found: &mut BTreeSet<String>) {
        match node {
            Value::Mapping(map) => {
                if let Some(name) = map
                    .get("$ref")
                    .and_then(Value::as_str)
                    .and_then(|target| target.strip_prefix("#/components/schemas/"))
                {
                    if found.insert(name.to_owned()) {
                        refs(&schemas[name], schemas, found);
                    }
                }
                for child in map.values() {
                    refs(child, schemas, found);
                }
            }
            Value::Sequence(seq) => {
                for child in seq {
                    refs(child, schemas, found);
                }
            }
            _ => {}
        }
    }
    let doc: Value = serde_yaml::from_str(src).unwrap();
    let schemas = doc["components"]["schemas"].as_mapping().unwrap();
    let mut response_refs = BTreeSet::new();
    let mut request_refs = BTreeSet::new();
    let mut inline_response_ops = 0;
    let mut inline_request_ops = 0;
    let mut inline_response_enums = 0;
    for item in doc["paths"].as_mapping().unwrap().values() {
        refs(&item["parameters"], schemas, &mut request_refs);
        for method in [
            "get", "put", "post", "delete", "options", "head", "patch", "trace",
        ] {
            let Some(op) = item.get(method).filter(|op| op.is_mapping()) else {
                continue;
            };
            refs(&op["requestBody"], schemas, &mut request_refs);
            refs(&op["parameters"], schemas, &mut request_refs);
            inline_request_ops +=
                usize::from(enum_count(&op["requestBody"]) + enum_count(&op["parameters"]) > 0);
            let mut op_enums = 0;
            for (code, response) in op["responses"].as_mapping().unwrap() {
                let code = code.as_str().unwrap();
                if code == "default" || code.starts_with('2') {
                    refs(&response["content"], schemas, &mut response_refs);
                    op_enums += enum_count(&response["content"]);
                }
            }
            inline_response_ops += usize::from(op_enums > 0);
            inline_response_enums += op_enums;
        }
    }
    let enum_components: BTreeSet<String> = schemas
        .iter()
        .filter(|(_, schema)| enum_count(schema) > 0)
        .map(|(name, _)| name.as_str().unwrap().to_owned())
        .collect();
    let response_components: BTreeSet<_> = enum_components
        .intersection(&response_refs)
        .cloned()
        .collect();
    let request_components: BTreeSet<_> = enum_components
        .intersection(&request_refs)
        .cloned()
        .collect();
    assert!(response_components.difference(&request_components).count() > 0);
    assert!(request_components.difference(&response_components).count() > 0);
    assert_eq!(
        response_components
            .intersection(&request_components)
            .map(String::as_str)
            .collect::<Vec<_>>(),
        ["CompletionCriterionInput"]
    );
    assert!(inline_response_ops > 0);
    assert!(inline_request_ops > 0);
    let expected = inline_response_enums
        + response_components
            .iter()
            .map(|name| enum_count(&schemas[name.as_str()]))
            .sum::<usize>();
    let (out, report) = normalize_spec(src, KEEP_REQUIRED).unwrap();
    assert_eq!(report.response_enums_stripped, expected);
    let normalized: Value = serde_yaml::from_str(&out).unwrap();
    for name in &response_components {
        assert_eq!(
            enum_count(&normalized["components"]["schemas"][name.as_str()]),
            0,
            "response component {name}"
        );
    }
    for name in request_components.difference(&response_components) {
        assert_eq!(
            enum_count(&normalized["components"]["schemas"][name.as_str()]),
            enum_count(&schemas[name.as_str()]),
            "request-only component {name}"
        );
    }
    let (again, report) = normalize_spec(&out, KEEP_REQUIRED).unwrap();
    assert_eq!(again, out);
    assert_eq!(report.response_enums_stripped, 0);
    (
        inline_response_ops,
        inline_request_ops,
        inline_response_enums,
    )
}

#[test]
fn live_spec_response_enum_inventory_is_normalized() {
    check_enum_inventory(SPEC);
}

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
