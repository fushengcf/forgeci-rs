//! The ForgeCI service: polling, queueing, workers, build pipeline, releases,
//! housekeeping. Concurrency model mirrors the Python version: a set of worker
//! threads pulling from a shared queue, plus a main poll loop.

use crate::config::{Config, TAG_PREFIX};
use crate::gh::GH;
use crate::state::{BuildRecord, Job, RepoState, State};
use crate::util::*;
use crate::{BuildError, CONTEXT, LogFn, NoteFn};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

pub struct ForgeCI {
    pub cfg: Config,
    pub token: String,
    pub gh: GH,
    pub workdir: PathBuf,
    pub dir_work: PathBuf,
    pub dir_logs: PathBuf,
    pub dir_arts: PathBuf,
    pub state_path: PathBuf,
    pub state: Mutex<State>,
    /// queue of pending jobs (index 0 = next up)
    pub jobs: Mutex<Vec<Job>>,
    pub queued: Mutex<HashSet<(String, String, String)>>,
    /// Concrete build fingerprints (repo, kind, ref, sha) currently executing.
    /// Covers the running job so poll / manual / retry paths cannot launch it twice.
    pub inflight: Mutex<HashSet<(String, String, String, String)>>,
    pub current_job: Mutex<Option<Job>>,
    pub active: Mutex<Option<BuildRecord>>,
    pub job_event: Condvar,
    pub wake: Condvar,
    pub wake_flag: Mutex<bool>,
    pub running: AtomicBool,
    pub discovered: Mutex<Vec<String>>,
    pub web_url: Mutex<String>,
    pub job_uid: AtomicU64,
    pub last_cache_prune: Mutex<f64>,
    /// extra env for builds (from workdir/env)
    pub build_env_extra: BTreeMap<String, String>,
}

impl ForgeCI {
    pub fn new(cfg: Config) -> Result<Arc<Self>, String> {
        let token = cfg.effective_token();
        if token.is_empty() {
            return Err("no GitHub token: set 'token' in config or FORGECI_TOKEN env".into());
        }
        let gh = GH::new(&token, &cfg.api);
        let workdir = PathBuf::from(&cfg.workdir);
        let dir_work = workdir.join("work");
        let dir_logs = workdir.join("logs");
        let dir_arts = workdir.join("artifacts");
        for d in [&dir_work, &dir_logs, &dir_arts] {
            fs::create_dir_all(d).map_err(|e| format!("create dir {}: {}", d.display(), e))?;
        }
        let state_path = workdir.join("state.json");
        let mut state = load_state(&state_path);

        // write git askpass helper
        let ap = workdir.join("git-askpass.sh");
        let _ = fs::write(&ap, "#!/bin/sh\ncase \"$1\" in\n  Username*) echo \"x-access-token\" ;;\n  Password*) echo \"$FORGECI_TOKEN\" ;;\nesac\n");
        #[cfg(unix)] { use std::os::unix::fs::PermissionsExt; let _ = fs::set_permissions(&ap, fs::Permissions::from_mode(0o700)); }

        // env file
        let mut build_env_extra = BTreeMap::new();
        Config::load_env_file(&workdir, &mut build_env_extra);

        // restore pending queue (skip interrupted in-flight jobs: they were
        // marked "interrupted by service restart" above and must not re-run)
        let mut job_uid = state.job_uid;
        let mut jobs = Vec::new();
        let mut queued = HashSet::new();
        let mut seen = HashSet::new();
        for p in &state.pending_jobs {
            if p.running { continue; }
            let mut j = Job::new(&p.repo, &p.kind, &p.rf);
            j.uid = p.uid; j.queued_at = p.queued_at; j.retries = p.retries;
            j.sha = p.sha.clone();
            if !seen.insert(j.dedup_key()) { continue; }
            queued.insert(j.key());
            job_uid = job_uid.max(j.uid);
            jobs.push(j);
        }
        if !jobs.is_empty() { tracing::info!("re-queued {} pending build(s) from previous run", jobs.len()); }

        // mark "running" records as interrupted
        for b in &mut state.builds {
            if b.status == "running" {
                b.status = "failure".into();
                b.error = "interrupted by service restart".into();
                if b.end.is_none() { b.end = Some(now()); }
            }
        }

        let fc = Self {
            cfg, token, gh, workdir, dir_work, dir_logs, dir_arts, state_path,
            state: Mutex::new(state), jobs: Mutex::new(jobs), queued: Mutex::new(queued),
            inflight: Mutex::new(HashSet::new()),
            current_job: Mutex::new(None), active: Mutex::new(None),
            job_event: Condvar::new(), wake: Condvar::new(), wake_flag: Mutex::new(false),
            running: AtomicBool::new(true), discovered: Mutex::new(vec![]),
            web_url: Mutex::new(String::new()), job_uid: AtomicU64::new(job_uid),
            last_cache_prune: Mutex::new(0.0), build_env_extra,
        };

        // initial discovery
        let disc = fc.discover_repos().unwrap_or_else(|e| {
            tracing::warn!("initial discovery failed: {}", e);
            fc.state.lock().unwrap().repos.keys().cloned().collect()
        });
        *fc.discovered.lock().unwrap() = disc;
        Ok(Arc::new(fc))
    }

    pub fn save_state(&self) {
        let st = self.state.lock().unwrap();
        if let Ok(tmp) = fs::write(self.state_path.with_extension("tmp"),
            serde_json::to_string_pretty(&*st).unwrap_or_default()) {
            let _ = tmp;
            let _ = fs::rename(self.state_path.with_extension("tmp"), &self.state_path);
        }
    }

    pub fn discover_repos(&self) -> Result<Vec<String>, BuildError> {
        let d = &self.cfg.discover;
        let exclude: HashSet<&str> = d.exclude.iter().map(|s| s.as_str()).collect();
        let names: Vec<String> = if d.mode == "all" || d.mode == "topics" {
            let repos = self.gh.list_repos()?;
            let topics: HashSet<&str> = d.topics.iter().map(|s| s.as_str()).collect();
            repos.iter().filter_map(|r| {
                let full = r.get("full_name")?.as_str()?.to_string();
                if r.get("archived") == Some(&Value::Bool(true)) { return None; }
                if r.get("fork") == Some(&Value::Bool(true)) { return None; }
                if d.mode == "topics" {
                    let rt: HashSet<&str> = r.get("topics").and_then(|t| t.as_array())
                        .map(|a| a.iter().filter_map(|x| x.as_str()).collect()).unwrap_or_default();
                    if rt.is_disjoint(&topics) { return None; }
                }
                Some(full)
            }).collect()
        } else {
            self.cfg.repos.clone()
        };
        Ok(names.into_iter().filter(|n| !exclude.contains(n.as_str())).collect())
    }

    pub fn poll_cycle(self: &Arc<Self>) {
        let repos = match self.discover_repos() {
            Ok(r) => r,
            Err(e) => { tracing::warn!("discovery failed: {}", e); return; }
        };
        *self.discovered.lock().unwrap() = repos.clone();
        if repos.is_empty() {
            tracing::warn!("no repositories discovered (discover.mode={})", self.cfg.discover.mode);
        }
        // drop stale state entries
        {
            let mut st = self.state.lock().unwrap();
            let set: HashSet<&str> = repos.iter().map(|s| s.as_str()).collect();
            st.repos.retain(|k, _| set.contains(k.as_str()));
        }
        for full in &repos {
            if !self.running.load(Ordering::Relaxed) { break; }
            if let Err(e) = self.check_repo(full) {
                tracing::warn!("[{}] poll failed: {}", full, e);
            }
        }
        self.prune_idle_caches();
        self.save_state();
    }

