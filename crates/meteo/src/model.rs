use serde::{Deserialize, Serialize};

/// Dimension of the square spatial cloud grid centered on the observer.
pub const SPATIAL_GRID_DIM: usize = 5;

/// Total number of cells in the spatial cloud grid (`5 × 5 = 25`).
pub const SPATIAL_GRID_CELLS: usize = SPATIAL_GRID_DIM * SPATIAL_GRID_DIM;

/// Default half-extent of the spatial cloud grid in kilometers (100 × 100 km total).
pub const DEFAULT_GRID_HALF_EXTENT_KM: f32 = 50.0;

/// Geographic coordinates for an astronomical weather forecast query.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct ForecastLocation {
    pub latitude_deg: f64,
    pub longitude_deg: f64,
}

impl ForecastLocation {
    pub fn new(latitude_deg: f64, longitude_deg: f64) -> Self {
        Self {
            latitude_deg,
            longitude_deg,
        }
    }

    /// Returns `true` if the two locations are within `threshold_deg` in both axes.
    pub fn approx_eq(&self, other: &Self, threshold_deg: f64) -> bool {
        (self.latitude_deg - other.latitude_deg).abs() <= threshold_deg
            && (self.longitude_deg - other.longitude_deg).abs() <= threshold_deg
    }
}

/// Normalized cloud cover fractions (`0.0..=1.0`) by altitude layer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct CloudLayers {
    pub total: f32,
    pub low: f32,
    pub mid: f32,
    pub high: f32,
}

impl CloudLayers {
    pub fn clamped(total: f32, low: f32, mid: f32, high: f32) -> Self {
        Self {
            total: total.clamp(0.0, 1.0),
            low: low.clamp(0.0, 1.0),
            mid: mid.clamp(0.0, 1.0),
            high: high.clamp(0.0, 1.0),
        }
    }
}

/// Normalized hourly astronomical weather forecast entry.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HourlyForecast {
    pub unix_seconds: i64,
    pub clouds: CloudLayers,
    pub temperature_c: f32,
    pub dew_point_c: f32,
    pub dew_spread_c: f32,
    pub relative_humidity_pct: f32,
    pub wind_speed_kmh: f32,
    pub wind_gusts_kmh: f32,
    /// Meteorological wind direction in degrees (direction *from* which wind blows, `0` = North, `90` = East).
    pub wind_direction_deg: f32,
    pub precipitation_mm: f32,
    pub visibility_m: Option<f32>,
    pub jet_stream_kmh: f32,
    pub seeing_arcsec: f32,
    /// Seeing quality index in `1..=5` (`5` = best).
    pub seeing_index: u8,
    /// Transparency quality index in `1..=5` (`5` = best).
    pub transparency_index: u8,
    /// Overall observation quality score in `0..=100`.
    pub quality_score: u8,
}

/// One hourly slice of the 5×5 spatial cloud grid.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SpatialCloudSlice {
    pub unix_seconds: i64,
    /// Row-major (`row = 0..5` South→North, `col = 0..5` West→East) `[low, mid, high, total]` in `0.0..=1.0`.
    pub cells: [[f32; 4]; SPATIAL_GRID_CELLS],
    /// Eastward cloud drift velocity in km/h.
    pub wind_u_kmh: f32,
    /// Northward cloud drift velocity in km/h.
    pub wind_v_kmh: f32,
}

/// Time-interpolated spatial cloud field ready for GPU upload.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct InterpolatedCloudField {
    pub cells: [[f32; 4]; SPATIAL_GRID_CELLS],
    pub half_extent_km: f32,
    pub wind_u_kmh: f32,
    pub wind_v_kmh: f32,
    /// Fractional hours elapsed within the current hour, used for smooth wind drift.
    pub phase_hours: f32,
}

/// 5×5 spatial cloud grid over the forecast horizon.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SpatialCloudGrid {
    pub half_extent_km: f32,
    pub slices: Vec<SpatialCloudSlice>,
}

