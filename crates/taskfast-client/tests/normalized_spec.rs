// SPDX-License-Identifier: MIT
//! Live bundled spec normalizes with the crate-owned keep-required list.

use std::collections::BTreeSet;

use serde_yaml::{Mapping, Value};
use taskfast_codegen::normalize_spec;

const SPEC: &str = include_str!("../spec/openapi.yaml");
const KEEP_REQUIRED: &[(&str, &str)] = include!("../keep_required.rs");
const SHARED_ENUM_SCHEMAS: &[&str] = &["CompletionCriterionInput"];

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

fn component_refs(node: &Value, schemas: &Mapping, found: &mut BTreeSet<String>) {
    match node {
        Value::Mapping(map) => {
            if let Some(name) = map
                .get("$ref")
                .and_then(Value::as_str)
                .and_then(|target| target.strip_prefix("#/components/schemas/"))
            {
                if found.insert(name.to_owned()) {
                    component_refs(&schemas[name], schemas, found);
                }
            }
            for child in map.values() {
                component_refs(child, schemas, found);
            }
        }
        Value::Sequence(seq) => {
            for child in seq {
                component_refs(child, schemas, found);
            }
        }
        _ => {}
    }
}

struct Inventory {
    request_refs: BTreeSet<String>,
    response_refs: BTreeSet<String>,
    inline_response_enums: usize,
    inline_request_enums: usize,
}

fn inventory(doc: &Value) -> Inventory {
    let schemas = doc["components"]["schemas"].as_mapping().unwrap();
    let mut inv = Inventory {
        request_refs: BTreeSet::new(),
        response_refs: BTreeSet::new(),
        inline_response_enums: 0,
        inline_request_enums: 0,
    };
    for (path, item) in doc["paths"].as_mapping().unwrap() {
        if !path.as_str().is_some_and(|path| path.starts_with('/')) {
            continue;
        }
        component_refs(&item["parameters"], schemas, &mut inv.request_refs);
        inv.inline_request_enums += enum_count(&item["parameters"]);
        for method in ["get", "put", "post", "delete", "options", "head", "patch"] {
            let Some(op) = item.get(method).filter(|op| op.is_mapping()) else {
                continue;
            };
            component_refs(&op["requestBody"], schemas, &mut inv.request_refs);
            component_refs(&op["parameters"], schemas, &mut inv.request_refs);
            inv.inline_request_enums +=
                enum_count(&op["requestBody"]) + enum_count(&op["parameters"]);
            for (code, body) in op["responses"].as_mapping().unwrap() {
                let code = code.as_str().unwrap();
                if code == "default" || code.starts_with('2') {
                    component_refs(&body["content"], schemas, &mut inv.response_refs);
                    inv.inline_response_enums += enum_count(&body["content"]);
                }
            }
        }
    }
    inv
}

fn enum_components(doc: &Value, names: &BTreeSet<String>) -> BTreeSet<String> {
    let schemas = doc["components"]["schemas"].as_mapping().unwrap();
    names
        .iter()
        .filter(|name| enum_count(&schemas[name.as_str()]) > 0)
        .cloned()
        .collect()
}

#[test]
fn live_spec_response_enums_open_and_request_only_enums_stay_typed() {
    let input: Value = serde_yaml::from_str(SPEC).unwrap();
    let before = inventory(&input);
    let response = enum_components(&input, &before.response_refs);
    let request = enum_components(&input, &before.request_refs);
    let shared: Vec<&str> = response
        .intersection(&request)
        .map(String::as_str)
        .collect();
    assert_eq!(shared, SHARED_ENUM_SCHEMAS);
    assert!(before.inline_response_enums > 0);
    assert!(before.inline_request_enums > 0);
    assert!(response.difference(&request).count() > 0);
    assert!(request.difference(&response).count() > 0);

    let (out, report) = normalize_spec(SPEC, KEEP_REQUIRED).unwrap();
    let output: Value = serde_yaml::from_str(&out).unwrap();
    let schemas = output["components"]["schemas"].as_mapping().unwrap();
    let originals = input["components"]["schemas"].as_mapping().unwrap();
    for name in &response {
        assert_eq!(enum_count(&schemas[name.as_str()]), 0, "response {name}");
    }
    for name in request.difference(&response) {
        assert_eq!(
            enum_count(&schemas[name.as_str()]),
            enum_count(&originals[name.as_str()]),
            "request-only {name}"
        );
    }
    let after = inventory(&output);
    assert_eq!(after.inline_response_enums, 0);
    assert_eq!(after.inline_request_enums, before.inline_request_enums);
    let expected = before.inline_response_enums
        + response
            .iter()
            .map(|name| enum_count(&originals[name.as_str()]))
            .sum::<usize>();
    assert_eq!(report.response_enums_stripped, expected);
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
