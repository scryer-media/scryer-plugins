//! What a new catalog may not do to a Scryer host that is already released.
//!
//! Every supported Scryer (0.21.0 and newer) reads one redirect,
//! `catalog-v3.modern.redirect.json`, and takes the one master catalog it
//! points at unfiltered. Such a host skips an artifact it cannot run instead of
//! rejecting the document, then installs the newest release that is left. There
//! is no per-host projection, so the master catalog itself has to keep serving
//! every host in [`RELEASED_HOSTS`].
//!
//! Two checks compare the catalog about to be signed with the one it was merged
//! onto:
//!
//! * **No host is stranded.** A plugin a host could install stays installable,
//!   and the version that host is offered never goes down. The one exception is
//!   a release that has since been capped with `max_scryer_version`.
//! * **Artifact rows are only added.** A published version keeps every row it
//!   had, with the same digests and size.
//!
//! The older positional redirect (`catalog-v3.redirect.json`) served clients
//! below the support floor. It is no longer produced and stays frozen for them.

use std::collections::BTreeMap;
use std::fmt;

use scryer_plugin_sdk::effective_host_sdk_constraint;
use semver::{Version, VersionReq};
use serde::de::IntoDeserializer;
use serde::{Deserialize, Serialize};

use crate::build_variant::BASE_RUNTIME;
use crate::{
    CatalogV3, CatalogV3PluginArtifact, CatalogV3PluginEntry, CatalogV3Release, WasmFeatureSet,
    WasmRequiredFeature,
};

/// Read a bare string through the type's one serde conversion.
pub(crate) fn from_wire<'de, T: Deserialize<'de>>(value: &'de str) -> Option<T> {
    let value: serde::de::value::StrDeserializer<'_, serde::de::value::Error> =
        value.trim().into_deserializer();
    T::deserialize(value).ok()
}

/// An artifact's `runtime`: the WASI target it was built for.
///
/// `wasm32-wasip1` is only read, never built. Older releases in the master
/// catalog carry it, and no supported host runs it.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum WasiTarget {
    #[serde(rename = "wasm32-wasip1")]
    Wasip1,
    #[serde(rename = "wasm32-wasip2")]
    Wasip2,
    #[serde(rename = "wasm32-wasip3")]
    Wasip3,
}

impl WasiTarget {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Wasip1 => "wasm32-wasip1",
            Self::Wasip2 => "wasm32-wasip2",
            Self::Wasip3 => "wasm32-wasip3",
        }
    }
}

impl fmt::Display for WasiTarget {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// How a published artifact is compressed. Its URL suffix is the only place
/// the catalog says so.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum ArtifactEncoding {
    Zst,
    Br,
}

impl ArtifactEncoding {
    /// The released hosts' rule. `None` is an artifact no host can decode.
    pub(crate) fn from_url(url: &str) -> Option<Self> {
        let url = url.trim().to_ascii_lowercase();
        if url.ends_with(".zst") {
            Some(Self::Zst)
        } else if url.ends_with(".br") {
            Some(Self::Br)
        } else {
            None
        }
    }
}

impl fmt::Display for ArtifactEncoding {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Zst => "zst",
            Self::Br => "br",
        })
    }
}

/// A Scryer release in the field and what it can load.
struct ReleasedHost {
    scryer: Version,
    /// Version of the plugin SDK that release was built with.
    sdk: Version,
    runtimes: &'static [WasiTarget],
}

const fn wasip2_host(scryer: Version, sdk: Version) -> ReleasedHost {
    ReleasedHost {
        scryer,
        sdk,
        runtimes: &[WasiTarget::Wasip2],
    }
}

/// The hosts every catalog is checked against, oldest first: the support floor,
/// each release that moved the SDK, and the last release of each line.
///
/// Add a row when a Scryer release ships that moves the SDK, adds a runtime or
/// ends a line. Never edit a row: a released binary does not change.
static RELEASED_HOSTS: [ReleasedHost; 11] = [
    wasip2_host(Version::new(0, 21, 0), Version::new(3, 11, 0)),
    wasip2_host(Version::new(0, 21, 11), Version::new(3, 12, 0)),
    wasip2_host(Version::new(0, 21, 12), Version::new(3, 13, 0)),
    wasip2_host(Version::new(0, 21, 15), Version::new(3, 15, 0)),
    wasip2_host(Version::new(0, 21, 17), Version::new(3, 16, 0)),
    wasip2_host(Version::new(0, 21, 21), Version::new(3, 19, 0)),
    wasip2_host(Version::new(0, 21, 22), Version::new(3, 20, 0)),
    wasip2_host(Version::new(0, 21, 24), Version::new(3, 20, 0)),
    wasip2_host(Version::new(0, 22, 5), Version::new(3, 20, 0)),
    wasip2_host(Version::new(0, 23, 3), Version::new(3, 20, 0)),
    wasip2_host(Version::new(0, 24, 0), Version::new(3, 22, 0)),
];

/// The wasm features a host reports. It probes them on the machine it runs on,
/// so one Scryer release exists in the field with either set.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HostFeatures {
    Baseline,
    Simd,
}

