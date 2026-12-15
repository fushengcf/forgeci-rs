//! Configuration loading with the same defaults / deep-merge semantics as the
//! original Python implementation, so existing `/etc/forgeci/config.json`
//! files keep working unchanged.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::Path;

pub const DEFAULT_API: &str = "https://api.github.com";
pub const TAG_PREFIX: &str = "ci-";
pub const CONTEXT: &str = "forgeci/build";

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct DiscoverConfig {
    pub mode: String,
    pub topics: Vec<String>,
    pub exclude: Vec<String>,
}
impl Default for DiscoverConfig {
    fn default() -> Self {
        Self { mode: "manual".into(), topics: vec![], exclude: vec![] }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct WebConfig {
    pub enabled: bool,
    pub host: String,
    pub port: u16,
    pub token: String,
}
impl Default for WebConfig {
    fn default() -> Self {
        Self { enabled: true, host: "0.0.0.0".into(), port: 8080, token: String::new() }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct Config {
    pub token: String,
    pub api: String,
    pub poll_interval: u64,
    pub max_parallel: usize,
    pub build_timeout: u64,
    pub workdir: String,
    pub keep_builds: usize,
    pub release_keep: usize,
    /// Clear a repo's build cache when it has not been built in this many hours.
    /// 0 disables. logs / state / GitHub releases are kept.
    pub cache_idle_hours: f64,
    pub build_on_start: bool,
    pub discover: DiscoverConfig,
    pub repos: Vec<String>,
    pub web: WebConfig,
}
impl Default for Config {
    fn default() -> Self {
        Self {
            token: String::new(),
            api: DEFAULT_API.into(),
            poll_interval: 60,
            max_parallel: 1,
            build_timeout: 3600,
            workdir: "/var/lib/forgeci".into(),
            keep_builds: 5,
            release_keep: 10,
            cache_idle_hours: 24.0,
            build_on_start: false,
            discover: DiscoverConfig::default(),
            repos: vec![],
            web: WebConfig::default(),
        }
    }
}

impl Config {
    /// Load from a JSON file, deep-merged over DEFAULTS.
    pub fn load(path: &Path) -> Result<Self, String> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| format!("config file not found or unreadable: {}: {}", path.display(), e))?;
        let v: Value = serde_json::from_str(&text)
            .map_err(|e| format!("config parse error: {}", e))?;
        let defaults = serde_json::to_value(Config::default()).unwrap();
        let merged = deep_merge(&defaults, &v);
        serde_json::from_value(merged).map_err(|e| format!("config error: {}", e))
    }

    /// Effective token: config value wins, then FORGECI_TOKEN env.
    pub fn effective_token(&self) -> String {
        if !self.token.is_empty() {
            self.token.clone()
        } else {
            std::env::var("FORGECI_TOKEN").unwrap_or_default()
        }
    }

    /// Flatten extra env vars from workdir/env (KEY=VALUE lines) into a map.
    pub fn load_env_file(workdir: &Path, out: &mut BTreeMap<String, String>) {
        let p = workdir.join("env");
        let Ok(text) = std::fs::read_to_string(&p) else { return };
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') || !line.contains('=') {
                continue;
            }
            let (k, v) = line.split_once('=').unwrap();
            out.entry(k.trim().into()).or_insert_with(|| v.trim().into());
        }
    }
}

/// Recursively merge object `over` into `base` (like the Python helper).
pub fn deep_merge(base: &Value, over: &Value) -> Value {
    match (base, over) {
        (Value::Object(b), Value::Object(o)) => {
            let mut out = b.clone();
            for (k, v) in o {
                out.insert(k.clone(), match out.get(k) {
                    Some(bv) => deep_merge(bv, v),
                    None => v.clone(),
                });
            }
            Value::Object(out)
        }
        (_, o) => o.clone(),
    }
}
