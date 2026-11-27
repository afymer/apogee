use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::Deserialize;
use serde_json::Value;

use crate::model::{
    AstroForecast, CloudLayers, DEFAULT_GRID_HALF_EXTENT_KM, ForecastLocation, HourlyForecast,
    SPATIAL_GRID_CELLS, SPATIAL_GRID_DIM, SpatialCloudGrid, SpatialCloudSlice,
    compute_quality_score, estimate_seeing, estimate_transparency, wind_to_drift_uv,
};
use crate::provider::{MeteoError, WeatherProvider};

const OPEN_METEO_ENDPOINT: &str = "https://api.open-meteo.com/v1/forecast";
const AROME_HD_MODEL: &str = "meteofrance_arome_france_hd";
const SEAMLESS_MODEL: &str = "meteofrance_seamless";

/// Returns `true` when `location` lies within Metropolitan France & Corsica,
/// where Météo-France AROME HD (1.3 km) is available.
pub fn is_in_france(location: ForecastLocation) -> bool {
    (41.0..=51.5).contains(&location.latitude_deg)
        && (-5.5..=10.0).contains(&location.longitude_deg)
}

/// Returns the cache key for `location` so AROME HD forecasts are cached
/// separately from default Open-Meteo forecasts.
pub fn model_cache_key(location: ForecastLocation) -> &'static str {
    if is_in_france(location) {
        "open-meteo-arome-hd"
    } else {
        "open-meteo"
    }
}

/// Zero-config astronomical weather provider backed by Open-Meteo.
#[derive(Clone, Debug)]
pub struct OpenMeteoProvider {
    client: reqwest::Client,
}

impl Default for OpenMeteoProvider {
    fn default() -> Self {
        Self::new()
    }
}

impl OpenMeteoProvider {
    pub fn new() -> Self {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(15))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self { client }
    }
}

impl WeatherProvider for OpenMeteoProvider {
    fn id(&self) -> &'static str {
        "open-meteo"
    }

    fn cache_key(&self, location: ForecastLocation) -> &'static str {
        model_cache_key(location)
    }

    fn display_name(&self) -> &'static str {
        "Open-Meteo"
    }

    fn fetch_forecast(
        &self,
        location: ForecastLocation,
    ) -> Pin<Box<dyn Future<Output = Result<AstroForecast, MeteoError>> + Send + '_>> {
        Box::pin(async move {
            let point_url = build_point_url(location);
            let grid_url = build_grid_url(location, DEFAULT_GRID_HALF_EXTENT_KM);

            let (point_res, grid_res) = tokio::join!(
                fetch_bytes(&self.client, &point_url),
                fetch_bytes(&self.client, &grid_url)
            );

            let point_bytes = point_res?;
            let now_unix = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0);

            let mut forecast = parse_point_response(&point_bytes, location, now_unix)?;

            let spatial_grid = match grid_res {
                Ok(bytes) => match parse_grid_response(&bytes, &forecast.hourly) {
                    Ok(grid) => Some(grid),
                    Err(err) => {
                        tracing::warn!("Failed to parse Open-Meteo spatial cloud grid: {err}");
                        Some(synthesize_uniform_grid(
                            &forecast.hourly,
                            DEFAULT_GRID_HALF_EXTENT_KM,
                        ))
                    }
                },
                Err(err) => {
                    tracing::warn!("Open-Meteo spatial cloud grid request failed: {err}");
                    Some(synthesize_uniform_grid(
                        &forecast.hourly,
                        DEFAULT_GRID_HALF_EXTENT_KM,
                    ))
                }
            };
            forecast.spatial_grid = spatial_grid;
            Ok(forecast)
        })
    }
}

async fn fetch_bytes(client: &reqwest::Client, url: &str) -> Result<Vec<u8>, MeteoError> {
    let resp = client.get(url).send().await?.error_for_status()?;
    let bytes = resp.bytes().await?;
    Ok(bytes.to_vec())
}