impl HostFeatures {
    const ALL: [Self; 2] = [Self::Baseline, Self::Simd];

    fn supported(self) -> &'static [WasmRequiredFeature] {
        match self {
            Self::Baseline => &[],
            Self::Simd => &[
                WasmRequiredFeature::Simd128,
                WasmRequiredFeature::RelaxedSimd,
            ],
        }
    }
}

/// One released host on one kind of machine.
#[derive(Clone, Copy)]
struct HostProfile {
    host: &'static ReleasedHost,
    features: HostFeatures,
}

impl HostProfile {
    fn label(self) -> HostLabel {
        HostLabel {
            scryer: self.host.scryer.clone(),
            features: self.features,
        }
    }

    fn can_run(self, artifact: &CatalogV3PluginArtifact) -> bool {
        self.host.runtimes.contains(&artifact.runtime)
            && artifact
                .required_features
                .iter()
                .all(|feature| self.features.supported().contains(feature))
            && ArtifactEncoding::from_url(&artifact.url).is_some()
    }

    /// Whether the SDK constraint and the Scryer bounds let this host in. A
    /// value a host cannot parse makes it skip the release.
    fn admits(self, release: &CatalogV3Release) -> bool {
        let sdk_constraint = effective_host_sdk_constraint(None, &release.sdk_constraint);
        let Ok(sdk) = VersionReq::parse(sdk_constraint.trim()) else {
            return false;
        };
        let (Ok(min), Ok(max)) = (
            scryer_bound(release.min_scryer_version.as_deref()),
            scryer_bound(release.max_scryer_version.as_deref()),
        ) else {
            return false;
        };
        sdk.matches(&self.host.sdk)
            && min.is_none_or(|min| self.host.scryer >= min)
            && max.is_none_or(|max| self.host.scryer <= max)
    }
}

fn host_profiles() -> impl Iterator<Item = HostProfile> {
    RELEASED_HOSTS.iter().flat_map(|host| {
        HostFeatures::ALL
            .into_iter()
            .map(move |features| HostProfile { host, features })
    })
}

/// A Scryer version bound; a missing or blank one is no bound.
fn scryer_bound(raw: Option<&str>) -> Result<Option<Version>, semver::Error> {
    raw.map(str::trim)
        .filter(|value| !value.is_empty())
        .map(Version::parse)
        .transpose()
}

fn release_version(release: &CatalogV3Release) -> Option<Version> {
    Version::parse(release.version.trim_start_matches('v')).ok()
}

/// The version of `plugin` that `profile` installs. This is the rule every
/// released host applies: the highest version among the releases that admit the
/// host and have at least one artifact it can run.
fn selected_version(plugin: &CatalogV3PluginEntry, profile: HostProfile) -> Option<Version> {
    plugin
        .releases
        .iter()
        .filter(|release| profile.admits(release))
        .filter(|release| {
            release
                .artifacts
                .iter()
                .any(|artifact| profile.can_run(artifact))
        })
        .filter_map(release_version)
        .max()
}

/// Whether `plugin` now caps `version` below this host.
fn is_capped_below(plugin: &CatalogV3PluginEntry, version: &Version, profile: HostProfile) -> bool {
    plugin
        .releases
        .iter()
        .filter(|release| release_version(release).as_ref() == Some(version))
        .any(|release| {
            matches!(
                scryer_bound(release.max_scryer_version.as_deref()),
                Ok(Some(max)) if max < profile.host.scryer
            )
        })
}

/// A host as it is named in a refusal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct HostLabel {
    pub(crate) scryer: Version,
    pub(crate) features: HostFeatures,
}

impl fmt::Display for HostLabel {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let features = match self.features {
            HostFeatures::Baseline => "without SIMD",
            HostFeatures::Simd => "with SIMD",
        };
        write!(formatter, "Scryer {} {features}", self.scryer)
    }
}

/// What tells the artifact rows of one release apart.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct ArtifactRowKey {
    pub(crate) runtime: WasiTarget,
    pub(crate) features: WasmFeatureSet,
    pub(crate) encoding: Option<ArtifactEncoding>,
}

impl ArtifactRowKey {
    pub(crate) fn of(artifact: &CatalogV3PluginArtifact) -> Self {
        Self {
            runtime: artifact.runtime,
            features: WasmFeatureSet::new(artifact.required_features.clone()),
            encoding: ArtifactEncoding::from_url(&artifact.url),
        }
    }
}

impl fmt::Display for ArtifactRowKey {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{} {} ", self.runtime, self.features.slug())?;
        match self.encoding {
            Some(encoding) => encoding.fmt(formatter),
            None => formatter.write_str("with an unknown encoding"),
        }
    }
}

/// The part of a published artifact row that must never change.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PublishedField {
    Digests,
    WasmDigests,
    Bytes,
}

