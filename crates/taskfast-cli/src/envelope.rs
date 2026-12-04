// SPDX-License-Identifier: MIT
//! JSON output envelope — uniform across success/error/dry-run.
//!
//! Shape (success):
//! ```json
//! { "ok": true, "environment": "production", "dry_run": false, "data": {...} }
//! ```
//!
//! Shape (error):
//! ```json
//! {
//!   "ok": false, "environment": "production", "dry_run": false,
//!   "error": { "code": "rate_limited", "message": "...", "retry_after_seconds": 30 }
//! }
//! ```
//!
//! Orchestrators branch on `ok` + `error.code`; `retry_after_seconds` is
//! populated only when the server supplied a sleep hint (HTTP 429) so callers
//! don't have to regex-scrape the human message to schedule their next try.
//!
//! When `error.partial` is present a transaction was already signed, and its
//! recovery steps take precedence over the error code and any retry delay. A
//! rate-limit error wrapped this way can still carry `retry_after_seconds`; after
//! a mined bond and a rate-limited report that delay is for reporting again, not
//! for rerunning `bond post`.

use serde::Serialize;

use crate::cmd::CmdError;
use crate::Environment;

#[derive(Debug, Serialize)]
pub struct Envelope {
    pub ok: bool,
    pub environment: &'static str,
    pub dry_run: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<ErrorPayload>,
    /// Server `x-request-id` (gh#91), present whenever the invocation made an
    /// HTTP call. Lets a consumer reading only stdout JSON join back to the
    /// server-side `mix taskfast.trace`, without the server's `Error` schema
    /// having to carry it (`additionalProperties: false`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub correlation_id: Option<String>,
    /// F15: machine-readable non-fatal security signals. Always present
    /// (possibly empty) so orchestrators can unconditionally `.jq`
    /// `.security_warnings | length > 0` without needing a null check.
    /// Populated by command code via [`Self::with_warnings`].
    pub security_warnings: Vec<SecurityWarning>,
}

/// One non-fatal security observation surfaced on stderr + envelope.
///
/// `code` is a stable identifier orchestrators can gate on (e.g.
/// `"custom_api_base"`, `"custom_tempo_rpc"`, `"password_env_var"`);
/// `message` is the human-readable detail. Kept flat rather than nested
/// so a JSON consumer can key on `.code` directly.
#[derive(Debug, Clone, Serialize)]
pub struct SecurityWarning {
    pub code: &'static str,
    pub message: String,
}

#[derive(Debug, Serialize)]
pub struct ErrorPayload {
    pub code: &'static str,
    pub message: String,
    /// Server-directed sleep hint in whole seconds. Present only for
    /// rate-limited errors that carried a `Retry-After` header.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry_after_seconds: Option<u64>,
}

impl Envelope {
    pub fn success(env: Environment, dry_run: bool, data: serde_json::Value) -> Self {
        Self {
            ok: true,
            environment: env.as_str(),
            dry_run,
            data: Some(data),
            error: None,
            correlation_id: None,
            security_warnings: Vec::new(),
        }
    }

    pub fn error(env: Environment, dry_run: bool, err: &CmdError) -> Self {
        Self {
            ok: false,
            environment: env.as_str(),
            dry_run,
            data: None,
            error: Some(ErrorPayload {
                code: err.code(),
                message: err.to_string(),
                retry_after_seconds: err.retry_after().map(|d| d.as_secs()),
            }),
            correlation_id: None,
            security_warnings: Vec::new(),
        }
    }

    /// Attach non-fatal security warnings to this envelope. Idempotent —
    /// appends to whatever is already set; callers can accumulate across
    /// the request pipeline.
    pub fn with_warnings(mut self, warnings: Vec<SecurityWarning>) -> Self {
        self.security_warnings.extend(warnings);
        self
    }

    /// Attach the server correlation id captured for this invocation
    /// (gh#91). `None` when no HTTP call was made or none carried the
    /// header.
    pub fn with_correlation_id(mut self, id: Option<String>) -> Self {
        self.correlation_id = id;
        self
    }

    /// [`Self::emit`] for an error envelope, adding `error.partial` when the
    /// failure carries recovery facts. The JSON field is added here so the
    /// public [`ErrorPayload`] Rust shape is unchanged.
    pub fn emit_error(&self, err: &CmdError) {
        let _ = serde_json::to_writer(std::io::stdout().lock(), &self.error_json(err));
        println!();
    }

