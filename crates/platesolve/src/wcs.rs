/// Linear gnomonic (FITS `TAN`) world coordinate system, without distortion terms.
///
/// Intermediate world coordinates (radians) are `CD · (pixel - crpix)`, then
/// deprojected from the tangent plane at `(crval_ra_rad, crval_dec_rad)`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Wcs {
    /// Tangent point right ascension, ICRS J2000 (radians).
    pub crval_ra_rad: f64,
    /// Tangent point declination, ICRS J2000 (radians).
    pub crval_dec_rad: f64,
    /// Reference pixel `[x, y]`, 0-based (FITS `CRPIX` minus one).
    pub crpix: [f64; 2],
    /// Linear transform from pixel offsets to tangent-plane radians, row-major
    /// `[[CD1_1, CD1_2], [CD2_1, CD2_2]]`.
    pub cd: [[f64; 2]; 2],
}

impl Wcs {
    /// Mean angular size of one pixel (radians).
    pub fn pixel_scale_rad(&self) -> f64 {
        self.cd_determinant().abs().sqrt()
    }

    /// Maps a pixel position to `(ra, dec)` in radians, with `ra` normalized to `[0, 2π)`.
    pub fn pixel_to_world(&self, x: f64, y: f64) -> (f64, f64) {
        let dx = x - self.crpix[0];
        let dy = y - self.crpix[1];
        let xi = self.cd[0][0] * dx + self.cd[0][1] * dy;
        let eta = self.cd[1][0] * dx + self.cd[1][1] * dy;

        let (sin_d0, cos_d0) = self.crval_dec_rad.sin_cos();
        let denom = cos_d0 - eta * sin_d0;
        let ra = self.crval_ra_rad + xi.atan2(denom);
        let dec = (eta * cos_d0 + sin_d0).atan2(xi.hypot(denom));
        (ra.rem_euclid(std::f64::consts::TAU), dec)
    }

    /// Maps `(ra, dec)` in radians to a pixel position. Returns `None` for points on or
    /// behind the tangent plane's horizon, or for a singular CD matrix.
    pub fn world_to_pixel(&self, ra_rad: f64, dec_rad: f64) -> Option<(f64, f64)> {
        let (sin_d0, cos_d0) = self.crval_dec_rad.sin_cos();
        let (sin_d, cos_d) = dec_rad.sin_cos();
        let (sin_da, cos_da) = (ra_rad - self.crval_ra_rad).sin_cos();

        let cos_c = sin_d0 * sin_d + cos_d0 * cos_d * cos_da;
        if cos_c <= f64::EPSILON {
            return None;
        }
        let xi = cos_d * sin_da / cos_c;
        let eta = (cos_d0 * sin_d - sin_d0 * cos_d * cos_da) / cos_c;

        let det = self.cd_determinant();
        if det.abs() <= f64::MIN_POSITIVE {
            return None;
        }
        let dx = (self.cd[1][1] * xi - self.cd[0][1] * eta) / det;
        let dy = (-self.cd[1][0] * xi + self.cd[0][0] * eta) / det;
        Some((dx + self.crpix[0], dy + self.crpix[1]))
    }

    fn cd_determinant(&self) -> f64 {
        self.cd[0][0] * self.cd[1][1] - self.cd[0][1] * self.cd[1][0]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ARCSEC: f64 = std::f64::consts::PI / (180.0 * 3600.0);

    fn rotated_wcs(dec_deg: f64) -> Wcs {
        let scale = 2.0 * ARCSEC;
        let (s, c) = 30.0_f64.to_radians().sin_cos();
        Wcs {
            crval_ra_rad: 83.8_f64.to_radians(),
            crval_dec_rad: dec_deg.to_radians(),
            crpix: [600.0, 400.0],
            // East-left / north-up sky with a 30 deg roll.
            cd: [[-scale * c, scale * s], [scale * s, scale * c]],
        }
    }

    #[test]
    fn reference_pixel_maps_to_tangent_point() {
        let wcs = rotated_wcs(-5.4);
        let (ra, dec) = wcs.pixel_to_world(600.0, 400.0);
        assert!((ra - wcs.crval_ra_rad).abs() < 1e-12);
        assert!((dec - wcs.crval_dec_rad).abs() < 1e-12);
        assert!((wcs.pixel_scale_rad() - 2.0 * ARCSEC).abs() < 1e-15);
    }

    #[test]
    fn pixel_world_round_trip_including_near_pole() {
        for dec_deg in [-5.4, 45.0, 89.9] {
            let wcs = rotated_wcs(dec_deg);
            for (x, y) in [(0.0, 0.0), (1199.0, 0.0), (0.0, 799.0), (1199.0, 799.0)] {
                let (ra, dec) = wcs.pixel_to_world(x, y);
                let (bx, by) = wcs.world_to_pixel(ra, dec).unwrap();
                assert!((bx - x).abs() < 1e-6, "dec {dec_deg}: x {x} -> {bx}");
                assert!((by - y).abs() < 1e-6, "dec {dec_deg}: y {y} -> {by}");
            }
        }
    }

    #[test]
    fn rejects_points_behind_tangent_plane() {
        let wcs = rotated_wcs(0.0);
        let antipode_ra = wcs.crval_ra_rad + std::f64::consts::PI;
        assert!(wcs.world_to_pixel(antipode_ra, 0.0).is_none());
    }
}