    fn auto_enabled(&self, repo: &str) -> bool {
        self.state.lock().unwrap().auto_enabled.get(repo).copied().unwrap_or(true)
    }

    fn check_repo(self: &Arc<Self>, full: &str) -> Result<(), BuildError> {
        let need_meta = {
            let st = self.state.lock().unwrap();
            let rs = st.repos.get(full);
            rs.map(|r| r.meta.is_none() || now() - r.meta_at > 3600.0).unwrap_or(true)
        };
        if need_meta {
            let (data, code) = self.gh.get(&format!("/repos/{}", full))?;
            if code == 404 {
                tracing::warn!("[{}] repo not found (renamed/deleted?)", full);
                self.state.lock().unwrap().repos.remove(full);
                return Ok(());
            }
            if code != 200 { return Err(BuildError::new(format!("repo info failed (HTTP {})", code))); }
            let mut meta = Map::new();
            let d = data.unwrap_or(Value::Null);
            let branch = d.get("default_branch").and_then(|x| x.as_str()).unwrap_or("main").to_string();
            meta.insert("default_branch".into(), json!(branch));
            meta.insert("private".into(), json!(d.get("private").cloned().unwrap_or(Value::Null)));
            meta.insert("html_url".into(), json!(d.get("html_url").cloned().unwrap_or(Value::Null)));
            let mut st = self.state.lock().unwrap();
            let rs = st.repos.entry(full.into()).or_default();
            rs.meta = Some(meta);
            rs.meta_at = now();
        }
        let branch = {
            let st = self.state.lock().unwrap();
            st.repos.get(full).and_then(|r| r.meta.as_ref())
                .and_then(|m| m.get("default_branch")).and_then(|x| x.as_str())
                .unwrap_or("main").to_string()
        };

        // latest commit
        let (c, code) = self.gh.get(&format!("/repos/{}/commits/{}", full, branch))?;
        if code == 200 {
            if let Some(head) = c.as_ref().and_then(|x| x.get("sha")).and_then(|x| x.as_str()) {
                let head = head.to_string();
                let old = self.state.lock().unwrap().repos.get(full).and_then(|r| r.sha.clone());
                if old.as_deref() != Some(&head) {
                    let first = old.is_none();
                    if first && !self.cfg.build_on_start {
                        tracing::info!("[{}] baseline {} on {}", full, sha7(&head), branch);
                        self.state.lock().unwrap().repos.entry(full.into()).or_default().sha = Some(head.clone());
                    } else if !self.auto_enabled(full) {
                        tracing::info!("[{}] auto-build disabled; skip {}", full, sha7(&head));
                        self.state.lock().unwrap().repos.entry(full.into()).or_default().sha = Some(head.clone());
                    } else {
                        // Persist the observed head BEFORE enqueue() writes state:
                        // enqueue() calls save_state(), so writing sha afterwards
                        // leaves a crash window where the old sha is on disk and
                        // the same commit gets queued again after a restart.
                        self.state.lock().unwrap().repos.entry(full.into()).or_default().sha = Some(head.clone());
                        let mut job = Job::new(full, "branch", &branch);
                        job.sha = head.clone();
                        tracing::info!("[{}] new commit {} on {} -> queue build", full, sha7(&head), branch);
                        self.enqueue(job);
                    }
                }
            }
        } else if code == 404 || code == 409 {
            tracing::info!("[{}] no commits yet on {}", full, branch);
        } else {
            return Err(BuildError::new(format!("commits fetch failed (HTTP {})", code)));
        }

        // tags
        let (tags, code) = self.gh.get(&format!("/repos/{}/tags?per_page=10", full))?;
        if code == 200 {
            let names: Vec<String> = tags.as_ref().and_then(|t| t.as_array())
                .map(|a| a.iter().filter_map(|t| {
                    let n = t.get("name")?.as_str()?.to_string();
                    if n.starts_with(TAG_PREFIX) { None } else { Some(n) }
                }).collect()).unwrap_or_default();
            let mut st = self.state.lock().unwrap();
            let rs = st.repos.entry(full.into()).or_default();
            if rs.tags_seen.is_none() {
                rs.tags_seen = Some(names.iter().take(20).cloned().collect());
            } else {
                let seen: HashSet<String> = rs.tags_seen.clone().unwrap_or_default().into_iter().collect();
                let new: Vec<String> = names.iter().filter(|n| !seen.contains(*n)).cloned().collect();
                drop(st);
                for n in &new {
                    if !self.auto_enabled(full) {
                        tracing::info!("[{}] auto-build disabled; skip tag {}", full, n);
                        continue;
                    }
                    tracing::info!("[{}] new tag {} -> queue build", full, n);
                    self.enqueue(Job::new(full, "tag", n));
                }
                if !new.is_empty() {
                    let mut st = self.state.lock().unwrap();
                    let rs = st.repos.entry(full.into()).or_default();
                    let mut all: Vec<String> = rs.tags_seen.clone().unwrap_or_default();
                    all.extend(new); all.sort(); all.dedup();
                    rs.tags_seen = Some(all.into_iter().rev().take(20).collect());
                }
            }
            self.state.lock().unwrap().repos.entry(full.into()).or_default().tag_sha = None;
        }
        Ok(())
    }

    pub fn enqueue(self: &Arc<Self>, job: Job) -> bool {
        self.enqueue_inner(job, true, false)
    }

    /// Explicit operator override (`force=1`) to rebuild the same commit.
    pub fn enqueue_force(self: &Arc<Self>, job: Job) -> bool {
        self.enqueue_inner(job, false, true)
    }

    /// Deduplicate on (repo, kind, ref, sha) across pending + running builds.
    /// A pending job for the same ref at a *different* commit may be replaced
    /// (it has not run yet); a build already running is never launched twice.
    /// `respect_inflight=false` is used only by retry/force paths.
    pub fn enqueue_inner(self: &Arc<Self>, mut job: Job, respect_inflight: bool, force: bool) -> bool {
        if job.sha.is_empty() {
            if let Some(s) = self.state.lock().unwrap().repos.get(&job.repo).and_then(|r| r.sha.clone()) {
                job.sha = s;
            }
        }
        let key = job.key();
        let fkey = job.dedup_key();
        {
            let mut jobs = self.jobs.lock().unwrap();
            let mut queued = self.queued.lock().unwrap();
            let running_same = {
                let inflight = self.inflight.lock().unwrap();
                let cur = self.current_job.lock().unwrap();
                !force && respect_inflight && (
                    inflight.contains(&fkey) ||
                    cur.as_ref().map(|j| j.dedup_key() == fkey).unwrap_or(false)
                )
            };
            if running_same {
                tracing::info!("[{}] duplicate build suppressed (already running {} {})", job.repo, job.kind, job.rf);
                return false;
            }
            if !force && jobs.iter().any(|j| j.dedup_key() == fkey) {
                tracing::info!("[{}] duplicate build suppressed (already pending {} {})", job.repo, job.kind, job.rf);
                return false;
            }
            let uid = self.job_uid.fetch_add(1, Ordering::SeqCst) + 1;
            job.uid = uid;
            job.queued_at = now();
            if let Some(pos) = jobs.iter().position(|j| j.key() == key) {
                tracing::info!("[{}] {} {} pending job replaced (new commit {})", job.repo, job.kind, job.rf, sha7(&job.sha));
                jobs[pos] = job.clone();
                queued.insert(key);
            } else {
                queued.insert(key);
                jobs.push(job.clone());
                tracing::info!("[{}] queued {} {} {} (position {})", job.repo, job.kind, job.rf, sha7(&job.sha), jobs.len());
            }
            self.persist_queue_locked(&jobs);
        }
        self.save_state();
        self.notify_job();
        true
    }

