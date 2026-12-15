//! Small helpers ported from the Python version: time/format utils, subprocess
//! runner with merged streaming output + timeout, zip packing, project detection.

use crate::BuildError;
use chrono::{DateTime, Local};
use regex::Regex;
use serde_json::Value;
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub type LogFn = Arc<dyn Fn(&str) + Send + Sync>;

pub fn now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs_f64()
}

pub fn iso(ts: Option<f64>) -> String {
    match ts {
        Some(t) if t > 0.0 => {
            let dt: DateTime<Local> = DateTime::from_timestamp(t as i64, 0)
                .unwrap_or_else(|| DateTime::from_timestamp(0, 0).unwrap())
                .with_timezone(&Local);
            dt.format("%Y-%m-%d %H:%M:%S").to_string()
        }
        _ => "-".into(),
    }
}

pub fn hms() -> String {
    Local::now().format("%H:%M:%S").to_string()
}

pub fn sha7(s: &str) -> String {
    s.chars().take(7).collect()
}

pub fn fmt_size(n: u64) -> String {
    let units = ["B", "KB", "MB", "GB"];
    let mut x = n as f64;
    for (i, u) in units.iter().enumerate() {
        if x < 1024.0 || i == units.len() - 1 {
            return if *u == "B" { format!("{}{}", n, u) } else { format!("{:.1}{}", x, u) };
        }
        x /= 1024.0;
    }
    format!("{}B", n)
}

pub fn ver_tuple(v: &str) -> Vec<u64> {
    Regex::new(r"\d+").unwrap().find_iter(v)
        .map(|m| m.as_str().parse().unwrap_or(0)).collect()
}

pub fn primary_ip() -> String {
    use std::net::{SocketAddr, UdpSocket};
    let s = UdpSocket::bind("0.0.0.0:0").ok();
    if let Some(s) = s {
        if s.connect("8.8.8.8:80").is_ok() {
            if let Ok(SocketAddr::V4(a)) = s.local_addr() {
                return a.ip().to_string();
            }
        }
    }
    "127.0.0.1".into()
}

/// Network-failure patterns worth an automatic retry (zh + en locales).
pub fn net_fail(s: &str) -> bool {
    let re = Regex::new(concat!(
        r"(?i)Unexpected end of file|Connection (?:reset|timed out)|Read timed out",
        r"|Could not (?:download|resolve|GET)|Download failed|timed? ?out",
        r"|连接超时|连接重置|下载失败|网络错误|Failed to connect",
        r"|curl: \(\d+\)|flutter pub get|IncompleteRead",
    )).unwrap();
    re.is_match(s)
}

/// Run a command, streaming merged stdout/stderr line-by-line to `log`.
/// Returns (rc, combined_output).
pub fn run(
    cmd: &[String],
    cwd: &Path,
    extra_env: &BTreeMap<String, String>,
    log: Option<&LogFn>,
    timeout: u64,
    check: bool,
) -> Result<(i32, String), BuildError> {
    tracing::debug!("run: {} (cwd={})", cmd.join(" "), cwd.display());
    let mut c = Command::new(&cmd[0]);
    c.args(&cmd[1..]).current_dir(cwd)
        .stdout(Stdio::piped()).stderr(Stdio::piped());
    c.envs(extra_env);
    // Force a fresh process group so timeout can kill the whole tree.
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        c.process_group(0);
    }
    let mut child = c.spawn().map_err(|e| {
        BuildError::new(format!("failed to spawn '{}': {}", cmd[0], e))
    })?;
    let collected: Arc<std::sync::Mutex<Vec<String>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
    let mut readers = Vec::new();
    // Merge stdout + stderr into one reader set (types differ, so use a boxed trait object).
    let pipes: Vec<Box<dyn std::io::Read + Send>> = {
        let mut v: Vec<Box<dyn std::io::Read + Send>> = Vec::new();
        if let Some(o) = child.stdout.take() { v.push(Box::new(o)); }
        if let Some(e) = child.stderr.take() { v.push(Box::new(e)); }
        v
    };
    for out in pipes {
        let logger = log.cloned();
        let coll = collected.clone();
        readers.push(std::thread::spawn(move || {
            for line in BufReader::new(out).lines() {
                let l = match line { Ok(x) => x, Err(_) => break };
                if let Some(f) = &logger { f(&l); }
                if let Ok(mut v) = coll.lock() { v.push(l); }
            }
        }));
    }

    let start = Instant::now();
    let mut timed_out = false;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break Some(st),
            Ok(None) => {
                if start.elapsed() > Duration::from_secs(timeout) {
                    timed_out = true;
                    #[cfg(unix)]
                    unsafe {
                        let pid = child.id() as libc::pid_t;
                        libc::kill(-pid, libc::SIGKILL);
                    }
                    #[cfg(not(unix))]
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
                std::thread::sleep(Duration::from_millis(120));
            }
            Err(_) => break None,
        }
    };
    for h in readers { let _ = h.join(); }
    if timed_out {
        return Err(BuildError::new(format!("timeout after {}s: {}", timeout, cmd.join(" "))));
    }
    let rc = status.map(|s| s.code().unwrap_or(-1)).unwrap_or(-1);
    let output = collected.lock().map(|v| v.join("\n")).unwrap_or_default();
    if check && rc != 0 {
        return Err(BuildError::new(format!("command failed (rc={}): {}", rc, cmd.join(" "))));
    }
    Ok((rc, output))
}

