//! Anti-Corruption Layer (ACL) for `.cool` (HDF5-based) genomic contact matrices.
//!
//! This module isolates the `prexager-core` domain model from the specific
//! implementation details and error types of the `cooler-rs` / `hdf5` ecosystem.
//!
//! ## Path Classification (Variant B — Cold Path)
//! All functions here are cold path: they are run at startup or on data load.
//! Idiomatic allocations (`String`, `Vec`) are permitted where they improve clarity.
//! Strict capacity validation enforces the 8 GiB whole-process memory budget.
//!
//! # cooler-rs 0.2.0 API constraints
//!
//! These facts were established by compilation and source inspection of `cooler-rs 0.2.0`
//! and MUST govern all code in this module.
//!
//! ## Available read APIs
//! - `Cooler::open(path)` - open a single-resolution `.cool` file.
//! - `cooler.chroms()` - chromosome table (`Vec<Chrom>`).
//! - `cooler.bins()` - bin table.
//! - `cooler.n_pixels()` - total pixel count (O(1) metadata).
//! - `cooler.pixels()` - read ALL pixels (unbounded; avoid for large files).
//! - `cooler.pixels_range(start, end)` - pixels in row range `[start, end)`.
//! - `cooler.pixels_for_bins(first, last)` - pixels whose `bin1_id` is in `[first, last)`;
//!   uses `/indexes/bin1_offset` to slice. Bounds `bin1` only.
//!
//! ## Root attributes
//! `bin-size()` / `storage_mode` are HDF5 root attributes. cooler-rs 0.2.0 does not
//! surface them, so they MUST be read directly via `hdf5_metno::File::open(path)`
//! followed by `.attr("bin-size")` / `.attr("storage-mode")`.

use hdf5_metno::File as Hdf5File;
use hdf5_metno::types::VarLenUnicode;
use std::path::Path;
use thiserror::Error;

use prexager_core::genome::{ChromosomeId, ChromosomeSpec, CoolerMetadata, GenomicRegion};
use prexager_core::matrix::{ContactCSR, ContactWindow};

//---------------------------------------------------------------------------------------------
// 1. Error Domain
//---------------------------------------------------------------------------------------------

/// Errors specific to the `.cool` parsing and validation boundary.
///
/// The ACL translates backend failures into domain-meaningful errors.
#[derive(Debug, Error)]
pub enum CoolError {
    #[error("file not found or inaccessible at '{path}': {reason}")]
    FileNotFound { path: String, reason: String },

    #[error("I/O error reading '{path}': {reason}")]
    IoError { path: String, reason: String },

    #[error("resolution mismatch: expected {expected} bp, file contains {found} bp")]
    ResolutionMismatch { expected: u32, found: u32 },

    #[error(
        "contact capacity exceeded: region contains {found} contacts, capacity limit is {limit}"
    )]
    CapacityExceeded { found: u64, limit: u64 },

    #[error("bin capacity exceeded: file requires {found} bins, limit is {limit}")]
    BinCapacityExceeded { found: u64, limit: u64 },

    #[error("malformed cooler schema in '{path}': {reason}")]
    MalformedSchema { path: String, reason: String },

    #[error("invalid chromosome at index {index}: {reason}")]
    InvalidChromosome {
        path: String,
        index: usize,
        reason: String,
    },

    #[error("invalid genomic region: {reason}")]
    InvalidRegion { reason: String },

    #[error("integer overflow during {operation}: value {value}")]
    Overflow { value: i64, operation: &'static str },
}

//---------------------------------------------------------------------------------------------
// 2. Constants
//---------------------------------------------------------------------------------------------

/// Maximum reasonable chromosome count (human has 24 distinct types);
/// metagenomics assemblies may carry thousands of contigs).
const MAX_CHROMOSOMES: usize = 10_000;

//---------------------------------------------------------------------------------------------
// 3. Public API
//---------------------------------------------------------------------------------------------