    pub fn persist_queue_public(&self, jobs: &[Job]) { self.persist_queue_locked(jobs); }

    fn persist_queue_locked(&self, jobs: &[Job]) {
        let cur = self.current_job.lock().unwrap();
        let mut pend: Vec<crate::state::PendingJob> = Vec::new();
        if let Some(j) = &*cur { pend.push(j.to_pending(true)); }
        pend.extend(jobs.iter().map(|j| j.to_pending(false)));
        let mut st = self.state.lock().unwrap();
        st.pending_jobs = pend;
        st.job_uid = self.job_uid.load(Ordering::SeqCst);
    }

    fn notify_job(&self) { let _ = self.job_event.notify_all(); }
    pub fn notify_wake(&self) { *self.wake_flag.lock().unwrap() = true; let _ = self.wake.notify_all(); }
    pub fn clear_wake(&self) { *self.wake_flag.lock().unwrap() = false; }

    pub fn wait_idle(&self) {
        loop {
            let busy = !self.jobs.lock().unwrap().is_empty() || self.active.lock().unwrap().is_some();
            if !busy { return; }
            std::thread::sleep(Duration::from_millis(300));
        }
    }

    pub fn start_workers(self: &Arc<Self>) {
        let n = self.cfg.max_parallel.max(1);
        for i in 0..n {
            let fc = self.clone();
            std::thread::Builder::new().name(format!("build-{}", i)).spawn(move || {
                fc.worker();
            }).ok();
        }
    }

    fn build_env(&self) -> BTreeMap<String, String> {
        let mut env = BTreeMap::new();
        // inherit current process env
        for (k, v) in std::env::vars() { env.insert(k, v); }
        env.insert("GIT_TERMINAL_PROMPT".into(), "0".into());
        env.insert("GIT_ASKPASS".into(), self.workdir.join("git-askpass.sh").to_string_lossy().to_string());
        env.insert("FORGECI_TOKEN".into(), self.token.clone());
        env.insert("CI".into(), "true".into());
        for (k, v) in &self.build_env_extra { env.entry(k.clone()).or_insert_with(|| v.clone()); }
        if !env.contains_key("JAVA_HOME") {
            // best effort: locate java
            if let Some(j) = find_java_home() { env.insert("JAVA_HOME".into(), j); }
        }
        env
    }

    fn wait_memory(&self, repo: &str) {
        let mut waited = 0;
        while self.running.load(Ordering::Relaxed) && waited < 300 {
            let text = fs::read_to_string("/proc/meminfo").unwrap_or_default();
            let avail = text.lines().find(|l| l.starts_with("MemAvailable"))
                .and_then(|l| l.split_whitespace().nth(1))
                .and_then(|x| x.parse::<u64>().ok()).unwrap_or(0) * 1024;
            if avail == 0 || avail >= 2 * 1024 * 1024 * 1024 { return; }
            tracing::warn!("[{}] low memory ({}MB available); waiting 30s", repo, avail >> 20);
            std::thread::sleep(Duration::from_secs(30));
            waited += 30;
        }
    }

    fn worker(self: &Arc<Self>) {
        loop {
            let job = {
                let mut jobs = self.jobs.lock().unwrap();
                if jobs.is_empty() { None } else {
                    let j = jobs.remove(0);
                    self.queued.lock().unwrap().remove(&j.key());
                    // Register inflight while still holding the jobs lock so a
                    // concurrent enqueue cannot slip in a duplicate of this job.
                    self.inflight.lock().unwrap().insert(j.dedup_key());
                    self.persist_queue_locked(&jobs);
                    Some(j)
                }
            };
            let Some(job) = job else {
                // wait with timeout
                let guard = self.jobs.lock().unwrap();
                let _ = self.job_event.wait_timeout(guard, Duration::from_secs(1));
                continue;
            };
            let fkey = job.dedup_key();
            *self.current_job.lock().unwrap() = Some(job.clone());
            self.persist_queue_locked(&self.jobs.lock().unwrap().clone());
            self.save_state();
            self.wait_memory(&job.repo);
            if let Err(e) = self.run_build(&job) {
                tracing::error!("[{}] unexpected build error: {}", job.repo, e);
            }
            // clean lingering gradle/kotlin daemons
            #[cfg(unix)] {
                let _ = std::process::Command::new("pkill")
                    .args(["-u", "forgeci", "-f", "GradleDaemon|KotlinCompileDaemon"])
                    .output();
            }
            *self.current_job.lock().unwrap() = None;
            self.inflight.lock().unwrap().remove(&fkey);
            self.save_state();
        }
    }

    // ---- idle cache cleanup ----
    pub fn prune_idle_caches(&self) {
        let idle_h: f64 = self.cfg.cache_idle_hours;
        if idle_h <= 0.0 { return; }
        {
            let mut last = self.last_cache_prune.lock().unwrap();
            if now() - *last < 3600.0 { return; }
            *last = now();
        }
        let pending: HashSet<String> = self.jobs.lock().unwrap().iter().map(|j| j.repo.clone()).collect();
        let active_repo = self.active.lock().unwrap().as_ref().map(|r| r.repo.clone());
        let cutoff = now() - idle_h * 3600.0;
        let repos: Vec<(String, RepoState)> = self.state.lock().unwrap().repos.iter()
            .map(|(k, v)| (k.clone(), v.clone())).collect();
        for (full, rs) in repos {
            if active_repo.as_deref() == Some(&full) || pending.contains(&full) { continue; }
            let (owner, name) = match full.split_once('/') { Some(x) => x, None => continue };
            let tag = format!("{}__{}", owner, name);
            let mut last = rs.last_build_at;
            if last <= 0.0 {
                last = {
                    let st = self.state.lock().unwrap();
                    st.builds.iter().filter(|b| b.repo == full)
                        .map(|b| b.end.unwrap_or(b.start)).fold(0.0, f64::max)
                };
            }
            if last <= 0.0 {
                let cands = [self.workdir.join("cargo-target").join(&tag),
                             self.dir_work.join(&tag), self.dir_arts.join(&tag)];
                last = cands.iter().filter_map(|p| fs::metadata(p).ok()
                    .and_then(|m| m.modified().ok())
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()))
                    .map(|d| d.as_secs_f64()).fold(0.0, f64::max);
            }
            if last <= 0.0 || last > cutoff { continue; }
            let mut removed = Vec::new();
            for d in [self.workdir.join("cargo-target").join(&tag),
                      self.dir_work.join(&tag), self.dir_arts.join(&tag)] {
                if d.exists() {
                    let _ = fs::remove_dir_all(&d);
                    removed.push(d.file_name().unwrap().to_string_lossy().to_string());
                }
            }
            if !removed.is_empty() {
                tracing::info!("[{}] idle {:.0}h: cleared {}", full, idle_h, removed.join(", "));
            }
        }
    }
}