/// Run command capturing combined output into a String (for parsing), no log.
pub fn run_capture(
    cmd: &[String],
    cwd: &Path,
    extra_env: &BTreeMap<String, String>,
    timeout: u64,
    check: bool,
) -> Result<(i32, String), BuildError> {
    let mut c = Command::new(&cmd[0]);
    c.args(&cmd[1..]).current_dir(cwd)
        .stdout(Stdio::piped()).stderr(Stdio::piped());
    c.envs(extra_env);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        c.process_group(0);
    }
    let mut child = c.spawn().map_err(|e| BuildError::new(format!("failed to spawn: {}", e)))?;
    let start = Instant::now();
    let mut timed_out = false;
    let out = loop {
        match child.try_wait() {
            Ok(Some(_)) => break child.wait_with_output().ok(),
            Ok(None) => {
                if start.elapsed() > Duration::from_secs(timeout) {
                    timed_out = true;
                    #[cfg(unix)]
                    unsafe {
                        let pid = child.id() as libc::pid_t;
                        libc::kill(-pid, libc::SIGKILL);
                    }
                    #[cfg(not(unix))]
                    let _ = child.kill();
                    break child.wait_with_output().ok();
                }
                std::thread::sleep(Duration::from_millis(120));
            }
            Err(_) => break None,
        }
    };
    if timed_out {
        return Err(BuildError::new(format!("timeout after {}s: {}", timeout, cmd.join(" "))));
    }
    let o = out.ok_or_else(|| BuildError::new("failed to read process output"))?;
    let rc = o.status.code().unwrap_or(-1);
    if check && rc != 0 {
        return Err(BuildError::new(format!("command failed (rc={}): {}", rc, cmd.join(" "))));
    }
    let mut text = String::from_utf8_lossy(&o.stdout).to_string();
    text.push_str(&String::from_utf8_lossy(&o.stderr));
    Ok((rc, text))
}

/// Zip all files under `src` into `dest` (deflate), preserving relative paths.
pub fn zip_dir(src: &Path, dest: &Path) -> Result<PathBuf, BuildError> {
    if let Some(p) = dest.parent() { std::fs::create_dir_all(p).ok(); }
    let file = File::create(dest).map_err(|e| BuildError::new(format!("zip create: {}", e)))?;
    let mut zip = zip::ZipWriter::new(file);
    let opts: zip::write::FileOptions<'_, ()> = zip::write::FileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated);
    let mut paths: Vec<PathBuf> = Vec::new();
    collect_files(src, &mut paths)?;
    paths.sort();
    for p in paths {
        let rel = p.strip_prefix(src).unwrap_or(&p).to_string_lossy().replace('\\', "/");
        zip.start_file(rel, opts).map_err(|e| BuildError::new(format!("zip entry: {}", e)))?;
        let data = std::fs::read(&p).map_err(|e| BuildError::new(format!("zip read: {}", e)))?;
        zip.write_all(&data).map_err(|e| BuildError::new(format!("zip write: {}", e)))?;
    }
    zip.finish().map_err(|e| BuildError::new(format!("zip finish: {}", e)))?;
    Ok(dest.to_path_buf())
}

fn collect_files(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), BuildError> {
    let rd = match std::fs::read_dir(dir) { Ok(r) => r, Err(_) => return Ok(()) };
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() { collect_files(&p, out)?; }
        else if p.is_file() { out.push(p); }
    }
    Ok(())
}

pub fn detect_project(root: &Path, rcfg: &Value) -> String {
    if let Some(t) = rcfg.get("type").and_then(|v| v.as_str()) {
        if !t.is_empty() { return t.into(); }
    }
    if root.join("pubspec.yaml").exists() { return "flutter".into(); }
    if root.join("package.json").exists() { return "node".into(); }
    if root.join("Cargo.toml").exists() { return "rust".into(); }
    if root.join("go.mod").exists() { return "go".into(); }
    if root.join("pom.xml").exists() { return "maven".into(); }
    let has_gradle = ["settings.gradle", "settings.gradle.kts", "build.gradle", "build.gradle.kts"]
        .iter().any(|f| root.join(f).exists());
    if has_gradle && root.join("app").exists() { return "android".into(); }
    if has_gradle { return "gradle".into(); }
    if rcfg.get("build").is_some() { return "custom".into(); }
    "unknown".into()
}

pub fn read_version(root: &Path) -> Option<String> {
    if let Ok(t) = std::fs::read_to_string(root.join("pubspec.yaml")) {
        let re = Regex::new(r"(?m)^version:\s*([0-9A-Za-z._+\-]+)").unwrap();
        if let Some(c) = re.captures(&t) { return Some(c[1].into()); }
    }
    if let Ok(t) = std::fs::read_to_string(root.join("package.json")) {
        if let Ok(v) = serde_json::from_str::<Value>(&t) {
            if let Some(s) = v.get("version").and_then(|x| x.as_str()) { return Some(s.into()); }
        }
    }
    if let Ok(t) = std::fs::read_to_string(root.join("Cargo.toml")) {
        let re = Regex::new(r#"\bversion\s*=\s*"([^"]+)""#).unwrap();
        if let Some(c) = re.captures(&t) { return Some(c[1].into()); }
    }
    None
}

pub fn find_first_dir(root: &Path, names: &[&str]) -> Option<PathBuf> {
    for n in names {
        let d = root.join(n);
        if d.is_dir() && std::fs::read_dir(&d).ok()?.next().is_some() { return Some(d); }
    }
    None
}

pub fn which(prog: &str) -> bool {
    let paths = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&paths).any(|d| d.join(prog).is_file())
}
