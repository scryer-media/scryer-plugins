//! The variants a plugin version is built and published in.
//!
//! A variant is one WASI runtime paired with one set of required WASM features.
//! A plugin's `[package.metadata.scryer]` lists both, and every step that
//! builds, describes, packages or verifies an artifact is handed the variant it
//! works on.

use std::collections::BTreeSet;
use std::fmt;

use crate::catalog_compatibility::{ArtifactEncoding, WasiTarget, from_wire};
use crate::{WasmFeatureSet, primary_feature_set};

/// The runtime every published version has to be built for, and the one a
/// manifest gets when it names none. Every released Scryer host runs it.
pub(crate) const BASE_RUNTIME: WasiTarget = WasiTarget::Wasip2;

/// One artifact of a plugin version, before compression.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BuildVariant {
    pub(crate) runtime: WasiTarget,
    pub(crate) feature_set: WasmFeatureSet,
}

impl BuildVariant {
    /// The file name stem of this variant's artifacts.
    ///
    /// A `wasm32-wasip2` stem names no runtime: published URLs are built from
    /// it. Any other runtime is part of the stem, so two runtimes with the same
    /// features never share a file name.
    fn artifact_stem(&self) -> String {
        let mut stem = "plugin-v3".to_string();
        let runtime = match self.runtime {
            WasiTarget::Wasip1 => Some("wasip1"),
            WasiTarget::Wasip2 => None,
            WasiTarget::Wasip3 => Some("wasip3"),
        };
        if let Some(runtime) = runtime {
            stem.push('-');
            stem.push_str(runtime);
        }
        if !self.feature_set.is_baseline() {
            stem.push('-');
            stem.push_str(&self.feature_set.slug());
        }
        stem
    }

    pub(crate) fn wasm_file_name(&self) -> String {
        format!("{}.wasm", self.artifact_stem())
    }

    pub(crate) fn compressed_file_name(&self, encoding: ArtifactEncoding) -> String {
        format!("{}.wasm.{encoding}", self.artifact_stem())
    }
}

impl fmt::Display for BuildVariant {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{} {}", self.runtime, self.feature_set.slug())
    }
}

/// Every runtime with every feature set.
pub(crate) fn build_variants(
    runtimes: &BTreeSet<WasiTarget>,
    feature_sets: &[WasmFeatureSet],
) -> Vec<BuildVariant> {
    runtimes
        .iter()
        .flat_map(|runtime| {
            feature_sets.iter().map(|feature_set| BuildVariant {
                runtime: *runtime,
                feature_set: feature_set.clone(),
            })
        })
        .collect()
}

/// The variant a plugin's descriptor is read from when only one is built.
pub(crate) fn primary_variant(feature_sets: &[WasmFeatureSet]) -> BuildVariant {
    BuildVariant {
        runtime: BASE_RUNTIME,
        feature_set: primary_feature_set(feature_sets).clone(),
    }
}

/// Why a manifest's `runtimes` list is refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum RuntimeListError {
    NotAList,
    NotAString,
    Unknown {
        value: String,
    },
    /// A known runtime no component can be built for.
    NotBuildable {
        runtime: WasiTarget,
    },
    Duplicate {
        runtime: WasiTarget,
    },
    /// The list leaves out [`BASE_RUNTIME`].
    BaseRuntimeMissing,
}

impl fmt::Display for RuntimeListError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("package.metadata.scryer.runtimes ")?;
        match self {
            Self::NotAList => formatter.write_str("must be an array"),
            Self::NotAString => formatter.write_str("entries must be strings"),
            Self::Unknown { value } => write!(formatter, "has the unsupported value '{value}'"),
            Self::NotBuildable { runtime } => {
                write!(formatter, "may not list {runtime}: it has no components")
            }
            Self::Duplicate { runtime } => write!(formatter, "lists {runtime} twice"),
            Self::BaseRuntimeMissing => write!(formatter, "must include {BASE_RUNTIME}"),
        }
    }
}

impl std::error::Error for RuntimeListError {}

