use std::future::Future;
use std::pin::Pin;

use crate::model::{AstroForecast, ForecastLocation};

/// Errors returned by astronomical weather providers and cache operations.
#[derive(Debug, thiserror::Error)]
pub enum MeteoError {
    #[error("HTTP request failed: {0}")]
    Http(#[from] reqwest::Error),
    #[error("Failed to decode weather response: {0}")]
    Decode(#[from] serde_json::Error),
    #[error("Invalid weather response: {0}")]
    InvalidResponse(String),
    #[error("Cache I/O failed: {0}")]
    Io(#[from] std::io::Error),
}

/// Pluggable astronomical weather forecast provider.
pub trait WeatherProvider: Send + Sync {
    /// Stable provider identifier (used for cache keys and settings).
    fn id(&self) -> &'static str;

    /// Location-specific cache key (defaults to [`WeatherProvider::id`]).
    fn cache_key(&self, _location: ForecastLocation) -> &'static str {
        self.id()
    }

    /// Human-readable provider name shown in the UI.
    fn display_name(&self) -> &'static str;

    /// Fetches an hourly + spatial cloud forecast for `location`.
    fn fetch_forecast(
        &self,
        location: ForecastLocation,
    ) -> Pin<Box<dyn Future<Output = Result<AstroForecast, MeteoError>> + Send + '_>>;
}
