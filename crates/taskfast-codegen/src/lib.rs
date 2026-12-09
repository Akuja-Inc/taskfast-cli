// SPDX-License-Identifier: MIT
// TODO: doc the public surface; taskfast-codegen is published but internal-priority so keep this deferred.
#![allow(missing_docs, clippy::doc_markdown)]

//! TaskFast OpenAPI spec tooling.
//!
//! The authoritative spec lives at `spec/openapi.yaml`. The platform team
//! evolves it against Elixir routes; clients generate from it. This crate's
//! [`normalize_spec`] rewrites a spec *in memory* into the subset progenitor
//! can generate and that tolerates additive server changes, leaving the
//! on-disk spec untouched. It holds structure only: which response properties
//! stay required is policy that the caller passes in.
//!
//! Consumers:
//!  - `cargo xtask sync-spec` (binary) — writes a normalized artifact for inspection.
//!  - `taskfast-client/build.rs` — pipes the normalized YAML into progenitor.
//!
//! ## Multipart strip
//!
//! progenitor can't codegen `multipart/form-data` request bodies. Rather
//! than maintain a patched fork, the normalizer drops operations whose request
//! body inline declares `multipart/form-data`, alone or beside other media types
//! (`components.requestBodies` references are not followed) —
//! today that is `POST /tasks/{task_id}/artifacts` (uploadArtifact). The upload path is
//! hand-rolled in `taskfast-client` using `reqwest::multipart` directly; the
//! Artifact *response* schema still comes through codegen because it's
//! referenced by the surviving `GET /tasks/{task_id}/artifacts` operation.
//! The removed operationIds are reported via [`Report::stripped_operations`]
//! so callers can verify nothing unexpected disappeared. Operations are
//! visited under the eight methods progenitor generates (`get`, `put`, `post`,
//! `delete`, `patch`, `options`, `head`, `trace`); every pass shares that
//! list.
//!
//! ## Multi-media-type request collapse
//!
//! progenitor panics (`more media types than expected`) when a request
//! body declares more than one `content` media type. The OAuth endpoints
//! (`POST /oauth2/token`, `POST /oauth2/revoke`) accept both
//! `application/json` and `application/x-www-form-urlencoded`, each pointing
//! at the *same* request schema. The normalizer collapses such bodies to a
//! single preferred media type (`application/json` when present, else the
//! first declared), which is lossless here because the variants share a
//! schema. Runs *after* the multipart strip so multipart-bearing operations
//! are already gone and never get collapsed instead of removed. Count surfaced
//! via [`Report::request_media_collapsed`].
//!
//! ## Error response strip
//!
//! progenitor asserts `response_types.len() <= 1` for both the success
//! and error response sets (see `progenitor-impl/src/method.rs` —
//! `extract_responses`). Nearly every TaskFast operation declares 2–5
//! distinct error response shapes (`Error`, `ValidationError`, `ClaimFailure`,
//! etc.), which trips the error-side assertion. Rather than synthesize a
//! union error type that we'd throw away anyway, the normalizer drops every
//! non-2xx (and non-`default`) response before handing the spec to progenitor.
//! Surfacing of 4xx/5xx failures is the job of `taskfast-client::errors::Error`,
//! which reads the response body manually on the way up.
//!
//! This means the generated client sees every unhappy status as
//! `progenitor_client::Error::UnexpectedResponse(reqwest::Response)` — we
//! re-classify into our typed `taskfast_client::errors::Error` in the calling layer.
//!
//! ## Closed-object strip
//!
//! Every `additionalProperties: false` is removed so generated types ignore
//! unknown keys — an additive server change must not break installed CLIs
//! (gh#172).
//!
//! ## Response-enum strip
//!
//! String enums reachable from success or `default` response bodies are opened
//! so additive server enum values decode in released CLIs (gh#176). Request-only
//! enums stay typed; shared schemas prioritize response tolerance.
//!
//! ## Response-required relax
//!
//! `required` lists in response-reachable schemas are cut down to the
//! `keep_required` pairs the caller passes in. Every other response property
//! becomes `Option`, so a server that drops a required field the caller never
//! reads no longer breaks released clients (gh#178). A pair that names no
//! response-reachable required property is an error, so a renamed server field
//! cannot leave a dead entry. A pair's schema key names where the property is
//! declared, not the generated Rust type: a component name (`AgentProfile`), a
//! nested inline object under it (`AgentReadiness.settlement_domain`), an
//! `allOf` member (`TaskDetail.allOf.1`), or `<operationId>.<status>` for an
//! inline response schema.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{bail, Context, Result};
use serde_yaml::{Mapping, Value};

const HTTP_VERBS: &[&str] = &[
    "get", "put", "post", "delete", "patch", "options", "head", "trace",
];

const NULL_VARIANT_SCHEMA_KEYS: &[&str] = &["oneOf", "anyOf"];

/// Normalize an OpenAPI YAML document for progenitor and returns a summary of
/// what changed.
///
/// `keep_required` lists the `(schema key, property)` pairs that stay required
/// in response-reachable schemas; every other response property becomes
/// optional. Fails when `components.schemas.Error` is missing or a pair names no
/// response-reachable required property. Idempotent for a fixed `keep_required`.
pub fn normalize_spec(yaml: &str, keep_required: &[(&str, &str)]) -> Result<(String, Report)> {
    normalize(yaml, keep_required, false)
}

/// As [`normalize_spec`], for a spec the list was not written for: a pair that
/// no response-reachable schema requires is skipped and returned in
/// [`Report::skipped_keep_required`] instead of failing. A pair that more than
/// one schema requires still fails.
pub fn normalize_spec_best_effort(
    yaml: &str,
    keep_required: &[(&str, &str)],
) -> Result<(String, Report)> {
    normalize(yaml, keep_required, true)
}

fn normalize(
    yaml: &str,
    keep_required: &[(&str, &str)],
    best_effort: bool,
) -> Result<(String, Report)> {
    let mut doc: Value = serde_yaml::from_str(yaml).context("parse spec YAML")?;
    let report = normalize_in_place(&mut doc, keep_required, best_effort)?;
    let out = serde_yaml::to_string(&doc).context("re-serialize normalized spec")?;
    Ok((out, report))
}

#[derive(Debug, Default, Clone)]
pub struct Report {
    /// `operationId`s stripped because their inline request body declared
    /// multipart/form-data, alone or beside other media types (progenitor
    /// limitation).
    pub stripped_operations: Vec<String>,
    /// Count of non-2xx response entries removed across all operations
    /// (progenitor `response_types.len() <= 1` assertion).
    pub error_responses_stripped: usize,
    /// Count of `{type: "null"}` variants stripped from `oneOf` / `anyOf`
    /// arrays anywhere in the document (progenitor doesn't support
    /// the OpenAPI 3.1 nullable-via-null-type pattern).
    pub null_variants_stripped: usize,
    /// Count of request bodies whose multiple `content` media types were
    /// collapsed to a single preferred type (progenitor can't pick among
    /// `>1` request media types — "more media types than expected").
    pub request_media_collapsed: usize,
    /// Count of string `enum` keywords removed from response-reachable schemas.
    pub response_enums_stripped: usize,
    /// Count of response properties dropped from `required` lists (not in
    /// the `keep_required` pairs).
    pub response_required_relaxed: usize,
    /// `keep_required` pairs no response-reachable schema requires; only
    /// [`normalize_spec_best_effort`] fills it.
    pub skipped_keep_required: Vec<(String, String)>,
}

fn structural_passes(doc: &mut Value) -> Result<Report> {
    let mut report = Report::default();

    let has_error = doc
        .get("components")
        .and_then(|components| components.get("schemas"))
        .and_then(|schemas| schemas.get("Error"))
        .is_some();
    if !has_error {
        bail!("canonical schema `Error` not found in components.schemas");
    }

    report.stripped_operations = strip_multipart_operations(doc);

    report.request_media_collapsed = collapse_multi_media_request_bodies(doc);
    report.error_responses_stripped = strip_non_success_responses(doc);
    report.null_variants_stripped = strip_null_type_variants(doc);
    strip_closed_objects(doc);

    Ok(report)
}

/// Major version of jiff the `x-rust-type` annotations require. The consumer's
/// locked jiff must match it.
pub const JIFF_MAJOR: &str = "1";

/// Opt-in step after [`normalize_spec`]: add an `x-rust-type` extension to every
/// `date-time` (`jiff::Timestamp`) and `date` (`jiff::civil::Date`) string
/// schema, so typify emits jiff types. The consumer must register jiff with
/// typify's `with_crate`. The walk follows OpenAPI positions (paths, components,
/// parameters, headers, request bodies, responses, callbacks, schemas); map keys
/// there are names, and literal JSON such as `default`, `example` or a link's
/// `requestBody` is left alone; `x-` keys under `paths` and `responses` are
/// extensions, not paths or status codes. Only a plain date schema is annotated:
/// one with any key beyond `type`, `format`, `nullable`, annotations and `x-`
/// extensions (`enum`, `const`, `pattern`, `minLength`, `allOf`, `$ref`, ...)
/// is left whole for typify, since a bare jiff type would drop the constraint.
/// A date with `const`, `pattern`, `minLength` or `maxLength` and no `enum` or
/// composition has no validating type, so this fails with the JSON pointer and key.
/// A `nullable` date becomes `{nullable: true, allOf: [..existing,
/// <annotated date>]}` so it stays optional-valued.
pub fn annotate_jiff_dates(yaml: &str) -> Result<String> {
    let mut doc: Value = serde_yaml::from_str(yaml).context("parse spec YAML")?;
    let mut walker = Walker::default();
    walker.walk(&mut doc);
    if !walker.errors.is_empty() {
        bail!(
            "date schemas typify cannot map to a validating type:\n{}",
            walker.errors.join("\n")
        );
    }
    serde_yaml::to_string(&doc).context("re-serialize annotated spec")
}