/// Generates 25 `(lat, lon)` pairs in row-major order (`row = 0..5` South→North, `col = 0..5` West→East).
pub fn build_spatial_grid_coords(center: ForecastLocation, half_extent_km: f32) -> Vec<(f64, f64)> {
    let km_per_deg_lat = 111.32_f64;
    let cos_lat = center.latitude_deg.to_radians().cos().abs().max(0.1);
    let km_per_deg_lon = 111.32_f64 * cos_lat;

    let mut coords = Vec::with_capacity(SPATIAL_GRID_CELLS);
    for row in 0..SPATIAL_GRID_DIM {
        let ny = (row as f64 / (SPATIAL_GRID_DIM - 1) as f64) * 2.0 - 1.0;
        let lat = (center.latitude_deg + (ny * f64::from(half_extent_km)) / km_per_deg_lat)
            .clamp(-89.9, 89.9);
        for col in 0..SPATIAL_GRID_DIM {
            let nx = (col as f64 / (SPATIAL_GRID_DIM - 1) as f64) * 2.0 - 1.0;
            let lon = center.longitude_deg + (nx * f64::from(half_extent_km)) / km_per_deg_lon;
            coords.push((lat, lon));
        }
    }
    coords
}

fn build_point_url(location: ForecastLocation) -> String {
    let models_param = if is_in_france(location) {
        format!("&models={AROME_HD_MODEL},{SEAMLESS_MODEL}")
    } else {
        String::new()
    };
    format!(
        "{OPEN_METEO_ENDPOINT}?latitude={:.4}&longitude={:.4}&forecast_days=3&timeformat=unixtime&timezone=UTC{models_param}&hourly=cloud_cover,cloud_cover_low,cloud_cover_mid,cloud_cover_high,temperature_2m,dew_point_2m,relative_humidity_2m,wind_speed_10m,wind_gusts_10m,wind_direction_10m,precipitation,visibility,wind_speed_250hPa,temperature_850hPa,temperature_500hPa",
        location.latitude_deg, location.longitude_deg
    )
}

fn build_grid_url(location: ForecastLocation, half_extent_km: f32) -> String {
    let coords = build_spatial_grid_coords(location, half_extent_km);
    let lats: Vec<String> = coords.iter().map(|(lat, _)| format!("{lat:.3}")).collect();
    let lons: Vec<String> = coords.iter().map(|(_, lon)| format!("{lon:.3}")).collect();
    if is_in_france(location) {
        format!(
            "{OPEN_METEO_ENDPOINT}?latitude={}&longitude={}&forecast_days=3&timeformat=unixtime&timezone=UTC&models={AROME_HD_MODEL}&hourly=cloud_cover_low,cloud_cover_mid,cloud_cover_high",
            lats.join(","),
            lons.join(",")
        )
    } else {
        format!(
            "{OPEN_METEO_ENDPOINT}?latitude={}&longitude={}&forecast_days=3&timeformat=unixtime&timezone=UTC&hourly=cloud_cover,cloud_cover_low,cloud_cover_mid,cloud_cover_high",
            lats.join(","),
            lons.join(",")
        )
    }
}

#[derive(Deserialize)]
struct PointResponse {
    hourly: PointHourly,
}

#[derive(Deserialize)]
struct PointHourly {
    time: Vec<i64>,
    #[serde(flatten)]
    fields: BTreeMap<String, Value>,
}

#[derive(Deserialize)]
struct GridCellResponse {
    hourly: GridCellHourly,
}

#[derive(Deserialize)]
struct GridCellHourly {
    time: Vec<i64>,
    #[serde(default)]
    cloud_cover: Vec<Option<f32>>,
    #[serde(default)]
    cloud_cover_low: Vec<Option<f32>>,
    #[serde(default)]
    cloud_cover_mid: Vec<Option<f32>>,
    #[serde(default)]
    cloud_cover_high: Vec<Option<f32>>,
}

fn opt_at(slice: &[Option<f32>], idx: usize) -> Option<f32> {
    slice.get(idx).copied().flatten()
}

fn get_f32(fields: &BTreeMap<String, Value>, key: &str, idx: usize) -> Option<f32> {
    fields
        .get(key)
        .and_then(Value::as_array)
        .and_then(|arr| arr.get(idx))
        .and_then(Value::as_f64)
        .map(|v| v as f32)
}

