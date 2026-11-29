use std::time::Duration;

use crate::{LumaImage, SolveError, Wcs};

/// Prior knowledge that narrows the search: mount pointing and optical-train scale.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SolveHint {
    /// Approximate frame center, ICRS J2000 right ascension (radians).
    pub ra_rad: f64,
    /// Approximate frame center, ICRS J2000 declination (radians).
    pub dec_rad: f64,
    /// Maximum expected distance between the hint and the true center (radians).
    pub search_radius_rad: f64,
    /// Expected angular size of one pixel of the image passed to the solver (radians),
    /// after any binning or downsampling.
    pub pixel_scale_rad: f64,
    /// Relative tolerance on `pixel_scale_rad` (e.g. `0.05` for ±5 %).
    pub pixel_scale_tolerance: f64,
}

/// A successful solve.
#[derive(Debug, Clone, PartialEq)]
pub struct Solution {
    pub wcs: Wcs,
    /// Number of detected stars matched to catalog stars in the final fit.
    pub matched_stars: usize,
    /// RMS residual of the matched stars in the final fit (pixels).
    pub rms_px: f64,
    /// Wall-clock time spent inside the solver.
    pub elapsed: Duration,
}

/// Common interface for the native solver and the external reference solvers used to
/// validate it.
///
/// `solve` is CPU-bound and blocking: async callers must run it via
/// `tokio::task::spawn_blocking`.
pub trait PlateSolver: Send + Sync {
    /// Short identifier used in logs and validation reports (e.g. `"native"`, `"astap"`).
    fn name(&self) -> &'static str;

    fn solve(&self, image: &LumaImage, hint: &SolveHint) -> Result<Solution, SolveError>;
}