/// Reads the metadata and chromosome topology from a `.cool` file.
///
/// This is a cold-path operation. Validates storage-mode and resolution invariants,
/// checks the bin-capacity budget, and extracts chromosome topology into dense
/// domain types.
///
/// # Arguments
/// * `path` — Path to the `.cool` (HDF5) file.
/// * `expected_resolution` — Required bin size in base pairs. Must be > 0.
/// * `capacity_bins` — Maximum bins the system may allocate. Must be > 0.
///
/// # Errors
/// - [`CoolError::MalformedSchema`] - a zero argument, or a schema violation.
/// - [`CoolError::FileNotFound`] / [`CoolError::IoError`] - file access failure.
/// - [`CoolError::ResolutionMismatch`] - file binsize != `expected_resolution`.
/// - [`CoolError::BinCapacityExceeded`] - bin count exceeds `capacity_bins`.
/// - [`CoolError::InvalidChromosome`] / [`CoolError::Overflow`] - bad topology.
pub fn load_cool_metadata<P: AsRef<Path>>(
    path: P,
    expected_resolution: u32,
    capacity_bins: u32,
) -> Result<CoolerMetadata, CoolError> {
    let path_ref = path.as_ref();
    let path_str = path_ref.to_string_lossy().into_owned();

    if expected_resolution == 0 {
        return Err(CoolError::MalformedSchema {
            path: path_str.clone(),
            reason: "expected_resolution must be greater than zero".into(),
        });
    }
    if capacity_bins == 0 {
        return Err(CoolError::MalformedSchema {
            path: path_str.clone(),
            reason: "capacity_bins must be greater than zero".into(),
        });
    }

    // 1. Read the root attributes directly from HDF5. cooler-rs exposes no accessor
    // for them, so we open the file ourselves (cold-path, one extra open is negligible).
    let attrs = read_root_attributes(path_ref, &path_str)?;

    // 2. Validate storage-mode invariant. Prexager assumes upper-triangle-only
    // symmetric storage; any other mode would produce silently wrong CSR data.
    if attrs.storage_mode != "symmetric-upper" {
        return Err(CoolError::MalformedSchema {
            path: path_str.clone(),
            reason: format!(
                "unsupported storage-mode '{}'; only 'symmetric-upper' is supported",
                attrs.storage_mode
            ),
        });
    }

    // 3. Validate resolution. A mismatch would corrupt every bin<->bp calculation.
    let file_resolution = u32::try_from(attrs.binsize).map_err(|_| CoolError::Overflow {
        value: attrs.binsize,
        operation: "bin-size -> u32",
    })?;
    if file_resolution != expected_resolution {
        return Err(CoolError::ResolutionMismatch {
            expected: expected_resolution,
            found: file_resolution,
        });
    }

    // 4. Open the cooler file (cold path: blocking I/O is acceptable).
    let cooler = open_cooler_file(path_ref, &path_str)?;

    // 5. Validate bin capacity.
    let file_bin_count = extract_bin_count(&cooler, &path_str)?;
    if file_bin_count > u64::from(capacity_bins) {
        return Err(CoolError::BinCapacityExceeded {
            found: file_bin_count,
            limit: u64::from(capacity_bins),
        });
    }

    // 6. Extract chromosome topology.
    let chromosomes =
        extract_chromosome_specs(&cooler, expected_resolution, file_bin_count, &path_str)?;

    // Lossless: `file_bin_count <= capacity_bins <= u32::MAX` was validated above.
    let bin_count = file_bin_count as u32;

    Ok(CoolerMetadata::new(
        expected_resolution,
        bin_count,
        chromosomes,
    ))
}

//---------------------------------------------------------------------------------------------
// 4. Private Helpers
//---------------------------------------------------------------------------------------------

/// The two root-level cooler attributes Prexager must validate before trusting
/// any downstream bin arithmetic.
struct CoolRootAttributes {
    storage_mode: String,
    binsize: i64,
}

/// Reads the cooler root attributes (`storage-mode`, `bin-size`) directly from the HDF5 file.
///
/// cooler-rs provides no accessor for these and does not expose its HDF5 handle,
/// so we open the file with the HDF5 crate ourselves. Both attributes live on the
/// root group of a `.cool` file. The file is opened once and both attributes are
/// read before the handle is dropped.
fn read_root_attributes(path: &Path, path_str: &str) -> Result<CoolRootAttributes, CoolError> {
    let file = Hdf5File::open(path).map_err(|e| {
        let reason = e.to_string();
        if path.exists() {
            CoolError::IoError {
                path: path_str.to_string(),
                reason,
            }
        } else {
            CoolError::FileNotFound {
                path: path_str.to_string(),
                reason,
            }
        }
    })?;

    let storage_mode: String = file
        .attr("storage-mode")
        .and_then(|attr| attr.read_scalar::<VarLenUnicode>())
        .map(|vlu| vlu.to_string())
        .map_err(|e| CoolError::MalformedSchema {
            path: path_str.to_string(),
            reason: format!("cannot read 'storage-mode' attribute: {e}"),
        })?;

    let binsize: i64 = file
        .attr("bin-size")
        .and_then(|attr| attr.read_scalar::<i64>())
        .map_err(|e| CoolError::MalformedSchema {
            path: path_str.to_string(),
            reason: format!("cannot read 'bin-size' attribute: {e}"),
        })?;

    Ok(CoolRootAttributes {
        storage_mode,
        binsize,
    })
}

/// Opens the cooler file, classifying failures by filesystem state.
fn open_cooler_file(path: &Path, path_str: &str) -> Result<cooler_rs::Cooler, CoolError> {
    cooler_rs::Cooler::open(path).map_err(|e| {
        let reason = e.to_string();
        if path.exists() {
            CoolError::IoError {
                path: path_str.to_string(),
                reason,
            }
        } else {
            CoolError::FileNotFound {
                path: path_str.to_string(),
                reason,
            }
        }
    })
}

/// Extracts the total bin count by reading the 'bins' table and counting rows.
///
/// Cold-path.
fn extract_bin_count(cooler: &cooler_rs::Cooler, path_str: &str) -> Result<u64, CoolError> {
    let bins = cooler.bins().map_err(|e| CoolError::MalformedSchema {
        path: path_str.to_string(),
        reason: format!("cannot read bins table: {e}"),
    })?;

    u64::try_from(bins.len()).map_err(|_| CoolError::Overflow {
        value: i64::try_from(bins.len()).unwrap_or(i64::MAX),
        operation: "bin count -> u64",
    })
}

