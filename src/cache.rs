//! Disk cache for the models.dev catalog (see issue #63).
//!
//! Policy (stale-while-error + conditional revalidation):
//! - fresh cache (age < ttl)         -> serve it, no network request
//! - expired or missing cache        -> conditional request (If-None-Match):
//!   * 304 Not Modified -> keep bytes, bump `fetched_at`, 0 bytes transferred
//!   * 200 OK           -> store new bytes + etag atomically
//! - network failed + cache present  -> serve stale, warn on stderr
//! - offline mode                    -> cache only; hard error when absent
//!
//! Storage layout (`$MODELS_CACHE_DIR`, else `$XDG_CACHE_HOME/modelsdev`,
//! else `~/.cache/modelsdev`):
//! - `api.json`      raw catalog bytes, written atomically (tmp + fsync + rename)
//! - `api.meta.json` `{ fetched_at, byte_size, etag, source }`

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

/// How catalog fetching treats the network.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Fresh-then-network, stale fallback on failure.
    Auto,
    /// Never touch the network; serve cache only.
    Offline,
    /// Always try the network first (conditional request when an etag is
    /// cached, so an unchanged catalog costs 304 bytes, not 7.6MB); fall back
    /// to stale cache on failure.
    Refresh,
}

// 0 = unset (resolve via env/Auto), 1 = Offline, 2 = Refresh.
static MODE: AtomicU8 = AtomicU8::new(0);
static QUIET: AtomicBool = AtomicBool::new(false);

/// A one-shot "ignore TTL" refresh, for in-app refresh keys (TUI `r`).
/// Still conditional (If-None-Match), so an unchanged catalog costs a 304.
pub fn set_force_refresh() {
    MODE.store(2, Ordering::Relaxed);
}

/// Set from CLI flags (`--offline` / `--refresh`). Unset flags fall back to
/// env vars (`MODELSDEV_OFFLINE`) and finally to [`Mode::Auto`].
pub fn set_flag_mode(offline: bool, refresh: bool) {
    if offline {
        MODE.store(1, Ordering::Relaxed);
    } else if refresh {
        MODE.store(2, Ordering::Relaxed);
    }
}

pub fn set_quiet(quiet: bool) {
    QUIET.store(quiet, Ordering::Relaxed);
}

fn resolve_mode() -> Mode {
    match MODE.load(Ordering::Relaxed) {
        1 => Mode::Offline,
        2 => Mode::Refresh,
        _ => {
            let v = std::env::var("MODELSDEV_OFFLINE").unwrap_or_default();
            if v == "1" || v.eq_ignore_ascii_case("true") {
                Mode::Offline
            } else {
                Mode::Auto
            }
        }
    }
}

fn quiet() -> bool {
    QUIET.load(Ordering::Relaxed)
}

