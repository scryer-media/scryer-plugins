use super::*;
use std::fs;
use std::path::{Path, PathBuf};

const DIGEST: &str = "blake3:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

fn temp_context() -> (tempfile::TempDir, TaskContext) {
    let directory = tempfile::tempdir().expect("create fixture repository");
    let context = TaskContext {
        repo_root: directory.path().to_path_buf(),
    };
    (directory, context)
}

fn write_file(path: &Path, contents: impl AsRef<[u8]>) {
    fs::create_dir_all(path.parent().expect("fixture file has a parent"))
        .expect("create fixture directory");
    fs::write(path, contents).expect("write fixture file");
}

fn rule_pack_artifact(id: &str, version: &str) -> CatalogV3Artifact {
    let name = format!("{id}.min.json.zst");
    CatalogV3Artifact {
        url: format!("https://cdn.example.invalid/rule-packs/{version}/{name}"),
        mirror_urls: Vec::new(),
        signature_url: format!(
            "https://cdn.example.invalid/rule-packs/{version}/{name}.bundle.zst"
        ),
        signature_mirror_urls: Vec::new(),
        digests: vec![DIGEST.to_string()],
    }
}

fn historical_rule_pack(id: &str, version: &str) -> CatalogV3RulePackEntry {
    CatalogV3RulePackEntry {
        id: id.to_string(),
        name: format!("{id} name"),
        description: format!("{id} description"),
        author: "fixture".to_string(),
        releases: vec![CatalogV3RulePackRelease {
            version: version.to_string(),
            min_scryer_version: Some("0.20.0".to_string()),
            rule_pack_digests: vec![DIGEST.to_string()],
            rule_pack_bytes: Some(12),
            _customizable: true,
            artifacts: vec![rule_pack_artifact(id, version)],
        }],
    }
}

fn historical_plugin() -> CatalogV3PluginEntry {
    let artifact_name = "history.wasm.zst";
    CatalogV3PluginEntry {
        id: "historical-plugin".to_string(),
        name: "Historical plugin".to_string(),
        description: "Preserved fixture plugin history".to_string(),
        plugin_type: "indexer".to_string(),
        provider_type: "indexer".to_string(),
        publisher: "scryer".to_string(),
        support_tier: PluginSupportTier::Official,
        status: PluginCatalogStatus::Active,
        docs_url: "https://example.invalid/docs".to_string(),
        source_repo: "https://github.com/scryer-media/scryer-plugins".to_string(),
        required_signer: RequiredSignerV2 {
            github_repository: OFFICIAL_GITHUB_REPO.to_string(),
            github_workflow: Some("release.yml".to_string()),
        },
        releases: vec![CatalogV3Release {
            version: "0.4.0".to_string(),
            sdk_constraint: ">=1.0.0".to_string(),
            min_scryer_version: None,
            max_scryer_version: None,
            artifacts: vec![CatalogV3PluginArtifact {
                runtime: WasiTarget::Wasip1,
                required_features: Vec::new(),
                wasm_digests: vec![DIGEST.to_string()],
                bytes: 12,
                url: format!(
                    "https://cdn.example.invalid/plugins-v3/historical-plugin/v0.4.0/{artifact_name}"
                ),
                mirror_urls: Vec::new(),
                signature_url: format!(
                    "https://cdn.example.invalid/plugins-v3/historical-plugin/v0.4.0/{artifact_name}.bundle.zst"
                ),
                signature_mirror_urls: Vec::new(),
                digests: vec![DIGEST.to_string()],
            }],
        }],
    }
}

fn write_rule_pack_fixture(ctx: &TaskContext) {
    write_file(
        &ctx.path(RULE_PACK_SOURCE_MANIFEST),
        r#"{
  "rule_packs": [
    {
      "id": "selected-pack",
      "asset": "selected-pack.json",
      "distribution_base_url": "https://cdn.example.invalid/rule-packs",
      "min_scryer_version": "0.20.0"
    }
  ]
}
"#,
    );
    write_file(
        &ctx.repo_root.join("rule_packs/selected-pack.json"),
        r#"{
  "schema_version": 1,
  "id": "selected-pack",
  "name": "Selected pack",
  "description": "A tiny selected fixture pack.",
  "author": "fixture",
  "version": "1.1.0",
  "rules": [{"id": "fixture"}]
}
"#,
    );
    write_file(
        &ctx.path(CATALOG_V3_RELEASE_CONSTRAINTS),
        r#"{"release_constraints": []}"#,
    );
}