/// Iterates over the cooler chromosomes to build the dense `ChromosomeSpec` array.
///
/// Assigns dense `ChromosomeId`s (0..N) and calculates the global `start_bin` offset
/// for each chromosome using ceiling division of chromosome length by resolution.
fn extract_chromosome_specs(
    cooler: &cooler_rs::Cooler,
    resolution_bp: u32,
    total_bins: u64,
    path_str: &str,
) -> Result<Vec<ChromosomeSpec>, CoolError> {
    let chroms = cooler.chroms().map_err(|e| CoolError::MalformedSchema {
        path: path_str.to_string(),
        reason: format!("cannot read chromosome table: {e}"),
    })?;

    let mut specs = Vec::with_capacity(chroms.len());
    let mut current_start_bin: u64 = 0;
    let mut chr_id_counter: u32 = 0;

    for (index, chr) in chroms.iter().enumerate() {
        if index >= MAX_CHROMOSOMES {
            return Err(CoolError::MalformedSchema {
                path: path_str.to_string(),
                reason: format!("chromosome count exceeds reasonable maximum ({MAX_CHROMOSOMES})"),
            });
        }

        // Chrom fields are accessed directly (struct fields, not methods),
        // consistent with the cooler-rs write API: Chrom { name, length }.
        let name = chr.name.clone();
        if name.is_empty() {
            return Err(CoolError::InvalidChromosome {
                path: path_str.to_string(),
                index,
                reason: "chromosome name is empty".into(),
            });
        }

        // Checked: cooler-rs chromosome length are signed. A negative length on a
        // malformed file must not silently wrap via `as u64`.
        let length_bp = u64::try_from(chr.length).map_err(|_| CoolError::InvalidChromosome {
            path: path_str.to_string(),
            index,
            reason: format!(
                "chromosome length is negative or out of range: {}",
                chr.length
            ),
        })?;

        if length_bp == 0 {
            return Err(CoolError::InvalidChromosome {
                path: path_str.to_string(),
                index,
                reason: "chromosome length must be positive".into(),
            });
        }

        // Overflow-safe ceiling division.
        let chr_bin_count = length_bp.div_ceil(u64::from(resolution_bp));

        // Bounded by `total_bins <= capacity_bins <= u32::MAX` (validated by the caller);
        // checked form retained for defence-in-depth.
        let start_bin = u32::try_from(current_start_bin).map_err(|_| CoolError::Overflow {
            value: i64::try_from(current_start_bin).unwrap_or(i64::MAX),
            operation: "chromosome start_bin -> u32",
        })?;

        specs.push(ChromosomeSpec::new(
            ChromosomeId(chr_id_counter),
            name,
            length_bp,
            start_bin,
        ));

        current_start_bin =
            current_start_bin
                .checked_add(chr_bin_count)
                .ok_or(CoolError::Overflow {
                    value: i64::MAX,
                    operation: "cumulative bin sum",
                })?;

        chr_id_counter = chr_id_counter
            .checked_add(1)
            .ok_or_else(|| CoolError::Overflow {
                value: i64::from(chr_id_counter) + 1,
                operation: "chromosome ID counter -> u32",
            })?;
    }

    // Sanity check: computed bin sum must equal the file's total bin count.
    // A mismatch signals a non-standard binning scheme we must not silently accept.
    if current_start_bin != total_bins {
        return Err(CoolError::MalformedSchema {
            path: path_str.to_string(),
            reason: format!(
                "computed chromosome bin sum ({current_start_bin}) does not match file \
                bin_count ({total_bins}); the file may use a non-standard binning scheme"
            ),
        });
    }

    Ok(specs)
}

//---------------------------------------------------------------------------------------------
// 5. Contact Pixel Loading
//---------------------------------------------------------------------------------------------

