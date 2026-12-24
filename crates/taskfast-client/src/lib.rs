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
    keyless_http_client, put_presigned_upload, ArtifactUpload, EscrowQuote, NetworkConfigEntry,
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

    fn constrained(field: &str, value: &str) -> String {
        let mut body = serde_json::json!({
            "composed": "2026-01-01",
            "viaRef": "2026-01-01",
            "nullableMin": "2026-01-01",
            "nullablePattern": "2026-01-01",
        });
        body[field] = serde_json::from_str(value).unwrap();
        body.to_string()
    }

    /// Rule: the annotator never replaces a composed or constrained date
    /// schema with a bare jiff type (gh#409 gaps 1 and 2).
    #[test]
    fn composed_and_constrained_dates_keep_their_enum() {
        use fixture::types::ConstrainedDates as C;
        for field in ["composed", "viaRef", "nullableMin", "nullablePattern"] {
            for ok in [r#""2026-01-01""#, r#""2026-01-02""#] {
                assert!(
                    serde_json::from_str::<C>(&constrained(field, ok)).is_ok(),
                    "{field} rejects allowed day {ok}"
                );
            }
            assert!(
                serde_json::from_str::<C>(&constrained(field, r#""2026-01-03""#)).is_err(),
                "{field} accepts a third day"
            );
        }
        for field in ["nullableMin", "nullablePattern"] {
            assert!(
                serde_json::from_str::<C>(&constrained(field, "null")).is_ok(),
                "{field} rejects null"
            );
        }
    }

    #[test]
    fn the_fixture_has_no_chrono_even_under_a_default_response() {
        assert!(!DATE_FIXTURE.contains("chrono::"));
        assert!(DATE_FIXTURE.contains("::jiff::civil::Date"));
    }

    /// The lock file that resolves this package: its own, else `workspace_root`'s
    /// (Cargo's resolved root, passed in). No directory walk, so an unrelated
    /// `Cargo.lock` in a parent of an unpacked package is never used.
    fn lock_for(
        manifest_dir: &std::path::Path,
        workspace_root: Option<&std::path::Path>,
    ) -> Option<std::path::PathBuf> {
        [Some(manifest_dir), workspace_root]
            .into_iter()
            .flatten()
            .map(|dir| dir.join("Cargo.lock"))
            .find(|lock| lock.is_file())
    }

    fn jiff_version(lock: &str) -> Option<&str> {
        lock.split("[[package]]")
            .find(|p| p.contains("\nname = \"jiff\"\n"))
            .and_then(|p| p.lines().find_map(|l| l.strip_prefix("version = \"")))
    }

    #[test]
    fn locked_jiff_has_the_major_the_date_annotations_declare() {
        let root = env!("TASKFAST_WORKSPACE_ROOT");
        let Some(lock) = lock_for(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")),
            (!root.is_empty()).then(|| std::path::Path::new(root)),
        ) else {
            return;
        };
        let lock = std::fs::read_to_string(lock).unwrap();
        let version = jiff_version(&lock).expect("jiff in Cargo.lock");
        assert!(
            version.starts_with(&format!("{}.", env!("TASKFAST_JIFF_MAJOR"))),
            "locked jiff {version} does not match declared major {}",
            env!("TASKFAST_JIFF_MAJOR")
        );
    }

    /// Outside the checkout, so the walk cannot reach the real workspace.
    fn lock_fixture(name: &str) -> std::path::PathBuf {
        let root =
            std::env::temp_dir().join(format!("taskfast-lock-probe-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    #[test]
    fn a_package_uses_its_own_lock() {
        let root = lock_fixture("own");
        let pkg = root.join("pkg");
        std::fs::create_dir_all(&pkg).unwrap();
        std::fs::write(pkg.join("Cargo.lock"), "").unwrap();
        std::fs::write(root.join("Cargo.lock"), "").unwrap();
        assert_eq!(lock_for(&pkg, None), Some(pkg.join("Cargo.lock")));
        assert_eq!(lock_for(&pkg, Some(&root)), Some(pkg.join("Cargo.lock")));
    }

    #[test]
    fn an_unrelated_parent_lock_is_not_this_packages_lock() {
        let root = lock_fixture("unrelated");
        let pkg = root.join("x/pkg");
        std::fs::create_dir_all(&pkg).unwrap();
        std::fs::write(root.join("Cargo.lock"), "[[package]]\nname = \"other\"\n").unwrap();
        assert_eq!(lock_for(&pkg, None), None);
    }

    #[test]
    fn a_workspace_member_uses_the_root_lock_wherever_it_lives() {
        let root = lock_fixture("workspace");
        let pkg = root.join("vendor/client");
        std::fs::create_dir_all(&pkg).unwrap();
        std::fs::write(
            root.join("Cargo.toml"),
            "[workspace]\nmembers = [\"vendor/client\"]\n",
        )
        .unwrap();
        std::fs::write(root.join("Cargo.lock"), "").unwrap();
        assert_eq!(lock_for(&pkg, Some(&root)), Some(root.join("Cargo.lock")));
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
