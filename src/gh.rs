//! GitHub REST client. Uses reqwest::blocking to keep the scheduler threads
//! simple; mirrors the Python GH class (rate-limit backoff, retries, asset
//! upload/download with manual redirect handling).

use crate::{BuildError, USER_AGENT};
use reqwest::blocking::{Client, RequestBuilder};
use reqwest::header::{HeaderMap, HeaderValue, AUTHORIZATION, CONTENT_TYPE};
use serde_json::Value;
use std::path::Path;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;
use std::time::Duration;

#[derive(Clone)]
pub struct GH {
    client: Client,
    token: String,
    api: String,
    rate_remaining: Arc<AtomicI64>,
}

impl GH {
    pub fn new(token: &str, api: &str) -> Self {
        let client = Client::builder()
            .timeout(Duration::from_secs(120))
            .redirect(reqwest::redirect::Policy::limited(10))
            .user_agent(USER_AGENT)
            .build()
            .unwrap_or_else(|_| Client::new());
        Self {
            client,
            token: token.into(),
            api: api.trim_end_matches('/').into(),
            rate_remaining: Arc::new(AtomicI64::new(-1)),
        }
    }

    pub fn rate_remaining(&self) -> Option<i64> {
        let v = self.rate_remaining.load(Ordering::Relaxed);
        if v < 0 { None } else { Some(v) }
    }

    fn url(&self, path: &str) -> String {
        if path.starts_with("http") { path.into() } else { format!("{}{}", self.api, path) }
    }

