use anyhow::Context;
use chrono::{DateTime, NaiveDate, Utc};
use serde::Deserialize;
use serde_json::{json, Value};
use std::fs;
use std::io::Read;
use std::path::Path;

/// MarginLab's public status feed: a daily verdict per coding agent on a fixed
/// set of SWE-Bench Pro tasks. Free for open-source use with attribution under
/// https://marginlab.ai/license/.
pub const MARGINLAB_STATUS_URL: &str = "https://marginlab.ai/status.json";
/// The credit MarginLab's license asks for, shown next to the data.
pub const MARGINLAB_ATTRIBUTION: &str = "Source: MarginLab (marginlab.ai)";
pub const MARGINLAB_SITE_URL: &str = "https://marginlab.ai";
pub const MARGINLAB_LICENSE_URL: &str = "https://marginlab.ai/license/";

/// The feed version this parser understands. MarginLab bumps `feed_version`
/// before changing what a field means.
const SUPPORTED_FEED_VERSION: u64 = 1;
const MAX_MARGINLAB_RESPONSE_BYTES: usize = 512 * 1024;
/// The feed updates once a day and its terms ask clients to request it at most
/// once an hour, so a cached response younger than this is reused as is.
const CACHE_REUSE_SECONDS: i64 = 60 * 60;
/// MarginLab runs each tracker daily. A verdict whose latest run is older than
/// this is reported as unknown instead of being trusted.
const MAX_RUN_AGE_DAYS: i64 = 3;
/// Confidence attached to a MarginLab `normal` or `drop_detected` verdict.
const MARGINLAB_CONFIDENCE: f64 = 0.75;
/// Marks a cache file written by Agent Airlift. Any other file (a demo fixture,
/// an exported provider-health.json) is never read as MarginLab data.
const CACHE_KIND: &str = "agent-airlift/marginlab-status-cache";

pub struct MarginlabConfig<'a> {
    /// Evaluated provider name from --source.
    pub provider: &'a str,
    /// MarginLab status feed URL, normally MARGINLAB_STATUS_URL.
    pub feed_url: &'a str,
}

pub fn load_provider_health(
    health_source: &str,
    file_path: Option<&Path>,
) -> anyhow::Result<Value> {
    match health_source {
        "file" => load_from_file(file_path),
        "none" => Ok(stub_health("none", "mock")),
        _ => Err(anyhow::anyhow!(
            "Unsupported provider health source: {}",
            health_source
        )),
    }
}

/// Called when --provider-health marginlab is used.
/// Returns (normalized_health, raw_feed_json_if_fetched, warnings).
///
/// `cache_file`, when given, holds the last feed response. It is reused without
/// a request for an hour after each fetch and used if a fetch fails. Files that
/// Agent Airlift did not write as a MarginLab cache are ignored, never read as
/// MarginLab data, and never overwritten.
pub fn load_provider_health_marginlab(
    cfg: &MarginlabConfig<'_>,
    cache_file: Option<&Path>,
) -> (Value, Option<String>, Vec<String>) {
    load_marginlab_with(cfg, cache_file, Utc::now(), fetch_marginlab_feed)
}

pub fn should_write_raw_marginlab() -> bool {
    std::env::var("AIRLIFT_WRITE_RAW_MARGINLAB").as_deref() == Ok("1")
}

/// MarginLab's tracker id for an evaluated provider, if MarginLab tracks it.
pub fn marginlab_tracker_id(provider: &str) -> Option<&'static str> {
    match provider {
        "claude-code" => Some("claude-code"),
        "codex" => Some("codex"),
        _ => None,
    }
}

/// The User-Agent sent to MarginLab, whose terms ask clients to identify themselves.
pub fn marginlab_user_agent() -> String {
    format!(
        "agent-airlift/{} (+https://github.com/AgentAirlift/AgentAirlift)",
        env!("CARGO_PKG_VERSION")
    )
}

