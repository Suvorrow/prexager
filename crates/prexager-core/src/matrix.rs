use crate::genome::{BinId, GenomicRegion};
use thiserror::Error;

//---------------------------------------------------------------------------------------------
// Contact Matrix: CSR (Compressed Sparse Row)
//---------------------------------------------------------------------------------------------

/// Errors raised when CSR invariants are violated.
#[derive(Debug, Error)]
pub enum CsrError {
    #[error("CSR offsets length ({actual}) must be exactly bin_count + 1 ({expected})")]
    InvalidOffsetsLength { actual: usize, expected: usize },

    #[error("CSR columns length ({columns_len}) must match values length ({values_len})")]
    MismatchedDataLengths {
        columns_len: usize,
        values_len: usize,
    },

    #[error("CSR offsets must be monotonically non-decreasing")]
    NonMonotonicOffsets,
}

/// Errors arising from invalid `ContactWindow` construction.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum ContactWindowError {
    #[error("CSR offsets length mismatch: expected {expected}, got {actual}")]
    OffsetLengthMismatch { expected: usize, actual: usize },

    #[error("CSR column index {col} out of bounds for bin_count {bin_count}")]
    ColumnOutOfBounds { col: u32, bin_count: u32 },

    #[error("CSR contains lower-triangle entry at ({row}, {col}); upper-triangle only required")]
    LowerTriangleEntry { row: u32, col: u32 },

    #[error(
        "global index overflow: start_bin ({start_bin}) + bin_count ({bin_count}) exceeds u32::MAX"
    )]
    GlobalIndexOverflow { start_bin: u32, bin_count: u32 },
}

/// Compressed Sparse Row representation of a Hi-C contact matrix.
///
/// Mirrors the `.cool` sparse-pixel schema.
/// For a matrix of `bin_count` bins:
/// - `offsets` has length `bin_count + 1`.
/// - The contacts for bin `i` are `columns[offsets[i]..offsets[i+1]]` with
///   matching values in `values[offsets[i]..offsets[i+1]]`.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct ContactCSR {
    /// Length: `bin_count + 1`.
    pub offsets: Vec<u64>,
    /// Column indices (bin2_id) for each non-zero contact.
    pub columns: Vec<u32>,
    /// Contact frequencies (or balanced values) for each non-zero contact.
    pub values: Vec<f32>,
}

impl ContactCSR {
    /// Validates CSR invariants and constructs a `ContactCSR`.
    ///
    /// Prevents silent memory corruption and out-of-bounds reads in hot-path
    /// code that slices this matrix (determinism and stability).
    pub fn try_new(
        offsets: Vec<u64>,
        columns: Vec<u32>,
        values: Vec<f32>,
        bin_count: u32,
    ) -> Result<Self, CsrError> {
        let expected_offsets_len = bin_count as usize + 1;
        if offsets.len() != expected_offsets_len {
            return Err(CsrError::InvalidOffsetsLength {
                actual: offsets.len(),
                expected: expected_offsets_len,
            });
        }
        if columns.len() != values.len() {
            return Err(CsrError::MismatchedDataLengths {
                columns_len: columns.len(),
                values_len: values.len(),
            });
        }

        // Verify monotonicity — critical for safe slicing.
        for window in offsets.windows(2) {
            if window[0] > window[1] {
                return Err(CsrError::NonMonotonicOffsets);
            }
        }

        // `Self { ... }` is valid here because we are inside the same crate
        // that defines the `#[non_exhaustive]` struct.
        Ok(Self {
            offsets,
            columns,
            values,
        })
    }

    /// Returns the slice of column indices belonging to `bin`.
    #[inline]
    #[must_use]
    pub fn columns_for_bin(&self, bin: BinId) -> &[u32] {
        let start = self.offsets[bin.0 as usize] as usize;
        let end = self.offsets[bin.0 as usize + 1] as usize;
        &self.columns[start..end]
    }

    /// Returns the slice of values belonging to `bin`.
    #[inline]
    #[must_use]
    pub fn values_for_bin(&self, bin: BinId) -> &[f32] {
        let start = self.offsets[bin.0 as usize] as usize;
        let end = self.offsets[bin.0 as usize + 1] as usize;
        &self.values[start..end]
    }

    /// Orientation-agnostic point lookup for an upper-triangle CSR.
    ///
    /// Assumes `row <= col` (caller is responsible for canonical ordering).
    /// Returns `None` if `row` is out of range or no contact exists at `(row, col)`.
    /// Uses binary search within the row's sorted column slice.
    #[inline]
    #[must_use]
    pub fn get_contact(&self, row: u32, col: u32) -> Option<f32> {
        let row_idx = usize::try_from(row).ok()?;
        let start = usize::try_from(*self.offsets.get(row_idx)?).ok()?;
        let end = usize::try_from(*self.offsets.get(row_idx + 1)?).ok()?;

        let row_columns = self.columns.get(start..end)?;
        let row_values = self.values.get(start..end)?;

        row_columns.binary_search(&col).ok().map(|i| row_values[i])
    }
}