/// Loads contact pixels for a genomic region into a region-local [`ContactWindow`].
///
/// This is a cold-path operation. It reads the `.cool` file, resolves the requested region
/// to a bin range, decodes only the relevant pixels, downcasts types with strict validation,
/// and builds a compact upper-triangle CSR.
///
/// # Index Convention
/// The returned CSR uses 'region-local' bin indices `0..bin_count`. Map to global bins
/// via `ContactWindow::start_bin`.
///
/// # Arguments
/// - `path` - Path to a single-resolution `.cool` file.
/// - `region` - The resolution-independent region to load.
/// - `capacity_contacts` - Maximum contacts permitted.
pub fn load_contacts<P: AsRef<Path>>(
    path: P,
    region: &GenomicRegion,
    capacity_contacts: u64,
) -> Result<ContactWindow, CoolError> {
    let path_ref = path.as_ref();
    let path_str = path_ref.to_string_lossy().into_owned();

    if capacity_contacts == 0 {
        return Err(CoolError::MalformedSchema {
            path: path_str,
            reason: "capacity_contacts must be greater than zero".into(),
        });
    }

    // 1. Read root attributes (binsize, storage-mode) directly from HDF5.
    let attrs = read_root_attributes(path_ref, &path_str)?;

    if attrs.storage_mode != "symmetric-upper" {
        return Err(CoolError::MalformedSchema {
            path: path_str.clone(),
            reason: format!(
                "unsupported storage-mode '{}'; only 'symmetric-upper' is supported",
                attrs.storage_mode
            ),
        });
    }

    let resolution_bp = u32::try_from(attrs.binsize).map_err(|_| CoolError::Overflow {
        value: attrs.binsize,
        operation: "bin-size -> u32",
    })?;
    if resolution_bp == 0 {
        return Err(CoolError::MalformedSchema {
            path: path_str.clone(),
            reason: "file bin-size is zero".into(),
        });
    }

    // 2. Open the cooler file.
    let cooler = open_cooler_file(path_ref, &path_str)?;

    // 3. Read chromosome table and compute per-chromosome start_bin offsets.
    let chroms = cooler.chroms().map_err(|e| CoolError::MalformedSchema {
        path: path_str.clone(),
        reason: format!("cannot read chromosome table: {e}"),
    })?;
    let specs = compute_chromosome_specs(&chroms, resolution_bp, &path_str)?;

    let total_bins: u64 = specs
        .iter()
        .map(|s| s.length_bp.div_ceil(u64::from(resolution_bp)))
        .sum();

    // 4. Resolve the requested region to a global bin range [start, end).
    let (start_bin, end_bin) =
        resolve_region(region, &specs, resolution_bp, total_bins, &path_str)?;

    // Defence-in-depth: prevent panic on underflow, even though resolve_region
    // mathematically guarantees end >= start.
    let region_bin_count =
        end_bin
            .checked_sub(start_bin)
            .ok_or_else(|| CoolError::MalformedSchema {
                path: path_str.clone(),
                reason: format!("resolved region end_bin ({end_bin}) < start_bin ({start_bin})"),
            })?;

    // 5. Read pixels for the region, filtered and capacity-checked.
    let pixels = read_region_pixels(
        &cooler,
        start_bin,
        end_bin,
        capacity_contacts,
        region.is_whole_genome(),
        &path_str,
    )?;

    // 6. Build the upper-triangle CSR from the filtered pixels.
    let csr = build_csr(&pixels, start_bin, region_bin_count, &path_str)?;

    // 7. Wrap in a validated ContactWindow.
    ContactWindow::new(csr, *region, start_bin, region_bin_count, resolution_bp).map_err(|e| {
        CoolError::MalformedSchema {
            path: path_str,
            reason: format!("contact window validation failed: {e}"),
        }
    })
}

/// Computes per-chromosome specs (dense id, name, length, global start_bin).
///
/// Unlike `extract_chromosome_specs` used by `load_cool_metadata`, this doesn't
/// cross-check against the file's bin table; it derives bin counts purely from
/// chromosome length and resolution, which is sufficient for region resolution.
fn compute_chromosome_specs(
    chroms: &[cooler_rs::Chrom],
    resolution_bp: u32,
    path_str: &str,
) -> Result<Vec<ChromosomeSpec>, CoolError> {
    let mut specs = Vec::with_capacity(chroms.len());
    let mut current_start_bin: u64 = 0;

    for (index, chr) in chroms.iter().enumerate() {
        let name = chr.name.clone();
        if name.is_empty() {
            return Err(CoolError::InvalidChromosome {
                path: path_str.to_string(),
                index,
                reason: "chromosome name is empty".into(),
            });
        }

        let length_bp = u64::try_from(chr.length).map_err(|_| CoolError::InvalidChromosome {
            path: path_str.to_string(),
            index,
            reason: format!(
                "chromosome length is negative or out of range: {}",
                chr.length
            ),
        })?;

        if length_bp == 0 {
            return Err(CoolError::InvalidChromosome {
                path: path_str.to_string(),
                index,
                reason: "chromosome length must be positive".into(),
            });
        }

        let chr_bin_count = length_bp.div_ceil(u64::from(resolution_bp));
        let start_bin = u32::try_from(current_start_bin).map_err(|_| CoolError::Overflow {
            value: i64::try_from(current_start_bin).unwrap_or(i64::MAX),
            operation: "chromosome start_bin -> u32",
        })?;

        specs.push(ChromosomeSpec::new(
            ChromosomeId(index as u32),
            name,
            length_bp,
            start_bin,
        ));

        current_start_bin =
            current_start_bin
                .checked_add(chr_bin_count)
                .ok_or(CoolError::Overflow {
                    value: i64::MAX,
                    operation: "cumulative bin sum",
                })?;
    }

    Ok(specs)
}