// ── feed schema (feed_version 1) ──────────────────────────────────────────────

#[derive(Debug, Deserialize)]
struct StatusFeed {
    feed_version: u64,
    #[serde(default)]
    source: Option<String>,
    #[serde(default)]
    attribution: Option<String>,
    #[serde(default)]
    license: Option<String>,
    #[serde(default)]
    published_at: Option<String>,
    trackers: Vec<FeedTracker>,
}

#[derive(Debug, Deserialize)]
struct FeedTracker {
    id: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    model: Option<String>,
    status: String,
    date: String,
    #[serde(default)]
    baseline_pass_rate: Option<f64>,
    #[serde(default)]
    daily: Option<FeedWindow>,
    #[serde(default)]
    url: Option<String>,
}

#[derive(Debug, Deserialize)]
struct FeedWindow {
    pass_rate: f64,
    passed: u64,
    graded: u64,
}

struct CachedFeed {
    fetched_at: DateTime<Utc>,
    feed: StatusFeed,
}

// ── private helpers ───────────────────────────────────────────────────────────

fn load_marginlab_with<F>(
    cfg: &MarginlabConfig<'_>,
    cache_file: Option<&Path>,
    now: DateTime<Utc>,
    fetch: F,
) -> (Value, Option<String>, Vec<String>)
where
    F: Fn(&str) -> anyhow::Result<String>,
{
    let mut warnings = Vec::new();

    // Only a missing file or a cache Agent Airlift wrote may be (over)written.
    let mut cache_writable = cache_file.is_some();
    let cached = match cache_file {
        Some(path) => match read_feed_cache(path) {
            Ok(cached) => cached,
            Err(e) => {
                cache_writable = false;
                warnings.push(format!(
                    "Ignoring provider-health cache {}: {}",
                    path.display(),
                    e
                ));
                None
            }
        },
        None => None,
    };

    if let Some(cache) = &cached {
        let age = now.signed_duration_since(cache.fetched_at).num_seconds();
        if (0..CACHE_REUSE_SECONDS).contains(&age) {
            let health = normalize_marginlab_feed(
                &cache.feed,
                cfg.provider,
                cfg.feed_url,
                now,
                cache.fetched_at,
                true,
            );
            return (health, None, warnings);
        }
    }

    let fetched = fetch(cfg.feed_url).and_then(|body| {
        let raw: Value =
            serde_json::from_str(&body).context("MarginLab status feed is not valid JSON")?;
        let feed = parse_status_feed(&raw)?;
        Ok((body, raw, feed))
    });

    match fetched {
        Ok((body, raw, feed)) => {
            if let Some(path) = cache_file.filter(|_| cache_writable) {
                if let Err(e) = write_feed_cache(path, cfg.feed_url, now, &raw) {
                    warnings.push(format!(
                        "Could not write provider-health cache {}: {}",
                        path.display(),
                        e
                    ));
                }
            }
            let health =
                normalize_marginlab_feed(&feed, cfg.provider, cfg.feed_url, now, now, false);
            (health, Some(body), warnings)
        }
        Err(e) => {
            warnings.push(format!("MarginLab status feed unavailable: {:#}", e));
            if let Some(cache) = cached {
                warnings.push(format!(
                    "Using the MarginLab status cached at {}.",
                    cache.fetched_at.to_rfc3339()
                ));
                let health = normalize_marginlab_feed(
                    &cache.feed,
                    cfg.provider,
                    cfg.feed_url,
                    now,
                    cache.fetched_at,
                    true,
                );
                return (health, None, warnings);
            }
            warnings.push("Provider health status set to unknown.".into());
            let health = unknown_health(
                cfg.provider,
                "marginlab",
                "MarginLab's status feed could not be reached and no cached response was available.",
                now,
            );
            (health, None, warnings)
        }
    }
}

