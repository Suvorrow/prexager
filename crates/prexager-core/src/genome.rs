//! Core domain types for genomic data representation in Prexager.
//!
//! These types are owned by `prexager-core` and form the contract between
//! the I/O layer (`prexager-io`) and the rendering/simulation layers.
//! No third-party type (e.g., `cooler-rs`) should appear in this module.

//---------------------------------------------------------------------------------------------
// 1. Identity Types (dense integer identity, no string keys in hot paths)
//---------------------------------------------------------------------------------------------

/// Dense integer identifier for a chromosome. Zero-based.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ChromosomeId(pub u32);

/// Dense integer identifier for a genomic bin. Zero-based, global across all chromosomes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct BinId(pub u32);

//---------------------------------------------------------------------------------------------
// 2. Metadata & Topology
//---------------------------------------------------------------------------------------------

/// Topology and identity information for a single chromosome within a dataset.
///
/// `start_bin` is the global bin index where this chromosome begins; it enables
/// O(1) mapping from a `BinId` back to its owning chromosome in hot-path code
/// (e.g., picking, shader coloring) without binary search.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct ChromosomeSpec {
    pub id: ChromosomeId,
    pub name: String,
    pub length_bp: u64,
    pub start_bin: u32,
}

impl ChromosomeSpec {
    /// Constructs a new `ChromosomeSpec`.
    #[must_use]
    pub fn new(id: ChromosomeId, name: impl Into<String>, length_bp: u64, start_bin: u32) -> Self {
        Self {
            id,
            name: name.into(),
            length_bp,
            start_bin,
        }
    }
}

/// Metadata for a single-resolution `.cool` contact matrix.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct CoolerMetadata {
    pub resolution_bp: u32,
    pub bin_count: u32,
    pub chromosomes: Vec<ChromosomeSpec>,
}

impl CoolerMetadata {
    /// Constructs a new `CoolerMetadata`.
    #[must_use]
    pub fn new(resolution_bp: u32, bin_count: u32, chromosomes: Vec<ChromosomeSpec>) -> Self {
        Self {
            resolution_bp,
            bin_count,
            chromosomes,
        }
    }
}

/// Index of a multi-resolution `.mcool` file.
///
/// Allows the user to select a resolution before loading the full contact
/// matrix into memory.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct McoolIndex {
    /// Available resolutions in base pairs, e.g. `[1000, 5000, 10000, 1_000_000]`.
    pub resolutions: Vec<u32>,
    /// Metadata for each corresponding resolution (parallel to `resolutions`).
    pub metadata_per_resolution: Vec<CoolerMetadata>,
}

impl McoolIndex {
    /// Constructs a new `McoolIndex`.
    ///
    /// # Panics
    ///
    /// Panics in debug mode if the two vectors have different lengths.
    #[must_use]
    pub fn new(resolutions: Vec<u32>, metadata_per_resolution: Vec<CoolerMetadata>) -> Self {
        debug_assert_eq!(
            resolutions.len(),
            metadata_per_resolution.len(),
            "McoolIndex: resolutions and metadata vectors must have equal length"
        );
        Self {
            resolutions,
            metadata_per_resolution,
        }
    }
}

//---------------------------------------------------------------------------------------------
// 3. Balancing Weights
//---------------------------------------------------------------------------------------------

/// ICE or KR normalization weights.
///
/// `weights[bin_id.0 as usize]` is the multiplier for that bin.
/// A weight of 0.0 or `NaN` typically indicates a blacklisted or unmappable bin.
#[derive(Debug, Clone)]
pub struct BinWeights {
    pub values: Vec<f32>,
}

impl BinWeights {
    /// Wraps an existing weight vector.
    #[must_use]
    pub fn new(values: Vec<f32>) -> Self {
        Self { values }
    }

    /// Returns the weight for a given bin, or `None` if the index is out of range.
    #[inline]
    #[must_use]
    pub fn get(&self, bin: BinId) -> Option<f32> {
        self.values.get(bin.0 as usize).copied()
    }
}

//---------------------------------------------------------------------------------------------
// 4. Genomic Region (resolution-independent load request)
//---------------------------------------------------------------------------------------------

/// A resolution-independent description of a genomic region to load.
///
/// This type is constructed by the UI/renderer and consumed by `prexager-io`,
/// which converts it into cooler-rs's internal `Region` behind the ACL boundary.
/// The cooler-rs `Region` type never appears in this crate or in any public API.
///
/// Regions are expressed in biological coordinates (chromosome + base pairs),
/// not bin indices. The I/O layer resolves them to bins using the file's native resolution,
/// so callers never need to know the resolution in advance.
///
/// # Forward Compatibility
/// This enum is `#[non_exhaustive]` to permit future variants. All current variants
/// are `Copy`. If a future-variant introduces non-`Copy` data, `Copy` will be removed
/// in a major-version bump. Callers that depend on `Copy` should be prepared for this transition.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum GenomicRegion {
    /// The entire genome. Only valid at coarse resolutions.
    WholeGenome,

    /// A single chromosome, identified by its dense index.
    Chromosome(ChromosomeId),

    /// A half-open base-pair range `[start_bp, end_bp)` within one chromosome.
    BasePairRange {
        chr: ChromosomeId,
        start_bp: u64,
        end_bp: u64,
    },
}

impl GenomicRegion {
    /// Constructs a half-open base-pair range `[start_bp, end_bp)`.
    ///
    /// This is the only variant with a dedicated constructor because it carries
    /// an invariant (`start_bp < end_bp`) that benefits from centralized enforcement.
    ///
    /// # Panics
    /// Panics in debug builds if `start_bp >= end_bp`. In release builds, the invariant
    /// is not checked; the I/O layer is responsible for validating and gracefully
    /// handling degenerate ranges.
    #[must_use]
    #[inline]
    pub fn base_pair_range(chr: ChromosomeId, start_bp: u64, end_bp: u64) -> Self {
        debug_assert!(
            start_bp < end_bp,
            "GenomicRegion::base_pair_range: start_bp ({start_bp}) must be < end_bp ({end_bp})"
        );
        Self::BasePairRange {
            chr,
            start_bp,
            end_bp,
        }
    }

    /// Returns `true` if this region covers the entire genome.
    #[must_use]
    #[inline]
    pub const fn is_whole_genome(&self) -> bool {
        matches!(self, Self::WholeGenome)
    }

    /// Extracts the chromosome ID if this is a chromosome-scoped region.
    /// Returns `None` for `WholeGenome`.
    #[must_use]
    #[inline]
    pub const fn chromosome_id(&self) -> Option<ChromosomeId> {
        match self {
            Self::Chromosome(id) => Some(*id),
            Self::BasePairRange { chr, .. } => Some(*chr),
            Self::WholeGenome => None,
        }
    }
}
