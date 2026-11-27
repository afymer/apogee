pub mod cache;
pub mod model;
pub mod open_meteo;
pub mod provider;

pub use cache::ForecastCache;
pub use model::{
    AstroForecast, CloudLayers, DEFAULT_GRID_HALF_EXTENT_KM, ForecastLocation, HourlyForecast,
    InterpolatedCloudField, SPATIAL_GRID_CELLS, SPATIAL_GRID_DIM, SpatialCloudGrid,
    SpatialCloudSlice, clearoutside_url, compute_quality_score, estimate_seeing,
    estimate_transparency, meteoblue_seeing_url, wind_to_drift_uv,
};
pub use open_meteo::{OpenMeteoProvider, build_spatial_grid_coords, is_in_france};
pub use provider::{MeteoError, WeatherProvider};
