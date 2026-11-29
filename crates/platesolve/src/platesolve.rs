//! Plate solving for Apogee: recover the sky pointing (WCS) of a captured frame.
//!
//! Pure, headless crate that must stay free of GPUI/Bevy so it cross-builds for the
//! Raspberry Pi daemon (`Cargo.cross.toml`).
//!
//! Planned pipeline (stages land as separate modules once designed):
//! 1. Image preparation: decode, Bayer bin, downsample into a [`LumaImage`].
//! 2. Star extraction: background, threshold, centroids, giving [`DetectedStar`]s.
//! 3. Hinted matching: catalog cone query around the [`SolveHint`], then pattern matching.
//! 4. Fit and refine: least-squares [`Wcs`] fit, giving a [`Solution`].
//!
//! Every backend (the native solver and the external reference solvers used for
//! validation) implements [`PlateSolver`] so results can be compared on the same frames.
//!
//! # Conventions
//! - Sky coordinates are ICRS J2000, in radians. Callers convert to JNow before syncing
//!   SynScan mounts.
//! - Pixel coordinates are 0-based with integer values at pixel centers, `+x` right
//!   (columns) and `+y` down (rows). FITS `CRPIX` is 1-based: `crpix_fits = crpix + 1`.

mod error;
mod image;
mod solver;
mod star;
mod wcs;

pub use error::SolveError;
pub use image::LumaImage;
pub use solver::{PlateSolver, Solution, SolveHint};
pub use star::DetectedStar;
pub use wcs::Wcs;