fn write_existing_catalog(ctx: &TaskContext) -> PathBuf {
    write_existing_catalog_with(ctx, historical_plugin())
}

fn write_existing_catalog_with(ctx: &TaskContext, plugin: CatalogV3PluginEntry) -> PathBuf {
    let existing = CatalogV3 {
        schema_version: CATALOG_V3_SCHEMA.to_string(),
        catalog_version: 7,
        plugins: vec![plugin],
        community_sources: Vec::new(),
        rule_packs: vec![
            historical_rule_pack("selected-pack", "1.0.0"),
            historical_rule_pack("unselected-pack", "0.5.0"),
        ],
    };
    validate_catalog_v3(&existing).expect("fixture baseline catalog is valid");
    let path = ctx.path("baseline/catalog-v3.json");
    write_file(
        &path,
        serde_json::to_vec_pretty(&existing).expect("serialize baseline catalog"),
    );
    path
}

fn pack_only_args(out: PathBuf, existing_catalog: Option<PathBuf>) -> CatalogPrepareV3Args {
    CatalogPrepareV3Args {
        out: Some(out),
        plugin_ids: Vec::new(),
        rule_pack_ids: vec!["selected-pack".to_string()],
        existing_catalog,
        prepared_plugin_root: None,
        allow_release_removals: Vec::new(),
        allow_selected_rebuild: false,
    }
}

#[test]
fn pack_only_prepare_merges_baseline_and_stages_only_selected_new_rule_pack() {
    let (_directory, ctx) = temp_context();
    write_rule_pack_fixture(&ctx);
    let baseline = write_existing_catalog(&ctx);
    let out = ctx.path("out");

    run_catalog_prepare_v3(&ctx, pack_only_args(out.clone(), Some(baseline)))
        .expect("pack-only prepare should not require plugin sources or an SDK manifest");

    let catalog = read_catalog_v3_from_path(&ctx, &out.join(CATALOG_V3_SNIPPET_JSON))
        .expect("read prepared catalog");
    assert_eq!(catalog.catalog_version, 8);
    assert_eq!(catalog.plugins.len(), 1);
    assert_eq!(catalog.plugins[0].id, "historical-plugin");
    assert_eq!(catalog.plugins[0].releases[0].version, "0.4.0");

    let selected = catalog
        .rule_packs
        .iter()
        .find(|pack| pack.id == "selected-pack")
        .expect("selected pack is present");
    assert_eq!(
        selected
            .releases
            .iter()
            .map(|release| release.version.as_str())
            .collect::<Vec<_>>(),
        vec!["1.1.0", "1.0.0"]
    );
    let unselected = catalog
        .rule_packs
        .iter()
        .find(|pack| pack.id == "unselected-pack")
        .expect("unselected historical pack is preserved");
    assert_eq!(unselected.releases[0].version, "0.5.0");

    let staged: Vec<CatalogV3Artifact> = serde_json::from_slice(
        &fs::read(out.join(PREPARED_RULE_PACK_ARTIFACTS))
            .expect("read staged selected rule-pack artifacts"),
    )
    .expect("parse staged selected rule-pack artifacts");
    assert_eq!(staged.len(), 2);
    assert!(staged.iter().all(|artifact| {
        artifact.url.contains("selected-pack") && artifact.url.contains("/v1.1.0/")
    }));
    assert!(
        !out.join(rule_pack_minified_json_file_name("unselected-pack"))
            .exists(),
        "unselected pack must not be staged"
    );
    assert!(
        !ctx.path("Cargo.toml").exists(),
        "fixture intentionally has no SDK or plugin Cargo manifest"
    );
}

/// A plugin every supported host can install, in two published versions.
fn installable_plugin() -> CatalogV3PluginEntry {
    let mut plugin = historical_plugin();
    let published = plugin.releases.remove(0);
    plugin.releases = ["1.1.0", "1.0.0"]
        .map(|version| {
            let mut release = published.clone();
            release.version = version.to_string();
            release.sdk_constraint = ">=3.0.0, <4.0.0".to_string();
            release.artifacts[0].runtime = WasiTarget::Wasip2;
            release
        })
        .to_vec();
    plugin
}