/// The runtimes a manifest asks for; [`BASE_RUNTIME`] alone when it does not
/// say.
pub(crate) fn parse_runtimes(
    scryer_metadata: Option<&toml_edit::Item>,
) -> Result<BTreeSet<WasiTarget>, RuntimeListError> {
    let Some(item) = scryer_metadata.and_then(|scryer| scryer.get("runtimes")) else {
        return Ok(BTreeSet::from([BASE_RUNTIME]));
    };
    let values = item.as_array().ok_or(RuntimeListError::NotAList)?;
    let mut runtimes = BTreeSet::new();
    for value in values {
        let value = value.as_str().ok_or(RuntimeListError::NotAString)?;
        let runtime: WasiTarget = from_wire(value).ok_or_else(|| RuntimeListError::Unknown {
            value: value.to_string(),
        })?;
        match runtime {
            WasiTarget::Wasip1 => return Err(RuntimeListError::NotBuildable { runtime }),
            WasiTarget::Wasip2 | WasiTarget::Wasip3 => {}
        }
        if !runtimes.insert(runtime) {
            return Err(RuntimeListError::Duplicate { runtime });
        }
    }
    if !runtimes.contains(&BASE_RUNTIME) {
        return Err(RuntimeListError::BaseRuntimeMissing);
    }
    Ok(runtimes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::WasmRequiredFeature;

    fn simd() -> WasmFeatureSet {
        WasmFeatureSet::new(vec![
            WasmRequiredFeature::Simd128,
            WasmRequiredFeature::RelaxedSimd,
        ])
    }

    fn runtimes(metadata: &str) -> Result<BTreeSet<WasiTarget>, RuntimeListError> {
        let document: toml_edit::DocumentMut = metadata.parse().expect("test metadata parses");
        parse_runtimes(Some(document.as_item()))
    }

    #[test]
    fn a_wasip2_artifact_name_names_no_runtime() {
        let baseline = BuildVariant {
            runtime: WasiTarget::Wasip2,
            feature_set: WasmFeatureSet::baseline(),
        };
        assert_eq!(baseline.wasm_file_name(), "plugin-v3.wasm");
        assert_eq!(
            baseline.compressed_file_name(ArtifactEncoding::Zst),
            "plugin-v3.wasm.zst"
        );
        let simd = BuildVariant {
            runtime: WasiTarget::Wasip2,
            feature_set: simd(),
        };
        assert_eq!(
            simd.compressed_file_name(ArtifactEncoding::Br),
            "plugin-v3-simd128-relaxed-simd.wasm.br"
        );
    }

    #[test]
    fn a_wasip3_artifact_name_carries_its_runtime() {
        let baseline = BuildVariant {
            runtime: WasiTarget::Wasip3,
            feature_set: WasmFeatureSet::baseline(),
        };
        assert_eq!(baseline.wasm_file_name(), "plugin-v3-wasip3.wasm");
        assert_eq!(
            baseline.compressed_file_name(ArtifactEncoding::Zst),
            "plugin-v3-wasip3.wasm.zst"
        );
        let simd = BuildVariant {
            runtime: WasiTarget::Wasip3,
            feature_set: simd(),
        };
        assert_eq!(
            simd.compressed_file_name(ArtifactEncoding::Br),
            "plugin-v3-wasip3-simd128-relaxed-simd.wasm.br"
        );
    }

    #[test]
    fn variants_are_every_runtime_with_every_feature_set() {
        let feature_sets = [WasmFeatureSet::baseline(), simd()];
        let variants = build_variants(
            &BTreeSet::from([WasiTarget::Wasip3, WasiTarget::Wasip2]),
            &feature_sets,
        );

        assert_eq!(
            variants
                .iter()
                .map(BuildVariant::wasm_file_name)
                .collect::<Vec<_>>(),
            [
                "plugin-v3.wasm",
                "plugin-v3-simd128-relaxed-simd.wasm",
                "plugin-v3-wasip3.wasm",
                "plugin-v3-wasip3-simd128-relaxed-simd.wasm",
            ]
        );
        assert_eq!(primary_variant(&feature_sets), variants[0]);
    }

    #[test]
    fn a_manifest_without_runtimes_builds_wasip2() {
        assert_eq!(parse_runtimes(None), Ok(BTreeSet::from([BASE_RUNTIME])));
        assert_eq!(
            runtimes("official = true"),
            Ok(BTreeSet::from([WasiTarget::Wasip2]))
        );
    }

    #[test]
    fn a_manifest_may_add_wasip3() {
        assert_eq!(
            runtimes(r#"runtimes = ["wasm32-wasip3", "wasm32-wasip2"]"#),
            Ok(BTreeSet::from([WasiTarget::Wasip2, WasiTarget::Wasip3]))
        );
    }

    #[test]
    fn a_runtime_list_is_refused_by_cause() {
        for (metadata, refusal) in [
            (r#"runtimes = "wasm32-wasip2""#, RuntimeListError::NotAList),
            ("runtimes = [2]", RuntimeListError::NotAString),
            (
                r#"runtimes = ["wasm32-wasip9"]"#,
                RuntimeListError::Unknown {
                    value: "wasm32-wasip9".to_string(),
                },
            ),
            (
                r#"runtimes = ["wasm32-wasip1", "wasm32-wasip2"]"#,
                RuntimeListError::NotBuildable {
                    runtime: WasiTarget::Wasip1,
                },
            ),
            (
                r#"runtimes = ["wasm32-wasip2", "wasm32-wasip2"]"#,
                RuntimeListError::Duplicate {
                    runtime: WasiTarget::Wasip2,
                },
            ),
            (
                r#"runtimes = ["wasm32-wasip3"]"#,
                RuntimeListError::BaseRuntimeMissing,
            ),
            ("runtimes = []", RuntimeListError::BaseRuntimeMissing),
        ] {
            assert_eq!(runtimes(metadata), Err(refusal), "{metadata}");
        }
    }
}
