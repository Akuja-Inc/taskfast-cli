// SPDX-License-Identifier: MIT

use serde_json::json;
use taskfast_client::client::CompletionCheck;

pub(super) fn completion_error_json(checks: &[CompletionCheck]) -> serde_json::Value {
    let failures = checks.iter().filter(|check| !check.passed);
    let failed_count = failures.clone().count();
    let failed_checks: Vec<_> = failures.take(10).map(completion_check_json).collect();
    json!({
        "failed_count": failed_count,
        "total_count": checks.len(),
        "omitted_count": failed_count - failed_checks.len(),
        "failed_checks": failed_checks,
    })
}

fn completion_check_json(check: &CompletionCheck) -> serde_json::Value {
    let mut truncated_fields = Vec::new();
    let mut text = |field, value: &str| {
        let mut chars = value.chars();
        let bounded: String = chars
            .by_ref()
            .take(256)
            .map(|ch| {
                if ch.is_control()
                    || matches!(
                        ch,
                        '\u{061c}'
                            | '\u{200e}'..='\u{200f}'
                            | '\u{202a}'..='\u{202e}'
                            | '\u{2066}'..='\u{2069}'
                            | '\u{2028}'
                            | '\u{2029}'
                    )
                {
                    '\u{fffd}'
                } else {
                    ch
                }
            })
            .collect();
        if chars.next().is_some() {
            truncated_fields.push(field);
        }
        bounded
    };
    json!({
        "description": text("description", &check.description),
        "check_type": check.check_type,
        "expected_value": text("expected_value", &check.expected_value),
        "evidence": text("evidence", &check.evidence),
        "error": check.error.as_deref().map(|value| text("error", value)),
        "truncated_fields": truncated_fields,
    })
}