/// Resolves a [`GenomicRegion`] to a global bin range `[start, end)`.
fn resolve_region(
    region: &GenomicRegion,
    specs: &[ChromosomeSpec],
    resolution_bp: u32,
    total_bins: u64,
    path_str: &str,
) -> Result<(u32, u32), CoolError> {
    match region {
        GenomicRegion::WholeGenome => {
            let end = u32::try_from(total_bins).map_err(|_| CoolError::Overflow {
                value: i64::try_from(total_bins).unwrap_or(i64::MAX),
                operation: "total_bins -> u32",
            })?;
            Ok((0, end))
        }

        GenomicRegion::Chromosome(chr_id) => {
            let spec = specs
                .get(chr_id.0 as usize)
                .ok_or_else(|| CoolError::InvalidRegion {
                    reason: format!(
                        "chromosome index {} out of range (file '{path_str}' has {} chromosomes)",
                        chr_id.0,
                        specs.len()
                    ),
                })?;

            let chr_bin_count = spec.length_bp.div_ceil(u64::from(resolution_bp));
            let chr_bin_count_u32 =
                u32::try_from(chr_bin_count).map_err(|_| CoolError::Overflow {
                    value: i64::try_from(chr_bin_count).unwrap_or(i64::MAX),
                    operation: "chromosome bin count -> u32",
                })?;

            let end = spec
                .start_bin
                .checked_add(chr_bin_count_u32)
                .ok_or(CoolError::Overflow {
                    value: i64::MAX,
                    operation: "chromosome end_bin",
                })?;

            Ok((spec.start_bin, end))
        }

        GenomicRegion::BasePairRange {
            chr,
            start_bp,
            end_bp,
        } => {
            let spec = specs
                .get(chr.0 as usize)
                .ok_or_else(|| CoolError::InvalidRegion {
                    reason: format!(
                        "chromosome index {} out of range (file '{path_str}' has {} chromosomes)",
                        chr.0,
                        specs.len()
                    ),
                })?;

            if start_bp >= end_bp {
                return Err(CoolError::InvalidRegion {
                    reason: format!(
                        "start_bp ({start_bp}) must be < end_bp ({end_bp}) in '{path_str}'"
                    ),
                });
            }

            // Clamp to chromosome bounds.
            let clamped_start = (*start_bp).min(spec.length_bp);
            let clamped_end = (*end_bp).min(spec.length_bp);
            if clamped_start >= clamped_end {
                return Err(CoolError::InvalidRegion {
                    reason: format!(
                        "base-pair range is empty after clamping to chromosome bounds in '{path_str}'"
                    ),
                });
            }

            let res = u64::from(resolution_bp);
            let local_start = clamped_start / res;
            let local_end = clamped_end.div_ceil(res);

            let local_start_u32 = u32::try_from(local_start).map_err(|_| CoolError::Overflow {
                value: i64::try_from(local_start).unwrap_or(i64::MAX),
                operation: "region local_start -> u32",
            })?;
            let local_end_u32 = u32::try_from(local_end).map_err(|_| CoolError::Overflow {
                value: i64::try_from(local_end).unwrap_or(i64::MAX),
                operation: "region local end -> u32",
            })?;

            let start_bin =
                spec.start_bin
                    .checked_add(local_start_u32)
                    .ok_or(CoolError::Overflow {
                        value: i64::MAX,
                        operation: "region start_bin",
                    })?;

            let end_bin = spec
                .start_bin
                .checked_add(local_end_u32)
                .ok_or(CoolError::Overflow {
                    value: i64::MAX,
                    operation: "region end_bin",
                })?;

            Ok((start_bin, end_bin))
        }

        // A variant added upstream that this I/O layer cannot resolve is a reported
        // error, never a silent fallthrough to whole-genome.
        _ => Err(CoolError::InvalidRegion {
            reason: format!(
                "unsupported genomic region variant for '{path_str}'; this build of \
                prexager-io resolves WholeGenome, Chromosome, and BasePairRange only"
            ),
        }),
    }
}

/// Reads pixels whose bins fall within `[start_bin, end_bin)`, enforcing capacity.
///
/// For the whole genome, reads in bounded chunks via `pixels_range`.
/// For bounded regions, uses `pixels_for_bins` for an O(1) index lookup and then
/// filters to retain only contacts where both bins lie inside the region.
fn read_region_pixels(
    cooler: &cooler_rs::Cooler,
    start_bin: u32,
    end_bin: u32,
    capacity_contacts: u64,
    is_whole_genome: bool,
    path_str: &str,
) -> Result<Vec<cooler_rs::Pixel>, CoolError> {
    if is_whole_genome {
        // Whole genome: every pixel is in range, so no filtering is needed.
        // Read in bounded chunks to keep each individual HDF5 decode bounded.
        let n_pixels = cooler.n_pixels().map_err(|e| CoolError::IoError {
            path: path_str.to_string(),
            reason: format!("cannot read pixel count: {e}"),
        })?;

        if n_pixels > capacity_contacts {
            return Err(CoolError::CapacityExceeded {
                found: n_pixels,
                limit: capacity_contacts,
            });
        }

        // `pixels_range` addresses rows by i64; the reservation needs usize.
        // Both conversasions are checked, though lossless on 64-bit targets.
        let total = i64::try_from(n_pixels).map_err(|_| CoolError::Overflow {
            value: i64::MAX,
            operation: "pixel count -> i64",
        })?;
        let reserve = usize::try_from(n_pixels).map_err(|_| CoolError::Overflow {
            value: total,
            operation: "pixel count -> usize",
        })?;

        const CHUNK_SIZE: i64 = 65_536;
        let mut all_pixels = Vec::with_capacity(reserve);
        let mut offset: i64 = 0;

        while offset < total {
            // saturating_add guards the step against i64 overflow before .min().
            let end = offset.saturating_add(CHUNK_SIZE).min(total);
            let chunk = cooler
                .pixels_range(offset, end)
                .map_err(|e| CoolError::IoError {
                    path: path_str.to_string(),
                    reason: format!("cannot read pixels [{offset}, {end}): {e}"),
                })?;
            all_pixels.extend(chunk);
            offset = end;
        }

        Ok(all_pixels)
    } else {
        // Bounded region: `pixels_for_bins` uses the bin1_offset index to read
        // only the rows whose bin1 lies in [start_bin, end_bin). It does NOT constrain bin2,
        // so we filter in place to keep only contacts whose column endpoint is also
        // inside the region. `retain` does this with no second allocation.
        let mut pixels = cooler
            .pixels_for_bins(i64::from(start_bin), i64::from(end_bin))
            .map_err(|e| CoolError::IoError {
                path: path_str.to_string(),
                reason: format!("cannot read pixels for bins [{start_bin}, {end_bin}): {e}"),
            })?;

        let end_i64 = i64::from(end_bin);
        pixels.retain(|p| p.bin2_id < end_i64);

        let count = pixels.len() as u64;
        if count > capacity_contacts {
            return Err(CoolError::CapacityExceeded {
                found: count,
                limit: capacity_contacts,
            });
        }

        Ok(pixels)
    }
}