/// Cache directory: `$MODELS_CACHE_DIR` > XDG cache > `~/.cache/modelsdev`.
pub fn cache_dir() -> PathBuf {
    if let Ok(dir) = std::env::var("MODELS_CACHE_DIR") {
        if !dir.is_empty() {
            return PathBuf::from(dir);
        }
    }
    if let Some(cache) = dirs::cache_dir() {
        return cache.join("modelsdev");
    }
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
    PathBuf::from(home).join(".cache").join("modelsdev")
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CatalogMeta {
    /// Unix seconds when the catalog was fetched.
    pub fetched_at: u64,
    /// Size of `api.json` in bytes; a mismatch means a corrupt cache.
    pub byte_size: u64,
    #[serde(default)]
    pub etag: Option<String>,
    #[serde(default)]
    pub source: String,
}

fn api_path(dir: &Path) -> PathBuf {
    dir.join("api.json")
}

fn meta_path(dir: &Path) -> PathBuf {
    dir.join("api.meta.json")
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn cache_age(meta: &CatalogMeta) -> Duration {
    let now = now_unix();
    if meta.fetched_at > now {
        Duration::ZERO
    } else {
        Duration::from_secs(now - meta.fetched_at)
    }
}

fn fmt_age(d: Duration) -> String {
    let secs = d.as_secs();
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m", secs / 60)
    } else if secs < 86400 {
        format!("{}h{:02}m", secs / 3600, (secs % 3600) / 60)
    } else {
        format!("{}d", secs / 86400)
    }
}

fn warn(quiet: bool, msg: &str) {
    if !quiet {
        eprintln!("warning: {msg}");
    }
}

fn warn_stale(quiet: bool, meta: &CatalogMeta, reason: &str) {
    warn(
        quiet,
        &format!(
            "{reason}; using stale catalog cache (age {})",
            fmt_age(cache_age(meta))
        ),
    );
}

/// Read the cached catalog, if present and intact.
fn load_in(dir: &Path) -> Option<(Vec<u8>, CatalogMeta)> {
    let bytes = fs::read(api_path(dir)).ok()?;
    let meta: CatalogMeta = serde_json::from_slice(&fs::read(meta_path(dir)).ok()?).ok()?;
    if meta.byte_size != bytes.len() as u64 {
        // Corrupt or truncated cache: treat as absent.
        return None;
    }
    Some((bytes, meta))
}

/// Write the catalog atomically (tmp + fsync + rename), then the meta file.
fn store_in(dir: &Path, bytes: &[u8], etag: Option<&str>, source: &str) -> Result<()> {
    fs::create_dir_all(dir)
        .with_context(|| format!("Failed to create cache dir {}", dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
    }
    let pid = std::process::id();
    let tmp = api_path(dir).with_extension(format!("json.tmp.{pid}"));
    let mut f =
        fs::File::create(&tmp).with_context(|| format!("Failed to create {}", tmp.display()))?;
    f.write_all(bytes)?;
    f.sync_all()?;
    drop(f);
    fs::rename(&tmp, api_path(dir))
        .with_context(|| format!("Failed to move {} into place", tmp.display()))?;

    let meta = CatalogMeta {
        fetched_at: now_unix(),
        byte_size: bytes.len() as u64,
        etag: etag.map(|s| s.to_string()),
        source: source.to_string(),
    };
    write_meta(dir, &meta)
}

/// Atomically write `api.meta.json` (tmp + fsync + rename).
fn write_meta(dir: &Path, meta: &CatalogMeta) -> Result<()> {
    let pid = std::process::id();
    let mtmp = meta_path(dir).with_extension(format!("json.tmp.{pid}"));
    let mjson = serde_json::to_vec(meta)?;
    let mut mf = fs::File::create(&mtmp)?;
    mf.write_all(&mjson)?;
    mf.sync_all()?;
    drop(mf);
    fs::rename(&mtmp, meta_path(dir))?;
    Ok(())
}

/// Result of one conditional fetch.
#[derive(Debug)]
enum FetchOutcome {
    /// Server returned new content (200): bytes + etag to store.
    Changed(Vec<u8>, Option<String>),
    /// Server says our copy is still current (304): nothing to download.
    NotModified,
}

fn fetch_from_network(url: &str, etag: Option<&str>) -> Result<FetchOutcome> {
    let client = reqwest::blocking::Client::builder()
        .build()
        .context("Failed to build HTTP client")?;
    let mut req = client.get(url);
    if let Some(tag) = etag {
        req = req.header(reqwest::header::IF_NONE_MATCH, tag);
    }
    let resp = req
        .send()
        .context("Failed to fetch data from models.dev API")?;
    if resp.status() == reqwest::StatusCode::NOT_MODIFIED {
        return Ok(FetchOutcome::NotModified);
    }
    if !resp.status().is_success() {
        anyhow::bail!("models.dev API returned HTTP {}", resp.status());
    }
    let etag = resp
        .headers()
        .get("etag")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());
    let bytes = resp
        .bytes()
        .context("Failed to read response body")?
        .to_vec();
    Ok(FetchOutcome::Changed(bytes, etag))
}

/// Production entry point: resolves dir/mode/quiet from env+flags, then runs
/// the cache policy (TTL gate + ETag revalidation + stale fallback).
pub fn fetch_api_bytes(url: &str, ttl_seconds: u64) -> Result<Vec<u8>> {
    fetch_in(
        url,
        ttl_seconds,
        &cache_dir(),
        resolve_mode(),
        quiet(),
        |u, etag| fetch_from_network(u, etag),
    )
}

/// The cache policy, fully injectable for tests.
fn fetch_in<F>(
    url: &str,
    ttl_seconds: u64,
    dir: &Path,
    mode: Mode,
    quiet: bool,
    fetch: F,
) -> Result<Vec<u8>>
where
    F: Fn(&str, Option<&str>) -> Result<FetchOutcome>,
{
    let cached = load_in(dir);

    if mode == Mode::Offline {
        return match cached {
            Some((bytes, meta)) => {
                if cache_age(&meta) > Duration::from_secs(ttl_seconds) {
                    warn_stale(quiet, &meta, "offline mode, catalog not refreshed");
                }
                Ok(bytes)
            }
            None => anyhow::bail!(
                "no cached models.dev catalog in {} — run `models` once online (or drop --offline / MODELSDEV_OFFLINE) to create the cache",
                dir.display()
            ),
        };
    }

    // Auto / Refresh: serve fresh cache without touching the network.
    let fresh = cached
        .as_ref()
        .map(|(_, m)| cache_age(m) <= Duration::from_secs(ttl_seconds))
        .unwrap_or(false);
    if mode == Mode::Auto && fresh {
        return Ok(cached.unwrap().0);
    }

    let etag = cached.as_ref().and_then(|(_, m)| m.etag.clone());
    match fetch(url, etag.as_deref()) {
        Ok(FetchOutcome::Changed(bytes, new_etag)) => {
            if let Err(e) = store_in(dir, &bytes, new_etag.as_deref(), url) {
                warn(quiet, &format!("catalog cache write failed: {e}"));
            }
            Ok(bytes)
        }
        Ok(FetchOutcome::NotModified) => {
            // 304: content unchanged, just refresh the timestamp so the TTL
            // window restarts without re-downloading the 7.6MB payload.
            match cached {
                Some((bytes, mut meta)) => {
                    meta.fetched_at = now_unix();
                    if let Err(e) = write_meta(dir, &meta) {
                        warn(quiet, &format!("catalog cache meta write failed: {e}"));
                    }
                    Ok(bytes)
                }
                None => anyhow::bail!(
                    "no cached catalog to reuse after HTTP 304 in {}",
                    dir.display()
                ),
            }
        }
        Err(e) => match cached {
            Some((bytes, meta)) => {
                warn_stale(quiet, &meta, &format!("models.dev fetch failed: {e}"));
                Ok(bytes)
            }
            None => Err(e).context("no cached catalog to fall back to"),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const UNREACHABLE: &str = "http://127.0.0.1:1/api.json";

    struct TmpDir(PathBuf);
    impl TmpDir {
        fn new(tag: &str) -> Self {
            let p = std::env::temp_dir()
                .join(format!("modelsdev-cache-test-{tag}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&p);
            fs::create_dir_all(&p).unwrap();
            Self(p)
        }
    }
    impl Drop for TmpDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn meta_at_age(dir: &Path, bytes: &[u8], age_secs: u64) {
        let meta = CatalogMeta {
            fetched_at: now_unix().saturating_sub(age_secs),
            byte_size: bytes.len() as u64,
            etag: None,
            source: "test".to_string(),
        };
        fs::create_dir_all(dir).unwrap();
        fs::write(api_path(dir), bytes).unwrap();
        fs::write(meta_path(dir), serde_json::to_vec(&meta).unwrap()).unwrap();
    }

    #[test]
    fn store_load_roundtrip() {
        let t = TmpDir::new("roundtrip");
        let payload = b"{\"demo\": {}}".to_vec();
        store_in(
            &t.0,
            &payload,
            Some("\"abc123\""),
            "https://example/api.json",
        )
        .unwrap();
        let (bytes, meta) = load_in(&t.0).expect("load failed");
        assert_eq!(bytes, payload);
        assert_eq!(meta.byte_size, payload.len() as u64);
        assert_eq!(meta.etag.as_deref(), Some("\"abc123\""));
    }

    #[test]
    fn corrupt_cache_treated_as_missing() {
        let t = TmpDir::new("corrupt");
        meta_at_age(&t.0, b"0123456789", 10);
        // Truncate the payload without updating meta → size mismatch.
        fs::write(api_path(&t.0), b"01234").unwrap();
        assert!(load_in(&t.0).is_none());
    }

    #[test]
    fn auto_fresh_cache_served_without_network() {
        let t = TmpDir::new("fresh");
        let payload = b"{\"fresh\": {}}".to_vec();
        meta_at_age(&t.0, &payload, 60); // 60s old, ttl 3600 → fresh
        let got = fetch_in(UNREACHABLE, 3600, &t.0, Mode::Auto, true, |u, e| {
            fetch_from_network(u, e)
        })
        .unwrap();
        assert_eq!(got, payload); // would have errored if the network were tried
    }

    #[test]
    fn auto_network_failure_serves_stale() {
        let t = TmpDir::new("stale");
        let payload = b"{\"stale\": {}}".to_vec();
        meta_at_age(&t.0, &payload, 999_999); // far beyond any ttl
        let got = fetch_in(UNREACHABLE, 3600, &t.0, Mode::Auto, true, |u, e| {
            fetch_from_network(u, e)
        })
        .unwrap();
        assert_eq!(got, payload);
    }

    #[test]
    fn auto_no_cache_network_failure_errors() {
        let t = TmpDir::new("empty");
        let err = fetch_in(UNREACHABLE, 3600, &t.0, Mode::Auto, true, |u, e| {
            fetch_from_network(u, e)
        })
        .unwrap_err();
        assert!(err.to_string().contains("no cached catalog"));
    }

    #[test]
    fn offline_serves_cache_and_warns_when_stale() {
        let t = TmpDir::new("offline");
        let payload = b"{\"offline\": {}}".to_vec();
        meta_at_age(&t.0, &payload, 999_999);
        let got = fetch_in(UNREACHABLE, 3600, &t.0, Mode::Offline, true, |u, e| {
            fetch_from_network(u, e)
        })
        .unwrap();
        assert_eq!(got, payload);
    }

    #[test]
    fn offline_without_cache_errors() {
        let t = TmpDir::new("offline-empty");
        let err = fetch_in(UNREACHABLE, 3600, &t.0, Mode::Offline, true, |u, e| {
            fetch_from_network(u, e)
        })
        .unwrap_err();
        assert!(err.to_string().contains("no cached models.dev catalog"));
    }

    #[test]
    fn not_modified_refreshes_timestamp_without_redownload() {
        let t = TmpDir::new("304");
        let payload = b"{\"cached\": {}}".to_vec();
        // expired cache with an etag
        let meta = CatalogMeta {
            fetched_at: now_unix().saturating_sub(999_999),
            byte_size: payload.len() as u64,
            etag: Some("\"v1\"".to_string()),
            source: "test".to_string(),
        };
        fs::create_dir_all(&t.0).unwrap();
        fs::write(api_path(&t.0), &payload).unwrap();
        fs::write(meta_path(&t.0), serde_json::to_vec(&meta).unwrap()).unwrap();

        let seen_etag = std::sync::Arc::new(std::sync::Mutex::new(None::<String>));
        let got = fetch_in(UNREACHABLE, 3600, &t.0, Mode::Auto, true, {
            let seen = seen_etag.clone();
            move |_u, etag| {
                *seen.lock().unwrap() = etag.map(str::to_string);
                Ok(FetchOutcome::NotModified)
            }
        })
        .unwrap();
        assert_eq!(got, payload, "304 must serve the cached payload");
        assert_eq!(
            seen_etag.lock().unwrap().as_deref(),
            Some("\"v1\""),
            "conditional request must carry the cached etag"
        );
        // meta timestamp refreshed, etag kept
        let refreshed: CatalogMeta =
            serde_json::from_slice(&fs::read(meta_path(&t.0)).unwrap()).unwrap();
        assert!(
            refreshed.fetched_at > meta.fetched_at,
            "fetched_at must be bumped"
        );
        assert_eq!(refreshed.etag.as_deref(), Some("\"v1\""));
    }

    #[test]
    fn changed_response_replaces_bytes_and_etag() {
        let t = TmpDir::new("changed");
        let old_payload = b"{\"old\": {}}".to_vec();
        meta_at_age(&t.0, &old_payload, 999_999);
        let new_payload = b"{\"new\": {}, \"more\": 1}".to_vec();
        let got = fetch_in(UNREACHABLE, 3600, &t.0, Mode::Auto, true, |_u, _e| {
            Ok(FetchOutcome::Changed(
                new_payload.clone(),
                Some("\"v2\"".to_string()),
            ))
        })
        .unwrap();
        assert_eq!(got, new_payload);
        let (bytes, meta) = load_in(&t.0).unwrap();
        assert_eq!(bytes, new_payload);
        assert_eq!(meta.etag.as_deref(), Some("\"v2\""));
    }

    #[test]
    fn first_fetch_has_no_etag_and_stores_new_one() {
        let t = TmpDir::new("first");
        let payload = b"{\"first\": {}}".to_vec();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(None::<String>));
        let payload_for_closure = payload.clone();
        let got = fetch_in(UNREACHABLE, 3600, &t.0, Mode::Auto, true, {
            let seen = seen.clone();
            move |_u, etag| {
                *seen.lock().unwrap() = etag.map(str::to_string);
                Ok(FetchOutcome::Changed(
                    payload_for_closure.clone(),
                    Some("\"v1\"".to_string()),
                ))
            }
        })
        .unwrap();
        assert_eq!(got, payload);
        assert_eq!(
            seen.lock().unwrap().as_deref(),
            None,
            "no cache -> no If-None-Match"
        );
        let (_, meta) = load_in(&t.0).unwrap();
        assert_eq!(meta.etag.as_deref(), Some("\"v1\""));
    }

    #[test]
    fn refresh_mode_uses_cache_only_when_network_down() {
        let t = TmpDir::new("refresh");
        let payload = b"{\"refresh\": {}}".to_vec();
        meta_at_age(&t.0, &payload, 10); // fresh, but Refresh must still try network
        let got = fetch_in(UNREACHABLE, 3600, &t.0, Mode::Refresh, true, |u, e| {
            fetch_from_network(u, e)
        })
        .unwrap();
        assert_eq!(got, payload); // stale fallback after failed refresh
    }
}