fn get_var(
    fields: &BTreeMap<String, Value>,
    base: &str,
    idx: usize,
    use_arome_hd: bool,
) -> Option<f32> {
    if use_arome_hd {
        let arome_key = format!("{base}_{AROME_HD_MODEL}");
        if let Some(v) = get_f32(fields, &arome_key, idx) {
            return Some(v);
        }
        let seamless_key = format!("{base}_{SEAMLESS_MODEL}");
        if let Some(v) = get_f32(fields, &seamless_key, idx) {
            return Some(v);
        }
    }
    get_f32(fields, base, idx)
}

fn random_overlap_total(low: f32, mid: f32, high: f32) -> f32 {
    (1.0 - (1.0 - low) * (1.0 - mid) * (1.0 - high)).clamp(0.0, 1.0)
}

fn extract_clouds(fields: &BTreeMap<String, Value>, idx: usize, use_arome_hd: bool) -> CloudLayers {
    if use_arome_hd {
        let arome_low = get_f32(fields, &format!("cloud_cover_low_{AROME_HD_MODEL}"), idx);
        let arome_mid = get_f32(fields, &format!("cloud_cover_mid_{AROME_HD_MODEL}"), idx);
        let arome_high = get_f32(fields, &format!("cloud_cover_high_{AROME_HD_MODEL}"), idx);
        if arome_low.is_some() || arome_mid.is_some() || arome_high.is_some() {
            let low = (arome_low.unwrap_or(0.0) / 100.0).clamp(0.0, 1.0);
            let mid = (arome_mid.unwrap_or(0.0) / 100.0).clamp(0.0, 1.0);
            let high = (arome_high.unwrap_or(0.0) / 100.0).clamp(0.0, 1.0);
            let total = random_overlap_total(low, mid, high);
            return CloudLayers::clamped(total, low, mid, high);
        }
        let low = (get_f32(fields, &format!("cloud_cover_low_{SEAMLESS_MODEL}"), idx)
            .unwrap_or(0.0)
            / 100.0)
            .clamp(0.0, 1.0);
        let mid = (get_f32(fields, &format!("cloud_cover_mid_{SEAMLESS_MODEL}"), idx)
            .unwrap_or(0.0)
            / 100.0)
            .clamp(0.0, 1.0);
        let high = (get_f32(fields, &format!("cloud_cover_high_{SEAMLESS_MODEL}"), idx)
            .unwrap_or(0.0)
            / 100.0)
            .clamp(0.0, 1.0);
        let total = get_f32(fields, &format!("cloud_cover_{SEAMLESS_MODEL}"), idx)
            .map(|v| (v / 100.0).clamp(0.0, 1.0))
            .unwrap_or_else(|| random_overlap_total(low, mid, high));
        return CloudLayers::clamped(total, low, mid, high);
    }

    let low = (get_f32(fields, "cloud_cover_low", idx).unwrap_or(0.0) / 100.0).clamp(0.0, 1.0);
    let mid = (get_f32(fields, "cloud_cover_mid", idx).unwrap_or(0.0) / 100.0).clamp(0.0, 1.0);
    let high = (get_f32(fields, "cloud_cover_high", idx).unwrap_or(0.0) / 100.0).clamp(0.0, 1.0);
    let total = get_f32(fields, "cloud_cover", idx)
        .map(|v| (v / 100.0).clamp(0.0, 1.0))
        .unwrap_or_else(|| random_overlap_total(low, mid, high));
    CloudLayers::clamped(total, low, mid, high)
}

