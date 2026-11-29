/// A star found in an image, in pixel coordinates (see crate-level conventions).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DetectedStar {
    /// Sub-pixel centroid column.
    pub x: f64,
    /// Sub-pixel centroid row.
    pub y: f64,
    /// Background-subtracted integrated flux, in ADU. Used to rank stars by brightness.
    pub flux: f64,
}