#[test]
fn prepare_accepts_a_release_cap_that_leaves_hosts_an_older_release() {
    let (_directory, ctx) = temp_context();
    write_rule_pack_fixture(&ctx);
    write_file(
        &ctx.path(CATALOG_V3_RELEASE_CONSTRAINTS),
        r#"{"release_constraints": [
  {"plugin_id": "historical-plugin", "version": "1.1.0", "max_scryer_version": "0.22.5"}
]}"#,
    );
    let baseline = write_existing_catalog_with(&ctx, installable_plugin());
    let out = ctx.path("out");

    run_catalog_prepare_v3(&ctx, pack_only_args(out.clone(), Some(baseline)))
        .expect("newer hosts still have 1.0.0");

    let catalog = read_catalog_v3_from_path(&ctx, &out.join(CATALOG_V3_SNIPPET_JSON))
        .expect("read prepared catalog");
    assert_eq!(
        catalog.plugins[0]
            .releases
            .iter()
            .map(|release| release.max_scryer_version.as_deref())
            .collect::<Vec<_>>(),
        vec![Some("0.22.5"), None]
    );
}

#[test]
fn prepare_refuses_to_strand_a_released_host_before_writing_the_catalog() {
    let (_directory, ctx) = temp_context();
    write_rule_pack_fixture(&ctx);
    write_file(
        &ctx.path(CATALOG_V3_RELEASE_CONSTRAINTS),
        r#"{"release_constraints": [
  {"plugin_id": "historical-plugin", "version": "1.1.0", "max_scryer_version": "0.22.5"},
  {"plugin_id": "historical-plugin", "version": "1.0.0", "max_scryer_version": "0.22.5"}
]}"#,
    );
    let baseline = write_existing_catalog_with(&ctx, installable_plugin());
    let out = ctx.path("out");

    let error = run_catalog_prepare_v3(&ctx, pack_only_args(out.clone(), Some(baseline)))
        .expect_err("hosts above the cap would have no release left");

    let error = error
        .downcast_ref::<catalog_compatibility::CatalogCompatibilityError>()
        .expect("the refusal is typed");
    assert!(error.violations.iter().all(|violation| matches!(
        violation,
        catalog_compatibility::CompatibilityViolation::HostStranded { .. }
    )));
    assert!(!out.join(CATALOG_V3_SNIPPET_JSON).exists());
}

#[test]
fn pack_only_prepare_requires_baseline_before_writing() {
    let (_directory, ctx) = temp_context();
    write_rule_pack_fixture(&ctx);
    let out = ctx.path("out");

    let error = run_catalog_prepare_v3(&ctx, pack_only_args(out.clone(), None))
        .expect_err("a selected pack update without a baseline must fail");

    assert!(error.to_string().contains("requires --existing-catalog"));
    assert!(
        !out.exists(),
        "baseline failure must happen before writing rule-pack or catalog artifacts"
    );
}

#[test]
fn rule_pack_customizable_defaults_to_true_and_is_omitted_from_catalog_output() {
    let (_directory, ctx) = temp_context();
    write_rule_pack_fixture(&ctx);

    let manifest = load_rule_pack_manifest(&ctx.path("rule_packs/selected-pack.json"))
        .expect("load legacy rule-pack manifest");
    assert!(manifest.customizable);

    let release = CatalogV3RulePackRelease {
        version: "1.0.0".to_string(),
        min_scryer_version: None,
        rule_pack_digests: vec![DIGEST.to_string()],
        rule_pack_bytes: Some(1),
        _customizable: true,
        artifacts: vec![rule_pack_artifact("selected-pack", "1.0.0")],
    };
    for customizable in [true, false] {
        let mut release = release.clone();
        release._customizable = customizable;
        let serialized = serde_json::to_value(&release).expect("serialize catalog release");
        assert!(serialized.get("customizable").is_none());

        // A republish must also clean releases read from an already broken catalog.
        let mut previous = serialized.clone();
        previous["customizable"] = serde_json::json!(customizable);
        let restored: CatalogV3RulePackRelease =
            serde_json::from_value(previous).expect("read previous catalog release");
        assert_eq!(restored._customizable, customizable);
        assert_eq!(
            serde_json::to_value(restored).expect("republish previous release"),
            serialized
        );
        let mut keys = serialized
            .as_object()
            .expect("release object")
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>();
        keys.sort_unstable();
        assert_eq!(
            keys,
            [
                "artifacts",
                "rule_pack_bytes",
                "rule_pack_digests",
                "version"
            ]
        );
    }
}