/// Child nodes of a mapping (by key) or sequence (by index).
fn children(node: &mut Value) -> Vec<(String, &mut Value)> {
    match node {
        Value::Mapping(m) => m
            .iter_mut()
            .map(|(k, v)| (k.as_str().unwrap_or("?").to_owned(), v))
            .collect(),
        Value::Sequence(s) => s
            .iter_mut()
            .enumerate()
            .map(|(i, v)| (i.to_string(), v))
            .collect(),
        _ => Vec::new(),
    }
}

fn any_key(_: &str) -> bool {
    true
}
fn is_path(key: &str) -> bool {
    key.starts_with('/')
}
fn not_extension(key: &str) -> bool {
    !key.starts_with("x-")
}

/// The annotation walk. `path` is the JSON pointer of the node being visited, so
/// an unsupported date can be reported where it lives.
#[derive(Default)]
struct Walker {
    path: Vec<String>,
    errors: Vec<String>,
}

type Visit = fn(&mut Walker, &mut Value);

impl Walker {
    fn pointer(&self) -> String {
        let mut pointer = String::new();
        for segment in &self.path {
            pointer.push('/');
            pointer.push_str(&segment.replace('~', "~0").replace('/', "~1"));
        }
        pointer
    }

    /// Visit `node[key]` with `f`.
    fn sub(&mut self, node: &mut Value, key: &str, f: Visit) {
        if let Some(child) = node.get_mut(key) {
            self.path.push(key.to_owned());
            f(self, child);
            self.path.pop();
        }
    }

    /// Visit each entry of the map or list `node[key]` whose name passes `keep`.
    fn each(&mut self, node: &mut Value, key: &str, keep: fn(&str) -> bool, f: Visit) {
        let Some(map) = node.get_mut(key) else {
            return;
        };
        self.path.push(key.to_owned());
        self.entries(map, keep, f);
        self.path.pop();
    }

    fn entries(&mut self, map: &mut Value, keep: fn(&str) -> bool, f: Visit) {
        for (name, child) in children(map) {
            if keep(&name) {
                self.path.push(name);
                f(self, child);
                self.path.pop();
            }
        }
    }

    fn walk(&mut self, doc: &mut Value) {
        self.each(doc, "paths", is_path, Self::path_item);
        self.each(doc, "webhooks", any_key, Self::path_item);
        let Some(components) = doc.get_mut("components") else {
            return;
        };
        self.path.push("components".to_owned());
        self.each(components, "schemas", any_key, Self::schema);
        self.each(components, "parameters", any_key, Self::parameter);
        self.each(components, "headers", any_key, Self::parameter);
        self.each(components, "requestBodies", any_key, Self::content);
        self.each(components, "responses", any_key, Self::response);
        self.each(components, "pathItems", any_key, Self::path_item);
        self.each(components, "callbacks", any_key, Self::callback);
        self.path.pop();
    }

    fn callback(&mut self, callback: &mut Value) {
        self.entries(callback, not_extension, Self::path_item);
    }

    fn path_item(&mut self, item: &mut Value) {
        self.each(item, "parameters", any_key, Self::parameter);
        for method in [
            "get", "put", "post", "delete", "options", "head", "patch", "trace",
        ] {
            let Some(op) = item.get_mut(method) else {
                continue;
            };
            self.path.push(method.to_owned());
            self.each(op, "parameters", any_key, Self::parameter);
            self.sub(op, "requestBody", Self::content);
            self.each(op, "responses", not_extension, Self::response);
            self.each(op, "callbacks", any_key, Self::callback);
            self.path.pop();
        }
    }

    fn parameter(&mut self, param: &mut Value) {
        self.sub(param, "schema", Self::schema);
        self.content(param);
    }

    fn content(&mut self, holder: &mut Value) {
        let Some(content) = holder.get_mut("content") else {
            return;
        };
        self.path.push("content".to_owned());
        self.entries(content, any_key, Self::media);
        self.path.pop();
    }

    fn media(&mut self, media: &mut Value) {
        self.sub(media, "schema", Self::schema);
        let Some(encoding) = media.get_mut("encoding") else {
            return;
        };
        self.path.push("encoding".to_owned());
        self.entries(encoding, any_key, |w, enc| {
            w.each(enc, "headers", any_key, Walker::parameter);
        });
        self.path.pop();
    }

    fn response(&mut self, response: &mut Value) {
        self.content(response);
        self.each(response, "headers", any_key, Self::parameter);
    }

    fn schema(&mut self, node: &mut Value) {
        let Value::Mapping(map) = node else {
            return;
        };
        self.date_schema(map);
        for (key, child) in map.iter_mut() {
            let Some(key) = key.as_str() else { continue };
            self.path.push(key.to_owned());
            match key {
                "properties" | "allOf" | "oneOf" | "anyOf" => {
                    self.entries(child, any_key, Self::schema);
                }
                "items" | "additionalProperties" | "not" => self.schema(child),
                _ => {}
            }
            self.path.pop();
        }
    }

    fn date_schema(&mut self, map: &mut Mapping) {
        let path = match (
            map.get("type").and_then(Value::as_str),
            map.get("format").and_then(Value::as_str),
        ) {
            (Some("string"), Some("date-time")) => "jiff::Timestamp",
            (Some("string"), Some("date")) => "jiff::civil::Date",
            _ => return,
        };
        let has = |key: &str| map.contains_key(key);
        if !["enum", "allOf", "oneOf", "anyOf", "$ref"]
            .iter()
            .any(|k| has(k))
        {
            if let Some(key) = ["const", "pattern", "minLength", "maxLength"]
                .into_iter()
                .find(|k| has(k))
            {
                self.errors.push(format!(
                    "{}: `{key}` on a `{}` string; typify maps it to an undeclared chrono type that does not enforce `{key}`. Remove it, or constrain the date with an `enum`",
                    self.pointer(),
                    map.get("format").and_then(Value::as_str).unwrap_or_default(),
                ));
                return;
            }
        }
        let plain = map.keys().all(|key| {
            key.as_str()
                .is_some_and(|k| k.starts_with("x-") || ANNOTATION_KEYS.contains(&k))
        });
        if !plain {
            return;
        }
        let mut ext = Mapping::new();
        ext.insert("crate".into(), "jiff".into());
        ext.insert("version".into(), JIFF_MAJOR.into());
        ext.insert("path".into(), path.into());
        let mut inner = Mapping::new();
        inner.insert("type".into(), "string".into());
        inner.insert(
            "format".into(),
            map.get("format").cloned().unwrap_or_default(),
        );
        inner.insert("x-rust-type".into(), Value::Mapping(ext.clone()));
        if map.get("nullable") == Some(&Value::Bool(true)) {
            map.remove("type");
            map.remove("format");
            let mut members = match map.remove("allOf") {
                Some(Value::Sequence(existing)) => existing,
                _ => Vec::new(),
            };
            members.push(Value::Mapping(inner));
            map.insert("allOf".into(), Value::Sequence(members));
        } else {
            map.insert("x-rust-type".into(), Value::Mapping(ext));
        }
    }
}

/// Keys that describe a schema without constraining its values.
const ANNOTATION_KEYS: &[&str] = &[
    "type",
    "format",
    "nullable",
    "title",
    "description",
    "default",
    "example",
    "examples",
    "deprecated",
    "readOnly",
    "writeOnly",
    "externalDocs",
    "xml",
    "$comment",
];

/// Remove string `enum` keywords from schemas reachable from 2xx or `default`
/// response bodies, following local `$ref`s transitively. Returns the count.
///
/// typify emits closed Rust enums that reject server-added values (gh#176).
/// Opening response enums makes them `String`; request-body and parameter
/// enums stay typed unless shared with a response (e.g. CompletionCriterionInput),
/// in which case response tolerance wins. Non-string enums are left alone.
/// Runs after the non-2xx and null-type-variant strips: error-only schemas are
/// out of scope, and removed null branches must not make schemas reachable.
/// `nullable: true` is preserved even when the enum contains `null`, so typify
/// still emits `Option<String>` for nullable response values.
fn strip_response_enums(doc: &mut Value, paths: &BTreeSet<Vec<String>>) -> usize {
    let enums: Vec<_> = paths
        .iter()
        .filter(|path| {
            value_at_path(doc, path).is_some_and(|schema| {
                schema.get("type").and_then(Value::as_str) == Some("string")
                    && schema.get("enum").is_some()
            })
        })
        .cloned()
        .collect();
    let mut stripped = 0;
    for path in enums {
        if value_at_path_mut(doc, &path)
            .and_then(Value::as_mapping_mut)
            .and_then(|map| map.remove("enum"))
            .is_some()
        {
            stripped += 1;
        }
    }
    stripped
}

