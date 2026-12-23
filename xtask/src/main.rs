use anyhow::{Context, Result, anyhow, bail};
use clap::{Args, Parser, Subcommand, ValueEnum};
mod catalog_publish;
#[cfg(test)]
mod catalog_publish_tests;
mod client_strata;
mod component_descriptor;
mod json_guard;
mod plugin_new;
#[cfg(test)]
mod rule_pack_publication_tests;
#[cfg(test)]
mod rule_pack_upload_tests;
use client_strata::{TARGET_WASIP1, TARGET_WASIP2};
use scryer_plugin_sdk::{
    EXPORT_DESCRIBE, PluginDescriptor, ProviderDescriptor, SDK_VERSION,
    host_version_matches_constraint, plugin_descriptor_sdk_constraint,
    validate_plugin_descriptor_host_permissions, validate_plugin_descriptor_sdk_contract,
};
use semver::Version;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::env;
use std::ffi::OsStr;
use std::fs;
use std::io::BufWriter;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};
use toml_edit::{DocumentMut, value};

const BLUE: &str = "\x1b[0;34m";
const GREEN: &str = "\x1b[0;32m";
const YELLOW: &str = "\x1b[1;33m";
const BOLD: &str = "\x1b[1m";
const RESET: &str = "\x1b[0m";
/// The one target this repository builds. Every plugin family ships a WASI
/// Preview 2 component; there is no Preview 1 build path left anywhere in the
/// tooling.
const COMPONENT_WASM_TARGET: &str = TARGET_WASIP2;
/// Artifact `runtime` values a published catalog document may legally carry.
///
/// `wasm32-wasip1` is here as a *historical wire value*, not a build target:
/// releases published before the component cut (and the retired plugins capped
/// at Scryer 0.18.21) still carry those rows, and validating the master catalog
/// has to keep accepting them.
const CATALOG_ARTIFACT_RUNTIMES: [&str; 2] = [TARGET_WASIP1, TARGET_WASIP2];
#[allow(dead_code)]
const CATALOG_V2_SCHEMA: &str = "scryer.plugin.catalog.v2";
const CHILD_CATALOG_V2_SCHEMA: &str = "scryer.plugin.child_catalog.v2";
const CATALOG_V3_SCHEMA: &str = "scryer.plugin.catalog.v3";
const CATALOG_V3_REDIRECT_SCHEMA: &str = "scryer.plugin.catalog.v3.redirect";
const PLUGIN_MANIFEST_SCHEMA: &str = "scryer.plugin.v1";
const PLUGIN_DESCRIPTOR_CUSTOM_SECTION_V1: &str = "scryer.plugin-descriptor.v1";
const PLUGIN_DESCRIPTOR_CUSTOM_SECTION_PREFIX: &str = "scryer.plugin-descriptor.";
const PLUGIN_DESCRIPTOR_CUSTOM_SECTION_MAX_BYTES: usize = 1024 * 1024;
const ZSTD_LEVEL: &str = "-19";
const BOUNDED_TASK_CONCURRENCY: usize = 8;
const SHORT_CATALOG_HASH_LEN: usize = 12;
const OFFICIAL_GITHUB_REPO: &str = "scryer-media/scryer-plugins";
const DEFAULT_OFFICIAL_RELEASE_WORKFLOW: &str = ".github/workflows/release-plugin-v3.yml";
const OFFICIAL_RELEASE_WORKFLOW_ENV: &str = "SCRYER_OFFICIAL_RELEASE_WORKFLOW_PATH";
const OFFICIAL_PLUGIN_RELEASE_TAG_PREFIX_ENV: &str = "SCRYER_OFFICIAL_PLUGIN_RELEASE_TAG_PREFIX";
const DEFAULT_OFFICIAL_PLUGIN_RELEASE_TAG_PREFIX: &str = "plugins-v3";
const RELEASE_SOURCE_ROOT_ENV: &str = "SCRYER_PLUGIN_RELEASE_SOURCE_ROOT";
/// Point every cargo invocation at a checkout of `scryer-plugin-sdk` on disk.
///
/// The fleet resolves the SDK from a git source, so the override is injected as
/// `--config patch."<git url>".scryer-plugin-sdk.path="…"` — a `[patch.crates-io]`
/// entry would silently do nothing. The git URL is read from `xtask/Cargo.toml`,
/// which is the same declaration every plugin manifest mirrors; when xtask is
/// back on a published version the override falls back to patching crates.io.
const SDK_LOCAL_OVERRIDE_ENV: &str = "SCRYER_PLUGIN_SDK_LOCAL_PATH";
const CENTRAL_CATALOG_RELEASE_TAG: &str = "catalog/v2";
const DEFAULT_CENTRAL_CATALOG_V3_RELEASE_TAG: &str = "catalog/v3";
const CENTRAL_CATALOG_V3_RELEASE_TAG_ENV: &str = "SCRYER_CATALOG_V3_RELEASE_TAG";
/// Prefix of the per-generation release that mirrors one generation's hashed
/// assets on GitHub. Defaults to `<redirect release tag>-g`, so the tag for
/// generation 812 is `catalog/v3-g812`. It cannot nest under the redirect tag
/// (`catalog/v3/g812`): git refuses a ref below an existing ref of the same
/// name.
const CENTRAL_CATALOG_V3_GENERATION_TAG_PREFIX_ENV: &str =
    "SCRYER_CATALOG_V3_GENERATION_TAG_PREFIX";
/// Names the generation release outright, overriding the prefix. The release
/// workflows set it to their signed `plugins-v3/release/*` trigger tag, so the
/// generation release sits on a tag an operator signed and GitHub verified
/// instead of one the release API would create.
const CENTRAL_CATALOG_V3_GENERATION_RELEASE_TAG_ENV: &str =
    "SCRYER_CATALOG_V3_GENERATION_RELEASE_TAG";
const DEFAULT_CENTRAL_CATALOG_V3_PATH_PREFIX: &str = "catalog/v3";
const CENTRAL_CATALOG_V3_PATH_PREFIX_ENV: &str = "SCRYER_CATALOG_V3_PATH_PREFIX";
const CATALOG_V2_BASE_SDK_VERSION: &str = "1.5.0";
const RULE_PACK_SOURCE_MANIFEST: &str = "rule_packs/manifest.json";
const COMMUNITY_CATALOG_V3_MANIFEST: &str = "catalog/community-v3.toml";
const CATALOG_PRETTY_JSON: &str = "catalog-v2.json";
const CATALOG_MINIFIED_JSON: &str = "catalog-v2.min.json";
const CATALOG_MINIFIED_ZST: &str = "catalog-v2.min.json.zst";
const CATALOG_V3_SNIPPET_JSON: &str = "catalog-v3.json";
const CATALOG_V3_MINIFIED_JSON: &str = "catalog-v3.min.json";
const CATALOG_V3_MINIFIED_ZST: &str = "catalog-v3.min.json.zst";
const CATALOG_V3_RELEASE_CONSTRAINTS: &str = "catalog-v3-release-constraints.json";
const PREPARED_RULE_PACK_ARTIFACTS: &str = "prepared-rule-pack-artifacts.json";
/// The only redirect supported clients read. The legacy positional ladder
/// (`catalog-v3.redirect.json`) is no longer published; see `client_strata`.
const CATALOG_V3_MODERN_REDIRECT_JSON: &str = "catalog-v3.modern.redirect.json";
const R2_ACCOUNT_ID_ENV: &str = "CF_ACCOUNT_ID";
const R2_ACCOUNT_ID_ENV_LEGACY: &str = "CF_R2_ACCOUNT_ID";
const R2_BUCKET_ENV: &str = "CF_R2_BUCKET_ID";
const R2_BUCKET_ENV_LEGACY: &str = "CF_R2_BUCKET";
const R2_ACCESS_KEY_ID_ENV: &str = "CF_R2_ACCESS_KEY_ID";
const R2_SECRET_ACCESS_KEY_ENV: &str = "CF_R2_SECRET_ACCESS_KEY";
const R2_UPLOAD_ENDPOINT_ENV: &str = "CF_JURISDICTION_URL";
const R2_PUBLIC_BASE_URL_ENV: &str = "CF_R2_PUBLIC_BASE_URL";
const DEFAULT_R2_PUBLIC_BASE_URL: &str = "https://cdn.scryer.media/scryer";
const BROTLI_QUALITY: u32 = 11;
const BROTLI_LGWIN: u32 = 24;
const ENHANCED_SYNC_FFMPEG_VENDOR_DIR: &str = "subtitles/enhanced-sync/vendor/ffmpeg";
const ENHANCED_SYNC_FFMPEG_VENDOR_ARCHIVE: &str = "source.tar.zst";
const ENHANCED_SYNC_FFMPEG_VENDOR_METADATA: &str = "SCRYER_VENDOR_METADATA";
const ENHANCED_SYNC_LIBFVAD_VENDOR_DIR: &str = "subtitles/enhanced-sync/vendor/libfvad";
const ENHANCED_SYNC_LIBFVAD_VENDOR_ARCHIVE: &str = "source.tar.zst";
const ENHANCED_SYNC_LIBFVAD_VENDOR_METADATA: &str = "SCRYER_VENDOR_METADATA";
const CARDIGANN_PLUGIN_DIR: &str = "indexers/cardigann-engine";
const CARDIGANN_DEFINITION_INDEX_ASSET: &str =
    "indexers/cardigann-engine/known_cardigann_definitions.v1.jsonl";
const CARDIGANN_DEFINITION_BODIES_ASSET: &str =
    "indexers/cardigann-engine/known_cardigann_definitions.v1.bodies.jsonl";
const CARDIGANN_GATE_TEST: &str = "gate::tests::writes_definition_gate_report";
const CARDIGANN_GATE_SOURCE_DIR_ENV: &str = "CARDIGANN_GATE_SOURCE_DIR";
const CARDIGANN_GATE_INDEX_OUT_ENV: &str = "CARDIGANN_GATE_INDEX_OUT";
const CARDIGANN_GATE_BODIES_OUT_ENV: &str = "CARDIGANN_GATE_BODIES_OUT";
const CARDIGANN_GATE_REPORT_OUT_ENV: &str = "CARDIGANN_GATE_REPORT_OUT";
const FFMPEG_VENDOR_PATHS: &[&str] = &[
    "COPYING.LGPLv2.1",
    "LICENSE.md",
    "Makefile",
    "RELEASE",
    "compat",
    "configure",
    "doc",
    "ffbuild",
    "fftools",
    "libavcodec",
    "libavdevice",
    "libavfilter",
    "libavformat",
    "libavutil",
    "libswresample",
    "tests",
    "tools",
];
const LIBFVAD_VENDOR_PATHS: &[&str] = &[
    "AUTHORS",
    "LICENSE",
    "PATENTS",
    "README.md",
    "include",
    "src",
];
/// Advisories `cargo xtask ci audit` waives across every crate it audits.
///
/// Empty on purpose. The previous entries were all Wasmtime 47 advisories,
/// and every lockfile in the fleet (plugins and `xtask`) now resolves Wasmtime
/// 48.0.1, so a clean `cargo audit` needs no waivers. Add an entry only with
/// the advisory id, the crate it covers, and why it cannot be upgraded.
const AUDIT_IGNORE_ADVISORIES: &[&str] = &[];

#[derive(Clone)]
struct RustupToolchain {
    rustup: PathBuf,
    toolchain: String,
}

fn repo_root() -> PathBuf {
    if let Ok(path) = env::var(RELEASE_SOURCE_ROOT_ENV) {
        let trimmed = path.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("xtask has a repo root parent")
        .to_path_buf()
}

#[derive(Parser)]
#[command(name = "cargo xtask")]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    Doctor,
    Ci(CiArgs),
    Release(ReleaseArgs),
    ReleaseMany(ReleaseManyArgs),
    ReleaseChanged(ReleaseChangedArgs),
    ReleasePublishTags(ReleasePublishTagsArgs),
    Plugin(PluginArgs),
    Ffmpeg(FfmpegArgs),
    Vad(VadArgs),
    Sdk(SdkArgs),
    Pdk(PdkArgs),
    Official(OfficialArgs),
    Catalog(CatalogArgs),
    Community(CommunityArgs),
    Cardigann(CardigannArgs),
}

#[derive(Args, Clone, Default)]
struct ReleaseOptions {
    #[arg(long, conflicts_with_all = ["minor", "patch", "version"])]
    major: bool,
    #[arg(long, conflicts_with_all = ["major", "patch", "version"])]
    minor: bool,
    #[arg(long, conflicts_with_all = ["major", "minor", "version"])]
    patch: bool,
    #[arg(long)]
    dry_run: bool,
    #[arg(long, help = "Prepare a release bump on a clean release/* branch")]
    prepare: bool,
    #[arg(long)]
    version: Option<String>,
}

#[derive(Args)]
struct ReleasePublishTagsArgs {
    #[arg(
        long,
        value_name = "REF",
        help = "Publish one plugin's manifest version from a signed ancestor included in the merged main PR (same as --plugin-source PLUGIN_ID=REF)"
    )]
    maintenance_ref: Option<String>,
    #[arg(long)]
    pr: u64,
    #[arg(
        long,
        help = "Resume signed tags for exactly one rule pack, or exactly one plugin, at the same merged commit"
    )]
    resume: bool,
    #[arg(
        long = "plugin-id",
        help = "Publish only this plugin id; repeat for multiple plugins"
    )]
    plugin_ids: Vec<String>,
    #[arg(
        long = "plugin-source",
        value_name = "PLUGIN_ID=REF",
        help = "Publish this plugin's manifest version from REF, a signed commit included in the merged main PR, with the trigger's own xtask; repeat per line to publish, and combine with --plugin-id to publish the HEAD line of the same plugin in the same trigger"
    )]
    plugin_sources: Vec<String>,
    #[arg(
        long = "rule-pack-id",
        help = "Publish only this rule-pack id; repeat for multiple packs"
    )]
    rule_pack_ids: Vec<String>,
    #[arg(
        long,
        value_name = "REF",
        help = "Publish only the central catalog using plugin release tags at REF"
    )]
    catalog_only_from: Option<String>,
}

#[derive(Args)]
struct ReleaseChangedArgs {
    #[command(flatten)]
    options: ReleaseOptions,
}

#[derive(Args)]
struct ReleaseArgs {
    plugin_name: String,
    #[command(flatten)]
    options: ReleaseOptions,
}

#[derive(Args)]
struct ReleaseManyArgs {
    plugin_names: Vec<String>,
    #[command(flatten)]
    options: ReleaseOptions,
}

#[derive(Args)]
struct CiArgs {
    #[command(subcommand)]
    command: CiCommand,
}

#[derive(Args, Clone, Default)]
struct CiScopeArgs {
    #[arg(long = "plugin-id")]
    plugin_ids: Vec<String>,
}

#[derive(Subcommand)]
enum CiCommand {
    Fmt(CiScopeArgs),
    Clippy(CiScopeArgs),
    Audit(CiScopeArgs),
    Strict(CiScopeArgs),
}

#[derive(Args)]
struct PluginArgs {
    #[command(subcommand)]
    command: PluginCommand,
}

#[derive(Subcommand)]
enum PluginCommand {
    New(PluginNewArgs),
    Validate(PluginValidateArgs),
    BuildAll,
    ValidateAll(CiScopeArgs),
}

#[derive(Args)]
struct PluginNewArgs {
    kind: PluginKindArg,
    name: String,
}

#[derive(Args)]
struct PluginValidateArgs {
    path: PathBuf,
}

#[derive(Args)]
struct FfmpegArgs {
    #[command(subcommand)]
    command: FfmpegCommand,
}

#[derive(Subcommand)]
enum FfmpegCommand {
    Revendor(FfmpegRevendorArgs),
}

#[derive(Args)]
struct FfmpegRevendorArgs {
    #[arg(long, default_value = "https://github.com/FFmpeg/FFmpeg.git")]
    source: String,
    #[arg(long)]
    commit: String,
}

#[derive(Args)]
struct VadArgs {
    #[command(subcommand)]
    command: VadCommand,
}

#[derive(Subcommand)]
enum VadCommand {
    Revendor(VadRevendorArgs),
}

#[derive(Args)]
struct VadRevendorArgs {
    #[arg(long, default_value = "https://github.com/dpirch/libfvad.git")]
    source: String,
    #[arg(long)]
    commit: String,
}

#[derive(Args)]
struct SdkArgs {
    #[command(subcommand)]
    command: SdkCommand,
}

#[derive(Subcommand)]
enum SdkCommand {
    Bump { version: String },
}

#[derive(Args)]
struct PdkArgs {
    #[command(subcommand)]
    command: PdkCommand,
}

#[derive(Subcommand)]
enum PdkCommand {
    Release(PdkReleaseArgs),
}

#[derive(Args)]
struct PdkReleaseArgs {
    #[arg(long)]
    dry_run: bool,
    #[arg(long)]
    version: Option<String>,
}

#[derive(Args)]
struct OfficialArgs {
    #[command(subcommand)]
    command: OfficialCommand,
}

#[derive(Subcommand)]
enum OfficialCommand {
    Release(OfficialReleaseArgs),
    Prepare(OfficialPrepareArgs),
    Prefetch(OfficialPrefetchArgs),
    PlanChanged(OfficialPlanChangedArgs),
    PlanCurrent(OfficialPlanCurrentArgs),
    VerifyPrepared(OfficialVerifyPreparedArgs),
    UploadR2(OfficialUploadR2Args),
}

#[derive(Args)]
struct OfficialReleaseArgs {
    plugin_id: String,
    #[arg(long)]
    version: Option<String>,
    #[arg(long)]
    out: Option<PathBuf>,
    #[arg(long)]
    existing_child_catalog: Option<PathBuf>,
}

#[derive(Args)]
struct OfficialPrepareArgs {
    plugin_id: String,
    #[arg(long)]
    version: Option<String>,
    #[arg(long)]
    out: Option<PathBuf>,
    #[arg(long)]
    existing_child_catalog: Option<PathBuf>,
    #[arg(long, value_enum)]
    catalog_version: Option<CatalogVersion>,
}

#[derive(Args)]
struct OfficialPrefetchArgs {
    plugin_ids: Vec<String>,
}

#[derive(Args)]
struct OfficialPlanCurrentArgs {
    plugin_ids: Vec<String>,
}

#[derive(Args, Clone, Default)]
struct OfficialPlanChangedArgs {
    #[arg(long, conflicts_with_all = ["minor", "patch", "version"])]
    major: bool,
    #[arg(long, conflicts_with_all = ["major", "patch", "version"])]
    minor: bool,
    #[arg(long, conflicts_with_all = ["major", "minor", "version"])]
    patch: bool,
    #[arg(long)]
    version: Option<String>,
    #[arg(long)]
    out: Option<PathBuf>,
}

#[derive(Args)]
struct OfficialVerifyPreparedArgs {
    dir: PathBuf,
}

#[derive(Args)]
struct OfficialUploadR2Args {
    dir: PathBuf,
}

#[derive(Args)]
struct CatalogArgs {
    #[command(subcommand)]
    command: CatalogCommand,
}

#[derive(Subcommand)]
enum CatalogCommand {
    #[command(hide = true)]
    RenderV2,
    RenderV3(CatalogRenderV3Args),
    #[command(hide = true)]
    PrepareV2(CatalogPrepareV2Args),
    PrepareV3(CatalogPrepareV3Args),
    #[command(hide = true)]
    PublishV2,
    PublishV3,
    /// Publish a prepared catalog generation: hashed assets to R2 and to the
    /// generation's GitHub release, verify both, then move the modern redirect
    /// on R2 and on the stable redirect release.
    PublishV3Generation(CatalogPublishV3GenerationArgs),
    #[command(hide = true)]
    ValidateV2,
}

#[derive(Args)]
struct CatalogRenderV3Args {
    #[arg(long, help = "Output directory for rendered catalog-v3 assets")]
    out: Option<PathBuf>,
    #[arg(
        long = "plugin-id",
        help = "Only rebuild and merge this plugin id; repeat for multiple plugins"
    )]
    plugin_ids: Vec<String>,
    #[arg(
        long = "rule-pack-id",
        help = "Only rebuild and merge this rule-pack id; repeat for multiple rule packs"
    )]
    rule_pack_ids: Vec<String>,
    #[arg(
        long,
        help = "Existing catalog-v3 JSON used as the merge base for targeted renders"
    )]
    existing_catalog: Option<PathBuf>,
    #[arg(
        long = "allow-release-removal",
        value_name = "PLUGIN_ID@VERSION",
        help = "Permit an intentional catalog-v3 release removal when comparing against --existing-catalog"
    )]
    allow_release_removals: Vec<String>,
}

#[derive(Args)]
struct CatalogPrepareV2Args {
    #[arg(long)]
    out: Option<PathBuf>,
    #[arg(long = "plugin-id")]
    plugin_ids: Vec<String>,
    #[arg(long)]
    existing_catalog: Option<PathBuf>,
    #[arg(long)]
    prepared_child_catalog_root: Option<PathBuf>,
}

#[derive(Args)]
struct CatalogPrepareV3Args {
    #[arg(long)]
    out: Option<PathBuf>,
    #[arg(long = "plugin-id")]
    plugin_ids: Vec<String>,
    #[arg(long = "rule-pack-id")]
    rule_pack_ids: Vec<String>,
    #[arg(long)]
    existing_catalog: Option<PathBuf>,
    #[arg(long)]
    prepared_plugin_root: Option<PathBuf>,
    #[arg(
        long = "allow-release-removal",
        value_name = "PLUGIN_ID@VERSION",
        help = "Permit an intentional catalog-v3 release removal when comparing against --existing-catalog"
    )]
    allow_release_removals: Vec<String>,
    #[arg(long, hide = true)]
    allow_selected_rebuild: bool,
}

#[derive(Args)]
struct CatalogPublishV3GenerationArgs {
    /// Output directory of `catalog prepare-v3`, signed.
    #[arg(long)]
    dist: PathBuf,
    /// File name of the master catalog this generation was merged onto (the
    /// last artifact of the modern redirect at prepare time). The redirect
    /// only moves while the live one still points at it.
    #[arg(long, value_name = "ASSET_FILE_NAME")]
    expected_merge_base: Option<String>,
}

#[derive(Args)]
struct CommunityArgs {
    #[command(subcommand)]
    command: CommunityCommand,
}

#[derive(Subcommand)]
enum CommunityCommand {
    Scaffold {
        plugin_id: String,
        output_dir: PathBuf,
    },
    Approve {
        github_repo: String,
    },
    Verify {
        github_repo: String,
    },
}

#[derive(Args)]
struct CardigannArgs {
    #[command(subcommand)]
    command: CardigannCommand,
}

#[derive(Subcommand)]
enum CardigannCommand {
    SyncDefinitions(CardigannSyncDefinitionsArgs),
}

#[derive(Args)]
struct CardigannSyncDefinitionsArgs {
    /// A Prowlarr/Indexers checkout's `definitions/` root. Each definition is
    /// baked from the highest of `v11` and `v12` that has it, as Prowlarr's v12
    /// reader loads it.
    #[arg(long)]
    source: PathBuf,
    /// Where to write the machine-readable sync report.
    #[arg(long)]
    report: Option<PathBuf>,
    /// Fail instead of writing when the committed asset is out of date.
    #[arg(long)]
    check: bool,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq, ValueEnum)]
enum PluginKindArg {
    Indexer,
    DownloadClient,
    Notification,
    Subtitle,
    ArchiveExtractor,
}

#[derive(Copy, Clone, Eq, PartialEq, ValueEnum)]
enum VersionBump {
    Patch,
    Minor,
    Major,
}

#[derive(Clone)]
struct TaskContext {
    repo_root: PathBuf,
}

#[derive(Clone)]
struct ReleaseTarget {
    plugin_id: String,
    plugin_dir: PathBuf,
    cargo_toml: PathBuf,
    crate_name: String,
    current_version: Version,
    next_version: Version,
    tag_name: String,
}

#[derive(Clone)]
struct ReleasePublicationCandidate {
    plugin_id: String,
    plugin_dir: PathBuf,
    cargo_toml: PathBuf,
    crate_name: String,
    version: Version,
    local_dependency_dirs: BTreeSet<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GitHubPullRequest {
    state: String,
    base_ref_name: String,
    merge_commit: Option<GitHubCommit>,
}

#[derive(Deserialize)]
struct GitHubCommit {
    oid: String,
}

#[derive(Clone)]
struct PlannedReleaseTarget {
    target: ReleaseTarget,
    reason: String,
}

#[derive(Clone)]
struct LocalPluginInfo {
    plugin_id: String,
    name: String,
    description: String,
    plugin_type: String,
    provider_type: String,
    status: PluginCatalogStatus,
    catalog_versions: BTreeSet<CatalogVersion>,
    feature_sets: Vec<WasmFeatureSet>,
    min_scryer_version: Option<String>,
    max_scryer_version: Option<String>,
    docs_url: String,
    plugin_dir: PathBuf,
    source_repo: String,
    distribution_base_url: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct PluginManifestMetadata {
    description: String,
    official: bool,
    plugin_id: Option<String>,
    status: PluginCatalogStatus,
    catalog_versions: BTreeSet<CatalogVersion>,
    feature_sets: Vec<WasmFeatureSet>,
    min_scryer_version: Option<String>,
    max_scryer_version: Option<String>,
    docs_url: Option<String>,
    source_repo: Option<String>,
    distribution_base_url: Option<String>,
}

#[derive(Clone, Debug)]
struct CatalogAssetPaths {
    pretty_json: PathBuf,
    minified_json: PathBuf,
    minified_zst: PathBuf,
}

#[derive(Clone, Debug)]
struct CatalogV3AssetPaths {
    pretty_json: PathBuf,
    minified_json: PathBuf,
    minified_zst: PathBuf,
}

#[derive(Clone, Debug)]
struct OfficialPreparedRelease {
    dist: PathBuf,
    variants: Vec<PreparedPluginVariant>,
    manifest_json: Option<PathBuf>,
    child_catalog: Option<CatalogAssetPaths>,
    catalog_v3_snippet: Option<PathBuf>,
}

#[derive(Clone, Debug)]
struct PreparedCompressedArtifact {
    source_path: PathBuf,
    staged_path: Option<PathBuf>,
    digests: Vec<String>,
}

#[derive(Clone, Debug)]
struct PreparedPluginVariant {
    feature_set: WasmFeatureSet,
    descriptor: PluginDescriptor,
    optimized_wasm: PathBuf,
    bytes: u64,
    wasm_digests: Vec<String>,
    compressed_zst: PreparedCompressedArtifact,
    compressed_br: PreparedCompressedArtifact,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum ReleaseImpact {
    PluginChanged,
    ArtifactWide(String),
    Unchanged,
}

impl TaskContext {
    fn new() -> Self {
        Self {
            repo_root: repo_root(),
        }
    }

    fn path(&self, relative: &str) -> PathBuf {
        self.repo_root.join(relative)
    }

    fn command(&self, program: impl AsRef<OsStr>) -> Command {
        Command::new(program)
    }

    fn command_in(&self, program: impl AsRef<OsStr>, cwd: &Path) -> Command {
        let mut command = Command::new(program);
        command.current_dir(cwd);
        command
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct CatalogV2 {
    schema_version: String,
    plugins: Vec<CatalogV2Entry>,
    #[serde(default)]
    rule_packs: Vec<RulePackCatalogEntryV2>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct CatalogV2Entry {
    id: String,
    name: String,
    description: String,
    plugin_type: String,
    provider_type: String,
    publisher: String,
    support_tier: String,
    docs_url: String,
    source_repo: String,
    child_catalog_url: String,
    required_signer: RequiredSignerV2,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum PluginCatalogStatus {
    Beta,
    Active,
    Deprecated,
}

impl PluginCatalogStatus {
    fn parse(value: &str) -> Result<Self> {
        match value.trim() {
            "beta" => Ok(Self::Beta),
            "active" => Ok(Self::Active),
            "deprecated" => Ok(Self::Deprecated),
            other => bail!("unsupported package.metadata.scryer.status value '{other}'"),
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, ValueEnum, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "lowercase")]
enum CatalogVersion {
    V2,
    V3,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PluginArtifactLane {
    V2,
    V3,
}

impl CatalogVersion {
    fn parse(value: &str) -> Result<Self> {
        match value.trim() {
            "v2" => Ok(Self::V2),
            "v3" => Ok(Self::V3),
            other => bail!("unsupported package.metadata.scryer.catalog_versions value '{other}'"),
        }
    }
}

fn default_catalog_versions() -> BTreeSet<CatalogVersion> {
    BTreeSet::from([CatalogVersion::V3])
}

fn ensure_catalog_v2_not_requested(version: CatalogVersion) -> Result<()> {
    if version == CatalogVersion::V2 {
        bail!("catalog-v2 publishing is retired; use catalog-v3 instead");
    }
    Ok(())
}

fn reject_retired_catalog_v2_metadata(
    manifest_path: &Path,
    catalog_versions: &BTreeSet<CatalogVersion>,
) -> Result<()> {
    if catalog_versions.contains(&CatalogVersion::V2) {
        bail!(
            "{} package.metadata.scryer.catalog_versions may not contain v2; catalog-v2 publishing is retired",
            manifest_path.display()
        );
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq, PartialOrd, Ord)]
enum WasmRequiredFeature {
    #[serde(rename = "simd128")]
    Simd128,
    #[serde(rename = "relaxed-simd")]
    RelaxedSimd,
}

impl WasmRequiredFeature {
    fn parse(value: &str) -> Result<Self> {
        match value.trim() {
            "simd128" => Ok(Self::Simd128),
            "relaxed-simd" => Ok(Self::RelaxedSimd),
            other => bail!(
                "unsupported package.metadata.scryer.feature_sets required_features value '{other}'"
            ),
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Simd128 => "simd128",
            Self::RelaxedSimd => "relaxed-simd",
        }
    }

    fn rust_target_feature(self) -> &'static str {
        match self {
            Self::Simd128 => "simd128",
            Self::RelaxedSimd => "relaxed-simd",
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq, PartialOrd, Ord)]
struct WasmFeatureSet {
    required_features: Vec<WasmRequiredFeature>,
}

impl WasmFeatureSet {
    fn new(mut required_features: Vec<WasmRequiredFeature>) -> Self {
        required_features.sort();
        required_features.dedup();
        Self { required_features }
    }

    fn baseline() -> Self {
        Self {
            required_features: Vec::new(),
        }
    }

    fn is_baseline(&self) -> bool {
        self.required_features.is_empty()
    }

    fn slug(&self) -> String {
        if self.is_baseline() {
            "baseline".to_string()
        } else {
            self.required_features
                .iter()
                .map(|feature| feature.as_str())
                .collect::<Vec<_>>()
                .join("-")
        }
    }

    fn artifact_stem(&self) -> String {
        if self.is_baseline() {
            "plugin".to_string()
        } else {
            format!("plugin-{}", self.slug())
        }
    }

    fn target_dir_component(&self) -> String {
        self.slug()
    }

    fn required_features_env_value(&self) -> String {
        self.required_features
            .iter()
            .map(|feature| feature.as_str())
            .collect::<Vec<_>>()
            .join(",")
    }

    fn validate(&self) -> Result<()> {
        let has_relaxed_simd = self
            .required_features
            .contains(&WasmRequiredFeature::RelaxedSimd);
        let has_simd128 = self
            .required_features
            .contains(&WasmRequiredFeature::Simd128);
        if has_relaxed_simd && !has_simd128 {
            bail!("relaxed-simd requires simd128 in package.metadata.scryer.feature_sets");
        }
        Ok(())
    }

    fn rust_target_feature_flag(&self) -> Option<String> {
        if self.required_features.is_empty() {
            return None;
        }

        Some(format!(
            "-C target-feature=+{}",
            self.required_features
                .iter()
                .map(|feature| feature.rust_target_feature())
                .collect::<Vec<_>>()
                .join(",+")
        ))
    }
}

fn default_feature_sets() -> Vec<WasmFeatureSet> {
    vec![WasmFeatureSet::baseline()]
}

fn parse_feature_sets(
    manifest_path: &Path,
    scryer_metadata: Option<&toml_edit::Item>,
) -> Result<Vec<WasmFeatureSet>> {
    let Some(values) = scryer_metadata
        .and_then(|scryer| scryer.get("feature_sets"))
        .and_then(|value| value.as_array())
    else {
        return Ok(default_feature_sets());
    };

    let mut parsed_by_features: BTreeMap<Vec<WasmRequiredFeature>, WasmFeatureSet> =
        BTreeMap::new();
    for value in values.iter() {
        let table = value.as_inline_table().ok_or_else(|| {
            anyhow!(
                "{} package.metadata.scryer.feature_sets entries must be inline tables with required_features arrays",
                manifest_path.display()
            )
        })?;
        let required_features = table
            .get("required_features")
            .and_then(|required_features| required_features.as_array())
            .ok_or_else(|| {
                anyhow!(
                    "{} package.metadata.scryer.feature_sets entries must be inline tables with required_features arrays",
                    manifest_path.display()
                )
            })?
            .iter()
            .map(|feature| {
                let feature = feature.as_str().ok_or_else(|| {
                    anyhow!(
                        "{} package.metadata.scryer.feature_sets required_features entries must be strings",
                        manifest_path.display()
                    )
                })?;
                WasmRequiredFeature::parse(feature)
            })
            .collect::<Result<Vec<_>>>()?;
        // `required_features` is the only key a feature set may carry. Anything
        // else — including the retired `wasm_opt` level, which no longer has a
        // build step to drive — is a manifest error rather than a silent no-op.
        for (key, _) in table.iter() {
            if key.trim() != "required_features" {
                bail!(
                    "{} package.metadata.scryer.feature_sets entries may only set required_features; found unsupported key '{}'",
                    manifest_path.display(),
                    key.trim()
                );
            }
        }
        let feature_set = WasmFeatureSet::new(required_features);
        feature_set.validate()?;
        parsed_by_features
            .entry(feature_set.required_features.clone())
            .or_insert(feature_set);
    }

    if parsed_by_features.is_empty() {
        bail!(
            "{} must define at least one package.metadata.scryer.feature_sets entry",
            manifest_path.display()
        );
    }

    Ok(parsed_by_features.into_values().collect())
}

fn primary_feature_set(feature_sets: &[WasmFeatureSet]) -> &WasmFeatureSet {
    feature_sets
        .iter()
        .find(|feature_set| feature_set.is_baseline())
        .unwrap_or_else(|| {
            feature_sets
                .first()
                .expect("feature_sets should never be empty")
        })
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct RequiredSignerV2 {
    github_repository: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    github_workflow: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct RulePackCatalogEntryV2 {
    id: String,
    name: String,
    description: String,
    author: String,
    version: String,
    url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    min_scryer_version: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
struct RulePackSourceManifest {
    rule_packs: Vec<RulePackSourceEntry>,
}

#[derive(Clone, Debug, Deserialize)]
struct RulePackSourceEntry {
    id: String,
    asset: String,
    distribution_base_url: String,
    #[serde(default)]
    min_scryer_version: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
struct RulePackManifestV1 {
    schema_version: u32,
    id: String,
    name: String,
    description: String,
    author: String,
    version: String,
    #[serde(default = "default_customizable")]
    customizable: bool,
    #[serde(default)]
    rules: Vec<serde_json::Value>,
}

fn default_customizable() -> bool {
    true
}

#[derive(Clone, Debug)]
#[allow(dead_code)]
struct PreparedRulePack {
    entry: RulePackCatalogEntryV2,
    source_path: PathBuf,
    asset_name: String,
}

#[derive(Clone, Debug)]
struct PreparedRulePackV3 {
    entry: CatalogV3RulePackEntry,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct ChildCatalogV2 {
    schema_version: String,
    id: String,
    name: String,
    description: String,
    plugin_type: String,
    provider_type: String,
    publisher: String,
    support_tier: String,
    docs_url: String,
    source_repo: String,
    releases: Vec<ChildCatalogReleaseV2>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct ChildCatalogReleaseV2 {
    version: String,
    sdk_constraint: String,
    artifact_manifest_url: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct CatalogV3 {
    schema_version: String,
    #[serde(default)]
    catalog_version: u64,
    plugins: Vec<CatalogV3PluginEntry>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    community_sources: Vec<CatalogV3CommunitySource>,
    #[serde(default)]
    rule_packs: Vec<CatalogV3RulePackEntry>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
struct CatalogV3CommunitySource {
    id: String,
    github_repository: String,
    support_tier: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct CatalogV3PluginEntry {
    id: String,
    name: String,
    description: String,
    plugin_type: String,
    provider_type: String,
    publisher: String,
    support_tier: String,
    status: PluginCatalogStatus,
    docs_url: String,
    source_repo: String,
    required_signer: RequiredSignerV2,
    releases: Vec<CatalogV3Release>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct CatalogV3Release {
    version: String,
    sdk_constraint: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    min_scryer_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_scryer_version: Option<String>,
    artifacts: Vec<CatalogV3PluginArtifact>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CatalogV3ReleaseConstraints {
    release_constraints: Vec<CatalogV3ReleaseConstraint>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CatalogV3ReleaseConstraint {
    plugin_id: String,
    version: String,
    max_scryer_version: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct CatalogV3Artifact {
    url: String,
    mirror_urls: Vec<String>,
    signature_url: String,
    signature_mirror_urls: Vec<String>,
    digests: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct CatalogV3PluginArtifact {
    runtime: String,
    #[serde(default)]
    required_features: Vec<WasmRequiredFeature>,
    wasm_digests: Vec<String>,
    bytes: u64,
    url: String,
    #[serde(default)]
    mirror_urls: Vec<String>,
    signature_url: String,
    #[serde(default)]
    signature_mirror_urls: Vec<String>,
    digests: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct CatalogV3RulePackEntry {
    id: String,
    name: String,
    description: String,
    author: String,
    releases: Vec<CatalogV3RulePackRelease>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct CatalogV3RulePackRelease {
    version: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    min_scryer_version: Option<String>,
    rule_pack_digests: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    rule_pack_bytes: Option<u64>,
    // Legacy v3 readers reject unknown fields before filtering compatible releases.
    // Keep this policy in the signed pack manifest, never in the shared catalog.
    #[serde(
        rename = "customizable",
        default = "default_customizable",
        skip_serializing
    )]
    _customizable: bool,
    artifacts: Vec<CatalogV3Artifact>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct CatalogV3Redirect {
    schema_version: String,
    catalog_version: u64,
    artifacts: Vec<CatalogV3RedirectArtifact>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct CatalogV3RedirectArtifact {
    url: String,
    mirror_urls: Vec<String>,
    signature_url: String,
    signature_mirror_urls: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct PluginManifestV2 {
    schema_version: String,
    id: String,
    plugin_type: String,
    provider_type: String,
    version: String,
    publisher: String,
    artifact: String,
    compression: String,
    wasm_digest: String,
    artifact_digest: String,
    signature: String,
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let ctx = TaskContext::new();

    match cli.command {
        Commands::Doctor => run_doctor(&ctx),
        Commands::Ci(args) => match args.command {
            CiCommand::Fmt(args) => run_ci_fmt_check(&ctx, &args),
            CiCommand::Clippy(args) => run_ci_strict_clippy(&ctx, &args),
            CiCommand::Audit(args) => run_ci_audit(&ctx, &args),
            CiCommand::Strict(args) => run_ci_strict(&ctx, &args),
        },
        Commands::Release(args) => run_release(&ctx, args),
        Commands::ReleaseMany(args) => run_release_many(&ctx, args),
        Commands::ReleaseChanged(args) => run_release_changed(&ctx, args),
        Commands::ReleasePublishTags(args) => run_release_publish_tags(&ctx, args),
        Commands::Plugin(args) => match args.command {
            PluginCommand::New(args) => plugin_new::run_plugin_new(&ctx, args),
            PluginCommand::Validate(args) => run_plugin_validate(&ctx, args),
            PluginCommand::BuildAll => run_plugin_build_all(&ctx),
            PluginCommand::ValidateAll(args) => run_plugin_validate_all(&ctx, &args),
        },
        Commands::Ffmpeg(args) => match args.command {
            FfmpegCommand::Revendor(args) => run_ffmpeg_revendor(&ctx, args),
        },
        Commands::Vad(args) => match args.command {
            VadCommand::Revendor(args) => run_vad_revendor(&ctx, args),
        },
        Commands::Sdk(args) => match args.command {
            SdkCommand::Bump { version } => run_sdk_bump(&ctx, &version),
        },
        Commands::Pdk(args) => match args.command {
            PdkCommand::Release(args) => run_pdk_release(&ctx, args),
        },
        Commands::Official(args) => match args.command {
            OfficialCommand::Release(args) => run_official_release(&ctx, args),
            OfficialCommand::Prepare(args) => run_official_prepare(&ctx, args),
            OfficialCommand::Prefetch(args) => run_official_prefetch(&ctx, args),
            OfficialCommand::PlanChanged(args) => run_official_plan_changed(&ctx, args),
            OfficialCommand::PlanCurrent(args) => run_official_plan_current(&ctx, args),
            OfficialCommand::VerifyPrepared(args) => run_official_verify_prepared(&ctx, &args.dir),
            OfficialCommand::UploadR2(args) => run_official_upload_r2(&ctx, &args.dir),
        },
        Commands::Catalog(args) => match args.command {
            CatalogCommand::RenderV2 => run_catalog_render_v2(&ctx),
            CatalogCommand::RenderV3(args) => run_catalog_render_v3(&ctx, args),
            CatalogCommand::PrepareV2(args) => run_catalog_prepare_v2(&ctx, args),
            CatalogCommand::PrepareV3(args) => run_catalog_prepare_v3(&ctx, args),
            CatalogCommand::PublishV2 => run_catalog_publish_v2(&ctx),
            CatalogCommand::PublishV3 => run_catalog_publish_v3(&ctx),
            CatalogCommand::PublishV3Generation(args) => {
                run_catalog_publish_v3_generation(&ctx, args)
            }
            CatalogCommand::ValidateV2 => run_catalog_validate_v2(&ctx),
        },
        Commands::Community(args) => match args.command {
            CommunityCommand::Scaffold {
                plugin_id,
                output_dir,
            } => run_community_scaffold(&ctx, &plugin_id, &output_dir),
            CommunityCommand::Approve { github_repo } => run_community_approve(&ctx, &github_repo),
            CommunityCommand::Verify { github_repo } => run_community_verify(&ctx, &github_repo),
        },
        Commands::Cardigann(args) => match args.command {
            CardigannCommand::SyncDefinitions(args) => run_cardigann_sync_definitions(&ctx, &args),
        },
    }
}

fn step(message: impl AsRef<str>) {
    println!("\n{BLUE}{BOLD}▶  {}{RESET}", message.as_ref());
}

fn ok(message: impl AsRef<str>) {
    println!("   {GREEN}✓  {}{RESET}", message.as_ref());
}

fn warn(message: impl AsRef<str>) {
    eprintln!("   {YELLOW}⚠  {}{RESET}", message.as_ref());
}

fn run_status(command: &mut Command) -> Result<ExitStatus> {
    Ok(command.status()?)
}

fn run_checked(command: &mut Command) -> Result<()> {
    let debug = format!("{command:?}");
    let status = run_status(command)?;
    if !status.success() {
        bail!("command failed: {debug}");
    }
    Ok(())
}

fn run_bounded<T, F>(items: Vec<T>, worker: F) -> Result<()>
where
    T: Send,
    F: Fn(T) -> Result<()> + Sync,
{
    let worker_count = items.len().min(BOUNDED_TASK_CONCURRENCY);
    if worker_count == 0 {
        return Ok(());
    }

    let queue = std::sync::Arc::new(std::sync::Mutex::new(VecDeque::from(items)));
    let first_error = std::sync::Arc::new(std::sync::Mutex::new(None::<anyhow::Error>));

    std::thread::scope(|scope| -> Result<()> {
        let mut handles = Vec::with_capacity(worker_count);
        for _ in 0..worker_count {
            let queue = std::sync::Arc::clone(&queue);
            let first_error = std::sync::Arc::clone(&first_error);
            let worker = &worker;
            handles.push(scope.spawn(move || {
                loop {
                    if first_error
                        .lock()
                        .expect("bounded task error lock poisoned")
                        .is_some()
                    {
                        break;
                    }

                    let item = queue
                        .lock()
                        .expect("bounded task queue lock poisoned")
                        .pop_front();
                    let Some(item) = item else {
                        break;
                    };

                    if let Err(error) = worker(item) {
                        let mut first_error = first_error
                            .lock()
                            .expect("bounded task error lock poisoned");
                        if first_error.is_none() {
                            *first_error = Some(error);
                        }
                        break;
                    }
                }
            }));
        }

        for handle in handles {
            handle
                .join()
                .map_err(|_| anyhow!("bounded task worker panicked"))?;
        }
        Ok(())
    })?;

    if let Some(error) = first_error
        .lock()
        .expect("bounded task error lock poisoned")
        .take()
    {
        Err(error)
    } else {
        Ok(())
    }
}

fn run_capture(command: &mut Command) -> Result<String> {
    let debug = format!("{command:?}");
    let output = command.output()?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!("command failed: {debug}\n{stderr}");
    }
    Ok(String::from_utf8_lossy(&output.stdout).to_string())
}

fn rustup_toolchain_override() -> Option<String> {
    env::var("SCRYER_RUSTUP_TOOLCHAIN")
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn rustup_binary_override() -> Option<PathBuf> {
    env::var_os("SCRYER_RUSTUP_BIN")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

fn rustup_binary() -> Option<PathBuf> {
    if let Some(path) = rustup_binary_override().filter(|path| path.is_file()) {
        return Some(path);
    }

    let exe = format!("rustup{}", env::consts::EXE_SUFFIX);
    let mut candidates = Vec::new();
    if let Some(path) = env::var_os("PATH") {
        candidates.extend(env::split_paths(&path).map(|dir| dir.join(&exe)));
    }
    if let Some(home) = env::var_os("HOME") {
        candidates.push(PathBuf::from(&home).join(".cargo/bin").join(&exe));
    }
    candidates.push(PathBuf::from("/opt/homebrew/bin").join(&exe));
    candidates.push(PathBuf::from("/usr/local/bin").join(&exe));
    candidates.into_iter().find(|path| path.is_file())
}

fn rustup_toolchain_from_file(path: &Path) -> Result<Option<String>> {
    if !path.is_file() {
        return Ok(None);
    }

    let document = fs::read_to_string(path)?
        .parse::<DocumentMut>()
        .with_context(|| format!("failed to parse {}", path.display()))?;
    Ok(document["toolchain"]["channel"]
        .as_str()
        .map(ToOwned::to_owned))
}

fn validate_plugin_release_profile(cargo_toml: &Path) -> Result<()> {
    let document = read_manifest_document(cargo_toml)?;
    let profile = document
        .get("profile")
        .and_then(|value| value.get("plugin-release"))
        .ok_or_else(|| {
            anyhow!(
                "{} must define [profile.plugin-release]",
                cargo_toml.display()
            )
        })?;

    let inherits = profile
        .get("inherits")
        .and_then(|value| value.as_str())
        .ok_or_else(|| {
            anyhow!(
                "{} must define profile.plugin-release.inherits",
                cargo_toml.display()
            )
        })?;
    if inherits != "release" {
        bail!(
            "{} must set profile.plugin-release.inherits = \"release\"",
            cargo_toml.display()
        );
    }

    let opt_level = profile
        .get("opt-level")
        .and_then(|value| value.as_integer())
        .ok_or_else(|| {
            anyhow!(
                "{} must define profile.plugin-release.opt-level = 3",
                cargo_toml.display()
            )
        })?;
    if opt_level != 3 {
        bail!(
            "{} must set profile.plugin-release.opt-level = 3",
            cargo_toml.display()
        );
    }

    let lto = profile
        .get("lto")
        .and_then(|value| value.as_str())
        .ok_or_else(|| {
            anyhow!(
                "{} must define profile.plugin-release.lto = \"fat\"",
                cargo_toml.display()
            )
        })?;
    if lto != "fat" {
        bail!(
            "{} must set profile.plugin-release.lto = \"fat\"",
            cargo_toml.display()
        );
    }

    let strip = profile
        .get("strip")
        .and_then(|value| value.as_bool())
        .ok_or_else(|| {
            anyhow!(
                "{} must define profile.plugin-release.strip = true",
                cargo_toml.display()
            )
        })?;
    if !strip {
        bail!(
            "{} must set profile.plugin-release.strip = true",
            cargo_toml.display()
        );
    }

    let panic = profile
        .get("panic")
        .and_then(|value| value.as_str())
        .ok_or_else(|| {
            anyhow!(
                "{} must define profile.plugin-release.panic = \"abort\"",
                cargo_toml.display()
            )
        })?;
    if panic != "abort" {
        bail!(
            "{} must set profile.plugin-release.panic = \"abort\"",
            cargo_toml.display()
        );
    }

    Ok(())
}

fn configured_rustup_toolchain(ctx: &TaskContext) -> Result<Option<RustupToolchain>> {
    let Some(rustup) = rustup_binary() else {
        return Ok(None);
    };

    if let Some(toolchain) = rustup_toolchain_override() {
        return Ok(Some(RustupToolchain { rustup, toolchain }));
    }

    if let Some(toolchain) = rustup_toolchain_from_file(&ctx.path("rust-toolchain.toml"))? {
        return Ok(Some(RustupToolchain { rustup, toolchain }));
    }

    let mut active = Command::new(&rustup);
    active.current_dir(&ctx.repo_root);
    active.args(["show", "active-toolchain"]);
    Ok(run_capture(&mut active)?
        .split_whitespace()
        .next()
        .map(|toolchain| RustupToolchain {
            rustup,
            toolchain: toolchain.to_string(),
        }))
}

fn host_rust_has_wasm_target(ctx: &TaskContext, target: &str) -> Result<bool> {
    let mut rustc = ctx.command("rustc");
    rustc.args(["--print", "target-libdir", "--target", target]);
    Ok(rustc.output()?.status.success())
}

fn rustup_toolchain_has_target(
    _ctx: &TaskContext,
    rustup_toolchain: &RustupToolchain,
    target: &str,
) -> Result<bool> {
    let mut targets = Command::new(&rustup_toolchain.rustup);
    targets.args([
        "target",
        "list",
        "--installed",
        "--toolchain",
        rustup_toolchain.toolchain.as_str(),
    ]);
    let installed_targets = run_capture(&mut targets)?;
    Ok(installed_targets.lines().any(|line| line.trim() == target))
}

fn rustup_toolchain_has_component(
    rustup_toolchain: &RustupToolchain,
    component: &str,
) -> Result<bool> {
    let mut components = Command::new(&rustup_toolchain.rustup);
    components.args([
        "component",
        "list",
        "--installed",
        "--toolchain",
        rustup_toolchain.toolchain.as_str(),
    ]);
    let installed_components = run_capture(&mut components)?;
    Ok(installed_components
        .lines()
        .any(|line| line.trim() == component))
}

fn ensure_rustup_component(rustup_toolchain: &RustupToolchain, component: &str) -> Result<()> {
    if rustup_toolchain_has_component(rustup_toolchain, component)? {
        return Ok(());
    }

    step(format!(
        "Installing {component} for rustup toolchain {}",
        rustup_toolchain.toolchain
    ));
    let mut command = Command::new(&rustup_toolchain.rustup);
    command.args([
        "component",
        "add",
        "--toolchain",
        rustup_toolchain.toolchain.as_str(),
        component,
    ]);
    run_checked(&mut command).with_context(|| {
        format!(
            "failed to install {component} for rustup toolchain {}",
            rustup_toolchain.toolchain
        )
    })
}

fn ensure_rustup_wasm_target(
    ctx: &TaskContext,
    rustup_toolchain: &RustupToolchain,
    target: &str,
) -> Result<()> {
    if rustup_toolchain_has_target(ctx, rustup_toolchain, target)? {
        return Ok(());
    }

    step(format!(
        "Installing {target} for rustup toolchain {}",
        rustup_toolchain.toolchain
    ));
    let mut command = Command::new(&rustup_toolchain.rustup);
    command.args([
        "target",
        "add",
        "--toolchain",
        rustup_toolchain.toolchain.as_str(),
        target,
    ]);
    run_checked(&mut command).with_context(|| {
        format!(
            "failed to install {target} for rustup toolchain {}",
            rustup_toolchain.toolchain
        )
    })
}

fn rustup_which(rustup_toolchain: &RustupToolchain, binary: &str) -> Result<PathBuf> {
    let mut command = Command::new(&rustup_toolchain.rustup);
    command.args([
        "which",
        binary,
        "--toolchain",
        rustup_toolchain.toolchain.as_str(),
    ]);
    let path = run_capture(&mut command)?;
    Ok(PathBuf::from(path.trim()))
}

fn rustup_cargo_command_in(rustup_toolchain: &RustupToolchain, cwd: &Path) -> Result<Command> {
    let cargo = rustup_which(rustup_toolchain, "cargo")?;
    let rustc = rustup_which(rustup_toolchain, "rustc")?;
    let rustdoc = rustup_which(rustup_toolchain, "rustdoc").ok();

    let mut command = Command::new(&cargo);
    command.current_dir(cwd);
    command.env("CARGO", &cargo);
    command.env("RUSTC", &rustc);
    command.env("RUSTUP_TOOLCHAIN", rustup_toolchain.toolchain.as_str());
    // Preserve outer wrappers like sccache for rustup-pinned cargo invocations.
    command.env_remove("RUSTC_WORKSPACE_WRAPPER");
    if let Some(rustdoc) = rustdoc {
        command.env("RUSTDOC", rustdoc);
    }
    if let Some(toolchain_bin) = cargo.parent() {
        let existing_path = env::var_os("PATH").unwrap_or_default();
        let mut paths = vec![toolchain_bin.to_path_buf()];
        paths.extend(env::split_paths(&existing_path));
        let joined = env::join_paths(paths).context("join rustup PATH")?;
        command.env("PATH", joined);
    }
    apply_local_sdk_override(&mut command)?;
    Ok(command)
}

fn local_sdk_override_path() -> Result<Option<PathBuf>> {
    let Some(raw) = env::var_os(SDK_LOCAL_OVERRIDE_ENV) else {
        return Ok(None);
    };
    if raw.is_empty() {
        return Ok(None);
    }

    let path = PathBuf::from(raw);
    let absolute = if path.is_absolute() {
        path
    } else {
        env::current_dir()
            .context("resolve current working directory for local SDK override")?
            .join(path)
    };
    let canonical = absolute.canonicalize().with_context(|| {
        format!(
            "{SDK_LOCAL_OVERRIDE_ENV} points to missing or unreadable path '{}'",
            absolute.display()
        )
    })?;
    Ok(Some(canonical))
}

fn apply_local_sdk_override(command: &mut Command) -> Result<()> {
    let Some(path) = local_sdk_override_path()? else {
        return Ok(());
    };

    command.args(["--config", &local_sdk_override_config(&path)?]);
    Ok(())
}

/// Build the `--config` patch entry that redirects `scryer-plugin-sdk` at `path`.
///
/// A `[patch]` table only overrides the *source* a dependency actually comes
/// from, so a git-sourced SDK has to be patched under its git URL. The URL is
/// taken from `xtask/Cargo.toml` rather than hard-coded, so this keeps working
/// if the fleet moves to a different fork — and degrades to `patch.crates-io`
/// once the SDK is a published version again.
fn local_sdk_override_config(path: &Path) -> Result<String> {
    let source = match sdk_dependency_from_manifest(&repo_root().join("xtask/Cargo.toml")) {
        Ok(SdkDependency::Git { url, .. }) => format!("\"{url}\""),
        Ok(SdkDependency::Published(_)) | Err(_) => "crates-io".to_string(),
    };
    Ok(format!(
        "patch.{source}.scryer-plugin-sdk.path=\"{}\"",
        path.display()
    ))
}

fn repo_cargo_command_in(ctx: &TaskContext, cwd: &Path) -> Result<Command> {
    if let Some(rustup_toolchain) = configured_rustup_toolchain(ctx)? {
        return rustup_cargo_command_in(&rustup_toolchain, cwd);
    }

    let mut command = ctx.command_in("cargo", cwd);
    apply_local_sdk_override(&mut command)?;
    Ok(command)
}

fn ci_target_dir(ctx: &TaskContext, cwd: &Path) -> Result<PathBuf> {
    let toolchain = configured_rustup_toolchain(ctx)?
        .map(|toolchain| {
            toolchain
                .toolchain
                .chars()
                .map(|ch| if ch.is_ascii_alphanumeric() { ch } else { '-' })
                .collect::<String>()
        })
        .unwrap_or_else(|| "host".to_string());
    Ok(cwd.join("target").join("ci").join(toolchain))
}

fn ci_cargo_command_in(ctx: &TaskContext, cwd: &Path) -> Result<Command> {
    let mut command = repo_cargo_command_in(ctx, cwd)?;
    command.env("CARGO_TARGET_DIR", ci_target_dir(ctx, cwd)?);
    Ok(command)
}

fn cargo_target_dir(cwd: &Path) -> PathBuf {
    env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| cwd.join("target"))
}

fn wasm_build_command_in(ctx: &TaskContext, cwd: &Path, target: &str) -> Result<Command> {
    if let Some(rustup_toolchain) = configured_rustup_toolchain(ctx)? {
        ensure_rustup_wasm_target(ctx, &rustup_toolchain, target)?;
        return rustup_cargo_command_in(&rustup_toolchain, cwd);
    }

    if host_rust_has_wasm_target(ctx, target)? {
        return Ok(ctx.command_in("cargo", cwd));
    }

    bail!(
        "{target} target is unavailable. Install rustup so xtask can bootstrap the repo toolchain, or add {target} to the active host Rust toolchain."
    )
}

fn require_wasm_target(ctx: &TaskContext, target: &str) -> Result<()> {
    if let Some(rustup_toolchain) = configured_rustup_toolchain(ctx)? {
        ensure_rustup_wasm_target(ctx, &rustup_toolchain, target)?;
        return Ok(());
    }

    if host_rust_has_wasm_target(ctx, target)? {
        return Ok(());
    }

    bail!(
        "{target} target is unavailable. Install rustup so xtask can bootstrap the repo toolchain, or add {target} to the active host Rust toolchain."
    )
}

fn require_wasm_targets(ctx: &TaskContext) -> Result<()> {
    require_wasm_target(ctx, COMPONENT_WASM_TARGET)
}

fn git_capture(ctx: &TaskContext, args: &[&str]) -> Result<String> {
    let mut command = ctx.command_in("git", &ctx.repo_root);
    command.args(args);
    run_capture(&mut command)
}

fn git_has_cached_changes(ctx: &TaskContext) -> Result<bool> {
    let mut command = ctx.command_in("git", &ctx.repo_root);
    command.args(["diff", "--cached", "--quiet"]);
    let status = run_status(&mut command)?;
    Ok(!status.success())
}

fn current_branch(ctx: &TaskContext) -> Result<String> {
    git_capture(ctx, &["rev-parse", "--abbrev-ref", "HEAD"]).map(|value| value.trim().to_string())
}

fn require_clean_worktree(ctx: &TaskContext) -> Result<()> {
    let status = git_capture(ctx, &["status", "--porcelain"])?;
    if status.trim().is_empty() {
        return Ok(());
    }

    bail!("working tree must be clean before preparing or publishing a release")
}

fn require_release_branch(ctx: &TaskContext) -> Result<String> {
    let branch = current_branch(ctx)?;
    if branch.starts_with("release/") {
        return Ok(branch);
    }

    bail!("release preparation must run from a release/* branch (current branch: {branch})")
}

fn require_prepare_mode(options: &ReleaseOptions) -> Result<()> {
    if options.prepare {
        return Ok(());
    }

    bail!(
        "release preparation requires --prepare; publish merged release tags with release-publish-tags"
    )
}

fn parse_bump(args: &ReleaseOptions) -> Result<(VersionBump, Option<Version>)> {
    let explicit = match &args.version {
        Some(version) => Some(Version::parse(version.trim_start_matches('v'))?),
        None => None,
    };
    let bump = if args.major {
        VersionBump::Major
    } else if args.minor {
        VersionBump::Minor
    } else {
        VersionBump::Patch
    };
    Ok((bump, explicit))
}

fn release_options_from_plan_args(args: &OfficialPlanChangedArgs) -> ReleaseOptions {
    ReleaseOptions {
        major: args.major,
        minor: args.minor,
        patch: args.patch,
        dry_run: false,
        prepare: false,
        version: args.version.clone(),
    }
}

fn next_version(current: &Version, bump: VersionBump) -> Version {
    let mut next = current.clone();
    match bump {
        VersionBump::Patch => next.patch += 1,
        VersionBump::Minor => {
            next.minor += 1;
            next.patch = 0;
        }
        VersionBump::Major => {
            next.major += 1;
            next.minor = 0;
            next.patch = 0;
        }
    }
    next.pre = Default::default();
    next.build = Default::default();
    next
}

fn crate_name_from_manifest(path: &Path) -> Result<String> {
    let document = fs::read_to_string(path)?
        .parse::<DocumentMut>()
        .with_context(|| format!("failed to parse {}", path.display()))?;
    document["package"]["name"]
        .as_str()
        .map(ToOwned::to_owned)
        .ok_or_else(|| anyhow!("package.name missing from {}", path.display()))
}

fn version_from_manifest(path: &Path) -> Result<Version> {
    let document = fs::read_to_string(path)?
        .parse::<DocumentMut>()
        .with_context(|| format!("failed to parse {}", path.display()))?;
    let version = document["package"]["version"]
        .as_str()
        .ok_or_else(|| anyhow!("package.version missing from {}", path.display()))?;
    Ok(Version::parse(version)?)
}

fn write_manifest_version(path: &Path, version: &Version) -> Result<()> {
    let mut document = fs::read_to_string(path)?
        .parse::<DocumentMut>()
        .with_context(|| format!("failed to parse {}", path.display()))?;
    document["package"]["version"] = value(version.to_string());
    fs::write(path, document.to_string())?;
    Ok(())
}

fn git_checkout_paths(ctx: &TaskContext, paths: &[PathBuf]) -> Result<()> {
    if paths.is_empty() {
        return Ok(());
    }
    let mut command = ctx.command_in("git", &ctx.repo_root);
    command.arg("checkout").arg("--");
    for path in paths {
        let relative = path
            .strip_prefix(&ctx.repo_root)
            .unwrap_or(path.as_path())
            .to_path_buf();
        command.arg(relative);
    }
    run_checked(&mut command)
}

fn git_path_is_tracked(ctx: &TaskContext, path: &Path) -> Result<bool> {
    let relative = path
        .strip_prefix(&ctx.repo_root)
        .unwrap_or(path)
        .to_path_buf();
    let mut command = ctx.command_in("git", &ctx.repo_root);
    command.args(["ls-files", "--error-unmatch"]);
    command.stdout(Stdio::null());
    command.stderr(Stdio::null());
    command.arg(relative);
    Ok(run_status(&mut command)?.success())
}

fn plugin_inventory_roots() -> [&'static str; 6] {
    [
        "indexers",
        "download_clients",
        "notifications",
        "subtitles",
        "archive_extractors",
        "lists",
    ]
}

fn read_manifest_document(path: &Path) -> Result<DocumentMut> {
    fs::read_to_string(path)?
        .parse::<DocumentMut>()
        .with_context(|| format!("failed to parse {}", path.display()))
}

fn plugin_manifest_metadata(manifest_path: &Path) -> Result<PluginManifestMetadata> {
    let document = read_manifest_document(manifest_path)?;
    let scryer_metadata = document
        .get("package")
        .and_then(|package| package.get("metadata"))
        .and_then(|metadata| metadata.get("scryer"));
    let description = document
        .get("package")
        .and_then(|package| package.get("description"))
        .and_then(|description| description.as_str())
        .map(str::trim)
        .unwrap_or_default()
        .to_string();
    let official = scryer_metadata
        .and_then(|scryer| scryer.get("official"))
        .and_then(|official| official.as_bool())
        .ok_or_else(|| {
            anyhow!(
                "{} must define package.metadata.scryer.official as true or false",
                manifest_path.display()
            )
        })?;
    let plugin_id = scryer_metadata
        .and_then(|scryer| scryer.get("plugin_id"))
        .and_then(|plugin_id| plugin_id.as_str())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned);
    let status = match scryer_metadata
        .and_then(|scryer| scryer.get("status"))
        .and_then(|status| status.as_str())
    {
        Some(value) => PluginCatalogStatus::parse(value)?,
        None => PluginCatalogStatus::Active,
    };
    let catalog_versions = match scryer_metadata
        .and_then(|scryer| scryer.get("catalog_versions"))
        .and_then(|catalog_versions| catalog_versions.as_array())
    {
        Some(values) => {
            let parsed = values
                .iter()
                .map(|value| {
                    let value = value.as_str().ok_or_else(|| {
                        anyhow!(
                            "{} package.metadata.scryer.catalog_versions entries must be strings",
                            manifest_path.display()
                        )
                    })?;
                    CatalogVersion::parse(value)
                })
                .collect::<Result<BTreeSet<_>>>()?;
            if parsed.is_empty() {
                bail!(
                    "{} must define at least one package.metadata.scryer.catalog_versions entry",
                    manifest_path.display()
                );
            }
            reject_retired_catalog_v2_metadata(manifest_path, &parsed)?;
            parsed
        }
        None => default_catalog_versions(),
    };
    let feature_sets = parse_feature_sets(manifest_path, scryer_metadata)?;
    let min_scryer_version = scryer_metadata
        .and_then(|scryer| scryer.get("min_scryer_version"))
        .and_then(|value| value.as_str())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    if let Some(value) = min_scryer_version.as_deref() {
        Version::parse(value).with_context(|| {
            format!(
                "{} package.metadata.scryer.min_scryer_version must be a valid semver version",
                manifest_path.display()
            )
        })?;
    }
    let max_scryer_version = scryer_metadata
        .and_then(|scryer| scryer.get("max_scryer_version"))
        .and_then(|value| value.as_str())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    if let Some(value) = max_scryer_version.as_deref() {
        Version::parse(value).with_context(|| {
            format!(
                "{} package.metadata.scryer.max_scryer_version must be a valid semver version",
                manifest_path.display()
            )
        })?;
    }
    if min_scryer_version
        .as_deref()
        .zip(max_scryer_version.as_deref())
        .is_some_and(|(min, max)| {
            Version::parse(min).expect("validated min version")
                > Version::parse(max).expect("validated max version")
        })
    {
        bail!(
            "{} package.metadata.scryer.min_scryer_version must not exceed max_scryer_version",
            manifest_path.display()
        );
    }
    let docs_url = scryer_metadata
        .and_then(|scryer| scryer.get("docs_url"))
        .and_then(|value| value.as_str())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned);
    let source_repo = scryer_metadata
        .and_then(|scryer| scryer.get("source_repo"))
        .and_then(|value| value.as_str())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned);
    let distribution_base_url = scryer_metadata
        .and_then(|scryer| scryer.get("distribution_base_url"))
        .and_then(|value| value.as_str())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned);

    if official {
        if description.is_empty() {
            bail!(
                "{} must define a non-empty package.description for official plugins",
                manifest_path.display()
            );
        }
        if plugin_id.is_none() {
            bail!(
                "{} must define a non-empty package.metadata.scryer.plugin_id for official plugins",
                manifest_path.display()
            );
        }
    }

    Ok(PluginManifestMetadata {
        description,
        official,
        plugin_id,
        status,
        catalog_versions,
        feature_sets,
        min_scryer_version,
        max_scryer_version,
        docs_url,
        source_repo,
        distribution_base_url,
    })
}

fn local_path_dependency_dirs(
    ctx: &TaskContext,
    manifest_path: &Path,
    plugin_dir: &Path,
) -> Result<BTreeSet<String>> {
    let document = read_manifest_document(manifest_path)?;
    let plugin_dir = Path::new(&path_relative_to_repo(ctx, plugin_dir)?).to_path_buf();
    let mut dirs = BTreeSet::new();

    collect_local_path_dependency_dirs(document.get("dependencies"), &plugin_dir, &mut dirs);
    collect_local_path_dependency_dirs(document.get("build-dependencies"), &plugin_dir, &mut dirs);

    if let Some(targets) = document.get("target").and_then(|item| item.as_table_like()) {
        for (_, target) in targets.iter() {
            collect_local_path_dependency_dirs(target.get("dependencies"), &plugin_dir, &mut dirs);
            collect_local_path_dependency_dirs(
                target.get("build-dependencies"),
                &plugin_dir,
                &mut dirs,
            );
        }
    }

    Ok(dirs)
}

fn collect_local_path_dependency_dirs(
    dependencies: Option<&toml_edit::Item>,
    plugin_dir: &Path,
    dirs: &mut BTreeSet<String>,
) {
    let Some(dependencies) = dependencies.and_then(|item| item.as_table_like()) else {
        return;
    };

    for (_, dependency) in dependencies.iter() {
        let Some(path) = dependency_path(dependency) else {
            continue;
        };
        let path = Path::new(path);
        if path.is_absolute() {
            continue;
        }
        dirs.insert(normalize_repo_relative_path(plugin_dir.join(path)));
    }
}

fn dependency_path(dependency: &toml_edit::Item) -> Option<&str> {
    dependency
        .as_inline_table()
        .and_then(|table| table.get("path"))
        .and_then(|path| path.as_str())
        .or_else(|| {
            dependency
                .as_table()
                .and_then(|table| table.get("path"))
                .and_then(|path| path.as_str())
        })
}

fn normalize_repo_relative_path(path: impl AsRef<Path>) -> String {
    let mut normalized = PathBuf::new();
    for component in path.as_ref().components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                normalized.pop();
            }
            std::path::Component::Normal(part) => normalized.push(part),
            std::path::Component::RootDir | std::path::Component::Prefix(_) => {}
        }
    }
    normalized.to_string_lossy().replace('\\', "/")
}

fn tracked_plugin_crate_dirs(ctx: &TaskContext) -> Result<Vec<PathBuf>> {
    let mut plugin_dirs = Vec::new();
    for prefix in plugin_inventory_roots() {
        let prefix_dir = ctx.path(prefix);
        if !prefix_dir.is_dir() {
            continue;
        }
        for entry in fs::read_dir(&prefix_dir)
            .with_context(|| format!("failed to read {}", prefix_dir.display()))?
        {
            let entry = entry?;
            let path = entry.path();
            let manifest_path = path.join("Cargo.toml");
            if path.is_dir()
                && manifest_path.is_file()
                && git_path_is_tracked(ctx, &manifest_path)?
                && is_plugin_crate(&manifest_path)?
            {
                plugin_dirs.push(path);
            }
        }
    }
    plugin_dirs.sort();
    Ok(plugin_dirs)
}

fn official_plugin_dirs_by_id(ctx: &TaskContext) -> Result<BTreeMap<String, PathBuf>> {
    let mut dirs = BTreeMap::new();
    for plugin_dir in tracked_plugin_crate_dirs(ctx)? {
        let manifest_path = plugin_dir.join("Cargo.toml");
        let metadata = plugin_manifest_metadata(&manifest_path)?;
        if !metadata.official {
            continue;
        }

        let plugin_id = metadata
            .plugin_id
            .expect("official plugin manifest metadata should already be validated");
        if let Some(existing) = dirs.insert(plugin_id.clone(), plugin_dir.clone()) {
            bail!(
                "duplicate official plugin id '{}' in {} and {}",
                plugin_id,
                existing.display(),
                plugin_dir.display()
            );
        }
    }
    Ok(dirs)
}

fn discover_local_official_plugin(ctx: &TaskContext, plugin_id: &str) -> Result<LocalPluginInfo> {
    let plugin_dirs = official_plugin_dirs_by_id(ctx)?;
    let plugin_dir = plugin_dirs
        .get(plugin_id)
        .ok_or_else(|| anyhow!("plugin '{}' not found in local official plugins", plugin_id))?;
    discover_local_plugin(ctx, plugin_dir)
}

fn official_plugin_catalog_versions(
    ctx: &TaskContext,
    plugin_id: &str,
) -> Result<BTreeSet<CatalogVersion>> {
    let plugin_dirs = official_plugin_dirs_by_id(ctx)?;
    let plugin_dir = plugin_dirs
        .get(plugin_id)
        .ok_or_else(|| anyhow!("plugin '{}' not found in local official plugins", plugin_id))?;
    Ok(plugin_manifest_metadata(&plugin_dir.join("Cargo.toml"))?.catalog_versions)
}

fn local_plugin_directories(ctx: &TaskContext) -> Result<Vec<PathBuf>> {
    let mut plugin_dirs = Vec::new();
    for plugin_dir in tracked_plugin_crate_dirs(ctx)? {
        let manifest_path = plugin_dir.join("Cargo.toml");
        if plugin_manifest_metadata(&manifest_path)?.official {
            plugin_dirs.push(plugin_dir);
        }
    }
    plugin_dirs.sort();
    Ok(plugin_dirs)
}

fn release_publication_candidates(ctx: &TaskContext) -> Result<Vec<ReleasePublicationCandidate>> {
    let mut candidates = Vec::new();
    for plugin_dir in tracked_plugin_crate_dirs(ctx)? {
        let cargo_toml = plugin_dir.join("Cargo.toml");
        let metadata = plugin_manifest_metadata(&cargo_toml)?;
        if !metadata.official {
            continue;
        }
        let plugin_id = metadata.plugin_id.ok_or_else(|| {
            anyhow!(
                "{} is missing package.metadata.scryer.plugin_id",
                cargo_toml.display()
            )
        })?;
        let local_dependency_dirs = local_path_dependency_dirs(ctx, &cargo_toml, &plugin_dir)?;
        candidates.push(ReleasePublicationCandidate {
            plugin_id,
            plugin_dir,
            crate_name: crate_name_from_manifest(&cargo_toml)?,
            version: version_from_manifest(&cargo_toml)?,
            local_dependency_dirs,
            cargo_toml,
        });
    }
    candidates.sort_by(|left, right| left.plugin_id.cmp(&right.plugin_id));
    Ok(candidates)
}

fn package_version(manifest_path: &Path) -> Result<String> {
    let document = read_manifest_document(manifest_path)?;
    let version = document["package"]["version"]
        .as_str()
        .ok_or_else(|| anyhow!("{} must define package.version", manifest_path.display()))?;
    Ok(version.trim().to_string())
}

#[allow(dead_code)]
fn plugin_crate_version(plugin_dir: &Path) -> Result<String> {
    package_version(&plugin_dir.join("Cargo.toml"))
}

fn discover_local_plugin(ctx: &TaskContext, plugin_dir: &Path) -> Result<LocalPluginInfo> {
    let cargo_toml = plugin_dir.join("Cargo.toml");
    let manifest_metadata = plugin_manifest_metadata(&cargo_toml)?;
    let description = manifest_metadata.description.clone();
    let manifest_plugin_id = manifest_metadata.plugin_id.as_deref().ok_or_else(|| {
        anyhow!(
            "{} is missing package.metadata.scryer.plugin_id",
            cargo_toml.display()
        )
    })?;
    let plugin_repo_path = path_relative_to_repo(ctx, plugin_dir)?;
    let default_repo_url =
        format!("https://github.com/scryer-media/scryer-plugins/tree/main/{plugin_repo_path}");
    let docs_url = manifest_metadata
        .docs_url
        .clone()
        .unwrap_or_else(|| default_repo_url.clone());
    let source_repo = manifest_metadata
        .source_repo
        .clone()
        .unwrap_or(default_repo_url);
    let distribution_base_url = plugin_distribution_base_url(
        manifest_metadata.distribution_base_url.as_deref(),
        manifest_plugin_id,
        &public_catalog_base_url(),
    );
    let descriptor_feature_set = primary_feature_set(&manifest_metadata.feature_sets);
    let wasm = build_plugin_wasm(ctx, plugin_dir, descriptor_feature_set)?;
    let descriptor = load_descriptor_from_wasm(&wasm)?;
    validate_descriptor_contract(&descriptor)?;
    if descriptor.id != manifest_plugin_id {
        bail!(
            "{} package.metadata.scryer.plugin_id '{}' does not match descriptor id '{}'",
            cargo_toml.display(),
            manifest_plugin_id,
            descriptor.id
        );
    }

    Ok(LocalPluginInfo {
        plugin_id: descriptor.id.clone(),
        name: descriptor.name.clone(),
        description,
        plugin_type: descriptor.plugin_type().to_string(),
        provider_type: descriptor.provider_type().to_string(),
        status: manifest_metadata.status,
        catalog_versions: manifest_metadata.catalog_versions,
        feature_sets: manifest_metadata.feature_sets,
        min_scryer_version: manifest_metadata.min_scryer_version,
        max_scryer_version: manifest_metadata.max_scryer_version,
        docs_url,
        plugin_dir: plugin_dir.to_path_buf(),
        source_repo,
        distribution_base_url,
    })
}

fn discover_local_plugins(ctx: &TaskContext) -> Result<Vec<LocalPluginInfo>> {
    local_plugin_directories(ctx)?
        .into_iter()
        .map(|plugin_dir| discover_local_plugin(ctx, &plugin_dir))
        .collect()
}

fn plugin_publishes_catalog(plugin: &LocalPluginInfo, version: CatalogVersion) -> bool {
    plugin.catalog_versions.contains(&version)
}

fn catalog_v2_base_sdk_version() -> Version {
    Version::parse(CATALOG_V2_BASE_SDK_VERSION).expect("catalog-v2 base sdk must be valid semver")
}

fn catalog_v2_minimum_sdk_version(sdk_constraint: &str) -> Result<Option<Version>> {
    let requirement = semver::VersionReq::parse(sdk_constraint)
        .with_context(|| format!("invalid SDK constraint {sdk_constraint}"))?;
    let minimum = requirement
        .comparators
        .iter()
        .filter(|comparator| {
            matches!(
                comparator.op,
                semver::Op::Exact
                    | semver::Op::Greater
                    | semver::Op::GreaterEq
                    | semver::Op::Tilde
                    | semver::Op::Caret
                    | semver::Op::Wildcard
            )
        })
        .map(|comparator| Version {
            major: comparator.major,
            minor: comparator.minor.unwrap_or(0),
            patch: comparator.patch.unwrap_or(0),
            pre: comparator.pre.clone(),
            build: Default::default(),
        })
        .min();
    Ok(minimum)
}

fn catalog_v2_supported_sdk_constraint(sdk_constraint: &str) -> Result<bool> {
    let Some(minimum) = catalog_v2_minimum_sdk_version(sdk_constraint)? else {
        return Ok(false);
    };
    Ok(minimum >= catalog_v2_base_sdk_version())
}

fn catalog_v2_supported_child_releases(
    releases: Vec<ChildCatalogReleaseV2>,
) -> Result<Vec<ChildCatalogReleaseV2>> {
    let mut filtered = Vec::new();
    for release in releases {
        let matches =
            catalog_v2_supported_sdk_constraint(&release.sdk_constraint).with_context(|| {
                format!(
                    "{}: invalid SDK constraint {}",
                    release.version, release.sdk_constraint
                )
            })?;
        if matches {
            filtered.push(release);
        }
    }
    Ok(filtered)
}

fn read_child_catalog_releases_from_path(
    ctx: &TaskContext,
    path: &Path,
) -> Result<Vec<ChildCatalogReleaseV2>> {
    let bytes = read_catalog_bytes(ctx, path)?;
    let catalog: ChildCatalogV2 = serde_json::from_slice(&bytes)
        .with_context(|| format!("failed to parse child catalog {}", path.display()))?;
    catalog_v2_supported_child_releases(catalog.releases)
}

fn read_published_child_catalog_releases(
    ctx: &TaskContext,
    plugin_id: &str,
) -> Result<Vec<ChildCatalogReleaseV2>> {
    let catalog = read_published_official_catalog(ctx)?;
    let Some(entry) = catalog.plugins.iter().find(|plugin| plugin.id == plugin_id) else {
        return Ok(Vec::new());
    };
    let temp = tempfile::tempdir()?;
    let (tag, asset) = release_asset_url_parts(&entry.child_catalog_url, OFFICIAL_GITHUB_REPO)?;
    let child_path = github_release_download(ctx, OFFICIAL_GITHUB_REPO, &tag, &asset, temp.path())?;
    read_child_catalog_releases_from_path(ctx, &child_path)
}

fn resolve_release_target_for_candidate(
    ctx: &TaskContext,
    plugin: &ReleasePublicationCandidate,
    options: &ReleaseOptions,
) -> Result<ReleaseTarget> {
    let existing_releases = read_published_child_catalog_releases(ctx, &plugin.plugin_id)?;
    let has_existing_release = !existing_releases.is_empty()
        || latest_plugin_release_tag(ctx, &plugin.plugin_id)?.is_some();
    let (bump, explicit) = parse_bump(options)?;
    let next_version = match explicit {
        Some(version) => version,
        None if has_existing_release => next_version(&plugin.version, bump),
        None => plugin.version.clone(),
    };
    let next_version_text = next_version.to_string();
    if existing_releases
        .iter()
        .any(|release| release.version == next_version_text)
    {
        bail!(
            "Plugin '{}' already has a {} release in published child catalog history",
            plugin.plugin_id,
            next_version
        );
    }

    let tag_name = official_plugin_release_tag(&plugin.plugin_id, &next_version.to_string());

    Ok(ReleaseTarget {
        plugin_id: plugin.plugin_id.clone(),
        plugin_dir: plugin.plugin_dir.clone(),
        cargo_toml: plugin.cargo_toml.clone(),
        crate_name: plugin.crate_name.clone(),
        current_version: plugin.version.clone(),
        next_version,
        tag_name,
    })
}

fn resolve_release_target(
    ctx: &TaskContext,
    plugins: &[ReleasePublicationCandidate],
    plugin_name: &str,
    options: &ReleaseOptions,
) -> Result<ReleaseTarget> {
    let plugin = plugins
        .iter()
        .find(|plugin| plugin.plugin_id == plugin_name)
        .ok_or_else(|| {
            anyhow!(
                "Plugin '{}' not found in local official plugins",
                plugin_name
            )
        })?;
    resolve_release_target_for_candidate(ctx, plugin, options)
}

fn release_commit_message(targets: &[ReleaseTarget]) -> String {
    if targets.len() == 1 {
        return format!(
            "release: {} {}",
            targets[0].plugin_id, targets[0].next_version
        );
    }
    if targets.len() <= 3 {
        let summary = targets
            .iter()
            .map(|target| format!("{} {}", target.plugin_id, target.next_version))
            .collect::<Vec<_>>()
            .join(", ");
        return format!("release: {summary}");
    }
    format!("release: plugin batch ({})", targets.len())
}

fn release_tag_prefix(plugin_id: &str) -> String {
    format!("plugins/{plugin_id}/v")
}

fn repo_release_tag_prefix() -> String {
    format!("{}/release/", official_plugin_release_tag_prefix())
}

fn legacy_release_tag_prefix(plugin_id: &str) -> String {
    format!("{plugin_id}-v")
}

fn release_tag_v3_prefix(plugin_id: &str) -> String {
    format!("plugins-v3/{plugin_id}/v")
}

fn release_tag_version(plugin_id: &str, tag: &str) -> Option<Version> {
    tag.strip_prefix(&release_tag_prefix(plugin_id))
        .or_else(|| tag.strip_prefix(&release_tag_v3_prefix(plugin_id)))
        .or_else(|| tag.strip_prefix(&legacy_release_tag_prefix(plugin_id)))
        .and_then(|version| Version::parse(version).ok())
}

fn latest_plugin_release_tag(ctx: &TaskContext, plugin_id: &str) -> Result<Option<String>> {
    let tags = git_capture(ctx, &["tag", "--merged", "HEAD"])?;
    Ok(tags
        .lines()
        .filter_map(|tag| release_tag_version(plugin_id, tag).map(|version| (version, tag)))
        .max_by(|(left, _), (right, _)| left.cmp(right))
        .map(|(_, tag)| tag.to_string()))
}

fn latest_plugin_v3_release_tag(ctx: &TaskContext, plugin_id: &str) -> Result<Option<String>> {
    let prefix = release_tag_v3_prefix(plugin_id);
    let tags = git_capture(ctx, &["tag"])?;
    Ok(tags
        .lines()
        .filter_map(|tag| {
            tag.strip_prefix(&prefix)
                .and_then(|version| Version::parse(version).ok())
                .map(|version| (version, tag))
        })
        .max_by(|(left, _), (right, _)| left.cmp(right))
        .map(|(_, tag)| tag.to_string()))
}

fn remote_tag_exists(ctx: &TaskContext, tag: &str) -> Result<bool> {
    let remote_ref = format!("refs/tags/{tag}");
    Ok(
        !git_capture(ctx, &["ls-remote", "--tags", "origin", &remote_ref])?
            .trim()
            .is_empty(),
    )
}

fn head_short_sha(ctx: &TaskContext) -> Result<String> {
    git_capture(ctx, &["rev-parse", "--short=12", "HEAD"]).map(|value| value.trim().to_string())
}

fn repo_release_tag_name(ctx: &TaskContext) -> Result<String> {
    let unix_seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .context("system clock is before UNIX_EPOCH")?
        .as_secs();
    Ok(format!(
        "{}{}-{}",
        repo_release_tag_prefix(),
        unix_seconds,
        head_short_sha(ctx)?
    ))
}

fn path_relative_to_repo(ctx: &TaskContext, path: &Path) -> Result<String> {
    Ok(path
        .strip_prefix(&ctx.repo_root)
        .with_context(|| {
            format!(
                "{} is not inside {}",
                path.display(),
                ctx.repo_root.display()
            )
        })?
        .to_string_lossy()
        .replace('\\', "/"))
}

fn changed_paths_since(ctx: &TaskContext, tag: &str) -> Result<BTreeSet<String>> {
    Ok(
        git_capture(ctx, &["diff", "--name-only", &format!("{tag}..HEAD")])?
            .lines()
            .map(str::trim)
            .filter(|path| !path.is_empty())
            .map(ToOwned::to_owned)
            .collect(),
    )
}

fn diff_only_touches_distribution_base_url(diff: &str) -> bool {
    let mut saw_distribution_base_url_change = false;
    for line in diff.lines() {
        if line.starts_with("+++") || line.starts_with("---") {
            continue;
        }
        let Some(changed_line) = line.strip_prefix('+').or_else(|| line.strip_prefix('-')) else {
            continue;
        };
        if changed_line
            .trim_start()
            .starts_with("distribution_base_url = ")
        {
            saw_distribution_base_url_change = true;
            continue;
        }
        return false;
    }
    saw_distribution_base_url_change
}

fn plugin_path_requires_release(ctx: &TaskContext, tag: &str, path: &str) -> Result<bool> {
    if !path.ends_with("/Cargo.toml") {
        return Ok(true);
    }
    let diff = git_capture(
        ctx,
        &["diff", "--unified=0", &format!("{tag}..HEAD"), "--", path],
    )?;
    Ok(!diff_only_touches_distribution_base_url(&diff))
}

fn artifact_wide_change_reason(path: &str) -> Option<&'static str> {
    match path {
        "rust-toolchain.toml" => Some("Rust toolchain changed"),
        "xtask/Cargo.toml" | "xtask/Cargo.lock" => Some("release tooling dependencies changed"),
        ".cargo/config.toml" => Some("cargo build configuration changed"),
        _ => None,
    }
}

fn path_is_under(path: &str, dir: &str) -> bool {
    path == dir
        || path
            .strip_prefix(dir)
            .is_some_and(|rest| rest.starts_with('/'))
}

fn release_impact_for_plugin(
    ctx: &TaskContext,
    plugin: &ReleasePublicationCandidate,
) -> Result<ReleaseImpact> {
    let Some(tag) = latest_plugin_release_tag(ctx, &plugin.plugin_id)? else {
        return Ok(ReleaseImpact::PluginChanged);
    };
    let changed = changed_paths_since(ctx, &tag)?;
    if let Some(reason) = changed
        .iter()
        .find_map(|path| artifact_wide_change_reason(path))
    {
        return Ok(ReleaseImpact::ArtifactWide(reason.to_string()));
    }

    let plugin_dir = path_relative_to_repo(ctx, &plugin.plugin_dir)?;
    for path in changed
        .iter()
        .filter(|path| path_is_under(path, &plugin_dir))
    {
        if plugin_path_requires_release(ctx, &tag, path)? {
            return Ok(ReleaseImpact::PluginChanged);
        }
    }
    for dependency_dir in &plugin.local_dependency_dirs {
        for path in changed
            .iter()
            .filter(|path| path_is_under(path, dependency_dir))
        {
            if plugin_path_requires_release(ctx, &tag, path)? {
                return Ok(ReleaseImpact::PluginChanged);
            }
        }
    }

    Ok(ReleaseImpact::Unchanged)
}

fn run_release_changed(ctx: &TaskContext, args: ReleaseChangedArgs) -> Result<()> {
    require_prepare_mode(&args.options)?;
    require_clean_worktree(ctx)?;
    require_release_branch(ctx)?;
    let plans = collect_changed_release_targets(ctx, &args.options)?;
    if plans.is_empty() {
        ok("No official plugin changes detected since per-plugin release tags");
        return Ok(());
    }

    step("Selected changed official plugins");
    for plan in &plans {
        println!("   {}: {}", plan.target.plugin_id, plan.reason);
    }

    let targets = plans.into_iter().map(|plan| plan.target).collect();
    run_prepare_release_targets(ctx, targets, &args.options)
}

fn collect_changed_release_targets(
    ctx: &TaskContext,
    options: &ReleaseOptions,
) -> Result<Vec<PlannedReleaseTarget>> {
    let plugins = release_publication_candidates(ctx)?;
    let mut selected = Vec::new();
    for plugin in &plugins {
        match release_impact_for_plugin(ctx, plugin)? {
            ReleaseImpact::PluginChanged => {
                selected.push((
                    plugin.plugin_id.clone(),
                    "plugin-specific changes".to_string(),
                ));
            }
            ReleaseImpact::ArtifactWide(reason) => {
                selected.push((plugin.plugin_id.clone(), reason));
            }
            ReleaseImpact::Unchanged => {}
        }
    }

    selected.sort_by(|left, right| left.0.cmp(&right.0));
    selected.dedup_by(|left, right| left.0 == right.0);
    if selected.is_empty() {
        return Ok(Vec::new());
    }
    if options.version.is_some() && selected.len() != 1 {
        bail!("--version can only be used when exactly one changed plugin is selected");
    }

    let mut targets = Vec::new();
    for (plugin_id, reason) in selected {
        targets.push(PlannedReleaseTarget {
            target: resolve_release_target(ctx, &plugins, &plugin_id, options)?,
            reason,
        });
    }
    Ok(targets)
}

fn run_prepare_release_targets(
    ctx: &TaskContext,
    targets: Vec<ReleaseTarget>,
    options: &ReleaseOptions,
) -> Result<()> {
    step("Determining next versions");
    for target in &targets {
        println!("   Plugin ID  : {}", target.plugin_id);
        println!("   Plugin dir : {}", target.plugin_dir.display());
        println!("   Crate name : {}", target.crate_name);
        println!("   Current    : {}", target.current_version);
        println!("   Next       : {}", target.next_version);
        println!("   Tag        : {}", target.tag_name);
    }
    if options.dry_run {
        println!("   {YELLOW}(dry run — no commits or pushes){RESET}");
    }

    step("Pre-flight checks");
    require_prepare_mode(options)?;
    require_clean_worktree(ctx)?;
    let branch = require_release_branch(ctx)?;
    let tags = git_capture(ctx, &["tag"])?;
    for target in &targets {
        if tags.lines().any(|line| line == target.tag_name) {
            bail!("Tag {} already exists", target.tag_name);
        }
        if remote_tag_exists(ctx, &target.tag_name)? {
            bail!("Remote tag {} already exists", target.tag_name);
        }
    }
    println!("   Branch: {branch}");
    ok("Pre-flight OK");

    let lockfiles = targets
        .iter()
        .map(|target| target.plugin_dir.join("Cargo.lock"))
        .collect::<Vec<_>>();
    let lockfile_tracked_before = lockfiles
        .iter()
        .map(|lockfile| git_path_is_tracked(ctx, lockfile))
        .collect::<Result<Vec<_>>>()?;

    run_bounded((0..targets.len()).collect::<Vec<_>>(), |index| {
        let target = &targets[index];
        step(format!(
            "Bumping {} to {}",
            target.crate_name, target.next_version
        ));
        write_manifest_version(&target.cargo_toml, &target.next_version)?;
        refresh_lockfile(ctx, &target.plugin_dir)?;
        ok(format!("{} Cargo.toml updated", target.crate_name));
        Ok(())
    })?;

    if options.dry_run {
        println!("\n{YELLOW}{BOLD}Dry run complete — stopping before commit/push.{RESET}");
        let mut restore = targets
            .iter()
            .map(|target| target.cargo_toml.clone())
            .collect::<Vec<_>>();
        restore.extend(
            lockfiles
                .iter()
                .zip(lockfile_tracked_before.iter())
                .filter_map(|(lockfile, tracked_before)| {
                    tracked_before.then_some(lockfile.clone())
                }),
        );
        if !restore.is_empty() {
            git_checkout_paths(ctx, &restore)?;
        }
        for (lockfile, tracked_before) in lockfiles.iter().zip(lockfile_tracked_before.iter()) {
            if !tracked_before && lockfile.exists() {
                let _ = fs::remove_file(lockfile);
            }
        }
        return Ok(());
    }

    step("Committing changes");
    let mut add = ctx.command_in("git", &ctx.repo_root);
    add.arg("add");
    for target in &targets {
        add.arg(&target.cargo_toml);
    }
    for lockfile in &lockfiles {
        if lockfile.exists() {
            add.arg(lockfile);
        }
    }
    run_checked(&mut add)?;
    if git_has_cached_changes(ctx)? {
        let mut commit = ctx.command_in("git", &ctx.repo_root);
        let commit_message = release_commit_message(&targets);
        commit.args(["commit", "-m", &commit_message]);
        run_checked(&mut commit)?;
        ok("Committed");
    } else {
        bail!("release preparation made no manifest or lockfile changes")
    }

    step("Pushing release branch to origin");
    let mut push_branch = ctx.command_in("git", &ctx.repo_root);
    push_branch.args(["push", "origin", &branch]);
    run_checked(&mut push_branch)?;
    ok(format!("Pushed {branch}"));

    println!(
        "\n{GREEN}{BOLD}Prepared {} plugin release bump(s) without creating tags{RESET}",
        targets.len()
    );
    println!(
        "   Merge the release branch PR, then run release-publish-tags at its merged main commit."
    );
    Ok(())
}

fn fetch_origin_main_and_tags(ctx: &TaskContext) -> Result<()> {
    let mut fetch = ctx.command_in("git", &ctx.repo_root);
    fetch.args(["fetch", "--tags", "origin", "main"]);
    run_checked(&mut fetch).context("fetch origin/main and release tags")
}

fn merged_pull_request_commit(ctx: &TaskContext, pr: u64, base_branch: &str) -> Result<String> {
    let pr_number = pr.to_string();
    let output = run_capture(ctx.command_in("gh", &ctx.repo_root).args([
        "pr",
        "view",
        &pr_number,
        "--repo",
        OFFICIAL_GITHUB_REPO,
        "--json",
        "state,baseRefName,mergeCommit",
    ]))?;
    let pull_request: GitHubPullRequest =
        serde_json::from_str(&output).context("parse GitHub pull request metadata")?;
    if pull_request.state != "MERGED" {
        bail!("pull request #{pr} is not merged")
    }
    if pull_request.base_ref_name != base_branch {
        bail!(
            "pull request #{pr} targets {}, not {base_branch}",
            pull_request.base_ref_name
        )
    }
    pull_request
        .merge_commit
        .map(|commit| commit.oid)
        .context("merged pull request has no merge commit")
}

fn publishable_release_targets(
    ctx: &TaskContext,
    selected_ids: &BTreeSet<String>,
) -> Result<Vec<ReleaseTarget>> {
    let mut targets = Vec::new();
    let mut found = BTreeSet::new();
    for candidate in release_publication_candidates(ctx)? {
        if !selected_ids.is_empty() && !selected_ids.contains(&candidate.plugin_id) {
            continue;
        }
        found.insert(candidate.plugin_id.clone());
        let latest_version = latest_plugin_v3_release_tag(ctx, &candidate.plugin_id)?
            .and_then(|tag| release_tag_version(&candidate.plugin_id, &tag));
        if latest_version
            .as_ref()
            .is_some_and(|latest| &candidate.version <= latest)
        {
            continue;
        }
        targets.push(ReleaseTarget {
            plugin_id: candidate.plugin_id.clone(),
            plugin_dir: candidate.plugin_dir,
            cargo_toml: candidate.cargo_toml,
            crate_name: candidate.crate_name,
            current_version: candidate.version.clone(),
            next_version: candidate.version.clone(),
            tag_name: official_plugin_release_tag(
                &candidate.plugin_id,
                &candidate.version.to_string(),
            ),
        });
    }
    if targets.is_empty() && selected_ids.is_empty() {
        bail!("no official plugin manifest versions are newer than their v3 release tags")
    }
    for id in selected_ids {
        if !found.contains(id) {
            bail!("plugin '{id}' was not found among official release candidates");
        }
    }
    Ok(targets)
}

fn selected_rule_pack_tags(
    ctx: &TaskContext,
    selected_ids: &BTreeSet<String>,
) -> Result<Vec<String>> {
    if selected_ids.is_empty() {
        return Ok(Vec::new());
    }
    let manifest_path = ctx.repo_root.join(RULE_PACK_SOURCE_MANIFEST);
    let source: RulePackSourceManifest = serde_json::from_slice(&fs::read(&manifest_path)?)
        .with_context(|| format!("failed to parse {}", manifest_path.display()))?;
    let mut tags = Vec::new();
    let mut found = BTreeSet::new();
    let mut source_ids = BTreeSet::new();
    for rule_pack in source.rule_packs {
        validate_rule_pack_source_entry(&rule_pack)?;
        if !source_ids.insert(rule_pack.id.clone()) {
            bail!("duplicate rule pack id {}", rule_pack.id);
        }
        let asset_name = Path::new(&rule_pack.asset)
            .file_name()
            .and_then(|value| value.to_str())
            .ok_or_else(|| anyhow!("invalid rule pack asset {}", rule_pack.asset))?;
        if asset_name != rule_pack.asset {
            bail!(
                "rule pack asset '{}' must be a bare filename inside rule_packs/",
                rule_pack.asset
            );
        }
        if !selected_ids.contains(&rule_pack.id) {
            continue;
        }
        let manifest =
            load_rule_pack_manifest(&ctx.repo_root.join("rule_packs").join(&rule_pack.asset))?;
        if manifest.id != rule_pack.id {
            bail!(
                "rule pack source id '{}' does not match manifest id '{}'",
                rule_pack.id,
                manifest.id
            );
        }
        found.insert(rule_pack.id.clone());
        tags.push(format!("rule-packs/{}/v{}", rule_pack.id, manifest.version));
    }
    for id in selected_ids {
        if !found.contains(id) {
            bail!("rule pack '{id}' was not found in {RULE_PACK_SOURCE_MANIFEST}");
        }
    }
    Ok(tags)
}

fn verify_tag_absent_locally_and_remotely(ctx: &TaskContext, tag: &str) -> Result<()> {
    let local_tags = git_capture(ctx, &["tag", "--list", tag])?;
    if !local_tags.trim().is_empty() {
        bail!("local tag {tag} already exists")
    }
    if remote_tag_exists(ctx, tag)? {
        bail!("remote tag {tag} already exists")
    }
    Ok(())
}

fn create_and_verify_signed_tag(ctx: &TaskContext, tag: &str, message: &str) -> Result<()> {
    create_and_verify_signed_tag_at(ctx, tag, message, "HEAD")
}

fn create_and_verify_signed_tag_at(
    ctx: &TaskContext,
    tag: &str,
    message: &str,
    commit: &str,
) -> Result<()> {
    let mut create_tag = ctx.command_in("git", &ctx.repo_root);
    create_tag.args(["tag", "-s", tag, "-m", message, commit]);
    run_checked(&mut create_tag)?;

    let mut verify_tag = ctx.command_in("git", &ctx.repo_root);
    verify_tag.args(["verify-tag", tag]);
    run_checked(&mut verify_tag).with_context(|| format!("created tag {tag} is not signed"))
}

/// `plugins-v3/<plugin-id>/v<semver>`: one component's release tag, as opposed
/// to the `plugins-v3/release/...` trigger tag that publishes a batch of them.
fn is_plugin_v3_release_tag(tag: &str) -> bool {
    let Some(spec) = tag.strip_prefix(&format!("{}/", official_plugin_release_tag_prefix())) else {
        return false;
    };
    let Some((plugin_id, version)) = spec.rsplit_once("/v") else {
        return false;
    };
    !plugin_id.is_empty() && !plugin_id.contains('/') && Version::parse(version).is_ok()
}

/// `rule-packs/<id>/v<semver>`: the rule-pack half of a release trigger. A
/// catalog-only republication cannot rebuild these, so it refuses to run at a
/// commit that carries them rather than silently dropping them.
fn is_rule_pack_release_tag(tag: &str) -> bool {
    let Some(spec) = tag.strip_prefix("rule-packs/") else {
        return false;
    };
    let Some((rule_pack_id, version)) = spec.rsplit_once("/v") else {
        return false;
    };
    !rule_pack_id.is_empty() && !rule_pack_id.contains('/') && Version::parse(version).is_ok()
}

/// The trigger tag a catalog-only republication pushes. It keeps the ordinary
/// trigger prefix so the workflow's `on: push` filter and the signing identity
/// stay unchanged, and carries the source commit so the workflow can find the
/// component tags whose catalog snippets it republishes.
fn catalog_only_release_tag_name(ctx: &TaskContext, source_short_sha: &str) -> Result<String> {
    let release_tag = repo_release_tag_name(ctx)?;
    let suffix = release_tag
        .strip_prefix(&repo_release_tag_prefix())
        .context("release trigger tag has an unexpected prefix")?;
    Ok(format!(
        "{}catalog-{suffix}-from-{source_short_sha}",
        repo_release_tag_prefix()
    ))
}

fn maintenance_line_latest(plugin_id: &str, candidate: &Version, tags: &str) -> Result<Version> {
    if !candidate.pre.is_empty() || !candidate.build.is_empty() {
        bail!("maintenance publication requires a stable patch version");
    }
    tags.lines()
        .filter_map(|tag| release_tag_version(plugin_id, tag))
        .filter(|version| {
            version.major == candidate.major
                && version.minor == candidate.minor
                && version.pre.is_empty()
                && version.build.is_empty()
        })
        .max()
        .context(
            "maintenance publication requires an existing release on the same major/minor line",
        )
}

fn validate_maintenance_publication(args: &ReleasePublishTagsArgs) -> Result<()> {
    if let Some(source) = args.maintenance_ref.as_deref()
        && (source.is_empty()
            || source.starts_with('-')
            || args.plugin_ids.len() != 1
            || !args.plugin_sources.is_empty()
            || !args.rule_pack_ids.is_empty()
            || args.resume
            || args.catalog_only_from.is_some())
    {
        bail!(
            "--maintenance-ref requires a source ref and exactly one --plugin-id; it cannot publish rule packs, resume, or republish a catalog (use --plugin-source to combine lines)"
        );
    }
    if !args.plugin_sources.is_empty() && (args.resume || args.catalog_only_from.is_some()) {
        bail!(
            "--plugin-source publishes from a signed ancestor; it cannot resume or republish a catalog"
        );
    }
    let mut seen = BTreeSet::new();
    for spec in &args.plugin_sources {
        if !seen.insert(parse_plugin_source(spec)?) {
            bail!("--plugin-source {spec} is given twice");
        }
    }
    Ok(())
}

fn parse_plugin_source(spec: &str) -> Result<(String, String)> {
    let parsed = spec.split_once('=').and_then(|(plugin_id, reference)| {
        let plugin_id = plugin_id.trim();
        let reference = reference.trim();
        (!plugin_id.is_empty()
            && !plugin_id.contains('/')
            && !reference.is_empty()
            && !reference.starts_with('-'))
        .then(|| (plugin_id.to_string(), reference.to_string()))
    });
    parsed.ok_or_else(|| anyhow!("--plugin-source takes PLUGIN_ID=REF; got {spec:?}"))
}

/// Every plugin published from a commit other than HEAD, as (plugin id,
/// ref). `--maintenance-ref` is the single-plugin spelling of the same thing.
fn plugin_sources(args: &ReleasePublishTagsArgs) -> Result<Vec<(String, String)>> {
    if let Some(reference) = args.maintenance_ref.as_deref() {
        return Ok(vec![(args.plugin_ids[0].clone(), reference.to_string())]);
    }
    args.plugin_sources
        .iter()
        .map(|spec| parse_plugin_source(spec))
        .collect()
}

/// One plugin version a trigger publishes, pinned to the commit it is built
/// from. The trigger tag's body lists these so the workflow builds each one
/// from its own commit (its own lockfile and SDK) with the trigger's xtask.
#[derive(Clone, Debug, PartialEq, Eq)]
struct ReleaseComponent {
    plugin_id: String,
    version: Version,
    commit: String,
    tag_name: String,
}

/// Official plugin crate manifests tracked at `commit`, as
/// (repo-relative Cargo.toml path, manifest text), without checking out.
fn plugin_manifests_at_commit(ctx: &TaskContext, commit: &str) -> Result<Vec<(String, String)>> {
    let roots = plugin_inventory_roots();
    let mut args = vec!["ls-tree", "-r", "--name-only", commit, "--"];
    args.extend(roots.iter().copied());
    let listing = git_capture(ctx, &args)?;
    let mut manifests = Vec::new();
    for path in listing
        .lines()
        .map(str::trim)
        .filter(|path| !path.is_empty())
    {
        let parts = path.split('/').collect::<Vec<_>>();
        if parts.len() != 3 || parts[2] != "Cargo.toml" || !roots.contains(&parts[0]) {
            continue;
        }
        let text = git_capture(ctx, &["show", &format!("{commit}:{path}")])?;
        manifests.push((path.to_string(), text));
    }
    Ok(manifests)
}

fn release_component_at_commit(
    ctx: &TaskContext,
    plugin_id: &str,
    commit: &str,
) -> Result<ReleaseComponent> {
    let temp = tempfile::tempdir()?;
    let manifest = temp.path().join("Cargo.toml");
    for (path, text) in plugin_manifests_at_commit(ctx, commit)? {
        // Only the manifest naming this plugin id has to parse with today's
        // rules; unrelated manifests at an old commit are skipped untouched.
        if !text.contains(plugin_id) {
            continue;
        }
        fs::write(&manifest, &text)?;
        if !is_plugin_crate(&manifest)? {
            continue;
        }
        let metadata =
            plugin_manifest_metadata(&manifest).with_context(|| format!("{path} at {commit}"))?;
        if !metadata.official || metadata.plugin_id.as_deref() != Some(plugin_id) {
            continue;
        }
        if !metadata.catalog_versions.contains(&CatalogVersion::V3) {
            bail!("{plugin_id} at {commit} ({path}) does not publish catalog v3");
        }
        let version =
            version_from_manifest(&manifest).with_context(|| format!("{path} at {commit}"))?;
        return Ok(ReleaseComponent {
            plugin_id: plugin_id.to_string(),
            tag_name: official_plugin_release_tag(plugin_id, &version.to_string()),
            version,
            commit: commit.to_string(),
        });
    }
    bail!("{plugin_id} is not an official plugin crate at {commit}")
}

/// A sourced component is either newer than everything published for the
/// plugin (an ordinary release built from a non-HEAD commit) or a stable
/// patch on an already released major/minor line (maintenance).
fn sourced_component_is_publishable(
    plugin_id: &str,
    candidate: &Version,
    tags: &str,
) -> Result<()> {
    // Only the v3 lane counts, as for HEAD targets: legacy and v2 tag
    // families neither block a newer v3 version nor open a line for it.
    let v3_prefix = release_tag_v3_prefix(plugin_id);
    let v3_tags = tags
        .lines()
        .filter(|tag| tag.starts_with(&v3_prefix))
        .collect::<Vec<_>>()
        .join("\n");
    let latest = v3_tags
        .lines()
        .filter_map(|tag| release_tag_version(plugin_id, tag))
        .max();
    match latest {
        Some(latest) if candidate <= &latest => {
            let line_latest = maintenance_line_latest(plugin_id, candidate, &v3_tags)?;
            if candidate <= &line_latest {
                bail!(
                    "{plugin_id} {candidate} is not newer than {line_latest}, the latest release on its line"
                );
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

/// Subject plus, when plugins are published, one `component <tag> <commit>`
/// body line per plugin component. The workflow reads these lines from the
/// signed trigger instead of looking for tags at the trigger commit.
fn release_trigger_message(components: &[ReleaseComponent], rule_pack_tags: &[String]) -> String {
    let names = components
        .iter()
        .map(|component| component.tag_name.as_str())
        .chain(rule_pack_tags.iter().map(String::as_str))
        .collect::<Vec<_>>();
    let mut message = format!(
        "Release trigger for {}\n\ncomponents {}\n",
        names.join(", "),
        components.len()
    );
    for component in components {
        message.push_str(&format!(
            "component {} {}\n",
            component.tag_name, component.commit
        ));
    }
    message
}

/// Plugin components (tag, commit) a release trigger lists in its body, or
/// `None` when the tag carries no `components` marker (a trigger created
/// before component lines existed, or not a release trigger at all).
fn release_trigger_components(
    ctx: &TaskContext,
    trigger_tag: &str,
) -> Result<Option<Vec<(String, String)>>> {
    let body = git_capture(
        ctx,
        &["tag", "-l", "--format=%(contents:body)", trigger_tag],
    )?;
    let mut declared = None;
    let mut components = Vec::new();
    for line in body.lines().map(|line| line.trim_end_matches('\r')) {
        let fields = line.split_whitespace().collect::<Vec<_>>();
        match fields.as_slice() {
            ["components", count] => {
                declared = Some(count.parse::<usize>().with_context(|| {
                    format!("{trigger_tag} carries an invalid components marker: {line}")
                })?);
            }
            ["component", tag, commit] if is_plugin_v3_release_tag(tag) => {
                components.push((tag.to_string(), commit.to_string()));
            }
            ["component", ..] => bail!("{trigger_tag} carries a malformed component line: {line}"),
            _ => {}
        }
    }
    match declared {
        Some(count) if count == components.len() => Ok(Some(components)),
        Some(count) => bail!(
            "{trigger_tag} declares {count} components but lists {}",
            components.len()
        ),
        None => Ok(None),
    }
}

/// Every plugin v3 component tag published at `commit`: tags pointing at
/// it plus the components listed by release triggers created there (which
/// may point at earlier commits). Each is returned with its own commit.
fn plugin_components_published_at(
    ctx: &TaskContext,
    commit: &str,
) -> Result<Vec<(String, String)>> {
    let mut components = BTreeMap::new();
    let pointing = git_capture(ctx, &["tag", "--points-at", commit])?;
    for tag in pointing.lines().filter(|tag| is_plugin_v3_release_tag(tag)) {
        components.insert(tag.to_string(), commit.to_string());
    }
    let trigger_prefix = repo_release_tag_prefix();
    let catalog_only_prefix = format!("{trigger_prefix}catalog-");
    for trigger in pointing
        .lines()
        .filter(|tag| tag.starts_with(&trigger_prefix) && !tag.starts_with(&catalog_only_prefix))
    {
        for (tag, tag_commit) in release_trigger_components(ctx, trigger)?.unwrap_or_default() {
            if let Some(previous) = components.insert(tag.clone(), tag_commit.clone())
                && previous != tag_commit
            {
                bail!(
                    "{tag} is listed at both {previous} and {tag_commit} by triggers at {commit}"
                );
            }
        }
    }
    Ok(components.into_iter().collect())
}

fn publication_source_commit(
    ctx: &TaskContext,
    source_ref: Option<&str>,
    merge_commit: &str,
) -> Result<String> {
    let Some(source_ref) = source_ref else {
        return Ok(merge_commit.to_string());
    };
    let source = git_capture(
        ctx,
        &["rev-parse", "--verify", &format!("{source_ref}^{{commit}}")],
    )?
    .trim()
    .to_string();
    run_checked(
        ctx.command_in("git", &ctx.repo_root)
            .args(["verify-commit", &source]),
    )
    .context("maintenance source commit must have a valid signature")?;
    let mut ancestor = ctx.command_in("git", &ctx.repo_root);
    ancestor.args(["merge-base", "--is-ancestor", &source, merge_commit]);
    if !run_status(&mut ancestor)?.success() {
        bail!("maintenance source {source} is not included in merged PR commit {merge_commit}");
    }
    Ok(source)
}

fn run_release_publish_tags(ctx: &TaskContext, args: ReleasePublishTagsArgs) -> Result<()> {
    validate_maintenance_publication(&args)?;
    if args.resume
        && !matches!(
            (args.plugin_ids.len(), args.rule_pack_ids.len()),
            (0, 1) | (1, 0)
        )
    {
        bail!("--resume requires exactly one --rule-pack-id or exactly one --plugin-id, not both");
    }
    if args.catalog_only_from.is_some()
        && (args.resume || !args.plugin_ids.is_empty() || !args.rule_pack_ids.is_empty())
    {
        bail!(
            "--catalog-only-from republishes whatever the source commit tagged; it takes no --resume, --plugin-id, or --rule-pack-id"
        );
    }
    step("Checking merged release PR");
    require_clean_worktree(ctx)?;
    fetch_origin_main_and_tags(ctx)?;
    let merge_commit = merged_pull_request_commit(ctx, args.pr, "main")?;
    let head = git_capture(ctx, &["rev-parse", "HEAD"])?;
    if head.trim() != merge_commit {
        bail!(
            "local HEAD {} does not match the merged PR #{} commit {merge_commit}; the trigger is always created there, and --plugin-source names the commits other lines build from",
            head.trim(),
            args.pr
        );
    }
    let mut ancestor = ctx.command_in("git", &ctx.repo_root);
    let remote_base = "refs/remotes/origin/main";
    ancestor.args(["merge-base", "--is-ancestor", &merge_commit, remote_base]);
    if !run_status(&mut ancestor)?.success() {
        bail!("merged pull request commit {merge_commit} is not reachable from {remote_base}")
    }
    ok(format!("PR #{} merged at {}", args.pr, merge_commit));

    if args.resume
        && let [plugin_id] = args.plugin_ids.as_slice()
    {
        return resume_plugin_tags(ctx, plugin_id, &merge_commit);
    }

    if let Some(source_ref) = args.catalog_only_from.as_deref() {
        step(format!(
            "Selecting catalog-only release source {source_ref}"
        ));
        let source_object = format!("{source_ref}^{{commit}}");
        let source_commit = git_capture(ctx, &["rev-parse", "--verify", &source_object])?
            .trim()
            .to_string();
        let mut source_ancestor = ctx.command_in("git", &ctx.repo_root);
        source_ancestor.args(["merge-base", "--is-ancestor", &source_commit, "HEAD"]);
        if !run_status(&mut source_ancestor)?.success() {
            bail!("catalog-only source {source_commit} is not an ancestor of HEAD")
        }

        let source_tags = git_capture(ctx, &["tag", "--points-at", &source_commit])?;
        let rule_pack_tags = source_tags
            .lines()
            .filter(|tag| is_rule_pack_release_tag(tag))
            .collect::<Vec<_>>();
        if !rule_pack_tags.is_empty() {
            bail!(
                "catalog-only republication covers plugin components only, but {source_commit} also carries rule-pack tags: {}",
                rule_pack_tags.join(", ")
            )
        }
        let component_tags = plugin_components_published_at(ctx, &source_commit)?;
        if component_tags.is_empty() {
            bail!("catalog-only source {source_commit} has no plugin-v3 component tags")
        }
        for (tag, tag_commit) in &component_tags {
            let mut verify_tag = ctx.command_in("git", &ctx.repo_root);
            verify_tag.args(["verify-tag", tag]);
            run_checked(&mut verify_tag)
                .with_context(|| format!("catalog-only source tag {tag} is not signed"))?;
            let target = git_capture(ctx, &["rev-parse", &format!("refs/tags/{tag}^{{commit}}")])?;
            if target.trim() != tag_commit {
                bail!(
                    "catalog-only source tag {tag} points at {}, not {tag_commit}",
                    target.trim()
                );
            }
            println!("   {tag} at {tag_commit}");
        }

        let source_short_sha = git_capture(ctx, &["rev-parse", "--short=12", &source_commit])?;
        let release_tag = catalog_only_release_tag_name(ctx, source_short_sha.trim())?;
        verify_tag_absent_locally_and_remotely(ctx, &release_tag)?;
        step(format!(
            "Creating signed catalog-only trigger {release_tag}"
        ));
        create_and_verify_signed_tag(
            ctx,
            &release_tag,
            &format!("Catalog-only release trigger from {source_commit}"),
        )?;
        step("Pushing catalog-only release trigger tag");
        let mut push_trigger = ctx.command_in("git", &ctx.repo_root);
        push_trigger.args(["push", "origin", &release_tag]);
        run_checked(&mut push_trigger)?;
        ok(format!(
            "Pushed catalog-only trigger tag {release_tag} for {} signed component tag(s)",
            component_tags.len()
        ));
        return Ok(());
    }

    step("Selecting manifest versions to publish");
    let sources = plugin_sources(&args)?;
    let selected_plugin_ids = if args.maintenance_ref.is_some() {
        BTreeSet::new()
    } else {
        args.plugin_ids.iter().cloned().collect::<BTreeSet<_>>()
    };
    let selected_rule_pack_ids = args.rule_pack_ids.into_iter().collect::<BTreeSet<_>>();
    let head_targets = if selected_plugin_ids.is_empty()
        && (!selected_rule_pack_ids.is_empty() || !sources.is_empty())
    {
        Vec::new()
    } else {
        publishable_release_targets(ctx, &selected_plugin_ids)?
    };
    let mut components = head_targets
        .iter()
        .map(|target| ReleaseComponent {
            plugin_id: target.plugin_id.clone(),
            version: target.current_version.clone(),
            commit: merge_commit.clone(),
            tag_name: target.tag_name.clone(),
        })
        .collect::<Vec<_>>();
    let published_tags = git_capture(ctx, &["tag"])?;
    for (plugin_id, reference) in &sources {
        // The central catalog is prepared from HEAD's manifests, so the plugin
        // must still publish v3 there or the sourced release would be built
        // and then left out of the catalog.
        if !official_plugin_catalog_versions(ctx, plugin_id)?.contains(&CatalogVersion::V3) {
            bail!(
                "{plugin_id} does not publish catalog v3 at HEAD, so a sourced release of it cannot enter the catalog"
            );
        }
        let commit = publication_source_commit(ctx, Some(reference), &merge_commit)?;
        let component = release_component_at_commit(ctx, plugin_id, &commit)?;
        sourced_component_is_publishable(plugin_id, &component.version, &published_tags)?;
        components.push(component);
    }
    let mut selected_tags = BTreeSet::new();
    for component in &components {
        if !selected_tags.insert(component.tag_name.clone()) {
            bail!(
                "{} is selected from more than one source",
                component.tag_name
            );
        }
    }
    let rule_pack_tags = selected_rule_pack_tags(ctx, &selected_rule_pack_ids)?;
    if components.is_empty() && rule_pack_tags.is_empty() {
        bail!("no selected plugin or rule-pack versions are publishable");
    }
    if args.resume {
        return resume_signed_tags(ctx, &rule_pack_tags[0], &[], &merge_commit);
    }
    let mut component_tags = components
        .iter()
        .map(|component| component.tag_name.clone())
        .collect::<Vec<_>>();
    component_tags.extend(rule_pack_tags.iter().cloned());
    for component in &components {
        println!("   {} at {}", component.tag_name, component.commit);
    }
    for tag in &rule_pack_tags {
        println!("   {tag} at {merge_commit}");
    }
    for tag in &component_tags {
        verify_tag_absent_locally_and_remotely(ctx, tag)?;
    }
    let release_tag = repo_release_tag_name(ctx)?;
    verify_tag_absent_locally_and_remotely(ctx, &release_tag)?;

    for component in &components {
        step(format!(
            "Creating signed tag {} at {}",
            component.tag_name, component.commit
        ));
        create_and_verify_signed_tag_at(
            ctx,
            &component.tag_name,
            &format!("Release {}", component.tag_name),
            &component.commit,
        )?;
    }
    for tag in &rule_pack_tags {
        step(format!("Creating signed tag {tag}"));
        create_and_verify_signed_tag(ctx, tag, &format!("Release {tag}"))?;
    }
    step("Pushing component tags");
    let mut push_tags = ctx.command_in("git", &ctx.repo_root);
    push_tags.arg("push").arg("origin");
    for tag in &component_tags {
        push_tags.arg(tag);
    }
    run_checked(&mut push_tags)?;

    step(format!("Creating signed release trigger tag {release_tag}"));
    create_and_verify_signed_tag(
        ctx,
        &release_tag,
        &release_trigger_message(&components, &rule_pack_tags),
    )?;
    step("Pushing release trigger tag");
    let mut push_trigger = ctx.command_in("git", &ctx.repo_root);
    push_trigger.args(["push", "origin", &release_tag]);
    run_checked(&mut push_trigger)?;

    ok(format!(
        "Pushed {} component tag(s) and trigger tag {release_tag}",
        component_tags.len()
    ));
    Ok(())
}

/// Publish, or resume publishing, the manifest version of exactly one plugin
/// at the merged commit with stable tag names, so an automated publisher can
/// rerun after any interruption and converge on the same signed objects
/// instead of minting a second release.
///
/// The version must be newer than every other v3 release of the plugin; its
/// own tag may already exist only if it targets this commit and verifies.
fn resume_plugin_tags(ctx: &TaskContext, plugin_id: &str, commit: &str) -> Result<()> {
    step(format!("Resuming signed tags for {plugin_id} at {commit}"));
    let component = release_component_at_commit(ctx, plugin_id, commit)?;
    let tags = git_capture(ctx, &["tag"])?;
    resumed_plugin_component_is_publishable(&component, &tags)?;
    println!("   {} at {}", component.tag_name, component.commit);
    let tag_name = component.tag_name.clone();
    resume_signed_tags(ctx, &tag_name, &[component], commit)
}

/// A resumed plugin component is newer than every other v3 release of the
/// plugin. Its own tag is ignored here; whether an existing one may be reused
/// is decided by its signature and target.
fn resumed_plugin_component_is_publishable(component: &ReleaseComponent, tags: &str) -> Result<()> {
    let prefix = release_tag_v3_prefix(&component.plugin_id);
    let latest_other = tags
        .lines()
        .map(str::trim)
        .filter(|tag| *tag != component.tag_name)
        .filter_map(|tag| {
            tag.strip_prefix(&prefix)
                .and_then(|version| Version::parse(version).ok())
        })
        .max();
    if let Some(latest) = latest_other
        && component.version <= latest
    {
        bail!(
            "{} {} is not newer than its latest v3 release {latest}",
            component.plugin_id,
            component.version
        );
    }
    Ok(())
}

/// Resume the same signed objects after an interrupted automated update.
/// Existing refs must retain both their verified signature and target commit.
/// `components` are the plugin components the trigger lists (none for a rule
/// pack); an existing trigger at the commit must list exactly those.
fn resume_signed_tags(
    ctx: &TaskContext,
    component_tag: &str,
    components: &[ReleaseComponent],
    commit: &str,
) -> Result<()> {
    // The trigger is settled first so a mismatch creates no tag at all.
    let trigger_tag = match existing_release_trigger_for_commit(ctx, commit)? {
        Some(existing) => {
            if !components.is_empty() {
                let listed = release_trigger_components(ctx, &existing)?.unwrap_or_default();
                let expected = components
                    .iter()
                    .map(|component| (component.tag_name.clone(), component.commit.clone()))
                    .collect::<Vec<_>>();
                if listed != expected {
                    bail!(
                        "cannot resume: signed release trigger {existing} at {commit} does not list exactly {component_tag}"
                    );
                }
            }
            existing
        }
        None => resumable_release_trigger(ctx, component_tag, commit)?,
    };
    let mut tags_to_push = Vec::new();
    if ensure_resumable_signed_tag(ctx, component_tag, commit)? {
        tags_to_push.push(component_tag.to_string());
    }
    if ensure_resumable_signed_tag_listing(ctx, &trigger_tag, commit, components)? {
        tags_to_push.push(trigger_tag.clone());
    }
    if !tags_to_push.is_empty() {
        let mut push = ctx.command_in("git", &ctx.repo_root);
        push.args(["push", "--atomic", "origin"]);
        for tag in &tags_to_push {
            push.arg(tag);
        }
        run_checked(&mut push)?;
    }
    ok(format!(
        "Signed pack tags are present for {component_tag} at {commit}"
    ));
    Ok(())
}

/// Stable resume-only trigger name. Normal publication continues to use the
/// timestamped `repo_release_tag_name`; retries must instead converge on the
/// same tag for the selected pack version and merged commit.
fn resumable_release_trigger(
    ctx: &TaskContext,
    component_tag: &str,
    commit: &str,
) -> Result<String> {
    let resolved = git_capture(ctx, &["rev-parse", &format!("{commit}^{{commit}}")])?;
    let short = resolved.trim().chars().take(12).collect::<String>();
    // The release workflow accepts one path segment after its tag prefix.
    let component = component_tag.replace('/', "_");
    Ok(format!(
        "{}resume-{component}-{short}",
        repo_release_tag_prefix()
    ))
}

/// Returns true when a verified local tag still has to be pushed. A remote-only
/// tag is refused: the preceding tag fetch must have made its signed object
/// available locally before an idempotent retry can trust it.
fn ensure_resumable_signed_tag(ctx: &TaskContext, tag: &str, commit: &str) -> Result<bool> {
    ensure_resumable_signed_tag_listing(ctx, tag, commit, &[])
}

/// As [`ensure_resumable_signed_tag`]; a trigger it creates lists `components`.
fn ensure_resumable_signed_tag_listing(
    ctx: &TaskContext,
    tag: &str,
    commit: &str,
    components: &[ReleaseComponent],
) -> Result<bool> {
    let head = git_capture(ctx, &["rev-parse", "HEAD"])?;
    if head.trim() != commit {
        bail!("cannot resume {tag}: requested commit is not HEAD");
    }
    let reference = format!("refs/tags/{tag}");
    let mut exists = ctx.command_in("git", &ctx.repo_root);
    exists.args(["show-ref", "--verify", "--quiet", &reference]);
    if !run_status(&mut exists)?.success() {
        if remote_tag_exists(ctx, tag)? {
            bail!("cannot resume {tag}: remote tag was not fetched locally");
        }
        let message = if tag.starts_with(&repo_release_tag_prefix()) {
            // A resumed pack release has no plugin components, but the signed
            // trigger must still declare that explicitly to the publisher.
            release_trigger_message(components, &[])
        } else {
            format!("Release {tag}")
        };
        create_and_verify_signed_tag(ctx, tag, &message)?;
        return Ok(true);
    }

    let target = git_capture(ctx, &["rev-parse", &format!("{reference}^{{commit}}")])?;
    if target.trim() != commit {
        bail!("cannot resume {tag}: existing tag targets a different commit");
    }
    let mut verify = ctx.command_in("git", &ctx.repo_root);
    verify.args(["verify-tag", tag]);
    run_checked(&mut verify).with_context(|| format!("cannot resume unverified tag {tag}"))?;
    let local = git_capture(ctx, &["rev-parse", &reference])?;
    let remote = git_capture(ctx, &["ls-remote", "--tags", "origin", &reference])?;
    match remote.split_whitespace().next() {
        Some(remote_object) if remote_object != local.trim() => {
            bail!("cannot resume {tag}: local and remote tag objects differ");
        }
        Some(_) => Ok(false),
        None => Ok(true),
    }
}

fn existing_release_trigger_for_commit(ctx: &TaskContext, commit: &str) -> Result<Option<String>> {
    let pattern = format!("{}*", repo_release_tag_prefix());
    let candidates = git_capture(ctx, &["tag", "--list", &pattern])?;
    let mut matching = Vec::new();
    for tag in candidates.lines().filter(|tag| !tag.trim().is_empty()) {
        let target = git_capture(ctx, &["rev-parse", &format!("refs/tags/{tag}^{{commit}}")])?;
        if target.trim() == commit {
            let mut verify = ctx.command_in("git", &ctx.repo_root);
            verify.args(["verify-tag", tag]);
            run_checked(&mut verify)
                .with_context(|| format!("cannot resume unverified release trigger {tag}"))?;
            if release_trigger_components(ctx, tag)?.is_none() {
                bail!(
                    "cannot resume {tag}: signed trigger has no components marker; preserve the tag and recover through release-plugin-v3 workflow_dispatch at this release commit"
                );
            }
            matching.push(tag.to_string());
        }
    }
    if matching.len() > 1 {
        bail!("cannot resume: multiple signed release triggers target {commit}");
    }
    Ok(matching.pop())
}

fn run_release_targets(
    ctx: &TaskContext,
    targets: Vec<ReleaseTarget>,
    options: &ReleaseOptions,
) -> Result<()> {
    run_prepare_release_targets(ctx, targets, options)
}

fn wasm_filename_for_manifest(cargo_toml: &Path) -> Result<String> {
    Ok(crate_name_from_manifest(cargo_toml)?.replace('-', "_") + ".wasm")
}

fn ensure_lockfile(ctx: &TaskContext, plugin_dir: &Path) -> Result<()> {
    let lockfile = plugin_dir.join("Cargo.lock");
    if lockfile.is_file() {
        return Ok(());
    }

    step(format!("Generating lockfile for {}", plugin_dir.display()));
    let mut command = repo_cargo_command_in(ctx, plugin_dir)?;
    command.args(["generate-lockfile", "--offline"]);
    run_checked(&mut command)
        .with_context(|| format!("failed to generate lockfile for {}", plugin_dir.display()))
}

fn refresh_lockfile(ctx: &TaskContext, plugin_dir: &Path) -> Result<()> {
    step(format!("Refreshing lockfile for {}", plugin_dir.display()));
    let mut command = repo_cargo_command_in(ctx, plugin_dir)?;
    command.args(["generate-lockfile", "--offline"]);
    run_checked(&mut command)
        .with_context(|| format!("failed to refresh lockfile for {}", plugin_dir.display()))
}

fn prefetch_plugin_dependencies(ctx: &TaskContext, plugin_dir: &Path) -> Result<()> {
    let lockfile = plugin_dir.join("Cargo.lock");
    if !lockfile.is_file() {
        bail!(
            "missing lockfile for {}; run cargo xtask release-changed --prepare before publishing",
            plugin_dir.display()
        );
    }

    step(format!(
        "Prefetching dependencies for {}",
        plugin_dir.display()
    ));
    let mut host_command = repo_cargo_command_in(ctx, plugin_dir)?;
    host_command.args(["fetch", "--locked"]);
    run_checked(&mut host_command).with_context(|| {
        format!(
            "failed to prefetch host dependencies for {}",
            plugin_dir.display()
        )
    })?;

    let target = COMPONENT_WASM_TARGET;
    let mut target_command = repo_cargo_command_in(ctx, plugin_dir)?;
    target_command.args(["fetch", "--locked", "--target", target]);
    run_checked(&mut target_command).with_context(|| {
        format!(
            "failed to prefetch {target} dependencies for {}",
            plugin_dir.display()
        )
    })
}

fn wasm_variant_target_dir(plugin_dir: &Path, feature_set: &WasmFeatureSet) -> PathBuf {
    cargo_target_dir(plugin_dir)
        .join("variants")
        .join(feature_set.target_dir_component())
}

fn append_rustflags(command: &mut Command, flag: &str) {
    let existing = env::var("RUSTFLAGS").unwrap_or_default();
    let combined = if existing.trim().is_empty() {
        flag.to_string()
    } else {
        format!("{existing} {flag}")
    };
    command.env("RUSTFLAGS", combined);
}

fn build_plugin_wasm(
    ctx: &TaskContext,
    plugin_dir: &Path,
    feature_set: &WasmFeatureSet,
) -> Result<PathBuf> {
    let cargo_toml = plugin_dir.join("Cargo.toml");
    validate_plugin_release_profile(&cargo_toml)?;
    let wasm_filename = wasm_filename_for_manifest(&cargo_toml)?;
    let command_wasm_filename = crate_name_from_manifest(&cargo_toml)? + ".wasm";
    let target = COMPONENT_WASM_TARGET;

    step(format!("Building {}", plugin_dir.display()));
    ensure_lockfile(ctx, plugin_dir)?;
    let mut build = wasm_build_command_in(ctx, plugin_dir, target)?;
    build.env(
        "CARGO_TARGET_DIR",
        wasm_variant_target_dir(plugin_dir, feature_set),
    );
    build.env(
        "SCRYER_WASM_REQUIRED_FEATURES",
        feature_set.required_features_env_value(),
    );
    if let Some(rust_target_feature_flag) = feature_set.rust_target_feature_flag() {
        append_rustflags(&mut build, &rust_target_feature_flag);
    }
    build.args(["build", "--profile", "plugin-release", "--target", target]);
    // A local SDK override deliberately replaces a locked git source, which
    // cargo can only honour by rewriting the plugin's lockfile — so `--locked`
    // and the override are mutually exclusive. Outside an override the lockfile
    // stays authoritative.
    if local_sdk_override_path()?.is_none() {
        build.arg("--locked");
    }
    build.arg("--offline");
    run_checked(&mut build)?;

    let artifact_dir = wasm_variant_target_dir(plugin_dir, feature_set)
        .join(target)
        .join("plugin-release");
    select_built_wasm(&artifact_dir, &wasm_filename, &command_wasm_filename)
}

/// Pick the artifact `cargo build` produced.
///
/// A `cdylib` component lands under the manifest's `[lib] name`; a command
/// module lands under the crate name. Both are checked because `xtask` still
/// accepts a third-party command-model plugin.
fn select_built_wasm(
    artifact_dir: &Path,
    lib_wasm_filename: &str,
    command_wasm_filename: &str,
) -> Result<PathBuf> {
    let command_wasm = artifact_dir.join(command_wasm_filename);
    if command_wasm.is_file() {
        return Ok(command_wasm);
    }
    let built_wasm = artifact_dir.join(lib_wasm_filename);
    if built_wasm.is_file() {
        return Ok(built_wasm);
    }
    bail!(
        "expected WASM at {} or {} but neither was found",
        built_wasm.display(),
        command_wasm.display()
    )
}

/// Read a plugin's descriptor out of its built artifact.
///
/// There is exactly one supported shape: a WASI Preview 2 **component** that
/// carries the descriptor custom section. Every plugin family ships one, so a
/// core module — a Preview 1 command plugin, a legacy reactor, anything else —
/// is simply not a valid plugin artifact and gets a hard error naming the
/// section it lacks.
fn load_descriptor_from_wasm(wasm_path: &Path) -> Result<PluginDescriptor> {
    Ok(describe_plugin_wasm(wasm_path)?.descriptor)
}

/// [`load_descriptor_from_wasm`], keeping the document the plugin wrote beside
/// the typed view of it.
fn describe_plugin_wasm(wasm_path: &Path) -> Result<component_descriptor::DescribedPlugin> {
    let bytes =
        fs::read(wasm_path).with_context(|| format!("failed to read {}", wasm_path.display()))?;
    if let Some(described) = component_descriptor::describe_component(&bytes)? {
        return Ok(described);
    }

    bail!(
        "{} is not a WASI Preview 2 component carrying the `{PLUGIN_DESCRIPTOR_CUSTOM_SECTION_V1}` \
custom section; core modules are no longer a supported plugin artifact — rebuild this plugin as a \
`{COMPONENT_WASM_TARGET}` component",
        wasm_path.display()
    )
}

fn validate_descriptor_contract(descriptor: &PluginDescriptor) -> Result<()> {
    validate_plugin_descriptor_sdk_contract(descriptor, &descriptor.sdk_version)
        .map_err(anyhow::Error::msg)?;
    if descriptor.id.trim().is_empty() {
        bail!("descriptor id must not be empty");
    }
    if descriptor.provider_type().trim().is_empty() {
        bail!("{}: provider_type must not be empty", descriptor.id);
    }
    validate_plugin_descriptor_host_permissions(descriptor).map_err(anyhow::Error::msg)?;
    Ok(())
}

/// What decides which hosts a release is offered to.
#[derive(Clone, Debug, PartialEq, Eq)]
struct HostFloors {
    /// Lowest SDK `(major, minor)` the descriptor accepts.
    sdk: (u64, u64),
    min_scryer_version: Option<Version>,
}

impl HostFloors {
    /// The floors a plugin states in its manifest and lockfile. The descriptor
    /// accepts the SDK minor the plugin was built with and later ones, unless
    /// `package.metadata.scryer.sdk_floor` names an earlier minor.
    fn of_release(manifest: &str, lockfile: &str) -> Result<Self> {
        let lockfile = lockfile.parse::<DocumentMut>()?;
        let sdk = lockfile
            .get("package")
            .and_then(|packages| packages.as_array_of_tables())
            .into_iter()
            .flatten()
            .find(|package| {
                package.get("name").and_then(|name| name.as_str()) == Some("scryer-plugin-sdk")
            })
            .and_then(|package| package.get("version")?.as_str())
            .context("lockfile has no scryer-plugin-sdk")?;
        let sdk = Version::parse(sdk)?;
        let manifest = manifest.parse::<DocumentMut>()?;
        let metadata = manifest
            .get("package")
            .and_then(|package| package.get("metadata"))
            .and_then(|metadata| metadata.get("scryer"));
        let sdk = match metadata.and_then(|scryer| scryer.get("sdk_floor")) {
            Some(floor) => floor
                .as_str()
                .and_then(|floor| floor.split_once('.'))
                .and_then(|(major, minor)| Some((major.parse().ok()?, minor.parse().ok()?)))
                .context("package.metadata.scryer.sdk_floor must be \"<major>.<minor>\"")?,
            None => (sdk.major, sdk.minor),
        };
        let min_scryer_version = metadata
            .and_then(|scryer| scryer.get("min_scryer_version"))
            .and_then(|version| version.as_str())
            .map(Version::parse)
            .transpose()?;
        Ok(Self {
            sdk,
            min_scryer_version,
        })
    }
}

/// The floors in `plugin_dir`, which have to be the ones its descriptor
/// declares: a later release is compared with them.
fn stated_host_floors(
    plugin_dir: &Path,
    plugin_id: &str,
    sdk_constraint: &str,
) -> Result<HostFloors> {
    let read = |name: &str| {
        let path = plugin_dir.join(name);
        fs::read_to_string(&path).with_context(|| format!("failed to read {}", path.display()))
    };
    let stated = HostFloors::of_release(&read("Cargo.toml")?, &read("Cargo.lock")?)
        .with_context(|| format!("failed to read the floors of {}", plugin_dir.display()))?;
    let declared = sdk_constraint_floor(sdk_constraint)?;
    if stated.sdk != declared {
        bail!(
            "{plugin_id}: the descriptor accepts SDK {}.{} and later, but its manifest and lockfile state {}.{}; set package.metadata.scryer.sdk_floor = \"{}.{}\"",
            declared.0,
            declared.1,
            stated.sdk.0,
            stated.sdk.1,
            declared.0,
            declared.1
        );
    }
    Ok(stated)
}

fn sdk_constraint_floor(constraint: &str) -> Result<(u64, u64)> {
    semver::VersionReq::parse(constraint)?
        .comparators
        .iter()
        .find(|comparator| comparator.op == semver::Op::GreaterEq)
        .map(|comparator| (comparator.major, comparator.minor.unwrap_or(0)))
        .with_context(|| format!("SDK constraint '{constraint}' has no lower bound"))
}

/// A Scryer release and the SDK `(major, minor)` it was the first to ship.
struct SdkFirstHost {
    sdk: (u64, u64),
    scryer: (u64, u64, u64),
}

/// The Scryer release that first shipped each SDK `(major, minor)`, oldest
/// first. An SDK minor no release shipped is served by the next entry. Add a
/// line when a Scryer release ships a new SDK minor.
const SDK_FIRST_HOST: &[SdkFirstHost] = &[
    SdkFirstHost {
        sdk: (3, 0),
        scryer: (0, 16, 0),
    },
    SdkFirstHost {
        sdk: (3, 6),
        scryer: (0, 17, 0),
    },
    SdkFirstHost {
        sdk: (3, 7),
        scryer: (0, 18, 0),
    },
    SdkFirstHost {
        sdk: (3, 8),
        scryer: (0, 18, 21),
    },
    SdkFirstHost {
        sdk: (3, 10),
        scryer: (0, 19, 0),
    },
    SdkFirstHost {
        sdk: (3, 11),
        scryer: (0, 20, 0),
    },
    SdkFirstHost {
        sdk: (3, 12),
        scryer: (0, 21, 11),
    },
    SdkFirstHost {
        sdk: (3, 13),
        scryer: (0, 21, 12),
    },
    SdkFirstHost {
        sdk: (3, 15),
        scryer: (0, 21, 15),
    },
    SdkFirstHost {
        sdk: (3, 16),
        scryer: (0, 21, 17),
    },
    SdkFirstHost {
        sdk: (3, 19),
        scryer: (0, 21, 21),
    },
    SdkFirstHost {
        sdk: (3, 20),
        scryer: (0, 21, 22),
    },
    SdkFirstHost {
        sdk: (3, 22),
        scryer: (0, 24, 0),
    },
    SdkFirstHost {
        sdk: (3, 24),
        scryer: (0, 24, 1),
    },
];

/// The oldest Scryer release whose SDK is at least `sdk`, when one is recorded.
fn first_host_with_sdk(sdk: (u64, u64)) -> Option<Version> {
    SDK_FIRST_HOST
        .iter()
        .find(|entry| entry.sdk >= sdk)
        .map(|entry| Version::new(entry.scryer.0, entry.scryer.1, entry.scryer.2))
}

/// A higher SDK floor takes a plugin away from older hosts, so the release has
/// to state the host version it now needs: the first Scryer release with that
/// SDK, or a later one. For an SDK no recorded release ships, the host floor
/// has to rise with it.
fn check_sdk_floor(plugin_id: &str, released: &HostFloors, built: &HostFloors) -> Result<()> {
    if built.sdk <= released.sdk {
        return Ok(());
    }
    match first_host_with_sdk(built.sdk) {
        Some(needed) => {
            if built
                .min_scryer_version
                .as_ref()
                .is_none_or(|stated| *stated < needed)
            {
                bail!(
                    "{plugin_id}: the SDK constraint rose from >={}.{} to >={}.{}, which needs min_scryer_version {needed} or later",
                    released.sdk.0,
                    released.sdk.1,
                    built.sdk.0,
                    built.sdk.1
                );
            }
        }
        None => {
            if built.min_scryer_version <= released.min_scryer_version {
                bail!(
                    "{plugin_id}: the SDK constraint rose from >={}.{} to >={}.{}, but min_scryer_version did not rise",
                    released.sdk.0,
                    released.sdk.1,
                    built.sdk.0,
                    built.sdk.1
                );
            }
        }
    }
    Ok(())
}

fn check_sdk_floor_against_last_release(
    ctx: &TaskContext,
    plugin_dir: &Path,
    plugin_id: &str,
    built: &HostFloors,
) -> Result<()> {
    let Some(tag) = latest_plugin_v3_release_tag(ctx, plugin_id)? else {
        println!("   {plugin_id}: no earlier v3 release tag to compare");
        return Ok(());
    };
    let relative = plugin_dir
        .strip_prefix(&ctx.repo_root)
        .with_context(|| format!("{} is outside the repository", plugin_dir.display()))?;
    let released_file = |name: &str| {
        git_capture(
            ctx,
            &["show", &format!("{tag}:{}", relative.join(name).display())],
        )
    };
    let released =
        HostFloors::of_release(&released_file("Cargo.toml")?, &released_file("Cargo.lock")?)
            .with_context(|| format!("failed to read the floors of {tag}"))?;
    check_sdk_floor(plugin_id, &released, built)
}

fn run_plugin_validate(ctx: &TaskContext, args: PluginValidateArgs) -> Result<()> {
    let plugin_dir = if args.path.is_file() {
        args.path
            .parent()
            .ok_or_else(|| anyhow!("invalid plugin path {}", args.path.display()))?
            .to_path_buf()
    } else {
        args.path
    };
    let plugin_dir = if plugin_dir.is_absolute() {
        plugin_dir
    } else {
        ctx.repo_root.join(plugin_dir)
    };
    if !plugin_dir.join("Cargo.toml").is_file() {
        bail!("{} does not contain Cargo.toml", plugin_dir.display());
    }

    let manifest_metadata = plugin_manifest_metadata(&plugin_dir.join("Cargo.toml"))?;
    let mut descriptor = None;
    let mut descriptor_json = None;
    for feature_set in &manifest_metadata.feature_sets {
        let wasm_path = build_plugin_wasm(ctx, &plugin_dir, feature_set)?;
        let component_descriptor::DescribedPlugin {
            descriptor: current_descriptor,
            document: current_descriptor_json,
        } = describe_plugin_wasm(&wasm_path)?;
        validate_descriptor_contract(&current_descriptor)?;
        let (packaged, compressed, compressed_br, _) = optimize_and_compress_wasm(
            ctx,
            &wasm_path,
            &plugin_dir.join("target/validated-package"),
            feature_set,
            PluginArtifactLane::V3,
        )?;
        let expected: serde_json::Value = serde_json::from_slice(&current_descriptor_json)?;
        let packaged_bytes = fs::read(&packaged)?;
        let (_, embedded) = descriptor_custom_section(&packaged_bytes)?
            .ok_or_else(|| anyhow!("packaged plugin is missing its descriptor"))?;
        let actual: serde_json::Value = serde_json::from_slice(embedded)?;
        if actual != expected {
            bail!(
                "packaging changed the plugin's descriptor: {}",
                packaged.display()
            );
        }
        let decoded_zstd = zstd::decode_all(fs::File::open(&compressed)?)?;
        let mut decoded_br = Vec::new();
        std::io::Read::read_to_end(
            &mut brotli::Decompressor::new(fs::File::open(&compressed_br)?, 4096),
            &mut decoded_br,
        )?;
        if decoded_zstd != packaged_bytes || decoded_br != packaged_bytes {
            bail!("compressed plugin differs from the validated package");
        }
        ok(format!(
            "Validated packaged artifact {}",
            packaged.display()
        ));
        if let Some(expected_json) = &descriptor_json {
            if expected_json != &current_descriptor_json {
                bail!(
                    "{}: descriptor differs across feature_sets; baseline and optimized variants must expose the same contract",
                    plugin_dir.display()
                );
            }
        } else {
            descriptor_json = Some(current_descriptor_json);
            descriptor = Some(current_descriptor);
        }
    }
    let descriptor = descriptor.expect("feature_sets should never be empty");
    let floors = stated_host_floors(&plugin_dir, &descriptor.id, &descriptor.sdk_constraint)?;
    check_sdk_floor_against_last_release(ctx, &plugin_dir, &descriptor.id, &floors)?;
    ok(format!(
        "Validated {} {} ({}) across {} feature set(s)",
        descriptor.id,
        descriptor.version,
        descriptor.plugin_type(),
        manifest_metadata.feature_sets.len()
    ));
    Ok(())
}

fn run_doctor(ctx: &TaskContext) -> Result<()> {
    step("Checking plugin maintainer toolchain");
    for (tool, args) in [
        ("git", ["--version"].as_slice()),
        ("cargo", ["--version"].as_slice()),
        ("wasm-tools", ["--version"].as_slice()),
        ("zstd", ["--version"].as_slice()),
        ("cosign", ["version"].as_slice()),
        ("gh", ["--version"].as_slice()),
    ] {
        match ctx.command(tool).args(args).status() {
            Ok(status) if status.success() => ok(format!("{tool} available")),
            _ => bail!("{tool} unavailable or not healthy"),
        }
    }
    if let Some(path) = local_sdk_override_path()? {
        ok(format!(
            "temporary local scryer-plugin-sdk override active ({})",
            path.display()
        ));
    }
    require_wasm_targets(ctx)?;
    match current_sdk_dependency(ctx) {
        Ok(SdkDependency::Published(version)) => {
            match ensure_published_sdk_version(ctx, &version) {
                Ok(()) => ok("published scryer-plugin-sdk dependency is available"),
                Err(error) => warn(error.to_string()),
            }
        }
        Ok(SdkDependency::Git {
            reference, version, ..
        }) => {
            ok(format!(
                "temporary git-sourced scryer-plugin-sdk dependency active ({reference} -> {version})"
            ));
        }
        Err(error) => warn(error.to_string()),
    }
    ok(format!(
        "release artifacts are stripped with wasm-tools and compressed with zstd {ZSTD_LEVEL}"
    ));
    Ok(())
}

fn is_plugin_crate(manifest_path: &Path) -> Result<bool> {
    let document = fs::read_to_string(manifest_path)?
        .parse::<DocumentMut>()
        .with_context(|| format!("failed to parse {}", manifest_path.display()))?;
    if document
        .get("package")
        .and_then(|package| package.get("metadata"))
        .and_then(|metadata| metadata.get("scryer"))
        .and_then(|scryer| scryer.get("plugin_id"))
        .and_then(|plugin_id| plugin_id.as_str())
        .is_some()
    {
        return Ok(true);
    }

    let Some(crate_types) = document
        .get("lib")
        .and_then(|lib| lib.get("crate-type"))
        .and_then(|crate_type| crate_type.as_array())
    else {
        return Ok(false);
    };

    Ok(crate_types
        .iter()
        .any(|crate_type| crate_type.as_str() == Some("cdylib")))
}

fn plugin_crate_dirs(ctx: &TaskContext) -> Result<Vec<PathBuf>> {
    tracked_plugin_crate_dirs(ctx)
}

fn ci_project_dirs(ctx: &TaskContext) -> Result<Vec<PathBuf>> {
    let mut dirs = plugin_crate_dirs(ctx)?;
    dirs.push(ctx.repo_root.join("xtask"));
    dirs.sort();
    Ok(dirs)
}

fn scoped_ci_project_dirs(ctx: &TaskContext, scope: &CiScopeArgs) -> Result<Vec<PathBuf>> {
    if scope.plugin_ids.is_empty() {
        return ci_project_dirs(ctx);
    }

    let plugin_dirs = official_plugin_dirs_by_id(ctx)?;
    let mut dirs = BTreeSet::new();
    let mut selected = BTreeSet::new();
    for plugin_id in &scope.plugin_ids {
        if !selected.insert(plugin_id.clone()) {
            continue;
        }

        let plugin_dir = plugin_dirs
            .get(plugin_id)
            .ok_or_else(|| anyhow!("plugin '{plugin_id}' not found in local official plugins"))?;
        dirs.insert(plugin_dir.clone());
    }

    Ok(dirs.into_iter().collect())
}

fn ensure_cargo_audit(ctx: &TaskContext) -> Result<()> {
    let mut version = repo_cargo_command_in(ctx, &ctx.repo_root)?;
    version.args(["audit", "--version"]);
    if run_status(&mut version)
        .map(|status| status.success())
        .unwrap_or(false)
    {
        return Ok(());
    }

    step("Installing cargo-audit");
    let mut install = repo_cargo_command_in(ctx, &ctx.repo_root)?;
    install.args(["install", "--locked", "cargo-audit"]);
    run_checked(&mut install)?;
    ok("cargo-audit installed");
    Ok(())
}

fn run_ci_fmt_check(ctx: &TaskContext, scope: &CiScopeArgs) -> Result<()> {
    if scope.plugin_ids.is_empty() {
        step("Checking cargo fmt across plugin crates and xtask");
    } else {
        step("Checking cargo fmt for selected plugin crates");
    }
    if let Some(rustup_toolchain) = configured_rustup_toolchain(ctx)? {
        ensure_rustup_component(&rustup_toolchain, "rustfmt")?;
    }
    let project_dirs = scoped_ci_project_dirs(ctx, scope)?;
    run_bounded(project_dirs, |project_dir| {
        let relative = path_relative_to_repo(ctx, &project_dir)?;
        println!("   cargo fmt --check :: {relative}");
        let mut fmt = repo_cargo_command_in(ctx, &project_dir)?;
        fmt.args(["fmt", "--check"]);
        run_checked(&mut fmt)
    })?;
    ok("cargo fmt passed");
    Ok(())
}

fn run_ci_strict_clippy(ctx: &TaskContext, scope: &CiScopeArgs) -> Result<()> {
    if scope.plugin_ids.is_empty() {
        step("Running strict clippy across plugin crates and xtask");
    } else {
        step("Running strict clippy for selected plugin crates");
    }
    if let Some(rustup_toolchain) = configured_rustup_toolchain(ctx)? {
        ensure_rustup_component(&rustup_toolchain, "clippy")?;
    }
    let project_dirs = scoped_ci_project_dirs(ctx, scope)?;
    run_bounded(project_dirs, |project_dir| {
        let relative = path_relative_to_repo(ctx, &project_dir)?;
        println!("   cargo clippy -D warnings :: {relative}");
        let mut clippy = ci_cargo_command_in(ctx, &project_dir)?;
        clippy.args([
            "clippy",
            "--all-targets",
            "--all-features",
            "--locked",
            "--",
        ]);
        clippy.args(["-D", "warnings"]);
        run_checked(&mut clippy)
    })?;
    ok("strict clippy passed");
    Ok(())
}

fn run_ci_audit(ctx: &TaskContext, scope: &CiScopeArgs) -> Result<()> {
    if scope.plugin_ids.is_empty() {
        step("Running cargo audit across plugin crates and xtask");
    } else {
        step("Running cargo audit for selected plugin crates");
    }
    ensure_cargo_audit(ctx)?;
    if !AUDIT_IGNORE_ADVISORIES.is_empty() {
        warn(format!(
            "Ignoring advisories pending upstream runtime fixes: {}",
            AUDIT_IGNORE_ADVISORIES.join(" ")
        ));
    }
    let project_dirs = scoped_ci_project_dirs(ctx, scope)?;
    run_bounded(project_dirs, |project_dir| {
        let relative = path_relative_to_repo(ctx, &project_dir)?;
        println!("   cargo audit :: {relative}");
        let mut audit = repo_cargo_command_in(ctx, &project_dir)?;
        audit.args(["audit", "--file", "Cargo.lock"]);
        for advisory in AUDIT_IGNORE_ADVISORIES {
            audit.args(["--ignore", advisory]);
        }
        run_checked(&mut audit)
    })?;
    ok("cargo audit passed");
    Ok(())
}

fn retired_catalog_v2_guard_violations(repo_root: &Path) -> Result<Vec<String>> {
    let workflow_needles = [
        "prepare-v2",
        "publish-v2",
        "catalog/v2",
        "catalog-v2",
        "^plugins/",
        "tag=\"plugins/",
        "tag='plugins/",
        "tag#plugins/",
    ];
    let architecture_needles = [
        "catalog validate-v2",
        "plugins/<plugin-id>/v*",
        "plugins/release/*",
        "SDK-v2 ABI",
    ];
    let contributor_needles = [
        "catalog validate-v2",
        "plugins/<plugin-id>/v*",
        "plugins/release/*",
        "Plugin SDK v2",
    ];
    let mut violations = Vec::new();

    let mut check_file = |relative_path: &str, needles: &[&str]| -> Result<()> {
        let path = repo_root.join(relative_path);
        if !path.is_file() {
            return Ok(());
        }
        let contents = fs::read_to_string(&path)
            .with_context(|| format!("failed to read {}", path.display()))?;
        for needle in needles {
            if contents.contains(needle) {
                violations.push(format!(
                    "{relative_path} contains retired catalog-v2 publishing reference `{needle}`"
                ));
            }
        }
        Ok(())
    };

    check_file("ARCHITECTURE.md", &architecture_needles)?;
    check_file("CONTRIBUTORS.md", &contributor_needles)?;

    let workflows_dir = repo_root.join(".github/workflows");
    if workflows_dir.is_dir() {
        for entry in fs::read_dir(&workflows_dir)
            .with_context(|| format!("failed to read {}", workflows_dir.display()))?
        {
            let path = entry?.path();
            if !path.is_file() {
                continue;
            }
            let extension = path.extension().and_then(OsStr::to_str);
            if extension != Some("yml") && extension != Some("yaml") {
                continue;
            }
            let relative_path = path
                .strip_prefix(repo_root)
                .with_context(|| {
                    format!("{} is not inside {}", path.display(), repo_root.display())
                })?
                .to_string_lossy()
                .replace('\\', "/");
            check_file(&relative_path, &workflow_needles)?;
        }
    }

    Ok(violations)
}

fn run_ci_retired_catalog_v2_guard(ctx: &TaskContext) -> Result<()> {
    step("Checking retired catalog-v2 publishing guard");
    let violations = retired_catalog_v2_guard_violations(&ctx.repo_root)?;
    if !violations.is_empty() {
        bail!(
            "retired catalog-v2 publishing guard failed:\n{}",
            violations.join("\n")
        );
    }
    ok("retired catalog-v2 publishing guard passed");
    Ok(())
}

/// The crate that brings the shared Nab engine into a plugin, and the
/// repository the engine is taken from.
const NAB_ENGINE_ADAPTER_DIR: &str = "indexers/newznab-common";
const NAB_ENGINE_REPOSITORY: &str = "https://github.com/scryer-media/scryer.git";
const PLUGIN_SDK_CRATE: &str = "scryer-plugin-sdk";

/// The engine names the SDK of its own repository, so every crate that builds
/// it must send that name to the published SDK. Cargo reads a `[patch]` only
/// from the crate being built, which is why each one carries it. Without it a
/// plugin holds two SDK crates whose types do not match.
fn nab_engine_sdk_violations(repo_root: &Path) -> Result<Vec<String>> {
    let mut violations = Vec::new();
    for root in plugin_inventory_roots() {
        let root_dir = repo_root.join(root);
        if !root_dir.is_dir() {
            continue;
        }
        let mut crate_dirs = fs::read_dir(&root_dir)
            .with_context(|| format!("failed to read {}", root_dir.display()))?
            .map(|entry| entry.map(|entry| entry.path()))
            .collect::<std::io::Result<Vec<_>>>()?;
        crate_dirs.sort();
        for crate_dir in crate_dirs {
            let manifest_path = crate_dir.join("Cargo.toml");
            if !manifest_path.is_file() {
                continue;
            }
            let crate_path = normalize_repo_relative_path(crate_dir.strip_prefix(repo_root)?);
            let manifest = read_manifest_document(&manifest_path)?;
            let mut dependencies = BTreeSet::new();
            for table in ["dependencies", "dev-dependencies"] {
                collect_local_path_dependency_dirs(
                    manifest.get(table),
                    Path::new(&crate_path),
                    &mut dependencies,
                );
            }
            if crate_path != NAB_ENGINE_ADAPTER_DIR
                && !dependencies.contains(NAB_ENGINE_ADAPTER_DIR)
            {
                continue;
            }

            let patch = manifest
                .get("patch")
                .and_then(|patch| patch.get(NAB_ENGINE_REPOSITORY))
                .and_then(|patch| patch.get(PLUGIN_SDK_CRATE));
            match patch.map(|version| version.as_str()) {
                None => violations.push(format!(
                    "{crate_path}/Cargo.toml has no {PLUGIN_SDK_CRATE} entry under \
                     [patch.\"{NAB_ENGINE_REPOSITORY}\"]"
                )),
                // A range fails to resolve once it matches two releases.
                Some(version) if !version.is_some_and(|version| version.starts_with('=')) => {
                    violations.push(format!(
                        "{crate_path}/Cargo.toml must patch {PLUGIN_SDK_CRATE} to one exact \
                         version"
                    ));
                }
                Some(_) => {}
            }

            let lock_path = crate_dir.join("Cargo.lock");
            if !lock_path.is_file() {
                violations.push(format!("{crate_path} has no Cargo.lock"));
                continue;
            }
            let lock = read_manifest_document(&lock_path)?;
            let sdk_crates = lock
                .get("package")
                .and_then(|packages| packages.as_array_of_tables())
                .into_iter()
                .flat_map(|packages| packages.iter())
                .filter(|package| {
                    package.get("name").and_then(|name| name.as_str()) == Some(PLUGIN_SDK_CRATE)
                })
                .count();
            if sdk_crates != 1 {
                violations.push(format!(
                    "{crate_path}/Cargo.lock holds {sdk_crates} {PLUGIN_SDK_CRATE} packages, \
                     expected 1"
                ));
            }
        }
    }
    Ok(violations)
}

fn run_ci_nab_engine_sdk_guard(ctx: &TaskContext) -> Result<()> {
    step("Checking that the Nab engine shares each plugin's SDK");
    let violations = nab_engine_sdk_violations(&ctx.repo_root)?;
    if !violations.is_empty() {
        bail!("Nab engine SDK guard failed:\n{}", violations.join("\n"));
    }
    ok("Nab engine SDK guard passed");
    Ok(())
}

fn run_ci_direct_json_guard(ctx: &TaskContext) -> Result<()> {
    step("Checking that plugins use the shared JSON module");
    let violations = json_guard::direct_json_violations(&ctx.repo_root)?;
    if !violations.is_empty() {
        bail!(
            "plugins read or write JSON without scryer_plugin_pdk::json:\n{}",
            violations.join("\n")
        );
    }
    ok("plugins use the shared JSON module");
    Ok(())
}

/// Sites in the PDK that must name `serde_json` or `sonic_rs` because an SDK
/// type leaves no other way: file under `pdk/scryer-plugin-pdk/src`, the exact
/// trimmed line, and the reason. Empty on purpose: SDK types that hold a
/// `serde_json::Value` are still read and written by the codec.
const PDK_JSON_EXEMPTIONS: &[(&str, &str, &str)] = &[];

/// PDK code outside tests that names a JSON library instead of going through
/// the codec, `src/json`, the one place that may.
fn pdk_json_guard_violations(
    repo_root: &Path,
    exemptions: &[(&str, &str, &str)],
) -> Result<Vec<String>> {
    let source_dir = repo_root.join("pdk/scryer-plugin-pdk/src");
    let mut pending = vec![source_dir.clone()];
    let mut files = Vec::new();
    while let Some(dir) = pending.pop() {
        for entry in
            fs::read_dir(&dir).with_context(|| format!("failed to read {}", dir.display()))?
        {
            let path = entry?.path();
            if path == source_dir.join("json") {
                continue;
            }
            if path.is_dir() {
                pending.push(path);
            } else if path.extension().and_then(OsStr::to_str) == Some("rs") {
                files.push(path);
            }
        }
    }
    files.sort();

    let mut violations = Vec::new();
    for path in files {
        let contents = fs::read_to_string(&path)
            .with_context(|| format!("failed to read {}", path.display()))?;
        let file = path
            .strip_prefix(&source_dir)
            .with_context(|| format!("{} is outside the PDK", path.display()))?
            .to_string_lossy()
            .replace('\\', "/");
        let mut after_cfg_test = false;
        let mut in_tests = false;
        for (index, line) in contents.lines().enumerate() {
            if in_tests {
                // rustfmt closes a top-level module in the first column.
                in_tests = line != "}";
                continue;
            }
            if after_cfg_test && line.starts_with("mod ") && line.ends_with('{') {
                in_tests = true;
                after_cfg_test = false;
                continue;
            }
            after_cfg_test = line == "#[cfg(test)]";
            let code = line.trim();
            if code.starts_with("//")
                || !(code.contains("serde_json") || code.contains("sonic_rs"))
                || exemptions
                    .iter()
                    .any(|(exempt, text, _)| *exempt == file && *text == code)
            {
                continue;
            }
            violations.push(format!(
                "pdk/scryer-plugin-pdk/src/{file}:{} names a JSON library; use crate::json",
                index + 1
            ));
        }
    }
    Ok(violations)
}

fn run_ci_pdk_json_guard(ctx: &TaskContext) -> Result<()> {
    step("Checking that the PDK reads and writes JSON through its codec");
    let violations = pdk_json_guard_violations(&ctx.repo_root, PDK_JSON_EXEMPTIONS)?;
    if !violations.is_empty() {
        bail!("PDK JSON guard failed:\n{}", violations.join("\n"));
    }
    ok("PDK JSON guard passed");
    Ok(())
}

fn run_ci_strict(ctx: &TaskContext, scope: &CiScopeArgs) -> Result<()> {
    run_ci_retired_catalog_v2_guard(ctx)?;
    run_ci_nab_engine_sdk_guard(ctx)?;
    run_ci_direct_json_guard(ctx)?;
    run_ci_pdk_json_guard(ctx)?;
    run_ci_fmt_check(ctx, scope)?;
    run_ci_audit(ctx, scope)?;
    run_ci_strict_clippy(ctx, scope)?;
    Ok(())
}

fn run_plugin_build_all(ctx: &TaskContext) -> Result<()> {
    step("Building all plugin crates");
    ensure_current_sdk_dependency_is_published(ctx)?;
    require_wasm_targets(ctx)?;
    let plugin_dirs = plugin_crate_dirs(ctx)?;
    run_bounded(plugin_dirs, |dir| {
        let manifest_metadata = plugin_manifest_metadata(&dir.join("Cargo.toml"))?;
        for feature_set in &manifest_metadata.feature_sets {
            build_plugin_wasm(ctx, &dir, feature_set)?;
        }
        Ok(())
    })?;
    ok("all plugin crates built");
    Ok(())
}

fn run_plugin_validate_all(ctx: &TaskContext, scope: &CiScopeArgs) -> Result<()> {
    if scope.plugin_ids.is_empty() {
        step("Validating all plugin crates");
    } else {
        step("Validating selected official plugin crates");
    }
    run_ci_nab_engine_sdk_guard(ctx)?;
    ensure_current_sdk_dependency_is_published(ctx)?;
    let plugin_dirs = if scope.plugin_ids.is_empty() {
        plugin_crate_dirs(ctx)?
    } else {
        scoped_ci_project_dirs(ctx, scope)?
    };
    run_bounded(plugin_dirs, |dir| {
        run_plugin_validate(ctx, PluginValidateArgs { path: dir })?;
        Ok(())
    })?;
    ok("all plugin descriptors validated");
    Ok(())
}

/// Moves a plugin to an SDK version, and with it the SDK its Nab engine is
/// sent to, so the plugin keeps one SDK.
fn set_plugin_sdk_version(manifest: &mut DocumentMut, version: &str) {
    manifest["dependencies"][PLUGIN_SDK_CRATE] = value(version);
    if let Some(patch) = manifest
        .get_mut("patch")
        .and_then(|patch| patch.get_mut(NAB_ENGINE_REPOSITORY))
        .and_then(|patch| patch.get_mut(PLUGIN_SDK_CRATE))
    {
        *patch = value(format!("={version}"));
    }
}

fn run_sdk_bump(ctx: &TaskContext, version: &str) -> Result<()> {
    step(format!("Bumping scryer-plugin-sdk dependency to {version}"));
    Version::parse(version).with_context(|| format!("invalid SDK version {version}"))?;
    ensure_published_sdk_version(ctx, version)?;
    for dir in plugin_crate_dirs(ctx)? {
        let manifest_path = dir.join("Cargo.toml");
        let mut doc = fs::read_to_string(&manifest_path)?
            .parse::<DocumentMut>()
            .with_context(|| format!("failed to parse {}", manifest_path.display()))?;
        set_plugin_sdk_version(&mut doc, version);
        fs::write(&manifest_path, doc.to_string())?;
        ensure_lockfile(ctx, &dir)?;
        refresh_lockfile(ctx, &dir)?;
    }
    ok("SDK dependencies bumped");
    Ok(())
}

fn pdk_release_tag(version: &Version) -> String {
    format!("scryer-plugin-pdk/v{version}")
}

fn run_pdk_release(ctx: &TaskContext, args: PdkReleaseArgs) -> Result<()> {
    let manifest = ctx.path("pdk/scryer-plugin-pdk/Cargo.toml");
    let pdk_dir = manifest
        .parent()
        .expect("PDK manifest must have a parent directory");
    let version = version_from_manifest(&manifest)?;
    if let Some(requested) = args.version.as_deref() {
        let requested = Version::parse(requested.trim_start_matches('v'))
            .with_context(|| format!("invalid PDK version {requested}"))?;
        if requested != version {
            bail!("requested PDK version {requested} does not match manifest version {version}");
        }
    }
    let tag = pdk_release_tag(&version);

    step(format!("Pre-flight checks for scryer-plugin-pdk {version}"));
    let status = git_capture(ctx, &["status", "--porcelain"])?;
    if !status.trim().is_empty() {
        bail!("PDK release requires a clean working tree");
    }
    if local_sdk_override_path()?.is_some() {
        bail!("{SDK_LOCAL_OVERRIDE_ENV} must be unset for a crates.io PDK release");
    }
    let branch = current_branch(ctx)?;
    if branch == "HEAD" {
        bail!("PDK release requires a named branch, not detached HEAD");
    }
    let head = git_capture(ctx, &["rev-parse", "HEAD"])?;
    let head = head.trim();
    let mut verify_commit = ctx.command_in("git", &ctx.repo_root);
    verify_commit.args(["verify-commit", "HEAD"]);
    run_checked(&mut verify_commit).context("PDK release requires a signed HEAD commit")?;

    let remote_ref = format!("refs/tags/{tag}");
    let remote_tag = git_capture(ctx, &["ls-remote", "--tags", "origin", &remote_ref])?;
    let remote_tag_exists = !remote_tag.trim().is_empty();

    let mut local_tag = git_capture(ctx, &["tag", "--list", &tag])?;
    if remote_tag_exists && local_tag.trim().is_empty() {
        let mut fetch_tag = ctx.command_in("git", &ctx.repo_root);
        fetch_tag.args([
            "fetch",
            "--no-tags",
            "origin",
            &format!("{remote_ref}:{remote_ref}"),
        ]);
        run_checked(&mut fetch_tag)?;
        local_tag = git_capture(ctx, &["tag", "--list", &tag])?;
    }

    let local_tag_exists = !local_tag.trim().is_empty();
    if local_tag_exists {
        let tag_commit = git_capture(ctx, &["rev-list", "-n", "1", &tag])?;
        if remote_tag_exists {
            let remote_tag_object = remote_tag
                .split_whitespace()
                .next()
                .context("remote PDK tag response did not contain an object ID")?;
            let local_tag_object = git_capture(ctx, &["rev-parse", &format!("{tag}^{{tag}}")])?;
            if local_tag_object.trim() != remote_tag_object {
                bail!("local tag {tag} does not match the remote tag object");
            }
        } else if tag_commit.trim() != head {
            bail!("local tag {tag} does not point to current HEAD {head}");
        }
        let mut verify_tag = ctx.command_in("git", &ctx.repo_root);
        verify_tag.args(["verify-tag", &tag]);
        run_checked(&mut verify_tag).with_context(|| format!("local tag {tag} is not signed"))?;
        if remote_tag_exists && tag_commit.trim() != head {
            let pdk_changes = git_capture(
                ctx,
                &["diff", "--name-only", &tag, "--", "pdk/scryer-plugin-pdk"],
            )?;
            if !pdk_changes.trim().is_empty() {
                bail!(
                    "remote tag {tag} is not at HEAD and the PDK package changed:\n{pdk_changes}"
                );
            }
            ok(format!(
                "Reusing remote signed tag {tag}; PDK package is unchanged since the tag"
            ));
        }
    }
    ok(format!("Branch {branch}; signed HEAD {head}; tag {tag}"));

    run_ci_pdk_json_guard(ctx)?;

    step("Checking PDK formatting");
    let mut fmt = repo_cargo_command_in(ctx, pdk_dir)?;
    fmt.args(["fmt", "--", "--check"]);
    run_checked(&mut fmt)?;

    step("Running PDK tests");
    let mut test = repo_cargo_command_in(ctx, pdk_dir)?;
    test.args(["test", "--locked"]);
    run_checked(&mut test)?;

    step("Running PDK clippy");
    let mut clippy = repo_cargo_command_in(ctx, pdk_dir)?;
    clippy.args([
        "clippy",
        "--locked",
        "--all-targets",
        "--",
        "-D",
        "warnings",
    ]);
    run_checked(&mut clippy)?;

    step("Building PDK documentation");
    let mut doc = repo_cargo_command_in(ctx, pdk_dir)?;
    doc.env("RUSTDOCFLAGS", "-D warnings");
    doc.args(["doc", "--locked", "--no-deps"]);
    run_checked(&mut doc)?;

    step("Validating the crates.io package");
    let mut publish_dry_run = repo_cargo_command_in(ctx, pdk_dir)?;
    publish_dry_run.args(["publish", "--dry-run", "--locked"]);
    run_checked(&mut publish_dry_run)?;
    if args.dry_run {
        println!(
            "\n{YELLOW}{BOLD}PDK dry run complete — stopping before tag, publish, or push.{RESET}"
        );
        return Ok(());
    }

    if local_tag_exists {
        ok(format!("Reusing verified local tag {tag}"));
    } else {
        step(format!("Creating signed tag {tag}"));
        let mut create_tag = ctx.command_in("git", &ctx.repo_root);
        create_tag.args([
            "tag",
            "-s",
            &tag,
            "-m",
            &format!("scryer-plugin-pdk v{version}"),
        ]);
        run_checked(&mut create_tag)?;
        let mut verify_tag = ctx.command_in("git", &ctx.repo_root);
        verify_tag.args(["verify-tag", &tag]);
        run_checked(&mut verify_tag).with_context(|| format!("created tag {tag} is not signed"))?;
    }

    step("Pushing PDK release refs for manual GitHub Actions publish");
    let mut push_branch = ctx.command_in("git", &ctx.repo_root);
    push_branch.args(["push", "origin", &branch]);
    run_checked(&mut push_branch)?;
    if remote_tag_exists {
        ok(format!(
            "Remote tag {tag} already exists; leaving it unchanged"
        ));
    } else {
        let mut push_tag = ctx.command_in("git", &ctx.repo_root);
        push_tag.args(["push", "origin", &tag]);
        run_checked(&mut push_tag)?;
    }

    println!("\n{GREEN}{BOLD}Prepared scryer-plugin-pdk {version} for publication{RESET}");
    println!("   Tag: {tag}");
    println!("   Pushing a new PDK tag triggers plugin-pdk.yml validation.");
    println!("   Approve the protected publish job in GitHub to release the crate.");
    Ok(())
}

/// How `xtask/Cargo.toml` — and therefore the whole repository — resolves
/// `scryer-plugin-sdk`. Every plugin manifest mirrors this one declaration, so
/// it is the single source of truth for scaffolding and for the local override.
#[derive(Clone, Debug, PartialEq, Eq)]
enum SdkDependency {
    Published(String),
    Git {
        url: String,
        reference: SdkGitReference,
        version: String,
    },
}

/// The `tag`/`rev`/`branch` key pinning a git-sourced SDK dependency.
#[derive(Clone, Debug, PartialEq, Eq)]
struct SdkGitReference {
    key: String,
    value: String,
}

impl std::fmt::Display for SdkGitReference {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{} {}", self.key, self.value)
    }
}

fn current_sdk_dependency(ctx: &TaskContext) -> Result<SdkDependency> {
    sdk_dependency_from_manifest(&ctx.repo_root.join("xtask/Cargo.toml"))
}

fn sdk_dependency_from_manifest(manifest_path: &Path) -> Result<SdkDependency> {
    let document = fs::read_to_string(manifest_path)?
        .parse::<DocumentMut>()
        .with_context(|| format!("failed to parse {}", manifest_path.display()))?;
    let dependency = &document["dependencies"]["scryer-plugin-sdk"];
    if let Some(version) = dependency.as_str() {
        return Ok(SdkDependency::Published(version.trim().to_string()));
    }
    let Some(url) = dependency.get("git").and_then(|item| item.as_str()) else {
        return Err(anyhow!(
            "{} must depend on scryer-plugin-sdk by version or temporary git source",
            manifest_path.display()
        ));
    };
    let url = url.trim().to_string();
    let reference = ["tag", "rev", "branch"]
        .into_iter()
        .find_map(|key| {
            dependency
                .get(key)
                .and_then(|item| item.as_str())
                .map(|value| SdkGitReference {
                    key: key.to_string(),
                    value: value.trim().to_string(),
                })
        })
        .ok_or_else(|| {
            anyhow!(
                "{} temporary scryer-plugin-sdk git dependency must specify tag, rev, or branch",
                manifest_path.display()
            )
        })?;
    let version = dependency
        .get("version")
        .and_then(|item| item.as_str())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            anyhow!(
                "{} temporary scryer-plugin-sdk git dependency must include version = \"<semver>\"",
                manifest_path.display()
            )
        })?
        .to_string();
    Version::parse(&version)
        .with_context(|| format!("invalid SDK version declared for git dependency {reference}"))?;
    Ok(SdkDependency::Git {
        url,
        reference,
        version,
    })
}

fn ensure_current_sdk_dependency_is_published(ctx: &TaskContext) -> Result<()> {
    if local_sdk_override_path()?.is_some() {
        return Ok(());
    }

    match current_sdk_dependency(ctx)? {
        SdkDependency::Published(version) => ensure_published_sdk_version(ctx, &version),
        SdkDependency::Git { .. } => Ok(()),
    }
}

fn ensure_published_sdk_version(ctx: &TaskContext, version: &str) -> Result<()> {
    let package = format!("scryer-plugin-sdk@{version}");
    let mut command = ctx.command("cargo");
    command.args(["info", &package]);
    if run_status(&mut command)?.success() {
        Ok(())
    } else {
        bail!("{package} is not published on crates.io yet; publish the SDK before bumping plugins")
    }
}

fn blake3_file(path: &Path) -> Result<String> {
    let bytes = fs::read(path).with_context(|| format!("failed to read {}", path.display()))?;
    Ok(format!("blake3:{}", blake3::hash(&bytes).to_hex()))
}

fn shake256_file(path: &Path) -> Result<String> {
    use tiny_keccak::{Hasher, Shake};

    let bytes = fs::read(path).with_context(|| format!("failed to read {}", path.display()))?;
    let mut hasher = Shake::v256();
    hasher.update(&bytes);
    let mut output = [0_u8; 32];
    hasher.finalize(&mut output);
    Ok(format!(
        "shake256:{}",
        output
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>()
    ))
}

fn file_digests(path: &Path) -> Result<Vec<String>> {
    Ok(vec![blake3_file(path)?, shake256_file(path)?])
}

fn digest_value<'a>(digests: &'a [String], algorithm: &str) -> Result<&'a str> {
    digests
        .iter()
        .find_map(|digest| digest.strip_prefix(&format!("{algorithm}:")))
        .ok_or_else(|| anyhow!("missing {algorithm} digest"))
}

fn hashed_filename(logical_name: &str, digests: &[String]) -> Result<String> {
    let digest = digest_value(digests, "blake3")?;
    if let Some((prefix, suffix)) = logical_name.split_once('.') {
        Ok(format!("{prefix}.{digest}.{suffix}"))
    } else {
        Ok(format!("{logical_name}-{digest}"))
    }
}

fn versioned_hashed_filename(
    logical_name: &str,
    version: u64,
    digests: &[String],
) -> Result<String> {
    let digest = digest_value(digests, "blake3")?;
    let short_digest = digest.get(..SHORT_CATALOG_HASH_LEN).ok_or_else(|| {
        anyhow!("blake3 digest is shorter than {SHORT_CATALOG_HASH_LEN} hex chars")
    })?;
    if let Some((prefix, suffix)) = logical_name.split_once('.') {
        Ok(format!("{prefix}.{version}.{short_digest}.{suffix}"))
    } else {
        Ok(format!("{logical_name}.{version}.{short_digest}"))
    }
}

fn trim_url_base(url: &str) -> String {
    url.trim().trim_end_matches('/').to_string()
}

fn env_override_or_default(key: &str, default: &str) -> String {
    env::var(key)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| default.to_string())
}

fn first_nonempty_env(keys: &[&str]) -> Option<String> {
    keys.iter()
        .find_map(|key| env::var(key).ok())
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn versioned_distribution_url(base: &str, version: &str, file_name: &str) -> String {
    format!("{}/v{version}/{file_name}", trim_url_base(base))
}

fn signature_bundle_file_name(file_name: &str) -> String {
    format!("{file_name}.bundle.zst")
}

fn redirect_signature_bundle_file_name(file_name: &str) -> String {
    if let Some(prefix) = file_name.strip_suffix(".json") {
        return format!("{prefix}.bundle.json");
    }
    format!("{file_name}.bundle.json")
}

fn official_release_workflow() -> String {
    env_override_or_default(
        OFFICIAL_RELEASE_WORKFLOW_ENV,
        DEFAULT_OFFICIAL_RELEASE_WORKFLOW,
    )
}

fn official_plugin_release_tag_prefix() -> String {
    env_override_or_default(
        OFFICIAL_PLUGIN_RELEASE_TAG_PREFIX_ENV,
        DEFAULT_OFFICIAL_PLUGIN_RELEASE_TAG_PREFIX,
    )
}

fn central_catalog_v3_release_tag() -> String {
    env_override_or_default(
        CENTRAL_CATALOG_V3_RELEASE_TAG_ENV,
        DEFAULT_CENTRAL_CATALOG_V3_RELEASE_TAG,
    )
}

fn central_catalog_v3_generation_tag_prefix() -> String {
    env_override_or_default(
        CENTRAL_CATALOG_V3_GENERATION_TAG_PREFIX_ENV,
        &format!("{}-g", central_catalog_v3_release_tag()),
    )
}

/// The GitHub release that mirrors the hashed assets of `catalog_version`.
fn central_catalog_v3_generation_tag(catalog_version: u64) -> String {
    env_override_or_default(
        CENTRAL_CATALOG_V3_GENERATION_RELEASE_TAG_ENV,
        &format!(
            "{}{catalog_version}",
            central_catalog_v3_generation_tag_prefix()
        ),
    )
    .trim_start_matches("refs/tags/")
    .to_string()
}

fn central_catalog_v3_path_prefix() -> String {
    env_override_or_default(
        CENTRAL_CATALOG_V3_PATH_PREFIX_ENV,
        DEFAULT_CENTRAL_CATALOG_V3_PATH_PREFIX,
    )
}

fn public_catalog_base_url() -> String {
    env::var(R2_PUBLIC_BASE_URL_ENV)
        .ok()
        .map(|value| trim_url_base(&value))
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| DEFAULT_R2_PUBLIC_BASE_URL.to_string())
}

fn plugin_distribution_base_url(
    manifest_distribution_base_url: Option<&str>,
    plugin_id: &str,
    public_base_url: &str,
) -> String {
    manifest_distribution_base_url
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| format!("{}/plugins-v3/{plugin_id}", trim_url_base(public_base_url)))
}

fn url_file_name(url: &str) -> Result<String> {
    let normalized = url.trim().trim_end_matches('/');
    normalized
        .rsplit('/')
        .next()
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned)
        .ok_or_else(|| anyhow!("failed to determine file name from URL {url}"))
}

fn url_path_key(url: &str) -> Result<String> {
    let Some((_, remainder)) = url.split_once("://") else {
        bail!("invalid URL {url}");
    };
    let Some((_, path)) = remainder.split_once('/') else {
        bail!("URL {url} does not include an object path");
    };
    if path.is_empty() {
        bail!("URL {url} does not include an object path");
    }
    Ok(path.to_string())
}

fn content_type_for_upload(path: &Path) -> &'static str {
    let name = path
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or_default();
    if name.ends_with(".json") {
        "application/json"
    } else if name.ends_with(".zst") {
        "application/zstd"
    } else if name.ends_with(".br") {
        "application/brotli"
    } else {
        "application/octet-stream"
    }
}

fn validate_digest_string(label: &str, digest: &str) -> Result<()> {
    let Some((algorithm, hex)) = digest.split_once(':') else {
        bail!("{label} must be formatted as <algorithm>:<hex>");
    };
    let expected_hex_len = match algorithm {
        "blake3" | "shake256" => 64,
        _ => bail!("{label} uses unsupported digest algorithm {algorithm}"),
    };
    if hex.len() != expected_hex_len || !hex.chars().all(|ch| ch.is_ascii_hexdigit()) {
        bail!(
            "{label} must contain a {expected_hex_len}-character lowercase hex digest for {algorithm}"
        );
    }
    Ok(())
}

fn write_brotli_file(input: &Path, output: &Path) -> Result<()> {
    let bytes = fs::read(input).with_context(|| format!("failed to read {}", input.display()))?;
    let mut compressed = Vec::new();
    {
        let mut writer =
            brotli::CompressorWriter::new(&mut compressed, 4096, BROTLI_QUALITY, BROTLI_LGWIN);
        writer.write_all(&bytes)?;
    }
    fs::write(output, compressed).with_context(|| format!("failed to write {}", output.display()))
}

fn read_brotli_file(path: &Path) -> Result<Vec<u8>> {
    let bytes = fs::read(path).with_context(|| format!("failed to read {}", path.display()))?;
    let mut reader = brotli::Decompressor::new(bytes.as_slice(), 4096);
    let mut decompressed = Vec::new();
    reader.read_to_end(&mut decompressed)?;
    Ok(decompressed)
}

fn decompress_plugin_wasm_artifact(
    ctx: &TaskContext,
    artifact: &Path,
    output: &Path,
) -> Result<()> {
    if artifact
        .file_name()
        .and_then(|value| value.to_str())
        .is_some_and(|name| name.ends_with(".zst"))
    {
        run_checked(
            ctx.command("zstd")
                .arg("-d")
                .arg("-f")
                .arg(artifact)
                .arg("-o")
                .arg(output),
        )?;
        return Ok(());
    }
    if artifact
        .file_name()
        .and_then(|value| value.to_str())
        .is_some_and(|name| name.ends_with(".br"))
    {
        fs::write(output, read_brotli_file(artifact)?)
            .with_context(|| format!("failed to write {}", output.display()))?;
        return Ok(());
    }
    if artifact
        .file_name()
        .and_then(|value| value.to_str())
        .is_some_and(|name| name.ends_with(".wasm"))
    {
        fs::copy(artifact, output)
            .with_context(|| format!("failed to copy {}", artifact.display()))?;
        return Ok(());
    }
    bail!(
        "unsupported plugin artifact encoding for {}",
        artifact.display()
    );
}

fn plugin_variant_artifact_stem(feature_set: &WasmFeatureSet, lane: PluginArtifactLane) -> String {
    match lane {
        PluginArtifactLane::V2 => feature_set.artifact_stem(),
        PluginArtifactLane::V3 => {
            if feature_set.is_baseline() {
                "plugin-v3".to_string()
            } else {
                format!("plugin-v3-{}", feature_set.slug())
            }
        }
    }
}

fn plugin_variant_uncompressed_file_name(
    feature_set: &WasmFeatureSet,
    lane: PluginArtifactLane,
) -> String {
    format!("{}.wasm", plugin_variant_artifact_stem(feature_set, lane))
}

fn plugin_variant_logical_file_name(
    feature_set: &WasmFeatureSet,
    lane: PluginArtifactLane,
    compression_suffix: &str,
) -> String {
    format!(
        "{}.wasm.{compression_suffix}",
        plugin_variant_artifact_stem(feature_set, lane)
    )
}

fn optimize_and_compress_wasm(
    ctx: &TaskContext,
    wasm: &Path,
    dist: &Path,
    feature_set: &WasmFeatureSet,
    lane: PluginArtifactLane,
) -> Result<(PathBuf, PathBuf, PathBuf, PluginDescriptor)> {
    fs::create_dir_all(dist)?;
    let optimized = dist.join(plugin_variant_uncompressed_file_name(feature_set, lane));
    let compressed = dist.join(plugin_variant_logical_file_name(feature_set, lane, "zst"));
    let compressed_br = dist.join(plugin_variant_logical_file_name(feature_set, lane, "br"));
    let input = fs::read(wasm).with_context(|| format!("failed to read {}", wasm.display()))?;
    if !is_component_wasm(&input) {
        bail!(
            "{} is not a WASI Preview 2 component; every plugin family builds one and there is no \
core-module packaging path left",
            wasm.display()
        );
    }
    // Keep Rust's release optimization intact, remove only nonessential
    // sections, then have wasm-tools validate the exact component
    // representation we package. There is no Binaryen step: `wasm-opt` cannot
    // read a component binary.
    run_checked(
        ctx.command("wasm-tools")
            .arg("strip")
            .arg(wasm)
            .arg("-o")
            .arg(&optimized),
    )?;
    run_checked(ctx.command("wasm-tools").arg("validate").arg(&optimized))?;
    let component_descriptor::DescribedPlugin {
        descriptor,
        document,
    } = describe_plugin_wasm(&optimized)?;
    validate_descriptor_contract(&descriptor)?;
    embed_plugin_descriptor(&optimized, &descriptor, &document)?;
    if is_component_wasm(&fs::read(&optimized)?) {
        run_checked(ctx.command("wasm-tools").arg("validate").arg(&optimized))?;
    }
    run_checked(
        ctx.command("zstd")
            .arg(ZSTD_LEVEL)
            .arg("-f")
            .arg(&optimized)
            .arg("-o")
            .arg(&compressed),
    )?;
    write_brotli_file(&optimized, &compressed_br)?;
    Ok((optimized, compressed, compressed_br, descriptor))
}

fn read_wasm_u32_leb(bytes: &[u8], offset: &mut usize) -> Result<u32> {
    let mut value = 0u32;
    for shift in (0..35).step_by(7) {
        let byte = *bytes
            .get(*offset)
            .ok_or_else(|| anyhow!("truncated WASM section length"))?;
        *offset += 1;
        if shift == 28 && byte & 0xf0 != 0 {
            bail!("WASM section length exceeds u32");
        }
        value |= u32::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return Ok(value);
        }
    }
    bail!("invalid WASM section length encoding")
}

fn write_wasm_u32_leb(mut value: u32, output: &mut Vec<u8>) {
    loop {
        let mut byte = (value & 0x7f) as u8;
        value >>= 7;
        if value != 0 {
            byte |= 0x80;
        }
        output.push(byte);
        if value == 0 {
            break;
        }
    }
}

fn descriptor_custom_section(wasm: &[u8]) -> Result<Option<(&str, &[u8])>> {
    if !is_core_wasm(wasm) && !is_component_wasm(wasm) {
        bail!("plugin artifact is not a WebAssembly module or component");
    }
    let mut offset = 8usize;
    let mut found = None;
    while offset < wasm.len() {
        let section_id = wasm[offset];
        offset += 1;
        let section_len = read_wasm_u32_leb(wasm, &mut offset)? as usize;
        let section_end = offset
            .checked_add(section_len)
            .filter(|end| *end <= wasm.len())
            .ok_or_else(|| anyhow!("truncated WASM section payload"))?;
        if section_id == 0 {
            let mut custom_offset = offset;
            let name_len = read_wasm_u32_leb(wasm, &mut custom_offset)? as usize;
            let name_end = custom_offset
                .checked_add(name_len)
                .filter(|end| *end <= section_end)
                .ok_or_else(|| anyhow!("truncated WASM custom section name"))?;
            let name = std::str::from_utf8(&wasm[custom_offset..name_end])
                .context("WASM custom section name is not UTF-8")?;
            if name.starts_with(PLUGIN_DESCRIPTOR_CUSTOM_SECTION_PREFIX) {
                if found.is_some() {
                    bail!("plugin artifact contains multiple embedded descriptor sections");
                }
                found = Some((name, &wasm[name_end..section_end]));
            }
        }
        offset = section_end;
    }
    Ok(found)
}

fn append_plugin_descriptor_custom_section(wasm: &[u8], payload: &[u8]) -> Result<Vec<u8>> {
    if payload.len() > PLUGIN_DESCRIPTOR_CUSTOM_SECTION_MAX_BYTES {
        bail!(
            "plugin descriptor exceeds the {} byte embedded metadata limit",
            PLUGIN_DESCRIPTOR_CUSTOM_SECTION_MAX_BYTES
        );
    }
    if let Some((name, _)) = descriptor_custom_section(wasm)? {
        bail!("plugin artifact already contains reserved custom section '{name}'");
    }

    let name = PLUGIN_DESCRIPTOR_CUSTOM_SECTION_V1.as_bytes();
    let mut body = Vec::with_capacity(name.len() + payload.len() + 5);
    write_wasm_u32_leb(
        u32::try_from(name.len()).context("descriptor section name is too large")?,
        &mut body,
    );
    body.extend_from_slice(name);
    body.extend_from_slice(payload);

    let mut embedded = wasm.to_vec();
    embedded.push(0);
    write_wasm_u32_leb(
        u32::try_from(body.len()).context("descriptor section is too large")?,
        &mut embedded,
    );
    embedded.extend_from_slice(&body);
    Ok(embedded)
}

fn is_core_wasm(wasm: &[u8]) -> bool {
    wasm.starts_with(b"\0asm\x01\0\0\0")
}

fn is_component_wasm(wasm: &[u8]) -> bool {
    wasm.starts_with(b"\0asm\r\0\x01\0")
}

/// Embed the descriptor `document` a plugin's own `describe` returned.
///
/// The host reads this section in preference to calling `describe`, so it has
/// to say everything the plugin said. `descriptor` only names the family here.
fn embed_plugin_descriptor(
    wasm_path: &Path,
    descriptor: &PluginDescriptor,
    document: &[u8],
) -> Result<()> {
    let wasm =
        fs::read(wasm_path).with_context(|| format!("failed to read {}", wasm_path.display()))?;
    // Older Scryer hosts classify an artifact by scanning its bytes for the raw
    // `scryer_describe` marker and loading anything that carries it as a legacy
    // reactor. Archive extractors are the one family whose artifacts still have
    // to survive that scan, so their bytes must never contain the marker.
    let guard_legacy_describe_marker =
        matches!(descriptor.provider, ProviderDescriptor::ArchiveExtractor(_));
    if guard_legacy_describe_marker && contains_legacy_describe_marker(&wasm) {
        bail!(
            "{} contains the raw '{EXPORT_DESCRIBE}' byte sequence; older Scryer hosts would misclassify this artifact as a legacy reactor",
            wasm_path.display()
        );
    }

    let descriptor_json = embedded_descriptor_payload(document)?;
    let embedded = append_plugin_descriptor_custom_section(&wasm, &descriptor_json)?;
    if guard_legacy_describe_marker && contains_legacy_describe_marker(&embedded) {
        bail!(
            "embedding metadata introduced the raw '{EXPORT_DESCRIBE}' byte sequence into {}",
            wasm_path.display()
        );
    }
    fs::write(wasm_path, embedded)
        .with_context(|| format!("failed to embed descriptor in {}", wasm_path.display()))
}

/// The bytes of a descriptor document as the artifact carries them: the
/// plugin's own JSON, untouched apart from escaping the legacy marker.
fn embedded_descriptor_payload(document: &[u8]) -> Result<Vec<u8>> {
    const ESCAPED_LEGACY_DESCRIBE_MARKER: &str = r"scryer\u005fdescribe";

    Ok(std::str::from_utf8(document)
        .context("plugin descriptor is not UTF-8")?
        .replace(EXPORT_DESCRIBE, ESCAPED_LEGACY_DESCRIBE_MARKER)
        .into_bytes())
}

fn contains_legacy_describe_marker(bytes: &[u8]) -> bool {
    bytes
        .windows(EXPORT_DESCRIBE.len())
        .any(|window| window == EXPORT_DESCRIBE.as_bytes())
}

fn github_release_asset_url(repo: &str, tag: &str, asset: &str) -> String {
    let tag = tag.replace('/', "%2F");
    format!("https://github.com/{repo}/releases/download/{tag}/{asset}")
}

fn official_plugin_v3_github_mirror_urls(
    plugin_id: &str,
    version: &str,
    asset_name: &str,
) -> Vec<String> {
    vec![github_release_asset_url(
        OFFICIAL_GITHUB_REPO,
        &official_plugin_v3_release_tag(plugin_id, version),
        asset_name,
    )]
}

fn official_plugin_release_tag(plugin_id: &str, version: &str) -> String {
    format!(
        "{}/{plugin_id}/v{version}",
        official_plugin_release_tag_prefix()
    )
}

fn official_plugin_v3_release_tag(plugin_id: &str, version: &str) -> String {
    format!("plugins-v3/{plugin_id}/v{version}")
}

fn official_plugin_manifest_url(plugin_id: &str, version: &str) -> String {
    github_release_asset_url(
        OFFICIAL_GITHUB_REPO,
        &official_plugin_release_tag(plugin_id, version),
        "plugin.manifest.json",
    )
}

fn official_plugin_child_catalog_url(plugin_id: &str, version: &str) -> String {
    github_release_asset_url(
        OFFICIAL_GITHUB_REPO,
        &official_plugin_release_tag(plugin_id, version),
        CATALOG_MINIFIED_ZST,
    )
}

fn child_catalog_from_local_plugin(
    plugin: &LocalPluginInfo,
    releases: Vec<ChildCatalogReleaseV2>,
) -> Result<ChildCatalogV2> {
    let releases = merge_child_catalog_releases(&plugin.plugin_id, releases)?;

    Ok(ChildCatalogV2 {
        schema_version: CHILD_CATALOG_V2_SCHEMA.to_string(),
        id: plugin.plugin_id.clone(),
        name: plugin.name.clone(),
        description: plugin.description.clone(),
        plugin_type: plugin.plugin_type.clone(),
        provider_type: plugin.provider_type.clone(),
        publisher: "scryer".to_string(),
        support_tier: "official".to_string(),
        docs_url: plugin.docs_url.clone(),
        source_repo: plugin.source_repo.clone(),
        releases,
    })
}

fn default_child_catalog_dir(ctx: &TaskContext, plugin_id: &str) -> PathBuf {
    ctx.repo_root
        .join("dist")
        .join("catalog-v2")
        .join(plugin_id)
}

fn default_central_catalog_v3_dir(ctx: &TaskContext) -> PathBuf {
    ctx.repo_root.join("dist").join("catalog-v3")
}

fn catalog_asset_paths(dir: &Path) -> CatalogAssetPaths {
    CatalogAssetPaths {
        pretty_json: dir.join(CATALOG_PRETTY_JSON),
        minified_json: dir.join(CATALOG_MINIFIED_JSON),
        minified_zst: dir.join(CATALOG_MINIFIED_ZST),
    }
}

fn catalog_v3_asset_paths(dir: &Path) -> CatalogV3AssetPaths {
    CatalogV3AssetPaths {
        pretty_json: dir.join(CATALOG_V3_SNIPPET_JSON),
        minified_json: dir.join(CATALOG_V3_MINIFIED_JSON),
        minified_zst: dir.join(CATALOG_V3_MINIFIED_ZST),
    }
}

fn catalog_v3_snippet_path(dir: &Path) -> PathBuf {
    dir.join(CATALOG_V3_SNIPPET_JSON)
}

fn write_catalog_assets<T: Serialize>(
    ctx: &TaskContext,
    catalog: &T,
    dir: &Path,
) -> Result<CatalogAssetPaths> {
    fs::create_dir_all(dir)?;
    let paths = catalog_asset_paths(dir);
    fs::write(
        &paths.pretty_json,
        serde_json::to_string_pretty(catalog)? + "\n",
    )?;
    fs::write(&paths.minified_json, serde_json::to_string(catalog)?)?;
    run_checked(
        ctx.command("zstd")
            .arg(ZSTD_LEVEL)
            .arg("-f")
            .arg(&paths.minified_json)
            .arg("-o")
            .arg(&paths.minified_zst),
    )?;
    Ok(paths)
}

fn write_catalog_v3_snippet(entry: &CatalogV3PluginEntry, dir: &Path) -> Result<PathBuf> {
    fs::create_dir_all(dir)?;
    let path = catalog_v3_snippet_path(dir);
    fs::write(&path, serde_json::to_string_pretty(entry)? + "\n")?;
    Ok(path)
}

fn write_catalog_v3_assets(
    ctx: &TaskContext,
    catalog: &CatalogV3,
    dir: &Path,
) -> Result<CatalogV3AssetPaths> {
    fs::create_dir_all(dir)?;
    let paths = catalog_v3_asset_paths(dir);
    fs::write(
        &paths.pretty_json,
        serde_json::to_string_pretty(catalog)? + "\n",
    )?;
    fs::write(&paths.minified_json, serde_json::to_string(catalog)?)?;
    run_checked(
        ctx.command("zstd")
            .arg(ZSTD_LEVEL)
            .arg("-f")
            .arg(&paths.minified_json)
            .arg("-o")
            .arg(&paths.minified_zst),
    )?;
    Ok(paths)
}

fn apply_catalog_v3_release_constraints(
    ctx: &TaskContext,
    plugins: &mut [CatalogV3PluginEntry],
) -> Result<()> {
    let path = ctx.repo_root.join(CATALOG_V3_RELEASE_CONSTRAINTS);
    let constraints: CatalogV3ReleaseConstraints = serde_json::from_slice(&fs::read(&path)?)
        .with_context(|| format!("failed to parse {}", path.display()))?;
    let mut seen = BTreeSet::new();
    for constraint in constraints.release_constraints {
        let plugin_id = constraint.plugin_id.trim();
        let version = constraint.version.trim();
        let max_scryer_version = constraint.max_scryer_version.trim();
        if plugin_id.is_empty() || version.is_empty() || max_scryer_version.is_empty() {
            bail!(
                "{} release constraints require non-empty plugin_id, version, and max_scryer_version",
                path.display()
            );
        }
        Version::parse(version).with_context(|| {
            format!(
                "{} has invalid release version '{}' for plugin '{}'",
                path.display(),
                version,
                plugin_id
            )
        })?;
        let max_scryer_version = Version::parse(max_scryer_version).with_context(|| {
            format!(
                "{} has invalid max_scryer_version for {}@{}",
                path.display(),
                plugin_id,
                version
            )
        })?;
        if !seen.insert((plugin_id.to_string(), version.to_string())) {
            bail!(
                "{} contains duplicate release constraint for {}@{}",
                path.display(),
                plugin_id,
                version
            );
        }
        let plugin = plugins
            .iter_mut()
            .find(|plugin| plugin.id == plugin_id)
            .ok_or_else(|| {
                anyhow!(
                    "{} release constraint references missing plugin '{}'",
                    path.display(),
                    plugin_id
                )
            })?;
        let release = plugin
            .releases
            .iter_mut()
            .find(|release| release.version == version)
            .ok_or_else(|| {
                anyhow!(
                    "{} release constraint references missing release {}@{}",
                    path.display(),
                    plugin_id,
                    version
                )
            })?;
        if release
            .min_scryer_version
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(Version::parse)
            .transpose()?
            .is_some_and(|min_scryer_version| min_scryer_version > max_scryer_version)
        {
            bail!(
                "{} release constraint makes min_scryer_version exceed max_scryer_version for {}@{}",
                path.display(),
                plugin_id,
                version
            );
        }
        release.max_scryer_version = Some(max_scryer_version.to_string());
    }
    Ok(())
}

fn write_catalog_v3_redirect(locator: &CatalogV3Redirect, path: &Path) -> Result<PathBuf> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, serde_json::to_string_pretty(locator)? + "\n")?;
    Ok(path.to_path_buf())
}

fn stage_hashed_central_catalog_v3_artifacts(
    paths: &CatalogV3AssetPaths,
    dir: &Path,
    catalog_version: u64,
) -> Result<Vec<(PathBuf, CatalogV3Artifact)>> {
    let base = format!(
        "{}/{}/{}",
        public_catalog_base_url(),
        central_catalog_v3_path_prefix(),
        catalog_version
    );
    let source = &paths.minified_zst;
    let logical_name = source
        .file_name()
        .and_then(|value| value.to_str())
        .ok_or_else(|| anyhow!("invalid central catalog asset {}", source.display()))?;
    let digests = file_digests(source)?;
    let file_name = versioned_hashed_filename(logical_name, catalog_version, &digests)?;
    fs::create_dir_all(dir)?;
    let hashed_path = dir.join(&file_name);
    fs::copy(source, &hashed_path).with_context(|| {
        format!(
            "failed to stage versioned hashed central catalog asset {}",
            hashed_path.display()
        )
    })?;
    let file_name = hashed_path
        .file_name()
        .and_then(|value| value.to_str())
        .ok_or_else(|| anyhow!("invalid staged catalog asset {}", hashed_path.display()))?
        .to_string();
    let signature_name = signature_bundle_file_name(&file_name);
    Ok(vec![(
        hashed_path,
        CatalogV3Artifact {
            url: format!("{base}/{file_name}"),
            mirror_urls: vec![github_release_asset_url(
                OFFICIAL_GITHUB_REPO,
                &central_catalog_v3_generation_tag(catalog_version),
                &file_name,
            )],
            signature_url: format!("{base}/{signature_name}"),
            signature_mirror_urls: vec![github_release_asset_url(
                OFFICIAL_GITHUB_REPO,
                &central_catalog_v3_generation_tag(catalog_version),
                &signature_name,
            )],
            digests,
        },
    )])
}

fn read_catalog_bytes(ctx: &TaskContext, path: &Path) -> Result<Vec<u8>> {
    if path.extension().and_then(OsStr::to_str) == Some("zst") {
        return Ok(run_capture(ctx.command("zstd").arg("-dc").arg(path))?.into_bytes());
    }
    if path.extension().and_then(OsStr::to_str) == Some("br") {
        return read_brotli_file(path);
    }

    fs::read(path).with_context(|| format!("failed to read {}", path.display()))
}

fn read_catalog_v2_from_path(ctx: &TaskContext, path: &Path) -> Result<CatalogV2> {
    let bytes = read_catalog_bytes(ctx, path)?;
    serde_json::from_slice(&bytes)
        .with_context(|| format!("failed to parse catalog {}", path.display()))
}

#[allow(dead_code)]
fn read_child_catalog_v2_from_path(ctx: &TaskContext, path: &Path) -> Result<ChildCatalogV2> {
    let bytes = read_catalog_bytes(ctx, path)?;
    serde_json::from_slice(&bytes)
        .with_context(|| format!("failed to parse child catalog {}", path.display()))
}

fn read_catalog_v3_from_path(ctx: &TaskContext, path: &Path) -> Result<CatalogV3> {
    let bytes = read_catalog_bytes(ctx, path)?;
    serde_json::from_slice(&bytes)
        .with_context(|| format!("failed to parse catalog {}", path.display()))
}

fn read_catalog_v3_snippet_from_path(path: &Path) -> Result<CatalogV3PluginEntry> {
    serde_json::from_slice(&fs::read(path)?)
        .with_context(|| format!("failed to parse catalog-v3 snippet {}", path.display()))
}

#[allow(dead_code)]
fn read_prepared_child_catalog(ctx: &TaskContext, dir: &Path) -> Result<ChildCatalogV2> {
    let paths = catalog_asset_paths(dir);
    if paths.pretty_json.is_file() {
        return read_child_catalog_v2_from_path(ctx, &paths.pretty_json);
    }
    if paths.minified_zst.is_file() {
        return read_child_catalog_v2_from_path(ctx, &paths.minified_zst);
    }
    bail!(
        "prepared child catalog missing {} or {}",
        paths.pretty_json.display(),
        paths.minified_zst.display()
    );
}

fn read_prepared_catalog_v3_snippet(dir: &Path) -> Result<CatalogV3PluginEntry> {
    let path = catalog_v3_snippet_path(dir);
    if !path.is_file() {
        bail!("prepared catalog-v3 snippet missing {}", path.display());
    }
    read_catalog_v3_snippet_from_path(&path)
}

/// Every prepared snippet under one plugin's prepared directory: the
/// directory itself when it holds a snippet, otherwise one `<version>/`
/// subdirectory per version the run built (a trigger may publish several
/// lines of one plugin at once).
fn read_prepared_catalog_v3_entries(dir: &Path) -> Result<Vec<CatalogV3PluginEntry>> {
    let plugin_id = dir
        .file_name()
        .and_then(|name| name.to_str())
        .with_context(|| {
            format!(
                "prepared plugin directory {} has no plugin id",
                dir.display()
            )
        })?;
    let mut version_dirs = fs::read_dir(dir)
        .with_context(|| format!("failed to read prepared plugin directory {}", dir.display()))?
        .map(|entry| Ok(entry?.path()))
        .collect::<Result<Vec<_>>>()?
        .into_iter()
        .filter(|path| path.is_dir())
        .collect::<Vec<_>>();
    version_dirs.sort();
    if catalog_v3_snippet_path(dir).is_file() {
        if !version_dirs.is_empty() {
            bail!(
                "prepared plugin directory {} holds both a catalog-v3 snippet and version subdirectories",
                dir.display()
            );
        }
        let entry = read_prepared_catalog_v3_snippet(dir)?;
        if entry.id != plugin_id {
            bail!(
                "prepared snippet in {} describes {} instead",
                dir.display(),
                entry.id
            );
        }
        return Ok(vec![entry]);
    }
    if version_dirs.is_empty() {
        bail!(
            "prepared plugin directory {} holds neither a catalog-v3 snippet nor version subdirectories",
            dir.display()
        );
    }
    let mut entries = Vec::new();
    for version_dir in &version_dirs {
        let version = version_dir
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default();
        let entry = read_prepared_catalog_v3_snippet(version_dir)?;
        if entry.id != plugin_id
            || !entry
                .releases
                .iter()
                .any(|release| release.version == version)
        {
            bail!(
                "prepared snippet in {} describes {} {} instead of {plugin_id} {version}",
                version_dir.display(),
                entry.id,
                entry
                    .releases
                    .iter()
                    .map(|release| release.version.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }
        entries.push(entry);
    }
    Ok(entries)
}

fn read_published_official_catalog(ctx: &TaskContext) -> Result<CatalogV2> {
    let temp = tempfile::tempdir()?;
    let central_path = github_release_download(
        ctx,
        OFFICIAL_GITHUB_REPO,
        CENTRAL_CATALOG_RELEASE_TAG,
        CATALOG_PRETTY_JSON,
        temp.path(),
    )?;
    read_catalog_v2_from_path(ctx, &central_path)
}

fn merge_child_catalog_releases(
    plugin_id: &str,
    releases: Vec<ChildCatalogReleaseV2>,
) -> Result<Vec<ChildCatalogReleaseV2>> {
    let mut by_version = BTreeMap::<Version, ChildCatalogReleaseV2>::new();
    for release in releases {
        let version = Version::parse(&release.version)
            .with_context(|| format!("{plugin_id}: invalid release version {}", release.version))?;
        semver::VersionReq::parse(&release.sdk_constraint).with_context(|| {
            format!(
                "{plugin_id} {}: invalid SDK constraint {}",
                release.version, release.sdk_constraint
            )
        })?;
        if let Some(existing) = by_version.insert(version, release.clone())
            && existing.artifact_manifest_url != release.artifact_manifest_url
        {
            bail!(
                "{plugin_id} {}: child catalog release row points to multiple manifests",
                release.version
            );
        }
    }

    Ok(by_version.into_values().collect())
}

fn write_child_catalog_to_dir(
    ctx: &TaskContext,
    plugin: &LocalPluginInfo,
    extra_release: Option<ChildCatalogReleaseV2>,
    existing_releases: Vec<ChildCatalogReleaseV2>,
    dir: &Path,
) -> Result<CatalogAssetPaths> {
    let mut releases = catalog_v2_supported_child_releases(existing_releases)?;

    if let Some(release) = extra_release {
        releases.retain(|existing| existing.version != release.version);
        releases.push(release);
    }

    let catalog = child_catalog_from_local_plugin(plugin, releases)?;
    write_catalog_assets(ctx, &catalog, dir)
}

fn run_official_release(ctx: &TaskContext, args: OfficialReleaseArgs) -> Result<()> {
    warn(
        "official release now prepares unsigned assets only; CI owns signing and GitHub release publication",
    );
    run_official_prepare(
        ctx,
        OfficialPrepareArgs {
            plugin_id: args.plugin_id,
            version: args.version,
            out: args.out,
            existing_child_catalog: args.existing_child_catalog,
            catalog_version: None,
        },
    )
}

fn resolve_existing_child_catalog_releases(
    ctx: &TaskContext,
    plugin_id: &str,
    existing_child_catalog: Option<&Path>,
) -> Result<Vec<ChildCatalogReleaseV2>> {
    if let Some(path) = existing_child_catalog {
        return read_child_catalog_releases_from_path(ctx, path);
    }

    match read_published_child_catalog_releases(ctx, plugin_id) {
        Ok(releases) => Ok(releases),
        Err(error) => {
            warn(format!(
                "published catalog-v2 was unavailable; preparing {plugin_id} without prior child catalog releases: {error:#}"
            ));
            Ok(Vec::new())
        }
    }
}

fn prepare_official_release(
    ctx: &TaskContext,
    args: OfficialPrepareArgs,
) -> Result<OfficialPreparedRelease> {
    if let Some(version) = args.catalog_version {
        ensure_catalog_v2_not_requested(version)?;
    }
    ensure_current_sdk_dependency_is_published(ctx)?;
    step(format!(
        "Preparing unsigned release assets for {}",
        args.plugin_id
    ));
    let plugin = discover_local_official_plugin(ctx, &args.plugin_id)?;
    let catalog_version = match args.catalog_version {
        Some(version) => {
            if !plugin.catalog_versions.contains(&version) {
                bail!("{} does not publish catalog-{version:?}", plugin.plugin_id);
            }
            version
        }
        None => {
            if !plugin.catalog_versions.contains(&CatalogVersion::V3) {
                bail!("{} does not publish catalog-v3", plugin.plugin_id);
            }
            CatalogVersion::V3
        }
    };
    let lane = match catalog_version {
        CatalogVersion::V2 => PluginArtifactLane::V2,
        CatalogVersion::V3 => PluginArtifactLane::V3,
    };
    if args.existing_child_catalog.is_some() {
        bail!("--existing-child-catalog is retired with catalog-v2 publishing");
    }
    let existing_releases = if catalog_version == CatalogVersion::V2 {
        resolve_existing_child_catalog_releases(
            ctx,
            &plugin.plugin_id,
            args.existing_child_catalog.as_deref(),
        )?
    } else {
        Vec::new()
    };
    let dist = args
        .out
        .unwrap_or_else(|| default_child_catalog_dir(ctx, &plugin.plugin_id));
    let selected_feature_sets = if catalog_version == CatalogVersion::V2 {
        vec![
            plugin
                .feature_sets
                .iter()
                .find(|feature_set| feature_set.is_baseline())
                .cloned()
                .ok_or_else(|| {
                    anyhow!(
                        "{} publishes catalog-v2 but does not define a baseline wasm variant",
                        plugin.plugin_id
                    )
                })?,
        ]
    } else {
        plugin.feature_sets.clone()
    };
    let primary_feature_set = if catalog_version == CatalogVersion::V2 {
        WasmFeatureSet::baseline()
    } else {
        primary_feature_set(&plugin.feature_sets).clone()
    };
    let variants = selected_feature_sets
        .iter()
        .map(|feature_set| {
            build_prepared_plugin_variant(ctx, &plugin.plugin_dir, &dist, feature_set, lane)
        })
        .collect::<Result<Vec<_>>>()?;
    let descriptor = prepared_variant_descriptor(&variants, &primary_feature_set)?;
    let version = args.version.unwrap_or_else(|| descriptor.version.clone());
    let baseline_variant = variants
        .iter()
        .find(|variant| variant.feature_set.is_baseline());
    if catalog_version == CatalogVersion::V2 && baseline_variant.is_none() {
        bail!(
            "{} publishes catalog-v2 but did not produce a baseline wasm variant",
            plugin.plugin_id
        );
    }
    let sdk_constraint = plugin_descriptor_sdk_constraint(descriptor);
    let manifest = baseline_variant.map(|baseline_variant| PluginManifestV2 {
        schema_version: PLUGIN_MANIFEST_SCHEMA.to_string(),
        id: descriptor.id.clone(),
        plugin_type: descriptor.plugin_type().to_string(),
        provider_type: descriptor.provider_type().to_string(),
        version: version.clone(),
        publisher: "scryer".to_string(),
        artifact: "plugin.wasm.zst".to_string(),
        compression: "zstd".to_string(),
        wasm_digest: blake3_file(&baseline_variant.optimized_wasm)
            .expect("baseline variant wasm digest should be readable"),
        artifact_digest: blake3_file(&baseline_variant.compressed_zst.source_path)
            .expect("baseline variant zstd digest should be readable"),
        signature: "plugin.wasm.zst.bundle".to_string(),
    });
    let manifest_json = if catalog_version == CatalogVersion::V2 {
        let manifest_path = dist.join("plugin.manifest.json");
        fs::write(
            &manifest_path,
            serde_json::to_string_pretty(
                manifest
                    .as_ref()
                    .expect("baseline manifest should be present for v2 publishing"),
            )? + "\n",
        )?;
        Some(manifest_path)
    } else {
        None
    };
    let child_catalog = if catalog_version == CatalogVersion::V2 {
        Some(write_child_catalog_to_dir(
            ctx,
            &plugin,
            Some(ChildCatalogReleaseV2 {
                version: manifest
                    .as_ref()
                    .expect("baseline manifest should be present for v2 publishing")
                    .version
                    .clone(),
                sdk_constraint: sdk_constraint.clone(),
                artifact_manifest_url: official_plugin_manifest_url(
                    &plugin.plugin_id,
                    &manifest
                        .as_ref()
                        .expect("baseline manifest should be present for v2 publishing")
                        .version,
                ),
            }),
            existing_releases.clone(),
            &dist,
        )?)
    } else {
        None
    };
    let catalog_v3_snippet = if catalog_version == CatalogVersion::V3 {
        let release = catalog_v3_release_from_prepared_assets(
            &plugin,
            &version,
            &sdk_constraint,
            plugin.min_scryer_version.as_deref(),
            plugin.max_scryer_version.as_deref(),
            &variants,
        )?;
        Some(write_catalog_v3_snippet(
            &catalog_v3_plugin_entry(&plugin, vec![release]),
            &dist,
        )?)
    } else {
        None
    };
    Ok(OfficialPreparedRelease {
        dist,
        variants,
        manifest_json,
        child_catalog,
        catalog_v3_snippet,
    })
}

fn run_official_prepare(ctx: &TaskContext, args: OfficialPrepareArgs) -> Result<()> {
    let prepared = prepare_official_release(ctx, args)?;
    ok(format!(
        "wrote unsigned release assets to {}",
        prepared.dist.display()
    ));
    for variant in &prepared.variants {
        println!(
            "   Variant  : {} [{}]",
            variant.optimized_wasm.display(),
            if variant.feature_set.is_baseline() {
                "baseline".to_string()
            } else {
                variant
                    .feature_set
                    .required_features
                    .iter()
                    .map(|feature| feature.as_str())
                    .collect::<Vec<_>>()
                    .join(",")
            }
        );
        println!(
            "   Artifact : {}",
            variant.compressed_zst.source_path.display()
        );
        println!(
            "   Artifact : {}",
            variant.compressed_br.source_path.display()
        );
        if let Some(staged_path) = &variant.compressed_zst.staged_path {
            println!("   V3 Asset : {}", staged_path.display());
        }
        if let Some(staged_path) = &variant.compressed_br.staged_path {
            println!("   V3 Asset : {}", staged_path.display());
        }
    }
    if let Some(manifest_json) = &prepared.manifest_json {
        println!("   Manifest : {}", manifest_json.display());
    }
    if let Some(child_catalog) = &prepared.child_catalog {
        println!("   Catalog  : {}", child_catalog.pretty_json.display());
        println!("   Runtime  : {}", child_catalog.minified_zst.display());
    }
    if let Some(catalog_v3_snippet) = &prepared.catalog_v3_snippet {
        println!("   V3 Snip. : {}", catalog_v3_snippet.display());
    }
    Ok(())
}

fn run_official_prefetch(ctx: &TaskContext, args: OfficialPrefetchArgs) -> Result<()> {
    let plugins = official_plugin_dirs_by_id(ctx)?;
    let plugin_ids = if args.plugin_ids.is_empty() {
        plugins.keys().cloned().collect()
    } else {
        args.plugin_ids
    };

    let mut selected = BTreeSet::new();
    let plugin_ids = plugin_ids
        .into_iter()
        .filter(|plugin_id| selected.insert(plugin_id.clone()))
        .collect::<Vec<_>>();

    run_bounded(plugin_ids, |plugin_id| {
        let plugin_dir = plugins
            .get(&plugin_id)
            .ok_or_else(|| anyhow!("plugin '{plugin_id}' not found in local official plugins"))?;
        prefetch_plugin_dependencies(ctx, plugin_dir)
    })?;

    ok("prefetched plugin release dependencies");
    Ok(())
}

fn run_official_plan_current(ctx: &TaskContext, args: OfficialPlanCurrentArgs) -> Result<()> {
    if args.plugin_ids.is_empty() {
        bail!("official plan-current requires at least one plugin id");
    }

    let plugin_dirs = official_plugin_dirs_by_id(ctx)?;
    let mut selected = BTreeSet::new();
    for plugin_id in args.plugin_ids {
        if !selected.insert(plugin_id.clone()) {
            continue;
        }

        let plugin_dir = plugin_dirs
            .get(&plugin_id)
            .ok_or_else(|| anyhow!("plugin '{plugin_id}' not found in local official plugins"))?;
        let cargo_toml = plugin_dir.join("Cargo.toml");
        let metadata = plugin_manifest_metadata(&cargo_toml)?;
        if !metadata.catalog_versions.contains(&CatalogVersion::V3) {
            bail!("{plugin_id} does not publish catalog-v3");
        }
        println!("{}\t{}", plugin_id, package_version(&cargo_toml)?);
    }

    Ok(())
}

fn run_official_plan_changed(ctx: &TaskContext, args: OfficialPlanChangedArgs) -> Result<()> {
    let plugin_ids = official_plugin_dirs_by_id(ctx)?
        .into_keys()
        .collect::<Vec<_>>();
    run_official_prefetch(ctx, OfficialPrefetchArgs { plugin_ids })?;

    let options = release_options_from_plan_args(&args);
    let plans = collect_changed_release_targets(ctx, &options)?;
    if plans.is_empty() {
        ok("No official plugin changes detected since per-plugin release tags");
        return Ok(());
    }

    step("Planned changed official plugin releases");
    let mut output = String::new();
    for plan in &plans {
        println!(
            "   {} {} ({})",
            plan.target.plugin_id, plan.target.next_version, plan.reason
        );
        output.push_str(&format!(
            "{}\t{}\n",
            plan.target.plugin_id, plan.target.next_version
        ));
    }

    if let Some(path) = args.out {
        fs::write(&path, output)?;
        ok(format!("Wrote release plan to {}", path.display()));
    } else {
        print!("{output}");
    }

    Ok(())
}

fn run_official_verify_prepared(ctx: &TaskContext, dir: &Path) -> Result<()> {
    step(format!(
        "Verifying prepared release assets in {}",
        dir.display()
    ));
    let manifest_path = dir.join("plugin.manifest.json");
    let catalog_paths = catalog_asset_paths(dir);
    let catalog_v3_snippet = catalog_v3_snippet_path(dir);

    let has_v2_assets = manifest_path.is_file()
        || catalog_paths.pretty_json.is_file()
        || catalog_paths.minified_json.is_file()
        || catalog_paths.minified_zst.is_file();
    let has_v3_assets = catalog_v3_snippet.is_file();

    if !has_v2_assets && !has_v3_assets {
        bail!("prepared release is missing both catalog-v2 and catalog-v3 assets");
    }
    if has_v2_assets
        && !(manifest_path.is_file()
            && catalog_paths.pretty_json.is_file()
            && catalog_paths.minified_json.is_file()
            && catalog_paths.minified_zst.is_file())
    {
        bail!("prepared release has an incomplete catalog-v2 asset set");
    }

    if has_v2_assets {
        let compressed_wasm = dir.join("plugin.wasm.zst");
        let wasm = dir.join("plugin.wasm");
        for path in [&compressed_wasm, &wasm] {
            if !path.is_file() {
                bail!("prepared asset is missing: {}", path.display());
            }
        }
        let manifest: PluginManifestV2 = serde_json::from_slice(&fs::read(&manifest_path)?)
            .with_context(|| format!("failed to parse {}", manifest_path.display()))?;
        require_blake3_file(
            "compressed artifact",
            &manifest.artifact_digest,
            &compressed_wasm,
        )?;
        require_blake3_file("decompressed WASM", &manifest.wasm_digest, &wasm)?;

        let pretty_value: serde_json::Value =
            serde_json::from_slice(&fs::read(&catalog_paths.pretty_json)?).with_context(|| {
                format!("failed to parse {}", catalog_paths.pretty_json.display())
            })?;
        let runtime_value: serde_json::Value =
            serde_json::from_slice(&read_catalog_bytes(ctx, &catalog_paths.minified_zst)?)?;
        if pretty_value != runtime_value {
            bail!("pretty child catalog and minified zstd child catalog decode to different JSON");
        }
    }

    if has_v3_assets {
        for legacy_asset in [
            "plugin.wasm.zst",
            "plugin.wasm.br",
            "plugin.manifest.json",
            CATALOG_PRETTY_JSON,
            CATALOG_MINIFIED_JSON,
            CATALOG_MINIFIED_ZST,
        ] {
            let path = dir.join(legacy_asset);
            if path.is_file() {
                bail!(
                    "catalog-v3 prepared release must not contain legacy catalog-v2 asset {}",
                    path.display()
                );
            }
        }
        let snippet = read_catalog_v3_snippet_from_path(&catalog_v3_snippet)?;
        validate_catalog_v3_plugin_entry(&snippet)?;
        let expected_id;
        let expected_version;
        let expected_sdk_constraint;
        if has_v2_assets {
            let wasm = dir.join("plugin.wasm");
            let manifest: PluginManifestV2 = serde_json::from_slice(&fs::read(&manifest_path)?)
                .with_context(|| format!("failed to parse {}", manifest_path.display()))?;
            expected_id = manifest.id;
            expected_version = manifest.version;
            let descriptor = load_descriptor_from_wasm(&wasm)?;
            expected_sdk_constraint = plugin_descriptor_sdk_constraint(&descriptor);
        } else {
            let bootstrap_release = snippet
                .releases
                .iter()
                .find(|release| {
                    !snippet_artifacts_are_missing(&release.artifacts, dir).unwrap_or(true)
                })
                .ok_or_else(|| {
                    anyhow!("catalog-v3 snippet does not reference any prepared artifacts")
                })?;
            let bootstrap_artifact = bootstrap_release
                .artifacts
                .first()
                .ok_or_else(|| anyhow!("catalog-v3 snippet must include at least one artifact"))?;
            let bootstrap_artifact_name = url_file_name(&bootstrap_artifact.url)?;
            let bootstrap_artifact_path = dir.join(&bootstrap_artifact_name);
            let bootstrap_dir = tempfile::tempdir()?;
            let bootstrap_wasm = bootstrap_dir.path().join("bootstrap.wasm");
            decompress_plugin_wasm_artifact(ctx, &bootstrap_artifact_path, &bootstrap_wasm)?;
            let descriptor = load_descriptor_from_wasm(&bootstrap_wasm)?;
            validate_descriptor_contract(&descriptor)?;
            expected_id = descriptor.id.clone();
            expected_version = descriptor.version.clone();
            expected_sdk_constraint = plugin_descriptor_sdk_constraint(&descriptor);
        }

        if snippet.id != expected_id {
            bail!("catalog-v3 snippet id does not match prepared plugin id");
        }
        let Some(snippet_release) = snippet
            .releases
            .iter()
            .find(|release| release.version == expected_version)
        else {
            bail!("catalog-v3 snippet is missing release {}", expected_version);
        };
        if snippet_release.sdk_constraint != expected_sdk_constraint {
            bail!("catalog-v3 snippet sdk_constraint does not match prepared plugin");
        }
        if snippet_artifacts_are_missing(&snippet_release.artifacts, dir)? {
            bail!("catalog-v3 snippet references missing prepared artifacts");
        }
        let artifact_temp = tempfile::tempdir()?;
        for (index, snippet_artifact) in snippet_release.artifacts.iter().enumerate() {
            let artifact_name = url_file_name(&snippet_artifact.url)?;
            let artifact_path = dir.join(&artifact_name);
            let wasm_path = artifact_temp.path().join(format!("plugin-{index}.wasm"));
            decompress_plugin_wasm_artifact(ctx, &artifact_path, &wasm_path)?;
            validate_catalog_v3_release_artifact(snippet_artifact, &artifact_path, &wasm_path)?;
            if !snippet_artifact
                .signature_url
                .ends_with(&format!("{artifact_name}.bundle.zst"))
            {
                bail!(
                    "catalog-v3 snippet signature_url must end with {}.bundle.zst",
                    artifact_name
                );
            }
        }
    }

    ok("prepared assets are internally consistent");
    Ok(())
}

#[allow(dead_code)]
fn catalog_entry_from_local_plugin(plugin: &LocalPluginInfo) -> Result<CatalogV2Entry> {
    let version = plugin_crate_version(&plugin.plugin_dir)?;
    Ok(CatalogV2Entry {
        id: plugin.plugin_id.clone(),
        name: plugin.name.clone(),
        description: plugin.description.clone(),
        plugin_type: plugin.plugin_type.clone(),
        provider_type: plugin.provider_type.clone(),
        publisher: "scryer".to_string(),
        support_tier: "official".to_string(),
        docs_url: plugin.docs_url.clone(),
        source_repo: plugin.source_repo.clone(),
        child_catalog_url: official_plugin_child_catalog_url(&plugin.plugin_id, &version),
        required_signer: RequiredSignerV2 {
            github_repository: OFFICIAL_GITHUB_REPO.to_string(),
            github_workflow: Some(official_release_workflow()),
        },
    })
}

#[allow(dead_code)]
fn catalog_entry_from_child_catalog(catalog: &ChildCatalogV2) -> Result<CatalogV2Entry> {
    let release = latest_child_catalog_release(catalog)?;
    Ok(CatalogV2Entry {
        id: catalog.id.clone(),
        name: catalog.name.clone(),
        description: catalog.description.clone(),
        plugin_type: catalog.plugin_type.clone(),
        provider_type: catalog.provider_type.clone(),
        publisher: catalog.publisher.clone(),
        support_tier: catalog.support_tier.clone(),
        docs_url: catalog.docs_url.clone(),
        source_repo: catalog.source_repo.clone(),
        child_catalog_url: official_plugin_child_catalog_url(&catalog.id, &release.version),
        required_signer: RequiredSignerV2 {
            github_repository: OFFICIAL_GITHUB_REPO.to_string(),
            github_workflow: Some(official_release_workflow()),
        },
    })
}

#[allow(dead_code)]
fn merge_catalog_plugin_entries(
    existing: Vec<CatalogV2Entry>,
    updates: Vec<CatalogV2Entry>,
) -> Vec<CatalogV2Entry> {
    let mut by_id = BTreeMap::new();
    for entry in existing {
        by_id.insert(entry.id.clone(), entry);
    }
    for entry in updates {
        by_id.insert(entry.id.clone(), entry);
    }
    by_id.into_values().collect()
}

fn official_required_signer() -> RequiredSignerV2 {
    RequiredSignerV2 {
        github_repository: OFFICIAL_GITHUB_REPO.to_string(),
        github_workflow: Some(official_release_workflow()),
    }
}

fn rule_pack_artifact_file_name(rule_pack_id: &str, compression_suffix: &str) -> String {
    format!("{rule_pack_id}.min.json.{compression_suffix}")
}

fn rule_pack_minified_json_file_name(rule_pack_id: &str) -> String {
    format!("{rule_pack_id}.min.json")
}

fn stage_hashed_asset_copy(
    source_path: &Path,
    logical_name: &str,
    output_dir: &Path,
) -> Result<(PathBuf, Vec<String>)> {
    let digests = file_digests(source_path)?;
    let file_name = hashed_filename(logical_name, &digests)?;
    let output_path = output_dir.join(file_name);
    fs::copy(source_path, &output_path).with_context(|| {
        format!(
            "failed to stage hashed asset copy {}",
            output_path.display()
        )
    })?;
    Ok((output_path, digests))
}

fn catalog_v3_artifact_from_staged_file(
    digests: Vec<String>,
    primary_url: String,
    mirror_urls: Vec<String>,
) -> Result<CatalogV3Artifact> {
    let signature_url = format!("{primary_url}.bundle.zst");
    let signature_mirror_urls = mirror_urls
        .iter()
        .map(|url| format!("{url}.bundle.zst"))
        .collect::<Vec<_>>();
    Ok(CatalogV3Artifact {
        url: primary_url,
        mirror_urls,
        signature_url,
        signature_mirror_urls,
        digests,
    })
}

fn catalog_v3_plugin_artifact_from_staged_file(
    runtime: &str,
    feature_set: &WasmFeatureSet,
    wasm_digests: Vec<String>,
    bytes: u64,
    digests: Vec<String>,
    primary_url: String,
    mirror_urls: Vec<String>,
) -> Result<CatalogV3PluginArtifact> {
    let location = catalog_v3_artifact_from_staged_file(digests, primary_url, mirror_urls)?;
    Ok(CatalogV3PluginArtifact {
        runtime: runtime.to_string(),
        required_features: feature_set.required_features.clone(),
        wasm_digests,
        bytes,
        url: location.url,
        mirror_urls: location.mirror_urls,
        signature_url: location.signature_url,
        signature_mirror_urls: location.signature_mirror_urls,
        digests: location.digests,
    })
}

fn build_prepared_plugin_variant(
    ctx: &TaskContext,
    plugin_dir: &Path,
    dist: &Path,
    feature_set: &WasmFeatureSet,
    lane: PluginArtifactLane,
) -> Result<PreparedPluginVariant> {
    let wasm = build_plugin_wasm(ctx, plugin_dir, feature_set)?;
    let (optimized, compressed_zst_source, compressed_br_source, descriptor) =
        optimize_and_compress_wasm(ctx, &wasm, dist, feature_set, lane)?;
    let (staged_zst, zst_digests) = if lane == PluginArtifactLane::V3 {
        let (path, digests) = stage_hashed_asset_copy(
            &compressed_zst_source,
            &plugin_variant_logical_file_name(feature_set, lane, "zst"),
            dist,
        )?;
        (Some(path), digests)
    } else {
        (None, file_digests(&compressed_zst_source)?)
    };
    let (staged_br, br_digests) = if lane == PluginArtifactLane::V3 {
        let (path, digests) = stage_hashed_asset_copy(
            &compressed_br_source,
            &plugin_variant_logical_file_name(feature_set, lane, "br"),
            dist,
        )?;
        (Some(path), digests)
    } else {
        (None, file_digests(&compressed_br_source)?)
    };

    Ok(PreparedPluginVariant {
        feature_set: feature_set.clone(),
        descriptor,
        bytes: fs::metadata(&optimized)
            .with_context(|| format!("failed to stat {}", optimized.display()))?
            .len(),
        wasm_digests: file_digests(&optimized)?,
        optimized_wasm: optimized,
        compressed_zst: PreparedCompressedArtifact {
            source_path: compressed_zst_source,
            staged_path: staged_zst,
            digests: zst_digests,
        },
        compressed_br: PreparedCompressedArtifact {
            source_path: compressed_br_source,
            staged_path: staged_br,
            digests: br_digests,
        },
    })
}

fn prepared_variant_descriptor<'a>(
    variants: &'a [PreparedPluginVariant],
    primary_feature_set: &WasmFeatureSet,
) -> Result<&'a PluginDescriptor> {
    let primary = variants
        .iter()
        .find(|variant| &variant.feature_set == primary_feature_set)
        .ok_or_else(|| anyhow!("failed to locate primary prepared plugin variant"))?;
    let primary_json = serde_json::to_value(&primary.descriptor)?;
    for variant in variants {
        if serde_json::to_value(&variant.descriptor)? != primary_json {
            bail!(
                "plugin descriptor differs between '{}' and '{}' feature variants",
                primary.feature_set.slug(),
                variant.feature_set.slug()
            );
        }
    }
    Ok(&primary.descriptor)
}

fn merge_catalog_v3_plugin_entries(
    existing: Vec<CatalogV3PluginEntry>,
    updates: Vec<CatalogV3PluginEntry>,
) -> Vec<CatalogV3PluginEntry> {
    let mut by_id = BTreeMap::new();
    for entry in existing {
        by_id.insert(entry.id.clone(), entry);
    }
    for mut entry in updates {
        if let Some(existing_entry) = by_id.remove(&entry.id) {
            let mut releases_by_version = BTreeMap::new();
            for release in &existing_entry.releases {
                releases_by_version.insert(release.version.clone(), release.clone());
            }
            for release in &entry.releases {
                releases_by_version.insert(release.version.clone(), release.clone());
            }

            let update_has_latest_metadata = catalog_v3_entry_latest_version(&entry)
                >= catalog_v3_entry_latest_version(&existing_entry);
            let mut merged_entry = if update_has_latest_metadata {
                entry
            } else {
                existing_entry
            };
            merged_entry.releases = releases_by_version.into_values().collect();
            sort_catalog_v3_releases_newest_first(&mut merged_entry.releases);
            by_id.insert(merged_entry.id.clone(), merged_entry);
        } else {
            sort_catalog_v3_releases_newest_first(&mut entry.releases);
            by_id.insert(entry.id.clone(), entry);
        }
    }
    by_id.into_values().collect()
}

fn catalog_v3_entry_latest_version(entry: &CatalogV3PluginEntry) -> Option<Version> {
    entry
        .releases
        .iter()
        .filter_map(|release| Version::parse(&release.version).ok())
        .max()
}

fn sort_catalog_v3_releases_newest_first(releases: &mut [CatalogV3Release]) {
    releases.sort_by(|left, right| {
        match (
            Version::parse(&left.version),
            Version::parse(&right.version),
        ) {
            (Ok(left), Ok(right)) => right.cmp(&left),
            _ => right.version.cmp(&left.version),
        }
    });
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct CatalogV3ReleaseKey {
    plugin_id: String,
    version: String,
}

fn parse_catalog_v3_release_key(value: &str) -> Result<CatalogV3ReleaseKey> {
    let (plugin_id, version) = value
        .split_once('@')
        .ok_or_else(|| anyhow!("catalog-v3 release removal must be PLUGIN_ID@VERSION: {value}"))?;
    let plugin_id = plugin_id.trim();
    let version = version.trim();
    if plugin_id.is_empty() || version.is_empty() {
        bail!("catalog-v3 release removal must be PLUGIN_ID@VERSION: {value}");
    }
    Version::parse(version)
        .with_context(|| format!("invalid catalog-v3 release removal version {version}"))?;
    Ok(CatalogV3ReleaseKey {
        plugin_id: plugin_id.to_string(),
        version: version.to_string(),
    })
}

fn parse_catalog_v3_release_keys(values: &[String]) -> Result<BTreeSet<CatalogV3ReleaseKey>> {
    values
        .iter()
        .map(|value| parse_catalog_v3_release_key(value))
        .collect()
}

fn validate_catalog_v3_preserves_existing_releases(
    existing: &CatalogV3,
    candidate: &CatalogV3,
    allowed_removals: &BTreeSet<CatalogV3ReleaseKey>,
) -> Result<()> {
    let candidate_by_id = candidate
        .plugins
        .iter()
        .map(|plugin| {
            (
                plugin.id.as_str(),
                plugin
                    .releases
                    .iter()
                    .map(|release| release.version.as_str())
                    .collect::<BTreeSet<_>>(),
            )
        })
        .collect::<BTreeMap<_, _>>();
    let mut missing = Vec::new();
    for plugin in &existing.plugins {
        let candidate_versions = candidate_by_id.get(plugin.id.as_str());
        for release in &plugin.releases {
            let key = CatalogV3ReleaseKey {
                plugin_id: plugin.id.clone(),
                version: release.version.clone(),
            };
            if allowed_removals.contains(&key) {
                continue;
            }
            let preserved = candidate_versions
                .map(|versions| versions.contains(release.version.as_str()))
                .unwrap_or(false);
            if !preserved {
                missing.push(format!("{}@{}", key.plugin_id, key.version));
            }
        }
    }
    if !missing.is_empty() {
        bail!(
            "candidate catalog-v3 removed existing release(s): {}; pass --allow-release-removal PLUGIN_ID@VERSION for intentional removals",
            missing.join(", ")
        );
    }
    Ok(())
}

fn catalog_v3_release_from_prepared_assets(
    plugin: &LocalPluginInfo,
    version: &str,
    sdk_constraint: &str,
    min_scryer_version: Option<&str>,
    max_scryer_version: Option<&str>,
    variants: &[PreparedPluginVariant],
) -> Result<CatalogV3Release> {
    let mut artifacts = Vec::new();
    let distribution_base_url = plugin.distribution_base_url.clone();
    for variant in variants {
        for compressed_artifact in [&variant.compressed_zst, &variant.compressed_br] {
            let staged_path = compressed_artifact.staged_path.as_ref().ok_or_else(|| {
                anyhow!(
                    "{} catalog-v3 release is missing staged v3 artifact for {}",
                    plugin.plugin_id,
                    compressed_artifact.source_path.display()
                )
            })?;
            let file_name = compressed_artifact
                .staged_path
                .as_ref()
                .expect("staged_path should be present")
                .file_name()
                .and_then(|value| value.to_str())
                .ok_or_else(|| anyhow!("invalid artifact path {}", staged_path.display()))?
                .to_string();
            let primary_url =
                versioned_distribution_url(&distribution_base_url, version, &file_name);
            artifacts.push(catalog_v3_plugin_artifact_from_staged_file(
                COMPONENT_WASM_TARGET,
                &variant.feature_set,
                variant.wasm_digests.clone(),
                variant.bytes,
                compressed_artifact.digests.clone(),
                primary_url,
                official_plugin_v3_github_mirror_urls(&plugin.plugin_id, version, &file_name),
            )?);
        }
    }
    Ok(CatalogV3Release {
        version: version.to_string(),
        sdk_constraint: sdk_constraint.to_string(),
        min_scryer_version: min_scryer_version.map(str::to_string),
        max_scryer_version: max_scryer_version.map(str::to_string),
        artifacts,
    })
}

fn catalog_v3_plugin_entry(
    plugin: &LocalPluginInfo,
    releases: Vec<CatalogV3Release>,
) -> CatalogV3PluginEntry {
    CatalogV3PluginEntry {
        id: plugin.plugin_id.clone(),
        name: plugin.name.clone(),
        description: plugin.description.clone(),
        plugin_type: plugin.plugin_type.clone(),
        provider_type: plugin.provider_type.clone(),
        publisher: "scryer".to_string(),
        support_tier: "official".to_string(),
        status: plugin.status,
        docs_url: plugin.docs_url.clone(),
        source_repo: plugin.source_repo.clone(),
        required_signer: official_required_signer(),
        releases,
    }
}

fn catalog_v3_entry_from_current_plugin_build(
    ctx: &TaskContext,
    plugin: &LocalPluginInfo,
    dist: &Path,
) -> Result<CatalogV3PluginEntry> {
    let primary_feature_set = primary_feature_set(&plugin.feature_sets).clone();
    let variants = plugin
        .feature_sets
        .iter()
        .map(|feature_set| {
            build_prepared_plugin_variant(
                ctx,
                &plugin.plugin_dir,
                dist,
                feature_set,
                PluginArtifactLane::V3,
            )
        })
        .collect::<Result<Vec<_>>>()?;
    let descriptor = prepared_variant_descriptor(&variants, &primary_feature_set)?;
    let release = catalog_v3_release_from_prepared_assets(
        plugin,
        &descriptor.version,
        &plugin_descriptor_sdk_constraint(descriptor),
        plugin.min_scryer_version.as_deref(),
        plugin.max_scryer_version.as_deref(),
        &variants,
    )?;
    Ok(catalog_v3_plugin_entry(plugin, vec![release]))
}

#[allow(dead_code)]
fn rule_pack_asset_url(asset_name: &str) -> String {
    github_release_asset_url(
        OFFICIAL_GITHUB_REPO,
        CENTRAL_CATALOG_RELEASE_TAG,
        asset_name,
    )
}

fn validate_rule_pack_source_entry(entry: &RulePackSourceEntry) -> Result<()> {
    if !entry
        .id
        .as_bytes()
        .first()
        .is_some_and(u8::is_ascii_alphanumeric)
        || !entry
            .id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
    {
        bail!(
            "invalid rule pack id '{}': expected letters, digits, hyphens or underscores",
            entry.id
        );
    }
    if entry.asset.contains(['/', '\\'])
        || Path::new(&entry.asset)
            .file_name()
            .and_then(|name| name.to_str())
            != Some(entry.asset.as_str())
    {
        bail!(
            "rule pack asset '{}' must be a bare filename inside rule_packs/",
            entry.asset
        );
    }
    if let Some(version) = &entry.min_scryer_version {
        Version::parse(version).context("invalid rule-pack min_scryer_version")?;
    }
    if entry.distribution_base_url.trim().is_empty() {
        bail!("rule pack '{}' requires distribution_base_url", entry.id);
    }
    Ok(())
}

fn load_rule_pack_manifest(path: &Path) -> Result<RulePackManifestV1> {
    let manifest: RulePackManifestV1 = serde_json::from_slice(&fs::read(path)?)
        .with_context(|| format!("failed to parse {}", path.display()))?;
    if manifest.schema_version != 1 {
        bail!(
            "{}: unsupported rule pack schema {}",
            path.display(),
            manifest.schema_version
        );
    }
    if manifest.id.trim().is_empty() {
        bail!("{}: rule pack id is required", path.display());
    }
    if manifest.name.trim().is_empty() {
        bail!("{}: rule pack name is required", path.display());
    }
    if manifest.author.trim().is_empty() {
        bail!("{}: rule pack author is required", path.display());
    }
    Version::parse(&manifest.version).with_context(|| {
        format!(
            "{}: invalid rule pack version {}",
            path.display(),
            manifest.version
        )
    })?;
    if manifest.rules.is_empty() {
        bail!(
            "{}: rule pack must contain at least one rule",
            path.display()
        );
    }
    Ok(manifest)
}

#[allow(dead_code)]
fn load_rule_pack_catalog_entries(ctx: &TaskContext) -> Result<Vec<PreparedRulePack>> {
    let manifest_path = ctx.repo_root.join(RULE_PACK_SOURCE_MANIFEST);
    let source: RulePackSourceManifest = serde_json::from_slice(&fs::read(&manifest_path)?)
        .with_context(|| format!("failed to parse {}", manifest_path.display()))?;
    let mut prepared = Vec::new();
    let mut ids = BTreeSet::new();
    for rule_pack in source.rule_packs {
        let asset_name = Path::new(&rule_pack.asset)
            .file_name()
            .and_then(|value| value.to_str())
            .ok_or_else(|| anyhow!("invalid rule pack asset {}", rule_pack.asset))?
            .to_string();
        if asset_name != rule_pack.asset {
            bail!(
                "rule pack asset '{}' must be a bare filename inside rule_packs/",
                rule_pack.asset
            );
        }
        if let Some(min_scryer_version) = rule_pack.min_scryer_version.as_deref() {
            Version::parse(min_scryer_version.trim()).with_context(|| {
                format!(
                    "rule pack asset '{}' has invalid min_scryer_version {}",
                    asset_name, min_scryer_version
                )
            })?;
        }
        if rule_pack.id.trim().is_empty() {
            bail!("rule pack source entry for '{}' is missing id", asset_name);
        }
        if rule_pack.distribution_base_url.trim().is_empty() {
            bail!(
                "rule pack source entry for '{}' is missing distribution_base_url",
                asset_name
            );
        }
        let source_path = ctx.repo_root.join("rule_packs").join(&asset_name);
        let manifest = load_rule_pack_manifest(&source_path)?;
        if manifest.id != rule_pack.id {
            bail!(
                "rule pack source id '{}' does not match manifest id '{}'",
                rule_pack.id,
                manifest.id
            );
        }
        if !ids.insert(manifest.id.clone()) {
            bail!("duplicate rule pack id {}", manifest.id);
        }
        prepared.push(PreparedRulePack {
            entry: RulePackCatalogEntryV2 {
                id: manifest.id,
                name: manifest.name,
                description: manifest.description,
                author: manifest.author,
                version: manifest.version,
                url: rule_pack_asset_url(&asset_name),
                min_scryer_version: rule_pack.min_scryer_version,
            },
            source_path,
            asset_name,
        });
    }
    Ok(prepared)
}

fn prepare_rule_pack_v3_entries(
    ctx: &TaskContext,
    output_dir: &Path,
    selected_ids: &BTreeSet<String>,
    catalog_version: u64,
) -> Result<Vec<PreparedRulePackV3>> {
    let generation_tag = central_catalog_v3_generation_tag(catalog_version);
    fs::create_dir_all(output_dir)?;
    let manifest_path = ctx.repo_root.join(RULE_PACK_SOURCE_MANIFEST);
    let source: RulePackSourceManifest = serde_json::from_slice(&fs::read(&manifest_path)?)
        .with_context(|| format!("failed to parse {}", manifest_path.display()))?;
    let mut prepared = Vec::new();
    let mut ids = BTreeSet::new();

    for rule_pack in source.rule_packs {
        if !selected_ids.is_empty() && !selected_ids.contains(&rule_pack.id) {
            continue;
        }
        validate_rule_pack_source_entry(&rule_pack)?;
        let asset_name = Path::new(&rule_pack.asset)
            .file_name()
            .and_then(|value| value.to_str())
            .ok_or_else(|| anyhow!("invalid rule pack asset {}", rule_pack.asset))?
            .to_string();
        let source_path = ctx.repo_root.join("rule_packs").join(&asset_name);
        let manifest = load_rule_pack_manifest(&source_path)?;
        if manifest.id != rule_pack.id {
            bail!(
                "rule pack source id '{}' does not match manifest id '{}'",
                rule_pack.id,
                manifest.id
            );
        }
        if !ids.insert(manifest.id.clone()) {
            bail!("duplicate rule pack id {}", manifest.id);
        }
        let base_name = rule_pack_minified_json_file_name(&manifest.id);
        let minified_json_path = output_dir.join(&base_name);
        let minified = serde_json::to_string(
            &serde_json::from_slice::<serde_json::Value>(&fs::read(&source_path)?)
                .with_context(|| format!("failed to parse {}", source_path.display()))?,
        )?;
        fs::write(&minified_json_path, minified)
            .with_context(|| format!("failed to write {}", minified_json_path.display()))?;

        let zst_source = output_dir.join(rule_pack_artifact_file_name(&manifest.id, "zst"));
        run_checked(
            ctx.command("zstd")
                .arg(ZSTD_LEVEL)
                .arg("-f")
                .arg(&minified_json_path)
                .arg("-o")
                .arg(&zst_source),
        )?;
        let br_source = output_dir.join(rule_pack_artifact_file_name(&manifest.id, "br"));
        write_brotli_file(&minified_json_path, &br_source)?;
        let (hashed_zst, zst_digests) = stage_hashed_asset_copy(
            &zst_source,
            &rule_pack_artifact_file_name(&manifest.id, "zst"),
            output_dir,
        )?;
        let (hashed_br, br_digests) = stage_hashed_asset_copy(
            &br_source,
            &rule_pack_artifact_file_name(&manifest.id, "br"),
            output_dir,
        )?;
        let version = manifest.version.clone();
        let primary_base = trim_url_base(&rule_pack.distribution_base_url);
        let zst_name = hashed_zst
            .file_name()
            .and_then(|value| value.to_str())
            .ok_or_else(|| anyhow!("invalid staged rule pack asset {}", hashed_zst.display()))?
            .to_string();
        let br_name = hashed_br
            .file_name()
            .and_then(|value| value.to_str())
            .ok_or_else(|| anyhow!("invalid staged rule pack asset {}", hashed_br.display()))?
            .to_string();
        prepared.push(PreparedRulePackV3 {
            entry: CatalogV3RulePackEntry {
                id: manifest.id.clone(),
                name: manifest.name,
                description: manifest.description,
                author: manifest.author,
                releases: vec![CatalogV3RulePackRelease {
                    version: version.clone(),
                    min_scryer_version: rule_pack.min_scryer_version,
                    rule_pack_digests: file_digests(&minified_json_path)?,
                    rule_pack_bytes: Some(fs::metadata(&minified_json_path)?.len()),
                    _customizable: manifest.customizable,
                    artifacts: vec![
                        CatalogV3Artifact {
                            url: versioned_distribution_url(&primary_base, &version, &zst_name),
                            mirror_urls: vec![github_release_asset_url(
                                OFFICIAL_GITHUB_REPO,
                                &generation_tag,
                                &zst_name,
                            )],
                            signature_url: versioned_distribution_url(
                                &primary_base,
                                &version,
                                &signature_bundle_file_name(&zst_name),
                            ),
                            signature_mirror_urls: vec![github_release_asset_url(
                                OFFICIAL_GITHUB_REPO,
                                &generation_tag,
                                &signature_bundle_file_name(&zst_name),
                            )],
                            digests: zst_digests,
                        },
                        CatalogV3Artifact {
                            url: versioned_distribution_url(&primary_base, &version, &br_name),
                            mirror_urls: vec![github_release_asset_url(
                                OFFICIAL_GITHUB_REPO,
                                &generation_tag,
                                &br_name,
                            )],
                            signature_url: versioned_distribution_url(
                                &primary_base,
                                &version,
                                &signature_bundle_file_name(&br_name),
                            ),
                            signature_mirror_urls: vec![github_release_asset_url(
                                OFFICIAL_GITHUB_REPO,
                                &generation_tag,
                                &signature_bundle_file_name(&br_name),
                            )],
                            digests: br_digests,
                        },
                    ],
                }],
            },
        });
    }

    if !selected_ids.is_empty() {
        let prepared_ids = prepared
            .iter()
            .map(|rule_pack| rule_pack.entry.id.as_str())
            .collect::<BTreeSet<_>>();
        for id in selected_ids {
            if !prepared_ids.contains(id.as_str()) {
                bail!("rule pack '{id}' was not found in {RULE_PACK_SOURCE_MANIFEST}");
            }
        }
    }

    Ok(prepared)
}

/// A rule-pack release with its GitHub mirror URLs removed: what must match
/// between a published release and a re-prepared one of the same version.
fn rule_pack_release_identity(release: &CatalogV3RulePackRelease) -> Result<serde_json::Value> {
    let mut release = release.clone();
    for artifact in &mut release.artifacts {
        artifact.mirror_urls.clear();
        artifact.signature_mirror_urls.clear();
    }
    Ok(serde_json::to_value(release)?)
}

fn merge_catalog_v3_rule_pack_entries(
    mut existing: Vec<CatalogV3RulePackEntry>,
    updates: Vec<CatalogV3RulePackEntry>,
) -> Result<Vec<CatalogV3RulePackEntry>> {
    for update in updates {
        if let Some(current) = existing.iter_mut().find(|entry| entry.id == update.id) {
            for release in update.releases {
                if let Some(previous) = current
                    .releases
                    .iter()
                    .find(|previous| previous.version == release.version)
                {
                    // Mirrors name the generation that first published the
                    // release; a re-prepare in a later generation keeps them.
                    if rule_pack_release_identity(previous)?
                        != rule_pack_release_identity(&release)?
                    {
                        bail!(
                            "rule pack '{}' release {} differs from published history; publish a new immutable version",
                            update.id,
                            release.version
                        );
                    }
                } else {
                    current.releases.push(release);
                }
            }
            current.name = update.name;
            current.description = update.description;
            current.author = update.author;
            current.releases.sort_by(|left, right| {
                Version::parse(&right.version)
                    .expect("merged rule-pack release versions were validated")
                    .cmp(
                        &Version::parse(&left.version)
                            .expect("merged rule-pack release versions were validated"),
                    )
            });
        } else {
            existing.push(update);
        }
    }
    existing.sort_by(|left, right| left.id.cmp(&right.id));
    Ok(existing)
}

#[allow(dead_code)]
fn stage_rule_pack_assets(rule_packs: &[PreparedRulePack], output_dir: &Path) -> Result<()> {
    for rule_pack in rule_packs {
        fs::copy(
            &rule_pack.source_path,
            output_dir.join(&rule_pack.asset_name),
        )
        .with_context(|| {
            format!(
                "failed to stage rule pack asset {}",
                rule_pack.source_path.display()
            )
        })?;
    }
    Ok(())
}

fn retired_catalog_v2_command(command: &str) -> Result<()> {
    bail!(
        "{command} is retired with catalog-v2 publishing; use the catalog-v3 release flow instead"
    )
}

fn run_catalog_render_v2(_ctx: &TaskContext) -> Result<()> {
    retired_catalog_v2_command("catalog render-v2")
}

fn run_catalog_render_v3(ctx: &TaskContext, args: CatalogRenderV3Args) -> Result<()> {
    run_catalog_prepare_v3(
        ctx,
        CatalogPrepareV3Args {
            out: args.out,
            plugin_ids: args.plugin_ids,
            rule_pack_ids: args.rule_pack_ids,
            existing_catalog: args.existing_catalog,
            prepared_plugin_root: None,
            allow_release_removals: args.allow_release_removals,
            allow_selected_rebuild: false,
        },
    )
}

fn run_catalog_prepare_v2(_ctx: &TaskContext, _args: CatalogPrepareV2Args) -> Result<()> {
    retired_catalog_v2_command("catalog prepare-v2")
}

fn run_catalog_prepare_v3(ctx: &TaskContext, args: CatalogPrepareV3Args) -> Result<()> {
    let dist = args
        .out
        .clone()
        .unwrap_or_else(|| default_central_catalog_v3_dir(ctx));
    let existing_catalog = match args.existing_catalog.as_deref() {
        Some(path) => Some(read_catalog_v3_from_path(ctx, path)?),
        None => None,
    };
    let allowed_release_removals = parse_catalog_v3_release_keys(&args.allow_release_removals)?;
    let selected_rule_pack_ids = args.rule_pack_ids.into_iter().collect::<BTreeSet<_>>();
    let has_plugin_selection = !args.plugin_ids.is_empty();
    let has_rule_pack_selection = !selected_rule_pack_ids.is_empty();
    if (has_plugin_selection || has_rule_pack_selection)
        && existing_catalog.is_none()
        && !args.allow_selected_rebuild
    {
        bail!(
            "catalog prepare-v3/render-v3 with selectors requires --existing-catalog so selected entries can be merged into a baseline; use --allow-selected-rebuild only for an intentional full plugin catalog rebuild from prepared plugin snippets"
        );
    }
    if args.allow_selected_rebuild && args.prepared_plugin_root.is_none() {
        bail!("catalog prepare-v3 --allow-selected-rebuild requires --prepared-plugin-root");
    }
    if args.allow_selected_rebuild && args.plugin_ids.is_empty() {
        bail!("catalog prepare-v3 --allow-selected-rebuild requires at least one --plugin-id");
    }
    if args.prepared_plugin_root.is_none() && (!has_rule_pack_selection || has_plugin_selection) {
        ensure_current_sdk_dependency_is_published(ctx)?;
    }
    // One number names the generation everywhere: the hashed asset names, the
    // R2 path, and the GitHub generation release the mirrors point at.
    let catalog_version = existing_catalog
        .as_ref()
        .map(|catalog| catalog.catalog_version.max(1) + 1)
        .unwrap_or(1);
    let prepared_rule_packs = if has_plugin_selection && !has_rule_pack_selection {
        Vec::new()
    } else {
        prepare_rule_pack_v3_entries(ctx, &dist, &selected_rule_pack_ids, catalog_version)?
    };
    let mut plugins = if args.plugin_ids.is_empty() && has_rule_pack_selection {
        existing_catalog
            .as_ref()
            .map(|catalog| catalog.plugins.clone())
            .unwrap_or_default()
    } else if args.plugin_ids.is_empty() {
        step("Preparing catalog-v3 assets from current official plugin builds");
        let mut entries = Vec::new();
        for plugin in discover_local_plugins(ctx)? {
            if !plugin_publishes_catalog(&plugin, CatalogVersion::V3) {
                continue;
            }
            if let Some(root) = args.prepared_plugin_root.as_deref() {
                let prepared_dir = root.join(&plugin.plugin_id);
                if prepared_dir.is_dir() {
                    entries.extend(read_prepared_catalog_v3_entries(&prepared_dir)?);
                    continue;
                }
            }
            entries.push(catalog_v3_entry_from_current_plugin_build(
                ctx,
                &plugin,
                &dist.join("plugins").join(&plugin.plugin_id),
            )?);
        }
        let existing_entries = existing_catalog
            .as_ref()
            .map(|existing| existing.plugins.clone())
            .unwrap_or_default();
        merge_catalog_v3_plugin_entries(existing_entries, entries)
    } else {
        if args.prepared_plugin_root.is_some() {
            step("Preparing catalog-v3 assets from prepared plugin snippets");
        } else {
            step("Preparing catalog-v3 assets from selected current official plugin builds");
        }
        let mut selected = BTreeSet::new();
        let mut updates = Vec::new();
        for plugin_id in &args.plugin_ids {
            if !selected.insert(plugin_id.clone()) {
                continue;
            }
            if let Some(root) = args.prepared_plugin_root.as_deref() {
                if !official_plugin_catalog_versions(ctx, plugin_id)?.contains(&CatalogVersion::V3)
                {
                    continue;
                }
                updates.extend(read_prepared_catalog_v3_entries(&root.join(plugin_id))?);
            } else {
                let plugin = discover_local_official_plugin(ctx, plugin_id)?;
                if !plugin_publishes_catalog(&plugin, CatalogVersion::V3) {
                    continue;
                }
                updates.push(catalog_v3_entry_from_current_plugin_build(
                    ctx,
                    &plugin,
                    &dist.join("plugins").join(&plugin.plugin_id),
                )?);
            }
        }
        let base_plugins = existing_catalog
            .clone()
            .map(|catalog| catalog.plugins)
            .unwrap_or_default();
        merge_catalog_v3_plugin_entries(base_plugins, updates)
    };
    apply_catalog_v3_release_constraints(ctx, &mut plugins)?;

    let rule_packs = merge_catalog_v3_rule_pack_entries(
        existing_catalog
            .as_ref()
            .map(|catalog| catalog.rule_packs.clone())
            .unwrap_or_default(),
        prepared_rule_packs
            .iter()
            .map(|rule_pack| rule_pack.entry.clone())
            .collect(),
    )?;
    let catalog = CatalogV3 {
        schema_version: CATALOG_V3_SCHEMA.to_string(),
        catalog_version,
        plugins,
        community_sources: load_community_catalog_v3_sources(ctx)?,
        rule_packs,
    };
    validate_catalog_v3(&catalog)?;
    if let Some(existing) = existing_catalog.as_ref() {
        validate_catalog_v3_preserves_existing_releases(
            existing,
            &catalog,
            &allowed_release_removals,
        )?;
    }
    // A re-prepared release that is already published keeps its published
    // artifacts (see `merge_catalog_v3_rule_pack_entries`); only artifacts the
    // merged catalog actually references are staged for upload.
    let catalog_pack_artifacts = catalog
        .rule_packs
        .iter()
        .flat_map(|pack| &pack.releases)
        .flat_map(|release| &release.artifacts)
        .map(serde_json::to_value)
        .collect::<Result<Vec<_>, _>>()?;
    let mut staged_pack_artifacts = Vec::new();
    for artifact in prepared_rule_packs
        .iter()
        .flat_map(|pack| &pack.entry.releases)
        .flat_map(|release| &release.artifacts)
    {
        if catalog_pack_artifacts.contains(&serde_json::to_value(artifact)?) {
            staged_pack_artifacts.push(artifact);
        }
    }
    fs::create_dir_all(&dist)?;
    fs::write(
        dist.join(PREPARED_RULE_PACK_ARTIFACTS),
        serde_json::to_vec_pretty(&staged_pack_artifacts)?,
    )?;
    let central_paths = write_catalog_v3_assets(ctx, &catalog, &dist)?;

    // Supported clients read only the modern redirect and take the master
    // catalog unfiltered, so the master is the one rung.
    let staged = stage_hashed_central_catalog_v3_artifacts(&central_paths, &dist, catalog_version)?;
    let modern_ladder = staged
        .iter()
        .map(|(_, artifact)| CatalogV3RedirectArtifact {
            url: artifact.url.clone(),
            mirror_urls: artifact.mirror_urls.clone(),
            signature_url: artifact.signature_url.clone(),
            signature_mirror_urls: artifact.signature_mirror_urls.clone(),
        })
        .collect::<Vec<_>>();
    let modern_redirect_path = write_catalog_v3_redirect(
        &CatalogV3Redirect {
            schema_version: CATALOG_V3_REDIRECT_SCHEMA.to_string(),
            catalog_version,
            artifacts: modern_ladder,
        },
        &dist.join(CATALOG_V3_MODERN_REDIRECT_JSON),
    )?;
    ok(format!("wrote {}", central_paths.minified_zst.display()));
    ok(format!("wrote {}", modern_redirect_path.display()));
    Ok(())
}

fn run_catalog_publish_v2(_ctx: &TaskContext) -> Result<()> {
    retired_catalog_v2_command("catalog publish-v2")
}

fn run_catalog_publish_v3(_ctx: &TaskContext) -> Result<()> {
    bail!(
        "catalog publish-v3 without an existing catalog would drop release history; use the signed release-plugin-v3 workflow or catalog prepare-v3 --existing-catalog"
    )
}

struct R2Config {
    endpoint_url: String,
    bucket: String,
    access_key_id: String,
    secret_access_key: String,
}

fn r2_config_from_env() -> Result<R2Config> {
    let account_id = first_nonempty_env(&[R2_ACCOUNT_ID_ENV, R2_ACCOUNT_ID_ENV_LEGACY])
        .ok_or_else(|| {
            anyhow!("{R2_ACCOUNT_ID_ENV} or {R2_ACCOUNT_ID_ENV_LEGACY} must be set for R2 uploads")
        })?;
    let bucket = first_nonempty_env(&[R2_BUCKET_ENV, R2_BUCKET_ENV_LEGACY]).ok_or_else(|| {
        anyhow!("{R2_BUCKET_ENV} or {R2_BUCKET_ENV_LEGACY} must be set for R2 uploads")
    })?;
    let access_key_id = first_nonempty_env(&[R2_ACCESS_KEY_ID_ENV])
        .ok_or_else(|| anyhow!("{R2_ACCESS_KEY_ID_ENV} must be set for R2 uploads"))?;
    let secret_access_key = first_nonempty_env(&[R2_SECRET_ACCESS_KEY_ENV])
        .ok_or_else(|| anyhow!("{R2_SECRET_ACCESS_KEY_ENV} must be set for R2 uploads"))?;
    let endpoint_url = env::var(R2_UPLOAD_ENDPOINT_ENV)
        .ok()
        .map(|value| trim_url_base(&value))
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| format!("https://{account_id}.r2.cloudflarestorage.com"));
    Ok(R2Config {
        endpoint_url,
        bucket,
        access_key_id,
        secret_access_key,
    })
}

fn upload_file_to_r2(
    ctx: &TaskContext,
    config: &R2Config,
    local_path: &Path,
    public_url: &str,
) -> Result<()> {
    let object_key = url_path_key(public_url)?;
    let destination = format!("s3://{}/{}", config.bucket, object_key);
    let mut command = ctx.command("aws");
    command
        .env("AWS_ACCESS_KEY_ID", &config.access_key_id)
        .env("AWS_SECRET_ACCESS_KEY", &config.secret_access_key)
        .env("AWS_DEFAULT_REGION", "auto")
        .env("AWS_EC2_METADATA_DISABLED", "true")
        .arg("s3")
        .arg("cp")
        .arg(local_path)
        .arg(destination)
        .arg("--endpoint-url")
        .arg(&config.endpoint_url)
        .arg("--content-type")
        .arg(content_type_for_upload(local_path))
        .arg("--only-show-errors");
    run_checked(&mut command)
}

fn upload_catalog_v3_artifact_urls_from_dir(
    ctx: &TaskContext,
    config: &R2Config,
    dir: &Path,
    artifact_url: &str,
    signature_url: &str,
) -> Result<bool> {
    let artifact_name = url_file_name(artifact_url)?;
    let artifact_path = dir.join(&artifact_name);
    if !artifact_path.is_file() {
        return Ok(false);
    }
    let signature_name = url_file_name(signature_url)?;
    let signature_path = dir.join(&signature_name);
    if !signature_path.is_file() {
        bail!("missing signature bundle {}", signature_path.display());
    }
    upload_file_to_r2(ctx, config, &artifact_path, artifact_url)?;
    upload_file_to_r2(ctx, config, &signature_path, signature_url)?;
    Ok(true)
}

fn upload_catalog_v3_plugin_artifact_from_dir(
    ctx: &TaskContext,
    config: &R2Config,
    dir: &Path,
    artifact: &CatalogV3PluginArtifact,
) -> Result<bool> {
    upload_catalog_v3_artifact_urls_from_dir(
        ctx,
        config,
        dir,
        &artifact.url,
        &artifact.signature_url,
    )
}

fn release_artifacts_are_present(dir: &Path, release: &CatalogV3Release) -> Result<bool> {
    for artifact in &release.artifacts {
        let artifact_name = url_file_name(&artifact.url)?;
        if !dir.join(artifact_name).is_file() {
            return Ok(false);
        }
        let signature_name = url_file_name(&artifact.signature_url)?;
        if !dir.join(signature_name).is_file() {
            return Ok(false);
        }
    }
    Ok(true)
}

fn run_official_upload_r2(ctx: &TaskContext, dir: &Path) -> Result<()> {
    step(format!(
        "Uploading official plugin v3 assets to R2 from {}",
        dir.display()
    ));
    let config = r2_config_from_env()?;
    let snippet = read_prepared_catalog_v3_snippet(dir)?;
    let mut uploaded = 0usize;
    let mut matched_releases = 0usize;
    for release in &snippet.releases {
        if !release_artifacts_are_present(dir, release)? {
            continue;
        }
        matched_releases += 1;
        for artifact in &release.artifacts {
            if upload_catalog_v3_plugin_artifact_from_dir(ctx, &config, dir, artifact)? {
                uploaded += 1;
            }
        }
    }
    if matched_releases == 0 {
        bail!(
            "no prepared catalog-v3 release artifacts in {} matched snippet {}",
            dir.display(),
            snippet.id
        );
    }
    ok(format!("uploaded {uploaded} plugin artifact(s) to R2"));
    Ok(())
}

fn prepared_rule_pack_artifacts_for_upload(
    dir: &Path,
    catalog: &CatalogV3,
) -> Result<Vec<CatalogV3Artifact>> {
    let manifest_path = dir.join(PREPARED_RULE_PACK_ARTIFACTS);
    let artifacts: Vec<CatalogV3Artifact> =
        serde_json::from_slice(&fs::read(&manifest_path).with_context(|| {
            format!(
                "missing prepared rule-pack asset manifest {}",
                manifest_path.display()
            )
        })?)?;
    let catalog_artifacts = catalog
        .rule_packs
        .iter()
        .flat_map(|pack| &pack.releases)
        .flat_map(|release| &release.artifacts)
        .map(serde_json::to_value)
        .collect::<Result<Vec<_>, _>>()?;
    let mut seen = BTreeSet::new();
    for artifact in &artifacts {
        if !seen.insert(&artifact.url) {
            bail!("duplicate prepared rule-pack artifact {}", artifact.url);
        }
        if !catalog_artifacts.contains(&serde_json::to_value(artifact)?) {
            bail!(
                "prepared rule-pack artifact is absent from catalog: {}",
                artifact.url
            );
        }
        for url in [&artifact.url, &artifact.signature_url] {
            let path = dir.join(url_file_name(url)?);
            if !path.is_file() {
                bail!("missing prepared rule-pack asset {}", path.display());
            }
        }
        let path = dir.join(url_file_name(&artifact.url)?);
        let actual = file_digests(&path)?;
        if artifact.digests.is_empty()
            || artifact
                .digests
                .iter()
                .any(|digest| !actual.contains(digest))
        {
            bail!(
                "prepared rule-pack artifact digest mismatch: {}",
                path.display()
            );
        }
    }
    Ok(artifacts)
}

fn run_catalog_publish_v3_generation(
    ctx: &TaskContext,
    args: CatalogPublishV3GenerationArgs,
) -> Result<()> {
    step(format!(
        "Publishing catalog-v3 generation from {}",
        args.dist.display()
    ));
    let plan = catalog_publish::plan_generation(ctx, &args.dist)?;
    let target_commit = run_capture(
        ctx.command_in("git", &ctx.repo_root)
            .args(["rev-parse", "HEAD"]),
    )?
    .trim()
    .to_string();
    let r2 = catalog_publish::AwsR2Store {
        ctx,
        config: r2_config_from_env()?,
    };
    let releases = catalog_publish::GhReleaseStore {
        ctx,
        repo: OFFICIAL_GITHUB_REPO.to_string(),
    };
    let verifier = catalog_publish::CosignReleaseVerifier {
        ctx,
        repo: OFFICIAL_GITHUB_REPO.to_string(),
    };
    let report = catalog_publish::publish_generation(
        &plan,
        &r2,
        &releases,
        &verifier,
        &catalog_publish::PublishOptions {
            expected_merge_base: args.expected_merge_base,
            target_commit,
        },
    )?;
    ok(format!(
        "published generation {}: R2 {} uploaded / {} already present, GitHub {} uploaded / {} \
         already present",
        plan.generation,
        report.r2_uploaded.len(),
        report.r2_skipped.len(),
        report.github_uploaded.len(),
        report.github_skipped.len()
    ));
    Ok(())
}

fn run_community_scaffold(_ctx: &TaskContext, plugin_id: &str, output_dir: &Path) -> Result<()> {
    step(format!(
        "Scaffolding community plugin catalog for {plugin_id}"
    ));
    fs::create_dir_all(output_dir.join(".github/workflows"))?;
    fs::write(
        output_dir.join("catalog-v2.json"),
        serde_json::to_string_pretty(&ChildCatalogV2 {
            schema_version: CHILD_CATALOG_V2_SCHEMA.to_string(),
            id: plugin_id.to_string(),
            name: plugin_id.to_string(),
            description: "TODO: describe this plugin".to_string(),
            plugin_type: "indexer".to_string(),
            provider_type: plugin_id.to_string(),
            publisher: "TODO".to_string(),
            support_tier: "unverified".to_string(),
            docs_url: "https://github.com/OWNER/REPO".to_string(),
            source_repo: "https://github.com/OWNER/REPO".to_string(),
            releases: vec![ChildCatalogReleaseV2 {
                version: "0.1.0".to_string(),
                sdk_constraint: format!("^{SDK_VERSION}"),
                artifact_manifest_url:
                    "https://github.com/OWNER/REPO/releases/download/v0.1.0/plugin.manifest.json"
                        .to_string(),
            }],
        })? + "\n",
    )?;
    fs::write(
        output_dir.join(CATALOG_V3_SNIPPET_JSON),
        serde_json::to_string_pretty(&CatalogV3PluginEntry {
            id: plugin_id.to_string(),
            name: plugin_id.to_string(),
            description: "TODO: describe this plugin".to_string(),
            plugin_type: "indexer".to_string(),
            provider_type: plugin_id.to_string(),
            publisher: "TODO".to_string(),
            support_tier: "unverified".to_string(),
            status: PluginCatalogStatus::Active,
            docs_url: "https://github.com/OWNER/REPO".to_string(),
            source_repo: "https://github.com/OWNER/REPO".to_string(),
            required_signer: RequiredSignerV2 {
                github_repository: "OWNER/REPO".to_string(),
                github_workflow: Some(".github/workflows/release-plugin.yml".to_string()),
            },
            releases: vec![CatalogV3Release {
                version: "0.1.0".to_string(),
                sdk_constraint: format!("^{SDK_VERSION}"),
                min_scryer_version: None,
                max_scryer_version: None,
                artifacts: vec![CatalogV3PluginArtifact {
                    runtime: COMPONENT_WASM_TARGET.to_string(),
                    required_features: Vec::new(),
                    wasm_digests: vec![
                        "blake3:REPLACE_ME".to_string(),
                        "shake256:REPLACE_ME".to_string(),
                    ],
                    bytes: 1,
                    url: "https://github.com/OWNER/REPO/releases/download/v0.1.0/plugin.wasm.zst"
                        .to_string(),
                    mirror_urls: Vec::new(),
                    signature_url:
                        "https://github.com/OWNER/REPO/releases/download/v0.1.0/plugin.wasm.zst.bundle.zst"
                            .to_string(),
                    signature_mirror_urls: Vec::new(),
                    digests: vec![
                        "blake3:REPLACE_ME".to_string(),
                        "shake256:REPLACE_ME".to_string(),
                    ],
                }],
            }],
        })? + "\n",
    )?;
    fs::write(
        output_dir.join(".github/workflows/release-plugin.yml"),
        "name: release-plugin\non:\n  push:\n    tags: ['v*']\npermissions:\n  contents: write\n  id-token: write\njobs:\n  build-sign-release:\n    runs-on: ubuntu-latest\n    steps:\n      - uses: actions/checkout@v4\n      - uses: sigstore/cosign-installer@v4.1.1\n        with:\n          cosign-release: v3.0.2\n      - run: echo 'Install wasm32-wasip2 and wasm-tools, build the component, then run wasm-tools strip and wasm-tools validate before packaging.'\n",
    )?;
    ok(format!("scaffolded {}", output_dir.display()));
    Ok(())
}

fn run_community_approve(_ctx: &TaskContext, github_repo: &str) -> Result<()> {
    bail!(
        "community approve is intentionally manual for now; add {github_repo} to catalog source and run community verify"
    )
}

fn parse_github_repo(value: &str) -> Result<String> {
    let trimmed = value.trim().trim_end_matches('/');
    let repo = trimmed
        .strip_prefix("https://github.com/")
        .or_else(|| trimmed.strip_prefix("http://github.com/"))
        .or_else(|| trimmed.strip_prefix("git@github.com:"))
        .unwrap_or(trimmed)
        .trim_end_matches(".git");
    let parts = repo.split('/').collect::<Vec<_>>();
    if parts.len() != 2 || parts.iter().any(|part| part.trim().is_empty()) {
        bail!("community repo must be owner/repo or a GitHub URL");
    }
    Ok(format!("{}/{}", parts[0], parts[1]))
}

fn required_toml_string<'a>(
    table: &'a toml_edit::Table,
    field: &str,
    label: &str,
) -> Result<&'a str> {
    table
        .get(field)
        .and_then(|value| value.as_str())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| anyhow!("{label}.{field} is required"))
}

fn load_community_catalog_v3_sources(ctx: &TaskContext) -> Result<Vec<CatalogV3CommunitySource>> {
    let path = ctx.path(COMMUNITY_CATALOG_V3_MANIFEST);
    if !path.is_file() {
        return Ok(Vec::new());
    }

    let document = fs::read_to_string(&path)?
        .parse::<DocumentMut>()
        .with_context(|| format!("failed to parse {}", path.display()))?;
    let Some(plugins) = document.get("plugins") else {
        return Ok(Vec::new());
    };
    if let Some(empty_array) = plugins.as_array()
        && empty_array.is_empty()
    {
        return Ok(Vec::new());
    }
    let plugins = plugins.as_array_of_tables().ok_or_else(|| {
        anyhow!(
            "{} must define plugins as [[plugins]] entries or an empty plugins = [] array",
            path.display()
        )
    })?;

    let mut sources = Vec::new();
    let mut ids = BTreeSet::new();
    for (index, plugin) in plugins.iter().enumerate() {
        let label = format!("plugins[{index}]");
        let id = required_toml_string(plugin, "id", &label)?.to_string();
        let github_repository =
            parse_github_repo(required_toml_string(plugin, "github_repository", &label)?)
                .with_context(|| format!("{label}.github_repository is invalid"))?;
        let support_tier = required_toml_string(plugin, "support_tier", &label)?.to_string();
        if support_tier != "verified_community" {
            bail!("{label}.support_tier must be verified_community");
        }
        if !ids.insert(id.clone()) {
            bail!("duplicate community catalog-v3 plugin id {id}");
        }
        sources.push(CatalogV3CommunitySource {
            id,
            github_repository,
            support_tier,
        });
    }

    Ok(sources)
}

fn regex_escape_literal(value: &str) -> String {
    value
        .chars()
        .flat_map(|ch| match ch {
            '\\' | '.' | '+' | '*' | '?' | '^' | '$' | '(' | ')' | '[' | ']' | '{' | '}' | '|'
            | '/' => vec!['\\', ch],
            _ => vec![ch],
        })
        .collect()
}

fn release_asset_url_parts(url: &str, expected_repo: &str) -> Result<(String, String)> {
    let prefix = format!("https://github.com/{expected_repo}/releases/download/");
    let rest = url
        .strip_prefix(&prefix)
        .ok_or_else(|| anyhow!("release asset URL must stay inside {expected_repo}: {url}"))?;
    let (tag, asset) = rest
        .split_once('/')
        .ok_or_else(|| anyhow!("release asset URL is missing an asset name: {url}"))?;
    if asset.contains('/') || asset.is_empty() {
        bail!("release asset URL has invalid asset name: {url}");
    }
    Ok((
        tag.replace("%2F", "/").replace("%2f", "/"),
        asset.to_string(),
    ))
}

fn github_release_download(
    ctx: &TaskContext,
    repo: &str,
    tag: &str,
    asset: &str,
    dir: &Path,
) -> Result<PathBuf> {
    fs::create_dir_all(dir)?;
    run_checked(
        ctx.command("gh")
            .arg("release")
            .arg("download")
            .arg(tag)
            .arg("--repo")
            .arg(repo)
            .arg("--pattern")
            .arg(asset)
            .arg("--dir")
            .arg(dir)
            .arg("--clobber"),
    )?;
    let path = dir.join(asset);
    if !path.is_file() {
        bail!("gh did not download expected asset {}", path.display());
    }
    Ok(path)
}

fn github_release_download_if_exists(
    ctx: &TaskContext,
    repo: &str,
    tag: &str,
    asset: &str,
    dir: &Path,
) -> Result<Option<PathBuf>> {
    fs::create_dir_all(dir)?;
    let status = run_status(
        ctx.command("gh")
            .arg("release")
            .arg("download")
            .arg(tag)
            .arg("--repo")
            .arg(repo)
            .arg("--pattern")
            .arg(asset)
            .arg("--dir")
            .arg(dir)
            .arg("--clobber"),
    )?;
    let path = dir.join(asset);
    if status.success() && path.is_file() {
        Ok(Some(path))
    } else {
        Ok(None)
    }
}

fn cosign_verify_blob_with_identity_pattern(
    ctx: &TaskContext,
    blob: &Path,
    bundle: &Path,
    identity_pattern: &str,
) -> Result<()> {
    let temp_bundle = if matches!(
        bundle.extension().and_then(OsStr::to_str),
        Some("zst" | "br")
    ) {
        let temp_bundle = tempfile::NamedTempFile::new()?;
        let bundle_bytes = read_catalog_bytes(ctx, bundle)?;
        fs::write(temp_bundle.path(), bundle_bytes)?;
        Some(temp_bundle)
    } else {
        None
    };
    let bundle_path = temp_bundle.as_ref().map_or(bundle, |temp| temp.path());
    run_checked(
        ctx.command("cosign")
            .arg("verify-blob")
            .arg("--bundle")
            .arg(bundle_path)
            .arg("--certificate-identity-regexp")
            .arg(identity_pattern)
            .arg("--certificate-oidc-issuer")
            .arg("https://token.actions.githubusercontent.com")
            .arg(blob),
    )
    .with_context(|| {
        format!(
            "failed to run cosign verify-blob for {} (ensure cosign is installed and on PATH)",
            blob.display()
        )
    })
}

fn cosign_verify_blob(ctx: &TaskContext, repo: &str, blob: &Path, bundle: &Path) -> Result<()> {
    let identity_pattern = format!(
        "^https://github\\.com/{}/\\.github/workflows/.*@refs/(tags|heads)/.*$",
        regex_escape_literal(repo)
    );
    cosign_verify_blob_with_identity_pattern(ctx, blob, bundle, &identity_pattern)
}

#[allow(dead_code)]
fn cosign_verify_official_blob(ctx: &TaskContext, blob: &Path, bundle: &Path) -> Result<()> {
    let identity_pattern = format!(
        "^https://github\\.com/{}/{}@refs/(tags|heads)/.*$",
        regex_escape_literal(OFFICIAL_GITHUB_REPO),
        regex_escape_literal(&official_release_workflow()),
    );
    cosign_verify_blob_with_identity_pattern(ctx, blob, bundle, &identity_pattern)
}

fn require_blake3_file(label: &str, expected: &str, path: &Path) -> Result<()> {
    let actual = blake3_file(path)?;
    if !actual.eq_ignore_ascii_case(expected) {
        bail!("{label} digest mismatch: expected {expected}, got {actual}");
    }
    Ok(())
}

fn validate_community_child_catalog(catalog: &ChildCatalogV2, repo: &str) -> Result<()> {
    if catalog.schema_version != CHILD_CATALOG_V2_SCHEMA {
        bail!(
            "unsupported child catalog schema {}",
            catalog.schema_version
        );
    }
    for (label, value) in [
        ("id", &catalog.id),
        ("name", &catalog.name),
        ("plugin_type", &catalog.plugin_type),
        ("provider_type", &catalog.provider_type),
        ("publisher", &catalog.publisher),
        ("docs_url", &catalog.docs_url),
        ("source_repo", &catalog.source_repo),
    ] {
        if value.trim().is_empty() {
            bail!("child catalog field {label} is required");
        }
    }
    if catalog.support_tier != "verified_community" && catalog.support_tier != "unverified" {
        bail!(
            "community child catalog cannot self-declare support tier {}",
            catalog.support_tier
        );
    }
    if !catalog.source_repo.contains(repo) {
        bail!(
            "child catalog source_repo must reference {repo}: {}",
            catalog.source_repo
        );
    }

    let mut versions = std::collections::HashSet::new();
    for release in &catalog.releases {
        Version::parse(&release.version)
            .with_context(|| format!("invalid release version {}", release.version))?;
        semver::VersionReq::parse(&release.sdk_constraint)
            .with_context(|| format!("invalid SDK constraint {}", release.sdk_constraint))?;
        if !versions.insert(release.version.clone()) {
            bail!("duplicate child release version {}", release.version);
        }
        release_asset_url_parts(&release.artifact_manifest_url, repo)?;
    }
    Ok(())
}

fn latest_child_catalog_release(catalog: &ChildCatalogV2) -> Result<&ChildCatalogReleaseV2> {
    catalog
        .releases
        .iter()
        .max_by(|left, right| {
            Version::parse(&left.version)
                .ok()
                .cmp(&Version::parse(&right.version).ok())
        })
        .ok_or_else(|| anyhow!("{} child catalog has no releases", catalog.id))
}

fn validate_release_manifest(
    manifest: &PluginManifestV2,
    child: &ChildCatalogV2,
    release: &ChildCatalogReleaseV2,
) -> Result<()> {
    if manifest.schema_version != PLUGIN_MANIFEST_SCHEMA {
        bail!(
            "unsupported plugin manifest schema {}",
            manifest.schema_version
        );
    }
    if manifest.id != child.id
        || manifest.plugin_type != child.plugin_type
        || manifest.provider_type != child.provider_type
        || manifest.version != release.version
        || manifest.publisher != child.publisher
    {
        bail!("plugin manifest identity does not match child catalog release");
    }
    if manifest.artifact != "plugin.wasm.zst" {
        bail!("plugin manifest artifact must be plugin.wasm.zst");
    }
    if manifest.compression != "zstd" {
        bail!("plugin manifest compression must be zstd");
    }
    if manifest.signature != "plugin.wasm.zst.bundle" {
        bail!("plugin manifest signature must be plugin.wasm.zst.bundle");
    }
    for (label, digest) in [
        ("wasm_digest", &manifest.wasm_digest),
        ("artifact_digest", &manifest.artifact_digest),
    ] {
        let Some(hex) = digest.strip_prefix("blake3:") else {
            bail!("{label} must be a blake3:<hex> digest");
        };
        if hex.len() != 64 || !hex.chars().all(|ch| ch.is_ascii_hexdigit()) {
            bail!("{label} must contain a 64-character hex BLAKE3 digest");
        }
    }
    Ok(())
}

fn catalog_v3_url_uses_v3_lane(url: &str) -> bool {
    let trimmed = url.trim();
    trimmed.contains("/plugins-v3/") || trimmed.contains("/download/plugins-v3%2F")
}

fn validate_catalog_v3_plugin_entry(plugin: &CatalogV3PluginEntry) -> Result<()> {
    for (label, value) in [
        ("id", &plugin.id),
        ("name", &plugin.name),
        ("plugin_type", &plugin.plugin_type),
        ("provider_type", &plugin.provider_type),
        ("publisher", &plugin.publisher),
        ("support_tier", &plugin.support_tier),
        ("docs_url", &plugin.docs_url),
        ("source_repo", &plugin.source_repo),
    ] {
        if value.trim().is_empty() {
            bail!("catalog-v3 plugin field {label} is required");
        }
    }
    if plugin.releases.is_empty() {
        bail!(
            "{}: catalog-v3 plugin must include at least one release",
            plugin.id
        );
    }
    if plugin.required_signer.github_repository.trim().is_empty() {
        bail!(
            "{}: catalog-v3 plugin required_signer.github_repository is required",
            plugin.id
        );
    }

    let mut versions = BTreeSet::new();
    for release in &plugin.releases {
        Version::parse(&release.version).with_context(|| {
            format!("{}: invalid release version {}", plugin.id, release.version)
        })?;
        semver::VersionReq::parse(&release.sdk_constraint).with_context(|| {
            format!(
                "{} {}: invalid SDK constraint {}",
                plugin.id, release.version, release.sdk_constraint
            )
        })?;
        let min_scryer_version = release
            .min_scryer_version
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(Version::parse)
            .transpose()
            .with_context(|| {
                format!(
                    "{} {}: invalid min_scryer_version",
                    plugin.id, release.version
                )
            })?;
        let max_scryer_version = release
            .max_scryer_version
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(Version::parse)
            .transpose()
            .with_context(|| {
                format!(
                    "{} {}: invalid max_scryer_version",
                    plugin.id, release.version
                )
            })?;
        if min_scryer_version
            .zip(max_scryer_version)
            .is_some_and(|(min, max)| min > max)
        {
            bail!(
                "{} {}: min_scryer_version must not exceed max_scryer_version",
                plugin.id,
                release.version
            );
        }
        if !versions.insert(release.version.clone()) {
            bail!(
                "{}: duplicate catalog-v3 release {}",
                plugin.id,
                release.version
            );
        }
        if release.artifacts.is_empty() {
            bail!(
                "{} {}: at least one artifact is required",
                plugin.id,
                release.version
            );
        }
        let mut artifact_variants = BTreeSet::new();
        for artifact in &release.artifacts {
            if !CATALOG_ARTIFACT_RUNTIMES.contains(&artifact.runtime.trim()) {
                bail!(
                    "{} {}: artifact runtime must be one of {}",
                    plugin.id,
                    release.version,
                    CATALOG_ARTIFACT_RUNTIMES.join(", ")
                );
            }
            let normalized_required_features_set =
                WasmFeatureSet::new(artifact.required_features.clone());
            normalized_required_features_set.validate()?;
            let normalized_required_features = normalized_required_features_set.required_features;
            if normalized_required_features != artifact.required_features {
                bail!(
                    "{} {}: artifact required_features must be sorted and deduplicated",
                    plugin.id,
                    release.version
                );
            }
            if artifact.url.trim().is_empty() {
                bail!(
                    "{} {}: artifact url is required",
                    plugin.id,
                    release.version
                );
            }
            if artifact.signature_url.trim().is_empty() {
                bail!(
                    "{} {}: artifact signature_url is required",
                    plugin.id,
                    release.version
                );
            }
            for (label, url) in [
                ("artifact url", &artifact.url),
                ("artifact signature_url", &artifact.signature_url),
            ] {
                if !catalog_v3_url_uses_v3_lane(url) {
                    bail!(
                        "{} {}: catalog-v3 {label} must use the plugins-v3 lane: {}",
                        plugin.id,
                        release.version,
                        url
                    );
                }
            }
            if artifact.digests.is_empty() {
                bail!(
                    "{} {}: artifact digests are required",
                    plugin.id,
                    release.version
                );
            }
            if artifact.wasm_digests.is_empty() {
                bail!(
                    "{} {}: artifact wasm_digests are required",
                    plugin.id,
                    release.version
                );
            }
            for mirror_url in &artifact.mirror_urls {
                if mirror_url.trim().is_empty() {
                    bail!(
                        "{} {}: artifact mirror_urls must not contain empty entries",
                        plugin.id,
                        release.version
                    );
                }
                if !catalog_v3_url_uses_v3_lane(mirror_url) {
                    bail!(
                        "{} {}: catalog-v3 artifact mirror_url must use the plugins-v3 lane: {}",
                        plugin.id,
                        release.version,
                        mirror_url
                    );
                }
            }
            for mirror_url in &artifact.signature_mirror_urls {
                if mirror_url.trim().is_empty() {
                    bail!(
                        "{} {}: artifact signature_mirror_urls must not contain empty entries",
                        plugin.id,
                        release.version
                    );
                }
                if !catalog_v3_url_uses_v3_lane(mirror_url) {
                    bail!(
                        "{} {}: catalog-v3 artifact signature_mirror_url must use the plugins-v3 lane: {}",
                        plugin.id,
                        release.version,
                        mirror_url
                    );
                }
            }
            for digest in &artifact.digests {
                validate_digest_string("artifact digests", digest)?;
            }
            for digest in &artifact.wasm_digests {
                validate_digest_string("artifact wasm_digests", digest)?;
            }
            if artifact.bytes == 0 {
                bail!(
                    "{} {}: artifact bytes must be greater than zero",
                    plugin.id,
                    release.version
                );
            }
            let artifact_name = url_file_name(&artifact.url)?;
            if !(artifact_name.ends_with(".wasm.zst") || artifact_name.ends_with(".wasm.br")) {
                bail!(
                    "{} {}: plugin artifact {} must end with .wasm.zst or .wasm.br",
                    plugin.id,
                    release.version,
                    artifact_name
                );
            }
            let encoding = if artifact_name.ends_with(".wasm.zst") {
                "zst"
            } else {
                "br"
            };
            if !artifact_variants.insert((
                artifact.runtime.clone(),
                artifact.required_features.clone(),
                encoding.to_string(),
            )) {
                bail!(
                    "{} {}: duplicate artifact variant for runtime {}, required_features {:?}, encoding {}",
                    plugin.id,
                    release.version,
                    artifact.runtime,
                    artifact.required_features,
                    encoding
                );
            }
        }
    }
    Ok(())
}

fn validate_catalog_v3_release_artifact(
    artifact: &CatalogV3PluginArtifact,
    artifact_path: &Path,
    wasm_path: &Path,
) -> Result<()> {
    let actual_artifact_digests = file_digests(artifact_path)?;
    if artifact.digests != actual_artifact_digests {
        bail!(
            "{}: artifact digests do not match downloaded asset",
            artifact.url
        );
    }

    let actual_wasm_digests = file_digests(wasm_path)?;
    if artifact.wasm_digests != actual_wasm_digests {
        bail!(
            "{}: wasm_digests do not match decompressed artifact payload",
            artifact.url
        );
    }
    let actual_bytes = fs::metadata(wasm_path)
        .with_context(|| format!("failed to stat {}", wasm_path.display()))?
        .len();
    if actual_bytes != artifact.bytes {
        bail!(
            "{}: bytes does not match decompressed artifact payload",
            artifact.url
        );
    }

    Ok(())
}

fn snippet_artifacts_are_missing(
    artifacts: &[CatalogV3PluginArtifact],
    dir: &Path,
) -> Result<bool> {
    for artifact in artifacts {
        let artifact_name = url_file_name(&artifact.url)?;
        if !dir.join(artifact_name).is_file() {
            return Ok(true);
        }
    }
    Ok(false)
}

fn validate_catalog_v3(catalog: &CatalogV3) -> Result<()> {
    if catalog.schema_version != CATALOG_V3_SCHEMA {
        bail!(
            "unsupported central catalog-v3 schema {}",
            catalog.schema_version
        );
    }

    let mut plugin_ids = BTreeSet::new();
    for plugin in &catalog.plugins {
        if !plugin_ids.insert(plugin.id.clone()) {
            bail!("duplicate official plugin id {}", plugin.id);
        }
        if plugin.publisher != "scryer" {
            bail!("{}: publisher must be scryer", plugin.id);
        }
        if plugin.support_tier != "official" {
            bail!("{}: support_tier must be official", plugin.id);
        }
        if plugin.required_signer.github_repository != OFFICIAL_GITHUB_REPO {
            bail!(
                "{}: required_signer.github_repository must be {}",
                plugin.id,
                OFFICIAL_GITHUB_REPO
            );
        }
        validate_catalog_v3_plugin_entry(plugin)?;
    }

    let mut community_source_ids = BTreeSet::new();
    for source in &catalog.community_sources {
        for (label, value) in [
            ("id", &source.id),
            ("github_repository", &source.github_repository),
            ("support_tier", &source.support_tier),
        ] {
            if value.trim().is_empty() {
                bail!("catalog-v3 community source field {label} is required");
            }
        }
        if !community_source_ids.insert(source.id.clone()) {
            bail!("duplicate community catalog-v3 plugin id {}", source.id);
        }
        parse_github_repo(&source.github_repository).with_context(|| {
            format!(
                "community catalog-v3 source '{}' has invalid github_repository",
                source.id
            )
        })?;
        if source.support_tier != "verified_community" {
            bail!(
                "{}: community catalog-v3 support_tier must be verified_community",
                source.id
            );
        }
    }

    let mut rule_pack_ids = BTreeSet::new();
    for rule_pack in &catalog.rule_packs {
        if !rule_pack_ids.insert(rule_pack.id.clone()) {
            bail!("duplicate rule pack id {}", rule_pack.id);
        }
        for (label, value) in [
            ("id", &rule_pack.id),
            ("name", &rule_pack.name),
            ("description", &rule_pack.description),
            ("author", &rule_pack.author),
        ] {
            if value.trim().is_empty() {
                bail!("catalog-v3 rule pack field {label} is required");
            }
        }
        if rule_pack.releases.is_empty() {
            bail!(
                "{}: catalog-v3 rule pack must include at least one release",
                rule_pack.id
            );
        }
        let mut release_versions = BTreeSet::new();
        for release in &rule_pack.releases {
            Version::parse(&release.version).with_context(|| {
                format!(
                    "{}: invalid rule pack release version {}",
                    rule_pack.id, release.version
                )
            })?;
            if !release_versions.insert(release.version.clone()) {
                bail!(
                    "{}: duplicate rule pack release {}",
                    rule_pack.id,
                    release.version
                );
            }
            if let Some(min_scryer_version) = release.min_scryer_version.as_deref() {
                Version::parse(min_scryer_version).with_context(|| {
                    format!(
                        "{} {}: invalid min_scryer_version {}",
                        rule_pack.id, release.version, min_scryer_version
                    )
                })?;
            }
            if release.rule_pack_digests.is_empty() {
                bail!(
                    "{} {}: rule_pack_digests are required",
                    rule_pack.id,
                    release.version
                );
            }
            for digest in &release.rule_pack_digests {
                validate_digest_string("rule_pack_digests", digest)?;
            }
            if release.rule_pack_bytes == Some(0) {
                bail!(
                    "{} {}: rule_pack_bytes must be greater than zero when present",
                    rule_pack.id,
                    release.version
                );
            }
            if release.artifacts.is_empty() {
                bail!(
                    "{} {}: rule pack artifacts are required",
                    rule_pack.id,
                    release.version
                );
            }
            for artifact in &release.artifacts {
                let artifact_name = url_file_name(&artifact.url)?;
                if !(artifact_name.ends_with(".min.json.zst")
                    || artifact_name.ends_with(".min.json.br"))
                {
                    bail!(
                        "{} {}: rule pack artifact {} must end with .min.json.zst or .min.json.br",
                        rule_pack.id,
                        release.version,
                        artifact_name
                    );
                }
                if artifact.signature_url.trim().is_empty() {
                    bail!(
                        "{} {}: rule pack artifact signature_url is required",
                        rule_pack.id,
                        release.version
                    );
                }
                if artifact.digests.is_empty() {
                    bail!(
                        "{} {}: rule pack artifact digests are required",
                        rule_pack.id,
                        release.version
                    );
                }
            }
        }
    }

    Ok(())
}

#[allow(dead_code)]
fn validate_official_catalog(catalog: &CatalogV2) -> Result<()> {
    if catalog.schema_version != CATALOG_V2_SCHEMA {
        bail!(
            "unsupported central catalog schema {}",
            catalog.schema_version
        );
    }

    let mut plugin_ids = BTreeSet::new();
    for plugin in &catalog.plugins {
        for (label, value) in [
            ("id", &plugin.id),
            ("name", &plugin.name),
            ("plugin_type", &plugin.plugin_type),
            ("provider_type", &plugin.provider_type),
            ("publisher", &plugin.publisher),
            ("docs_url", &plugin.docs_url),
            ("source_repo", &plugin.source_repo),
            ("child_catalog_url", &plugin.child_catalog_url),
        ] {
            if value.trim().is_empty() {
                bail!("catalog-v2 plugin field {label} is required");
            }
        }
        if !plugin_ids.insert(plugin.id.clone()) {
            bail!("duplicate official plugin id {}", plugin.id);
        }
        if plugin.publisher != "scryer" {
            bail!("{}: publisher must be scryer", plugin.id);
        }
        if plugin.support_tier != "official" {
            bail!("{}: support_tier must be official", plugin.id);
        }
        if plugin.required_signer.github_repository != OFFICIAL_GITHUB_REPO {
            bail!(
                "{}: required_signer.github_repository must be {}",
                plugin.id,
                OFFICIAL_GITHUB_REPO
            );
        }
        let expected_workflow = official_release_workflow();
        let default_workflow = DEFAULT_OFFICIAL_RELEASE_WORKFLOW;
        let signer_workflow = plugin.required_signer.github_workflow.as_deref();
        if signer_workflow != Some(expected_workflow.as_str())
            && signer_workflow != Some(default_workflow)
        {
            bail!(
                "{}: required_signer.github_workflow must be {}",
                plugin.id,
                expected_workflow
            );
        }

        let (_, asset) = release_asset_url_parts(&plugin.child_catalog_url, OFFICIAL_GITHUB_REPO)?;
        if asset != CATALOG_MINIFIED_ZST {
            bail!(
                "{}: child_catalog_url must point at {}",
                plugin.id,
                CATALOG_MINIFIED_ZST
            );
        }
    }

    let mut rule_pack_ids = BTreeSet::new();
    for rule_pack in &catalog.rule_packs {
        for (label, value) in [
            ("id", &rule_pack.id),
            ("name", &rule_pack.name),
            ("author", &rule_pack.author),
            ("version", &rule_pack.version),
            ("url", &rule_pack.url),
        ] {
            if value.trim().is_empty() {
                bail!("catalog-v2 rule pack field {label} is required");
            }
        }
        if !rule_pack_ids.insert(rule_pack.id.clone()) {
            bail!("duplicate official rule pack id {}", rule_pack.id);
        }
        Version::parse(rule_pack.version.trim()).with_context(|| {
            format!(
                "{}: invalid rule pack version {}",
                rule_pack.id, rule_pack.version
            )
        })?;
        if let Some(min_scryer_version) = rule_pack.min_scryer_version.as_deref() {
            Version::parse(min_scryer_version.trim()).with_context(|| {
                format!(
                    "{}: invalid min_scryer_version {}",
                    rule_pack.id, min_scryer_version
                )
            })?;
        }
        let (tag, asset) = release_asset_url_parts(&rule_pack.url, OFFICIAL_GITHUB_REPO)?;
        if tag != CENTRAL_CATALOG_RELEASE_TAG {
            bail!(
                "{}: rule pack asset must be published on {}",
                rule_pack.id,
                CENTRAL_CATALOG_RELEASE_TAG
            );
        }
        if asset.trim().is_empty() {
            bail!(
                "{}: rule pack asset URL must include a filename",
                rule_pack.id
            );
        }
    }

    Ok(())
}

#[allow(dead_code)]
fn validate_official_child_catalog(
    catalog: &ChildCatalogV2,
    central_entry: &CatalogV2Entry,
) -> Result<()> {
    if catalog.schema_version != CHILD_CATALOG_V2_SCHEMA {
        bail!(
            "{}: unsupported child catalog schema {}",
            catalog.id,
            catalog.schema_version
        );
    }
    for (label, child_value, central_value) in [
        ("id", &catalog.id, &central_entry.id),
        ("name", &catalog.name, &central_entry.name),
        (
            "description",
            &catalog.description,
            &central_entry.description,
        ),
        (
            "plugin_type",
            &catalog.plugin_type,
            &central_entry.plugin_type,
        ),
        (
            "provider_type",
            &catalog.provider_type,
            &central_entry.provider_type,
        ),
        ("publisher", &catalog.publisher, &central_entry.publisher),
        (
            "support_tier",
            &catalog.support_tier,
            &central_entry.support_tier,
        ),
        ("docs_url", &catalog.docs_url, &central_entry.docs_url),
        (
            "source_repo",
            &catalog.source_repo,
            &central_entry.source_repo,
        ),
    ] {
        if child_value != central_value {
            bail!(
                "{}: child catalog {label}={} does not match central catalog {label}={}",
                catalog.id,
                child_value,
                central_value
            );
        }
    }

    let mut versions = BTreeSet::new();
    for release in &catalog.releases {
        Version::parse(&release.version).with_context(|| {
            format!(
                "{}: invalid release version {}",
                catalog.id, release.version
            )
        })?;
        semver::VersionReq::parse(&release.sdk_constraint).with_context(|| {
            format!(
                "{} {}: invalid SDK constraint {}",
                catalog.id, release.version, release.sdk_constraint
            )
        })?;
        let supported = catalog_v2_supported_sdk_constraint(&release.sdk_constraint)?;
        if !supported {
            bail!(
                "{} {}: official child catalog release predates the catalog-v2 base SDK {}",
                catalog.id,
                release.version,
                CATALOG_V2_BASE_SDK_VERSION
            );
        }
        if !versions.insert(release.version.clone()) {
            bail!(
                "{}: duplicate child release version {}",
                catalog.id,
                release.version
            );
        }
        release_asset_url_parts(&release.artifact_manifest_url, OFFICIAL_GITHUB_REPO)?;
    }

    let latest_release = latest_child_catalog_release(catalog)?;
    let latest_supported =
        host_version_matches_constraint(SDK_VERSION, &latest_release.sdk_constraint)
            .map_err(anyhow::Error::msg)?;
    if !latest_supported {
        bail!(
            "{} {}: latest official child catalog release is not compatible with host SDK {}",
            catalog.id,
            latest_release.version,
            SDK_VERSION
        );
    }

    Ok(())
}

#[allow(dead_code)]
fn validate_official_release_descriptor(
    descriptor: &PluginDescriptor,
    child: &ChildCatalogV2,
    release: &ChildCatalogReleaseV2,
) -> Result<()> {
    validate_descriptor_contract(descriptor)?;
    let expected = [
        ("id", child.id.as_str(), descriptor.id.as_str()),
        (
            "version",
            release.version.as_str(),
            descriptor.version.as_str(),
        ),
        (
            "plugin_type",
            child.plugin_type.as_str(),
            descriptor.plugin_type(),
        ),
        (
            "provider_type",
            child.provider_type.as_str(),
            descriptor.provider_type(),
        ),
    ];
    for (field, expected_value, actual_value) in expected {
        if expected_value != actual_value {
            bail!(
                "{}: latest release descriptor {field}={} does not match published {field}={}",
                child.id,
                actual_value,
                expected_value
            );
        }
    }
    Ok(())
}

fn run_community_verify(ctx: &TaskContext, github_repo: &str) -> Result<()> {
    let repo = parse_github_repo(github_repo)?;
    step(format!("Verifying community repo {repo}"));

    let temp = tempfile::tempdir()?;
    let v3_dir = temp.path().join("catalog-v3");
    let v3_snippet = github_release_download_if_exists(
        ctx,
        &repo,
        "catalog/v3",
        CATALOG_V3_SNIPPET_JSON,
        &v3_dir,
    )?;
    if let Some(v3_snippet) = v3_snippet {
        let v3_bundle = github_release_download(
            ctx,
            &repo,
            "catalog/v3",
            &format!("{CATALOG_V3_SNIPPET_JSON}.bundle.zst"),
            &v3_dir,
        )?;
        cosign_verify_blob(ctx, &repo, &v3_snippet, &v3_bundle)?;
        let plugin = read_catalog_v3_snippet_from_path(&v3_snippet)?;
        validate_catalog_v3_plugin_entry(&plugin)?;
        if plugin.required_signer.github_repository != repo {
            bail!("catalog-v3 snippet required_signer.github_repository must reference {repo}");
        }
        if !plugin.source_repo.contains(&repo) {
            bail!(
                "catalog-v3 snippet source_repo must reference {repo}: {}",
                plugin.source_repo
            );
        }

        for release in &plugin.releases {
            let release_dir = temp.path().join(&plugin.id).join(&release.version);
            for (index, artifact) in release.artifacts.iter().enumerate() {
                let (artifact_tag, artifact_name) = release_asset_url_parts(&artifact.url, &repo)?;
                let (_, signature_name) = release_asset_url_parts(&artifact.signature_url, &repo)?;
                let artifact_path = github_release_download(
                    ctx,
                    &repo,
                    &artifact_tag,
                    &artifact_name,
                    &release_dir,
                )?;
                let signature_path = github_release_download(
                    ctx,
                    &repo,
                    &artifact_tag,
                    &signature_name,
                    &release_dir,
                )?;
                cosign_verify_blob(ctx, &repo, &artifact_path, &signature_path)?;
                let wasm = release_dir.join(format!("plugin-{index}.wasm"));
                decompress_plugin_wasm_artifact(ctx, &artifact_path, &wasm)?;
                validate_catalog_v3_release_artifact(artifact, &artifact_path, &wasm)
                    .with_context(|| {
                        format!(
                            "{} {}: artifact verification failed for {}",
                            plugin.id, release.version, artifact.url
                        )
                    })?;
            }
        }

        ok(format!(
            "verified {} release(s) for {} via catalog-v3",
            plugin.releases.len(),
            repo
        ));
        return Ok(());
    }

    let catalog_dir = temp.path().join("catalog");
    let catalog =
        github_release_download(ctx, &repo, "catalog/v2", CATALOG_MINIFIED_ZST, &catalog_dir)?;
    let catalog_bundle = github_release_download(
        ctx,
        &repo,
        "catalog/v2",
        &format!("{CATALOG_MINIFIED_ZST}.bundle"),
        &catalog_dir,
    )?;
    cosign_verify_blob(ctx, &repo, &catalog, &catalog_bundle)?;

    let child: ChildCatalogV2 = serde_json::from_slice(&read_catalog_bytes(ctx, &catalog)?)
        .with_context(|| format!("failed to parse {}", catalog.display()))?;
    validate_community_child_catalog(&child, &repo)?;

    for release in &child.releases {
        let (tag, manifest_asset) = release_asset_url_parts(&release.artifact_manifest_url, &repo)?;
        let release_dir = temp.path().join(&child.id).join(&release.version);
        let manifest_path =
            github_release_download(ctx, &repo, &tag, &manifest_asset, &release_dir)?;
        let manifest_bundle = github_release_download(
            ctx,
            &repo,
            &tag,
            &format!("{manifest_asset}.bundle"),
            &release_dir,
        )?;
        cosign_verify_blob(ctx, &repo, &manifest_path, &manifest_bundle)?;

        let manifest: PluginManifestV2 = serde_json::from_slice(&fs::read(&manifest_path)?)
            .with_context(|| format!("failed to parse {}", manifest_path.display()))?;
        validate_release_manifest(&manifest, &child, release)?;

        let artifact = github_release_download(ctx, &repo, &tag, &manifest.artifact, &release_dir)?;
        let artifact_bundle =
            github_release_download(ctx, &repo, &tag, &manifest.signature, &release_dir)?;
        cosign_verify_blob(ctx, &repo, &artifact, &artifact_bundle)?;
        require_blake3_file("compressed artifact", &manifest.artifact_digest, &artifact)?;

        let wasm = release_dir.join("plugin.wasm");
        run_checked(
            ctx.command("zstd")
                .arg("-d")
                .arg("-f")
                .arg(&artifact)
                .arg("-o")
                .arg(&wasm),
        )?;
        require_blake3_file("decompressed WASM", &manifest.wasm_digest, &wasm)?;
    }

    ok(format!(
        "verified {} release(s) for {}",
        child.releases.len(),
        repo
    ));
    Ok(())
}

fn run_catalog_validate_v2(_ctx: &TaskContext) -> Result<()> {
    retired_catalog_v2_command("catalog validate-v2")
}

#[derive(Debug, Deserialize)]
struct CardigannSyncReport {
    candidates: usize,
    accepted: usize,
    accepted_by_version: BTreeMap<String, usize>,
    excluded: Vec<CardigannExcludedDefinition>,
    risk: CardigannRiskReport,
}

#[derive(Debug, Deserialize)]
struct CardigannRiskReport {
    flagged: Vec<CardigannFlaggedDefinition>,
}

#[derive(Debug, Deserialize)]
struct CardigannFlaggedDefinition {
    id: String,
}

#[derive(Debug, Deserialize)]
struct CardigannExcludedDefinition {
    file: String,
    source_version: String,
    reason: String,
}

/// Rebuild the Cardigann plugin's baked definition corpus from a Prowlarr
/// Indexers checkout.
///
/// The admission gate lives in the plugin crate, not here: a definition is
/// baked only if it parses, validates, and reaches its first HTTP request under
/// this engine. This command drives that gate through the crate's own test
/// binary so the corpus test and the shipped asset can never enforce different
/// bars, then moves the rendered asset into the crate and reports what it left
/// out. A definition that fails is excluded, never shipped broken.
fn run_cardigann_sync_definitions(
    ctx: &TaskContext,
    args: &CardigannSyncDefinitionsArgs,
) -> Result<()> {
    step("Syncing bundled Cardigann definitions");

    let source = args
        .source
        .canonicalize()
        .with_context(|| format!("resolve {}", args.source.display()))?;
    if !source.is_dir() {
        bail!("{} is not a directory", source.display());
    }

    let scratch = tempfile::tempdir().context("create Cardigann sync scratch directory")?;
    let index_out = scratch.path().join("index.jsonl");
    let bodies_out = scratch.path().join("bodies.jsonl");
    let report_out = scratch.path().join("report.json");

    let plugin_dir = ctx.path(CARDIGANN_PLUGIN_DIR);
    let mut gate = ctx.command_in("cargo", &plugin_dir);
    gate.args([
        "test",
        "--locked",
        "--",
        "--exact",
        CARDIGANN_GATE_TEST,
        "--nocapture",
    ])
    .env(CARDIGANN_GATE_SOURCE_DIR_ENV, &source)
    .env(CARDIGANN_GATE_INDEX_OUT_ENV, &index_out)
    .env(CARDIGANN_GATE_BODIES_OUT_ENV, &bodies_out)
    .env(CARDIGANN_GATE_REPORT_OUT_ENV, &report_out);
    run_checked(&mut gate).context("run the Cardigann definition gate")?;

    let report_json = fs::read_to_string(&report_out).context("read the Cardigann sync report")?;
    let report: CardigannSyncReport =
        serde_json::from_str(&report_json).context("parse the Cardigann sync report")?;
    let index = fs::read(&index_out).context("read the rendered definition index")?;
    let bodies = fs::read(&bodies_out).context("read the rendered definition bodies")?;

    if let Some(path) = &args.report {
        if let Some(parent) = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
        }
        fs::write(path, &report_json).with_context(|| format!("write {}", path.display()))?;
        ok(format!("wrote the sync report to {}", path.display()));
    }

    let mut changed = false;
    for (relative, rendered) in [
        (CARDIGANN_DEFINITION_INDEX_ASSET, index),
        (CARDIGANN_DEFINITION_BODIES_ASSET, bodies),
    ] {
        let path = ctx.path(relative);
        let committed = fs::read(&path).unwrap_or_default();
        if committed == rendered {
            ok(format!(
                "{relative} is already current ({} bytes)",
                rendered.len()
            ));
            continue;
        }
        changed = true;
        if args.check {
            warn(format!("{relative} is out of date"));
            continue;
        }
        fs::write(&path, &rendered).with_context(|| format!("write {}", path.display()))?;
        ok(format!("wrote {relative} ({} bytes)", rendered.len()));
    }

    println!(
        "\n   Cardigann definitions: candidates={}, baked={} ({}), excluded={}",
        report.candidates,
        report.accepted,
        report
            .accepted_by_version
            .iter()
            .map(|(version, count)| format!("{version}={count}"))
            .collect::<Vec<_>>()
            .join(", "),
        report.excluded.len()
    );
    for excluded in &report.excluded {
        warn(format!(
            "excluded {}/{}: {}",
            excluded.source_version, excluded.file, excluded.reason
        ));
    }
    if report.risk.flagged.is_empty() {
        ok("no baked definition holding a secret gained an origin or moved a secret");
    } else {
        warn(format!(
            "needs review, gained an origin or moved a secret: {}",
            report
                .risk
                .flagged
                .iter()
                .map(|flagged| flagged.id.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }

    if args.check && changed {
        bail!(
            "the bundled Cardigann definition asset is out of date; run `cargo xtask cardigann sync-definitions --source {}`",
            source.display()
        );
    }
    if changed {
        ok("bundled Cardigann definitions updated");
    } else {
        ok("bundled Cardigann definitions unchanged");
    }
    Ok(())
}

fn run_ffmpeg_revendor(ctx: &TaskContext, args: FfmpegRevendorArgs) -> Result<()> {
    step(format!(
        "Re-vendoring FFmpeg {} into enhanced subtitle sync",
        args.commit
    ));

    let scratch = tempfile::tempdir().context("create FFmpeg re-vendor scratch directory")?;
    let source = prepare_ffmpeg_source(ctx, &args, scratch.path())?;
    let commit = ensure_ffmpeg_commit(ctx, &source, &args.commit)?;
    let source_date = git_capture_in(
        ctx,
        &source,
        ["show", "-s", "--format=%cs", commit.as_str()],
    )
    .context("read FFmpeg commit date")?;
    let source_url = git_capture_in(ctx, &source, ["config", "--get", "remote.origin.url"])
        .map(|value| value.trim().to_string())
        .unwrap_or_else(|_| args.source.clone());

    let staged_vendor = scratch.path().join("ffmpeg-vendor");
    fs::create_dir_all(&staged_vendor).context("create staged FFmpeg vendor directory")?;
    write_ffmpeg_vendor_archive(ctx, &source, &commit, &staged_vendor)?;
    write_ffmpeg_upstream_metadata(&staged_vendor, &source_url, &commit, source_date.trim())?;
    write_ffmpeg_vendor_metadata(&staged_vendor, &source_url, &commit, source_date.trim())?;

    let vendor_dir = ctx.path(ENHANCED_SYNC_FFMPEG_VENDOR_DIR);
    if vendor_dir.exists() {
        fs::remove_dir_all(&vendor_dir)
            .with_context(|| format!("remove {}", vendor_dir.display()))?;
    }
    if let Some(parent) = vendor_dir.parent() {
        fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    }
    fs::rename(&staged_vendor, &vendor_dir).with_context(|| {
        format!(
            "move staged FFmpeg vendor tree into {}",
            vendor_dir.display()
        )
    })?;

    ok(format!(
        "vendored FFmpeg {} into {}",
        &commit[..12.min(commit.len())],
        ENHANCED_SYNC_FFMPEG_VENDOR_DIR
    ));
    Ok(())
}

fn run_vad_revendor(ctx: &TaskContext, args: VadRevendorArgs) -> Result<()> {
    step(format!(
        "Re-vendoring libfvad {} into enhanced subtitle sync",
        args.commit
    ));

    let scratch = tempfile::tempdir().context("create libfvad re-vendor scratch directory")?;
    let source = prepare_vad_source(ctx, &args, scratch.path())?;
    let commit = ensure_vad_commit(ctx, &source, &args.commit)?;
    let source_date = git_capture_in(
        ctx,
        &source,
        ["show", "-s", "--format=%cs", commit.as_str()],
    )
    .context("read libfvad commit date")?;
    let source_url = git_capture_in(ctx, &source, ["config", "--get", "remote.origin.url"])
        .map(|value| value.trim().to_string())
        .unwrap_or_else(|_| args.source.clone());

    let staged_vendor = scratch.path().join("libfvad-vendor");
    fs::create_dir_all(&staged_vendor).context("create staged libfvad vendor directory")?;
    write_libfvad_vendor_archive(ctx, &source, &commit, &staged_vendor)?;
    write_libfvad_upstream_metadata(&staged_vendor, &source_url, &commit, source_date.trim())?;
    write_libfvad_vendor_metadata(&staged_vendor, &source_url, &commit, source_date.trim())?;

    let vendor_dir = ctx.path(ENHANCED_SYNC_LIBFVAD_VENDOR_DIR);
    if vendor_dir.exists() {
        fs::remove_dir_all(&vendor_dir)
            .with_context(|| format!("remove {}", vendor_dir.display()))?;
    }
    if let Some(parent) = vendor_dir.parent() {
        fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    }
    fs::rename(&staged_vendor, &vendor_dir).with_context(|| {
        format!(
            "move staged libfvad vendor tree into {}",
            vendor_dir.display()
        )
    })?;

    ok(format!(
        "vendored libfvad {} into {}",
        &commit[..12.min(commit.len())],
        ENHANCED_SYNC_LIBFVAD_VENDOR_DIR
    ));
    Ok(())
}

fn prepare_ffmpeg_source(
    ctx: &TaskContext,
    args: &FfmpegRevendorArgs,
    scratch: &Path,
) -> Result<PathBuf> {
    let local_source = PathBuf::from(&args.source);
    if local_source.exists() {
        return Ok(local_source);
    }

    let clone_dir = scratch.join("ffmpeg-source");
    run_checked(
        ctx.command("git")
            .arg("clone")
            .arg("--filter=blob:none")
            .arg("--no-checkout")
            .arg(&args.source)
            .arg(&clone_dir),
    )
    .with_context(|| format!("clone FFmpeg source {}", args.source))?;
    Ok(clone_dir)
}

fn prepare_vad_source(
    ctx: &TaskContext,
    args: &VadRevendorArgs,
    scratch: &Path,
) -> Result<PathBuf> {
    let local_source = PathBuf::from(&args.source);
    if local_source.exists() {
        return Ok(local_source);
    }

    let clone_dir = scratch.join("libfvad-source");
    run_checked(
        ctx.command("git")
            .arg("clone")
            .arg("--filter=blob:none")
            .arg("--no-checkout")
            .arg(&args.source)
            .arg(&clone_dir),
    )
    .with_context(|| format!("clone libfvad source {}", args.source))?;
    Ok(clone_dir)
}

fn ensure_ffmpeg_commit(ctx: &TaskContext, source: &Path, commit: &str) -> Result<String> {
    if let Ok(resolved) =
        git_capture_in(ctx, source, ["rev-parse", &format!("{commit}^{{commit}}")])
    {
        return Ok(resolved.trim().to_string());
    }

    run_checked(
        ctx.command("git")
            .arg("-C")
            .arg(source)
            .arg("fetch")
            .arg("--depth=1")
            .arg("origin")
            .arg(commit),
    )
    .with_context(|| format!("fetch FFmpeg commit {commit}"))?;
    Ok(
        git_capture_in(ctx, source, ["rev-parse", &format!("{commit}^{{commit}}")])?
            .trim()
            .to_string(),
    )
}

fn ensure_vad_commit(ctx: &TaskContext, source: &Path, commit: &str) -> Result<String> {
    if let Ok(resolved) =
        git_capture_in(ctx, source, ["rev-parse", &format!("{commit}^{{commit}}")])
    {
        return Ok(resolved.trim().to_string());
    }

    run_checked(
        ctx.command("git")
            .arg("-C")
            .arg(source)
            .arg("fetch")
            .arg("--depth=1")
            .arg("origin")
            .arg(commit),
    )
    .with_context(|| format!("fetch libfvad commit {commit}"))?;
    Ok(
        git_capture_in(ctx, source, ["rev-parse", &format!("{commit}^{{commit}}")])?
            .trim()
            .to_string(),
    )
}

fn write_ffmpeg_vendor_archive(
    ctx: &TaskContext,
    source: &Path,
    commit: &str,
    destination: &Path,
) -> Result<()> {
    let archive_path = destination.join(ENHANCED_SYNC_FFMPEG_VENDOR_ARCHIVE);
    let mut archive = ctx
        .command("git")
        .arg("-C")
        .arg(source)
        .arg("archive")
        .arg(commit)
        .args(FFMPEG_VENDOR_PATHS)
        .stdout(Stdio::piped())
        .spawn()
        .with_context(|| format!("start git archive for FFmpeg commit {commit}"))?;
    let stdout = archive
        .stdout
        .take()
        .ok_or_else(|| anyhow!("git archive stdout was not captured"))?;
    let file = fs::File::create(&archive_path)
        .with_context(|| format!("create {}", archive_path.display()))?;
    let writer = BufWriter::new(file);
    zstd::stream::copy_encode(stdout, writer, 19)
        .with_context(|| format!("compress FFmpeg vendor archive {}", archive_path.display()))?;
    let archive_status = archive.wait().context("wait for git archive")?;
    if !archive_status.success() {
        bail!("git archive failed with {archive_status}");
    }
    Ok(())
}

fn write_libfvad_vendor_archive(
    ctx: &TaskContext,
    source: &Path,
    commit: &str,
    destination: &Path,
) -> Result<()> {
    let archive_path = destination.join(ENHANCED_SYNC_LIBFVAD_VENDOR_ARCHIVE);
    let mut archive = ctx
        .command("git")
        .arg("-C")
        .arg(source)
        .arg("archive")
        .arg(commit)
        .args(LIBFVAD_VENDOR_PATHS)
        .stdout(Stdio::piped())
        .spawn()
        .with_context(|| format!("start git archive for libfvad commit {commit}"))?;
    let stdout = archive
        .stdout
        .take()
        .ok_or_else(|| anyhow!("git archive stdout was not captured"))?;
    let file = fs::File::create(&archive_path)
        .with_context(|| format!("create {}", archive_path.display()))?;
    let writer = BufWriter::new(file);
    zstd::stream::copy_encode(stdout, writer, 19)
        .with_context(|| format!("compress libfvad vendor archive {}", archive_path.display()))?;
    let archive_status = archive.wait().context("wait for git archive")?;
    if !archive_status.success() {
        bail!("git archive failed with {archive_status}");
    }
    Ok(())
}

fn write_ffmpeg_upstream_metadata(
    vendor_dir: &Path,
    source_url: &str,
    commit: &str,
    source_date: &str,
) -> Result<()> {
    let metadata = format!(
        r#"# FFmpeg Source Snapshot

Vendored from FFmpeg upstream:

- repository: `{source_url}`
- commit: `{commit}`
- source date: `{source_date}`
- vendored for: targeted AC-3, E-AC-3, DTS/DCA, DTS-HD MA core fallback,
  and TrueHD/MLP decode-to-FLAC support

The plugin build configures this vendored tree as a narrow static FFmpeg
`avformat`/`avcodec`/`swresample`/`avutil` build and links it into the final
Rust `wasm32-wasip2` component artifact. FFmpeg source files are licensed by
FFmpeg under LGPL-2.1-or-later unless the individual file states otherwise.

Keep the configured build narrow: no programs, only the targeted audio
demuxers/muxer, no filters, and no network support.
"#
    );
    fs::write(vendor_dir.join("UPSTREAM.md"), metadata).context("write FFmpeg UPSTREAM.md")
}

fn write_libfvad_upstream_metadata(
    vendor_dir: &Path,
    source_url: &str,
    commit: &str,
    source_date: &str,
) -> Result<()> {
    fs::write(
        vendor_dir.join("UPSTREAM.md"),
        render_libfvad_upstream_metadata(source_url, commit, source_date),
    )
    .context("write libfvad UPSTREAM.md")
}

fn render_libfvad_upstream_metadata(source_url: &str, commit: &str, source_date: &str) -> String {
    format!(
        r#"# libfvad Source Snapshot

Vendored from libfvad upstream:

- repository: `{source_url}`
- commit: `{commit}`
- source date: `{source_date}`
- vendored for: WebRTC voice activity detection in the enhanced subtitle sync
  plugin

The plugin build compiles this vendored tree as a narrow static C library and
links it into the final Rust `wasm32-wasip2` component artifact. libfvad is a
standalone extraction of the WebRTC VAD engine; it is licensed under
BSD-3-Clause, with the additional patent grant included in `PATENTS`.

Keep the vendored archive narrow: only `include`, `src`, and attribution files
needed to rebuild and document the VAD backend belong in the archive.
"#
    )
}

fn write_ffmpeg_vendor_metadata(
    vendor_dir: &Path,
    source_url: &str,
    commit: &str,
    source_date: &str,
) -> Result<()> {
    let metadata = format!(
        "repository={source_url}\ncommit={commit}\nrevision=git-{commit}\nsource_date={source_date}\n"
    );
    fs::write(
        vendor_dir.join(ENHANCED_SYNC_FFMPEG_VENDOR_METADATA),
        metadata,
    )
    .context("write FFmpeg vendor metadata")
}

fn write_libfvad_vendor_metadata(
    vendor_dir: &Path,
    source_url: &str,
    commit: &str,
    source_date: &str,
) -> Result<()> {
    fs::write(
        vendor_dir.join(ENHANCED_SYNC_LIBFVAD_VENDOR_METADATA),
        render_vendor_metadata(source_url, commit, source_date),
    )
    .context("write libfvad vendor metadata")
}

fn render_vendor_metadata(source_url: &str, commit: &str, source_date: &str) -> String {
    format!(
        "repository={source_url}\ncommit={commit}\nrevision=git-{commit}\nsource_date={source_date}\n"
    )
}

fn git_capture_in<const N: usize>(
    ctx: &TaskContext,
    source: &Path,
    args: [&str; N],
) -> Result<String> {
    run_capture(ctx.command("git").arg("-C").arg(source).args(args))
}

fn run_release(ctx: &TaskContext, args: ReleaseArgs) -> Result<()> {
    require_prepare_mode(&args.options)?;
    require_clean_worktree(ctx)?;
    require_release_branch(ctx)?;
    let plugins = release_publication_candidates(ctx)?;
    let target = resolve_release_target(ctx, &plugins, &args.plugin_name, &args.options)?;
    run_release_targets(ctx, vec![target], &args.options)
}

fn run_release_many(ctx: &TaskContext, args: ReleaseManyArgs) -> Result<()> {
    if args.plugin_names.is_empty() {
        bail!("release-many requires at least one plugin id");
    }

    require_prepare_mode(&args.options)?;
    require_clean_worktree(ctx)?;
    require_release_branch(ctx)?;

    let plugins = release_publication_candidates(ctx)?;
    let mut targets = Vec::new();
    for plugin_name in &args.plugin_names {
        targets.push(resolve_release_target(
            ctx,
            &plugins,
            plugin_name,
            &args.options,
        )?);
    }
    run_release_targets(ctx, targets, &args.options)
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::{CommandFactory, Parser};
    use scryer_plugin_sdk::{
        NotificationCapabilities, NotificationDescriptor, current_sdk_constraint,
    };

    fn write_temp_manifest(contents: &str) -> tempfile::NamedTempFile {
        let file = tempfile::NamedTempFile::new().expect("create temp manifest");
        fs::write(file.path(), contents).expect("write temp manifest");
        file
    }

    #[test]
    fn release_commands_expose_separate_preparation_and_tag_publication_modes() {
        let prepare = Cli::try_parse_from(["xtask", "release", "aninzb", "--prepare"])
            .expect("parse release preparation");
        match prepare.command {
            Commands::Release(args) => assert!(args.options.prepare),
            _ => panic!("expected release command"),
        }

        let publish = Cli::try_parse_from(["xtask", "release-publish-tags", "--pr", "42"])
            .expect("parse tag publication");
        match publish.command {
            Commands::ReleasePublishTags(args) => {
                assert_eq!(args.pr, 42);
                assert!(args.catalog_only_from.is_none());
            }
            _ => panic!("expected release-publish-tags command"),
        }

        let catalog_only = Cli::try_parse_from([
            "xtask",
            "release-publish-tags",
            "--pr",
            "43",
            "--catalog-only-from",
            "b379212825fe",
        ])
        .expect("parse catalog-only tag publication");
        match catalog_only.command {
            Commands::ReleasePublishTags(args) => {
                assert_eq!(args.pr, 43);
                assert_eq!(args.catalog_only_from.as_deref(), Some("b379212825fe"));
            }
            _ => panic!("expected release-publish-tags command"),
        }

        let resume = Cli::try_parse_from([
            "xtask",
            "release-publish-tags",
            "--resume",
            "--pr",
            "42",
            "--rule-pack-id",
            "trash-guides-scoring-pack",
        ])
        .expect("parse resumable rule-pack publication");
        match resume.command {
            Commands::ReleasePublishTags(args) => {
                assert!(args.resume);
                assert_eq!(args.rule_pack_ids, ["trash-guides-scoring-pack"]);
            }
            _ => panic!("expected release-publish-tags command"),
        }

        assert!(require_prepare_mode(&ReleaseOptions::default()).is_err());
    }

    #[test]
    fn plugin_v3_release_tag_detection_excludes_trigger_tags() {
        assert!(is_plugin_v3_release_tag("plugins-v3/email/v0.1.15"));
        assert!(!is_plugin_v3_release_tag(
            "plugins-v3/release/1788221093-b379212825fe"
        ));
        assert!(!is_plugin_v3_release_tag(
            "plugins-v3/release/catalog-1788221093-b379212825fe-from-b379212825fe"
        ));
        assert!(!is_plugin_v3_release_tag("plugins-v3/email/not-a-version"));
        assert!(!is_plugin_v3_release_tag(
            "rule-packs/example-scoring-pack/v1.2.3"
        ));
    }

    #[test]
    fn rule_pack_release_tag_detection_matches_only_rule_packs() {
        assert!(is_rule_pack_release_tag(
            "rule-packs/example-scoring-pack/v1.2.3"
        ));
        assert!(!is_rule_pack_release_tag(
            "rule-packs/example-scoring-pack/not-a-version"
        ));
        assert!(!is_rule_pack_release_tag("plugins-v3/email/v0.1.15"));
    }

    #[test]
    fn descriptor_custom_section_round_trips() {
        let wasm = b"\0asm\x01\0\0\0";
        let embedded = append_plugin_descriptor_custom_section(wasm, br#"{"id":"test"}"#)
            .expect("embed descriptor");
        let (name, payload) = descriptor_custom_section(&embedded)
            .expect("parse module")
            .expect("descriptor section");
        assert_eq!(name, PLUGIN_DESCRIPTOR_CUSTOM_SECTION_V1);
        assert_eq!(payload, br#"{"id":"test"}"#);
    }

    #[test]
    fn component_descriptor_reembedding_preserves_search_semantics_version() {
        let document = serde_json::to_vec(&serde_json::json!({
            "id": "test-indexer",
            "name": "Test Indexer",
            "version": "1.0.0",
            "sdk_version": "3.9.0",
            "provider": {
                "kind": "indexer",
                "provider_type": "test-indexer",
                "search_semantics_version": 7
            }
        }))
        .expect("write indexer descriptor");
        let descriptor: PluginDescriptor =
            serde_json::from_slice(&document).expect("parse indexer descriptor");
        let artifact = tempfile::NamedTempFile::new().expect("create component artifact");
        fs::write(artifact.path(), b"\0asm\r\0\x01\0").expect("write component artifact");

        embed_plugin_descriptor(artifact.path(), &descriptor, &document)
            .expect("embed component descriptor");
        let embedded = fs::read(artifact.path()).expect("read embedded component artifact");
        let (_, payload) = descriptor_custom_section(&embedded)
            .expect("read descriptor custom section")
            .expect("embedded descriptor custom section");
        let restored: PluginDescriptor =
            serde_json::from_slice(payload).expect("parse embedded component descriptor");

        assert_eq!(
            restored
                .indexer()
                .and_then(|indexer| indexer.search_semantics_version),
            Some(7)
        );
    }

    #[test]
    fn an_embedded_descriptor_keeps_fields_this_tools_sdk_does_not_know() {
        let written = serde_json::json!({
            "id": "test-lists",
            "name": "Test Lists",
            "version": "1.0.0",
            "sdk_version": "3.9.0",
            "declared_by_a_newer_sdk": true,
            "provider": {
                "kind": "list_provider",
                "provider_type": "test-lists",
                "declared_by_a_newer_sdk": { "label": "Fixture key" }
            }
        });
        let document = serde_json::to_vec(&written).expect("write list descriptor");
        let descriptor: PluginDescriptor =
            serde_json::from_slice(&document).expect("parse list descriptor");
        let typed = serde_json::to_value(&descriptor).expect("write the typed view");
        assert!(
            typed.get("declared_by_a_newer_sdk").is_none(),
            "the typed view is expected to lose the field: {typed}"
        );
        let artifact = tempfile::NamedTempFile::new().expect("create component artifact");
        fs::write(artifact.path(), b"\0asm\r\0\x01\0").expect("write component artifact");

        embed_plugin_descriptor(artifact.path(), &descriptor, &document)
            .expect("embed component descriptor");
        let embedded = fs::read(artifact.path()).expect("read embedded component artifact");
        let (_, payload) = descriptor_custom_section(&embedded)
            .expect("read descriptor custom section")
            .expect("embedded descriptor custom section");

        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(payload).expect("parse embedded JSON"),
            written
        );
    }

    #[test]
    fn command_artifact_precedes_a_stale_legacy_artifact() {
        let directory = tempfile::tempdir().expect("create artifact directory");
        let legacy = directory.path().join("plugin_name.wasm");
        let command = directory.path().join("plugin-name.wasm");
        fs::write(&legacy, b"legacy").expect("write legacy artifact");
        fs::write(&command, b"command").expect("write command artifact");

        assert_eq!(
            select_built_wasm(directory.path(), "plugin_name.wasm", "plugin-name.wasm")
                .expect("select artifact"),
            command
        );
    }

    #[test]
    fn embedded_descriptor_json_avoids_old_host_describe_collision() {
        let descriptor = serde_json::json!({
            "description": "mentions scryer_describe without changing its value"
        });
        let document = serde_json::to_vec(&descriptor).expect("write descriptor");
        let payload = embedded_descriptor_payload(&document).expect("escape descriptor");
        assert!(!contains_legacy_describe_marker(&payload));
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&payload).expect("parse escaped JSON"),
            descriptor
        );

        let embedded = append_plugin_descriptor_custom_section(b"\0asm\x01\0\0\0", &payload)
            .expect("embed descriptor");
        assert!(!contains_legacy_describe_marker(&embedded));
    }

    #[test]
    fn descriptor_custom_section_cannot_be_reembedded() {
        let wasm = append_plugin_descriptor_custom_section(b"\0asm\x01\0\0\0", br#"{"id":"test"}"#)
            .expect("first embed");
        let error = append_plugin_descriptor_custom_section(&wasm, br#"{"id":"test"}"#)
            .expect_err("duplicate section should fail");
        assert!(error.to_string().contains("reserved custom section"));
    }

    /// A release as the *published* catalog carries it. The `wasm32-wasip1`
    /// runtime is a historical wire value older releases still carry.
    fn catalog_v3_test_release(
        plugin_id: &str,
        version: &str,
        sdk_constraint: &str,
        min_scryer_version: Option<&str>,
    ) -> CatalogV3Release {
        CatalogV3Release {
            version: version.to_string(),
            sdk_constraint: sdk_constraint.to_string(),
            min_scryer_version: min_scryer_version.map(str::to_string),
            max_scryer_version: None,
            artifacts: vec![CatalogV3PluginArtifact {
                runtime: TARGET_WASIP1.to_string(),
                required_features: Vec::new(),
                wasm_digests: vec![
                    "blake3:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
                        .to_string(),
                    "shake256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
                        .to_string(),
                ],
                bytes: 1234,
                url: format!(
                    "https://cdn.scryer.media/scryer/plugins-v3/{plugin_id}/v{version}/plugin-v3.abc123.wasm.zst"
                ),
                mirror_urls: vec![format!(
                    "https://github.com/scryer-media/scryer-plugins/releases/download/plugins-v3%2F{plugin_id}%2Fv{version}/plugin-v3.abc123.wasm.zst"
                )],
                signature_url: format!(
                    "https://cdn.scryer.media/scryer/plugins-v3/{plugin_id}/v{version}/plugin-v3.abc123.wasm.zst.bundle.zst"
                ),
                signature_mirror_urls: vec![format!(
                    "https://github.com/scryer-media/scryer-plugins/releases/download/plugins-v3%2F{plugin_id}%2Fv{version}/plugin-v3.abc123.wasm.zst.bundle.zst"
                )],
                digests: vec![
                    "blake3:cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc"
                        .to_string(),
                    "shake256:dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd"
                        .to_string(),
                ],
            }],
        }
    }

    fn catalog_v3_test_entry(
        plugin_id: &str,
        status: PluginCatalogStatus,
        releases: Vec<CatalogV3Release>,
    ) -> CatalogV3PluginEntry {
        CatalogV3PluginEntry {
            id: plugin_id.to_string(),
            name: plugin_id.to_string(),
            description: format!("{plugin_id} plugin"),
            plugin_type: "notification".to_string(),
            provider_type: plugin_id.to_string(),
            publisher: "scryer".to_string(),
            support_tier: "official".to_string(),
            status,
            docs_url: format!(
                "https://github.com/scryer-media/scryer-plugins/tree/main/notifications/{plugin_id}"
            ),
            source_repo: format!(
                "https://github.com/scryer-media/scryer-plugins/tree/main/notifications/{plugin_id}"
            ),
            required_signer: official_required_signer(),
            releases,
        }
    }

    fn catalog_v3_test_catalog(plugins: Vec<CatalogV3PluginEntry>) -> CatalogV3 {
        CatalogV3 {
            schema_version: CATALOG_V3_SCHEMA.to_string(),
            catalog_version: 1,
            plugins,
            community_sources: Vec::new(),
            rule_packs: Vec::new(),
        }
    }

    #[test]
    fn default_catalog_versions_are_v3_only() {
        assert_eq!(
            default_catalog_versions(),
            BTreeSet::from([CatalogVersion::V3])
        );
    }

    #[test]
    fn catalog_v2_requests_fail_with_retired_message() {
        let error =
            ensure_catalog_v2_not_requested(CatalogVersion::V2).expect_err("v2 should be retired");

        assert!(
            error
                .to_string()
                .contains("catalog-v2 publishing is retired")
        );
    }

    #[test]
    fn catalog_help_hides_retired_v2_commands() {
        let mut command = Cli::command();
        let catalog = command
            .find_subcommand_mut("catalog")
            .expect("catalog command should exist");
        let help = catalog.render_long_help().to_string();

        assert!(help.contains("render-v3"));
        assert!(help.contains("prepare-v3"));
        assert!(help.contains("publish-v3"));
        assert!(!help.contains("render-v2"));
        assert!(!help.contains("prepare-v2"));
        assert!(!help.contains("publish-v2"));
        assert!(!help.contains("validate-v2"));
    }

    #[test]
    fn pdk_release_is_exposed_through_xtask() {
        let mut command = Cli::command();
        let pdk = command
            .find_subcommand_mut("pdk")
            .expect("pdk command should exist");
        let help = pdk.render_long_help().to_string();

        assert!(help.contains("release"));
        assert_eq!(
            pdk_release_tag(&Version::parse("0.4.0").unwrap()),
            "scryer-plugin-pdk/v0.4.0"
        );
    }

    #[test]
    fn retired_catalog_v2_guard_rejects_operator_publish_tokens() {
        let repo = tempfile::tempdir().expect("create temp repo");
        let workflow_dir = repo.path().join(".github/workflows");
        fs::create_dir_all(&workflow_dir).expect("create workflow dir");
        fs::write(
            workflow_dir.join("release-plugin.yml"),
            "cargo xtask catalog prepare-v2\n",
        )
        .expect("write workflow");

        let violations =
            retired_catalog_v2_guard_violations(repo.path()).expect("guard should run");

        assert_eq!(violations.len(), 1);
        assert!(violations[0].contains("prepare-v2"));
    }

    #[test]
    fn nab_engine_guard_reports_missing_patches_and_second_sdks() {
        const PATCH: &str = "[patch.\"https://github.com/scryer-media/scryer.git\"]\n\
                             scryer-plugin-sdk = \"=3.20.0\"\n";
        const COMMON: &str = "[dependencies]\nnewznab-common = { path = \"../newznab-common\" }\n";
        const SDK: &str = "[[package]]\nname = \"scryer-plugin-sdk\"\nversion = \"3.20.0\"\n";
        let repo = tempfile::tempdir().expect("create temp repo");
        let add = |path: &str, manifest: &str, lock: Option<&str>| {
            let dir = repo.path().join(path);
            fs::create_dir_all(&dir).expect("create crate dir");
            fs::write(dir.join("Cargo.toml"), manifest).expect("write manifest");
            if let Some(lock) = lock {
                fs::write(dir.join("Cargo.lock"), lock).expect("write lockfile");
            }
        };
        add("indexers/newznab-common", PATCH, Some(SDK));
        add("indexers/good", &format!("{COMMON}{PATCH}"), Some(SDK));
        add("indexers/unrelated", "[dependencies]\n", None);
        assert_eq!(
            nab_engine_sdk_violations(repo.path()).expect("guard should run"),
            Vec::<String>::new()
        );

        add(
            "indexers/ranged",
            &format!("{COMMON}{}", PATCH.replace("\"=3", "\"3")),
            Some(SDK),
        );
        add("indexers/unpatched", COMMON, Some(&format!("{SDK}{SDK}")));
        add(
            "subtitles/unlocked",
            &format!(
                "[dependencies]\n\
                 newznab-common = {{ path = \"../../indexers/newznab-common\" }}\n{PATCH}"
            ),
            None,
        );
        assert_eq!(
            nab_engine_sdk_violations(repo.path()).expect("guard should run"),
            [
                "indexers/ranged/Cargo.toml must patch scryer-plugin-sdk to one exact version",
                "indexers/unpatched/Cargo.toml has no scryer-plugin-sdk entry under \
                 [patch.\"https://github.com/scryer-media/scryer.git\"]",
                "indexers/unpatched/Cargo.lock holds 2 scryer-plugin-sdk packages, expected 1",
                "subtitles/unlocked has no Cargo.lock",
            ]
        );
    }

    #[test]
    fn the_pdk_names_no_json_library_outside_tests() {
        assert_eq!(
            pdk_json_guard_violations(&repo_root(), PDK_JSON_EXEMPTIONS).unwrap(),
            Vec::<String>::new()
        );
    }

    #[test]
    fn pdk_json_guard_reports_code_and_skips_tests_comments_and_exemptions() {
        let repo = tempfile::tempdir().expect("create temp repo");
        let source = repo.path().join("pdk/scryer-plugin-pdk/src");
        fs::create_dir_all(source.join("nested")).expect("create source dir");
        fs::write(
            source.join("lib.rs"),
            "//! serde_json in a comment\n\
             use serde_json::Value;\n\
             #[cfg(test)]\n\
             mod tests {\n    use serde_json::json;\n}\n\
             type Kept = serde_json::Map;\n",
        )
        .expect("write source");
        fs::write(
            source.join("nested/a.rs"),
            "fn a() { sonic_rs::to_vec(&1); }\n",
        )
        .expect("write nested source");

        fs::create_dir_all(source.join("json")).expect("create codec dir");
        fs::write(source.join("json/mod.rs"), "use sonic_rs::Value;\n").expect("write codec");

        let found = |exemptions: &[(&str, &str, &str)]| -> Vec<String> {
            pdk_json_guard_violations(repo.path(), exemptions)
                .expect("guard should run")
                .iter()
                .map(|line| line.split(' ').next().unwrap_or_default().to_string())
                .collect()
        };
        assert_eq!(
            found(&[]),
            [
                "pdk/scryer-plugin-pdk/src/lib.rs:2",
                "pdk/scryer-plugin-pdk/src/lib.rs:7",
                "pdk/scryer-plugin-pdk/src/nested/a.rs:1",
            ]
        );
        assert_eq!(
            found(&[(
                "lib.rs",
                "type Kept = serde_json::Map;",
                "an SDK type needs it"
            )]),
            [
                "pdk/scryer-plugin-pdk/src/lib.rs:2",
                "pdk/scryer-plugin-pdk/src/nested/a.rs:1",
            ]
        );
    }

    #[test]
    fn an_sdk_bump_moves_the_engine_patch_with_the_dependency() {
        let bump = |manifest: &str| {
            let mut manifest = manifest.parse::<DocumentMut>().expect("parses");
            set_plugin_sdk_version(&mut manifest, "3.23.0");
            manifest.to_string()
        };
        assert_eq!(
            bump(
                "[dependencies]\nscryer-plugin-sdk = \"3.20.0\"\n\n\
                 [patch.\"https://github.com/scryer-media/scryer.git\"]\n\
                 scryer-plugin-sdk = \"=3.20.0\"\n"
            ),
            "[dependencies]\nscryer-plugin-sdk = \"3.23.0\"\n\n\
             [patch.\"https://github.com/scryer-media/scryer.git\"]\n\
             scryer-plugin-sdk = \"=3.23.0\"\n"
        );
        assert_eq!(
            bump("[dependencies]\nscryer-plugin-sdk = \"3.20.0\"\n"),
            "[dependencies]\nscryer-plugin-sdk = \"3.23.0\"\n"
        );
    }

    fn local_plugin() -> LocalPluginInfo {
        LocalPluginInfo {
            plugin_id: "email".to_string(),
            name: "Email".to_string(),
            description: "Email notifications".to_string(),
            plugin_type: "notification".to_string(),
            provider_type: "email".to_string(),
            status: PluginCatalogStatus::Active,
            catalog_versions: default_catalog_versions(),
            feature_sets: default_feature_sets(),
            min_scryer_version: None,
            max_scryer_version: None,
            docs_url:
                "https://github.com/scryer-media/scryer-plugins/tree/main/notifications/email"
                    .to_string(),
            plugin_dir: PathBuf::from("/tmp/email"),
            source_repo:
                "https://github.com/scryer-media/scryer-plugins/tree/main/notifications/email"
                    .to_string(),
            distribution_base_url: "https://cdn.scryer.media/scryer/plugins-v3/email".to_string(),
        }
    }

    fn child_release(version: &str, sdk_constraint: &str) -> ChildCatalogReleaseV2 {
        ChildCatalogReleaseV2 {
            version: version.to_string(),
            sdk_constraint: sdk_constraint.to_string(),
            artifact_manifest_url: official_plugin_manifest_url("email", version),
        }
    }

    fn official_catalog_entry() -> CatalogV2Entry {
        CatalogV2Entry {
            id: "email".to_string(),
            name: "Email".to_string(),
            description: "Email notifications".to_string(),
            plugin_type: "notification".to_string(),
            provider_type: "email".to_string(),
            publisher: "scryer".to_string(),
            support_tier: "official".to_string(),
            docs_url:
                "https://github.com/scryer-media/scryer-plugins/tree/main/notifications/email"
                    .to_string(),
            source_repo:
                "https://github.com/scryer-media/scryer-plugins/tree/main/notifications/email"
                    .to_string(),
            child_catalog_url: official_plugin_child_catalog_url("email", "0.1.0"),
            required_signer: RequiredSignerV2 {
                github_repository: OFFICIAL_GITHUB_REPO.to_string(),
                github_workflow: Some(official_release_workflow()),
            },
        }
    }

    fn official_child_catalog(releases: Vec<ChildCatalogReleaseV2>) -> ChildCatalogV2 {
        let entry = official_catalog_entry();
        ChildCatalogV2 {
            schema_version: CHILD_CATALOG_V2_SCHEMA.to_string(),
            id: entry.id,
            name: entry.name,
            description: entry.description,
            plugin_type: entry.plugin_type,
            provider_type: entry.provider_type,
            publisher: entry.publisher,
            support_tier: entry.support_tier,
            docs_url: entry.docs_url,
            source_repo: entry.source_repo,
            releases,
        }
    }

    fn temp_task_context() -> (tempfile::TempDir, TaskContext) {
        let dir = tempfile::tempdir().expect("create temp repo");
        let ctx = TaskContext {
            repo_root: dir.path().to_path_buf(),
        };
        (dir, ctx)
    }

    fn git_in(dir: &Path, args: &[&str]) -> String {
        let output = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .expect("run git");
        assert!(
            output.status.success(),
            "fixture git {:?} exited with {}",
            args,
            output.status
        );
        String::from_utf8(output.stdout).expect("git stdout")
    }

    fn signed_resume_repo() -> (tempfile::TempDir, TaskContext, String) {
        let temp = tempfile::tempdir().expect("temp repository");
        let repo = temp.path().join("repo");
        let origin = temp.path().join("origin.git");
        std::process::Command::new("git")
            .args(["init", repo.to_str().expect("repo path")])
            .status()
            .expect("init git");
        git_in(&repo, &["config", "user.name", "resume test"]);
        git_in(&repo, &["config", "user.email", "resume@example.test"]);
        let key = temp.path().join("signing-key");
        let status = std::process::Command::new("ssh-keygen")
            .args([
                "-q",
                "-t",
                "ed25519",
                "-N",
                "",
                "-f",
                key.to_str().expect("key path"),
            ])
            .status()
            .expect("generate signing key");
        assert!(status.success(), "generate ephemeral SSH signing key");
        let public = fs::read_to_string(key.with_extension("pub")).expect("read public key");
        let allowed = temp.path().join("allowed-signers");
        fs::write(&allowed, format!("resume@example.test {}", public.trim()))
            .expect("write allowed signers");
        git_in(&repo, &["config", "gpg.format", "ssh"]);
        // The temporary key is owned by this fixture, not the operator's agent.
        git_in(&repo, &["config", "gpg.ssh.program", "ssh-keygen"]);
        git_in(
            &repo,
            &["config", "user.signingkey", key.to_str().expect("key path")],
        );
        git_in(
            &repo,
            &[
                "config",
                "gpg.ssh.allowedSignersFile",
                allowed.to_str().expect("allowed path"),
            ],
        );
        git_in(&repo, &["config", "commit.gpgsign", "true"]);
        fs::write(repo.join("fixture"), "fixture").expect("write fixture");
        git_in(&repo, &["add", "fixture"]);
        git_in(&repo, &["commit", "-S", "-m", "fixture"]);
        std::process::Command::new("git")
            .args(["init", "--bare", origin.to_str().expect("origin path")])
            .status()
            .expect("init origin");
        git_in(
            &repo,
            &[
                "remote",
                "add",
                "origin",
                origin.to_str().expect("origin path"),
            ],
        );
        git_in(&repo, &["push", "-u", "origin", "HEAD"]);
        let commit = git_in(&repo, &["rev-parse", "HEAD"]).trim().to_string();
        (temp, TaskContext { repo_root: repo }, commit)
    }

    #[test]
    fn resumable_signed_tag_accepts_the_same_verified_object_without_overwrite() {
        let (_temp, ctx, commit) = signed_resume_repo();
        let tag = "trash-guides-scoring-pack-v1.0.0";
        create_and_verify_signed_tag(&ctx, tag, "fixture").expect("sign tag");
        let object =
            git_capture(&ctx, &["rev-parse", &format!("refs/tags/{tag}")]).expect("tag object");
        assert!(ensure_resumable_signed_tag(&ctx, tag, &commit).expect("resume tag"));
        assert_eq!(
            git_capture(&ctx, &["rev-parse", &format!("refs/tags/{tag}")]).expect("tag object"),
            object
        );
        git_in(&ctx.repo_root, &["push", "origin", tag]);
        assert!(!ensure_resumable_signed_tag(&ctx, tag, &commit).expect("already pushed tag"));
        assert_eq!(
            git_capture(&ctx, &["rev-parse", &format!("refs/tags/{tag}")]).expect("tag object"),
            object
        );
    }

    #[test]
    fn resumable_tag_rejects_wrong_target_and_untrusted_signers() {
        let (_temp, ctx, commit) = signed_resume_repo();
        create_and_verify_signed_tag(&ctx, "wrong-target", "fixture").expect("sign tag");
        fs::write(ctx.repo_root.join("second"), "second").expect("write second");
        git_in(&ctx.repo_root, &["add", "second"]);
        git_in(&ctx.repo_root, &["commit", "-S", "-m", "second"]);
        let new_commit = git_in(&ctx.repo_root, &["rev-parse", "HEAD"]);
        assert!(ensure_resumable_signed_tag(&ctx, "wrong-target", new_commit.trim()).is_err());
        assert!(ensure_resumable_signed_tag(&ctx, "must-not-create", commit.as_str()).is_err());
        assert!(
            git_in(&ctx.repo_root, &["tag", "--list", "must-not-create"])
                .trim()
                .is_empty()
        );
        create_and_verify_signed_tag(&ctx, "untrusted", "fixture").expect("sign tag");
        let allowed = git_in(&ctx.repo_root, &["config", "gpg.ssh.allowedSignersFile"]);
        fs::write(allowed.trim(), "").expect("remove fixture signer from trust store");
        let head = git_in(&ctx.repo_root, &["rev-parse", "HEAD"]);
        assert!(ensure_resumable_signed_tag(&ctx, "untrusted", head.trim()).is_err());
    }

    #[test]
    fn resumable_trigger_is_stable_and_accepts_its_existing_signed_target() {
        let (_temp, ctx, commit) = signed_resume_repo();
        let component = "rule-packs/trash-guides-scoring-pack/v1.2.3";
        let first = resumable_release_trigger(&ctx, component, &commit).expect("first trigger");
        let second = resumable_release_trigger(&ctx, component, &commit).expect("second trigger");
        assert_eq!(first, second);
        assert!(first.starts_with(&repo_release_tag_prefix()));
        assert!(first.contains(&component.replace('/', "_")));
        assert!(
            !first
                .strip_prefix(&repo_release_tag_prefix())
                .unwrap()
                .contains('/')
        );
        assert!(ensure_resumable_signed_tag(&ctx, &first, &commit).expect("create trigger"));
        assert_eq!(
            release_trigger_components(&ctx, &first).expect("read trigger components"),
            Some(Vec::new())
        );
        assert_eq!(
            existing_release_trigger_for_commit(&ctx, &commit).expect("find trigger"),
            Some(first)
        );
    }

    #[test]
    fn resumed_plugin_component_must_be_newer_than_its_other_releases() {
        let component = |version: &str| ReleaseComponent {
            plugin_id: "cardigann-engine".to_string(),
            version: Version::parse(version).unwrap(),
            commit: "0".repeat(40),
            tag_name: official_plugin_release_tag("cardigann-engine", version),
        };
        let tags = "plugins-v3/cardigann-engine/v0.4.1\nplugins-v3/cardigann-engine/v0.4.2\nplugins-v3/newznab/v9.0.0\n";
        // Its own tag (an interrupted earlier attempt) does not block it.
        resumed_plugin_component_is_publishable(&component("0.4.2"), tags).expect("own tag");
        resumed_plugin_component_is_publishable(&component("0.4.3"), tags).expect("newer");
        for stale in ["0.4.1", "0.4.0"] {
            let error = resumed_plugin_component_is_publishable(&component(stale), tags)
                .expect_err("an older or already superseded version must not publish");
            assert!(error.to_string().contains("not newer"), "{error}");
        }
    }

    #[test]
    fn resumed_plugin_release_converges_on_one_trigger_listing_its_component() {
        let (_temp, ctx, commit) = signed_resume_repo();
        let component = ReleaseComponent {
            plugin_id: "cardigann-engine".to_string(),
            version: Version::parse("0.4.2").unwrap(),
            commit: commit.clone(),
            tag_name: "plugins-v3/cardigann-engine/v0.4.2".to_string(),
        };
        let tag = component.tag_name.clone();
        resume_signed_tags(&ctx, &tag, std::slice::from_ref(&component), &commit)
            .expect("first publication");
        let trigger = existing_release_trigger_for_commit(&ctx, &commit)
            .expect("find trigger")
            .expect("trigger created");
        assert_eq!(
            release_trigger_components(&ctx, &trigger).expect("trigger components"),
            Some(vec![(tag.clone(), commit.clone())])
        );
        assert!(remote_tag_exists(&ctx, &tag).expect("component pushed"));
        assert!(remote_tag_exists(&ctx, &trigger).expect("trigger pushed"));
        let objects = |ctx: &TaskContext| {
            git_capture(ctx, &["ls-remote", "--tags", "origin"]).expect("remote tags")
        };
        let before = objects(&ctx);

        // A rerun reuses the same signed objects and creates nothing new.
        resume_signed_tags(&ctx, &tag, std::slice::from_ref(&component), &commit)
            .expect("idempotent rerun");
        assert_eq!(objects(&ctx), before);

        // A different component can never be published through that trigger.
        let other = ReleaseComponent {
            version: Version::parse("0.4.3").unwrap(),
            tag_name: "plugins-v3/cardigann-engine/v0.4.3".to_string(),
            ..component
        };
        let error = resume_signed_tags(&ctx, &other.tag_name.clone(), &[other], &commit)
            .expect_err("trigger lists a different component");
        assert!(
            error.to_string().contains("does not list exactly"),
            "{error}"
        );
        assert!(
            git_capture(
                &ctx,
                &["tag", "--list", "plugins-v3/cardigann-engine/v0.4.3"]
            )
            .expect("list tags")
            .trim()
            .is_empty()
        );
    }

    #[test]
    fn resumable_trigger_rejects_legacy_metadata_without_replacing_the_tag() {
        let (_temp, ctx, commit) = signed_resume_repo();
        let tag =
            resumable_release_trigger(&ctx, "rule-packs/seadex-scoring-pack/v1.0.22", &commit)
                .expect("trigger name");
        create_and_verify_signed_tag(&ctx, &tag, "legacy trigger").expect("sign legacy trigger");
        let object = git_capture(&ctx, &["rev-parse", &tag]).expect("tag object");
        let error = existing_release_trigger_for_commit(&ctx, &commit)
            .expect_err("legacy trigger must not appear resumable");
        assert!(error.to_string().contains("workflow_dispatch"));
        assert_eq!(git_capture(&ctx, &["rev-parse", &tag]).unwrap(), object);
    }

    fn write_community_v3_manifest(ctx: &TaskContext, contents: &str) {
        let path = ctx.path(COMMUNITY_CATALOG_V3_MANIFEST);
        fs::create_dir_all(path.parent().expect("manifest has parent")).expect("create catalog");
        fs::write(path, contents).expect("write community manifest");
    }

    #[test]
    fn community_catalog_v3_toml_parses_approved_sources() {
        let (_dir, ctx) = temp_task_context();
        write_community_v3_manifest(
            &ctx,
            r#"
[[plugins]]
id = "subdl-community"
github_repository = "https://github.com/example/subdl-community"
support_tier = "verified_community"
"#,
        );

        let sources =
            load_community_catalog_v3_sources(&ctx).expect("community sources should parse");

        assert_eq!(
            sources,
            vec![CatalogV3CommunitySource {
                id: "subdl-community".to_string(),
                github_repository: "example/subdl-community".to_string(),
                support_tier: "verified_community".to_string(),
            }]
        );
    }

    #[test]
    fn community_catalog_v3_toml_rejects_duplicate_ids() {
        let (_dir, ctx) = temp_task_context();
        write_community_v3_manifest(
            &ctx,
            r#"
[[plugins]]
id = "subdl-community"
github_repository = "example/subdl-community"
support_tier = "verified_community"

[[plugins]]
id = "subdl-community"
github_repository = "example/subdl-community-fork"
support_tier = "verified_community"
"#,
        );

        let error = load_community_catalog_v3_sources(&ctx)
            .expect_err("duplicate community ids should fail");

        assert!(
            error
                .to_string()
                .contains("duplicate community catalog-v3 plugin id subdl-community")
        );
    }

    #[test]
    fn catalog_v3_serializes_community_sources_from_toml() {
        let (_dir, ctx) = temp_task_context();
        write_community_v3_manifest(
            &ctx,
            r#"
[[plugins]]
id = "subdl-community"
github_repository = "example/subdl-community"
support_tier = "verified_community"
"#,
        );

        let catalog = CatalogV3 {
            schema_version: CATALOG_V3_SCHEMA.to_string(),
            catalog_version: 1,
            plugins: Vec::new(),
            community_sources: load_community_catalog_v3_sources(&ctx).unwrap(),
            rule_packs: Vec::new(),
        };

        validate_catalog_v3(&catalog).expect("catalog with community sources should validate");
        let json = serde_json::to_value(&catalog).expect("catalog should serialize");

        assert_eq!(
            json["community_sources"][0]["id"].as_str(),
            Some("subdl-community")
        );
        assert_eq!(
            json["community_sources"][0]["github_repository"].as_str(),
            Some("example/subdl-community")
        );
        assert_eq!(
            json["community_sources"][0]["support_tier"].as_str(),
            Some("verified_community")
        );
    }

    #[test]
    fn libfvad_vendor_metadata_matches_ffmpeg_style_keys() {
        let metadata = render_vendor_metadata(
            "https://github.com/dpirch/libfvad.git",
            "532ab666c20d3cfda38bca63abbb0f152706c369",
            "2024-01-02",
        );

        assert!(metadata.contains("repository=https://github.com/dpirch/libfvad.git\n"));
        assert!(metadata.contains("commit=532ab666c20d3cfda38bca63abbb0f152706c369\n"));
        assert!(metadata.contains("revision=git-532ab666c20d3cfda38bca63abbb0f152706c369\n"));
        assert!(metadata.contains("source_date=2024-01-02\n"));
    }

    #[test]
    fn libfvad_upstream_metadata_documents_vad_vendor_scope() {
        let metadata = render_libfvad_upstream_metadata(
            "https://github.com/dpirch/libfvad.git",
            "532ab666c20d3cfda38bca63abbb0f152706c369",
            "2024-01-02",
        );

        assert!(metadata.contains("# libfvad Source Snapshot"));
        assert!(metadata.contains("WebRTC voice activity detection"));
        assert!(metadata.contains("BSD-3-Clause"));
        assert!(metadata.contains("PATENTS"));
    }

    #[test]
    fn libfvad_vendor_archive_keeps_only_required_source_paths() {
        assert_eq!(
            LIBFVAD_VENDOR_PATHS,
            &[
                "AUTHORS",
                "LICENSE",
                "PATENTS",
                "README.md",
                "include",
                "src"
            ]
        );
    }

    /// Scryer refuses a plugin whose SDK floor is below what a capability it
    /// declares needs, so such a plugin is not packaged.
    #[test]
    fn validate_descriptor_contract_refuses_a_floor_below_a_declared_capability() {
        let descriptor = |minor| PluginDescriptor {
            id: "held".to_string(),
            name: "Held".to_string(),
            version: "1.0.0".to_string(),
            sdk_version: "3.24.0".to_string(),
            sdk_constraint: scryer_plugin_sdk::sdk_constraint_since(3, minor),
            socket_permissions: vec![],
            settings: vec![],
            provider: ProviderDescriptor::Notification(NotificationDescriptor {
                provider_type: "held".to_string(),
                provider_aliases: vec![],
                config_fields: vec![],
                default_base_url: None,
                allowed_hosts: vec![],
                capabilities: NotificationCapabilities {
                    host_held_payload: true,
                    ..NotificationCapabilities::default()
                },
            }),
        };
        validate_descriptor_contract(&descriptor(24)).expect("the floor has held payloads");
        let refusal = validate_descriptor_contract(&descriptor(18))
            .expect_err("the floor is too low")
            .to_string();
        assert!(refusal.contains("host_held_payload"), "{refusal}");
    }

    #[test]
    fn validate_descriptor_contract_accepts_older_published_sdk_line() {
        let descriptor = PluginDescriptor {
            id: "qbittorrent".to_string(),
            name: "qBittorrent".to_string(),
            version: "0.1.8".to_string(),
            sdk_version: "1.5.0".to_string(),
            sdk_constraint: ">=1.5.0, <1.6.0".to_string(),
            socket_permissions: vec![],
            settings: vec![],
            provider: ProviderDescriptor::Notification(NotificationDescriptor {
                provider_type: "qbittorrent-test".to_string(),
                provider_aliases: vec![],
                config_fields: vec![],
                default_base_url: None,
                allowed_hosts: vec![],
                capabilities: NotificationCapabilities::default(),
            }),
        };

        validate_descriptor_contract(&descriptor).expect("descriptor should validate");
        assert_eq!(
            plugin_descriptor_sdk_constraint(&descriptor),
            ">=1.5.0, <1.6.0"
        );
    }

    #[test]
    fn merge_catalog_plugin_entries_replaces_selected_entry_and_preserves_others() {
        let mut email = official_catalog_entry();
        email.child_catalog_url = official_plugin_child_catalog_url("email", "0.1.0");

        let mut qbittorrent = official_catalog_entry();
        qbittorrent.id = "qbittorrent".to_string();
        qbittorrent.name = "qBittorrent".to_string();
        qbittorrent.description = "Torrent download client".to_string();
        qbittorrent.provider_type = "qbittorrent".to_string();
        qbittorrent.docs_url =
            "https://github.com/scryer-media/scryer-plugins/tree/main/download_clients/qbittorrent"
                .to_string();
        qbittorrent.source_repo = qbittorrent.docs_url.clone();
        qbittorrent.child_catalog_url = official_plugin_child_catalog_url("qbittorrent", "0.1.6");

        let mut qbittorrent_updated = qbittorrent.clone();
        qbittorrent_updated.child_catalog_url =
            official_plugin_child_catalog_url("qbittorrent", "0.1.7");

        let merged = merge_catalog_plugin_entries(
            vec![qbittorrent, email.clone()],
            vec![qbittorrent_updated.clone()],
        );

        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0].id, "email");
        assert_eq!(merged[0].child_catalog_url, email.child_catalog_url);
        assert_eq!(merged[1].id, "qbittorrent");
        assert_eq!(
            merged[1].child_catalog_url,
            qbittorrent_updated.child_catalog_url
        );
    }

    #[test]
    fn merge_catalog_v3_plugin_entries_merges_releases_and_preserves_others() {
        fn test_release(version: &str, sdk_constraint: &str, bytes: u64) -> CatalogV3Release {
            CatalogV3Release {
                version: version.to_string(),
                sdk_constraint: sdk_constraint.to_string(),
                min_scryer_version: None,
                max_scryer_version: None,
                artifacts: vec![CatalogV3PluginArtifact {
                    runtime: COMPONENT_WASM_TARGET.to_string(),
                    required_features: Vec::new(),
                    wasm_digests: vec![
                        "blake3:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
                            .to_string(),
                        "shake256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
                            .to_string(),
                    ],
                    bytes,
                    url: format!(
                        "https://cdn.scryer.media/scryer/plugins-v3/email/v{version}/plugin-v3.abc123.wasm.zst"
                    ),
                    mirror_urls: vec![format!(
                        "https://github.com/scryer-media/scryer-plugins/releases/download/plugins-v3%2Femail%2Fv{version}/plugin-v3.abc123.wasm.zst"
                    )],
                    signature_url: format!(
                        "https://cdn.scryer.media/scryer/plugins-v3/email/v{version}/plugin-v3.abc123.wasm.zst.bundle.zst"
                    ),
                    signature_mirror_urls: vec![format!(
                        "https://github.com/scryer-media/scryer-plugins/releases/download/plugins-v3%2Femail%2Fv{version}/plugin-v3.abc123.wasm.zst.bundle.zst"
                    )],
                    digests: vec![
                        "blake3:cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc"
                            .to_string(),
                        "shake256:dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd"
                            .to_string(),
                    ],
                }],
            }
        }

        let email = CatalogV3PluginEntry {
            id: "email".to_string(),
            name: "Email".to_string(),
            description: "Email notifications".to_string(),
            plugin_type: "notification".to_string(),
            provider_type: "email".to_string(),
            publisher: "scryer".to_string(),
            support_tier: "official".to_string(),
            status: PluginCatalogStatus::Active,
            docs_url:
                "https://github.com/scryer-media/scryer-plugins/tree/main/notifications/email"
                    .to_string(),
            source_repo:
                "https://github.com/scryer-media/scryer-plugins/tree/main/notifications/email"
                    .to_string(),
            required_signer: official_required_signer(),
            releases: vec![test_release("0.1.0", "^1.6.0", 1234)],
        };
        let mut subdl = email.clone();
        subdl.id = "subdl".to_string();
        subdl.provider_type = "subdl".to_string();
        subdl.name = "Subdl".to_string();

        let mut subdl_updated = subdl.clone();
        subdl_updated.status = PluginCatalogStatus::Beta;
        subdl_updated.releases = vec![
            test_release("0.2.0", "^3.2.0", 5678),
            test_release("0.1.0", "^3.0.0", 4321),
        ];

        let merged = merge_catalog_v3_plugin_entries(
            vec![subdl, email.clone()],
            vec![subdl_updated.clone()],
        );

        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0].id, "email");
        assert_eq!(merged[1].id, "subdl");
        assert_eq!(merged[1].status, PluginCatalogStatus::Beta);
        assert_eq!(
            merged[1]
                .releases
                .iter()
                .map(|release| release.version.as_str())
                .collect::<Vec<_>>(),
            vec!["0.2.0", "0.1.0"]
        );
        assert_eq!(merged[1].releases[1].sdk_constraint, "^3.0.0");
        assert_eq!(merged[1].releases[1].artifacts[0].bytes, 4321);

        let mut subdl_older_update = merged[1].clone();
        subdl_older_update.status = PluginCatalogStatus::Active;
        subdl_older_update.releases = vec![test_release("0.1.0", "^3.0.0", 4321)];
        let merged_older_update =
            merge_catalog_v3_plugin_entries(vec![merged[1].clone()], vec![subdl_older_update]);

        assert_eq!(merged_older_update[0].status, PluginCatalogStatus::Beta);
        assert_eq!(
            merged_older_update[0]
                .releases
                .iter()
                .map(|release| release.version.as_str())
                .collect::<Vec<_>>(),
            vec!["0.2.0", "0.1.0"]
        );
    }

    #[test]
    fn catalog_v3_release_constraints_apply_a_generic_maximum_version() {
        let (_dir, ctx) = temp_task_context();
        fs::write(
            ctx.path(CATALOG_V3_RELEASE_CONSTRAINTS),
            r#"{
  "release_constraints": [
    {
      "plugin_id": "mediabrowser",
      "version": "0.1.2",
      "max_scryer_version": "0.18.11"
    }
  ]
}"#,
        )
        .expect("write release constraints");
        let mut plugins = vec![catalog_v3_test_entry(
            "mediabrowser",
            PluginCatalogStatus::Beta,
            vec![catalog_v3_test_release(
                "mediabrowser",
                "0.1.2",
                ">=3.0.0, <4.0.0",
                Some("0.17.0"),
            )],
        )];

        apply_catalog_v3_release_constraints(&ctx, &mut plugins).expect("constraint should apply");

        assert_eq!(
            plugins[0].releases[0].max_scryer_version.as_deref(),
            Some("0.18.11")
        );
    }

    #[test]
    fn catalog_v3_validation_rejects_an_inverted_scryer_version_range() {
        let mut release =
            catalog_v3_test_release("mediabrowser", "0.1.2", ">=3.0.0, <4.0.0", Some("0.18.12"));
        release.max_scryer_version = Some("0.18.11".to_string());
        let entry = catalog_v3_test_entry("mediabrowser", PluginCatalogStatus::Beta, vec![release]);

        let error = validate_catalog_v3_plugin_entry(&entry)
            .expect_err("inverted version range should fail");

        assert!(error.to_string().contains("must not exceed"));
    }

    #[test]
    fn catalog_v3_preservation_rejects_dropped_existing_release() {
        let existing = catalog_v3_test_catalog(vec![catalog_v3_test_entry(
            "email",
            PluginCatalogStatus::Active,
            vec![
                catalog_v3_test_release("email", "0.1.12", ">=3.2.0, <4.0.0", Some("0.17.0")),
                catalog_v3_test_release("email", "0.1.11", ">=3.0.0, <4.0.0", Some("0.16.0")),
            ],
        )]);
        let candidate = catalog_v3_test_catalog(vec![catalog_v3_test_entry(
            "email",
            PluginCatalogStatus::Active,
            vec![catalog_v3_test_release(
                "email",
                "0.1.12",
                ">=3.2.0, <4.0.0",
                Some("0.17.0"),
            )],
        )]);

        let error = validate_catalog_v3_preserves_existing_releases(
            &existing,
            &candidate,
            &BTreeSet::new(),
        )
        .expect_err("dropped historical release should fail");

        assert!(error.to_string().contains("email@0.1.11"));
    }

    #[test]
    fn catalog_v3_preservation_allows_explicit_release_removal() {
        let existing = catalog_v3_test_catalog(vec![catalog_v3_test_entry(
            "email",
            PluginCatalogStatus::Active,
            vec![
                catalog_v3_test_release("email", "0.1.12", ">=3.2.0, <4.0.0", Some("0.17.0")),
                catalog_v3_test_release("email", "0.1.11", ">=3.0.0, <4.0.0", Some("0.16.0")),
            ],
        )]);
        let candidate = catalog_v3_test_catalog(vec![catalog_v3_test_entry(
            "email",
            PluginCatalogStatus::Active,
            vec![catalog_v3_test_release(
                "email",
                "0.1.12",
                ">=3.2.0, <4.0.0",
                Some("0.17.0"),
            )],
        )]);
        let allowed = BTreeSet::from([parse_catalog_v3_release_key("email@0.1.11").unwrap()]);

        validate_catalog_v3_preserves_existing_releases(&existing, &candidate, &allowed)
            .expect("explicit release removal should pass");
    }

    #[test]
    fn catalog_v3_merge_preserves_plex_beta_compatible_history() {
        let plex_compatible = catalog_v3_test_entry(
            "plex",
            PluginCatalogStatus::Beta,
            vec![catalog_v3_test_release(
                "plex",
                "0.1.6",
                ">=3.0.0, <4.0.0",
                Some("0.16.1"),
            )],
        );
        let plex_current = catalog_v3_test_entry(
            "plex",
            PluginCatalogStatus::Beta,
            vec![catalog_v3_test_release(
                "plex",
                "0.1.8",
                ">=3.2.0, <4.0.0",
                Some("0.17.0"),
            )],
        );

        let merged = merge_catalog_v3_plugin_entries(vec![plex_compatible], vec![plex_current]);

        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].status, PluginCatalogStatus::Beta);
        assert_eq!(
            merged[0]
                .releases
                .iter()
                .map(|release| release.version.as_str())
                .collect::<Vec<_>>(),
            vec!["0.1.8", "0.1.6"]
        );
        assert_eq!(
            merged[0].releases[1].min_scryer_version.as_deref(),
            Some("0.16.1")
        );
    }

    #[test]
    fn plugin_artifact_lane_file_names_do_not_overlap() {
        let baseline = WasmFeatureSet::baseline();
        let simd = WasmFeatureSet::new(vec![
            WasmRequiredFeature::Simd128,
            WasmRequiredFeature::RelaxedSimd,
        ]);

        assert_eq!(
            plugin_variant_logical_file_name(&baseline, PluginArtifactLane::V2, "zst"),
            "plugin.wasm.zst"
        );
        assert_eq!(
            plugin_variant_logical_file_name(&baseline, PluginArtifactLane::V3, "zst"),
            "plugin-v3.wasm.zst"
        );
        assert_eq!(
            plugin_variant_logical_file_name(&simd, PluginArtifactLane::V2, "br"),
            "plugin-simd128-relaxed-simd.wasm.br"
        );
        assert_eq!(
            plugin_variant_logical_file_name(&simd, PluginArtifactLane::V3, "br"),
            "plugin-v3-simd128-relaxed-simd.wasm.br"
        );
    }

    #[test]
    fn catalog_v3_validation_rejects_v2_release_lane_urls() {
        let mut entry = catalog_v3_plugin_entry(
            &local_plugin(),
            vec![CatalogV3Release {
                version: "0.1.0".to_string(),
                sdk_constraint: "^1.6.0".to_string(),
                min_scryer_version: None,
                max_scryer_version: None,
                artifacts: vec![CatalogV3PluginArtifact {
                    runtime: COMPONENT_WASM_TARGET.to_string(),
                    required_features: Vec::new(),
                    wasm_digests: vec![
                        "blake3:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
                            .to_string(),
                    ],
                    bytes: 1234,
                    url: "https://cdn.scryer.media/scryer/plugins/email/v0.1.0/plugin.abc.wasm.zst"
                        .to_string(),
                    mirror_urls: vec![
                        "https://github.com/scryer-media/scryer-plugins/releases/download/plugins%2Femail%2Fv0.1.0/plugin.abc.wasm.zst".to_string(),
                    ],
                    signature_url: "https://cdn.scryer.media/scryer/plugins/email/v0.1.0/plugin.abc.wasm.zst.bundle.zst"
                        .to_string(),
                    signature_mirror_urls: Vec::new(),
                    digests: vec![
                        "blake3:cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc"
                            .to_string(),
                    ],
                }],
            }],
        );

        let error = validate_catalog_v3_plugin_entry(&entry)
            .expect_err("catalog-v3 should reject v2 lane URLs");
        assert!(error.to_string().contains("plugins-v3 lane"));

        entry.releases[0].artifacts[0].url =
            "https://cdn.scryer.media/scryer/plugins-v3/email/v0.1.0/plugin-v3.abc.wasm.zst"
                .to_string();
        entry.releases[0].artifacts[0].signature_url =
            "https://cdn.scryer.media/scryer/plugins-v3/email/v0.1.0/plugin-v3.abc.wasm.zst.bundle.zst"
                .to_string();
        entry.releases[0].artifacts[0].mirror_urls = vec![
            "https://github.com/scryer-media/scryer-plugins/releases/download/plugins-v3%2Femail%2Fv0.1.0/plugin-v3.abc.wasm.zst".to_string(),
        ];

        validate_catalog_v3_plugin_entry(&entry).expect("catalog-v3 should accept v3 lane URLs");
    }

    #[test]
    fn release_tag_version_accepts_new_and_legacy_tag_families() {
        assert_eq!(
            release_tag_version("email", "plugins/email/v1.2.3"),
            Some(Version::new(1, 2, 3))
        );
        assert_eq!(
            release_tag_version("email", "plugins-v3/email/v1.2.3"),
            Some(Version::new(1, 2, 3))
        );
        assert_eq!(
            release_tag_version("email", "email-v1.2.3"),
            Some(Version::new(1, 2, 3))
        );
        assert_eq!(release_tag_version("email", "plugins/other/v1.2.3"), None);
        assert_eq!(
            release_tag_version("email", "plugins/release/1746226197-f74cd0e"),
            None
        );
    }

    #[test]
    fn official_release_tag_defaults_to_existing_v3_lane() {
        assert_eq!(
            official_plugin_release_tag("email", "1.2.3"),
            "plugins-v3/email/v1.2.3"
        );
        assert_eq!(repo_release_tag_prefix(), "plugins-v3/release/");
    }

    #[test]
    fn path_is_under_treats_exact_or_child_path_as_plugin_specific() {
        assert!(path_is_under("notifications/email", "notifications/email"));
        assert!(path_is_under(
            "notifications/email/src/lib.rs",
            "notifications/email"
        ));
        assert!(!path_is_under(
            "notifications/emailer/src/lib.rs",
            "notifications/email"
        ));
    }

    #[test]
    fn distribution_base_url_only_manifest_diff_is_not_release_relevant() {
        let diff = r#"diff --git a/notifications/email/Cargo.toml b/notifications/email/Cargo.toml
index 1234567..89abcde 100644
--- a/notifications/email/Cargo.toml
+++ b/notifications/email/Cargo.toml
@@ -15 +14,0 @@ source_repo = "https://github.com/scryer-media/scryer-plugins/tree/main/notifications/email"
-distribution_base_url = "https://cdn.scryer.media/scryer/plugins-v3/email"
"#;

        assert!(diff_only_touches_distribution_base_url(diff));
    }

    #[test]
    fn manifest_diff_with_real_compatibility_change_is_release_relevant() {
        let diff = r#"diff --git a/notifications/plex/Cargo.toml b/notifications/plex/Cargo.toml
index 1234567..89abcde 100644
--- a/notifications/plex/Cargo.toml
+++ b/notifications/plex/Cargo.toml
@@ -12,2 +12 @@ catalog_versions = ["v3"]
-min_scryer_version = "0.16.0"
-distribution_base_url = "https://cdn.scryer.media/scryer/plugins-v3/plex"
+min_scryer_version = "0.16.1"
"#;

        assert!(!diff_only_touches_distribution_base_url(diff));
    }

    #[test]
    fn local_path_dependency_dirs_normalizes_repo_relative_dependencies() {
        let (_dir, ctx) = temp_task_context();
        let plugin_dir = ctx.path("indexers/aninzb");
        fs::create_dir_all(&plugin_dir).expect("create plugin dir");
        let manifest = plugin_dir.join("Cargo.toml");
        fs::write(
            &manifest,
            r#"[package]
name = "aninzb"
version = "0.1.0"
edition = "2021"

[dependencies]
newznab-common = { path = "../newznab-common" }
serde_json = "1"

[build-dependencies]
local-build = { path = "../../build-support/local-build" }

[target.'cfg(target_arch = "wasm32")'.dependencies]
wasm-shared = { path = "../wasm-shared" }
"#,
        )
        .expect("write manifest");

        let dirs =
            local_path_dependency_dirs(&ctx, &manifest, &plugin_dir).expect("dependency dirs");

        assert!(dirs.contains("indexers/newznab-common"));
        assert!(dirs.contains("build-support/local-build"));
        assert!(dirs.contains("indexers/wasm-shared"));
    }

    #[test]
    fn plugin_manifest_metadata_reads_official_fields_and_distribution_override() {
        let manifest = write_temp_manifest(
            r#"[package]
name = "email-notification"
version = "0.1.0"
edition = "2021"
license = "GPL-3.0-only"
description = "Email notifications"

[package.metadata.scryer]
official = true
plugin_id = "email"
status = "beta"
catalog_versions = ["v3"]
feature_sets = [{ required_features = [] }, { required_features = ["simd128", "relaxed-simd"] }]
docs_url = "https://github.com/scryer-media/scryer-plugins/tree/main/notifications/email"
source_repo = "https://github.com/scryer-media/scryer-plugins/tree/main/notifications/email"
distribution_base_url = "https://cdn.scryer.media/scryer/plugins-v3/email"
min_scryer_version = "1.4.0"
"#,
        );

        let metadata = plugin_manifest_metadata(manifest.path()).expect("read manifest metadata");

        assert_eq!(metadata.description, "Email notifications");
        assert!(metadata.official);
        assert_eq!(metadata.plugin_id.as_deref(), Some("email"));
        assert_eq!(metadata.status, PluginCatalogStatus::Beta);
        assert_eq!(
            metadata.catalog_versions,
            BTreeSet::from([CatalogVersion::V3])
        );
        assert_eq!(
            metadata.feature_sets,
            vec![
                WasmFeatureSet::baseline(),
                WasmFeatureSet::new(vec![
                    WasmRequiredFeature::Simd128,
                    WasmRequiredFeature::RelaxedSimd,
                ]),
            ]
        );
        assert_eq!(
            metadata.docs_url.as_deref(),
            Some("https://github.com/scryer-media/scryer-plugins/tree/main/notifications/email")
        );
        assert_eq!(
            metadata.source_repo.as_deref(),
            Some("https://github.com/scryer-media/scryer-plugins/tree/main/notifications/email")
        );
        assert_eq!(
            metadata.distribution_base_url.as_deref(),
            Some("https://cdn.scryer.media/scryer/plugins-v3/email")
        );
        assert_eq!(
            plugin_distribution_base_url(
                metadata.distribution_base_url.as_deref(),
                "email",
                "https://example.invalid/scryer",
            ),
            "https://cdn.scryer.media/scryer/plugins-v3/email"
        );
        assert_eq!(metadata.min_scryer_version.as_deref(), Some("1.4.0"));
    }

    #[test]
    fn plugin_manifest_metadata_rejects_unknown_feature_set_key() {
        let manifest = write_temp_manifest(
            r#"[package]
name = "email-notification"
version = "0.1.0"
edition = "2021"
license = "GPL-3.0-only"
description = "Email notifications"

[package.metadata.scryer]
official = true
plugin_id = "email"
catalog_versions = ["v3"]
feature_sets = [{ required_features = [], wasm_opt = "speed" }]
docs_url = "https://github.com/scryer-media/scryer-plugins/tree/main/notifications/email"
source_repo = "https://github.com/scryer-media/scryer-plugins/tree/main/notifications/email"
distribution_base_url = "https://cdn.scryer.media/scryer/plugins-v3/email"
"#,
        );

        let error = plugin_manifest_metadata(manifest.path()).expect_err("unknown key should fail");

        assert!(
            error
                .to_string()
                .contains("found unsupported key 'wasm_opt'"),
            "{error}"
        );
    }

    #[test]
    fn plugin_manifest_metadata_dedupes_equivalent_duplicate_feature_sets() {
        let manifest = write_temp_manifest(
            r#"[package]
name = "email-notification"
version = "0.1.0"
edition = "2021"
license = "GPL-3.0-only"
description = "Email notifications"

[package.metadata.scryer]
official = true
plugin_id = "email"
catalog_versions = ["v3"]
feature_sets = [
    { required_features = [] },
    { required_features = [] },
]
docs_url = "https://github.com/scryer-media/scryer-plugins/tree/main/notifications/email"
source_repo = "https://github.com/scryer-media/scryer-plugins/tree/main/notifications/email"
distribution_base_url = "https://cdn.scryer.media/scryer/plugins-v3/email"
"#,
        );

        let metadata = plugin_manifest_metadata(manifest.path()).expect("read manifest metadata");

        assert_eq!(metadata.feature_sets, vec![WasmFeatureSet::baseline()]);
    }

    #[test]
    fn plugin_distribution_base_url_defaults_to_first_party_v3_lane() {
        let manifest = write_temp_manifest(
            r#"[package]
name = "email-notification"
version = "0.1.0"
edition = "2021"
license = "GPL-3.0-only"
description = "Email notifications"

[package.metadata.scryer]
official = true
plugin_id = "email"
docs_url = "https://github.com/scryer-media/scryer-plugins/tree/main/notifications/email"
source_repo = "https://github.com/scryer-media/scryer-plugins/tree/main/notifications/email"
"#,
        );

        let metadata = plugin_manifest_metadata(manifest.path()).expect("read manifest metadata");

        assert_eq!(metadata.distribution_base_url, None);
        assert_eq!(
            plugin_distribution_base_url(
                metadata.distribution_base_url.as_deref(),
                "email",
                "https://cdn.scryer.media/scryer/",
            ),
            "https://cdn.scryer.media/scryer/plugins-v3/email"
        );
    }

    #[test]
    fn plugin_manifest_metadata_requires_explicit_official_marker() {
        let manifest = write_temp_manifest(
            r#"[package]
name = "whisper-subtitle-provider"
version = "0.1.0"
edition = "2021"
license = "GPL-3.0-only"
"#,
        );

        let error = plugin_manifest_metadata(manifest.path()).expect_err("missing marker");

        assert!(
            error
                .to_string()
                .contains("package.metadata.scryer.official")
        );
    }

    #[test]
    fn validate_digest_string_accepts_blake3_and_shake256() {
        validate_digest_string(
            "digest",
            "blake3:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        )
        .expect("blake3 should validate");
        validate_digest_string(
            "digest",
            "shake256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
        )
        .expect("shake256 should validate");
    }

    #[test]
    fn validate_digest_string_rejects_unknown_algorithm() {
        let error =
            validate_digest_string("digest", "sha256:abcd").expect_err("digest should fail");

        assert!(error.to_string().contains("unsupported digest algorithm"));
    }

    #[test]
    fn plugin_manifest_metadata_requires_description_for_official_plugins() {
        let manifest = write_temp_manifest(
            r#"[package]
name = "email-notification"
version = "0.1.0"
edition = "2021"
license = "GPL-3.0-only"

[package.metadata.scryer]
official = true
plugin_id = "email"
docs_url = "https://github.com/scryer-media/scryer-plugins/tree/main/notifications/email"
source_repo = "https://github.com/scryer-media/scryer-plugins/tree/main/notifications/email"
distribution_base_url = "https://cdn.scryer.media/scryer/plugins-v3/email"
"#,
        );

        let error =
            plugin_manifest_metadata(manifest.path()).expect_err("missing description should fail");

        assert!(error.to_string().contains("package.description"));
    }

    #[test]
    fn plugin_manifest_metadata_defaults_status_to_active() {
        let manifest = write_temp_manifest(
            r#"[package]
name = "email-notification"
version = "0.1.0"
edition = "2021"
license = "GPL-3.0-only"
description = "Email notifications"

[package.metadata.scryer]
official = true
plugin_id = "email"
docs_url = "https://github.com/scryer-media/scryer-plugins/tree/main/notifications/email"
source_repo = "https://github.com/scryer-media/scryer-plugins/tree/main/notifications/email"
distribution_base_url = "https://cdn.scryer.media/scryer/plugins-v3/email"
"#,
        );

        let metadata = plugin_manifest_metadata(manifest.path()).expect("status should default");

        assert_eq!(metadata.status, PluginCatalogStatus::Active);
        assert_eq!(metadata.catalog_versions, default_catalog_versions());
        assert_eq!(metadata.feature_sets, default_feature_sets());
        assert_eq!(metadata.min_scryer_version, None);
    }

    #[test]
    fn plugin_manifest_metadata_rejects_invalid_min_scryer_version() {
        let manifest = write_temp_manifest(
            r#"[package]
name = "email-notification"
version = "0.1.0"
edition = "2021"
license = "GPL-3.0-only"
description = "Email notifications"

[package.metadata.scryer]
official = true
plugin_id = "email"
docs_url = "https://github.com/scryer-media/scryer-plugins/tree/main/notifications/email"
source_repo = "https://github.com/scryer-media/scryer-plugins/tree/main/notifications/email"
distribution_base_url = "https://cdn.scryer.media/scryer/plugins-v3/email"
min_scryer_version = "soon"
"#,
        );

        let error =
            plugin_manifest_metadata(manifest.path()).expect_err("min_scryer_version should fail");

        assert!(error.to_string().contains("min_scryer_version"));
    }

    #[test]
    fn plugin_manifest_metadata_rejects_unknown_status() {
        let manifest = write_temp_manifest(
            r#"[package]
name = "email-notification"
version = "0.1.0"
edition = "2021"
license = "GPL-3.0-only"
description = "Email notifications"

[package.metadata.scryer]
official = true
plugin_id = "email"
status = "preview"
"#,
        );

        let error = plugin_manifest_metadata(manifest.path()).expect_err("status should fail");

        assert!(
            error
                .to_string()
                .contains("unsupported package.metadata.scryer.status")
        );
    }

    #[test]
    fn plugin_manifest_metadata_rejects_unknown_catalog_version() {
        let manifest = write_temp_manifest(
            r#"[package]
name = "email-notification"
version = "0.1.0"
edition = "2021"
license = "GPL-3.0-only"
description = "Email notifications"

[package.metadata.scryer]
official = true
plugin_id = "email"
catalog_versions = ["v4"]
"#,
        );

        let error =
            plugin_manifest_metadata(manifest.path()).expect_err("catalog_versions should fail");

        assert!(
            error
                .to_string()
                .contains("unsupported package.metadata.scryer.catalog_versions")
        );
    }

    #[test]
    fn plugin_manifest_metadata_rejects_unknown_wasm_required_feature() {
        let manifest = write_temp_manifest(
            r#"[package]
name = "email-notification"
version = "0.1.0"
edition = "2021"
license = "GPL-3.0-only"
description = "Email notifications"

[package.metadata.scryer]
official = true
plugin_id = "email"
catalog_versions = ["v3"]
feature_sets = [{ required_features = ["threads"] }]
docs_url = "https://github.com/scryer-media/scryer-plugins/tree/main/notifications/email"
source_repo = "https://github.com/scryer-media/scryer-plugins/tree/main/notifications/email"
distribution_base_url = "https://cdn.scryer.media/scryer/plugins-v3/email"
"#,
        );

        let error =
            plugin_manifest_metadata(manifest.path()).expect_err("wasm features should fail");

        assert!(
            error
                .to_string()
                .contains("package.metadata.scryer.feature_sets")
        );
    }

    #[test]
    fn plugin_manifest_metadata_rejects_retired_v2_catalog_versions() {
        let manifest = write_temp_manifest(
            r#"[package]
name = "email-notification"
version = "0.1.0"
edition = "2021"
license = "GPL-3.0-only"
description = "Email notifications"

[package.metadata.scryer]
official = true
plugin_id = "email"
catalog_versions = ["v2", "v3"]
feature_sets = [{ required_features = ["simd128"] }]
docs_url = "https://github.com/scryer-media/scryer-plugins/tree/main/notifications/email"
source_repo = "https://github.com/scryer-media/scryer-plugins/tree/main/notifications/email"
distribution_base_url = "https://cdn.scryer.media/scryer/plugins-v3/email"
"#,
        );

        let error =
            plugin_manifest_metadata(manifest.path()).expect_err("v2 catalog metadata should fail");

        assert!(
            error
                .to_string()
                .contains("catalog-v2 publishing is retired")
        );
    }

    #[test]
    fn plugin_manifest_metadata_rejects_retired_v2_only_catalog_version() {
        let manifest = write_temp_manifest(
            r#"[package]
name = "email-notification"
version = "0.1.0"
edition = "2021"
license = "GPL-3.0-only"
description = "Email notifications"

[package.metadata.scryer]
official = true
plugin_id = "email"
catalog_versions = ["v2"]
docs_url = "https://github.com/scryer-media/scryer-plugins/tree/main/notifications/email"
source_repo = "https://github.com/scryer-media/scryer-plugins/tree/main/notifications/email"
distribution_base_url = "https://cdn.scryer.media/scryer/plugins-v3/email"
"#,
        );

        let error = plugin_manifest_metadata(manifest.path())
            .expect_err("v2-only catalog metadata should fail");

        assert!(
            error
                .to_string()
                .contains("catalog-v2 publishing is retired")
        );
    }

    #[test]
    fn plugin_manifest_metadata_rejects_relaxed_simd_without_simd128() {
        let manifest = write_temp_manifest(
            r#"[package]
name = "email-notification"
version = "0.1.0"
edition = "2021"
license = "GPL-3.0-only"
description = "Email notifications"

[package.metadata.scryer]
official = true
plugin_id = "email"
catalog_versions = ["v3"]
feature_sets = [{ required_features = ["relaxed-simd"] }]
docs_url = "https://github.com/scryer-media/scryer-plugins/tree/main/notifications/email"
source_repo = "https://github.com/scryer-media/scryer-plugins/tree/main/notifications/email"
distribution_base_url = "https://cdn.scryer.media/scryer/plugins-v3/email"
"#,
        );

        let error = plugin_manifest_metadata(manifest.path())
            .expect_err("relaxed-simd without simd128 should fail");

        assert!(error.to_string().contains("relaxed-simd requires simd128"));
    }

    #[test]
    fn child_catalog_preserves_historical_compatible_releases() {
        let catalog = child_catalog_from_local_plugin(
            &local_plugin(),
            vec![child_release("0.2.0", "^2"), child_release("0.1.0", "^1")],
        )
        .expect("child catalog");

        assert_eq!(
            catalog
                .releases
                .iter()
                .map(|release| release.version.as_str())
                .collect::<Vec<_>>(),
            vec!["0.1.0", "0.2.0"]
        );
    }

    #[test]
    fn child_catalog_rejects_same_version_with_different_manifest_url() {
        let mut duplicate = child_release("0.1.0", "^1");
        duplicate.artifact_manifest_url =
            "https://github.com/scryer-media/scryer-plugins/releases/download/plugins%2Femail%2Fv0.1.0/other.manifest.json".to_string();

        let error = child_catalog_from_local_plugin(
            &local_plugin(),
            vec![child_release("0.1.0", "^1"), duplicate],
        )
        .expect_err("duplicate manifest URL should fail");

        assert!(error.to_string().contains("multiple manifests"));
    }

    #[test]
    fn catalog_v2_supported_child_releases_drops_pre_15_history() {
        let releases = catalog_v2_supported_child_releases(vec![
            child_release("0.1.0", ">=1.3.0, <1.4.0"),
            child_release("0.2.0", ">=1.4.0, <1.5.0"),
            child_release("0.3.0", ">=1.5.0, <1.6.0"),
            child_release("0.4.0", ">=1.6.0, <1.7.0"),
        ])
        .expect("filtered child releases");

        assert_eq!(
            releases
                .iter()
                .map(|release| release.version.as_str())
                .collect::<Vec<_>>(),
            vec!["0.3.0", "0.4.0"]
        );
    }

    #[test]
    fn official_child_catalog_accepts_all_releases_on_current_sdk_line() {
        let entry = official_catalog_entry();
        let catalog = official_child_catalog(vec![
            child_release("0.1.0", ">=1.5.0, <1.6.0"),
            child_release("0.2.0", &current_sdk_constraint()),
        ]);

        validate_official_child_catalog(&catalog, &entry).expect("catalog should validate");
    }

    #[test]
    fn official_child_catalog_rejects_pre_15_release_history() {
        let entry = official_catalog_entry();
        let catalog = official_child_catalog(vec![
            child_release("0.1.0", ">=1.5.0, <1.6.0"),
            child_release("0.2.0", ">=1.4.0, <1.5.0"),
        ]);

        let error =
            validate_official_child_catalog(&catalog, &entry).expect_err("catalog should fail");

        assert!(
            error
                .to_string()
                .contains("predates the catalog-v2 base SDK")
        );
    }

    fn rule_pack_release(
        version: &str,
        min: Option<&str>,
        digest: &str,
    ) -> CatalogV3RulePackRelease {
        CatalogV3RulePackRelease {
            version: version.to_string(),
            min_scryer_version: min.map(str::to_string),
            rule_pack_digests: vec![digest.to_string()],
            rule_pack_bytes: Some(1),
            _customizable: true,
            artifacts: Vec::new(),
        }
    }

    fn rule_pack_entry(
        id: &str,
        releases: Vec<CatalogV3RulePackRelease>,
    ) -> CatalogV3RulePackEntry {
        CatalogV3RulePackEntry {
            id: id.to_string(),
            name: id.to_string(),
            description: "test".to_string(),
            author: "test".to_string(),
            releases,
        }
    }

    #[test]
    fn rule_pack_merge_preserves_history_and_orders_semver() {
        let merged = merge_catalog_v3_rule_pack_entries(
            vec![
                rule_pack_entry("other", vec![rule_pack_release("1.0.0", None, "old")]),
                rule_pack_entry("sea", vec![rule_pack_release("1.9.0", None, "nine")]),
            ],
            vec![rule_pack_entry(
                "sea",
                vec![rule_pack_release("1.10.0", Some("0.20.0"), "ten")],
            )],
        )
        .unwrap();
        assert_eq!(
            merged.iter().map(|p| p.id.as_str()).collect::<Vec<_>>(),
            vec!["other", "sea"]
        );
        assert_eq!(
            merged[1]
                .releases
                .iter()
                .map(|r| r.version.as_str())
                .collect::<Vec<_>>(),
            vec!["1.10.0", "1.9.0"]
        );
    }

    #[test]
    fn rule_pack_merge_rejects_mutated_immutable_release() {
        let existing = vec![rule_pack_entry(
            "sea",
            vec![rule_pack_release("1.0.0", Some("0.20.0"), "original")],
        )];
        for replacement in [
            rule_pack_release("1.0.0", Some("0.20.0"), "changed"),
            rule_pack_release("1.0.0", Some("0.21.0"), "original"),
        ] {
            assert!(
                merge_catalog_v3_rule_pack_entries(
                    existing.clone(),
                    vec![rule_pack_entry("sea", vec![replacement])]
                )
                .is_err()
            );
        }
    }

    #[test]
    fn selected_rule_pack_tags_reject_invalid_source_entries() {
        for (source, expected) in [
            (r#"{"rule_packs":[]}"#, "was not found"),
            (
                r#"{"rule_packs":[{"id":"sea","asset":"../bad.json","distribution_base_url":"x"}]}"#,
                "bare filename",
            ),
            (
                r#"{"rule_packs":[{"id":"sea","asset":"a.json","distribution_base_url":"x"},{"id":"sea","asset":"b.json","distribution_base_url":"x"}]}"#,
                "duplicate",
            ),
        ] {
            let (_dir, ctx) = temp_task_context();
            let path = ctx.path(RULE_PACK_SOURCE_MANIFEST);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, source).unwrap();
            if expected == "duplicate" {
                fs::write(
                    ctx.path("rule_packs/a.json"),
                    r#"{"schema_version":1,"id":"sea","name":"sea","description":"x","author":"x","version":"1.0.0","rules":[{}]}"#,
                ).unwrap();
            }
            let error =
                selected_rule_pack_tags(&ctx, &BTreeSet::from(["sea".to_string()])).unwrap_err();
            assert!(error.to_string().contains(expected), "{error:#}");
        }
    }
    #[test]
    fn maintenance_publication_selects_only_the_existing_patch_line() {
        let tags =
            "plugins-v3/newznab/v2.3.0\nplugins-v3/newznab/v3.0.0\nplugins-v3/torznab/v2.3.9";
        let candidate = Version::parse("2.3.1").unwrap();
        assert_eq!(
            maintenance_line_latest("newznab", &candidate, tags).unwrap(),
            Version::parse("2.3.0").unwrap()
        );
        let with_duplicate = format!("{tags}\nplugins-v3/newznab/v2.3.1");
        assert!(
            candidate <= maintenance_line_latest("newznab", &candidate, &with_duplicate).unwrap()
        );
        assert!(
            maintenance_line_latest("newznab", &Version::parse("2.4.1").unwrap(), tags).is_err()
        );
        assert!(
            maintenance_line_latest("newznab", &Version::parse("2.3.1-beta.1").unwrap(), tags)
                .is_err()
        );
    }

    #[test]
    fn sourced_components_publish_new_versions_or_patches_on_released_lines() {
        let tags = "plugins-v3/newznab/v2.3.0\nplugins-v3/newznab/v3.0.0\nplugins-v3/torznab/v2.3.9\nplugins/newznab/v2.4.0\nnewznab-v9.0.0";
        let version = |text: &str| Version::parse(text).unwrap();
        sourced_component_is_publishable("newznab", &version("2.3.1"), tags).unwrap();
        // v2 and legacy tag families neither open a 2.4 line nor block 3.0.1.
        sourced_component_is_publishable("newznab", &version("3.0.1"), tags).unwrap();
        assert!(sourced_component_is_publishable("newznab", &version("2.4.1"), tags).is_err());
        sourced_component_is_publishable("newznab", &version("3.1.0-rc.1"), tags).unwrap();
        sourced_component_is_publishable("never-published", &version("0.1.0"), tags).unwrap();
        for rejected in ["2.3.0", "2.4.0", "3.0.0", "2.3.1-beta.1"] {
            assert!(
                sourced_component_is_publishable("newznab", &version(rejected), tags).is_err(),
                "{rejected} must not be publishable"
            );
        }
    }

    #[test]
    fn release_trigger_message_lists_each_component_with_its_commit() {
        let components = vec![
            ReleaseComponent {
                plugin_id: "newznab".to_string(),
                version: Version::parse("3.1.0").unwrap(),
                commit: "a".repeat(40),
                tag_name: "plugins-v3/newznab/v3.1.0".to_string(),
            },
            ReleaseComponent {
                plugin_id: "newznab".to_string(),
                version: Version::parse("2.3.3").unwrap(),
                commit: "b".repeat(40),
                tag_name: "plugins-v3/newznab/v2.3.3".to_string(),
            },
        ];
        let packs = vec!["rule-packs/trash/v1.2.0".to_string()];
        assert_eq!(
            release_trigger_message(&components, &packs),
            format!(
                "Release trigger for plugins-v3/newznab/v3.1.0, plugins-v3/newznab/v2.3.3, rule-packs/trash/v1.2.0\n\ncomponents 2\ncomponent plugins-v3/newznab/v3.1.0 {}\ncomponent plugins-v3/newznab/v2.3.3 {}\n",
                "a".repeat(40),
                "b".repeat(40)
            )
        );
        assert_eq!(
            release_trigger_message(&[], &packs),
            "Release trigger for rule-packs/trash/v1.2.0\n\ncomponents 0\n"
        );
    }

    #[test]
    fn a_risen_sdk_floor_needs_a_risen_host_floor() {
        let floors = |sdk, min: Option<&str>| HostFloors {
            sdk,
            min_scryer_version: min.map(|min| Version::parse(min).unwrap()),
        };
        let released = floors((3, 18), Some("0.21.21"));
        for accepted in [
            floors((3, 18), Some("0.21.21")),
            floors((3, 17), Some("0.21.21")),
            floors((3, 18), Some("0.24.1")),
            floors((3, 24), Some("0.24.1")),
        ] {
            check_sdk_floor("example", &released, &accepted).unwrap();
        }
        // Scryer 0.21.21 ships SDK 3.19, so that floor needs no later host.
        check_sdk_floor("example", &released, &floors((3, 19), Some("0.21.21"))).unwrap();
        for refused in [
            floors((3, 20), Some("0.21.21")),
            floors((3, 20), Some("0.20.0")),
            floors((3, 20), None),
        ] {
            assert_eq!(
                check_sdk_floor("example", &released, &refused)
                    .unwrap_err()
                    .to_string(),
                "example: the SDK constraint rose from >=3.18 to >=3.20, which needs min_scryer_version 0.21.22 or later"
            );
        }
        // No recorded release ships SDK 4.0, so the host floor has to rise.
        assert_eq!(
            check_sdk_floor("example", &released, &floors((4, 0), Some("0.21.21")))
                .unwrap_err()
                .to_string(),
            "example: the SDK constraint rose from >=3.18 to >=4.0, but min_scryer_version did not rise"
        );
        check_sdk_floor("example", &released, &floors((4, 0), Some("0.21.22"))).unwrap();
        let unstated = floors((3, 18), None);
        assert!(check_sdk_floor("example", &unstated, &floors((3, 19), None)).is_err());
        check_sdk_floor("example", &unstated, &floors((3, 19), Some("0.24.1"))).unwrap();
    }

    #[test]
    fn a_host_floor_that_already_ships_the_risen_sdk_is_enough() {
        let floors = |sdk, min: &str| HostFloors {
            sdk,
            min_scryer_version: Some(Version::parse(min).unwrap()),
        };
        // Released on SDK 3.22 for Scryer 0.24.1; 0.24.1 is also the first
        // release with SDK 3.24, so there is no later host to name.
        let released = floors((3, 22), "0.24.1");
        check_sdk_floor("example", &released, &floors((3, 24), "0.24.1")).unwrap();
        // An SDK minor no release shipped is served by the next one that did.
        check_sdk_floor("example", &released, &floors((3, 23), "0.24.1")).unwrap();
        assert_eq!(first_host_with_sdk((3, 23)), Some(Version::new(0, 24, 1)));
        assert_eq!(first_host_with_sdk((3, 18)), Some(Version::new(0, 21, 21)));
        assert_eq!(first_host_with_sdk((3, 25)), None);
        assert!(
            SDK_FIRST_HOST
                .windows(2)
                .all(|pair| pair[0].sdk < pair[1].sdk && pair[0].scryer < pair[1].scryer),
            "entries rise in both SDK and Scryer version"
        );
    }

    #[test]
    fn the_sdk_floor_is_compared_with_the_newest_release_tag() {
        let (_temp, ctx, _) = signed_resume_repo();
        let plugin_dir = ctx.repo_root.join("indexers/example");
        fs::create_dir_all(&plugin_dir).unwrap();
        let check = |sdk, min: Option<&str>| {
            let built = HostFloors {
                sdk,
                min_scryer_version: min.map(|min| Version::parse(min).unwrap()),
            };
            check_sdk_floor_against_last_release(&ctx, &plugin_dir, "example", &built)
        };
        check((3, 20), None).expect("nothing is released yet");

        for (release, sdk, floor) in [
            ("1.9.0", "3.17.0", ""),
            ("1.10.0", "3.24.0", "sdk_floor = \"3.18\"\n"),
        ] {
            fs::write(
                plugin_dir.join("Cargo.toml"),
                format!("[package]\nname = \"example\"\n\n[package.metadata.scryer]\nmin_scryer_version = \"0.21.21\"\n{floor}"),
            )
            .unwrap();
            fs::write(
                plugin_dir.join("Cargo.lock"),
                format!("[[package]]\nname = \"scryer-plugin-sdk\"\nversion = \"{sdk}\"\n"),
            )
            .unwrap();
            git_in(&ctx.repo_root, &["add", "indexers"]);
            git_in(&ctx.repo_root, &["commit", "-S", "-m", release]);
            let tag = format!("plugins-v3/example/v{release}");
            git_in(&ctx.repo_root, &["tag", "-s", &tag, "-m", &tag]);
        }

        check((3, 18), Some("0.21.21")).expect("the floor did not move");
        check((3, 24), Some("0.24.1")).expect("both floors rose");
        assert_eq!(
            check((3, 24), Some("0.21.21")).unwrap_err().to_string(),
            "example: the SDK constraint rose from >=3.18 to >=3.24, which needs min_scryer_version 0.24.1 or later"
        );
    }

    #[test]
    fn host_floors_come_from_the_constraint_the_lockfile_and_the_manifest() {
        assert_eq!(sdk_constraint_floor(">=3.18.0, <4.0.0").unwrap(), (3, 18));
        assert!(sdk_constraint_floor("<4.0.0").is_err());
        let manifest = "[package]\nname = \"example\"\n\n[package.metadata.scryer]\nmin_scryer_version = \"0.21.21\"\n";
        let lockfile = "version = 4\n\n[[package]]\nname = \"serde\"\nversion = \"1.0.0\"\n\n[[package]]\nname = \"scryer-plugin-sdk\"\nversion = \"3.18.2\"\n";
        assert_eq!(
            HostFloors::of_release(manifest, lockfile).unwrap(),
            HostFloors {
                sdk: (3, 18),
                min_scryer_version: Some(Version::new(0, 21, 21)),
            }
        );
        assert!(HostFloors::of_release(manifest, "version = 4\n").is_err());

        let named = |floor: &str| {
            HostFloors::of_release(&format!("{manifest}sdk_floor = {floor}\n"), lockfile)
                .map(|floors| floors.sdk)
        };
        assert_eq!(named("\"3.17\"").unwrap(), (3, 17));
        for invalid in ["\"3\"", "\"3.17.0\"", "3.17"] {
            assert!(named(invalid).is_err(), "{invalid}");
        }
    }

    #[test]
    fn a_descriptor_states_the_sdk_floor_a_later_release_is_compared_with() {
        let temp = tempfile::tempdir().unwrap();
        let write = |floor: &str| {
            fs::write(
                temp.path().join("Cargo.toml"),
                format!("[package]\nname = \"example\"\n\n[package.metadata.scryer]\n{floor}"),
            )
            .unwrap();
        };
        fs::write(
            temp.path().join("Cargo.lock"),
            "[[package]]\nname = \"scryer-plugin-sdk\"\nversion = \"3.24.0\"\n",
        )
        .unwrap();
        let stated =
            |constraint| stated_host_floors(temp.path(), "example", constraint).map(|it| it.sdk);

        write("");
        assert_eq!(stated(">=3.24.0, <4.0.0").unwrap(), (3, 24));
        assert_eq!(
            stated(">=3.18.0, <4.0.0").unwrap_err().to_string(),
            "example: the descriptor accepts SDK 3.18 and later, but its manifest and lockfile state 3.24; set package.metadata.scryer.sdk_floor = \"3.18\""
        );
        write("sdk_floor = \"3.18\"\n");
        assert_eq!(stated(">=3.18.0, <4.0.0").unwrap(), (3, 18));
        assert!(stated(">=3.24.0, <4.0.0").is_err());
    }

    #[test]
    fn plugin_source_specs_parse_strictly() {
        assert_eq!(
            parse_plugin_source("newznab=bugfix/newznab-2.3").unwrap(),
            ("newznab".to_string(), "bugfix/newznab-2.3".to_string())
        );
        for invalid in ["newznab", "=ref", "newznab=", "newznab=-rf", "a/b=ref"] {
            assert!(parse_plugin_source(invalid).is_err(), "{invalid}");
        }
    }

    #[test]
    fn release_component_is_read_from_the_manifest_at_the_named_commit() {
        let (_dir, ctx) = temp_task_context();
        let repo = ctx.repo_root.clone();
        git_in(&repo, &["init", "-q"]);
        let manifest = |version: &str| {
            format!(
                "[package]\nname = \"scryer-plugin-foo\"\nversion = \"{version}\"\nedition = \"2021\"\nlicense = \"GPL-3.0-only\"\ndescription = \"Foo\"\n\n[lib]\ncrate-type = [\"cdylib\"]\n\n[package.metadata.scryer]\nofficial = true\nplugin_id = \"foo\"\ncatalog_versions = [\"v3\"]\ndocs_url = \"https://example.test/foo\"\nsource_repo = \"https://example.test/foo\"\n"
            )
        };
        fs::create_dir_all(repo.join("indexers/foo")).unwrap();
        fs::write(repo.join("indexers/foo/Cargo.toml"), manifest("1.0.1")).unwrap();
        let commit = |message: &str| {
            git_in(&repo, &["add", "."]);
            git_in(
                &repo,
                &[
                    "-c",
                    "user.name=t",
                    "-c",
                    "user.email=t@example.test",
                    "-c",
                    "commit.gpgsign=false",
                    "commit",
                    "-q",
                    "-m",
                    message,
                ],
            );
            git_in(&repo, &["rev-parse", "HEAD"]).trim().to_string()
        };
        let old = commit("1.0.1");
        fs::write(repo.join("indexers/foo/Cargo.toml"), manifest("2.0.0")).unwrap();
        fs::create_dir_all(repo.join("indexers/broken")).unwrap();
        fs::write(
            repo.join("indexers/broken/Cargo.toml"),
            "[package]\nname = \"scryer-plugin-broken\"\nversion = \"0.1.0\"\n\n[lib]\ncrate-type = [\"cdylib\"]\n\n[package.metadata.scryer]\nofficial = true\nplugin_id = \"broken\"\ncatalog_versions = [\"v9\"]\n",
        )
        .unwrap();
        let new = commit("2.0.0");

        // An unrelated manifest that no longer parses does not block the lookup.
        let component = release_component_at_commit(&ctx, "foo", &old).unwrap();
        assert_eq!(component.version, Version::parse("1.0.1").unwrap());
        assert_eq!(component.commit, old);
        assert_eq!(component.tag_name, "plugins-v3/foo/v1.0.1");
        assert_eq!(
            release_component_at_commit(&ctx, "foo", &new)
                .unwrap()
                .version,
            Version::parse("2.0.0").unwrap()
        );
        assert!(release_component_at_commit(&ctx, "bar", &new).is_err());
        assert!(release_component_at_commit(&ctx, "broken", &new).is_err());

        // Components published at a commit: tags pointing there plus those a
        // trigger created there lists at earlier commits.
        git_in(
            &repo,
            &["tag", "-a", "-m", "Release", "plugins-v3/foo/v2.0.0", &new],
        );
        git_in(
            &repo,
            &["tag", "-a", "-m", "Release", "plugins-v3/foo/v1.0.1", &old],
        );
        git_in(
            &repo,
            &[
                "tag",
                "-a",
                "-m",
                &format!(
                    "Release trigger for x\n\ncomponents 2\ncomponent plugins-v3/foo/v2.0.0 {new}\ncomponent plugins-v3/foo/v1.0.1 {old}\n"
                ),
                "plugins-v3/release/1-abc",
                &new,
            ],
        );
        git_in(
            &repo,
            &[
                "tag",
                "-a",
                "-m",
                "Release trigger for y\n",
                "plugins-v3/release/catalog-2-abc-from-x",
                &new,
            ],
        );
        assert_eq!(
            plugin_components_published_at(&ctx, &new).unwrap(),
            vec![
                ("plugins-v3/foo/v1.0.1".to_string(), old.clone()),
                ("plugins-v3/foo/v2.0.0".to_string(), new.clone()),
            ]
        );
        assert_eq!(
            plugin_components_published_at(&ctx, &old).unwrap(),
            vec![("plugins-v3/foo/v1.0.1".to_string(), old.clone())]
        );
        assert_eq!(
            release_trigger_components(&ctx, "plugins-v3/release/catalog-2-abc-from-x").unwrap(),
            None
        );
        git_in(
            &repo,
            &[
                "tag",
                "-a",
                "-m",
                "bad\n\ncomponents 1\n",
                "plugins-v3/release/3-abc",
                &new,
            ],
        );
        assert!(release_trigger_components(&ctx, "plugins-v3/release/3-abc").is_err());
    }

    #[test]
    fn prepared_plugin_entries_are_read_per_version_directory() {
        let (dir, _ctx) = temp_task_context();
        let entry = |version: &str| {
            serde_json::to_value(catalog_v3_test_entry(
                "foo",
                PluginCatalogStatus::Active,
                vec![CatalogV3Release {
                    version: version.to_string(),
                    sdk_constraint: "^3".to_string(),
                    min_scryer_version: None,
                    max_scryer_version: None,
                    artifacts: Vec::new(),
                }],
            ))
            .unwrap()
        };
        let plugin_dir = dir.path().join("foo");
        for version in ["1.0.1", "2.0.0"] {
            fs::create_dir_all(plugin_dir.join(version)).unwrap();
            fs::write(
                plugin_dir.join(version).join(CATALOG_V3_SNIPPET_JSON),
                entry(version).to_string(),
            )
            .unwrap();
        }
        let entries = read_prepared_catalog_v3_entries(&plugin_dir).unwrap();
        assert_eq!(
            entries
                .iter()
                .map(|entry| entry.releases[0].version.clone())
                .collect::<Vec<_>>(),
            vec!["1.0.1".to_string(), "2.0.0".to_string()]
        );
        fs::write(
            plugin_dir.join("2.0.0").join(CATALOG_V3_SNIPPET_JSON),
            entry("2.0.1").to_string(),
        )
        .unwrap();
        assert!(read_prepared_catalog_v3_entries(&plugin_dir).is_err());
        fs::write(
            plugin_dir.join(CATALOG_V3_SNIPPET_JSON),
            entry("3.0.0").to_string(),
        )
        .unwrap();
        assert!(read_prepared_catalog_v3_entries(&plugin_dir).is_err());
        let flat_dir = dir.path().join("flat").join("foo");
        fs::create_dir_all(&flat_dir).unwrap();
        fs::write(
            flat_dir.join(CATALOG_V3_SNIPPET_JSON),
            entry("3.0.0").to_string(),
        )
        .unwrap();
        let direct = read_prepared_catalog_v3_entries(&flat_dir).unwrap();
        assert_eq!(direct.len(), 1);
        assert_eq!(direct[0].releases[0].version, "3.0.0");
        let other_dir = dir.path().join("flat").join("bar");
        fs::create_dir_all(&other_dir).unwrap();
        fs::write(
            other_dir.join(CATALOG_V3_SNIPPET_JSON),
            entry("3.0.0").to_string(),
        )
        .unwrap();
        assert!(read_prepared_catalog_v3_entries(&other_dir).is_err());
        assert!(read_prepared_catalog_v3_entries(&dir.path().join("missing")).is_err());
    }

    #[test]
    fn maintenance_publication_requires_explicit_single_plugin_scope() {
        for (options, valid) in [
            (
                vec![
                    "--maintenance-ref",
                    "bugfix/newznab-2.3",
                    "--plugin-id",
                    "newznab",
                ],
                true,
            ),
            (vec!["--plugin-source", "newznab=bugfix/newznab-2.3"], true),
            (
                vec![
                    "--plugin-source",
                    "newznab=bugfix/newznab-2.3",
                    "--plugin-source",
                    "animetosho=bugfix/animetosho-2.4",
                    "--plugin-id",
                    "newznab",
                    "--rule-pack-id",
                    "trash",
                ],
                true,
            ),
            (vec!["--plugin-source", "newznab"], false),
            (
                vec![
                    "--plugin-source",
                    "newznab=x",
                    "--plugin-source",
                    "newznab=x",
                ],
                false,
            ),
            (vec!["--plugin-source", "newznab=x", "--resume"], false),
            (
                vec!["--plugin-source", "newznab=x", "--catalog-only-from", "y"],
                false,
            ),
            (
                vec![
                    "--maintenance-ref",
                    "x",
                    "--plugin-id",
                    "newznab",
                    "--plugin-source",
                    "torznab=y",
                ],
                false,
            ),
            (
                vec!["--maintenance-ref", "", "--plugin-id", "newznab"],
                false,
            ),
            (vec!["--maintenance-ref", "bugfix/newznab-2.3"], false),
            (
                vec![
                    "--maintenance-ref",
                    "bugfix/newznab-2.3",
                    "--plugin-id",
                    "newznab",
                    "--plugin-id",
                    "torznab",
                ],
                false,
            ),
            (
                vec![
                    "--maintenance-ref",
                    "bugfix/newznab-2.3",
                    "--plugin-id",
                    "newznab",
                    "--resume",
                ],
                false,
            ),
        ] {
            let mut args = vec!["xtask", "release-publish-tags", "--pr", "42"];
            args.extend(options);
            let cli = Cli::try_parse_from(args).unwrap();
            let Commands::ReleasePublishTags(args) = cli.command else {
                panic!("command");
            };
            assert_eq!(validate_maintenance_publication(&args).is_ok(), valid);
        }
    }
}