/// Builds an upper-triangle [`ContactCSR`] from region-filtered pixels.
///
/// Pixels must already be sorted by `(bin1_id, bin2_id)` and restricted to the region.
/// Bin indices are rebased to region-local (`0..region_bin_count`) and downcast
/// from `i64` to `u32`; counts are narrowed from `f64` to `f32`.
fn build_csr(
    pixels: &[cooler_rs::Pixel],
    region_start_bin: u32,
    region_bin_count: u32,
    path_str: &str,
) -> Result<ContactCSR, CoolError> {
    let bin_count = region_bin_count as usize;
    let start_i64 = i64::from(region_start_bin);

    // Defensive check: pixels must be row-major sorted. This invariant is guaranteed
    // by the cooler format and cooler-rs, but we verify rather than trust,
    // so a malformed file fails loudly instead of corrupting the CSR.
    for pair in pixels.windows(2) {
        let (a, b) = (&pair[0], &pair[1]);
        if (a.bin1_id, a.bin2_id) > (b.bin1_id, b.bin2_id) {
            return Err(CoolError::MalformedSchema {
                path: path_str.to_string(),
                reason: format!(
                    "pixels not in row-major order: ({}, {}) followed by ({}, {})",
                    a.bin1_id, a.bin2_id, b.bin1_id, b.bin2_id
                ),
            });
        }
    }

    // Pass 1: count pixels per row to derive CSR offset.
    let mut row_counts = vec![0u64; bin_count];
    for pixel in pixels {
        let diff = pixel.bin1_id - start_i64;

        // Explicitly guard against negative offsets. A malformed file could
        // contain pixels outside the requested region.
        if diff < 0 {
            return Err(CoolError::MalformedSchema {
                path: path_str.to_string(),
                reason: format!(
                    "pixel bin1_id {} is less than region start {}",
                    pixel.bin1_id, region_start_bin
                ),
            });
        }

        let bin1_local = usize::try_from(diff).map_err(|_| CoolError::Overflow {
            value: diff,
            operation: "bin1_id offset -> usize",
        })?;

        if bin1_local >= bin_count {
            return Err(CoolError::MalformedSchema {
                path: path_str.to_string(),
                reason: format!("pixel bin1_id {} outside region bounds", pixel.bin1_id),
            });
        }
        row_counts[bin1_local] += 1;
    }

    // Prefix sum -> offsets (length bin_count + 1). A running accumulator gives
    // O(1) per iteration; checked_add guards against u64 overflow.
    let mut offsets = Vec::with_capacity(bin_count + 1);
    offsets.push(0);
    let mut current_offset = 0u64;
    for &count in &row_counts {
        current_offset = current_offset
            .checked_add(count)
            .ok_or(CoolError::Overflow {
                value: i64::MAX,
                operation: "CSR offset prefix sum",
            })?;
        offsets.push(current_offset);
    }

    //Pass 2: fill columns and values. Pixels are already in row-major order,
    // so sequential pushes produce correctly ordered CSR data.
    let total_pixels =
        usize::try_from(*offsets.last().expect("offsets is non-empty")).map_err(|_| {
            CoolError::Overflow {
                value: i64::MAX,
                operation: "total pixels -> usize",
            }
        })?;

    let mut columns = Vec::with_capacity(total_pixels);
    let mut values = Vec::with_capacity(total_pixels);

    for pixel in pixels {
        let bin2_diff = pixel.bin2_id - start_i64;
        if bin2_diff < 0 {
            return Err(CoolError::MalformedSchema {
                path: path_str.to_string(),
                reason: format!(
                    "pixel bin2_id {} is less than region start {}",
                    pixel.bin2_id, region_start_bin
                ),
            });
        }

        let bin2_local = u32::try_from(bin2_diff).map_err(|_| CoolError::Overflow {
            value: bin2_diff,
            operation: "bin2_id rebase -> u32",
        })?;

        let value = pixel.count as f32;
        if !value.is_finite() {
            return Err(CoolError::MalformedSchema {
                path: path_str.to_string(),
                reason: format!("pixel count is not finite: {}", pixel.count),
            });
        }

        columns.push(bin2_local);
        values.push(value);
    }

    ContactCSR::try_new(offsets, columns, values, region_bin_count).map_err(|e| {
        CoolError::MalformedSchema {
            path: path_str.to_string(),
            reason: format!("CSR construction failed: {e}"),
        }
    })
}