fn normalize_in_place(
    doc: &mut Value,
    keep_required: &[(&str, &str)],
    best_effort: bool,
) -> Result<Report> {
    let mut report = structural_passes(doc)?;
    let paths = response_schema_paths(doc);
    report.response_enums_stripped = strip_response_enums(doc, &paths);
    relax_response_required(doc, &paths, keep_required, best_effort, &mut report)?;
    Ok(report)
}

fn declared_required_counts(
    doc: &Value,
    paths: &BTreeSet<Vec<String>>,
) -> BTreeMap<(String, String), usize> {
    let mut counts = BTreeMap::new();
    for path in paths {
        let key = schema_key(doc, path);
        if let Some(required) = value_at_path(doc, path)
            .and_then(|schema| schema.get("required"))
            .and_then(Value::as_sequence)
        {
            for property in required.iter().filter_map(Value::as_str) {
                *counts
                    .entry((key.clone(), property.to_owned()))
                    .or_default() += 1;
            }
        }
    }
    counts
}

/// Cut every `required` list in a response-reachable schema down to the
/// properties named in `keep_required` and records how many entries were dropped.
/// Fails on a pair that more than one schema requires, and on a pair that
/// matches no required property unless `best_effort`.
///
/// typify emits a required property as a plain field and an optional one as
/// `Option`, so a required property the server stops sending fails decode in
/// every released client even when no client code reads it (gh#178). Kept
/// properties still fail fast at the HTTP boundary, which is what the client
/// wants for values it uses. Request-only schemas are untouched; a schema shared
/// with a request is relaxed too (the client only serializes request bodies, and
/// an optional field it always sets serializes the same). Optional arrays become
/// `#[serde(default)] Vec<T>`, not `Option`.
fn relax_response_required(
    doc: &mut Value,
    paths: &BTreeSet<Vec<String>>,
    keep_required: &[(&str, &str)],
    best_effort: bool,
    report: &mut Report,
) -> Result<()> {
    let declared = declared_required_counts(doc, paths);
    let ambiguous: Vec<_> = keep_required
        .iter()
        .filter(|(key, property)| {
            declared
                .get(&((*key).to_owned(), (*property).to_owned()))
                .is_some_and(|count| *count > 1)
        })
        .collect();
    if !ambiguous.is_empty() {
        bail!("keep_required pairs are required by more than one response-reachable schema: {ambiguous:?}");
    }
    let stale: Vec<_> = keep_required
        .iter()
        .filter(|(key, property)| {
            !declared.contains_key(&((*key).to_owned(), (*property).to_owned()))
        })
        .collect();
    if !stale.is_empty() && !best_effort {
        bail!("keep_required pairs match no response-reachable required property: {stale:?}");
    }
    report.skipped_keep_required = stale
        .iter()
        .map(|(key, property)| ((*key).to_owned(), (*property).to_owned()))
        .collect();
    let mut relaxed = 0;
    for path in paths {
        let key = schema_key(doc, path);
        let Some(map) = value_at_path_mut(doc, path).and_then(Value::as_mapping_mut) else {
            continue;
        };
        let Some(Value::Sequence(required)) = map.get_mut("required") else {
            continue;
        };
        let before = required.len();
        required.retain(|property| {
            property
                .as_str()
                .is_some_and(|property| keep_required.contains(&(key.as_str(), property)))
        });
        relaxed += before - required.len();
        if required.is_empty() {
            map.remove("required");
        }
    }
    report.response_required_relaxed = relaxed;
    Ok(())
}

/// The `keep_required` key for a schema path: where the schema is declared,
/// with `properties` segments dropped. `components.schemas.X.properties.p` →
/// `X.p`; an `allOf` member → `X.allOf.1`; an inline response schema →
/// `<operationId>.<status>`; a reusable response → `responses.<name>`.
fn schema_key(doc: &Value, path: &[String]) -> String {
    let (head, rest) = match path {
        [c, s, name, rest @ ..] if c == "components" && s == "schemas" => (name.clone(), rest),
        [c, r, name, _content, _media, _schema, rest @ ..]
            if c == "components" && r == "responses" =>
        {
            (format!("responses.{name}"), rest)
        }
        [p, route, verb, _responses, code, _content, _media, _schema, rest @ ..]
            if p == "paths" =>
        {
            let op = value_at_path(doc, &path[..3])
                .and_then(|op| op.get("operationId"))
                .and_then(Value::as_str)
                .map_or_else(|| format!("{verb} {route}"), str::to_owned);
            (format!("{op}.{code}"), rest)
        }
        _ => (path.join("."), &[][..]),
    };
    std::iter::once(head)
        .chain(rest.iter().filter(|seg| *seg != "properties").cloned())
        .collect::<Vec<_>>()
        .join(".")
}

/// Every schema path reachable from a 2xx or `default` response body,
/// following local `$ref`s transitively through composition, properties,
/// arrays and map values.
fn response_schema_paths(doc: &Value) -> BTreeSet<Vec<String>> {
    let mut visited = BTreeSet::new();
    let mut schemas = BTreeSet::new();
    if let Some(paths) = doc.get("paths").and_then(Value::as_mapping) {
        for (path, item) in paths {
            if !is_route(path) {
                continue;
            }
            let Some(path) = path.as_str() else { continue };
            for verb in HTTP_VERBS {
                let Some(responses) = item
                    .get(verb)
                    .and_then(|op| op.get("responses"))
                    .and_then(Value::as_mapping)
                else {
                    continue;
                };
                for code in responses
                    .keys()
                    .filter_map(Value::as_str)
                    .filter(|code| is_success_or_default(code))
                {
                    let root = ["paths", path, verb, "responses", code]
                        .map(str::to_owned)
                        .to_vec();
                    collect_response_schemas(doc, &root, &mut visited, &mut schemas);
                }
            }
        }
    }
    schemas
}

fn value_at_path<'a>(doc: &'a Value, path: &[String]) -> Option<&'a Value> {
    path.iter().try_fold(doc, |node, key| match node {
        Value::Sequence(seq) => seq.get(key.parse::<usize>().ok()?),
        _ => node.get(key.as_str()),
    })
}

fn value_at_path_mut<'a>(doc: &'a mut Value, path: &[String]) -> Option<&'a mut Value> {
    path.iter().try_fold(doc, |node, key| match node {
        Value::Sequence(seq) => seq.get_mut(key.parse::<usize>().ok()?),
        _ => node.get_mut(key.as_str()),
    })
}

fn local_ref_path(node: &Value) -> Option<Vec<String>> {
    Some(
        node.get("$ref")?
            .as_str()?
            .strip_prefix("#/")?
            .split('/')
            .map(|key| key.replace("~1", "/").replace("~0", "~"))
            .collect(),
    )
}

fn selected_media(content: &Mapping) -> Option<String> {
    content
        .keys()
        .filter_map(Value::as_str)
        .find(|media| *media == "application/json" || media.starts_with("application/json;"))
        .map(str::to_owned)
}

fn collect_response_schemas(
    doc: &Value,
    path: &[String],
    visited: &mut BTreeSet<Vec<String>>,
    schemas: &mut BTreeSet<Vec<String>>,
) {
    if !visited.insert(path.to_vec()) {
        return;
    }
    let Some(response) = value_at_path(doc, path) else {
        return;
    };
    if let Some(target) = local_ref_path(response) {
        collect_response_schemas(doc, &target, visited, schemas);
    }
    if let Some(media) = response
        .get("content")
        .and_then(Value::as_mapping)
        .and_then(selected_media)
    {
        let mut schema_path = path.to_vec();
        schema_path.extend(["content".to_owned(), media, "schema".to_owned()]);
        collect_schemas(doc, &schema_path, visited, schemas);
    }
}

fn collect_schemas(
    doc: &Value,
    path: &[String],
    visited: &mut BTreeSet<Vec<String>>,
    schemas: &mut BTreeSet<Vec<String>>,
) {
    if !visited.insert(path.to_vec()) {
        return;
    }
    let Some(schema) = value_at_path(doc, path) else {
        return;
    };
    schemas.insert(path.to_vec());
    if let Some(target) = local_ref_path(schema) {
        collect_schemas(doc, &target, visited, schemas);
    }
    for key in [
        "allOf",
        "oneOf",
        "anyOf",
        "properties",
        "additionalProperties",
        "items",
    ] {
        let Some(child) = schema.get(key) else {
            continue;
        };
        let mut child_path = path.to_vec();
        child_path.push(key.to_owned());
        match child {
            Value::Sequence(seq) => {
                for index in 0..seq.len() {
                    let mut item_path = child_path.clone();
                    item_path.push(index.to_string());
                    collect_schemas(doc, &item_path, visited, schemas);
                }
            }
            Value::Mapping(map) if key == "properties" => {
                for property in map.keys().filter_map(Value::as_str) {
                    let mut property_path = child_path.clone();
                    property_path.push(property.to_owned());
                    collect_schemas(doc, &property_path, visited, schemas);
                }
            }
            _ => collect_schemas(doc, &child_path, visited, schemas),
        }
    }
}