/// A loaded window of the contact matrix: a region-local CSR plus the metadata
/// needed to map its indices back to the genome.
///
/// # Invariants
/// - `csr.offsets.len() == bin_count + 1`
/// - All CSR column indices are in `0..bin_count` (region-local)
/// - CSR stores upper-triangle only (`col >= row` for every stored entry)
/// - `start_bin + bin_count <= u32::MAX` (no overflow on global mapping)
///
/// # Indexing Convention
/// The CSR uses region-local bin indices in `0..bin_count`. To recover a global
/// bin index, use [`to_global_bin`](Self::to_global_bin). This keeps the CSR compact
/// and lets the caller anchor it to 3D positions via the region's global offset.
///
/// # Symmetry
/// Only the upper triangle is stored. Use [`get_contact`](Self::get_contact) for
/// orientation-agnostic lookups. Direct CSR access via [`csr`](Self::csr) requires
/// manual `(min(i,j), max(i,j))` normalization.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct ContactWindow {
    /// The sparse contacts, region-local, upper-triangle only.
    csr: ContactCSR,
    /// The region that was requested.
    region: GenomicRegion,
    /// Global bin index of the first bin in this window.
    start_bin: u32,
    /// Number of bins spanned by this window.
    bin_count: u32,
    /// Resolution (bin size in bp) of the loaded data.
    resolution_bp: u32,
}

impl ContactWindow {
    /// Constructs a new contact window with validated invariants.
    ///
    /// # Errors
    /// Returns [`ContactWindowError`] if any invariant is violated:
    /// - `csr.offsets.len() != bin_count + 1`
    /// - Any CSR column index is out of bounds (`>= bin_count`)
    /// - CSR contains lower-triangle entries (violates upper-triangle invariant)
    /// - `start_bin + bin_count` overflows `u32`
    pub fn new(
        csr: ContactCSR,
        region: GenomicRegion,
        start_bin: u32,
        bin_count: u32,
        resolution_bp: u32,
    ) -> Result<Self, ContactWindowError> {
        // 1. Validate CSR structure mathes declared window dimensions.
        let expected_offsets = bin_count as usize + 1;
        if csr.offsets.len() != expected_offsets {
            return Err(ContactWindowError::OffsetLengthMismatch {
                expected: expected_offsets,
                actual: csr.offsets.len(),
            });
        }

        // 2. Validate all column indices are within region-local bounds and
        // enforce upper-triangle invariant. 0(nnz) cold-path cost.
        for row in 0..bin_count {
            let start = csr.offsets[row as usize] as usize;
            let end = csr.offsets[row as usize + 1] as usize;
            for &col in &csr.columns[start..end] {
                if col >= bin_count {
                    return Err(ContactWindowError::ColumnOutOfBounds { col, bin_count });
                }
                if col < row {
                    return Err(ContactWindowError::LowerTriangleEntry { row, col });
                }
            }
        }

        // 3. Validate global index space doesn't overflow.
        start_bin
            .checked_add(bin_count)
            .ok_or(ContactWindowError::GlobalIndexOverflow {
                start_bin,
                bin_count,
            })?;

        Ok(Self {
            csr,
            region,
            start_bin,
            bin_count,
            resolution_bp,
        })
    }

    /// Returns the underlying CSR for direct access.
    ///
    /// (!!!) Indices are region-local and upper-triangle only. Prefer
    /// [`get_contact`](Self::get_contact) for orientation-agnostic queries.
    #[inline]
    #[must_use]
    pub const fn csr(&self) -> &ContactCSR {
        &self.csr
    }

    /// Returns the genomic region this window covers.
    #[inline]
    #[must_use]
    pub const fn region(&self) -> &GenomicRegion {
        &self.region
    }

    /// Returns the global bin index of the first bin in this window.
    #[inline]
    #[must_use]
    pub const fn start_bin(&self) -> u32 {
        self.start_bin
    }

    /// Returns the number of bins spanned by this window.
    #[inline]
    #[must_use]
    pub const fn bin_count(&self) -> u32 {
        self.bin_count
    }

    /// Returns the resolution (bin size in base pairs).
    #[inline]
    #[must_use]
    pub const fn resolution_bp(&self) -> u32 {
        self.resolution_bp
    }

    /// Maps a region-local bin index to a global bin index.
    ///
    /// # Panics
    /// Panics in debug builds if `local_bin >= bin_count`. In release builds,
    /// the addition is guaranteed not to overflow because construction validates
    /// `start_bin + bin_count <= u32::MAX`.
    #[inline]
    #[must_use]
    pub const fn to_global_bin(&self, local_bin: u32) -> u32 {
        debug_assert!(
            local_bin < self.bin_count,
            "ContactWindow::to_global_bin: local_bin >= bin_count"
        );
        self.start_bin + local_bin
    }

    /// Orientation-agnostic contact lookup between two region-local bins.
    ///
    /// Returns `None` if either index is out of bounds or no contact exists.
    /// This is the canonical symmetric accessor - prefer over direct CSR indexing
    /// for all point queries (picking, inspection, restraint lookup).
    #[inline]
    #[must_use]
    pub fn get_contact(&self, i: u32, j: u32) -> Option<f32> {
        if i >= self.bin_count || j >= self.bin_count {
            return None;
        }
        // Canonical upper-triangle orientation: row <= col.
        let (row, col) = if i <= j { (i, j) } else { (j, i) };
        self.csr.get_contact(row, col)
    }
}

/// Identity-based equality: two windows are equal if they describe the same
/// genomic region at the same resolution. CSR content is derived data and is not
/// compared (avoid O(nnz) comparison cost).
impl PartialEq for ContactWindow {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.region == other.region
            && self.start_bin == other.start_bin
            && self.bin_count == other.bin_count
            && self.resolution_bp == other.resolution_bp
    }
}

impl Eq for ContactWindow {}