//---------------------------------------------------------------------------------------------
// 6. Tests
//---------------------------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use cooler_rs::{Chrom, Cooler, CoolerWriter, Pixel};
    use std::fs;
    use std::path::PathBuf;
    use tempfile::{Builder as TempBuilder, NamedTempFile};

    /// Creates a temporary `.cool` file with the given topology, resolution, and pixels.
    ///
    /// Returns the `NamedTempFile` handle (guarantees cleanup on drop) and the path.
    /// `CoolerWriter::create` requires the target not to pre-exist, so the empty
    /// placeholder from `tempfile` is removed first; the handle still tracks the
    /// path for cleanup.
    fn create_cool_file(
        chroms: &[Chrom],
        bin_size: u32,
        pixels: &[Pixel],
    ) -> (NamedTempFile, PathBuf) {
        let temp_file = TempBuilder::new()
            .suffix(".cool")
            .tempfile()
            .expect("Failed to create temp file");
        let path = temp_file.path().to_path_buf();
        let _ = fs::remove_file(&path);

        let writer =
            CoolerWriter::create(&path, chroms, bin_size).expect("Failed to create CoolerWriter");

        if !pixels.is_empty() {
            writer.write_pixels(pixels).expect("Failed to write pixels");
        }

        drop(writer); // Flush and close the HDF5 handle before reading.
        (temp_file, path)
    }

    fn two_chromosomes() -> Vec<Chrom> {
        vec![
            Chrom {
                name: "chr1".into(),
                length: 1_000_000,
            },
            Chrom {
                name: "chr2".into(),
                length: 500_000,
            },
        ]
    }

    fn tiny_cool_file() -> (NamedTempFile, PathBuf) {
        create_cool_file(
            &two_chromosomes(),
            100_000,
            &[Pixel {
                bin1_id: 0,
                bin2_id: 3,
                count: 42.0,
            }],
        )
    }

    //-----------------------------------------------------------------------------------------
    // Happy Path & Topology
    //-----------------------------------------------------------------------------------------

    #[test]
    fn round_trip_metadata_success() {
        // chr1 (1 Mb) at 100 kb = 10 bins; chr2 (500 kb) = 5 bins. Total = 15.
        let (_temp, path) = tiny_cool_file();

        let meta = load_cool_metadata(&path, 100_000, 64).expect("Failed to load metadata");

        assert_eq!(meta.resolution_bp, 100_000);
        assert_eq!(meta.bin_count, 15);
        assert_eq!(meta.chromosomes.len(), 2);

        let chr1 = &meta.chromosomes[0];
        assert_eq!(chr1.id, ChromosomeId(0));
        assert_eq!(chr1.name, "chr1");
        assert_eq!(chr1.length_bp, 1_000_000);
        assert_eq!(chr1.start_bin, 0);

        // chr2 must start exactly where chr1 ended.
        let chr2 = &meta.chromosomes[1];
        assert_eq!(chr2.id, ChromosomeId(1));
        assert_eq!(chr2.name, "chr2");
        assert_eq!(chr2.length_bp, 500_000);
        assert_eq!(chr2.start_bin, 10);
    }

    #[test]
    fn ceiling_division_for_non_divisible_lengths() {
        // chr1 (999_999 bp) -> ceil(999999 / 100000) = 10 bins.
        // chr2 (100_001 bp) -> ceil(100001 / 100000) = 2 bins. Total = 12.
        let chroms = vec![
            Chrom {
                name: "chr1".into(),
                length: 999_999,
            },
            Chrom {
                name: "chr2".into(),
                length: 100_001,
            },
        ];
        let (_temp, path) = create_cool_file(&chroms, 100_000, &[]);

        let meta = load_cool_metadata(&path, 100_000, 64).expect("Failed to load metadata");

        assert_eq!(meta.bin_count, 12);
        assert_eq!(meta.chromosomes[0].start_bin, 0);
        assert_eq!(meta.chromosomes[1].start_bin, 10);
    }

    //-----------------------------------------------------------------------------------------
    // Budget Enforcement
    //-----------------------------------------------------------------------------------------

    #[test]
    fn capacity_exceeded_error() {
        // File has 10 bins; set capacity to 5.
        let chroms = vec![Chrom {
            name: "chr1".into(),
            length: 1_000_000,
        }];
        let (_temp, path) = create_cool_file(&chroms, 100_000, &[]);

        let result = load_cool_metadata(&path, 100_000, 5);
        assert!(
            matches!(
                result,
                Err(CoolError::BinCapacityExceeded {
                    found: 10,
                    limit: 5
                })
            ),
            "Expected BinCapacityExceeded, got {:?}",
            result
        );
    }

    #[test]
    fn capacity_exactly_matching_bin_count_succeeds() {
        // Boundary: capacity == bin_count must be permitted, not rejected.
        let chroms = vec![Chrom {
            name: "chr1".into(),
            length: 1_000_000,
        }];
        let (_temp, path) = create_cool_file(&chroms, 100_000, &[]);

        let meta = load_cool_metadata(&path, 100_000, 10)
            .expect("Capacity exactly matching bin count should succeed");
        assert_eq!(meta.bin_count, 10);
    }

    //-----------------------------------------------------------------------------------------
    // Argument & Schema Validation
    //-----------------------------------------------------------------------------------------

    #[test]
    fn resolution_mismatch_error() {
        // File is 100 kb; request 50 kb.
        let chroms = vec![Chrom {
            name: "chr1".into(),
            length: 1_000_000,
        }];
        let (_temp, path) = create_cool_file(&chroms, 100_000, &[]);

        let result = load_cool_metadata(&path, 50_000, 64);
        assert!(
            matches!(
                result,
                Err(CoolError::ResolutionMismatch {
                    expected: 50_000,
                    found: 100_000
                })
            ),
            "Expected ResolutionMismatch, got {:?}",
            result
        );
    }

    #[test]
    fn zero_capacity_rejected() {
        // The zero-capacity check fires before any file access, so the path
        // need not exist.
        let result = load_cool_metadata("/tmp/prexager_test_dummy.cool", 100_000, 0);
        assert!(
            matches!(result, Err(CoolError::MalformedSchema { .. })),
            "Expected MalformedSchema for zero capacity, got {:?}",
            result
        );
    }

    #[test]
    fn zero_resolution_rejected() {
        // Guards against the division-by-zero that would otherwise occur in
        // `extract_chromosome_specs`. Fires before any file access.
        let result = load_cool_metadata("/tmp/prexager_test_dummy.cool", 0, 64);
        assert!(
            matches!(result, Err(CoolError::MalformedSchema { .. })),
            "Expected MalformedSchema for zero resolution, got {:?}",
            result
        );
    }

    //-----------------------------------------------------------------------------------------
    // I/O & Robustness (The "Garbage Input" Tests)
    //-----------------------------------------------------------------------------------------

    #[test]
    fn file_not_found_error() {
        let result = load_cool_metadata("/tmp/prexager_test_nonexistent_12345.cool", 100_000, 64);

        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(
            matches!(
                err,
                CoolError::FileNotFound { .. } | CoolError::IoError { .. }
            ),
            "Expected FileNotFound or IoError, got {:?}",
            err
        );
    }

    #[test]
    fn non_hdf5_file_is_rejected() {
        // A file that exists but is not HDF5 must surface as an I/O error, not a panic.
        let temp = TempBuilder::new()
            .suffix(".cool")
            .tempfile()
            .expect("temp file");
        let path = temp.path().to_path_buf();
        fs::write(&path, b"this is not an HDF5 file").expect("write garbage");

        let result = load_cool_metadata(&path, 100_000, 64);

        assert!(
            matches!(result, Err(CoolError::IoError { .. })),
            "Expected IoError for non-HDF5 file, got {:?}",
            result
        );
    }

    //-----------------------------------------------------------------------------------------
    // Upstream Invariant Regression (Layer 3)
    // The CSR build strictly depends on cooler-rs returning pixels in row-major
    // order. A cooler-rs upgrade that breaks this must fail here, not silently
    // corrupt the ContactCSR.
    //-----------------------------------------------------------------------------------------

    #[test]
    fn pixels_are_returned_in_row_major_order() {
        // Deliberately unsorted input spanning both chromosomes and the diagonal.
        // cooler-rs normalizes and sorts on write; we assert the read path is sorted.
        let pixels = vec![
            Pixel {
                bin1_id: 14,
                bin2_id: 14,
                count: 1.0,
            },
            Pixel {
                bin1_id: 0,
                bin2_id: 10,
                count: 2.0,
            },
            Pixel {
                bin1_id: 2,
                bin2_id: 7,
                count: 3.0,
            },
            Pixel {
                bin1_id: 0,
                bin2_id: 0,
                count: 4.0,
            },
            Pixel {
                bin1_id: 10,
                bin2_id: 14,
                count: 5.0,
            },
            Pixel {
                bin1_id: 0,
                bin2_id: 3,
                count: 6.0,
            },
        ];
        let (_temp, path) = create_cool_file(&two_chromosomes(), 100_000, &pixels);

        let cooler = Cooler::open(&path).expect("open cooler");

        // 1. Verify whole-file read is sorted
        let whole = cooler.pixels().expect("pixels()");
        assert_row_major_sorted(&whole);

        // This mimics `pixels_chunked` using `pixels_range`, which IS in 0.2.0.
        let n_pixels = cooler.n_pixels().expect("n_pixels") as i64;
        let chunk_size = 2; // Small size to force multiple chunks
        let mut chunked = Vec::new();
        let mut offset = 0;

        while offset < n_pixels {
            let end = (offset + chunk_size).min(n_pixels);
            let chunk = cooler.pixels_range(offset, end).expect("pixels_range");
            chunked.extend(chunk);
            offset = end;
        }

        assert_row_major_sorted(&chunked);
        assert_eq!(
            whole.len(),
            chunked.len(),
            "chunked read lost or duplicated pixels"
        );
    }

    fn assert_row_major_sorted(pixels: &[Pixel]) {
        for pair in pixels.windows(2) {
            let (a, b) = (&pair[0], &pair[1]);
            assert!(
                (a.bin1_id, a.bin2_id) <= (b.bin1_id, b.bin2_id),
                "row-major order violated: ({}, {}) followed by ({}, {})",
                a.bin1_id,
                a.bin2_id,
                b.bin1_id,
                b.bin2_id
            );
        }
    }

    // NOTE: A `storage_mode` mismatch test is intentionally omitted. `CoolerWriter`
    // always emits `symmetric-upper`, and constructing a file with any other storage
    // mode would require direct, read-write HDF5 attribute manipulation. Add that
    // test once a helper for writing arbitrary root attributes exists; until then
    // the validation branch in `load_cool_metadata` is exercised only by the
    // positive path above.
}