    fn headers(&self, json_ct: bool) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert("User-Agent", HeaderValue::from_static(USER_AGENT));
        h.insert("Accept", HeaderValue::from_static("application/vnd.github+json"));
        h.insert("X-GitHub-Api-Version", HeaderValue::from_static("2022-11-28"));
        if let Ok(v) = HeaderValue::from_str(&format!("Bearer {}", self.token)) {
            h.insert(AUTHORIZATION, v);
        }
        if json_ct {
            h.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        }
        h
    }

    fn rate(&self, h: &HeaderMap) {
        if let Some(v) = h.get("x-ratelimit-remaining").and_then(|x| x.to_str().ok()) {
            if let Ok(n) = v.parse::<i64>() { self.rate_remaining.store(n, Ordering::Relaxed); }
        }
    }

    /// Returns (parsed JSON, status). Retries transient errors; raises BuildError
    /// after `retries` attempts. Non-2xx JSON responses are returned as-is so
    /// callers can inspect status codes (404/409/403 ...).
    pub fn request(
        &self,
        method: &str,
        path: &str,
        data: Option<&[u8]>,
        json_ct: bool,
        timeout: u64,
        retries: usize,
    ) -> Result<(Option<Value>, u16), BuildError> {
        let url = self.url(path);
        let mut last = String::new();
        for attempt in 0..retries {
            let mut req: RequestBuilder = match method {
                "GET" => self.client.get(&url),
                "POST" => self.client.post(&url),
                "DELETE" => self.client.delete(&url),
                "PATCH" => self.client.patch(&url),
                _ => self.client.request(method.parse().unwrap_or(reqwest::Method::GET), &url),
            };
            req = req.headers(self.headers(json_ct)).timeout(Duration::from_secs(timeout));
            if let Some(d) = data { req = req.body(d.to_vec()); }
            match req.send() {
                Ok(resp) => {
                    let st = resp.status().as_u16();
                    self.rate(resp.headers());
                    let rem = resp.headers().get("x-ratelimit-remaining")
                        .and_then(|x| x.to_str().ok()).unwrap_or("").to_string();
                    let reset = resp.headers().get("x-ratelimit-reset")
                        .and_then(|x| x.to_str().ok()).and_then(|x| x.parse::<f64>().ok())
                        .unwrap_or(0.0);
                    let body = resp.bytes().unwrap_or_default();
                    if (st == 403 || st == 429) && rem == "0" {
                        let wait = ((reset - crate::util::now() + 2.0) as i64)
                            .clamp(5, 1800).max(5) as u64;
                        tracing::warn!("GitHub rate limit hit; sleeping {}s", wait);
                        std::thread::sleep(Duration::from_secs(wait));
                        last = format!("HTTP {}", st);
                        continue;
                    }
                    if st >= 500 || st == 429 {
                        last = format!("HTTP {}", st);
                        std::thread::sleep(Duration::from_secs((2 * (attempt + 1) as u64).min(10)));
                        continue;
                    }
                    let parsed = if body.is_empty() { None }
                        else { serde_json::from_slice(&body).ok() };
                    return Ok((parsed, st));
                }
                Err(e) => {
                    last = e.to_string();
                    std::thread::sleep(Duration::from_secs((2 * (attempt + 1) as u64).min(10)));
                }
            }
        }
        Err(BuildError::new(format!(
            "GitHub request failed after {} tries: {} {}: {}", retries, method, url, last)))
    }

    pub fn get(&self, path: &str) -> Result<(Option<Value>, u16), BuildError> {
        self.request("GET", path, None, false, 60, 3)
    }

    pub fn post_json(&self, path: &str, payload: &Value) -> Result<(Option<Value>, u16), BuildError> {
        let data = serde_json::to_vec(payload).unwrap_or_default();
        self.request("POST", path, Some(&data), true, 60, 3)
    }

    pub fn patch_json(&self, path: &str, payload: &Value) -> Result<(Option<Value>, u16), BuildError> {
        let data = serde_json::to_vec(payload).unwrap_or_default();
        self.request("PATCH", path, Some(&data), true, 60, 3)
    }

    pub fn delete(&self, path: &str) -> Result<(Option<Value>, u16), BuildError> {
        self.request("DELETE", path, None, false, 60, 3)
    }

    pub fn list_repos(&self) -> Result<Vec<Value>, BuildError> {
        let mut out = Vec::new();
        let mut page = 1;
        loop {
            let (data, st) = self.get(&format!(
                "/user/repos?affiliation=owner&visibility=all&sort=pushed&per_page=100&page={}", page))?;
            if st != 200 { return Err(BuildError::new(format!("listing repos failed (HTTP {})", st))); }
            let arr = data.and_then(|v| v.as_array().cloned()).unwrap_or_default();
            let n = arr.len();
            out.extend(arr);
            if n < 100 { break; }
            page += 1;
        }
        Ok(out)
    }

    /// Upload a release asset via the upload_url (which contains a `{?name}`
    /// template). Returns the created asset JSON.
    pub fn upload_asset(
        &self,
        upload_url: &str,
        name: &str,
        filepath: &Path,
    ) -> Result<Value, BuildError> {
        let base = upload_url.split('{').next().unwrap_or(upload_url);
        let url = format!("{}?name={}", base, urlencoding::encode(name));
        let data = std::fs::read(filepath)
            .map_err(|e| BuildError::new(format!("read asset {}: {}", name, e)))?;
        let mut last = String::new();
        for attempt in 0..3 {
            let mut h = self.headers(false);
            h.insert(CONTENT_TYPE, HeaderValue::from_static("application/octet-stream"));
            match self.client.post(&url).headers(h).body(data.clone()).send() {
                Ok(resp) => {
                    let st = resp.status();
                    let body = resp.bytes().unwrap_or_default();
                    if st.is_success() {
                        if body.is_empty() { return Ok(Value::Null); }
                        return serde_json::from_slice(&body)
                            .map_err(|e| BuildError::new(format!("asset upload parse: {}", e)));
                    }
                    let detail = String::from_utf8_lossy(&body).chars().take(300).collect::<String>();
                    return Err(BuildError::new(format!("asset upload failed ({}): {}: {}", st.as_u16(), name, detail)));
                }
                Err(e) => {
                    last = e.to_string();
                    tracing::warn!("asset upload retry {}/3 for {}: {}", attempt + 1, name, e);
                    std::thread::sleep(Duration::from_secs(3 * (attempt + 1) as u64));
                }
            }
        }
        Err(BuildError::new(format!("asset upload failed after 3 tries: {}: {}", name, last)))
    }

    /// Download a release asset through the API URL. The API 302s to a signed
    /// S3 URL that rejects the Authorization header, so first hop WITH token,
    /// follow redirect manually WITHOUT it.
    pub fn download_asset(&self, api_url: &str, dest: &Path) -> Result<(), BuildError> {
        let mut last = String::new();
        for attempt in 0..3 {
            let mut h = self.headers(false);
            h.insert("Accept", HeaderValue::from_static("application/octet-stream"));
            let no_redirect = Client::builder().redirect(reqwest::redirect::Policy::none())
                .user_agent(USER_AGENT).build().unwrap_or_else(|_| self.client.clone());
            match no_redirect.get(api_url).headers(h).send() {
                Ok(resp) => {
                    let st = resp.status().as_u16();
                    if matches!(st, 301 | 302 | 303 | 307 | 308) {
                        let loc = resp.headers().get("Location").and_then(|x| x.to_str().ok())
                            .unwrap_or("").to_string();
                        if loc.is_empty() {
                            return Err(BuildError::new(format!("asset redirect without Location: {}", api_url)));
                        }
                        match self.client.get(&loc).send() {
                            Ok(r2) => {
                                let bytes = r2.bytes().unwrap_or_default();
                                std::fs::write(dest, &bytes)
                                    .map_err(|e| BuildError::new(format!("write asset: {}", e)))?;
                                return Ok(());
                            }
                            Err(e) => { last = e.to_string(); }
                        }
                    } else if resp.status().is_success() {
                        let bytes = resp.bytes().unwrap_or_default();
                        std::fs::write(dest, &bytes)
                            .map_err(|e| BuildError::new(format!("write asset: {}", e)))?;
                        return Ok(());
                    } else {
                        return Err(BuildError::new(format!("asset download HTTP {}: {}", st, api_url)));
                    }
                }
                Err(e) => { last = e.to_string(); }
            }
            std::thread::sleep(Duration::from_secs(3 * (attempt + 1) as u64));
        }
        Err(BuildError::new(format!("asset download failed after 3 tries: {}: {}", api_url, last)))
    }
}
