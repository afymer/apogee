use std::future::Future;
use std::pin::Pin;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::Deserialize;

use crate::model::{
    AstroForecast, CloudLayers, DEFAULT_GRID_HALF_EXTENT_KM, ForecastLocation, HourlyForecast,
    SPATIAL_GRID_CELLS, SPATIAL_GRID_DIM, SpatialCloudGrid, SpatialCloudSlice,
    compute_quality_score, estimate_seeing, estimate_transparency, wind_to_drift_uv,
};
use crate::provider::{MeteoError, WeatherProvider};

const OPEN_METEO_ENDPOINT: &str = "https://api.open-meteo.com/v1/forecast";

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
    format!(
        "{OPEN_METEO_ENDPOINT}?latitude={:.4}&longitude={:.4}&forecast_days=3&timeformat=unixtime&timezone=UTC&hourly=cloud_cover,cloud_cover_low,cloud_cover_mid,cloud_cover_high,temperature_2m,dew_point_2m,relative_humidity_2m,wind_speed_10m,wind_gusts_10m,wind_direction_10m,precipitation,visibility,wind_speed_250hPa,temperature_850hPa,temperature_500hPa",
        location.latitude_deg, location.longitude_deg
    )
}

fn build_grid_url(location: ForecastLocation, half_extent_km: f32) -> String {
    let coords = build_spatial_grid_coords(location, half_extent_km);
    let lats: Vec<String> = coords.iter().map(|(lat, _)| format!("{lat:.3}")).collect();
    let lons: Vec<String> = coords.iter().map(|(_, lon)| format!("{lon:.3}")).collect();
    format!(
        "{OPEN_METEO_ENDPOINT}?latitude={}&longitude={}&forecast_days=3&timeformat=unixtime&timezone=UTC&hourly=cloud_cover,cloud_cover_low,cloud_cover_mid,cloud_cover_high",
        lats.join(","),
        lons.join(",")
    )
}

#[derive(Deserialize)]
struct PointResponse {
    hourly: PointHourly,
}

#[derive(Deserialize)]
struct PointHourly {
    time: Vec<i64>,
    #[serde(default)]
    cloud_cover: Vec<Option<f32>>,
    #[serde(default)]
    cloud_cover_low: Vec<Option<f32>>,
    #[serde(default)]
    cloud_cover_mid: Vec<Option<f32>>,
    #[serde(default)]
    cloud_cover_high: Vec<Option<f32>>,
    #[serde(default)]
    temperature_2m: Vec<Option<f32>>,
    #[serde(default)]
    dew_point_2m: Vec<Option<f32>>,
    #[serde(default)]
    relative_humidity_2m: Vec<Option<f32>>,
    #[serde(default)]
    wind_speed_10m: Vec<Option<f32>>,
    #[serde(default)]
    wind_gusts_10m: Vec<Option<f32>>,
    #[serde(default)]
    wind_direction_10m: Vec<Option<f32>>,
    #[serde(default)]
    precipitation: Vec<Option<f32>>,
    #[serde(default)]
    visibility: Vec<Option<f32>>,
    #[serde(default, rename = "wind_speed_250hPa")]
    wind_speed_250hpa: Vec<Option<f32>>,
    #[serde(default, rename = "temperature_850hPa")]
    temperature_850hpa: Vec<Option<f32>>,
    #[serde(default, rename = "temperature_500hPa")]
    temperature_500hpa: Vec<Option<f32>>,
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

    let mut hourly = Vec::with_capacity(h.time.len());
    for (i, &unix_seconds) in h.time.iter().enumerate() {
        let total = opt_at(&h.cloud_cover, i).unwrap_or(0.0) / 100.0;
        let low = opt_at(&h.cloud_cover_low, i).unwrap_or(0.0) / 100.0;
        let mid = opt_at(&h.cloud_cover_mid, i).unwrap_or(0.0) / 100.0;
        let high = opt_at(&h.cloud_cover_high, i).unwrap_or(0.0) / 100.0;
        let clouds = CloudLayers::clamped(total, low, mid, high);

        let temperature_c = opt_at(&h.temperature_2m, i).unwrap_or(0.0);
        let dew_point_c = opt_at(&h.dew_point_2m, i).unwrap_or(temperature_c);
        let dew_spread_c = (temperature_c - dew_point_c).max(0.0);
        let relative_humidity_pct = opt_at(&h.relative_humidity_2m, i)
            .unwrap_or(50.0)
            .clamp(0.0, 100.0);
        let wind_speed_kmh = opt_at(&h.wind_speed_10m, i).unwrap_or(0.0).max(0.0);
        let wind_gusts_kmh = opt_at(&h.wind_gusts_10m, i)
            .unwrap_or(wind_speed_kmh)
            .max(wind_speed_kmh);
        let wind_direction_deg = opt_at(&h.wind_direction_10m, i)
            .unwrap_or(0.0)
            .rem_euclid(360.0);
        let precipitation_mm = opt_at(&h.precipitation, i).unwrap_or(0.0).max(0.0);
        let visibility_m = opt_at(&h.visibility, i);
        let jet_stream_kmh = opt_at(&h.wind_speed_250hpa, i).unwrap_or(40.0).max(0.0);
        let lapse = match (
            opt_at(&h.temperature_850hpa, i),
            opt_at(&h.temperature_500hpa, i),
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

    Ok(AstroForecast {
        provider_id: "open-meteo".to_string(),
        provider_name: "Open-Meteo".to_string(),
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
        let mut cells = [[0.0_f32; 4]; SPATIAL_GRID_CELLS];
        for (cell_idx, cell) in cells_resp.iter().enumerate() {
            let low = opt_at(&cell.hourly.cloud_cover_low, t_idx).unwrap_or(0.0) / 100.0;
            let mid = opt_at(&cell.hourly.cloud_cover_mid, t_idx).unwrap_or(0.0) / 100.0;
            let high = opt_at(&cell.hourly.cloud_cover_high, t_idx).unwrap_or(0.0) / 100.0;
            let total = opt_at(&cell.hourly.cloud_cover, t_idx).unwrap_or(0.0) / 100.0;
            cells[cell_idx] = [
                low.clamp(0.0, 1.0),
                mid.clamp(0.0, 1.0),
                high.clamp(0.0, 1.0),
                total.clamp(0.0, 1.0),
            ];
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
    fn parses_point_and_grid_json() {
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

        let loc = ForecastLocation::new(45.0, 5.0);
        let forecast = parse_point_response(point_json, loc, 1700000000).unwrap();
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
}
