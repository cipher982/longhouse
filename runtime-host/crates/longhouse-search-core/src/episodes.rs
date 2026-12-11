//! Pure episode embedding integrity validation and coverage reporting.

use serde::{Deserialize, Serialize};

pub const ACTIVE_EMBEDDING_MODEL: &str = "google/embeddinggemma-300m";
pub const ACTIVE_EMBEDDING_DIMS: usize = 256;
const NORM_TOLERANCE: f32 = 1e-4;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VectorValidity {
    Valid,
    NonFinite,
    Unnormalized,
}

/// Validate one f32 embedding slice: finite and L2-normalized within `1e-4` of `1.0`.
pub fn validate_unit_vector(vec: &[f32]) -> VectorValidity {
    let mut sum_sq: f64 = 0.0;
    for &x in vec {
        if !x.is_finite() {
            return VectorValidity::NonFinite;
        }
        let d = x as f64;
        sum_sq += d * d;
    }
    let norm = sum_sq.sqrt() as f32;
    if (norm - 1.0).abs() > NORM_TOLERANCE {
        return VectorValidity::Unnormalized;
    }
    VectorValidity::Valid
}

/// Decode little-endian f32 bytes into a `Vec<f32>` without unsafe code.
pub fn decode_f32_le(bytes: &[u8], expected_dims: usize) -> Option<Vec<f32>> {
    if bytes.len() != expected_dims.checked_mul(4)? {
        return None;
    }
    let mut out = Vec::with_capacity(expected_dims);
    for chunk in bytes.chunks_exact(4) {
        out.push(f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]));
    }
    Some(out)
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct EmbeddingCoverage {
    pub integrity_ready: bool,
    pub complete: bool,
    pub unpublished_sessions: usize,
    pub expected_sessions: usize,
    pub published_sessions: usize,
    pub expected_episodes: usize,
    pub current_episodes: usize,
    pub invalid_vectors: usize,
    pub unnormalized_vectors: usize,
    pub unlocatable_episodes: usize,
    pub episode_count_mismatches: usize,
    pub missing_session_ids: Vec<String>,
    pub stale: bool,
}

impl EmbeddingCoverage {
    pub fn empty() -> Self {
        Self {
            integrity_ready: false,
            complete: false,
            unpublished_sessions: 0,
            expected_sessions: 0,
            published_sessions: 0,
            expected_episodes: 0,
            current_episodes: 0,
            invalid_vectors: 0,
            unnormalized_vectors: 0,
            unlocatable_episodes: 0,
            episode_count_mismatches: 0,
            missing_session_ids: Vec::new(),
            stale: false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_unit_nonfinite_and_unnormalized_vectors() {
        assert_eq!(
            validate_unit_vector(&[1.0, 0.0, 0.0]),
            VectorValidity::Valid
        );
        assert_eq!(
            validate_unit_vector(&[f32::NAN, 0.0]),
            VectorValidity::NonFinite
        );
        assert_eq!(
            validate_unit_vector(&[2.0, 0.0]),
            VectorValidity::Unnormalized
        );
        assert_eq!(
            validate_unit_vector(&[0.0, 0.0]),
            VectorValidity::Unnormalized
        );
    }
}
