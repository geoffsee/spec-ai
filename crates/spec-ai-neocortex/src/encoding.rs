//! Input encoding for the cortex.
//!
//! Cortical drive is produced by a fixed, seeded random projection from an
//! arbitrary-length input vector (normally a text embedding) onto the L4
//! excitatory population, followed by k-winners sparsification. The
//! projection is defined by a hash of the seed and the (input, output) index
//! pair rather than a stored matrix, so the same seed gives the same
//! projection for any input dimensionality without allocating one matrix per
//! dimension.

use serde::{Deserialize, Serialize};

/// Default fraction of output units that stay active after sparsification.
pub const DEFAULT_SPARSITY: f32 = 0.15;

/// Default peak drive amplitude (nS) for the strongest winner.
pub const DEFAULT_DRIVE_NS: f32 = 2.0;

/// Dimensionality of the bag-of-words vector used by the text fallback.
pub const TEXT_FEATURE_DIM: usize = 1024;

/// Minimum share of the peak amplitude any winner receives, so every winner
/// is driven above threshold while still being graded by projection strength.
const WINNER_FLOOR: f32 = 0.6;

const MIX_IN: u64 = 0x9E37_79B9_7F4A_7C15;
const MIX_OUT: u64 = 0xC2B2_AE3D_27D4_EB4F;

fn splitmix64(mut x: u64) -> u64 {
    x = x.wrapping_add(MIX_IN);
    let mut z = x;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// Sparse random projection from an input vector to a cortical drive pattern.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SparseProjection {
    /// Number of output units (normally the L4 excitatory count).
    output_dim: usize,
    /// Seed defining the projection.
    seed: u64,
    /// Fraction of output units that stay active.
    sparsity: f32,
    /// Peak drive amplitude in nS.
    drive_ns: f32,
}

impl SparseProjection {
    /// Projection onto `output_dim` units with default sparsity and amplitude.
    pub fn new(output_dim: usize, seed: u64) -> Self {
        Self {
            output_dim,
            seed,
            sparsity: DEFAULT_SPARSITY,
            drive_ns: DEFAULT_DRIVE_NS,
        }
    }

    /// Projection with an explicit sparsity and peak amplitude.
    pub fn with_params(output_dim: usize, seed: u64, sparsity: f32, drive_ns: f32) -> Self {
        Self {
            output_dim,
            seed,
            sparsity: sparsity.clamp(1e-3, 1.0),
            drive_ns: drive_ns.max(0.0),
        }
    }

    /// Number of output units.
    pub fn output_dim(&self) -> usize {
        self.output_dim
    }

    /// Seed defining the projection.
    pub fn seed(&self) -> u64 {
        self.seed
    }

    /// Peak drive amplitude in nS.
    pub fn drive_ns(&self) -> f32 {
        self.drive_ns
    }

    /// Number of active output units.
    pub fn k_winners(&self) -> usize {
        ((self.output_dim as f32 * self.sparsity).round() as usize).clamp(1, self.output_dim)
    }

    /// Projection weight for input dimension `i` onto output unit `j`.
    fn weight(&self, i: usize, j: usize) -> f32 {
        let h = splitmix64(
            self.seed
                ^ (i as u64).wrapping_mul(MIX_IN)
                ^ (j as u64).wrapping_mul(MIX_OUT).rotate_left(17),
        );
        if h & 1 == 0 { -1.0 } else { 1.0 }
    }

    /// Project `input` and return the raw (dense, signed) projection.
    pub fn project(&self, input: &[f32]) -> Vec<f32> {
        let mut out = vec![0.0; self.output_dim];
        if input.is_empty() || self.output_dim == 0 {
            return out;
        }
        let norm = input.iter().map(|v| v * v).sum::<f32>().sqrt();
        if norm <= 0.0 || !norm.is_finite() {
            return out;
        }
        // Dividing by sqrt(dim) keeps the projection variance (and therefore
        // the drive amplitude) independent of the input dimensionality.
        let scale = 1.0 / (norm * (input.len() as f32).sqrt());
        for (j, slot) in out.iter_mut().enumerate() {
            let mut sum = 0.0;
            for (i, &v) in input.iter().enumerate() {
                sum += self.weight(i, j) * v;
            }
            *slot = sum * scale;
        }
        out
    }