fn parse_status_feed(raw: &Value) -> anyhow::Result<StatusFeed> {
    let feed: StatusFeed = serde_json::from_value(raw.clone())
        .context("MarginLab status feed has an unexpected shape")?;
    if feed.feed_version != SUPPORTED_FEED_VERSION {
        anyhow::bail!(
            "MarginLab status feed version {} is not supported (expected {})",
            feed.feed_version,
            SUPPORTED_FEED_VERSION
        );
    }
    Ok(feed)
}

fn normalize_marginlab_feed(
    feed: &StatusFeed,
    provider: &str,
    feed_url: &str,
    now: DateTime<Utc>,
    fetched_at: DateTime<Utc>,
    from_cache: bool,
) -> Value {
    let source = if from_cache {
        "cached-marginlab"
    } else {
        "marginlab"
    };
    let Some(tracker_id) = marginlab_tracker_id(provider) else {
        let reason = format!("MarginLab does not track provider '{}'.", provider);
        return unknown_health(provider, source, &reason, now);
    };
    let Some(tracker) = feed.trackers.iter().find(|t| t.id == tracker_id) else {
        let reason = format!("MarginLab's status feed has no '{}' tracker.", tracker_id);
        return unknown_health(provider, source, &reason, now);
    };

    let name = tracker.name.as_deref().unwrap_or(tracker_id);
    let agent = match tracker.model.as_deref() {
        Some(model) => format!("{} ({})", name, model),
        None => name.to_string(),
    };
    let run_age_days = NaiveDate::parse_from_str(&tracker.date, "%Y-%m-%d")
        .ok()
        .map(|date| (now.date_naive() - date).num_days());

    let (status, confidence, reason, stale) = match run_age_days {
        None => (
            "unknown",
            0.0,
            format!(
                "MarginLab's {} entry has an unreadable run date '{}'.",
                name, tracker.date
            ),
            false,
        ),
        Some(age) if age > MAX_RUN_AGE_DAYS => (
            "unknown",
            0.0,
            format!(
                "MarginLab's latest {} run is from {}, more than {} days ago, so its verdict is treated as stale.",
                name, tracker.date, MAX_RUN_AGE_DAYS
            ),
            true,
        ),
        Some(_) => match tracker.status.as_str() {
            "normal" => (
                "nominal",
                MARGINLAB_CONFIDENCE,
                format!(
                    "MarginLab reports Normal for {}: no statistically significant drop as of its {} run.",
                    agent, tracker.date
                ),
                false,
            ),
            "drop_detected" => (
                "degraded",
                MARGINLAB_CONFIDENCE,
                format!(
                    "MarginLab reports Drop detected for {}: a statistically significant drop as of its {} run.",
                    agent, tracker.date
                ),
                false,
            ),
            "collecting_baseline" => (
                "unknown",
                0.0,
                format!(
                    "MarginLab is collecting a new baseline for {}, so drop detection is paused.",
                    agent
                ),
                false,
            ),
            other => (
                "unknown",
                0.0,
                format!(
                    "MarginLab reported an unrecognized status '{}' for {}.",
                    other, agent
                ),
                false,
            ),
        },
    };

    let source_url = tracker
        .url
        .clone()
        .unwrap_or_else(|| format!("{}/trackers/{}/", MARGINLAB_SITE_URL, tracker_id));

    json!({
        "provider": provider,
        "status": status,
        "confidence": confidence,
        "reason": reason,
        "source": source,
        "source_url": source_url,
        "observed_at": now.to_rfc3339(),
        "attribution": feed.attribution.as_deref().unwrap_or(MARGINLAB_ATTRIBUTION),
        "attribution_url": feed.source.as_deref().unwrap_or(MARGINLAB_SITE_URL),
        "license": feed.license.as_deref().unwrap_or(MARGINLAB_LICENSE_URL),
        "marginlab": {
            "tracker": tracker_id,
            "status": tracker.status,
            "model": tracker.model,
            "run_date": tracker.date,
            "stale": stale,
            "daily_pass_rate": tracker.daily.as_ref().map(|d| d.pass_rate),
            "daily_passed": tracker.daily.as_ref().map(|d| d.passed),
            "daily_graded": tracker.daily.as_ref().map(|d| d.graded),
            "baseline_pass_rate": tracker.baseline_pass_rate,
            "feed_url": feed_url,
            "fetched_at": fetched_at.to_rfc3339(),
            "published_at": feed.published_at,
        },
    })
}

