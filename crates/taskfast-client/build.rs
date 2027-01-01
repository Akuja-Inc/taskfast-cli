// SPDX-License-Identifier: MIT
//! Generates the typed TaskFast client from `spec/openapi.yaml`.
//!
//! Pipeline:
//!   1. Read the authoritative spec (`openapi.yaml`, bundled into the crate
//!      for published builds — see `include` in Cargo.toml).
//!   2. Normalize in-memory via `taskfast_codegen::normalize_spec`, passing the
//!      crate-owned `keep_required.rs` list of response properties that stay
//!      required; everything else in a response becomes optional.
//!   3. Feed the normalized spec to `progenitor::Generator`.
//!   4. Write the rendered Rust to `$OUT_DIR/codegen.rs`; `src/lib.rs` uses
//!      `include!` to pull it into the crate.
//!
//! Spec resolution (works both in-tree and inside a published tarball):
//!   * in-tree workspace dev: `<manifest>/../../spec/openapi.yaml`
//!   * published package:    `<manifest>/openapi.yaml` (bundled via `include`)
//! The xtask/codegen library source intentionally does not rerun-if-changed —
//! it's a regular Rust dep and Cargo already tracks its compilation freshness.

use std::{env, fs, path::PathBuf};

fn main() {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    // Candidate spec locations, in priority order. The bundled copy
    // (`<manifest>/spec/openapi.yaml`) ships inside the published package so
    // `cargo publish` verification (which builds the tarball in isolation,
    // with no workspace root to walk up to) can still run codegen. The
    // workspace path is the dev/source-of-truth location used in-tree.
    let candidates = [
        manifest_dir.join("spec/openapi.yaml"), // bundled (published package)
        manifest_dir.join("../../spec/openapi.yaml"), // in-tree workspace
    ];
    let spec_path = candidates.iter().find(|p| p.exists()).unwrap_or_else(|| {
        panic!(
            "spec/openapi.yaml not found at any of: {}",
            candidates
                .iter()
                .map(|p| p.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        )
    });
    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
    let out_path = out_dir.join("codegen.rs");

    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed={}", spec_path.display());
    // Exported so tests can assert the generated file never drifts back to
    // chrono (see `generated_client_maps_dates_to_jiff` in src/lib.rs).
    println!(
        "cargo:rustc-env=TASKFAST_CODEGEN_PATH={}",
        out_path.display()
    );

    let raw = fs::read_to_string(spec_path)
        .unwrap_or_else(|e| panic!("read spec at {}: {e}", spec_path.display()));

    println!("cargo:rerun-if-changed=keep_required.rs");
    let keep_required: &[(&str, &str)] = include!("keep_required.rs");
    let mut sdk = generate(&raw, keep_required, RETIRED_BID_ORDER);
    install_webhook_decoder(&mut sdk);
    fs::write(&out_path, prettyplease::unparse(&sdk))
        .unwrap_or_else(|e| panic!("write codegen.rs at {}: {e}", out_path.display()));

    let fixture = prettyplease::unparse(&generate(DATE_FIXTURE, &[], "{}"));
    fs::write(out_dir.join("date_fixture.rs"), fixture)
        .unwrap_or_else(|e| panic!("write date_fixture.rs: {e}"));
    // Cargo's own answer for where this package's workspace lives (the package
    // itself when it is unpacked on its own); empty if Cargo cannot say.
    let workspace_root = std::process::Command::new(env::var_os("CARGO").unwrap_or("cargo".into()))
        .args(["locate-project", "--workspace", "--message-format", "plain"])
        .current_dir(&manifest_dir)
        .output()
        .ok()
        .filter(|out| out.status.success())
        .and_then(|out| String::from_utf8(out.stdout).ok())
        .and_then(|path| {
            PathBuf::from(path.trim())
                .parent()
                .map(|d| d.display().to_string())
        })
        .unwrap_or_default();
    println!("cargo:rustc-env=TASKFAST_WORKSPACE_ROOT={workspace_root}");
    println!(
        "cargo:rustc-env=TASKFAST_JIFF_MAJOR={}",
        taskfast_codegen::JIFF_MAJOR
    );
}

const RETIRED_BID_ORDER: &str = r#"
paths:
  /tasks/{task_id}/bid_order:
    put:
      requestBody:
        required: true
        content:
          application/json:
            schema: {$ref: '#/components/schemas/TaskBidOrderRequest'}
      responses:
        '200':
          description: Task detail with the updated bid order
          content:
            application/json:
              schema: {$ref: '#/components/schemas/TaskDetail'}
components:
  schemas:
    BidOrderInput:
      enum: [price_only, light, medium, strong, null]
    TaskBidOrderRequest:
      type: object
      additionalProperties: false
      required: [bid_order]
      properties:
        bid_order: {$ref: '#/components/schemas/EffectiveBidOrder'}
    TaskCreateRequest:
      properties:
        bid_order: {$ref: '#/components/schemas/BidOrderInput'}
    TaskEditRequest:
      properties:
        bid_order: {$ref: '#/components/schemas/BidOrderInput'}
    TaskDraftPrepareRequest:
      properties:
        bid_order: {$ref: '#/components/schemas/BidOrderInput'}
"#;

const DATE_FIXTURE: &str = r#"
openapi: 3.0.0
info: {title: fixture, version: 0.0.0}
paths:
  /probe:
    post:
      operationId: postProbe
      requestBody:
        required: true
        content:
          application/json:
            schema: {$ref: '#/components/schemas/DateProbe'}
      responses:
        '204': {description: ok}
  /constrained:
    post:
      operationId: postConstrained
      requestBody:
        required: true
        content:
          application/json:
            schema: {$ref: '#/components/schemas/ConstrainedDates'}
      responses:
        '204': {description: ok}
  /day:
    get:
      operationId: getDay
      responses:
        default:
          description: a day
          content:
            application/json:
              schema: {type: string, format: date}
components:
  schemas:
    Error: {type: object, properties: {error: {type: string}}}
    DateProbe:
      type: object
      required: [stamp, day, gone, pick]
      properties:
        stamp: {type: string, format: date-time}
        day: {type: string, format: date}
        gone: {type: string, format: date-time, nullable: true}
        pick: {type: string, format: date, enum: ['2026-01-01', '2026-01-02']}
    Days:
      type: string
      format: date
      enum: ['2026-01-01', '2026-01-02']
    ConstrainedDates:
      type: object
      required: [composed, viaRef, nullableMin, nullablePattern]
      properties:
        composed:
          type: string
          format: date
          allOf:
            - {type: string, format: date, enum: ['2026-01-01', '2026-01-02']}
        viaRef:
          type: string
          format: date
          allOf:
            - {$ref: '#/components/schemas/Days'}
        nullableMin:
          type: string
          format: date
          nullable: true
          minLength: 10
          allOf:
            - {type: string, format: date, nullable: true, enum: ['2026-01-01', '2026-01-02']}
        nullablePattern:
          type: string
          format: date
          nullable: true
          pattern: '^2026-01-0[12]$'
          allOf:
            - {type: string, format: date, nullable: true, enum: ['2026-01-01', '2026-01-02']}
"#;

fn merge(base: &mut serde_yaml::Value, overlay: serde_yaml::Value) {
    use serde_yaml::Value;
    match (base, overlay) {
        (Value::Mapping(base), Value::Mapping(overlay)) => {
            for (key, value) in overlay {
                merge(base.entry(key).or_insert(Value::Null), value);
            }
        }
        (base, overlay) => *base = overlay,
    }
}

fn generate(raw: &str, keep_required: &[(&str, &str)], overlay: &str) -> syn::File {
    let (normalized, _) = taskfast_codegen::normalize_spec(raw, keep_required)
        .unwrap_or_else(|e| panic!("normalize spec: {e:#}"));
    let mut doc: serde_yaml::Value =
        serde_yaml::from_str(&normalized).unwrap_or_else(|e| panic!("parse normalized spec: {e}"));
    let overlay = serde_yaml::from_str(overlay).unwrap_or_else(|e| panic!("parse overlay: {e}"));
    merge(&mut doc, overlay);
    let normalized =
        serde_yaml::to_string(&doc).unwrap_or_else(|e| panic!("write merged spec: {e}"));
    let normalized = taskfast_codegen::annotate_jiff_dates(&normalized)
        .unwrap_or_else(|e| panic!("annotate dates: {e:#}"));

    // progenitor consumes `openapiv3::OpenAPI`. It also accepts JSON via
    // serde_json::Value round-trip — cheapest path from our YAML normalizer
    // is YAML → Value → JSON value → OpenAPI, but we can also go
    // YAML → OpenAPI directly since serde_yaml implements Deserializer.
    let spec: openapiv3::OpenAPI = serde_yaml::from_str(&normalized)
        .unwrap_or_else(|e| panic!("parse normalized spec as OpenAPI: {e}"));

    // Request hooks are not generator settings in progenitor 0.17+: the
    // generated `api` module emits a no-op `impl ClientHooks<()> for &Client`,
    // and the hand-written `impl ClientHooks<()> for api::Client` in
    // crates/taskfast-client/src/corr.rs wins method resolution. That `post`
    // hands every response to `record_corr`, which stashes the server
    // `x-request-id` for the CLI trace (gh#85).
    //
    let mut settings = progenitor::GenerationSettings::default();
    settings.with_crate(
        "jiff",
        progenitor::CrateVers::parse(&format!("{}.0.0", taskfast_codegen::JIFF_MAJOR))
            .expect("valid version"),
        None,
    );
    let generator = progenitor::Generator::build(&settings, &spec)
        .unwrap_or_else(|e| panic!("progenitor build: {e}"));
    // 0.17 renders the whole SDK (client + `types`/`builder`/`prelude`
    // submodules) as one token stream; previously `generate_tokens(&spec)`.
    let tokens = generator.generate_sdk().into_stream();

    // Format via syn + prettyplease so the generated file is human-readable
    // when inspecting via `cargo expand` or target/.
    syn::parse2(tokens).unwrap_or_else(|e| panic!("parse generated tokens: {e}"))
}

fn install_webhook_decoder(sdk: &mut syn::File) {
    use syn::{parse_quote, Item};

    let types = sdk
        .items
        .iter_mut()
        .find_map(|item| match item {
            Item::Mod(module) if module.ident == "types" => module.content.as_mut(),
            _ => None,
        })
        .map(|(_, items)| items)
        .expect("generated types module");
    let (index, event) = types
        .iter_mut()
        .enumerate()
        .find_map(|(index, item)| match item {
            Item::Enum(event) if event.ident == "WebhookEvent" => Some((index, event)),
            _ => None,
        })
        .expect("generated WebhookEvent enum");
    let derives = event
        .attrs
        .iter_mut()
        .find(|attr| attr.path().is_ident("derive"))
        .expect("generated WebhookEvent derives");
    let mut paths = derives
        .parse_args_with(syn::punctuated::Punctuated::<syn::Path, syn::Token![,]>::parse_terminated)
        .expect("parse WebhookEvent derives");
    paths = paths
        .into_iter()
        .filter(|path| {
            path.segments
                .last()
                .is_none_or(|segment| segment.ident != "Deserialize")
        })
        .collect();
    *derives = parse_quote!(#[derive(#paths)]);

    let variants = &event.variants;
    let names: Vec<_> = variants.iter().map(|variant| &variant.ident).collect();
    let reader: Item = parse_quote! {
        #[derive(::serde::Deserialize)]
        #[serde(untagged, expecting = "data did not match any variant of untagged enum WebhookEvent")]
        enum WebhookEventWire {
            #[serde(deserialize_with = "read_named_auction")]
            NamedAuction(WebhookAuctionEnded),
            #variants
        }
    };
    let read_named_auction: Item = parse_quote! {
        fn read_named_auction<'de, D: ::serde::Deserializer<'de>>(
            deserializer: D,
        ) -> Result<WebhookAuctionEnded, D::Error> {
            let auction = <WebhookAuctionEnded as ::serde::Deserialize>::deserialize(deserializer)?;
            if auction.event.as_deref() == Some("auction_ended")
                && auction.timestamp.is_some()
                && auction.data.as_ref().is_some_and(|data| {
                    data.task_id.is_some()
                        && data.status.is_some()
                        && data.bid_count.is_some()
                        && data.bids_url.as_deref().is_some_and(|url| ::reqwest::Url::parse(url).is_ok())
                })
            {
                Ok(auction)
            } else {
                Err(::serde::de::Error::custom("expected a complete auction_ended notice"))
            }
        }
    };
    let deserialize: Item = parse_quote! {
        impl<'de> ::serde::Deserialize<'de> for WebhookEvent {
            fn deserialize<D: ::serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                match WebhookEventWire::deserialize(deserializer)? {
                    WebhookEventWire::NamedAuction(auction) => Ok(Self::AuctionEnded(auction)),
                    #(WebhookEventWire::#names(value) => Ok(Self::#names(value)),)*
                }
            }
        }
    };
    let insert_at = index + 1;
    types.splice(
        insert_at..insert_at,
        [reader, read_named_auction, deserialize],
    );
}
