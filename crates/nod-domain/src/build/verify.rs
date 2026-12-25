//! Pure output verification/comparison primitives shared by verifier ports.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::build::descriptor::OutputName;
use crate::build::descriptor::VerificationMode;
use crate::build::error::BuildError;
use crate::build::model::{BuildOutputEvidence, CanonicalDigest, VerificationRecord};

/// Canonical content/NAR digest for one declared output.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CanonicalOutputDigest {
    /// Output name.
    pub output: OutputName,
    /// Canonical content/NAR digest.
    pub digest: CanonicalDigest,
}

/// Sorts/deduplicates canonical output digests by output name; rejects
/// duplicate output names with conflicting digests.
pub fn normalize_output_digests(
    digests: &[CanonicalOutputDigest],
) -> Result<Vec<CanonicalOutputDigest>, BuildError> {
    let mut sorted = digests.to_vec();
    sorted.sort_by(|left, right| left.output.cmp(&right.output));
    for pair in sorted.windows(2) {
        if pair[0].output == pair[1].output && pair[0].digest != pair[1].digest {
            return Err(BuildError::VerificationFailed(format!(
                "conflicting canonical digests for output `{}`",
                pair[0].output
            )));
        }
    }
    sorted.dedup();
    Ok(sorted)
}

/// Compares canonical output digests from two independent rebuilds.
///
/// Output sets must match exactly and every digest must be equal; mismatch or
/// missing output is a typed verification failure (never silently ignored).
pub fn compare_rebuild_digests(
    first: &[CanonicalOutputDigest],
    second: &[CanonicalOutputDigest],
) -> Result<(), BuildError> {
    let first = normalize_output_digests(first)?;
    let second = normalize_output_digests(second)?;
    if first.len() != second.len() {
        return Err(BuildError::VerificationFailed(format!(
            "rebuild output count mismatch: first has {}, second has {}",
            first.len(),
            second.len()
        )));
    }
    for (left, right) in first.iter().zip(second.iter()) {
        if left.output != right.output {
            return Err(BuildError::VerificationFailed(format!(
                "rebuild output set mismatch: `{}` vs `{}`",
                left.output, right.output
            )));
        }
        if left.digest != right.digest {
            return Err(BuildError::VerificationFailed(format!(
                "rebuild digest mismatch for output `{}`: {} vs {}",
                left.output, left.digest, right.digest
            )));
        }
    }
    Ok(())
}

/// Extracts canonical digests from output evidence, requiring sorted unique
/// outputs and non-empty evidence.
pub fn digests_from_evidence(
    evidence: &[BuildOutputEvidence],
) -> Result<Vec<CanonicalOutputDigest>, BuildError> {
    if evidence.is_empty() {
        return Err(BuildError::VerificationFailed(
            "output evidence is empty".into(),
        ));
    }
    let digests: Vec<CanonicalOutputDigest> = evidence
        .iter()
        .map(|entry| CanonicalOutputDigest {
            output: entry.output.clone(),
            digest: entry.canonical_digest.clone(),
        })
        .collect();
    normalize_output_digests(&digests)
}

/// Verifies a verification record is for the required mode and passed.
pub fn require_verified_record(
    record: Option<&VerificationRecord>,
    required: VerificationMode,
) -> Result<(), BuildError> {
    let Some(record) = record else {
        return Err(BuildError::VerificationFailed(
            "output has no verification record".into(),
        ));
    };
    if !record.mode.satisfies(required) {
        return Err(BuildError::VerificationFailed(format!(
            "verification mode `{}` does not satisfy required `{}`",
            record.mode.as_str(),
            required.as_str()
        )));
    }
    if !record.verified {
        return Err(BuildError::VerificationFailed(
            record
                .detail
                .clone()
                .unwrap_or_else(|| "verification did not pass".into()),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::build::descriptor::OutputName;
    use crate::build::model::CanonicalDigest;

    fn digest(output: &str, nibble: char) -> CanonicalOutputDigest {
        CanonicalOutputDigest {
            output: OutputName::parse(output).unwrap(),
            digest: CanonicalDigest::sha256_hex(&nibble.to_string().repeat(64)).unwrap(),
        }
    }

    #[test]
    fn rebuild_comparison_requires_equal_output_sets_and_digests() {
        let first = vec![digest("out", 'a'), digest("dev", 'b')];
        let second = vec![digest("dev", 'b'), digest("out", 'a')];
        compare_rebuild_digests(&first, &second).unwrap();
        let mismatch = vec![digest("out", 'c'), digest("dev", 'b')];
        assert!(matches!(
            compare_rebuild_digests(&first, &mismatch),
            Err(BuildError::VerificationFailed(_))
        ));
        let missing = vec![digest("out", 'a')];
        assert!(matches!(
            compare_rebuild_digests(&first, &missing),
            Err(BuildError::VerificationFailed(_))
        ));
        let other_output = vec![digest("other", 'a'), digest("dev", 'b')];
        assert!(matches!(
            compare_rebuild_digests(&first, &other_output),
            Err(BuildError::VerificationFailed(_))
        ));
        let conflicting = vec![digest("out", 'a'), digest("out", 'b')];
        assert!(matches!(
            normalize_output_digests(&conflicting),
            Err(BuildError::VerificationFailed(_))
        ));
    }

    #[test]
    fn verified_records_must_match_or_strengthen_required_mode() {
        let trusted = VerificationRecord::verified(VerificationMode::TrustedBuilder);
        require_verified_record(Some(&trusted), VerificationMode::TrustedBuilder).unwrap();
        assert!(
            require_verified_record(Some(&trusted), VerificationMode::ContentAddressed).is_err()
        );
        let rebuild = VerificationRecord::verified(VerificationMode::RebuildVerify);
        require_verified_record(Some(&rebuild), VerificationMode::ContentAddressed).unwrap();
        let pending = VerificationRecord::pending(VerificationMode::TrustedBuilder, "wait");
        assert!(require_verified_record(Some(&pending), VerificationMode::TrustedBuilder).is_err());
        assert!(require_verified_record(None, VerificationMode::TrustedBuilder).is_err());
    }
}