impl SpatialCloudGrid {
    /// Linearly interpolates the 5×5 cloud field at `unix_seconds`.
    /// Clamps within ±2 hours of `[first, last]` and returns `None` outside that window.
    pub fn sample_at(&self, unix_seconds: f64) -> Option<InterpolatedCloudField> {
        let first = self.slices.first()?;
        let last = self.slices.last()?;
        let clamp_window = 2.0 * 3600.0;
        if unix_seconds < (first.unix_seconds as f64) - clamp_window
            || unix_seconds > (last.unix_seconds as f64) + clamp_window
        {
            return None;
        }

        let phase_hours = ((unix_seconds.rem_euclid(3600.0)) / 3600.0) as f32;

        if unix_seconds <= first.unix_seconds as f64 {
            return Some(InterpolatedCloudField {
                cells: first.cells,
                half_extent_km: self.half_extent_km,
                wind_u_kmh: first.wind_u_kmh,
                wind_v_kmh: first.wind_v_kmh,
                phase_hours,
            });
        }
        if unix_seconds >= last.unix_seconds as f64 {
            return Some(InterpolatedCloudField {
                cells: last.cells,
                half_extent_km: self.half_extent_km,
                wind_u_kmh: last.wind_u_kmh,
                wind_v_kmh: last.wind_v_kmh,
                phase_hours,
            });
        }

        let idx = self
            .slices
            .partition_point(|s| (s.unix_seconds as f64) <= unix_seconds);
        let a = &self.slices[idx.saturating_sub(1)];
        let b = &self.slices[idx.min(self.slices.len() - 1)];
        let span = (b.unix_seconds - a.unix_seconds) as f64;
        let t = if span > 0.0 {
            ((unix_seconds - a.unix_seconds as f64) / span).clamp(0.0, 1.0) as f32
        } else {
            0.0
        };

        let mut cells = [[0.0_f32; 4]; SPATIAL_GRID_CELLS];
        for i in 0..SPATIAL_GRID_CELLS {
            for c in 0..4 {
                cells[i][c] = a.cells[i][c] + (b.cells[i][c] - a.cells[i][c]) * t;
            }
        }

        Some(InterpolatedCloudField {
            cells,
            half_extent_km: self.half_extent_km,
            wind_u_kmh: a.wind_u_kmh + (b.wind_u_kmh - a.wind_u_kmh) * t,
            wind_v_kmh: a.wind_v_kmh + (b.wind_v_kmh - a.wind_v_kmh) * t,
            phase_hours,
        })
    }
}

/// Complete normalized astronomical weather forecast for a location.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AstroForecast {
    pub provider_id: String,
    pub provider_name: String,
    pub location: ForecastLocation,
    pub fetched_at_unix: i64,
    pub hourly: Vec<HourlyForecast>,
    pub spatial_grid: Option<SpatialCloudGrid>,
}

impl AstroForecast {
    /// Returns the nearest hourly forecast entry to `unix_seconds`, if within ±2 hours.
    pub fn hour_at(&self, unix_seconds: f64) -> Option<&HourlyForecast> {
        let first = self.hourly.first()?;
        let last = self.hourly.last()?;
        let clamp_window = 2.0 * 3600.0;
        if unix_seconds < (first.unix_seconds as f64) - clamp_window
            || unix_seconds > (last.unix_seconds as f64) + clamp_window
        {
            return None;
        }
        self.hourly.iter().min_by(|a, b| {
            let da = (a.unix_seconds as f64 - unix_seconds).abs();
            let db = (b.unix_seconds as f64 - unix_seconds).abs();
            da.total_cmp(&db)
        })
    }

    /// Returns the interpolated 5×5 cloud field at `unix_seconds`.
    pub fn interpolated_clouds(&self, unix_seconds: f64) -> Option<InterpolatedCloudField> {
        self.spatial_grid
            .as_ref()
            .and_then(|grid| grid.sample_at(unix_seconds))
    }

    /// Returns `true` if the forecast is older than `ttl_secs` relative to `now_unix`.
    pub fn is_stale(&self, now_unix: i64, ttl_secs: i64) -> bool {
        now_unix.saturating_sub(self.fetched_at_unix) >= ttl_secs
    }
}

/// Builds the ClearOutside forecast URL for the given coordinates.
pub fn clearoutside_url(lat_deg: f64, lon_deg: f64) -> String {
    format!("https://clearoutside.com/forecast/{lat_deg:.2}/{lon_deg:.2}")
}

/// Builds the Meteoblue astronomical seeing URL for the given coordinates.
pub fn meteoblue_seeing_url(lat_deg: f64, lon_deg: f64) -> String {
    let ns = if lat_deg >= 0.0 { 'N' } else { 'S' };
    let ew = if lon_deg >= 0.0 { 'E' } else { 'W' };
    format!(
        "https://www.meteoblue.com/en/weather/outdoorsports/seeing/{:.4}{ns}{:.4}{ew}",
        lat_deg.abs(),
        lon_deg.abs()
    )
}

/// Converts meteorological wind speed & direction (degrees *from* which wind blows)
/// into `(wind_u_kmh, wind_v_kmh)` (Eastward, Northward drift vector).
pub fn wind_to_drift_uv(wind_speed_kmh: f32, wind_direction_deg: f32) -> (f32, f32) {
    let drift_rad = (wind_direction_deg + 180.0).to_radians();
    let u = wind_speed_kmh * drift_rad.sin();
    let v = wind_speed_kmh * drift_rad.cos();
    (u, v)
}

/// Estimates astronomical seeing `(arcsec, index 1..=5)` from 250 hPa jet stream,
/// 850–500 hPa temperature lapse, and surface wind speed.
pub fn estimate_seeing(
    jet_stream_kmh: f32,
    lapse_850_500_c: Option<f32>,
    wind_10m_kmh: f32,
) -> (f32, u8) {
    let jet_penalty = ((jet_stream_kmh - 45.0).max(0.0) / 70.0).min(2.2);
    let wind_penalty = ((wind_10m_kmh - 10.0).max(0.0) / 25.0).min(1.0);
    let lapse_penalty = lapse_850_500_c
        .map(|l| ((l - 22.0).max(0.0) / 10.0).min(0.8))
        .unwrap_or(0.0);

    let arcsec = (0.75 + jet_penalty + wind_penalty * 0.65 + lapse_penalty * 0.5).clamp(0.6, 4.5);
    let index = if arcsec <= 1.1 {
        5
    } else if arcsec <= 1.6 {
        4
    } else if arcsec <= 2.2 {
        3
    } else if arcsec <= 3.0 {
        2
    } else {
        1
    };
    (arcsec, index)
}