pub(crate) fn parse_point_response(
    bytes: &[u8],
    location: ForecastLocation,
    fetched_at_unix: i64,
) -> Result<AstroForecast, MeteoError> {
    let parsed: PointResponse = serde_json::from_slice(bytes)?;
    let h = &parsed.hourly;
    if h.time.is_empty() {
        return Err(MeteoError::InvalidResponse(
            "Open-Meteo returned empty hourly time array".to_string(),
        ));
    }

    let use_arome_hd = is_in_france(location);
    let mut hourly = Vec::with_capacity(h.time.len());
    for (i, &unix_seconds) in h.time.iter().enumerate() {
        let clouds = extract_clouds(&h.fields, i, use_arome_hd);

        let temperature_c = get_var(&h.fields, "temperature_2m", i, use_arome_hd).unwrap_or(0.0);
        let dew_point_c =
            get_var(&h.fields, "dew_point_2m", i, use_arome_hd).unwrap_or(temperature_c);
        let dew_spread_c = (temperature_c - dew_point_c).max(0.0);
        let relative_humidity_pct = get_var(&h.fields, "relative_humidity_2m", i, use_arome_hd)
            .unwrap_or(50.0)
            .clamp(0.0, 100.0);
        let wind_speed_kmh = get_var(&h.fields, "wind_speed_10m", i, use_arome_hd)
            .unwrap_or(0.0)
            .max(0.0);
        let wind_gusts_kmh = get_var(&h.fields, "wind_gusts_10m", i, use_arome_hd)
            .unwrap_or(wind_speed_kmh)
            .max(wind_speed_kmh);
        let wind_direction_deg = get_var(&h.fields, "wind_direction_10m", i, use_arome_hd)
            .unwrap_or(0.0)
            .rem_euclid(360.0);
        let precipitation_mm = get_var(&h.fields, "precipitation", i, use_arome_hd)
            .unwrap_or(0.0)
            .max(0.0);
        let visibility_m = get_var(&h.fields, "visibility", i, use_arome_hd);
        let jet_stream_kmh = get_var(&h.fields, "wind_speed_250hPa", i, use_arome_hd)
            .unwrap_or(40.0)
            .max(0.0);
        let lapse = match (
            get_var(&h.fields, "temperature_850hPa", i, use_arome_hd),
            get_var(&h.fields, "temperature_500hPa", i, use_arome_hd),
        ) {
            (Some(t850), Some(t500)) => Some(t850 - t500),
            _ => None,
        };

        let (seeing_arcsec, seeing_index) = estimate_seeing(jet_stream_kmh, lapse, wind_speed_kmh);
        let transparency_index = estimate_transparency(clouds, relative_humidity_pct, visibility_m);
        let quality_score = compute_quality_score(
            clouds,
            seeing_index,
            transparency_index,
            precipitation_mm,
            wind_speed_kmh,
            dew_spread_c,
        );

        hourly.push(HourlyForecast {
            unix_seconds,
            clouds,
            temperature_c,
            dew_point_c,
            dew_spread_c,
            relative_humidity_pct,
            wind_speed_kmh,
            wind_gusts_kmh,
            wind_direction_deg,
            precipitation_mm,
            visibility_m,
            jet_stream_kmh,
            seeing_arcsec,
            seeing_index,
            transparency_index,
            quality_score,
        });
    }

    let provider_id = model_cache_key(location).to_string();
    let provider_name = if use_arome_hd {
        "Open-Meteo · AROME HD".to_string()
    } else {
        "Open-Meteo".to_string()
    };

    Ok(AstroForecast {
        provider_id,
        provider_name,
        location,
        fetched_at_unix,
        hourly,
        spatial_grid: None,
    })
}