impl fmt::Display for PublishedField {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Digests => "digests",
            Self::WasmDigests => "wasm_digests",
            Self::Bytes => "bytes",
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum CompatibilityViolation {
    /// A host that could install the plugin no longer can.
    HostStranded {
        plugin_id: String,
        host: HostLabel,
        previous: Version,
    },
    /// A host is offered an older version than before, and the version it had
    /// was not capped below it.
    HostDowngraded {
        plugin_id: String,
        host: HostLabel,
        previous: Version,
        selected: Version,
    },
    /// A published version lost an artifact row.
    ArtifactRowRemoved {
        plugin_id: String,
        version: String,
        row: ArtifactRowKey,
    },
    /// A published artifact row now describes different bytes.
    ArtifactRowChanged {
        plugin_id: String,
        version: String,
        row: ArtifactRowKey,
        field: PublishedField,
    },
    /// A published version is offered again under other terms.
    ReleaseTermChanged {
        plugin_id: String,
        version: String,
        term: ReleaseTerm,
    },
}

/// What a published version says about itself beside its artifact rows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ReleaseTerm {
    SdkConstraint,
    MinScryerVersion,
}

impl fmt::Display for ReleaseTerm {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::SdkConstraint => "sdk_constraint",
            Self::MinScryerVersion => "min_scryer_version",
        })
    }
}

impl fmt::Display for CompatibilityViolation {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::HostStranded {
                plugin_id,
                host,
                previous,
            } => write!(
                formatter,
                "{plugin_id}: {host} can install {previous} today and would have no release left"
            ),
            Self::HostDowngraded {
                plugin_id,
                host,
                previous,
                selected,
            } => write!(
                formatter,
                "{plugin_id}: {host} would go from {previous} down to {selected}"
            ),
            Self::ArtifactRowRemoved {
                plugin_id,
                version,
                row,
            } => write!(
                formatter,
                "{plugin_id}@{version}: published artifact ({row}) is missing"
            ),
            Self::ArtifactRowChanged {
                plugin_id,
                version,
                row,
                field,
            } => write!(
                formatter,
                "{plugin_id}@{version}: {field} of published artifact ({row}) changed; publish a new version instead"
            ),
            Self::ReleaseTermChanged {
                plugin_id,
                version,
                term,
            } => write!(
                formatter,
                "{plugin_id}@{version}: {term} of a published version changed; publish a new version instead"
            ),
        }
    }
}

/// Every reason a catalog may not replace the one it was merged onto.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CatalogCompatibilityError {
    pub(crate) violations: Vec<CompatibilityViolation>,
}

impl fmt::Display for CatalogCompatibilityError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("candidate catalog-v3 breaks released Scryer hosts:")?;
        for violation in &self.violations {
            write!(formatter, "\n  {violation}")?;
        }
        Ok(())
    }
}

impl std::error::Error for CatalogCompatibilityError {}

/// Add the artifact rows of `update` to `published`, the same version of
/// `plugin_id`.
///
/// A row is told apart by its [`ArtifactRowKey`]. A row both sides have stays
/// as it was published, and has to describe the same bytes. The version's own
/// terms stay as published too: a Scryer cap comes from
/// `catalog-v3-release-constraints.json`, and the other two may not differ.
pub(crate) fn merge_release_artifacts(
    plugin_id: &str,
    mut published: CatalogV3Release,
    update: CatalogV3Release,
) -> Result<CatalogV3Release, CatalogCompatibilityError> {
    let bound = |release: &CatalogV3Release| {
        release
            .min_scryer_version
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
    };
    let mut violations = [
        (
            ReleaseTerm::SdkConstraint,
            published.sdk_constraint == update.sdk_constraint,
        ),
        (
            ReleaseTerm::MinScryerVersion,
            bound(&published) == bound(&update),
        ),
    ]
    .into_iter()
    .filter(|(_, unchanged)| !unchanged)
    .map(|(term, _)| CompatibilityViolation::ReleaseTermChanged {
        plugin_id: plugin_id.to_string(),
        version: published.version.clone(),
        term,
    })
    .collect::<Vec<_>>();

    let rows = published
        .artifacts
        .iter()
        .enumerate()
        .map(|(index, artifact)| (ArtifactRowKey::of(artifact), index))
        .collect::<BTreeMap<_, _>>();
    let mut added = Vec::new();
    for artifact in update.artifacts {
        let row = ArtifactRowKey::of(&artifact);
        match rows
            .get(&row)
            .and_then(|index| published.artifacts.get(*index))
        {
            Some(kept) => violations.extend(changed_fields(kept, &artifact).map(|field| {
                CompatibilityViolation::ArtifactRowChanged {
                    plugin_id: plugin_id.to_string(),
                    version: published.version.clone(),
                    row: row.clone(),
                    field,
                }
            })),
            None => added.push(artifact),
        }
    }
    if !violations.is_empty() {
        return Err(CatalogCompatibilityError { violations });
    }
    published.artifacts.extend(added);
    Ok(published)
}

/// The published fields in which two versions of one row differ.
fn changed_fields(
    published: &CatalogV3PluginArtifact,
    other: &CatalogV3PluginArtifact,
) -> impl Iterator<Item = PublishedField> {
    [
        (PublishedField::Digests, published.digests == other.digests),
        (
            PublishedField::WasmDigests,
            published.wasm_digests == other.wasm_digests,
        ),
        (PublishedField::Bytes, published.bytes == other.bytes),
    ]
    .into_iter()
    .filter(|(_, unchanged)| !unchanged)
    .map(|(field, _)| field)
}