fn load_state(path: &Path) -> State {
    match fs::read_to_string(path).ok().and_then(|s| serde_json::from_str(&s).ok()) {
        Some(s) => s,
        None => State::default(),
    }
}

fn find_java_home() -> Option<String> {
    let java = std::env::var("JAVA_HOME").ok();
    if java.is_some() { return java; }
    // resolve via `java` binary if present
    let out = std::process::Command::new("sh").arg("-c")
        .arg("readlink -f $(command -v java) 2>/dev/null").output().ok()?;
    let p = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if p.is_empty() { return None; }
    let pb = Path::new(&p);
    Some(pb.parent()?.parent()?.to_string_lossy().to_string())
}

// ---------------------------------------------------------------------------
// Build pipeline / releases / housekeeping (second impl block)
// ---------------------------------------------------------------------------

impl ForgeCI {
    fn set_status(&self, repo: &str, job: &Job, bid: u64, state: &str, desc: &str) {
        let sha = if !job.sha.is_empty() { &job.sha } else { &job.built_sha };
        if sha.is_empty() { return; }
        let target = {
            let u = self.web_url.lock().unwrap();
            if u.is_empty() { None } else { Some(format!("{}/build/{}", u, bid)) }
        };
        let mut payload = json!({
            "state": state, "context": CONTEXT,
            "description": desc.chars().take(140).collect::<String>(),
        });
        if let Some(t) = target { payload["target_url"] = json!(t); }
        if let Err(e) = self.gh.post_json(&format!("/repos/{}/statuses/{}", repo, sha), &payload) {
            tracing::debug!("status update failed: {}", e);
        }
    }

    fn commit_info(&self, repo: &str, sha: &str) -> (String, String) {
        if let Ok((data, code)) = self.gh.get(&format!("/repos/{}/commits/{}", repo, sha)) {
            if code == 200 {
                if let Some(d) = data {
                    let c = d.get("commit").cloned().unwrap_or(Value::Null);
                    let msg = c.get("message").and_then(|x| x.as_str()).unwrap_or("").trim().to_string();
                    let author = d.get("author").and_then(|a| a.get("login")).and_then(|x| x.as_str())
                        .or_else(|| c.get("author").and_then(|a| a.get("name")).and_then(|x| x.as_str()))
                        .unwrap_or("unknown").to_string();
                    return (msg, author);
                }
            }
        }
        (String::new(), "unknown".into())
    }

    fn checkout(&self, job: &Job, dest: &Path, env: &BTreeMap<String, String>) -> Result<String, BuildError> {
        let url = format!("https://github.com/{}.git", job.repo);
        let spec = if job.kind == "branch" { format!("refs/heads/{}", job.rf) }
                   else { format!("refs/tags/{}", job.rf) };
        // Pin checkout to the commit observed at enqueue time so two queued
        // jobs can never silently resolve to the same moving branch head.
        let fetch_spec = if job.sha.len() >= 40 { job.sha.clone() } else { spec.clone() };
        let cmd = |a: &[&str]| -> Vec<String> { a.iter().map(|s| s.to_string()).collect() };
        let gargs = ["-c", "http.version=HTTP/1.1", "-c", "http.lowSpeedLimit=1000", "-c", "http.lowSpeedTime=30"];
        let delays = [5u64, 15, 30, 60];
        let mut last = String::new();
        for attempt in 0..4 {
            let result = (|| -> Result<String, BuildError> {
                if dest.exists() { let _ = fs::remove_dir_all(dest); }
                fs::create_dir_all(dest).map_err(|e| BuildError::new(format!("mkdir: {}", e)))?;
                run(&cmd(&["git", "init", "-q"]), dest, env, None, 60, true)?;
                let mut c = cmd(&["git", "remote", "add", "origin", &url]);
                run(&c, dest, env, None, 60, true)?;
                c = cmd(&["git"]);
                c.extend(gargs.iter().map(|s| s.to_string()));
                c.extend(["fetch".into(), "-q".into(), "--depth".into(), "1".into(), "origin".into(), fetch_spec.clone()]);
                if let Err(e) = run(&c, dest, env, None, 900, true) {
                    if fetch_spec == spec { return Err(e); }
                    tracing::info!("[{}] fetch by sha {} failed, falling back to {}", job.repo, sha7(&job.sha), spec);
                    let mut c2 = cmd(&["git"]);
                    c2.extend(gargs.iter().map(|s| s.to_string()));
                    c2.extend(["fetch".into(), "-q".into(), "--depth".into(), "1".into(), "origin".into(), spec.clone()]);
                    run(&c2, dest, env, None, 900, true)?;
                }
                run(&cmd(&["git", "checkout", "-q", "--detach", "FETCH_HEAD"]), dest, env, None, 60, true)?;
                let (_, out) = run_capture(&cmd(&["git", "rev-parse", "HEAD"]), dest, env, 60, true)?;
                c = cmd(&["git"]);
                c.extend(gargs.iter().map(|s| s.to_string()));
                c.extend(["submodule".into(), "update".into(), "--init".into(), "--depth".into(), "1".into(), "-q".into()]);
                let _ = run(&c, dest, env, None, 900, false);
                self.post_checkout(dest, job);
                Ok(out.trim().to_string())
            })();
            match result {
                Ok(sha) => return Ok(sha),
                Err(e) => {
                    last = e.to_string();
                    tracing::warn!("[{}] checkout attempt {}/4 failed: {}", job.repo, attempt + 1, e);
                    std::thread::sleep(Duration::from_secs(delays[attempt]));
                }
            }
        }
        tracing::warn!("[{}] git checkout failed ({}); falling back to codeload tarball", job.repo, last);
        self.tar_checkout(job, dest, env)
    }

    fn tar_checkout(&self, job: &Job, dest: &Path, env: &BTreeMap<String, String>) -> Result<String, BuildError> {
        let cmd = |a: &[&str]| -> Vec<String> { a.iter().map(|s| s.to_string()).collect() };
        if dest.exists() { let _ = fs::remove_dir_all(dest); }
        fs::create_dir_all(dest).map_err(|e| BuildError::new(format!("mkdir: {}", e)))?;
        let url = format!("https://codeload.github.com/{}/tar.gz/{}", job.repo, urlencoding::encode(&job.rf));
        run(&cmd(&["curl", "-4", "-fsSL", "--retry", "3", "--connect-timeout", "15",
                   "-o", "src.tar.gz", &url]), dest, env, None, 900, true)?;
        run(&cmd(&["tar", "-xzf", "src.tar.gz", "--strip-components=1"]), dest, env, None, 600, true)?;
        let _ = fs::remove_file(dest.join("src.tar.gz"));
        if fs::read_dir(dest).ok().and_then(|mut d| d.next()).is_none() {
            return Err(BuildError::new(format!("tarball checkout produced empty tree: {}", url)));
        }
        self.post_checkout(dest, job);
        let mut sha = job.sha.clone();
        if sha.is_empty() {
            if let Ok((data, code)) = self.gh.get(&format!("/repos/{}/commits/{}", job.repo, urlencoding::encode(&job.rf))) {
                if code == 200 { sha = data.and_then(|d| d.get("sha").and_then(|x| x.as_str()).map(String::from)).unwrap_or_default(); }
            }
        }
        tracing::info!("[{}] tarball checkout ok (sha={}, submodules NOT included)", job.repo, sha7(&sha));
        Ok(sha)
    }