/// Estimates atmospheric transparency index (`1..=5`, `5` = best).
pub fn estimate_transparency(clouds: CloudLayers, rh_pct: f32, visibility_m: Option<f32>) -> u8 {
    let mut score: f32 = 5.0;
    score -= clouds.total * 3.5;
    score -= clouds.high * 0.8;
    if rh_pct > 85.0 {
        score -= ((rh_pct - 85.0) / 15.0) * 1.2;
    }
    if let Some(vis) = visibility_m {
        if vis < 15_000.0 {
            score -= ((15_000.0 - vis) / 15_000.0) * 1.5;
        }
    }
    (score.round() as i32).clamp(1, 5) as u8
}

/// Computes an overall observation quality score in `0..=100`.
pub fn compute_quality_score(
    clouds: CloudLayers,
    seeing_index: u8,
    transparency_index: u8,
    precip_mm: f32,
    wind_kmh: f32,
    dew_spread_c: f32,
) -> u8 {
    if precip_mm >= 0.2 {
        return 0;
    }
    let cloud_score = (1.0 - clouds.total).powf(1.35) * 60.0;
    let seeing_score = (f32::from(seeing_index) / 5.0) * 15.0;
    let transp_score = (f32::from(transparency_index) / 5.0) * 15.0;
    let wind_penalty = ((wind_kmh - 18.0).max(0.0) / 30.0).min(1.0) * 10.0;
    let dew_penalty = if dew_spread_c < 1.5 {
        ((1.5 - dew_spread_c).max(0.0) / 1.5) * 8.0
    } else {
        0.0
    };
    let total = (cloud_score + seeing_score + transp_score + 10.0 - wind_penalty - dew_penalty)
        .round()
        .clamp(0.0, 100.0);
    total as u8
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_builders_format_coordinates() {
        assert_eq!(
            clearoutside_url(48.8566, 2.3522),
            "https://clearoutside.com/forecast/48.86/2.35"
        );
        assert_eq!(
            meteoblue_seeing_url(48.8566, 2.3522),
            "https://www.meteoblue.com/en/weather/outdoorsports/seeing/48.8566N2.3522E"
        );
        assert_eq!(
            meteoblue_seeing_url(-33.8688, -70.6693),
            "https://www.meteoblue.com/en/weather/outdoorsports/seeing/33.8688S70.6693W"
        );
    }

    #[test]
    fn spatial_grid_interpolates_and_clamps() {
        let slice0 = SpatialCloudSlice {
            unix_seconds: 1000,
            cells: [[0.0, 0.2, 0.4, 0.4]; SPATIAL_GRID_CELLS],
            wind_u_kmh: 10.0,
            wind_v_kmh: 0.0,
        };
        let slice1 = SpatialCloudSlice {
            unix_seconds: 4600,
            cells: [[1.0, 0.6, 0.8, 1.0]; SPATIAL_GRID_CELLS],
            wind_u_kmh: 20.0,
            wind_v_kmh: 10.0,
        };
        let grid = SpatialCloudGrid {
            half_extent_km: DEFAULT_GRID_HALF_EXTENT_KM,
            slices: vec![slice0, slice1],
        };

        let mid = grid.sample_at(2800.0).expect("midpoint should interpolate");
        assert!((mid.cells[0][0] - 0.5).abs() < 1e-4);
        assert!((mid.wind_u_kmh - 15.0).abs() < 1e-4);
        assert!((mid.wind_v_kmh - 5.0).abs() < 1e-4);

        // Within ±2h clamp window
        assert!(grid.sample_at(0.0).is_some());
        // Outside ±2h clamp window
        assert!(grid.sample_at(-10_000.0).is_none());
        assert!(grid.sample_at(20_000.0).is_none());
    }

    #[test]
    fn heuristics_behave_monotonically() {
        let (good_arcsec, good_idx) = estimate_seeing(30.0, Some(20.0), 5.0);
        let (bad_arcsec, bad_idx) = estimate_seeing(180.0, Some(30.0), 35.0);
        assert!(good_arcsec < bad_arcsec);
        assert!(good_idx > bad_idx);

        let clear = CloudLayers::clamped(0.0, 0.0, 0.0, 0.0);
        let overcast = CloudLayers::clamped(1.0, 0.9, 0.5, 0.2);
        assert!(estimate_transparency(clear, 50.0, Some(30_000.0)) >= 4);
        assert_eq!(estimate_transparency(overcast, 95.0, Some(5_000.0)), 1);

        assert!(compute_quality_score(clear, 5, 5, 0.0, 5.0, 5.0) >= 90);
        assert_eq!(compute_quality_score(clear, 5, 5, 0.5, 5.0, 5.0), 0);
    }
}