pub(crate) fn parse_grid_response(
    bytes: &[u8],
    point_hourly: &[HourlyForecast],
) -> Result<SpatialCloudGrid, MeteoError> {
    let cells_resp: Vec<GridCellResponse> = serde_json::from_slice(bytes)?;
    if cells_resp.len() != SPATIAL_GRID_CELLS {
        return Err(MeteoError::InvalidResponse(format!(
            "Expected {SPATIAL_GRID_CELLS} spatial grid cells, got {}",
            cells_resp.len()
        )));
    }

    let time_len = cells_resp[0].hourly.time.len();
    if time_len == 0 {
        return Err(MeteoError::InvalidResponse(
            "Spatial grid returned empty time array".to_string(),
        ));
    }

    let mut slices = Vec::with_capacity(time_len);
    for t_idx in 0..time_len {
        let unix_seconds = cells_resp[0].hourly.time[t_idx];
        let fallback_clouds = point_hourly.get(t_idx).map(|h| h.clouds);
        let mut cells = [[0.0_f32; 4]; SPATIAL_GRID_CELLS];
        for (cell_idx, cell) in cells_resp.iter().enumerate() {
            let opt_low = opt_at(&cell.hourly.cloud_cover_low, t_idx);
            let opt_mid = opt_at(&cell.hourly.cloud_cover_mid, t_idx);
            let opt_high = opt_at(&cell.hourly.cloud_cover_high, t_idx);
            let opt_total = opt_at(&cell.hourly.cloud_cover, t_idx);

            if opt_low.is_none() && opt_mid.is_none() && opt_high.is_none() && opt_total.is_none() {
                if let Some(fb) = fallback_clouds {
                    cells[cell_idx] = [fb.low, fb.mid, fb.high, fb.total];
                    continue;
                }
            }

            let low = (opt_low.unwrap_or(0.0) / 100.0).clamp(0.0, 1.0);
            let mid = (opt_mid.unwrap_or(0.0) / 100.0).clamp(0.0, 1.0);
            let high = (opt_high.unwrap_or(0.0) / 100.0).clamp(0.0, 1.0);
            let total = opt_total
                .map(|v| (v / 100.0).clamp(0.0, 1.0))
                .unwrap_or_else(|| random_overlap_total(low, mid, high));
            cells[cell_idx] = [low, mid, high, total];
        }

        let (wind_u_kmh, wind_v_kmh) = point_hourly
            .get(t_idx)
            .map(|h| wind_to_drift_uv(h.wind_speed_kmh, h.wind_direction_deg))
            .unwrap_or((0.0, 0.0));

        slices.push(SpatialCloudSlice {
            unix_seconds,
            cells,
            wind_u_kmh,
            wind_v_kmh,
        });
    }

    Ok(SpatialCloudGrid {
        half_extent_km: DEFAULT_GRID_HALF_EXTENT_KM,
        slices,
    })
}