    fn post_checkout(&self, dest: &Path, job: &Job) {
        // gradle wrapper -> CN mirror
        let mut gws: Vec<PathBuf> = vec![dest.join("gradle/wrapper/gradle-wrapper.properties")];
        for pat in ["*/gradle/wrapper/gradle-wrapper.properties", "*/*/gradle/wrapper/gradle-wrapper.properties"] {
            let full = dest.join(pat).to_string_lossy().to_string();
            if let Ok(g) = glob::glob(&full) { gws.extend(g.flatten()); }
        }
        for gw in gws {
            if let Ok(t) = fs::read_to_string(&gw) {
                let t2 = t.replace("https://services.gradle.org/distributions/",
                                   "https://mirrors.cloud.tencent.com/gradle/").replace("-all.zip", "-bin.zip");
                if t2 != t {
                    let _ = fs::write(&gw, &t2);
                    tracing::info!("[{}] gradle distributionUrl -> CN mirror ({})", job.repo, gw.display());
                }
            }
        }
        // re-apply learned adaptations
        let adapted = self.state.lock().unwrap().adapted.get(&job.repo).cloned().unwrap_or_default();
        if let Some(need) = adapted.get("gradle").and_then(|x| x.as_str()) {
            for gw in [dest.join("android/gradle/wrapper/gradle-wrapper.properties"),
                       dest.join("gradle/wrapper/gradle-wrapper.properties")] {
                if let Ok(t) = fs::read_to_string(&gw) {
                    let re = regex::Regex::new(r"gradle-([\d.]+)-(all|bin)\.zip").unwrap();
                    if let Some(c) = re.captures(&t) {
                        if ver_tuple(need) > ver_tuple(c.get(1).unwrap().as_str()) {
                            let t2 = re.replace_all(&t, format!("gradle-{}-bin.zip", need));
                            let _ = fs::write(&gw, t2.as_ref());
                            tracing::info!("[{}] pre-applied cached gradle bump {}", job.repo, need);
                        }
                    }
                }
            }
        }
        if let Some(need) = adapted.get("agp").and_then(|x| x.as_str()) {
            for sf in [dest.join("android/settings.gradle.kts"), dest.join("android/settings.gradle"),
                       dest.join("settings.gradle.kts"), dest.join("settings.gradle")] {
                if let Ok(t) = fs::read_to_string(&sf) {
                    let re = regex::Regex::new(r#"com\.android\.application"\)?\s+version\s+"([\d.]+)""#).unwrap();
                    if let Some(c) = re.captures(&t) {
                        if ver_tuple(need) > ver_tuple(c.get(1).unwrap().as_str()) {
                            let re2 = regex::Regex::new(r#"(com\.android\.application"\)?)\s+version\s+"[\d.]+""#).unwrap();
                            let t2 = re2.replace_all(&t, format!("$1 version \"{}\"", need));
                            let _ = fs::write(&sf, t2.as_ref());
                            tracing::info!("[{}] pre-applied cached AGP bump {}", job.repo, need);
                        }
                    }
                }
            }
        }
    }

    fn reuse_ci_build(self: &Arc<Self>, job: &Job, bid: u64, work: &Path, logfn: &LogFn) -> Result<bool, BuildError> {
        let repo = &job.repo;
        let (owner, name) = repo.split_once('/').unwrap_or((repo, repo));
        let ci_tag = format!("{}{}", TAG_PREFIX, sha7(&job.built_sha));
        let (data, code) = match self.gh.get(&format!("/repos/{}/releases/tags/{}", repo, urlencoding::encode(&ci_tag))) {
            Ok(x) => x,
            Err(e) => { logfn(&format!("reuse: {} lookup failed ({})", ci_tag, truncate(&e.to_string(), 80))); return Ok(false); }
        };
        if code != 200 || data.is_none() { logfn(&format!("reuse: no {} release -> full build", ci_tag)); return Ok(false); }
        let assets = data.unwrap().get("assets").and_then(|a| a.as_array().cloned()).unwrap_or_default();
        if assets.is_empty() { logfn(&format!("reuse: {} has no assets -> full build", ci_tag)); return Ok(false); }
        logfn(&format!("reuse: found {} with {} asset(s); copying instead of rebuilding", ci_tag, assets.len()));
        let a_dir = self.dir_arts.join(format!("{}__{}", owner, name)).join(bid.to_string());
        let _ = fs::create_dir_all(&a_dir);
        for a in &assets {
            let aname = a.get("name").and_then(|x| x.as_str()).unwrap_or("");
            let url = match a.get("url").and_then(|x| x.as_str()) { Some(u) => u, None => continue };
            let dest = a_dir.join(aname);
            if let Err(e) = self.gh.download_asset(url, &dest) {
                logfn(&format!("reuse: download failed ({}) -> full build", truncate(&e.to_string(), 90)));
                let _ = fs::remove_dir_all(&a_dir);
                return Ok(false);
            }
            let size = fs::metadata(&dest).map(|m| m.len()).unwrap_or(0);
            if let Some(ar) = self.active.lock().unwrap().as_mut() {
                ar.artifacts.push(crate::state::Artifact { name: dest.file_name().unwrap().to_string_lossy().to_string(), size });
            }
            logfn(&format!("artifact (reused): {} ({})", dest.file_name().unwrap().to_string_lossy(), fmt_size(size)));
        }
        self.publish_release(job, work, &a_dir, logfn)?;
        self.set_status(repo, job, bid, "success", &format!("reused {} ({} assets, no rebuild)", ci_tag, assets.len()));
        if let Some(ar) = self.active.lock().unwrap().as_mut() { ar.status = "success".into(); }
        logfn(&format!("release published from {} artifacts; duplicate build skipped", ci_tag));
        Ok(true)
    }

    fn requeue_retry(self: &Arc<Self>, job: &Job, retry: u32, desc: &str, logfn: &LogFn) {
        let mut nj = Job::new(&job.repo, &job.kind, &job.rf);
        nj.retries = retry;
        nj.sha = if job.sha.is_empty() { job.built_sha.clone() } else { job.sha.clone() };
        if nj.sha.is_empty() {
            nj.sha = self.state.lock().unwrap().repos.get(&job.repo)
                .and_then(|r| r.sha.clone()).unwrap_or_default();
        }
        if self.enqueue_inner(nj, false, false) {
            logfn(&format!("{}; re-queued for retry {}/2", desc, retry));
        } else {
            logfn(&format!("{}; retry {}/2 suppressed (already queued)", desc, retry));
        }
    }

    fn run_build(self: &Arc<Self>, job: &Job) -> Result<(), BuildError> {
        let repo = &job.repo;
        let (owner, name) = repo.split_once('/').unwrap_or((repo, repo));
        let mut rec;
        {
            let mut st = self.state.lock().unwrap();
            st.build_seq += 1;
            rec = BuildRecord {
                id: st.build_seq, repo: repo.clone(), kind: job.kind.clone(), rf: job.rf.clone(),
                sha: String::new(), status: "running".into(), ptype: String::new(),
                start: now(), end: None, duration: 0, error: String::new(),
                artifacts: vec![], log: String::new(), extra: Map::new(),
            };
            *self.active.lock().unwrap() = Some(rec.clone());
        }
        let bid = rec.id;
        let log_dir = self.dir_logs.join(format!("{}__{}", owner, name));
        let _ = fs::create_dir_all(&log_dir);
        let log_file = log_dir.join(format!("{}.log", bid));
        rec.log = log_file.strip_prefix(&self.workdir).unwrap_or(&log_file).to_string_lossy().to_string();
        self.state.lock().unwrap().builds.insert(0, rec.clone());

        // log writer sink
        let file = Arc::new(Mutex::new(fs::File::create(&log_file).ok()));
        let logfn: LogFn = {
            let f = file.clone();
            let r = repo.clone();
            Arc::new(move |msg: &str| {
                let stamp = hms();
                if let Some(g) = f.lock().unwrap().as_mut() {
                    use std::io::Write;
                    let _ = writeln!(g, "[{}] {}", stamp, msg);
                    let _ = g.flush();
                }
                tracing::info!("[{} #{}] {}", r, bid, msg);
            })
        };
        logfn(&format!("build started: {} {}", job.kind, job.rf));

        let env = self.build_env();
        let work = self.dir_work.join(format!("{}__{}", owner, name));
        let result = self.build_inner(job, bid, &work, &env, &logfn, &mut rec);
        if let Err(e) = result {
            rec.status = "failure".into();
            rec.error = e.to_string();
            logfn(&format!("BUILD FAILED: {}", e));
            self.set_status(repo, job, bid, "failure", &truncate(&e.to_string(), 140));
        }
        // finally
        rec.end = Some(now());
        rec.duration = (rec.end.unwrap() - rec.start) as u64;
        {
            let mut st = self.state.lock().unwrap();
            st.repos.entry(repo.clone()).or_default().last_build_at = rec.end.unwrap();
            st.builds.retain(|b| b.id != bid);
            st.builds.insert(0, rec.clone());
            st.builds.truncate(300);
        }
        self.save_state();
        *self.active.lock().unwrap() = None;
        self.prune(repo);
        tracing::info!("[{} #{}] build {} in {}s", repo, bid, rec.status, rec.duration);
        Ok(())
    }

    fn build_inner(self: &Arc<Self>, job: &Job, bid: u64, work: &Path,
                   env: &BTreeMap<String, String>, logfn: &LogFn,
                   rec: &mut BuildRecord) -> Result<(), BuildError> {
        let repo = &job.repo;
        let (owner, name) = repo.split_once('/').unwrap_or((repo, repo));
        let mut job2 = job.clone();
        // checkout with retries
        match self.checkout(&job2, work, env) {
            Ok(sha) => { job2.built_sha = sha.clone(); job2.sha = sha.clone(); rec.sha = sha.clone(); }
            Err(e) => {
                job2.retries += 1;
                if job2.retries <= 2 {
                    rec.status = "failure".into();
                    rec.error = format!("clone failed -> requeued (retry {}/2)", job2.retries);
                    self.set_status(repo, job, bid, "failure", &format!("clone failed; auto-retry {}/2 queued", job2.retries));
                    self.requeue_retry(job, job2.retries, "clone failed", logfn);
                    return Ok(());
                }
                return Err(e);
            }
        }
        logfn(&format!("checked out {} ({} {})", sha7(&job2.built_sha), job.kind, job.rf));

        // repo config
        let mut rcfg = Value::Null;
        let rp = work.join(".forgeci.json");
        if rp.exists() {
            match fs::read_to_string(&rp).ok().and_then(|s| serde_json::from_str(&s).ok()) {
                Some(v) => { rcfg = v; logfn(&format!(".forgeci.json loaded")); }
                None => logfn("WARNING: .forgeci.json parse error ignored"),
            }
        }
        job2.rcfg = rcfg.clone();
        if rcfg.get("skip") == Some(&Value::Bool(true)) {
            rec.status = "skipped".into();
            logfn("skipped by repo config");
            return Ok(());
        }
        // reuse ci build for tags
        if job.kind == "tag" && rcfg.get("no_reuse") != Some(&Value::Bool(true)) {
            match self.reuse_ci_build(&job2, bid, work, logfn) {
                Ok(true) => return Ok(()),
                Ok(false) => {},
                Err(e) => logfn(&format!("reuse failed ({})", truncate(&e.to_string(), 90))),
            }
        }
        // detect project
        let mut ptype = detect_project(work, &rcfg);
        let mut build_root = work.to_path_buf();
        if ptype == "unknown" && rcfg.is_null() {
            if let Ok(rd) = fs::read_dir(work) {
                for e in rd.flatten() {
                    if e.path().is_dir() && !e.file_name().to_string_lossy().starts_with('.') {
                        let sub = detect_project(&e.path(), &Value::Null);
                        if sub != "unknown" {
                            logfn(&format!("no manifest at repo root; building {}/ ({})",
                                e.file_name().to_string_lossy(), sub));
                            build_root = e.path(); ptype = sub;
                            break;
                        }
                    }
                }
            }
        }
        rec.ptype = ptype.clone();
        logfn(&format!("project type: {}", ptype));
        if ptype == "unknown" {
            return Err(BuildError::new("cannot detect project type (no pubspec.yaml/package.json/Cargo.toml/go.mod/pom.xml/gradle files); add a .forgeci.json with custom build commands"));
        }
        // extra env from repo config
        let mut env2 = env.clone();
        if let Some(em) = rcfg.get("env").and_then(|x| x.as_object()) {
            for (k, v) in em {
                let s = match v { Value::String(x) => x.clone(), _ => v.to_string() };
                env2.insert(k.clone(), s);
            }
        }
        // persistent cargo target dir
        let ctd = self.workdir.join("cargo-target").join(format!("{}__{}", owner, name));
        let _ = fs::create_dir_all(&ctd);
        env2.insert("CARGO_TARGET_DIR".into(), ctd.to_string_lossy().to_string());
        let timeout = rcfg.get("timeout").and_then(|x| x.as_u64()).unwrap_or(self.cfg.build_timeout);
        self.set_status(repo, job, bid, "pending", "building");

        let notes: Arc<Mutex<Map<String, Value>>> = Arc::new(Mutex::new(Map::new()));
        let note: NoteFn = {
            let n = notes.clone();
            Arc::new(move |m: Map<String, Value>| {
                if let Ok(mut g) = n.lock() { for (k, v) in m { g.insert(k, v); } }
            })
        };
        logfn(&format!("building {} project...", ptype));
        let t0 = now();
        let arts = {
            let n = notes.clone();
            let _ = &n;
            crate::builders::build(&ptype, &build_root, &env2, logfn, &rcfg, timeout, &note)
        };
        let arts = match arts {
            Ok(a) => a,
            Err(e) => {
                if net_fail(&e.to_string()) && job2.retries <= 2 {
                    job2.retries += 1;
                    rec.status = "failure".into();
                    rec.error = format!("transient -> requeued (retry {}/2)", job2.retries);
                    self.set_status(repo, job, bid, "failure", &format!("transient failure; auto-retry {}/2 queued", job2.retries));
                    self.requeue_retry(job, job2.retries, "transient build failure", logfn);
                    return Ok(());
                }
                return Err(e);
            }
        };
        let notes_map = notes.lock().unwrap().clone();
        if !notes_map.is_empty() {
            let mut st = self.state.lock().unwrap();
            let e = st.adapted.entry(repo.clone()).or_default();
            for (k, v) in notes_map { e.insert(k, v); }
        }
        let dur = (now() - t0) as u64;
        logfn(&format!("build finished in {}s, {} artifact(s)", dur, arts.len()));

        let a_dir = self.dir_arts.join(format!("{}__{}", owner, name)).join(bid.to_string());
        let _ = fs::create_dir_all(&a_dir);
        for a in &arts {
            let fname = a.file_name().unwrap().to_string_lossy().to_string();
            let dest = a_dir.join(&fname);
            let _ = fs::remove_file(&dest);
            if fs::rename(a, &dest).is_err() { let _ = fs::copy(a, &dest); }
            let size = fs::metadata(&dest).map(|m| m.len()).unwrap_or(0);
            rec.artifacts.push(crate::state::Artifact { name: fname.clone(), size });
            logfn(&format!("artifact: {} ({})", fname, fmt_size(size)));
        }
        if rec.artifacts.is_empty() { return Err(BuildError::new("build succeeded but produced no artifacts")); }
        self.publish_release(&job2, &build_root, &a_dir, logfn)?;
        self.set_status(repo, &job2, bid, "success", &format!("ok in {}s, {} artifacts", dur, rec.artifacts.len()));
        if !job2.built_sha.is_empty() {
            let mut st = self.state.lock().unwrap();
            let rs = st.repos.entry(repo.clone()).or_default();
            // Only fill/align with the built sha; never roll back a newer head
            // already observed by poll_cycle.
            if rs.sha.is_none() || rs.sha.as_deref() == Some(job.sha.as_str()) {
                rs.sha = Some(job2.built_sha.clone());
            }
        }
        rec.status = "success".into();
        Ok(())
    }

    fn publish_release(&self, job: &Job, work: &Path, a_dir: &Path, logfn: &LogFn) -> Result<(), BuildError> {
        let repo = &job.repo;
        let (owner, name) = repo.split_once('/').unwrap_or((repo, repo));
        let rel_cfg = job.rcfg.get("release").cloned().unwrap_or(Value::Null);
        let is_tag = job.kind == "tag";
        let (tag, prerelease, rel_name): (String, bool, String);
        if is_tag {
            tag = job.rf.clone();
            prerelease = rel_cfg.get("prerelease").and_then(|x| x.as_bool()).unwrap_or(false);
            rel_name = rel_cfg.get("name").and_then(|x| x.as_str()).unwrap_or(&format!("{} {}", name, tag)).to_string();
        } else {
            let mode = rel_cfg.get("tag").and_then(|x| x.as_str()).unwrap_or("auto");
            if mode == "auto" {
                tag = format!("{}{}", TAG_PREFIX, sha7(&job.built_sha));
            } else if mode == "version" {
                let ver = read_version(work).unwrap_or_else(|| "0.0.0".into());
                let mut t = format!("v{}", ver);
                if self.release_exists(repo, &t) { t = format!("v{}-{}", ver, sha7(&job.built_sha)); }
                tag = t;
            } else { tag = mode.to_string(); }
            prerelease = rel_cfg.get("prerelease").and_then(|x| x.as_bool()).unwrap_or(true);
            rel_name = rel_cfg.get("name").and_then(|x| x.as_str()).unwrap_or(&format!("{} {}", name, tag)).to_string();
        }
        let (message, author) = self.commit_info(repo, &job.built_sha);
        let first_line = message.lines().next().unwrap_or("");
        let hostname = std::process::Command::new("hostname").output().ok()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).unwrap_or_else(|| "localhost".into());
        let body = format!(
            "Automated build by **ForgeCI** on `{}`\n\n| | |\n|---|---|\n| commit | `{}` on `{}` |\n| author | @{} |\n| message | {} |\n| built at | {} |\n\n<details><summary>Full commit message</summary>\n\n```\n{}\n```\n\n</details>\n",
            hostname, sha7(&job.built_sha), job.rf, author, first_line, iso(Some(now())), message);

        let release = self.ensure_release(repo, &tag, &rel_name, &body, prerelease, &job.built_sha, is_tag, logfn)?;
        let mut assets: BTreeMap<String, u64> = BTreeMap::new();
        if let Some(arr) = release.get("assets").and_then(|a| a.as_array()) {
            for a in arr {
                if let (Some(n), Some(id)) = (a.get("name").and_then(|x| x.as_str()), a.get("id")) {
                    assets.insert(n.into(), id.as_u64().unwrap_or(0));
                }
            }
        }
        let mut n = 0;
        let mut paths: Vec<PathBuf> = fs::read_dir(a_dir).ok().into_iter().flatten().flatten().map(|e| e.path()).collect();
        paths.sort();
        for path in paths {
            let mut aname = path.file_name().unwrap().to_string_lossy().to_string();
            if !aname.starts_with(&name) {
                let newname = format!("{}-{}-{}", name, sha7(&job.built_sha), aname).replace(' ', "-");
                aname = newname;
            }
            if let Some(id) = assets.get(&aname) {
                logfn(&format!("replacing existing asset {}", aname));
                let _ = self.gh.delete(&format!("/repos/{}/releases/assets/{}", repo, id));
            }
            let size = fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
            logfn(&format!("uploading asset {} ({})", aname, fmt_size(size)));
            if let Some(url) = release.get("upload_url").and_then(|x| x.as_str()) {
                self.gh.upload_asset(url, &aname, &path)?;
            }
            n += 1;
        }
        logfn(&format!("release {} updated with {} asset(s): https://github.com/{}/releases/tag/{}",
            tag, n, repo, urlencoding::encode(&tag)));
        if !is_tag && rel_cfg.get("latest") == Some(&Value::Bool(true)) {
            self.rolling_latest(job, a_dir, logfn);
        }
        if !is_tag { self.prune_releases(repo, logfn); }
        let _ = owner;
        Ok(())
    }

    fn release_exists(&self, repo: &str, tag: &str) -> bool {
        matches!(self.gh.get(&format!("/repos/{}/releases/tags/{}", repo, urlencoding::encode(tag))),
            Ok((_, 200)))
    }

    fn ensure_release(&self, repo: &str, tag: &str, name: &str, body: &str, prerelease: bool,
                      sha: &str, is_tag: bool, logfn: &LogFn) -> Result<Value, BuildError> {
        let (data, code) = self.gh.get(&format!("/repos/{}/releases/tags/{}", repo, urlencoding::encode(tag)))?;
        if code == 200 {
            if let Some(d) = data {
                if is_tag { return Ok(d); }
                let id = d.get("id").map(|x| x.to_string()).unwrap_or_default();
                let _ = self.gh.patch_json(&format!("/repos/{}/releases/{}", repo, id), &json!({"body": body, "name": name}));
                logfn(&format!("reusing existing release {} (assets will be replaced)", tag));
                return Ok(d);
            }
        }
        let mut payload = json!({"tag_name": tag, "name": name, "body": body,
            "prerelease": prerelease, "draft": false});
        if !is_tag { payload["target_commitish"] = json!(sha); }
        let (rel, st) = self.gh.post_json(&format!("/repos/{}/releases", repo), &payload)?;
        if st != 201 && st != 200 {
            return Err(BuildError::new(format!("release creation failed (HTTP {})", st)));
        }
        logfn(&format!("release created: {} (prerelease={})", tag, prerelease));
        Ok(rel.unwrap_or(Value::Null))
    }

    fn rolling_latest(&self, job: &Job, a_dir: &Path, logfn: &LogFn) {
        let repo = &job.repo;
        let tag = format!("{}latest", TAG_PREFIX);
        if let Ok((data, code)) = self.gh.get(&format!("/repos/{}/releases/tags/{}", repo, tag)) {
            if code == 200 {
                if let Some(d) = data {
                    if let Some(id) = d.get("id").map(|x| x.to_string()) {
                        let _ = self.gh.delete(&format!("/repos/{}/releases/{}", repo, id));
                    }
                }
            }
        }
        let _ = self.gh.delete(&format!("/repos/{}/git/refs/tags/{}", repo, tag));
        let payload = json!({"tag_name": tag, "name": "latest (rolling)",
            "body": format!("Rolling latest build: `{}` ({})", sha7(&job.built_sha), job.rf),
            "prerelease": true, "draft": false, "target_commitish": job.built_sha});
        if let Ok((rel, st)) = self.gh.post_json(&format!("/repos/{}/releases", repo), &payload) {
            if st == 201 || st == 200 {
                if let Some(url) = rel.as_ref().and_then(|r| r.get("upload_url")).and_then(|x| x.as_str()) {
                    let mut paths: Vec<PathBuf> = fs::read_dir(a_dir).ok().into_iter().flatten().flatten().map(|e| e.path()).collect();
                    paths.sort();
                    for p in paths {
                        let _ = self.gh.upload_asset(url, &p.file_name().unwrap().to_string_lossy(), &p);
                    }
                }
                logfn("rolling ci-latest release updated");
            }
        }
    }

    fn prune_releases(&self, repo: &str, logfn: &LogFn) {
        let keep = self.cfg.release_keep;
        let (rels, code) = match self.gh.get(&format!("/repos/{}/releases?per_page=100", repo)) {
            Ok(x) => x, Err(_) => return,
        };
        if code != 200 { return; }
        let mut autos: Vec<(String, String, u64)> = Vec::new(); // (created_at, tag, id)
        if let Some(arr) = rels.and_then(|r| r.as_array().cloned()) {
            for r in arr {
                let t = r.get("tag_name").and_then(|x| x.as_str()).unwrap_or("").to_string();
                if t.starts_with(TAG_PREFIX) && t != format!("{}latest", TAG_PREFIX) {
                    autos.push((r.get("created_at").and_then(|x| x.as_str()).unwrap_or("").to_string(),
                                t, r.get("id").and_then(|x| x.as_u64()).unwrap_or(0)));
                }
            }
        }
        autos.sort_by(|a, b| b.0.cmp(&a.0));
        for (_, tag, id) in autos.into_iter().skip(keep) {
            logfn(&format!("pruning old auto release {}", tag));
            let _ = self.gh.delete(&format!("/repos/{}/releases/{}", repo, id));
            let _ = self.gh.delete(&format!("/repos/{}/git/refs/tags/{}", repo, urlencoding::encode(&tag)));
        }
    }

    fn prune(&self, repo: &str) {
        let (owner, name) = repo.split_once('/').unwrap_or((repo, repo));
        let keep = self.cfg.keep_builds.max(1);
        let base = self.dir_arts.join(format!("{}__{}", owner, name));
        if let Ok(rd) = fs::read_dir(&base) {
            let mut dirs: Vec<(u64, PathBuf)> = rd.flatten()
                .filter(|e| e.path().is_dir())
                .map(|e| (e.file_name().to_string_lossy().parse::<u64>().unwrap_or(0), e.path()))
                .collect();
            dirs.sort_by(|a, b| b.0.cmp(&a.0));
            for (_, d) in dirs.into_iter().skip(keep) { let _ = fs::remove_dir_all(d); }
        }
        let log_base = self.dir_logs.join(format!("{}__{}", owner, name));
        if let Ok(rd) = fs::read_dir(&log_base) {
            let mut logs: Vec<(u64, PathBuf)> = rd.flatten()
                .filter(|e| e.path().extension().and_then(|x| x.to_str()) == Some("log"))
                .map(|e| (e.file_name().to_string_lossy().trim_end_matches(".log").parse::<u64>().unwrap_or(0), e.path()))
                .collect();
            logs.sort_by(|a, b| b.0.cmp(&a.0));
            for (_, p) in logs.into_iter().skip(keep * 4) { let _ = fs::remove_file(p); }
        }
    }
}

fn truncate(s: &str, n: usize) -> String { s.chars().take(n).collect() }

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU64;

