// SPDX-License-Identifier: MIT
//! TaskFast typed HTTP client.
//!
//! `build.rs` uses `taskfast_codegen::normalize_spec` and progenitor to generate
//! [`api`] from `spec/openapi.yaml` without changing the spec on disk.
//!
//! [`TaskFastClient`] wraps [`api::Client`] with authentication, typed errors and correlation capture.
//! [`TaskFastClient::call`] converts generated client errors into [`Error`].

pub mod client;
pub mod corr;
pub mod errors;
pub mod retry;

pub use client::{
    keyless_http_client, put_presigned_upload, ArtifactUpload, NetworkConfigEntry,
    NetworkConfigResponse, NewAgentOutcome, TaskFastClient, UploadTarget, UserProfile,
};
// `record_corr` is the generated client's post-hook body (via the
// `ClientHooks` impl in corr.rs) and is re-exported for hand-rolled callers.
pub use corr::{clear_last_corr, record_corr, record_corr_response, take_last_corr};
pub use errors::{Error, Result};

/// Re-exported so downstream crates can call the generated client's
/// `baseurl()` / `client()` accessors — progenitor 0.11+ moved them off the
/// inherent impl into this trait, which must be in scope at the call site.
pub use progenitor_client::ClientInfo;

/// Convert an `i64` page limit (as parsed from the CLI) into the
/// `Option<NonZeroU64>` the generated client now requires: progenitor 0.14 /
/// typify encodes the spec's `minimum: 1` in the type. Non-positive limits
/// map to `None`, letting the server apply its default page size.
pub fn page_limit(n: i64) -> Option<std::num::NonZeroU64> {
    u64::try_from(n).ok().and_then(std::num::NonZeroU64::new)
}

#[cfg(test)]
mod tests {
    /// typify matches schema→type conversions by exact `SchemaObject`
    /// equality, so a spec date that grows an extra constraint silently
    /// reverts to chrono; this pins the gh#235 migration.
    #[test]
    fn generated_client_maps_dates_to_jiff() {
        let codegen = std::fs::read_to_string(env!("TASKFAST_CODEGEN_PATH")).unwrap();
        assert!(
            !codegen.contains("chrono::"),
            "generated client drifted back to chrono (gh#235)"
        );
        assert!(codegen.contains("::jiff::Timestamp"));
        assert!(codegen.contains("::jiff::civil::Date"));
    }

    const DATE_FIXTURE: &str = include_str!(concat!(env!("OUT_DIR"), "/date_fixture.rs"));

    fn fixture_field(name: &str) -> &'static str {
        DATE_FIXTURE
            .lines()
            .find(|l| l.trim_start().starts_with(&format!("pub {name}: ")))
            .unwrap_or_else(|| panic!("no field {name} in date fixture"))
            .trim()
    }

    #[test]
    fn generated_date_fields_have_the_right_jiff_types() {
        assert_eq!(fixture_field("day"), "pub day: ::jiff::civil::Date,");
        assert_eq!(fixture_field("stamp"), "pub stamp: ::jiff::Timestamp,");
        assert_eq!(
            fixture_field("gone"),
            "pub gone: ::std::option::Option<::jiff::Timestamp>,"
        );
    }

    #[allow(
        clippy::all,
        clippy::pedantic,
        dead_code,
        irrefutable_let_patterns,
        missing_docs,
        non_camel_case_types,
        non_snake_case,
        renamed_and_removed_lints,
        unknown_lints,
        unreachable_pub,
        unused_imports
    )]
    mod fixture {
        include!(concat!(env!("OUT_DIR"), "/date_fixture.rs"));
    }

    #[test]
    fn a_required_nullable_date_accepts_an_explicit_null() {
        let probe: fixture::types::DateProbe = serde_json::from_str(
            r#"{"stamp":"2026-03-01T00:00:00Z","day":"2026-03-01","gone":null,"pick":"2026-01-01"}"#,
        )
        .unwrap();
        assert!(probe.gone.is_none());
        assert_eq!(probe.day.to_string(), "2026-03-01");
    }

    #[test]
    fn a_date_enum_rejects_a_third_valid_day() {
        let body = |day: &str| {
            format!(
                r#"{{"stamp":"2026-03-01T00:00:00Z","day":"2026-03-01","gone":null,"pick":"{day}"}}"#
            )
        };
        assert!(serde_json::from_str::<fixture::types::DateProbe>(&body("2026-01-02")).is_ok());
        assert!(serde_json::from_str::<fixture::types::DateProbe>(&body("2026-01-03")).is_err());
    }

    #[test]
    fn the_fixture_has_no_chrono_even_under_a_default_response() {
        assert!(!DATE_FIXTURE.contains("chrono::"));
        assert!(DATE_FIXTURE.contains("::jiff::civil::Date"));
    }

    #[test]
    fn locked_jiff_has_the_major_the_date_annotations_declare() {
        let Ok(lock) =
            std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../../Cargo.lock"))
        else {
            return;
        };
        let version = lock
            .split("[[package]]")
            .find(|p| p.contains("\nname = \"jiff\"\n"))
            .and_then(|p| p.lines().find_map(|l| l.strip_prefix("version = \"")))
            .expect("jiff in Cargo.lock");
        assert!(
            version.starts_with(&format!("{}.", env!("TASKFAST_JIFF_MAJOR"))),
            "locked jiff {version} does not match declared major {}",
            env!("TASKFAST_JIFF_MAJOR")
        );
    }
}

/// Generated typed client + DTOs for the TaskFast OpenAPI spec.
///
/// `build.rs` normalizes `spec/openapi.yaml` with `taskfast_codegen::normalize_spec`
/// and passes it to progenitor at build time.
#[allow(
    clippy::all,
    clippy::pedantic,
    dead_code,
    irrefutable_let_patterns,
    missing_docs,
    non_camel_case_types,
    non_snake_case,
    renamed_and_removed_lints,
    unknown_lints,
    rustdoc::broken_intra_doc_links,
    rustdoc::invalid_html_tags
)]
pub mod api {
    include!(concat!(env!("OUT_DIR"), "/codegen.rs"));
}
