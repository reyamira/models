use anyhow::{Context, Result};

use crate::data::ProvidersMap;

const API_URL: &str = "https://models.dev/api.json";

/// Fetch the models.dev catalog through the disk cache (issue #63).
///
/// Cache policy lives in [`crate::cache`]: fresh cache is served without any
/// network request; on network failure a stale cache is served with a warning;
/// `--offline` / `MODELSDEV_OFFLINE` restrict the source to the cache.
pub fn fetch_providers() -> Result<ProvidersMap> {
    let ttl = crate::config::Config::load()
        .unwrap_or_default()
        .cache
        .catalog_ttl_seconds;
    let bytes = crate::cache::fetch_api_bytes(API_URL, ttl)?;
    let providers: ProvidersMap =
        serde_json::from_slice(&bytes).context("Failed to parse API response")?;
    Ok(providers)
}