    static SEQ: AtomicU64 = AtomicU64::new(0);

    fn test_fc() -> (Arc<ForgeCI>, PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "forgeci-dedup-{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::SeqCst)));
        let mut cfg = Config::default();
        cfg.token = "test-token".into();
        cfg.workdir = dir.to_string_lossy().to_string();
        cfg.discover.mode = "manual".into();
        cfg.repos = vec!["o/r".into()];
        (ForgeCI::new(cfg).unwrap(), dir)
    }

    fn job(sha: &str) -> Job {
        let mut j = Job::new("o/r", "branch", "main");
        j.sha = sha.into();
        j
    }

    #[test]
    fn same_commit_is_never_enqueued_twice() {
        let (fc, dir) = test_fc();
        let sha = "a".repeat(40);
        assert!(fc.enqueue(job(&sha)));
        assert!(!fc.enqueue(job(&sha)));
        assert_eq!(fc.jobs.lock().unwrap().len(), 1);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn pending_older_commit_is_replaced_not_duplicated() {
        let (fc, dir) = test_fc();
        let a = "a".repeat(40);
        let b = "b".repeat(40);
        assert!(fc.enqueue(job(&a)));
        assert!(fc.enqueue(job(&b)));
        let jobs = fc.jobs.lock().unwrap();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].sha, b);
        drop(jobs);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn inflight_commit_blocks_duplicate_and_force_overrides() {
        let (fc, dir) = test_fc();
        let sha = "c".repeat(40);
        let j = job(&sha);
        fc.inflight.lock().unwrap().insert(j.dedup_key());
        assert!(!fc.enqueue(job(&sha)));
        assert!(fc.jobs.lock().unwrap().is_empty());
        assert!(fc.enqueue_force(job(&sha)));
        assert_eq!(fc.jobs.lock().unwrap().len(), 1);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn restore_skips_interrupted_running_jobs() {
        let dir = std::env::temp_dir().join(format!(
            "forgeci-restore-{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::SeqCst)));
        let mut cfg = Config::default();
        cfg.token = "test-token".into();
        cfg.workdir = dir.to_string_lossy().to_string();
        cfg.repos = vec!["o/r".into()];
        let mut st = State::default();
        st.pending_jobs.push(crate::state::PendingJob {
            uid: 1, repo: "o/r".into(), kind: "branch".into(), rf: "main".into(),
            queued_at: now(), retries: 0, running: true, sha: "d".repeat(40),
        });
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("state.json"), serde_json::to_string_pretty(&st).unwrap()).unwrap();
        let fc = ForgeCI::new(cfg).unwrap();
        assert!(fc.jobs.lock().unwrap().is_empty(), "interrupted running job must not re-run");
        let _ = fs::remove_dir_all(dir);
    }
}