    /// Encode `input` as a sparse, non-negative drive pattern of length
    /// [`Self::output_dim`]. An empty or all-zero input encodes to all zeros.
    pub fn encode(&self, input: &[f32]) -> Vec<f32> {
        let projected = self.project(input);
        let mut drive = vec![0.0; self.output_dim];
        let k = self.k_winners();
        let mut order: Vec<usize> = (0..self.output_dim).collect();
        order.sort_by(|&a, &b| projected[b].total_cmp(&projected[a]).then(a.cmp(&b)));
        let peak = order.first().map(|&j| projected[j]).unwrap_or(0.0);
        if peak <= 0.0 {
            return drive;
        }
        for &j in order.iter().take(k) {
            let share = (projected[j] / peak).clamp(0.0, 1.0);
            drive[j] = self.drive_ns * (WINNER_FLOOR + (1.0 - WINNER_FLOOR) * share);
        }
        drive
    }

    /// Encode text through the same projection, using a feature-hashed
    /// bag-of-words vector. Only for callers with no embedding provider:
    /// overlap between texts reflects shared tokens, not meaning.
    pub fn encode_text(&self, text: &str) -> Vec<f32> {
        self.encode(&feature_hash_text(text, TEXT_FEATURE_DIM))
    }

    /// Indices of the active units of `encode`, for overlap comparisons.
    pub fn active_units(&self, input: &[f32]) -> Vec<usize> {
        self.encode(input)
            .iter()
            .enumerate()
            .filter(|&(_, &v)| v > 0.0)
            .map(|(i, _)| i)
            .collect()
    }
}

/// Map a dense drive pattern onto the indices of a sparse distributed
/// representation of `dimensions` bits, keeping the `active_bits` strongest
/// units. Equal drive values are broken by index so the mapping is stable.
pub fn drive_to_sdr_indices(drive: &[f32], dimensions: usize, active_bits: usize) -> Vec<usize> {
    if drive.is_empty() || dimensions == 0 || active_bits == 0 {
        return Vec::new();
    }
    let mut spread = vec![0.0f32; dimensions];
    for (i, &v) in drive.iter().enumerate() {
        if v <= 0.0 {
            continue;
        }
        // Each driven unit addresses a block of SDR bits, so a k-winner drive
        // pattern becomes a k-block SDR with the same overlap structure.
        let block = dimensions / drive.len().max(1);
        let base = (i * dimensions) / drive.len().max(1);
        for b in 0..block.max(1) {
            let idx = base + b;
            if idx < dimensions {
                spread[idx] += v;
            }
        }
    }
    let mut order: Vec<usize> = (0..dimensions).filter(|&i| spread[i] > 0.0).collect();
    order.sort_by(|&a, &b| spread[b].total_cmp(&spread[a]).then(a.cmp(&b)));
    order.truncate(active_bits);
    order.sort_unstable();
    order
}