/// Recursively remove every `additionalProperties: false`.
///
/// typify turns that keyword into `#[serde(deny_unknown_fields)]`, so a single
/// field the server adds to a response would fail decode in every released
/// CLI. Stripping it everywhere (not just responses) is safe: the attribute
/// only affects deserialization, and the CLI only ever serializes request
/// bodies. Non-`false` values (`true`, a schema) are left alone — they change
/// the generated type shape, not just strictness.
fn strip_closed_objects(v: &mut Value) {
    match v {
        Value::Mapping(map) => {
            if map.get("additionalProperties") == Some(&Value::Bool(false)) {
                map.remove("additionalProperties");
            }
            for (_, child) in map.iter_mut() {
                strip_closed_objects(child);
            }
        }
        Value::Sequence(seq) => seq.iter_mut().for_each(strip_closed_objects),
        _ => {}
    }
}

/// Recursively walk `doc` and drop any `{type: "null"}` entries from `oneOf`
/// and `anyOf` arrays. Returns the total count stripped.
///
/// A schema is considered a null-type variant when its `type` field equals
/// the string `"null"` — sibling keys like `description` are tolerated so
/// codegen tools that re-emit the spec with extra annotations still match.
///
/// If stripping leaves an empty `oneOf`/`anyOf`, the keyword is removed
/// outright: an empty schema array is invalid OpenAPI and would trip the
/// downstream generator harder than the original null-variant did.
fn strip_null_type_variants(doc: &mut Value) -> usize {
    fn is_null_type_schema(v: &Value) -> bool {
        v.as_mapping()
            .and_then(|m| m.get("type"))
            .and_then(Value::as_str)
            == Some("null")
    }
    fn walk(v: &mut Value, count: &mut usize) {
        match v {
            Value::Mapping(map) => {
                for key in NULL_VARIANT_SCHEMA_KEYS {
                    let Some(seq) = map.get_mut(*key).and_then(Value::as_sequence_mut) else {
                        continue;
                    };
                    let before = seq.len();
                    seq.retain(|item| !is_null_type_schema(item));
                    *count += before - seq.len();
                    if before > 0 && seq.is_empty() {
                        map.remove(*key);
                    }
                }
                for (_, child) in map.iter_mut() {
                    walk(child, count);
                }
            }
            Value::Sequence(seq) => {
                for child in seq.iter_mut() {
                    walk(child, count);
                }
            }
            _ => {}
        }
    }
    let mut count = 0;
    walk(doc, &mut count);
    count
}

/// Remove every operation whose inline request body declares
/// `multipart/form-data`, whether alone or beside other media types.
/// `components.requestBodies` references are not followed. Returns the removed
/// `operationId`s (stable order).
///
/// progenitor trips on multi-variant bodies (`more media types than
/// expected`), and the upload path is hand-rolled in taskfast-client.
fn strip_multipart_operations(doc: &mut Value) -> Vec<String> {
    let mut stripped = Vec::new();
    let Some(paths) = doc
        .as_mapping_mut()
        .and_then(|m| m.get_mut(Value::from("paths")))
        .and_then(Value::as_mapping_mut)
    else {
        return stripped;
    };

    for (path_key, path_item) in paths.iter_mut() {
        if !is_route(path_key) {
            continue;
        }
        let Some(ops) = path_item.as_mapping_mut() else {
            continue;
        };
        let mut to_remove = Vec::new();
        for verb in HTTP_VERBS {
            if let Some(op) = ops.get(Value::from(*verb)) {
                if operation_has_multipart(op) {
                    let op_id = op
                        .get(Value::from("operationId"))
                        .and_then(Value::as_str)
                        .unwrap_or("<anonymous>")
                        .to_string();
                    to_remove.push(*verb);
                    stripped.push(op_id);
                }
            }
        }
        for verb in to_remove {
            ops.remove(Value::from(verb));
        }
    }
    stripped
}

/// Collapse any `requestBody.content` mapping with more than one media type
/// down to a single preferred entry: `application/json` if present, otherwise
/// the first declared media type (insertion order preserved). Returns the
/// number of request bodies collapsed.
///
/// progenitor cannot pick among multiple request media types and panics
/// with `more media types than expected`. Today the only affected operations
/// are the OAuth endpoints, whose JSON and form-urlencoded variants reference
/// the same schema, so the collapse is lossless. Multipart-bearing operations
/// must already be stripped before this runs (see [`strip_multipart_operations`]).
fn collapse_multi_media_request_bodies(doc: &mut Value) -> usize {
    let mut collapsed = 0usize;
    let Some(paths) = doc
        .as_mapping_mut()
        .and_then(|m| m.get_mut(Value::from("paths")))
        .and_then(Value::as_mapping_mut)
    else {
        return 0;
    };

    for (path_key, path_item) in paths.iter_mut() {
        if !is_route(path_key) {
            continue;
        }
        let Some(ops) = path_item.as_mapping_mut() else {
            continue;
        };
        for verb in HTTP_VERBS {
            let Some(content) = ops
                .get_mut(Value::from(*verb))
                .and_then(Value::as_mapping_mut)
                .and_then(|op| op.get_mut(Value::from("requestBody")))
                .and_then(Value::as_mapping_mut)
                .and_then(|body| body.get_mut(Value::from("content")))
                .and_then(Value::as_mapping_mut)
            else {
                continue;
            };
            if content.len() <= 1 {
                continue;
            }
            let keep = if content.contains_key(Value::from("application/json")) {
                "application/json".to_string()
            } else {
                content
                    .keys()
                    .next()
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .expect("content has >1 entry")
            };
            content.retain(|k, _| k.as_str() == Some(keep.as_str()));
            collapsed += 1;
        }
    }
    collapsed
}

/// For each operation under `paths.*.<verb>.responses`, remove every entry
/// whose key is not a 2xx status code or the literal `default`. Returns the
/// total count of removed entries across the document.
///
/// Rationale: progenitor asserts that both the success and error response
/// sets have at most one distinct body type. TaskFast endpoints declare
/// multiple distinct error shapes (`Error`, `ValidationError`, feature-specific
/// failure envelopes). Surfacing those as typed variants in the generated
/// client is not the generator's job here — `taskfast-client::errors::Error`
/// reconstructs error semantics from the raw response body. Dropping non-2xx
/// response definitions short-circuits the assertion without hiding anything
/// the client layer doesn't already re-implement.
fn strip_non_success_responses(doc: &mut Value) -> usize {
    let mut removed = 0usize;
    let Some(paths) = doc
        .as_mapping_mut()
        .and_then(|m| m.get_mut(Value::from("paths")))
        .and_then(Value::as_mapping_mut)
    else {
        return 0;
    };

    for (path_key, path_item) in paths.iter_mut() {
        if !is_route(path_key) {
            continue;
        }
        let Some(ops) = path_item.as_mapping_mut() else {
            continue;
        };
        for verb in HTTP_VERBS {
            let Some(op) = ops.get_mut(Value::from(*verb)) else {
                continue;
            };
            let Some(responses) = op
                .as_mapping_mut()
                .and_then(|m| m.get_mut(Value::from("responses")))
                .and_then(Value::as_mapping_mut)
            else {
                continue;
            };

            let to_remove: Vec<Value> = responses
                .iter()
                .filter_map(|(k, _)| {
                    let key = k.as_str()?;
                    if is_success_or_default(key) {
                        None
                    } else {
                        Some(k.clone())
                    }
                })
                .collect();
            for k in to_remove {
                if responses.remove(&k).is_some() {
                    removed += 1;
                }
            }
        }
    }
    removed
}

fn is_route(key: &Value) -> bool {
    key.as_str().is_some_and(|key| key.starts_with('/'))
}

fn is_success_or_default(code: &str) -> bool {
    if code == "default" {
        return true;
    }
    // 2XX ranges (e.g. "2XX") and explicit codes 200..=299.
    match code.chars().next() {
        Some('2') => true,
        _ => false,
    }
}