/// A release whose runtimes may not be published together.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ReleaseRuntimeError {
    /// `runtime` is only published beside [`BASE_RUNTIME`].
    BaseRuntimeMissing {
        plugin_id: String,
        version: String,
        runtime: WasiTarget,
    },
}

impl fmt::Display for ReleaseRuntimeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BaseRuntimeMissing {
                plugin_id,
                version,
                runtime,
            } => write!(
                formatter,
                "{plugin_id}@{version}: a {runtime} artifact needs a {BASE_RUNTIME} artifact in the same release"
            ),
        }
    }
}

impl std::error::Error for ReleaseRuntimeError {}

/// Refuse a release whose runtimes may not be published.
///
/// `wasm32-wasip1` stays valid because the whole master catalog is validated
/// and its older releases carry it.
pub(crate) fn check_release_runtimes(
    plugin_id: &str,
    release: &CatalogV3Release,
) -> Result<(), ReleaseRuntimeError> {
    let has_base = release
        .artifacts
        .iter()
        .any(|artifact| artifact.runtime == BASE_RUNTIME);
    for artifact in &release.artifacts {
        match artifact.runtime {
            WasiTarget::Wasip1 | WasiTarget::Wasip2 => {}
            WasiTarget::Wasip3 if has_base => {}
            WasiTarget::Wasip3 => {
                return Err(ReleaseRuntimeError::BaseRuntimeMissing {
                    plugin_id: plugin_id.to_string(),
                    version: release.version.clone(),
                    runtime: artifact.runtime,
                });
            }
        }
    }
    Ok(())
}

/// Refuse a `candidate` that would take something away from a released host.
///
/// `existing` is the catalog the candidate was merged onto. The candidate must
/// already carry its release constraints. A release missing from the candidate
/// altogether is reported by `validate_catalog_v3_preserves_existing_releases`;
/// here it counts only through what hosts are still offered.
pub(crate) fn check_released_hosts(
    existing: &CatalogV3,
    candidate: &CatalogV3,
) -> Result<(), CatalogCompatibilityError> {
    let candidates = candidate
        .plugins
        .iter()
        .map(|plugin| (plugin.id.as_str(), plugin))
        .collect::<BTreeMap<_, _>>();
    let mut violations = Vec::new();
    for before in &existing.plugins {
        let after = candidates.get(before.id.as_str()).copied();
        check_host_selection(before, after, &mut violations);
        if let Some(after) = after {
            check_artifact_rows(before, after, &mut violations);
        }
    }
    if violations.is_empty() {
        Ok(())
    } else {
        Err(CatalogCompatibilityError { violations })
    }
}

fn check_host_selection(
    before: &CatalogV3PluginEntry,
    after: Option<&CatalogV3PluginEntry>,
    violations: &mut Vec<CompatibilityViolation>,
) {
    for profile in host_profiles() {
        let Some(previous) = selected_version(before, profile) else {
            continue;
        };
        let remaining = after.and_then(|after| {
            selected_version(after, profile).map(|selected| {
                let capped = is_capped_below(after, &previous, profile);
                (selected, capped)
            })
        });
        match remaining {
            None => violations.push(CompatibilityViolation::HostStranded {
                plugin_id: before.id.clone(),
                host: profile.label(),
                previous,
            }),
            Some((selected, false)) if selected < previous => {
                violations.push(CompatibilityViolation::HostDowngraded {
                    plugin_id: before.id.clone(),
                    host: profile.label(),
                    previous,
                    selected,
                });
            }
            Some(_) => {}
        }
    }
}