fn synthesize_uniform_grid(hourly: &[HourlyForecast], half_extent_km: f32) -> SpatialCloudGrid {
    let slices = hourly
        .iter()
        .map(|h| {
            let (wind_u_kmh, wind_v_kmh) = wind_to_drift_uv(h.wind_speed_kmh, h.wind_direction_deg);
            let c = [h.clouds.low, h.clouds.mid, h.clouds.high, h.clouds.total];
            SpatialCloudSlice {
                unix_seconds: h.unix_seconds,
                cells: [c; SPATIAL_GRID_CELLS],
                wind_u_kmh,
                wind_v_kmh,
            }
        })
        .collect();
    SpatialCloudGrid {
        half_extent_km,
        slices,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn france_bounding_box_detects_france_and_excludes_abroad() {
        assert!(is_in_france(ForecastLocation::new(48.86, 2.35))); // Paris
        assert!(is_in_france(ForecastLocation::new(45.76, 4.83))); // Lyon
        assert!(is_in_france(ForecastLocation::new(41.92, 8.74))); // Ajaccio, Corsica
        assert!(!is_in_france(ForecastLocation::new(51.51, -0.13))); // London (lat > 51.5)
        assert!(!is_in_france(ForecastLocation::new(40.42, -3.70))); // Madrid (lat < 41.0)
        assert!(!is_in_france(ForecastLocation::new(40.71, -74.01))); // New York
    }

    #[test]
    fn spatial_grid_coords_are_centered_and_ordered() {
        let center = ForecastLocation::new(45.0, 5.0);
        let coords = build_spatial_grid_coords(center, 50.0);
        assert_eq!(coords.len(), SPATIAL_GRID_CELLS);
        // Center cell (index 12) should match center
        assert!((coords[12].0 - 45.0).abs() < 1e-6);
        assert!((coords[12].1 - 5.0).abs() < 1e-6);
        // South-West < North-East
        assert!(coords[0].0 < coords[24].0);
        assert!(coords[0].1 < coords[24].1);
    }

    #[test]
    fn parses_point_and_grid_json_outside_france() {
        let point_json = br#"{
            "hourly": {
                "time": [1700000000, 1700003600],
                "cloud_cover": [10.0, 80.0],
                "cloud_cover_low": [5.0, 60.0],
                "cloud_cover_mid": [5.0, 20.0],
                "cloud_cover_high": [0.0, 10.0],
                "temperature_2m": [12.0, 10.0],
                "dew_point_2m": [8.0, 9.0],
                "relative_humidity_2m": [76.0, 92.0],
                "wind_speed_10m": [8.0, 18.0],
                "wind_gusts_10m": [14.0, 28.0],
                "wind_direction_10m": [180.0, 270.0],
                "precipitation": [0.0, 0.0],
                "visibility": [24000.0, 8000.0],
                "wind_speed_250hPa": [45.0, 120.0],
                "temperature_850hPa": [5.0, 4.0],
                "temperature_500hPa": [-15.0, -24.0]
            }
        }"#;

        let loc = ForecastLocation::new(52.52, 13.41); // Berlin (outside France)
        let forecast = parse_point_response(point_json, loc, 1700000000).unwrap();
        assert_eq!(forecast.provider_id, "open-meteo");
        assert_eq!(forecast.provider_name, "Open-Meteo");
        assert_eq!(forecast.hourly.len(), 2);
        assert!((forecast.hourly[0].clouds.total - 0.1).abs() < 1e-5);
        assert!(forecast.hourly[0].quality_score > forecast.hourly[1].quality_score);

        // Build 25-element grid JSON
        let cell = r#"{"hourly":{"time":[1700000000,1700003600],"cloud_cover":[10,80],"cloud_cover_low":[5,60],"cloud_cover_mid":[5,20],"cloud_cover_high":[0,10]}}"#;
        let grid_json = format!("[{}]", vec![cell; SPATIAL_GRID_CELLS].join(","));
        let grid = parse_grid_response(grid_json.as_bytes(), &forecast.hourly).unwrap();
        assert_eq!(grid.slices.len(), 2);
        assert!((grid.slices[1].cells[0][0] - 0.6).abs() < 1e-5);
    }

    #[test]
    fn parses_arome_hd_with_seamless_fallback_in_france() {
        let point_json = br#"{
            "hourly": {
                "time": [1700000000, 1700003600],
                "cloud_cover_meteofrance_arome_france_hd": [null, null],
                "cloud_cover_meteofrance_seamless": [5.0, 90.0],
                "cloud_cover_low_meteofrance_arome_france_hd": [50.0, null],
                "cloud_cover_low_meteofrance_seamless": [0.0, 80.0],
                "cloud_cover_mid_meteofrance_arome_france_hd": [20.0, null],
                "cloud_cover_mid_meteofrance_seamless": [0.0, 10.0],
                "cloud_cover_high_meteofrance_arome_france_hd": [0.0, null],
                "cloud_cover_high_meteofrance_seamless": [0.0, 0.0],
                "temperature_2m_meteofrance_arome_france_hd": [11.0, null],
                "temperature_2m_meteofrance_seamless": [9.0, 8.0],
                "wind_speed_250hPa_meteofrance_arome_france_hd": [null, null],
                "wind_speed_250hPa_meteofrance_seamless": [130.0, 95.0]
            }
        }"#;

        let loc = ForecastLocation::new(48.86, 2.35); // Paris
        let forecast = parse_point_response(point_json, loc, 1700000000).unwrap();
        assert_eq!(forecast.provider_id, "open-meteo-arome-hd");
        assert_eq!(forecast.provider_name, "Open-Meteo · AROME HD");
        assert_eq!(forecast.hourly.len(), 2);

        // Hour 0: uses AROME HD L/M/H (50%, 20%, 0%) -> random overlap 1 - 0.5*0.8 = 0.60
        assert!((forecast.hourly[0].clouds.low - 0.5).abs() < 1e-5);
        assert!((forecast.hourly[0].clouds.total - 0.6).abs() < 1e-5);
        assert!((forecast.hourly[0].temperature_c - 11.0).abs() < 1e-5);
        // Jet stream falls back to seamless
        assert!((forecast.hourly[0].jet_stream_kmh - 130.0).abs() < 1e-5);

        // Hour 1: AROME HD is null -> falls back to seamless
        assert!((forecast.hourly[1].clouds.total - 0.9).abs() < 1e-5);
        assert!((forecast.hourly[1].temperature_c - 8.0).abs() < 1e-5);
    }
}