fn operation_has_multipart(op: &Value) -> bool {
    let Some(body) = op
        .as_mapping()
        .and_then(|m| m.get(Value::from("requestBody")))
    else {
        return false;
    };
    let Some(content) = body
        .as_mapping()
        .and_then(|m| m.get(Value::from("content")))
        .and_then(Value::as_mapping)
    else {
        return false;
    };
    let keys: Vec<&str> = content.keys().filter_map(Value::as_str).collect();
    keys.contains(&"multipart/form-data")
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE_SPEC: &str = r#"
openapi: 3.0.0
info:
  title: test
  version: 0.0.0
paths:
  /foo:
    get:
      responses:
        '200':
          description: ok
        '404':
          description: not found
          content:
            application/json:
              schema:
                $ref: '#/components/schemas/WalletBalanceNotFoundError'
        '503':
          description: unavailable
          content:
            application/json:
              schema:
                $ref: '#/components/schemas/Error'
components:
  schemas:
    Error:
      type: object
      required:
        - error
        - message
      properties:
        error:
          type: string
          description: Error code
        message:
          type: string
          description: Human message
    WalletBalanceNotFoundError:
      type: object
      required:
        - error
        - message
      properties:
        error:
          type: string
          description: Error code
          example: "wallet_not_applicable"
        message:
          type: string
          description: Human message
          example: "not a tempo agent"
    Untouched:
      type: object
"#;

    #[test]
    fn missing_error_schema_is_error() {
        let bad = BASE_SPEC.replace("Error:", "NotError:");
        let err = normalize_spec(bad.as_str(), &[]).unwrap_err();
        assert!(format!("{err:#}").contains("canonical schema `Error` not found"));
    }

    const MULTIPART_SPEC: &str = r#"
openapi: 3.0.0
info: { title: test, version: 0.0.0 }
paths:
  /upload:
    post:
      operationId: uploadThing
      requestBody:
        required: true
        content:
          multipart/form-data:
            schema:
              type: object
              required: [file]
              properties:
                file: { type: string, format: binary }
      responses:
        '201': { description: ok }
    get:
      operationId: listThings
      responses:
        '200': { description: ok }
  /json_only:
    post:
      operationId: postJsonThing
      requestBody:
        required: true
        content:
          application/json:
            schema: { type: object }
      responses:
        '201': { description: ok }
components:
  schemas:
    Error:
      type: object
      required: [error, message]
      properties:
        error: { type: string }
        message: { type: string }
"#;

    #[test]
    fn non_success_responses_are_stripped() {
        let (out, report) = normalize_spec(BASE_SPEC, &[]).unwrap();
        // BASE_SPEC has one op with 200/404/503 — 404 and 503 must go.
        assert_eq!(report.error_responses_stripped, 2);
        // The success code survives.
        assert!(out.contains("'200':"));
        // Error codes are gone.
        assert!(!out.contains("'404':"), "404 not stripped:\n{out}");
        assert!(!out.contains("'503':"), "503 not stripped:\n{out}");
    }

    #[test]
    fn multi_media_request_body_collapses_to_json() {
        const SPEC: &str = r#"
openapi: 3.0.0
info: { title: test, version: 0.0.0 }
paths:
  /oauth2/token:
    post:
      operationId: oauthToken
      requestBody:
        required: true
        content:
          application/json:
            schema: { $ref: '#/components/schemas/Tok' }
          application/x-www-form-urlencoded:
            schema: { $ref: '#/components/schemas/Tok' }
      responses:
        '200': { description: ok }
  /forms:
    post:
      operationId: formOnly
      requestBody:
        content:
          application/x-www-form-urlencoded:
            schema: { type: object }
          text/plain:
            schema: { type: string }
      responses:
        '200': { description: ok }
components:
  schemas:
    Error:
      type: object
      required: [error, message]
      properties:
        error: { type: string }
        message: { type: string }
    Tok:
      type: object
"#;
        let (out, report) = normalize_spec(SPEC, &[]).unwrap();
        // Both multi-media request bodies collapse to a single type.
        assert_eq!(report.request_media_collapsed, 2);
        // oauthToken: JSON preferred — exactly one json media type remains
        // (its form variant is gone).
        assert_eq!(
            out.matches("application/json:").count(),
            1,
            "expected oauth body kept as json:\n{out}"
        );
        // formOnly: no JSON, so the first declared type (form) wins and the
        // text/plain variant is dropped.
        assert_eq!(
            out.matches("application/x-www-form-urlencoded:").count(),
            1,
            "expected form-only body kept as form-urlencoded:\n{out}"
        );
        assert!(
            !out.contains("text/plain"),
            "lower-priority text/plain variant not collapsed:\n{out}"
        );
    }

    #[test]
    fn multipart_only_operation_is_stripped() {
        let (out, report) = normalize_spec(MULTIPART_SPEC, &[]).unwrap();
        assert_eq!(report.stripped_operations, vec!["uploadThing".to_string()]);
        assert!(!out.contains("uploadThing"), "uploadThing not stripped");
        // Siblings untouched.
        assert!(out.contains("listThings"), "sibling GET removed by mistake");
        assert!(
            out.contains("postJsonThing"),
            "JSON-only POST removed by mistake"
        );
        // The path entry itself survives because listThings still lives there.
        assert!(out.contains("/upload:"));
    }

    const NULL_VARIANT_SPEC: &str = r#"
openapi: 3.0.0
info: { title: test, version: 0.0.0 }
paths:
  /thing:
    get:
      responses:
        '200':
          description: ok
          content:
            application/json:
              schema:
                oneOf:
                  - { type: object, properties: { name: { type: string } } }
                  - { type: "null" }
components:
  schemas:
    Error:
      type: object
      required: [error, message]
      properties:
        error: { type: string }
        message: { type: string }
    Nullable:
      anyOf:
        - { type: integer }
        - { type: "null", description: "explicit absence" }
    AllNull:
      oneOf:
        - { type: "null" }
        - { type: "null" }
    Untouched:
      oneOf:
        - { type: integer }
        - { type: string }
"#;

    #[test]
    fn null_type_variants_are_stripped_and_counted() {
        let (out, report) = normalize_spec(NULL_VARIANT_SPEC, &[]).unwrap();
        // 1 in /thing oneOf + 1 in Nullable.anyOf + 2 in AllNull.oneOf = 4.
        assert_eq!(report.null_variants_stripped, 4);

        // Surviving variants kept.
        assert!(out.contains("Nullable:"));
        assert!(out.contains("Untouched:"));
        // Sibling keys (description) on a null-type variant don't shield it.
        assert!(
            !out.contains("explicit absence"),
            "null variant with sibling description not stripped:\n{out}"
        );
        // Untouched non-null oneOf preserved verbatim.
        assert!(
            out.contains("Untouched:") && out.matches("type: string").count() >= 2,
            "Untouched.oneOf altered:\n{out}"
        );
    }

    #[test]
    fn empty_oneof_after_strip_is_removed_outright() {
        let (out, _report) = normalize_spec(NULL_VARIANT_SPEC, &[]).unwrap();
        // AllNull had only null variants; the oneOf key must be gone, leaving
        // the (now-empty) schema definition without an invalid `oneOf: []`.
        // Find the AllNull block and assert no oneOf inside it.
        let idx = out.find("AllNull:").expect("AllNull schema present");
        let tail = &out[idx..];
        // Stop at the next sibling schema or end-of-doc.
        let block_end = tail[8..].find("\n    ").map_or(tail.len(), |n| n + 8);
        let block = &tail[..block_end];
        assert!(
            !block.contains("oneOf"),
            "empty oneOf not removed from AllNull:\n{block}"
        );
    }

    #[test]
    fn null_strip_is_idempotent() {
        let (out1, _) = normalize_spec(NULL_VARIANT_SPEC, &[]).unwrap();
        let (out2, report2) = normalize_spec(&out1, &[]).unwrap();
        assert_eq!(out1, out2);
        assert_eq!(report2.null_variants_stripped, 0);
    }

    #[test]
    fn response_enums_are_opened_but_request_enums_stay_typed() {
        const SPEC: &str = r#"
openapi: 3.0.0
info: { title: test, version: 0.0.0 }
paths:
  /thing:
    post:
      parameters:
        - { name: filter, in: query, schema: { type: string, enum: [known] } }
      requestBody:
        content:
          application/json:
            schema: { $ref: '#/components/schemas/Request' }
      responses:
        '200':
          description: ok
          content:
            application/json:
              schema: { $ref: '#/components/schemas/Response' }
        default:
          description: fallback
          content:
            application/json:
              schema: { type: string, enum: [fallback] }
        '400':
          description: bad request
          content:
            application/json:
              schema: { $ref: '#/components/schemas/Error' }
components:
  schemas:
    Error: { type: string, enum: [bad] }
    Request:
      type: object
      properties:
        kind: { type: string, enum: [known] }
        shared: { $ref: '#/components/schemas/Shared' }
    Shared: { type: string, enum: [known] }
    Response:
      allOf:
        - type: object
          properties:
            status: { type: string, enum: [active] }
            nullable_status: { type: string, nullable: true, enum: [active, null] }
            shared: { $ref: '#/components/schemas/Shared' }
            recursive: { $ref: '#/components/schemas/Response' }
            choices:
              oneOf:
                - { $ref: '#/components/schemas/Choice' }
                - { type: "null" }
            alternatives:
              anyOf:
                - { type: string, enum: [known] }
            list:
              type: array
              items: { $ref: '#/components/schemas/Choice' }
            map:
              type: object
              additionalProperties: { $ref: '#/components/schemas/Choice' }
            number: { type: integer, enum: [1, 2] }
    Choice: { type: string, enum: [known] }
"#;
        let (out, _) = normalize_spec(SPEC, &[]).unwrap();
        let doc: Value = serde_yaml::from_str(&out).unwrap();
        let schemas = &doc["components"]["schemas"];
        let properties = &schemas["Response"]["allOf"][0]["properties"];
        assert!(properties["status"].get("enum").is_none());
        assert!(properties["nullable_status"].get("enum").is_none());
        assert_eq!(properties["nullable_status"]["nullable"], Value::Bool(true));
        assert!(schemas["Request"]["properties"]["kind"]
            .get("enum")
            .is_some());
        assert!(doc["paths"]["/thing"]["post"]["parameters"][0]["schema"]
            .get("enum")
            .is_some());
        assert!(schemas["Shared"].get("enum").is_none());
        assert!(schemas["Choice"].get("enum").is_none());
        assert!(properties["alternatives"]["anyOf"][0].get("enum").is_none());
        assert!(properties["number"].get("enum").is_some());
        assert!(schemas["Error"].get("enum").is_some());
        assert!(
            doc["paths"]["/thing"]["post"]["responses"]["default"]["content"]["application/json"]
                ["schema"]
                .get("enum")
                .is_none()
        );
    }

    #[test]
    fn reusable_responses_follow_refs_without_opening_example_enums() {
        const SPEC: &str = r#"
openapi: 3.0.0
info: { title: test, version: 0.0.0 }
paths:
  /thing:
    get:
      responses:
        '2XX': { $ref: '#/components/responses/Thing' }
components:
  responses:
    Thing:
      description: ok
      content:
        application/json:
          schema: { $ref: '#/components/schemas/Thing~1Status~0' }
          example: { type: string, enum: [literal_payload] }
  schemas:
    Error: { type: object }
    Thing/Status~: { type: string, enum: [active] }
"#;
        let (out, report) = normalize_spec(SPEC, &[]).unwrap();
        let doc: Value = serde_yaml::from_str(&out).unwrap();
        assert!(doc["components"]["schemas"]["Thing/Status~"]
            .get("enum")
            .is_none());
        assert!(
            doc["components"]["responses"]["Thing"]["content"]["application/json"]["example"]
                .get("enum")
                .is_some()
        );
        assert_eq!(report.response_enums_stripped, 1);
    }

    #[test]
    fn response_required_is_relaxed_except_kept_and_request_fields() {
        const KEEP: &[(&str, &str)] = &[
            ("WebhookConfig", "url"),
            ("getStakeQuote.200", "required_amount"),
        ];
        const SPEC: &str = r#"
openapi: 3.0.0
info: { title: test, version: 0.0.0 }
paths:
  /hooks:
    put:
      requestBody:
        content:
          application/json:
            schema: { $ref: '#/components/schemas/Request' }
      responses:
        '200':
          description: ok
          content:
            application/json:
              schema: { $ref: '#/components/schemas/WebhookConfig' }
  /stake/quote:
    get:
      operationId: getStakeQuote
      responses:
        '200':
          description: ok
          content:
            application/json:
              schema:
                type: object
                required: [required_amount, currency]
                properties:
                  required_amount: { type: integer }
                  currency: { type: string }
components:
  schemas:
    Error: { type: object }
    Request:
      type: object
      required: [url]
      properties:
        url: { type: string }
    WebhookConfig:
      type: object
      required: [url, secret, nested]
      properties:
        url: { type: string }
        secret: { type: string }
        nested:
          type: object
          required: [inner]
          properties:
            inner: { type: string }
"#;
        let (out, report) = normalize_spec(SPEC, KEEP).unwrap();
        let doc: Value = serde_yaml::from_str(&out).unwrap();
        let schemas = &doc["components"]["schemas"];
        let required = |node: &Value| -> Vec<String> {
            node.get("required")
                .and_then(Value::as_sequence)
                .map_or_else(Default::default, |seq| {
                    seq.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
        };
        assert_eq!(required(&schemas["WebhookConfig"]), ["url"]);
        assert!(schemas["WebhookConfig"]["properties"]["nested"]
            .get("required")
            .is_none());
        assert_eq!(required(&schemas["Request"]), ["url"]);
        let quote = &doc["paths"]["/stake/quote"]["get"]["responses"]["200"]["content"]
            ["application/json"]["schema"];
        assert_eq!(required(quote), ["required_amount"]);
        // secret, nested, nested.inner, currency.
        assert_eq!(report.response_required_relaxed, 4);
        let (again, report) = normalize_spec(&out, KEEP).unwrap();
        assert_eq!(again, out);
        assert_eq!(report.response_required_relaxed, 0);
    }

    #[test]
    fn stale_keep_required_pair_is_an_error_naming_only_the_stale_pair() {
        let err =
            normalize_spec(RELAX_SPEC, &[("Reply", "id"), ("Reply", "renamed_field")]).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("\"renamed_field\""), "got: {msg}");
        assert!(
            !msg.contains("\"id\""),
            "reachable pair reported stale: {msg}"
        );
    }

    #[test]
    fn operation_shaped_extension_is_neither_reachable_nor_rewritten() {
        let ext = "  x-example:\n    get:\n      responses:\n        '200':\n          description: ext\n          content:\n            application/json:\n              schema: { $ref: '#/components/schemas/Request' }\n        '404': { description: ext }\n    post:\n      requestBody:\n        content:\n          multipart/form-data:\n            schema: { type: object }\n          application/json:\n            schema: { type: object }\n          text/plain:\n            schema: { type: string }\n      responses:\n        '201': { description: ext }\n";
        let spec = RELAX_SPEC.replacen("\npaths:\n", &format!("\npaths:\n{ext}"), 1);
        assert_ne!(spec, RELAX_SPEC);
        let err = normalize_spec(&spec, &[("Request", "url")]).unwrap_err();
        assert!(format!("{err:#}").contains("\"url\""), "got: {err:#}");
        let (out, report) = normalize_spec(&spec, &[("Reply", "id")]).unwrap();
        let before: Value = serde_yaml::from_str(&spec).unwrap();
        let after: Value = serde_yaml::from_str(&out).unwrap();
        assert_eq!(before["paths"]["x-example"], after["paths"]["x-example"]);
        assert_eq!(report.stripped_operations, Vec::<String>::new());
        assert_eq!(report.error_responses_stripped, 0);
        assert_eq!(report.request_media_collapsed, 0);
    }

    const COLLIDING_KEYS_SPEC: &str = r#"
openapi: 3.0.0
info: { title: test, version: 0.0.0 }
paths:
  /things:
    get:
      responses:
        '200':
          description: ok
          content:
            application/json:
              schema: { $ref: '#/components/schemas/Reply' }
  /details:
    get:
      responses:
        '200':
          description: ok
          content:
            application/json:
              schema: { $ref: '#/components/schemas/Reply.detail' }
components:
  schemas:
    Error: { type: object }
    Reply:
      type: object
      properties:
        detail:
          type: object
          required: [id]
          properties:
            id: { type: string }
    Reply.detail:
      type: object
      required: [id]
      properties:
        id: { type: string }
"#;

    #[test]
    fn keep_required_key_resolving_to_two_schemas_is_an_error() {
        let spec = COLLIDING_KEYS_SPEC;
        let err = normalize_spec(spec, &[("Reply.detail", "id")]).unwrap_err();
        assert!(
            format!("{err:#}").contains("\"Reply.detail\""),
            "got: {err:#}"
        );
        assert!(normalize_spec(spec, &[]).is_ok());
    }

    #[test]
    fn extra_response_format_does_not_make_a_declared_pair_ambiguous() {
        let spec = RELAX_SPEC.replacen(
            "              schema: { $ref: '#/components/schemas/Reply' }\n",
            "              schema: { $ref: '#/components/schemas/Reply' }\n          text/plain:\n            schema: { type: string }\n",
            1,
        );
        assert_ne!(spec, RELAX_SPEC);
        let (out, _) = normalize_spec(&spec, &[("Reply", "id")]).unwrap();
        assert!(out.contains("text/plain"));
    }

    #[test]
    fn best_effort_skips_missing_pairs_and_keeps_the_rest() {
        let keep = [("Reply", "id"), ("Reply", "absent"), ("Gone", "id")];
        assert!(normalize_spec(RELAX_SPEC, &keep).is_err());
        let (out, report) = normalize_spec_best_effort(RELAX_SPEC, &keep).unwrap();
        assert_eq!(
            report.skipped_keep_required,
            [
                ("Reply".to_owned(), "absent".to_owned()),
                ("Gone".to_owned(), "id".to_owned())
            ]
        );
        let doc: Value = serde_yaml::from_str(&out).unwrap();
        assert_eq!(doc["components"]["schemas"]["Reply"]["required"][0], "id");
    }

    #[test]
    fn best_effort_still_rejects_an_ambiguous_pair() {
        let err =
            normalize_spec_best_effort(COLLIDING_KEYS_SPEC, &[("Reply.detail", "id")]).unwrap_err();
        assert!(format!("{err:#}").contains("more than one"), "got: {err:#}");
    }

    const TWO_JSON_MEDIA: &str = "openapi: 3.0.0\ninfo: { title: t, version: 0.0.0 }\npaths:\n  /q:\n    get:\n      operationId: getQuote\n      responses:\n        '200':\n          description: ok\n          content:\n            application/json:\n              schema: { type: object, required: [n], properties: { n: { type: integer } } }\n            application/vnd.alt+json:\n              schema: { type: object, required: [n], properties: { n: { type: integer } } }\ncomponents:\n  schemas:\n    Error: { type: object }\n";

    #[test]
    fn only_the_selected_media_entry_counts_for_an_inline_keep_pair() {
        let (out, _) = normalize_spec(TWO_JSON_MEDIA, &[("getQuote.200", "n")]).unwrap();
        let doc: Value = serde_yaml::from_str(&out).unwrap();
        let content = &doc["paths"]["/q"]["get"]["responses"]["200"]["content"];
        assert_eq!(content["application/json"]["schema"]["required"][0], "n");
    }

    #[test]
    fn a_field_required_only_in_an_ignored_media_entry_is_not_kept() {
        let spec = TWO_JSON_MEDIA.replacen("required: [n], ", "", 1);
        let err = normalize_spec(&spec, &[("getQuote.200", "n")]).unwrap_err();
        assert!(format!("{err:#}").contains("\"n\""), "got: {err:#}");
    }

    fn media_spec(entries: &[(&str, bool)]) -> String {
        let content = entries
            .iter()
            .map(|(media, required)| {
                let req = if *required { "required: [n], " } else { "" };
                format!(
                    "            {media}:\n              schema: {{ type: object, {req}properties: {{ n: {{ type: integer }} }} }}\n"
                )
            })
            .collect::<Vec<_>>()
            .concat();
        format!("openapi: 3.0.0\ninfo: {{ title: t, version: 0.0.0 }}\npaths:\n  /q:\n    get:\n      operationId: getQuote\n      responses:\n        '200':\n          description: ok\n          content:\n{content}components:\n  schemas:\n    Error: {{ type: object }}\n")
    }

    #[test]
    fn parameterized_json_after_a_non_json_entry_is_the_selected_media() {
        let spec = media_spec(&[
            ("text/plain", false),
            ("'application/json; charset=utf-8'", true),
        ]);
        normalize_spec(&spec, &[("getQuote.200", "n")]).unwrap();
    }

    #[test]
    fn parameterized_json_before_exact_json_is_the_selected_media() {
        let spec = media_spec(&[
            ("'application/json; charset=utf-8'", true),
            ("application/json", false),
        ]);
        normalize_spec(&spec, &[("getQuote.200", "n")]).unwrap();
    }

    #[test]
    fn a_response_without_a_json_entry_selects_nothing() {
        let spec = media_spec(&[("text/plain", true)]);
        let err = normalize_spec(&spec, &[("getQuote.200", "n")]).unwrap_err();
        assert!(format!("{err:#}").contains("\"n\""), "got: {err:#}");
    }

    #[test]
    fn keep_required_pair_must_be_reachable_from_a_response() {
        let err = normalize_spec(RELAX_SPEC, &[("Request", "url")]).unwrap_err();
        assert!(format!("{err:#}").contains("Request"), "got: {err:#}");
    }

    #[test]
    fn kept_pair_stays_required_and_unkept_is_relaxed() {
        let (out, report) = normalize_spec(RELAX_SPEC, &[("Reply", "id")]).unwrap();
        let doc: Value = serde_yaml::from_str(&out).unwrap();
        assert_eq!(doc["components"]["schemas"]["Reply"]["required"][0], "id");
        assert_eq!(
            doc["components"]["schemas"]["Reply"]["required"]
                .as_sequence()
                .unwrap()
                .len(),
            1
        );
        assert_eq!(report.response_required_relaxed, 1);
        let (_, report) =
            normalize_spec(RELAX_SPEC, &[("Reply", "id"), ("Reply", "name")]).unwrap();
        assert_eq!(report.response_required_relaxed, 0);
    }

    #[test]
    fn rerun_with_the_same_keep_list_is_idempotent() {
        let keep: &[(&str, &str)] = &[("Reply", "id")];
        let (once, _) = normalize_spec(RELAX_SPEC, keep).unwrap();
        let (twice, report) = normalize_spec(&once, keep).unwrap();
        assert_eq!(once, twice);
        assert_eq!(report.response_required_relaxed, 0);
    }

    const RELAX_SPEC: &str = r#"
openapi: 3.0.0
info: { title: test, version: 0.0.0 }
paths:
  /things:
    post:
      requestBody:
        content:
          application/json:
            schema: { $ref: '#/components/schemas/Request' }
      responses:
        '200':
          description: ok
          content:
            application/json:
              schema: { $ref: '#/components/schemas/Reply' }
components:
  schemas:
    Error: { type: object }
    Request:
      type: object
      required: [url]
      properties:
        url: { type: string }
    Reply:
      type: object
      required: [id, name]
      properties:
        id: { type: string }
        name: { type: string }
"#;

    const CLOSED_OBJECT_SPEC: &str = r#"
openapi: 3.0.0
info:
  title: test
  version: 0.0.0
paths:
  /thing:
    get:
      responses:
        '200':
          description: ok
          content:
            application/json:
              schema:
                type: object
                additionalProperties: false
                properties:
                  id:
                    type: string
components:
  schemas:
    Error:
      type: object
      additionalProperties: false
      properties:
        error:
          type: string
    Open:
      type: object
      additionalProperties: true
"#;

    #[test]
    fn closed_objects_are_opened_everywhere() {
        let (out, _) = normalize_spec(CLOSED_OBJECT_SPEC, &[]).unwrap();
        assert!(
            !out.contains("additionalProperties: false"),
            "closed object survived:\n{out}"
        );
        assert!(
            out.contains("additionalProperties: true"),
            "non-false value must be left alone:\n{out}"
        );
    }

    #[test]
    fn get_error_ranges_are_stripped_case_insensitively() {
        let spec = "openapi: 3.0.0\ninfo: { title: test, version: 0.0.0 }\npaths:\n  /probe:\n    get:\n      operationId: rangeProbe\n      responses:\n        '200': { description: ok }\n        '4xx': { description: bodyless }\n        '5xx':\n          description: json\n          content:\n            application/json:\n              schema: { type: object }\ncomponents:\n  schemas:\n    Error: { type: object }\n";
        let (out, report) = normalize_spec(spec, &[]).unwrap();
        assert_eq!(report.error_responses_stripped, 2);
        let doc: Value = serde_yaml::from_str(&out).unwrap();
        let keys: Vec<&str> = doc["paths"]["/probe"]["get"]["responses"]
            .as_mapping()
            .unwrap()
            .keys()
            .filter_map(Value::as_str)
            .collect();
        assert_eq!(keys, ["200"]);
    }

    #[test]
    fn trace_response_schemas_are_opened_and_relaxed() {
        let spec = "openapi: 3.0.0\ninfo: { title: test, version: 0.0.0 }\npaths:\n  /probe:\n    trace:\n      operationId: traceProbe\n      responses:\n        '404': { description: nf }\n        '200':\n          description: ok\n          content:\n            application/json:\n              schema: { $ref: '#/components/schemas/Body' }\ncomponents:\n  schemas:\n    Error: { type: object }\n    Body:\n      type: object\n      required: [kind]\n      properties:\n        kind: { type: string, enum: [a, b] }\n";
        let (out, report) = normalize_spec(spec, &[]).unwrap();
        assert_eq!(report.error_responses_stripped, 1);
        assert_eq!(report.response_enums_stripped, 1);
        let doc: Value = serde_yaml::from_str(&out).unwrap();
        let body = &doc["components"]["schemas"]["Body"];
        assert!(body["properties"]["kind"].get("enum").is_none());
        assert!(body.get("required").is_none());
    }

    #[test]
    fn json_plus_multipart_operation_is_stripped() {
        let spec = BASE_SPEC.replacen(
            "    get:\n",
            "    post:\n      operationId: mixedUpload\n      requestBody:\n        content:\n          application/json:\n            schema: { type: object }\n          multipart/form-data:\n            schema: { type: object }\n",
            1,
        );
        let (out, report) = normalize_spec(&spec, &[]).unwrap();
        assert_eq!(report.stripped_operations, ["mixedUpload"]);
        assert!(!out.contains("mixedUpload"), "mixed op survived:\n{out}");
        assert_eq!(report.request_media_collapsed, 0);
    }

    const DATES: &str = r#"
openapi: 3.0.0
info: {title: t, version: 0.0.0}
paths:
  /q:
    get:
      parameters:
        - name: from
          in: query
          schema: {type: string, format: date}
      responses:
        '200':
          description: ok
          content:
            application/json:
              schema:
                type: array
                items: {type: string, format: date-time}
components:
  schemas:
    Error: {type: object, properties: {error: {type: string}}}
    Stamped:
      type: object
      properties:
        at: {type: string, format: date-time}
        on: {type: string, format: date}
        gone: {type: string, format: date-time, nullable: true}
        name: {type: string}
        shape:
          type: object
          default: {type: string, format: date}
          example: {type: string, format: date-time}
"#;

    fn ext_path(v: &Value) -> Option<&str> {
        v.get("x-rust-type")?.get("path")?.as_str()
    }

    #[test]
    fn normalize_spec_adds_no_rust_type_extension() {
        let (out, _) = normalize_spec(DATES, &[]).unwrap();
        assert!(!out.contains("x-rust-type"));
    }

    #[test]
    fn annotate_maps_dates_in_schema_positions_only() {
        let doc: Value = serde_yaml::from_str(&annotate_jiff_dates(DATES).unwrap()).unwrap();
        let props = &doc["components"]["schemas"]["Stamped"]["properties"];
        assert_eq!(ext_path(&props["at"]), Some("jiff::Timestamp"));
        assert_eq!(ext_path(&props["on"]), Some("jiff::civil::Date"));
        assert_eq!(ext_path(&props["name"]), None);
        let get = &doc["paths"]["/q"]["get"];
        assert_eq!(
            ext_path(&get["parameters"][0]["schema"]),
            Some("jiff::civil::Date")
        );
        let resp = &get["responses"]["200"]["content"]["application/json"]["schema"];
        assert_eq!(ext_path(&resp["items"]), Some("jiff::Timestamp"));
        assert_eq!(props["at"]["x-rust-type"]["version"], JIFF_MAJOR);
    }

    #[test]
    fn annotate_keeps_nullable_dates_nullable() {
        let doc: Value = serde_yaml::from_str(&annotate_jiff_dates(DATES).unwrap()).unwrap();
        let gone = &doc["components"]["schemas"]["Stamped"]["properties"]["gone"];
        assert_eq!(gone["nullable"], true);
        assert!(gone.get("x-rust-type").is_none());
        assert_eq!(ext_path(&gone["allOf"][0]), Some("jiff::Timestamp"));
    }

    #[test]
    fn annotate_leaves_literal_json_alone() {
        let doc: Value = serde_yaml::from_str(&annotate_jiff_dates(DATES).unwrap()).unwrap();
        let shape = &doc["components"]["schemas"]["Stamped"]["properties"]["shape"];
        assert_eq!(
            shape["default"],
            serde_yaml::from_str::<Value>("{type: string, format: date}").unwrap()
        );
        assert_eq!(
            shape["example"],
            serde_yaml::from_str::<Value>("{type: string, format: date-time}").unwrap()
        );
    }

    const POSITIONS: &str = r#"
openapi: 3.0.0
info: {title: t, version: 0.0.0}
paths:
  x-literal:
    get:
      responses:
        '200':
          description: extension, not a path
          content:
            application/json:
              schema: {type: string, format: date}
  /d:
    post:
      requestBody:
        content:
          multipart/form-data:
            schema: {type: object}
            encoding:
              file:
                headers:
                  x-sent-at:
                    schema: {type: string, format: date-time}
      responses:
        '204': {description: ok}
    get:
      responses:
        default:
          description: inline
          content:
            application/json:
              schema: {type: string, format: date}
        x-literal:
          description: extension, not a response
          content:
            application/json:
              schema: {type: string, format: date}
        '200':
          description: ok
          headers:
            x-deadline:
              schema: {type: string, format: date-time}
          links:
            next:
              operationId: getD
              requestBody: {schema: {type: string, format: date}}
              parameters:
                p: {type: string, format: date-time}
components:
  schemas:
    Error: {type: object, properties: {error: {type: string}}}
    Pick:
      type: object
      properties:
        one: {type: string, format: date, enum: ['2026-01-01', '2026-01-02']}
        two:
          type: string
          format: date
          nullable: true
          allOf:
            - {type: string, format: date, enum: ['2026-01-01', '2026-01-02']}
"#;

    fn positions() -> Value {
        serde_yaml::from_str(&annotate_jiff_dates(POSITIONS).unwrap()).unwrap()
    }

    #[test]
    fn a_response_named_default_is_a_response_not_a_keyword() {
        let doc = positions();
        let schema = &doc["paths"]["/d"]["get"]["responses"]["default"]["content"]
            ["application/json"]["schema"];
        assert_eq!(ext_path(schema), Some("jiff::civil::Date"));
    }

    #[test]
    fn a_header_named_like_an_extension_is_still_a_header() {
        let doc = positions();
        let header = &doc["paths"]["/d"]["get"]["responses"]["200"]["headers"]["x-deadline"];
        assert_eq!(ext_path(&header["schema"]), Some("jiff::Timestamp"));
    }

    #[test]
    fn link_literals_are_left_alone() {
        let doc = positions();
        let link = &doc["paths"]["/d"]["get"]["responses"]["200"]["links"]["next"];
        assert!(link["requestBody"]["schema"].get("x-rust-type").is_none());
        assert!(link["parameters"]["p"].get("x-rust-type").is_none());
    }

    #[test]
    fn extension_keys_under_paths_and_responses_are_left_alone() {
        let doc = positions();
        let path = &doc["paths"]["x-literal"]["get"]["responses"]["200"]["content"]
            ["application/json"]["schema"];
        assert!(path.get("x-rust-type").is_none());
        let resp = &doc["paths"]["/d"]["get"]["responses"]["x-literal"]["content"]
            ["application/json"]["schema"];
        assert!(resp.get("x-rust-type").is_none());
    }

    #[test]
    fn a_multipart_encoding_header_date_is_annotated() {
        let doc = positions();
        let header = &doc["paths"]["/d"]["post"]["requestBody"]["content"]["multipart/form-data"]
            ["encoding"]["file"]["headers"]["x-sent-at"];
        assert_eq!(ext_path(&header["schema"]), Some("jiff::Timestamp"));
    }

    fn annotated_schema(schema: &str) -> Value {
        let spec = format!(
            "openapi: 3.0.0\ninfo: {{title: t, version: 0.0.0}}\npaths: {{}}\ncomponents:\n  schemas:\n    S: {schema}\n"
        );
        let doc: Value = serde_yaml::from_str(&annotate_jiff_dates(&spec).unwrap()).unwrap();
        doc["components"]["schemas"]["S"].clone()
    }

    #[test]
    fn a_date_schema_with_any_constraint_is_left_whole() {
        for extra in [
            "enum: ['2026-01-01']",
            "enum: ['2026-01-01'], pattern: '^2026'",
            "allOf: [{enum: ['2026-01-01']}], minLength: 10",
            "allOf: [{type: string, format: date, enum: ['2026-01-01']}]",
            "allOf: [{$ref: '#/components/schemas/Days'}]",
            "oneOf: [{type: string}]",
            "anyOf: [{type: string}]",
            "not: {enum: ['2026-01-01']}",
            "$ref: '#/components/schemas/Days'",
        ] {
            for nullable in ["", ", nullable: true"] {
                let schema = format!("{{type: string, format: date{nullable}, {extra}}}");
                let out = annotated_schema(&schema);
                let want: Value = serde_yaml::from_str(&schema).unwrap();
                assert_eq!(out, want, "{schema} was rewritten");
            }
        }
    }

    #[test]
    fn a_standalone_date_constraint_fails_codegen_with_pointer_and_key() {
        for key in ["const: '2026-01-01'", "pattern: '^2026'", "minLength: 10"] {
            for nullable in ["", ", nullable: true"] {
                let spec = format!(
                    "openapi: 3.0.0\ninfo: {{title: t, version: 0.0.0}}\npaths: {{}}\ncomponents:\n  schemas:\n    S:\n      type: object\n      properties:\n        d: {{type: string, format: date{nullable}, {key}}}\n"
                );
                let err = annotate_jiff_dates(&spec).unwrap_err().to_string();
                let name = key.split(':').next().unwrap();
                assert!(
                    err.contains("/components/schemas/S/properties/d") && err.contains(name),
                    "{key}: {err}"
                );
            }
        }
    }

    #[test]
    fn xml_and_comment_do_not_stop_a_date_mapping_to_jiff() {
        for extra in ["xml: {name: deadline}", "$comment: note"] {
            let out = annotated_schema(&format!("{{type: string, format: date, {extra}}}"));
            assert_eq!(ext_path(&out), Some("jiff::civil::Date"), "{extra}");
        }
    }

    #[test]
    fn extension_keys_on_a_callback_object_are_left_alone() {
        let spec = "openapi: 3.0.0\ninfo: {title: t, version: 0.0.0}\npaths: {}\ncomponents:\n  callbacks:\n    Completed:\n      x-literal:\n        post:\n          parameters:\n            - {name: p, in: query, schema: {type: string, format: date}}\n      '{$request.body#/url}':\n        post:\n          parameters:\n            - {name: p, in: query, schema: {type: string, format: date}}\n";
        let doc: Value = serde_yaml::from_str(&annotate_jiff_dates(spec).unwrap()).unwrap();
        let cb = &doc["components"]["callbacks"]["Completed"];
        let schema = |item: &Value| item["post"]["parameters"][0]["schema"].clone();
        assert!(schema(&cb["x-literal"]).get("x-rust-type").is_none());
        assert_eq!(
            ext_path(&schema(&cb["{$request.body#/url}"])),
            Some("jiff::civil::Date")
        );
    }

    #[test]
    fn a_plain_date_with_annotations_is_still_annotated() {
        let out = annotated_schema(
            "{type: string, format: date, description: d, example: '2026-01-01', x-note: n}",
        );
        assert_eq!(ext_path(&out), Some("jiff::civil::Date"));
    }

    #[test]
    fn constrained_dates_are_not_annotated_and_keep_their_members() {
        let doc = positions();
        let props = &doc["components"]["schemas"]["Pick"]["properties"];
        assert!(props["one"].get("x-rust-type").is_none());
        let members = props["two"]["allOf"].as_sequence().unwrap();
        assert_eq!(members.len(), 1);
        assert!(members[0].get("enum").is_some());
        assert_eq!(props["two"]["type"], "string");
        assert_eq!(props["two"]["format"], "date");
    }
}