fn check_artifact_rows(
    before: &CatalogV3PluginEntry,
    after: &CatalogV3PluginEntry,
    violations: &mut Vec<CompatibilityViolation>,
) {
    let releases = after
        .releases
        .iter()
        .map(|release| (release.version.as_str(), release))
        .collect::<BTreeMap<_, _>>();
    for release in &before.releases {
        let Some(republished) = releases.get(release.version.as_str()) else {
            continue;
        };
        let rows = republished
            .artifacts
            .iter()
            .map(|artifact| (ArtifactRowKey::of(artifact), artifact))
            .collect::<BTreeMap<_, _>>();
        for artifact in &release.artifacts {
            let row = ArtifactRowKey::of(artifact);
            let Some(kept) = rows.get(&row) else {
                violations.push(CompatibilityViolation::ArtifactRowRemoved {
                    plugin_id: before.id.clone(),
                    version: release.version.clone(),
                    row,
                });
                continue;
            };
            violations.extend(changed_fields(artifact, kept).map(|field| {
                CompatibilityViolation::ArtifactRowChanged {
                    plugin_id: before.id.clone(),
                    version: release.version.clone(),
                    row: row.clone(),
                    field,
                }
            }));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        CATALOG_V3_SCHEMA, OFFICIAL_GITHUB_REPO, PluginCatalogStatus, PluginSupportTier,
        RequiredSignerV2, SDK_FIRST_HOST, validate_catalog_v3, validate_catalog_v3_plugin_entry,
    };

    const PLUGIN: &str = "example";
    const ANY_SDK3: &str = ">=3.0.0, <4.0.0";
    const SIMD: &[WasmRequiredFeature] = &[
        WasmRequiredFeature::Simd128,
        WasmRequiredFeature::RelaxedSimd,
    ];

    fn digest(fill: char) -> String {
        format!("blake3:{}", fill.to_string().repeat(64))
    }

    fn artifact(
        runtime: WasiTarget,
        required_features: &[WasmRequiredFeature],
    ) -> CatalogV3PluginArtifact {
        let url = "https://cdn.example.invalid/plugins-v3/example/plugin.wasm.zst";
        CatalogV3PluginArtifact {
            runtime,
            required_features: required_features.to_vec(),
            wasm_digests: vec![digest('a')],
            bytes: 100,
            url: url.to_string(),
            mirror_urls: Vec::new(),
            signature_url: format!("{url}.bundle.zst"),
            signature_mirror_urls: Vec::new(),
            digests: vec![digest('b')],
        }
    }

    fn release(version: &str, artifacts: Vec<CatalogV3PluginArtifact>) -> CatalogV3Release {
        CatalogV3Release {
            version: version.to_string(),
            sdk_constraint: ANY_SDK3.to_string(),
            min_scryer_version: None,
            max_scryer_version: None,
            artifacts,
        }
    }

    fn wasip2(version: &str) -> CatalogV3Release {
        release(version, vec![artifact(WasiTarget::Wasip2, &[])])
    }

    fn plugin(releases: Vec<CatalogV3Release>) -> CatalogV3PluginEntry {
        CatalogV3PluginEntry {
            id: PLUGIN.to_string(),
            name: "Example".to_string(),
            description: "Synthetic plugin".to_string(),
            plugin_type: "notification".to_string(),
            provider_type: PLUGIN.to_string(),
            publisher: "scryer".to_string(),
            support_tier: PluginSupportTier::Official,
            status: PluginCatalogStatus::Active,
            docs_url: "https://docs.example.invalid".to_string(),
            source_repo: "https://source.example.invalid".to_string(),
            required_signer: RequiredSignerV2 {
                github_repository: OFFICIAL_GITHUB_REPO.to_string(),
                github_workflow: None,
            },
            releases,
        }
    }

    fn catalog(releases: Vec<CatalogV3Release>) -> CatalogV3 {
        CatalogV3 {
            schema_version: CATALOG_V3_SCHEMA.to_string(),
            catalog_version: 1,
            plugins: vec![plugin(releases)],
            community_sources: Vec::new(),
            rule_packs: Vec::new(),
        }
    }

    fn violations(
        before: Vec<CatalogV3Release>,
        after: Vec<CatalogV3Release>,
    ) -> Vec<CompatibilityViolation> {
        check_released_hosts(&catalog(before), &catalog(after))
            .expect_err("the candidate should be refused")
            .violations
    }

    fn profile(scryer: Version, features: HostFeatures) -> HostProfile {
        host_profiles()
            .find(|profile| profile.host.scryer == scryer && profile.features == features)
            .expect("host is in the matrix")
    }

    fn selected(releases: Vec<CatalogV3Release>, profile: HostProfile) -> Option<String> {
        selected_version(&plugin(releases), profile).map(|version| version.to_string())
    }

    #[test]
    fn a_host_selects_the_highest_version_it_can_run() {
        let host = profile(Version::new(0, 22, 5), HostFeatures::Baseline);
        let mut unknown_encoding = wasip2("1.12.0");
        unknown_encoding.artifacts[0].url = "https://cdn.example.invalid/plugin.wasm.xz".into();
        let releases = vec![
            wasip2("1.9.0"),
            wasip2("1.10.0"),
            release("1.11.0", vec![artifact(WasiTarget::Wasip1, &[])]),
            unknown_encoding,
            release("2.0.0", vec![artifact(WasiTarget::Wasip3, &[])]),
        ];

        assert_eq!(selected(releases, host).as_deref(), Some("1.10.0"));
        assert_eq!(
            selected(
                vec![release("2.0.0", vec![artifact(WasiTarget::Wasip3, &[])])],
                host
            ),
            None
        );
    }

    #[test]
    fn scryer_bounds_are_inclusive_and_an_unreadable_bound_hides_the_release() {
        let host = profile(Version::new(0, 22, 5), HostFeatures::Baseline);
        for (min, max, offered) in [
            (Some("0.22.5"), Some("0.22.5"), true),
            (Some("0.22.6"), None, false),
            (None, Some("0.22.4"), false),
            (Some(" "), Some(""), true),
            (Some("soon"), None, false),
        ] {
            let mut release = wasip2("1.0.0");
            release.min_scryer_version = min.map(str::to_string);
            release.max_scryer_version = max.map(str::to_string);
            assert_eq!(
                selected(vec![release], host).is_some(),
                offered,
                "min {min:?}, max {max:?}"
            );
        }
    }

    #[test]
    fn the_sdk_constraint_is_matched_the_way_hosts_match_it() {
        let old = profile(Version::new(0, 21, 0), HostFeatures::Baseline);
        let new = profile(Version::new(0, 24, 0), HostFeatures::Baseline);
        let offer = |constraint: &str, host| {
            let mut release = wasip2("1.0.0");
            release.sdk_constraint = constraint.to_string();
            selected(vec![release], host).is_some()
        };

        assert!(!offer(">=3.12.0, <4.0.0", old));
        assert!(offer(">=3.12.0, <4.0.0", new));
        // Hosts widen a generated minor-line constraint to the whole major.
        assert!(offer(">=3.11.0, <3.12.0", new));
        assert!(!offer(">=3.11.0, <3.11.5", new));
    }

    #[test]
    fn a_simd_only_release_is_offered_to_simd_hosts_only() {
        let releases = vec![
            wasip2("1.0.0"),
            release("1.1.0", vec![artifact(WasiTarget::Wasip2, SIMD)]),
        ];
        let version = Version::new(0, 24, 0);

        assert_eq!(
            selected(
                releases.clone(),
                profile(version.clone(), HostFeatures::Baseline)
            )
            .as_deref(),
            Some("1.0.0")
        );
        assert_eq!(
            selected(releases, profile(version, HostFeatures::Simd)).as_deref(),
            Some("1.1.0")
        );
    }

    #[test]
    fn a_wasip3_only_release_does_not_strand_wasip2_hosts_when_an_older_wasip2_release_remains() {
        let before = catalog(vec![wasip2("1.0.0")]);
        let after = catalog(vec![
            release("2.0.0", vec![artifact(WasiTarget::Wasip3, &[])]),
            wasip2("1.0.0"),
        ]);

        assert_eq!(check_released_hosts(&before, &after), Ok(()));
    }

    #[test]
    fn a_wasip3_only_republish_of_an_existing_version_is_refused() {
        let found = violations(
            vec![wasip2("1.1.0"), wasip2("1.0.0")],
            vec![
                release("1.1.0", vec![artifact(WasiTarget::Wasip3, &[])]),
                wasip2("1.0.0"),
            ],
        );

        assert!(found.contains(&CompatibilityViolation::ArtifactRowRemoved {
            plugin_id: PLUGIN.to_string(),
            version: "1.1.0".to_string(),
            row: ArtifactRowKey {
                runtime: WasiTarget::Wasip2,
                features: WasmFeatureSet::baseline(),
                encoding: Some(ArtifactEncoding::Zst),
            },
        }));
        let downgraded = found
            .iter()
            .filter(|violation| matches!(violation, CompatibilityViolation::HostDowngraded { .. }))
            .count();
        assert_eq!(downgraded, host_profiles().count());
    }

    #[test]
    fn a_wasip3_row_can_be_added_beside_the_wasip2_row_of_a_published_version() {
        let before = catalog(vec![wasip2("1.0.0")]);
        let after = catalog(vec![release(
            "1.0.0",
            vec![
                artifact(WasiTarget::Wasip3, &[]),
                artifact(WasiTarget::Wasip2, &[]),
            ],
        )]);

        assert_eq!(check_released_hosts(&before, &after), Ok(()));
    }

    #[test]
    fn a_published_row_keeps_its_digests_and_size() {
        type Change = fn(&mut CatalogV3PluginArtifact);
        let changes: [(Change, PublishedField); 3] = [
            (
                |row| row.digests = vec![digest('c')],
                PublishedField::Digests,
            ),
            (
                |row| row.wasm_digests = vec![digest('c')],
                PublishedField::WasmDigests,
            ),
            (|row| row.bytes += 1, PublishedField::Bytes),
        ];
        for (change, expected) in changes {
            let mut republished = wasip2("1.0.0");
            change(&mut republished.artifacts[0]);
            assert_eq!(
                violations(vec![wasip2("1.0.0")], vec![republished]),
                vec![CompatibilityViolation::ArtifactRowChanged {
                    plugin_id: PLUGIN.to_string(),
                    version: "1.0.0".to_string(),
                    row: ArtifactRowKey::of(&artifact(WasiTarget::Wasip2, &[])),
                    field: expected,
                }]
            );
        }
    }

    #[test]
    fn each_encoding_and_feature_set_is_its_own_row() {
        let mut brotli = artifact(WasiTarget::Wasip2, &[]);
        brotli.url = "https://cdn.example.invalid/plugins-v3/example/plugin.wasm.br".to_string();
        let baseline = artifact(WasiTarget::Wasip2, &[]);
        let simd = artifact(WasiTarget::Wasip2, SIMD);

        let found = violations(
            vec![release(
                "1.0.0",
                vec![baseline.clone(), brotli.clone(), simd.clone()],
            )],
            vec![release("1.0.0", vec![baseline])],
        );

        // Hosts still get 1.0.0 from the row that is left, so only the rows are
        // reported.
        assert_eq!(
            found,
            [brotli, simd].map(|artifact| CompatibilityViolation::ArtifactRowRemoved {
                plugin_id: PLUGIN.to_string(),
                version: "1.0.0".to_string(),
                row: ArtifactRowKey::of(&artifact),
            })
        );
    }

    #[test]
    fn losing_the_last_runnable_release_strands_every_host() {
        let before = catalog(vec![wasip2("1.0.0")]);
        let mut after = before.clone();
        after.plugins.clear();

        let found = check_released_hosts(&before, &after)
            .expect_err("a removed plugin strands its hosts")
            .violations;

        assert_eq!(
            found,
            host_profiles()
                .map(|profile| CompatibilityViolation::HostStranded {
                    plugin_id: PLUGIN.to_string(),
                    host: profile.label(),
                    previous: Version::new(1, 0, 0),
                })
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn raising_the_host_floor_of_a_published_version_downgrades_older_hosts() {
        let mut raised = wasip2("1.1.0");
        raised.min_scryer_version = Some("0.21.11".to_string());

        let found = violations(
            vec![wasip2("1.1.0"), wasip2("1.0.0")],
            vec![raised, wasip2("1.0.0")],
        );

        assert_eq!(
            found,
            HostFeatures::ALL.map(|features| CompatibilityViolation::HostDowngraded {
                plugin_id: PLUGIN.to_string(),
                host: HostLabel {
                    scryer: Version::new(0, 21, 0),
                    features,
                },
                previous: Version::new(1, 1, 0),
                selected: Version::new(1, 0, 0),
            })
        );
    }

    #[test]
    fn a_cap_added_after_publication_may_move_newer_hosts_down() {
        let before = catalog(vec![wasip2("1.1.0"), wasip2("1.0.0")]);
        let mut capped = wasip2("1.1.0");
        capped.max_scryer_version = Some("0.22.5".to_string());
        let after = catalog(vec![capped, wasip2("1.0.0")]);

        assert_eq!(check_released_hosts(&before, &after), Ok(()));
        assert_eq!(
            selected_version(
                &after.plugins[0],
                profile(Version::new(0, 23, 3), HostFeatures::Baseline)
            ),
            Some(Version::new(1, 0, 0))
        );
    }

    #[test]
    fn a_cap_that_leaves_a_host_no_release_is_refused() {
        let mut capped = wasip2("1.0.0");
        capped.max_scryer_version = Some("0.23.3".to_string());

        assert_eq!(
            violations(vec![wasip2("1.0.0")], vec![capped]),
            HostFeatures::ALL.map(|features| CompatibilityViolation::HostStranded {
                plugin_id: PLUGIN.to_string(),
                host: HostLabel {
                    scryer: Version::new(0, 24, 0),
                    features,
                },
                previous: Version::new(1, 0, 0),
            })
        );
    }

    #[test]
    fn a_cap_does_not_excuse_hosts_it_does_not_exclude() {
        let mut changed = wasip2("1.1.0");
        changed.max_scryer_version = Some("0.23.3".to_string());
        changed.min_scryer_version = Some("0.21.11".to_string());

        let hosts = violations(
            vec![wasip2("1.1.0"), wasip2("1.0.0")],
            vec![changed, wasip2("1.0.0")],
        )
        .into_iter()
        .map(|violation| match violation {
            CompatibilityViolation::HostDowngraded { host, .. } => host.scryer,
            other => panic!("unexpected violation: {other}"),
        })
        .collect::<Vec<_>>();

        // 0.24.0 is above the cap and may go down; 0.21.0 is not.
        assert_eq!(hosts, vec![Version::new(0, 21, 0); 2]);
    }

    #[test]
    fn the_host_matrix_agrees_with_the_first_host_of_each_sdk() {
        for host in &RELEASED_HOSTS {
            let shipped = SDK_FIRST_HOST
                .iter()
                .rfind(|entry| {
                    Version::new(entry.scryer.0, entry.scryer.1, entry.scryer.2) <= host.scryer
                })
                .expect("the SDK of every supported host is recorded");
            assert_eq!(
                (host.sdk.major, host.sdk.minor),
                shipped.sdk,
                "Scryer {}",
                host.scryer
            );
        }
        assert!(
            RELEASED_HOSTS
                .windows(2)
                .all(|pair| pair[0].scryer < pair[1].scryer)
        );
    }

    #[test]
    fn a_wasip3_artifact_is_publishable_only_beside_a_wasip2_one() {
        validate_catalog_v3_plugin_entry(&plugin(vec![release(
            "1.0.0",
            vec![
                artifact(WasiTarget::Wasip2, &[]),
                artifact(WasiTarget::Wasip3, SIMD),
            ],
        )]))
        .expect("a wasip3 row is accepted beside a wasip2 row");
        validate_catalog_v3_plugin_entry(&plugin(vec![release(
            "1.0.0",
            vec![artifact(WasiTarget::Wasip1, &[])],
        )]))
        .expect("a wasip1 row of an older release still validates");

        let error = validate_catalog_v3_plugin_entry(&plugin(vec![
            wasip2("2.0.0"),
            release("1.0.0", vec![artifact(WasiTarget::Wasip3, &[])]),
        ]))
        .expect_err("another release's wasip2 row does not count");
        assert_eq!(
            error.downcast_ref::<ReleaseRuntimeError>(),
            Some(&ReleaseRuntimeError::BaseRuntimeMissing {
                plugin_id: PLUGIN.to_string(),
                version: "1.0.0".to_string(),
                runtime: WasiTarget::Wasip3,
            })
        );
    }

    #[test]
    fn a_wasip3_row_is_added_to_a_published_version() {
        let published = wasip2("1.0.0");
        let kept = serde_json::to_value(&published.artifacts[0]).unwrap();

        let merged = merge_release_artifacts(
            PLUGIN,
            published.clone(),
            release("1.0.0", vec![artifact(WasiTarget::Wasip3, &[])]),
        )
        .expect("a new row only adds");

        assert_eq!(
            merged
                .artifacts
                .iter()
                .map(|artifact| artifact.runtime)
                .collect::<Vec<_>>(),
            [WasiTarget::Wasip2, WasiTarget::Wasip3]
        );
        assert_eq!(serde_json::to_value(&merged.artifacts[0]).unwrap(), kept);
        check_released_hosts(&catalog(vec![published]), &catalog(vec![merged]))
            .expect("nothing was taken away");
    }

    #[test]
    fn a_row_both_sides_have_stays_as_published() {
        let published = wasip2("1.0.0");
        let mut again = published.clone();
        again.artifacts[0].mirror_urls = vec!["https://mirror.example.invalid/x".to_string()];
        again.max_scryer_version = Some("9.0.0".to_string());

        let merged = merge_release_artifacts(PLUGIN, published.clone(), again)
            .expect("the same bytes may be offered again");

        assert_eq!(
            serde_json::to_value(merged).unwrap(),
            serde_json::to_value(published).unwrap()
        );
    }

    #[test]
    fn a_published_version_is_not_replaced() {
        let published = wasip2("1.0.0");
        let mut other_bytes = published.clone();
        other_bytes.artifacts[0].bytes += 1;
        let mut other_terms = published.clone();
        other_terms.sdk_constraint = ">=3.1.0, <4.0.0".to_string();
        other_terms.min_scryer_version = Some("0.23.0".to_string());
        let term = |term| CompatibilityViolation::ReleaseTermChanged {
            plugin_id: PLUGIN.to_string(),
            version: "1.0.0".to_string(),
            term,
        };

        assert_eq!(
            merge_release_artifacts(PLUGIN, published.clone(), other_bytes)
                .unwrap_err()
                .violations,
            [CompatibilityViolation::ArtifactRowChanged {
                plugin_id: PLUGIN.to_string(),
                version: "1.0.0".to_string(),
                row: ArtifactRowKey::of(&published.artifacts[0]),
                field: PublishedField::Bytes,
            }]
        );
        assert_eq!(
            merge_release_artifacts(PLUGIN, published, other_terms)
                .unwrap_err()
                .violations,
            [
                term(ReleaseTerm::SdkConstraint),
                term(ReleaseTerm::MinScryerVersion)
            ]
        );
    }

    #[test]
    fn wasi_target_wire_strings_are_pinned() {
        for (target, wire) in [
            (WasiTarget::Wasip1, "wasm32-wasip1"),
            (WasiTarget::Wasip2, "wasm32-wasip2"),
            (WasiTarget::Wasip3, "wasm32-wasip3"),
        ] {
            assert_eq!(target.as_str(), wire);
            assert_eq!(serde_json::to_value(target).unwrap(), wire);
            assert_eq!(
                serde_json::from_value::<WasiTarget>(wire.into()).unwrap(),
                target
            );
        }
    }

    /// A released host rejects the whole catalog over any other value here.
    #[test]
    fn values_released_hosts_read_as_closed_sets_are_pinned() {
        for (tier, wire) in [
            (PluginSupportTier::Official, "official"),
            (PluginSupportTier::VerifiedCommunity, "verified_community"),
            (PluginSupportTier::Unverified, "unverified"),
        ] {
            assert_eq!(serde_json::to_value(tier).unwrap(), wire);
            assert_eq!(from_wire(wire), Some(tier));
        }
        for (status, wire) in [
            (PluginCatalogStatus::Beta, "beta"),
            (PluginCatalogStatus::Active, "active"),
            (PluginCatalogStatus::Deprecated, "deprecated"),
        ] {
            assert_eq!(serde_json::to_value(status).unwrap(), wire);
        }
        assert_eq!(from_wire::<PluginSupportTier>("partner"), None);
        assert!(serde_json::from_value::<PluginSupportTier>("partner".into()).is_err());
        assert!(serde_json::from_value::<PluginCatalogStatus>("retired".into()).is_err());

        assert_eq!(CATALOG_V3_SCHEMA, "scryer.plugin.catalog.v3");
        let mut other_schema = catalog(vec![wasip2("1.0.0")]);
        validate_catalog_v3(&other_schema).expect("the current schema validates");
        other_schema.schema_version = "scryer.plugin.catalog.v4".to_string();
        validate_catalog_v3(&other_schema).expect_err("another schema is refused");
    }
}