fn read_feed_cache(path: &Path) -> anyhow::Result<Option<CachedFeed>> {
    if !path.exists() {
        return Ok(None);
    }
    let content =
        fs::read_to_string(path).with_context(|| format!("could not read {}", path.display()))?;
    let value: Value = serde_json::from_str(&content).context("not valid JSON")?;
    if value.get("cache").and_then(Value::as_str) != Some(CACHE_KIND) {
        anyhow::bail!(
            "not a MarginLab status cache written by Agent Airlift; fixtures and other \
             health files are never used as a MarginLab fallback"
        );
    }
    let fetched_at = value
        .get("fetched_at")
        .and_then(Value::as_str)
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|d| d.with_timezone(&Utc))
        .ok_or_else(|| anyhow::anyhow!("cache has no valid fetched_at time"))?;
    let raw = value
        .get("feed")
        .ok_or_else(|| anyhow::anyhow!("cache has no feed"))?;
    Ok(Some(CachedFeed {
        fetched_at,
        feed: parse_status_feed(raw)?,
    }))
}

fn write_feed_cache(
    path: &Path,
    feed_url: &str,
    fetched_at: DateTime<Utc>,
    feed: &Value,
) -> anyhow::Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    let entry = json!({
        "cache": CACHE_KIND,
        "feed_url": feed_url,
        "fetched_at": fetched_at.to_rfc3339(),
        "feed": feed,
    });
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, serde_json::to_string_pretty(&entry)?)?;
    fs::rename(&tmp, path)?;
    Ok(())
}

fn load_from_file(file_path: Option<&Path>) -> anyhow::Result<Value> {
    let path = file_path
        .ok_or_else(|| anyhow::anyhow!("Provider health file path required for 'file' source"))?;
    let content = fs::read_to_string(path)
        .with_context(|| format!("Failed to read provider health file: {}", path.display()))?;
    serde_json::from_str(&content)
        .with_context(|| format!("Invalid JSON in provider health file: {}", path.display()))
}

fn stub_health(provider: &str, source: &str) -> Value {
    json!({
        "provider": provider,
        "status": "unknown",
        "confidence": 0.0,
        "reason": "No provider health information available.",
        "source": source,
        "source_url": null,
        "observed_at": chrono::Utc::now().to_rfc3339(),
    })
}

fn unknown_health(provider: &str, source: &str, reason: &str, now: DateTime<Utc>) -> Value {
    json!({
        "provider": provider,
        "status": "unknown",
        "confidence": 0.0,
        "reason": reason,
        "source": source,
        "source_url": null,
        "observed_at": now.to_rfc3339(),
    })
}

fn fetch_marginlab_feed(feed_url: &str) -> anyhow::Result<String> {
    let client = reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(30))
        .user_agent(marginlab_user_agent())
        .build()?;

    let resp = client
        .get(feed_url)
        .header(reqwest::header::ACCEPT, "application/json")
        .send()
        .context("MarginLab status feed request failed")?;
    let status = resp.status();
    let mut limited = resp.take((MAX_MARGINLAB_RESPONSE_BYTES + 1) as u64);
    let mut text = String::new();
    limited
        .read_to_string(&mut text)
        .context("Failed to read MarginLab status feed response")?;
    if text.len() > MAX_MARGINLAB_RESPONSE_BYTES {
        anyhow::bail!(
            "MarginLab status feed response is larger than {} bytes",
            MAX_MARGINLAB_RESPONSE_BYTES
        );
    }
    if !status.is_success() {
        let snippet: String = text.chars().take(200).collect();
        anyhow::bail!("MarginLab status feed returned {}: {}", status, snippet);
    }
    Ok(text)
}

// ── tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use tempfile::TempDir;

    const FEED_URL: &str = "https://marginlab.ai/status.json";

    fn at(timestamp: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(timestamp)
            .unwrap()
            .with_timezone(&Utc)
    }

    fn now() -> DateTime<Utc> {
        at("2026-12-03T12:00:00Z")
    }

    /// A made-up feed in MarginLab's feed_version 1 shape. Not real MarginLab data.
    fn feed_json(claude_status: &str, claude_date: &str) -> String {
        json!({
            "feed_version": 1,
            "publisher": "MarginLab",
            "source": "https://marginlab.ai",
            "attribution": "Source: MarginLab (marginlab.ai)",
            "license": "https://marginlab.ai/license/",
            "terms": "Test data.",
            "benchmark": "Test data.",
            "published_at": "2026-12-03T11:00:00Z",
            "trackers": [
                {
                    "id": "claude-code",
                    "name": "Claude Code",
                    "model": "Example Model (high)",
                    "status": claude_status,
                    "status_label": "Example",
                    "date": claude_date,
                    "baseline_pass_rate": 0.5,
                    "daily": { "pass_rate": 0.52, "passed": 26, "graded": 50 },
                    "weekly": { "pass_rate": 0.5, "passed": 175, "graded": 350 },
                    "monthly": { "pass_rate": 0.5, "passed": 750, "graded": 1500 },
                    "cli_versions": ["0.0.0"],
                    "avg_runtime_seconds": 100.0,
                    "url": "https://marginlab.ai/trackers/claude-code/"
                },
                {
                    "id": "codex",
                    "name": "Codex",
                    "model": "Other Model (high)",
                    "status": "drop_detected",
                    "status_label": "Example",
                    "date": "2026-12-03",
                    "baseline_pass_rate": 0.6,
                    "daily": { "pass_rate": 0.44, "passed": 22, "graded": 50 },
                    "weekly": { "pass_rate": 0.5, "passed": 175, "graded": 350 },
                    "monthly": { "pass_rate": 0.55, "passed": 825, "graded": 1500 },
                    "cli_versions": ["0.0.0"],
                    "avg_runtime_seconds": 100.0,
                    "url": "https://marginlab.ai/trackers/codex/"
                }
            ]
        })
        .to_string()
    }

    fn cfg(provider: &str) -> MarginlabConfig<'_> {
        MarginlabConfig {
            provider,
            feed_url: FEED_URL,
        }
    }

    fn load_with_feed(provider: &str, body: String) -> (Value, Option<String>, Vec<String>) {
        load_marginlab_with(&cfg(provider), None, now(), |_url: &str| Ok(body.clone()))
    }

    fn write_cache(path: &Path, fetched_at: &str, body: &str) {
        let raw: Value = serde_json::from_str(body).unwrap();
        write_feed_cache(path, FEED_URL, at(fetched_at), &raw).unwrap();
    }

    fn offline(_url: &str) -> anyhow::Result<String> {
        Err(anyhow::anyhow!("connection refused"))
    }

    #[test]
    fn test_provider_health_file_loading() {
        let path = Path::new("examples/provider-health/degraded.fixture.json");
        let health = load_provider_health("file", Some(path)).unwrap();
        assert_eq!(health["provider"].as_str(), Some("claude-code"));
        assert_eq!(health["status"].as_str(), Some("degraded"));
        assert_eq!(health["source"].as_str(), Some("fixture"));
        assert!(health["reason"]
            .as_str()
            .unwrap()
            .contains("Not a MarginLab measurement"));
    }

    #[test]
    fn test_provider_health_none_source() {
        let h = load_provider_health("none", None).unwrap();
        assert_eq!(h["status"].as_str(), Some("unknown"));
        assert_eq!(h["source"].as_str(), Some("mock"));
    }

    #[test]
    fn test_provider_health_invalid_source() {
        let result = load_provider_health("invalid", None);
        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("Unsupported provider health source"));
    }

    #[test]
    fn feed_normal_maps_to_nominal_with_attribution() {
        let (h, raw, warnings) = load_with_feed("claude-code", feed_json("normal", "2026-12-03"));

        assert_eq!(h["provider"], "claude-code");
        assert_eq!(h["status"], "nominal");
        assert_eq!(h["confidence"], 0.75);
        assert_eq!(h["source"], "marginlab");
        assert_eq!(
            h["source_url"],
            "https://marginlab.ai/trackers/claude-code/"
        );
        assert_eq!(h["attribution"], "Source: MarginLab (marginlab.ai)");
        assert_eq!(h["attribution_url"], "https://marginlab.ai");
        assert_eq!(h["license"], "https://marginlab.ai/license/");
        assert_eq!(h["marginlab"]["status"], "normal");
        assert_eq!(h["marginlab"]["run_date"], "2026-12-03");
        assert_eq!(h["marginlab"]["daily_pass_rate"], 0.52);
        assert_eq!(h["marginlab"]["baseline_pass_rate"], 0.5);
        assert_eq!(h["marginlab"]["stale"], false);
        assert!(h["reason"]
            .as_str()
            .unwrap()
            .contains("MarginLab reports Normal"));
        assert!(
            raw.is_some(),
            "the raw feed is returned for optional persistence"
        );
        assert!(warnings.is_empty(), "warnings: {warnings:?}");
    }

    #[test]
    fn feed_drop_detected_maps_to_degraded() {
        let (h, _, _) = load_with_feed("claude-code", feed_json("drop_detected", "2026-12-02"));
        assert_eq!(h["status"], "degraded");
        assert_eq!(h["confidence"], 0.75);
        assert!(h["reason"].as_str().unwrap().contains("Drop detected"));
    }

    #[test]
    fn feed_collecting_baseline_maps_to_unknown() {
        let (h, _, _) = load_with_feed(
            "claude-code",
            feed_json("collecting_baseline", "2026-12-03"),
        );
        assert_eq!(h["status"], "unknown");
        assert_eq!(h["confidence"], 0.0);
        assert!(h["reason"].as_str().unwrap().contains("paused"));
        assert_eq!(h["attribution"], "Source: MarginLab (marginlab.ai)");
    }

    #[test]
    fn feed_unrecognized_status_maps_to_unknown() {
        let (h, _, _) = load_with_feed("claude-code", feed_json("rebooting", "2026-12-03"));
        assert_eq!(h["status"], "unknown");
        assert!(h["reason"]
            .as_str()
            .unwrap()
            .contains("unrecognized status"));
    }

    #[test]
    fn codex_reads_the_codex_tracker() {
        let (h, _, _) = load_with_feed("codex", feed_json("normal", "2026-12-03"));
        assert_eq!(h["provider"], "codex");
        assert_eq!(h["status"], "degraded");
        assert_eq!(h["source_url"], "https://marginlab.ai/trackers/codex/");
        assert_eq!(h["marginlab"]["daily_pass_rate"], 0.44);
    }

    #[test]
    fn stale_run_is_reported_unknown() {
        let (h, _, _) = load_with_feed("claude-code", feed_json("drop_detected", "2026-11-28"));
        assert_eq!(h["status"], "unknown");
        assert_eq!(h["confidence"], 0.0);
        assert_eq!(h["marginlab"]["stale"], true);
        assert!(h["reason"].as_str().unwrap().contains("stale"));
    }

    #[test]
    fn unsupported_feed_version_is_rejected() {
        let mut feed: Value = serde_json::from_str(&feed_json("normal", "2026-12-03")).unwrap();
        feed["feed_version"] = json!(2);
        let (h, raw, warnings) = load_with_feed("claude-code", feed.to_string());
        assert_eq!(h["status"], "unknown");
        assert!(raw.is_none());
        assert!(warnings
            .iter()
            .any(|w| w.contains("version 2 is not supported")));
    }

    #[test]
    fn invalid_json_without_cache_is_unknown() {
        let (h, raw, warnings) = load_with_feed("claude-code", "<html>tracker page</html>".into());
        assert_eq!(h["status"], "unknown");
        assert_eq!(h["source"], "marginlab");
        assert!(raw.is_none());
        assert!(warnings.iter().any(|w| w.contains("not valid JSON")));
    }

    #[test]
    fn provider_without_a_marginlab_tracker_is_unknown() {
        assert_eq!(marginlab_tracker_id("kiro"), None);
        let (h, _, _) = load_with_feed("kiro", feed_json("normal", "2026-12-03"));
        assert_eq!(h["status"], "unknown");
        assert!(h["reason"].as_str().unwrap().contains("does not track"));
    }

    #[test]
    fn successful_fetch_writes_cache() {
        let dir = TempDir::new().unwrap();
        let cache = dir.path().join("cache/marginlab-status.json");
        let body = feed_json("normal", "2026-12-03");

        let (h, _, warnings) =
            load_marginlab_with(&cfg("claude-code"), Some(&cache), now(), |_url: &str| {
                Ok(body.clone())
            });

        assert_eq!(h["source"], "marginlab");
        assert!(warnings.is_empty(), "warnings: {warnings:?}");
        let written: Value = serde_json::from_str(&fs::read_to_string(&cache).unwrap()).unwrap();
        assert_eq!(written["cache"], CACHE_KIND);
        assert_eq!(written["fetched_at"], now().to_rfc3339());
        assert_eq!(written["feed"]["feed_version"], 1);
    }

    #[test]
    fn fresh_cache_is_reused_without_a_request() {
        let dir = TempDir::new().unwrap();
        let cache = dir.path().join("marginlab-status.json");
        write_cache(
            &cache,
            "2026-12-03T11:30:00Z",
            &feed_json("normal", "2026-12-03"),
        );
        let calls = Cell::new(0);

        let (h, raw, _) =
            load_marginlab_with(&cfg("claude-code"), Some(&cache), now(), |_url: &str| {
                calls.set(calls.get() + 1);
                Ok(feed_json("drop_detected", "2026-12-03"))
            });

        assert_eq!(
            calls.get(),
            0,
            "a cache younger than an hour must not refetch"
        );
        assert!(raw.is_none());
        assert_eq!(h["status"], "nominal");
        assert_eq!(h["source"], "cached-marginlab");
        assert_eq!(h["marginlab"]["fetched_at"], "2026-12-03T11:30:00+00:00");
    }

    #[test]
    fn hour_old_cache_is_refreshed() {
        let dir = TempDir::new().unwrap();
        let cache = dir.path().join("marginlab-status.json");
        write_cache(
            &cache,
            "2026-12-03T10:00:00Z",
            &feed_json("normal", "2026-12-03"),
        );
        let calls = Cell::new(0);

        let (h, _, _) =
            load_marginlab_with(&cfg("claude-code"), Some(&cache), now(), |_url: &str| {
                calls.set(calls.get() + 1);
                Ok(feed_json("drop_detected", "2026-12-03"))
            });

        assert_eq!(calls.get(), 1);
        assert_eq!(h["status"], "degraded");
        assert_eq!(h["source"], "marginlab");
        let written: Value = serde_json::from_str(&fs::read_to_string(&cache).unwrap()).unwrap();
        assert_eq!(written["fetched_at"], now().to_rfc3339());
    }

    #[test]
    fn fetch_failure_uses_cached_feed() {
        let dir = TempDir::new().unwrap();
        let cache = dir.path().join("marginlab-status.json");
        write_cache(
            &cache,
            "2026-12-03T06:00:00Z",
            &feed_json("drop_detected", "2026-12-03"),
        );

        let (h, raw, warnings) =
            load_marginlab_with(&cfg("claude-code"), Some(&cache), now(), offline);

        assert!(raw.is_none());
        assert_eq!(h["status"], "degraded");
        assert_eq!(h["source"], "cached-marginlab");
        assert_eq!(h["attribution"], "Source: MarginLab (marginlab.ai)");
        assert!(warnings
            .iter()
            .any(|w| w.contains("status feed unavailable")));
        assert!(warnings.iter().any(|w| w.contains("cached at")));
    }

    #[test]
    fn fetch_failure_with_stale_cached_run_is_unknown() {
        let dir = TempDir::new().unwrap();
        let cache = dir.path().join("marginlab-status.json");
        write_cache(
            &cache,
            "2026-11-29T06:00:00Z",
            &feed_json("drop_detected", "2026-11-29"),
        );

        let (h, _, _) = load_marginlab_with(&cfg("claude-code"), Some(&cache), now(), offline);

        assert_eq!(h["status"], "unknown");
        assert_eq!(h["source"], "cached-marginlab");
        assert_eq!(h["marginlab"]["stale"], true);
    }

    #[test]
    fn fixture_is_never_used_as_a_marginlab_fallback() {
        let fixture = Path::new("examples/provider-health/degraded.fixture.json");
        let before = fs::read_to_string(fixture).unwrap();

        let (h, _, warnings) =
            load_marginlab_with(&cfg("claude-code"), Some(fixture), now(), offline);

        assert_eq!(h["status"], "unknown");
        assert_eq!(h["source"], "marginlab");
        assert!(warnings
            .iter()
            .any(|w| w.contains("never used as a MarginLab fallback")));
        assert_eq!(fs::read_to_string(fixture).unwrap(), before);
    }

    #[test]
    fn health_file_given_as_cache_is_not_overwritten() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("provider-health.json");
        let original = json!({
            "provider": "claude-code",
            "status": "degraded",
            "confidence": 0.74,
            "reason": "Some other tool's health file.",
            "source": "fixture",
        })
        .to_string();
        fs::write(&path, &original).unwrap();
        let body = feed_json("normal", "2026-12-03");

        let (h, _, warnings) =
            load_marginlab_with(&cfg("claude-code"), Some(&path), now(), |_url: &str| {
                Ok(body.clone())
            });

        assert_eq!(h["status"], "nominal");
        assert!(warnings
            .iter()
            .any(|w| w.contains("Ignoring provider-health cache")));
        assert_eq!(fs::read_to_string(&path).unwrap(), original);
    }

    #[test]
    fn test_marginlab_fetch_failure_without_cache_returns_unknown() {
        let cfg = MarginlabConfig {
            provider: "claude-code",
            feed_url: "not-a-valid-url",
        };
        let (health, raw, warnings) = load_provider_health_marginlab(&cfg, None);

        assert!(raw.is_none());
        assert_eq!(health["status"].as_str(), Some("unknown"));
        assert_eq!(health["source"].as_str(), Some("marginlab"));
        assert!(warnings.iter().any(|w| w.contains("unknown")));
    }

    #[test]
    fn user_agent_identifies_agent_airlift() {
        let ua = marginlab_user_agent();
        assert!(ua.starts_with("agent-airlift/"));
        assert!(ua.contains("+https://github.com/AgentAirlift/AgentAirlift"));
    }

    #[test]
    fn raw_marginlab_feed_is_not_persisted_by_default() {
        std::env::remove_var("AIRLIFT_WRITE_RAW_MARGINLAB");
        assert!(!should_write_raw_marginlab());

        std::env::set_var("AIRLIFT_WRITE_RAW_MARGINLAB", "1");
        assert!(should_write_raw_marginlab());
        std::env::remove_var("AIRLIFT_WRITE_RAW_MARGINLAB");
    }
}