#[test]
fn rule_pack_customizable_false_stays_in_manifest_and_is_omitted_from_catalog() {
    let (_directory, ctx) = temp_context();
    write_rule_pack_fixture(&ctx);
    write_file(
        &ctx.path("rule_packs/selected-pack.json"),
        r#"{
  "schema_version": 1,
  "id": "selected-pack",
  "name": "Selected pack",
  "description": "A tiny selected fixture pack.",
  "author": "fixture",
  "version": "1.1.0",
  "customizable": false,
  "rules": [{"id": "fixture"}]
}
"#,
    );
    let manifest = load_rule_pack_manifest(&ctx.path("rule_packs/selected-pack.json"))
        .expect("read non-customizable signed-pack source");
    assert!(!manifest.customizable);
    let baseline = write_existing_catalog(&ctx);
    let out = ctx.path("out");

    run_catalog_prepare_v3(&ctx, pack_only_args(out.clone(), Some(baseline)))
        .expect("prepare catalog with non-customizable pack");

    let catalog = read_catalog_v3_from_path(&ctx, &out.join(CATALOG_V3_SNIPPET_JSON))
        .expect("read prepared catalog");
    let release = catalog
        .rule_packs
        .iter()
        .find(|pack| pack.id == "selected-pack")
        .expect("selected pack")
        .releases
        .iter()
        .find(|release| release.version == "1.1.0")
        .expect("selected pack release");
    assert!(release._customizable);
    let raw: serde_json::Value = serde_json::from_slice(
        &fs::read(out.join(CATALOG_V3_SNIPPET_JSON)).expect("read catalog JSON"),
    )
    .expect("decode catalog JSON");
    for pack in raw["rule_packs"].as_array().expect("rule packs") {
        for release in pack["releases"].as_array().expect("releases") {
            assert!(release.get("customizable").is_none());
        }
    }
}

#[test]
fn rule_pack_customizable_rejects_non_boolean_values() {
    let (_directory, ctx) = temp_context();
    write_file(
        &ctx.path("rule_packs/invalid.json"),
        r#"{
  "schema_version": 1,
  "id": "invalid",
  "name": "Invalid pack",
  "description": "Fixture",
  "author": "fixture",
  "version": "1.0.0",
  "customizable": "false",
  "rules": [{"id": "fixture"}]
}
"#,
    );

    let error = load_rule_pack_manifest(&ctx.path("rule_packs/invalid.json"))
        .expect_err("string customizable value must be rejected");
    assert!(format!("{error:#}").contains("invalid type"), "{error:#}");
}

#[test]
fn prepare_writes_only_the_modern_redirect_with_generation_mirrors() {
    let (_directory, ctx) = temp_context();
    write_rule_pack_fixture(&ctx);
    let baseline = write_existing_catalog(&ctx);
    let out = ctx.path("out");

    run_catalog_prepare_v3(&ctx, pack_only_args(out.clone(), Some(baseline)))
        .expect("prepare catalog");

    for legacy in [
        "catalog-v3.redirect.json",
        "catalog-v3.redirect.bundle.json",
    ] {
        assert!(!out.join(legacy).exists(), "{legacy} must not be produced");
    }
    assert!(!out.join("projections").exists());

    let redirect: CatalogV3Redirect = serde_json::from_slice(
        &fs::read(out.join(CATALOG_V3_MODERN_REDIRECT_JSON)).expect("read modern redirect"),
    )
    .expect("parse modern redirect");
    assert_eq!(redirect.catalog_version, 8);
    assert_eq!(redirect.artifacts.len(), 1);
    let rung = &redirect.artifacts[0];
    let master_name = url_file_name(&rung.url).expect("master file name");
    assert!(
        master_name.starts_with("catalog-v3.8."),
        "generation in the asset name: {master_name}"
    );
    let generation_tag = central_catalog_v3_generation_tag(8);
    assert_eq!(
        rung.mirror_urls,
        vec![github_release_asset_url(
            OFFICIAL_GITHUB_REPO,
            &generation_tag,
            &master_name
        )]
    );
    assert_eq!(
        rung.signature_mirror_urls,
        vec![github_release_asset_url(
            OFFICIAL_GITHUB_REPO,
            &generation_tag,
            &signature_bundle_file_name(&master_name)
        )]
    );
    assert!(generation_tag.ends_with("-g8"), "{generation_tag}");
    assert!(
        rung.mirror_urls[0].contains(&format!(
            "/releases/download/{}/",
            generation_tag.replace('/', "%2F")
        )),
        "tag slashes are percent-encoded: {}",
        rung.mirror_urls[0]
    );

    let staged: Vec<CatalogV3Artifact> = serde_json::from_slice(
        &fs::read(out.join(PREPARED_RULE_PACK_ARTIFACTS)).expect("read staged artifacts"),
    )
    .expect("parse staged artifacts");
    assert_eq!(staged.len(), 2);
    for artifact in &staged {
        let name = url_file_name(&artifact.url).expect("pack file name");
        assert_eq!(
            artifact.mirror_urls,
            vec![github_release_asset_url(
                OFFICIAL_GITHUB_REPO,
                &generation_tag,
                &name
            )]
        );
        assert_eq!(
            artifact.signature_mirror_urls,
            vec![github_release_asset_url(
                OFFICIAL_GITHUB_REPO,
                &generation_tag,
                &signature_bundle_file_name(&name)
            )]
        );
    }
}