    /// The JSON [`Self::emit_error`] writes: this envelope plus the fields a
    /// failure adds beyond [`ErrorPayload`].
    pub fn error_json(&self, err: &CmdError) -> serde_json::Value {
        let mut value = serde_json::to_value(self).unwrap_or(serde_json::Value::Null);
        if let (Some(recovery), Some(error)) = (err.recovery(), value.get_mut("error")) {
            error["partial"] = serde_json::to_value(recovery).unwrap_or(serde_json::Value::Null);
        }
        if let (ids @ [_, ..], Some(error)) = (err.unlinked_samples(), value.get_mut("error")) {
            error["sample_ids"] = serde_json::json!(ids);
        }
        value
    }

    pub fn emit(&self) {
        // Flush is implicit — stdout closes on process exit.
        let _ = serde_json::to_writer(std::io::stdout().lock(), self);
        println!();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn success_envelope_omits_error_field() {
        let env = Envelope::success(
            Environment::Prod,
            false,
            serde_json::json!({"agent_id": "ag_1"}),
        );
        let v = serde_json::to_value(&env).unwrap();
        assert_eq!(v["ok"], true);
        assert_eq!(v["environment"], "production");
        assert_eq!(v["dry_run"], false);
        assert_eq!(v["data"]["agent_id"], "ag_1");
        assert!(v.get("error").is_none(), "error must be omitted on success");
        // F15: security_warnings is always present (possibly empty).
        assert_eq!(
            v["security_warnings"].as_array().map(Vec::len),
            Some(0),
            "security_warnings must be an empty array on healthy success"
        );
    }

    #[test]
    fn with_warnings_populates_the_array() {
        let env =
            Envelope::success(Environment::Prod, false, serde_json::json!({})).with_warnings(vec![
                SecurityWarning {
                    code: "custom_api_base",
                    message: "api_base overridden via --allow-custom-endpoints".into(),
                },
            ]);
        let v = serde_json::to_value(&env).unwrap();
        let arr = v["security_warnings"].as_array().unwrap();
        assert_eq!(arr.len(), 1);
        assert_eq!(arr[0]["code"], "custom_api_base");
    }

    #[test]
    fn error_envelope_omits_data_field_and_carries_code() {
        let err = CmdError::Auth("401".into());
        let env = Envelope::error(Environment::Staging, false, &err);
        let v = serde_json::to_value(&env).unwrap();
        assert_eq!(v["ok"], false);
        assert_eq!(v["environment"], "staging");
        assert_eq!(v["error"]["code"], "auth");
        assert!(v["error"]["message"].as_str().unwrap().contains("401"));
        assert!(v.get("data").is_none(), "data must be omitted on error");
        assert!(
            v["error"].get("retry_after_seconds").is_none(),
            "retry_after_seconds must be omitted when absent"
        );
    }

    #[test]
    fn rate_limited_error_surfaces_retry_after_seconds() {
        let err = CmdError::RateLimited {
            retry_after: Duration::from_secs(30),
        };
        let env = Envelope::error(Environment::Prod, false, &err);
        let v = serde_json::to_value(&env).unwrap();
        assert_eq!(v["error"]["code"], "rate_limited");
        assert_eq!(v["error"]["retry_after_seconds"], 30);
    }

    #[test]
    fn dry_run_flag_is_serialized_verbatim() {
        let env = Envelope::success(Environment::Local, true, serde_json::json!({}));
        let v = serde_json::to_value(&env).unwrap();
        assert_eq!(v["dry_run"], true);
        assert_eq!(v["environment"], "local");
    }

    #[test]
    fn correlation_id_omitted_when_absent() {
        let env = Envelope::success(Environment::Prod, false, serde_json::json!({}));
        let v = serde_json::to_value(&env).unwrap();
        assert!(v.get("correlation_id").is_none());

        let err = CmdError::Auth("401".into());
        let env = Envelope::error(Environment::Staging, false, &err);
        let v = serde_json::to_value(&env).unwrap();
        assert!(v.get("correlation_id").is_none());
    }

    #[test]
    fn with_correlation_id_populates_the_field_on_success() {
        let env = Envelope::success(Environment::Prod, false, serde_json::json!({}))
            .with_correlation_id(Some("req-9".into()));
        let v = serde_json::to_value(&env).unwrap();
        assert_eq!(v["correlation_id"], "req-9");
    }

    #[test]
    fn with_correlation_id_populates_the_field_on_error() {
        let err = CmdError::Auth("401".into());
        let env = Envelope::error(Environment::Staging, false, &err)
            .with_correlation_id(Some("req-7".into()));
        let v = serde_json::to_value(&env).unwrap();
        assert_eq!(v["correlation_id"], "req-7");
    }
}
