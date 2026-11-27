use std::fs;
use std::path::PathBuf;

use crate::model::{AstroForecast, ForecastLocation};
use crate::provider::MeteoError;

/// Disk cache for [`AstroForecast`] documents.
#[derive(Clone, Debug)]
pub struct ForecastCache {
    dir: PathBuf,
}

impl Default for ForecastCache {
    fn default() -> Self {
        Self::open_default()
    }
}

impl ForecastCache {
    pub fn open_default() -> Self {
        let base = dirs::cache_dir().unwrap_or_else(std::env::temp_dir);
        Self::new(base.join("apogee").join("meteo"))
    }

    pub fn new(dir: PathBuf) -> Self {
        Self { dir }
    }

    fn path_for(&self, provider_id: &str, location: ForecastLocation) -> PathBuf {
        let filename = format!(
            "{provider_id}_{:.2}_{:.2}.json",
            location.latitude_deg, location.longitude_deg
        );
        self.dir.join(filename)
    }

    /// Loads a cached forecast if it exists and is fresher than `ttl_secs`.
    pub fn load_if_fresh(
        &self,
        provider_id: &str,
        location: ForecastLocation,
        now_unix: i64,
        ttl_secs: i64,
    ) -> Option<AstroForecast> {
        let forecast = self.load_any(provider_id, location)?;
        if forecast.is_stale(now_unix, ttl_secs) {
            None
        } else {
            Some(forecast)
        }
    }

    /// Loads any cached forecast for `(provider_id, location)`, even if stale (offline fallback).
    pub fn load_any(&self, provider_id: &str, location: ForecastLocation) -> Option<AstroForecast> {
        let path = self.path_for(provider_id, location);
        let bytes = fs::read(path).ok()?;
        serde_json::from_slice(&bytes).ok()
    }

    /// Atomically writes `forecast` to the disk cache.
    pub fn save(&self, forecast: &AstroForecast) -> Result<(), MeteoError> {
        fs::create_dir_all(&self.dir)?;
        let path = self.path_for(&forecast.provider_id, forecast.location);
        let tmp_path = path.with_extension("json.tmp");
        let bytes = serde_json::to_vec(forecast)?;
        fs::write(&tmp_path, &bytes)?;
        fs::rename(tmp_path, path)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{CloudLayers, HourlyForecast};

    #[test]
    fn cache_round_trip_and_ttl() {
        let dir =
            std::env::temp_dir().join(format!("apogee_meteo_cache_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let cache = ForecastCache::new(dir.clone());

        let loc = ForecastLocation::new(45.123, 5.456);
        let forecast = AstroForecast {
            provider_id: "open-meteo".to_string(),
            provider_name: "Open-Meteo".to_string(),
            location: loc,
            fetched_at_unix: 1000,
            hourly: vec![HourlyForecast {
                unix_seconds: 1000,
                clouds: CloudLayers::default(),
                temperature_c: 10.0,
                dew_point_c: 5.0,
                dew_spread_c: 5.0,
                relative_humidity_pct: 60.0,
                wind_speed_kmh: 5.0,
                wind_gusts_kmh: 8.0,
                wind_direction_deg: 0.0,
                precipitation_mm: 0.0,
                visibility_m: Some(20_000.0),
                jet_stream_kmh: 30.0,
                seeing_arcsec: 1.0,
                seeing_index: 5,
                transparency_index: 5,
                quality_score: 95,
            }],
            spatial_grid: None,
        };

        cache.save(&forecast).unwrap();
        assert!(cache.load_if_fresh("open-meteo", loc, 1500, 1800).is_some());
        assert!(cache.load_if_fresh("open-meteo", loc, 3000, 1800).is_none());
        assert!(cache.load_any("open-meteo", loc).is_some());

        let _ = fs::remove_dir_all(&dir);
    }
}
