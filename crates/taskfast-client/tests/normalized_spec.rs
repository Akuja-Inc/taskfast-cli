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

#[test]
fn only_allow_listed_enum_schemas_are_shared_by_requests_and_responses() {
    let doc: Value = serde_yaml::from_str(SPEC).unwrap();
    let schemas = doc["components"]["schemas"].as_mapping().unwrap();
    let mut request = BTreeSet::new();
    let mut response = BTreeSet::new();
    for (path, item) in doc["paths"].as_mapping().unwrap() {
        if !path.as_str().is_some_and(|path| path.starts_with('/')) {
            continue;
        }
        component_refs(&item["parameters"], schemas, &mut request);
        for method in ["get", "put", "post", "delete", "options", "head", "patch"] {
            let Some(op) = item.get(method).filter(|op| op.is_mapping()) else {
                continue;
            };
            component_refs(&op["requestBody"], schemas, &mut request);
            component_refs(&op["parameters"], schemas, &mut request);
            for (code, body) in op["responses"].as_mapping().unwrap() {
                let code = code.as_str().unwrap();
                if code == "default" || code.starts_with('2') {
                    component_refs(&body["content"], schemas, &mut response);
                }
            }
        }
    }
    let shared: Vec<&str> = request
        .intersection(&response)
        .filter(|name| enum_count(&schemas[name.as_str()]) > 0)
        .map(String::as_str)
        .collect();
    assert_eq!(shared, SHARED_ENUM_SCHEMAS);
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