#[test]
fn re_preparing_a_published_pack_release_keeps_its_published_mirrors() {
    let (_directory, ctx) = temp_context();
    write_rule_pack_fixture(&ctx);
    let baseline = write_existing_catalog(&ctx);
    let first = ctx.path("first");
    run_catalog_prepare_v3(&ctx, pack_only_args(first.clone(), Some(baseline)))
        .expect("first prepare");

    // Publish history as an older generation scheme would have written it.
    let mut published = read_catalog_v3_from_path(&ctx, &first.join(CATALOG_V3_SNIPPET_JSON))
        .expect("read first catalog");
    let old_mirror =
        "https://github.com/scryer-media/scryer-plugins/releases/download/catalog%2Fv3/x";
    for pack in &mut published.rule_packs {
        for release in &mut pack.releases {
            for artifact in &mut release.artifacts {
                artifact.mirror_urls = vec![old_mirror.to_string()];
                artifact.signature_mirror_urls = vec![format!("{old_mirror}.bundle.zst")];
            }
        }
    }
    let published_path = ctx.path("published/catalog-v3.json");
    write_file(
        &published_path,
        serde_json::to_vec_pretty(&published).expect("serialize published catalog"),
    );

    let second = ctx.path("second");
    run_catalog_prepare_v3(&ctx, pack_only_args(second.clone(), Some(published_path)))
        .expect("re-preparing an already published version is not a conflict");

    let catalog = read_catalog_v3_from_path(&ctx, &second.join(CATALOG_V3_SNIPPET_JSON))
        .expect("read second catalog");
    assert_eq!(catalog.catalog_version, 9);
    let release = catalog
        .rule_packs
        .iter()
        .find(|pack| pack.id == "selected-pack")
        .and_then(|pack| {
            pack.releases
                .iter()
                .find(|release| release.version == "1.1.0")
        })
        .expect("selected release");
    assert!(
        release
            .artifacts
            .iter()
            .all(|artifact| artifact.mirror_urls == vec![old_mirror.to_string()])
    );
    let staged: Vec<CatalogV3Artifact> = serde_json::from_slice(
        &fs::read(second.join(PREPARED_RULE_PACK_ARTIFACTS)).expect("read staged artifacts"),
    )
    .expect("parse staged artifacts");
    assert!(
        staged.is_empty(),
        "an already published release has nothing new to upload"
    );
}

#[test]
fn re_preparing_a_published_pack_release_with_different_bytes_still_fails() {
    let (_directory, ctx) = temp_context();
    write_rule_pack_fixture(&ctx);
    let baseline = write_existing_catalog(&ctx);
    let first = ctx.path("first");
    run_catalog_prepare_v3(&ctx, pack_only_args(first.clone(), Some(baseline)))
        .expect("first prepare");
    let published_path = first.join(CATALOG_V3_SNIPPET_JSON);

    write_file(
        &ctx.repo_root.join("rule_packs/selected-pack.json"),
        r#"{
  "schema_version": 1,
  "id": "selected-pack",
  "name": "Selected pack",
  "description": "A tiny selected fixture pack.",
  "author": "fixture",
  "version": "1.1.0",
  "rules": [{"id": "changed"}]
}
"#,
    );
    let error = run_catalog_prepare_v3(
        &ctx,
        pack_only_args(ctx.path("second"), Some(published_path)),
    )
    .expect_err("same version with different bytes must be rejected");
    assert!(error.to_string().contains("differs from published history"));
}