/// Feature-hash `text` into a fixed-length bag-of-words vector.
pub fn feature_hash_text(text: &str, dim: usize) -> Vec<f32> {
    let mut v = vec![0.0; dim.max(1)];
    if dim == 0 {
        return v;
    }
    for token in text
        .split(|c: char| !c.is_alphanumeric())
        .filter(|t| !t.is_empty())
    {
        let lowered = token.to_lowercase();
        let mut h = 0u64;
        for b in lowered.as_bytes() {
            h = splitmix64(h ^ u64::from(*b));
        }
        let idx = (h % dim as u64) as usize;
        // Signed counts keep unrelated token sets closer to orthogonal.
        let sign = if h & (1 << 63) == 0 { -1.0 } else { 1.0 };
        v[idx] += sign;
    }
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    fn overlap(a: &[usize], b: &[usize]) -> usize {
        a.iter().filter(|i| b.contains(i)).count()
    }

    fn pseudo_embedding(seed: u64, dim: usize) -> Vec<f32> {
        let mut rng = fastrand::Rng::with_seed(seed);
        (0..dim).map(|_| rng.f32() * 2.0 - 1.0).collect()
    }

    #[test]
    fn test_projection_is_deterministic_for_same_seed() {
        let input = pseudo_embedding(7, 384);
        let a = SparseProjection::new(64, 42).encode(&input);
        let b = SparseProjection::new(64, 42).encode(&input);
        assert_eq!(a, b);
        let other_seed = SparseProjection::new(64, 43).encode(&input);
        assert_ne!(a, other_seed);
    }

    #[test]
    fn test_projection_sparsity_and_amplitude() {
        let proj = SparseProjection::new(64, 42);
        let drive = proj.encode(&pseudo_embedding(1, 384));
        let active = drive.iter().filter(|&&v| v > 0.0).count();
        assert_eq!(active, proj.k_winners());
        let peak = drive.iter().fold(0.0f32, |a, &b| a.max(b));
        assert!((peak - proj.drive_ns()).abs() < 1e-6);
        for &v in &drive {
            assert!(v >= 0.0 && v <= proj.drive_ns() + 1e-6);
        }
    }

    #[test]
    fn test_projection_similar_inputs_overlap() {
        let proj = SparseProjection::new(64, 42);
        let base = pseudo_embedding(11, 384);
        let noise = pseudo_embedding(12, 384);
        let similar: Vec<f32> = base.iter().zip(&noise).map(|(b, n)| b + 0.05 * n).collect();
        let unrelated = pseudo_embedding(99, 384);

        let a = proj.active_units(&base);
        let b = proj.active_units(&similar);
        let c = proj.active_units(&unrelated);

        let k = proj.k_winners();
        assert!(
            overlap(&a, &b) * 10 >= k * 7,
            "similar inputs should share most winners: {}/{}",
            overlap(&a, &b),
            k
        );
        assert!(
            overlap(&a, &c) * 2 <= k,
            "unrelated inputs should share few winners: {}/{}",
            overlap(&a, &c),
            k
        );
    }

    #[test]
    fn test_projection_handles_any_input_dim() {
        let proj = SparseProjection::new(64, 42);
        for dim in [8usize, 64, 384, 1536] {
            let drive = proj.encode(&pseudo_embedding(dim as u64, dim));
            assert_eq!(drive.len(), 64);
            assert_eq!(
                drive.iter().filter(|&&v| v > 0.0).count(),
                proj.k_winners(),
                "dim {dim}"
            );
            let peak = drive.iter().fold(0.0f32, |a, &b| a.max(b));
            assert!((peak - proj.drive_ns()).abs() < 1e-6, "dim {dim}");
        }
    }

    #[test]
    fn test_projection_zero_input_is_silent() {
        let proj = SparseProjection::new(64, 42);
        assert!(proj.encode(&[]).iter().all(|&v| v == 0.0));
        assert!(proj.encode(&vec![0.0; 384]).iter().all(|&v| v == 0.0));
    }

    #[test]
    fn test_text_fallback_overlaps_on_shared_tokens() {
        let proj = SparseProjection::new(64, 42);
        let a = proj.active_units(&feature_hash_text(
            "list the files in the project directory",
            TEXT_FEATURE_DIM,
        ));
        let b = proj.active_units(&feature_hash_text(
            "list the files in the project folder",
            TEXT_FEATURE_DIM,
        ));
        let c = proj.active_units(&feature_hash_text(
            "explain quantum chromodynamics to a cat",
            TEXT_FEATURE_DIM,
        ));
        let k = proj.k_winners();
        assert!(
            overlap(&a, &b) * 2 > overlap(&a, &c) * 2 + 1,
            "shared-token texts should overlap more: {} vs {} (k={k})",
            overlap(&a, &b),
            overlap(&a, &c)
        );
    }

    #[test]
    fn test_text_fallback_is_deterministic() {
        let proj = SparseProjection::new(64, 42);
        assert_eq!(
            proj.encode_text("hello cortex"),
            proj.encode_text("hello cortex")
        );
        assert_ne!(
            proj.encode_text("hello cortex"),
            proj.encode_text("goodbye cortex")
        );
    }
}
