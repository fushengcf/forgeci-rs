//! State data structures — serde layout is intentionally identical to the
//! Python version's state.json so existing state files load unchanged.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct RepoState {
    #[serde(default)]
    pub meta: Option<Map<String, Value>>,
    #[serde(default)]
    pub meta_at: f64,
    #[serde(default)]
    pub sha: Option<String>,
    #[serde(default)]
    pub tags_seen: Option<Vec<String>>,
    #[serde(default)]
    pub last_build_at: f64,
    #[serde(default)]
    pub tag_sha: Option<String>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Artifact {
    pub name: String,
    pub size: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct BuildRecord {
    #[serde(default)] pub id: u64,
    #[serde(default)] pub repo: String,
    #[serde(default)] pub kind: String,
    #[serde(default, rename = "ref")] pub rf: String,
    #[serde(default)] pub sha: String,
    #[serde(default)] pub status: String,
    #[serde(default, rename = "type")] pub ptype: String,
    #[serde(default)] pub start: f64,
    #[serde(default)] pub end: Option<f64>,
    #[serde(default)] pub duration: u64,
    #[serde(default)] pub error: String,
    #[serde(default)] pub artifacts: Vec<Artifact>,
    #[serde(default)] pub log: String,
    #[serde(flatten)] pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct PendingJob {
    #[serde(default)] pub uid: u64,
    #[serde(default)] pub repo: String,
    #[serde(default)] pub kind: String,
    #[serde(default, rename = "ref")] pub rf: String,
    #[serde(default)] pub queued_at: f64,
    #[serde(default)] pub retries: u32,
    #[serde(default)] pub running: bool,
    #[serde(default)] pub sha: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct State {
    #[serde(default)] pub repos: BTreeMap<String, RepoState>,
    #[serde(default)] pub builds: Vec<BuildRecord>,
    #[serde(default)] pub build_seq: u64,
    #[serde(default)] pub job_uid: u64,
    #[serde(default)] pub pending_jobs: Vec<PendingJob>,
    #[serde(default)] pub auto_enabled: BTreeMap<String, bool>,
    #[serde(default)] pub adapted: BTreeMap<String, Map<String, Value>>,
    #[serde(flatten)] pub extra: Map<String, Value>,
}
impl Default for State {
    fn default() -> Self {
        Self {
            repos: BTreeMap::new(), builds: vec![], build_seq: 0, job_uid: 0,
            pending_jobs: vec![], auto_enabled: BTreeMap::new(), adapted: BTreeMap::new(),
            extra: Map::new(),
        }
    }
}

/// Runtime job (not serialized directly; converted to/from PendingJob).
#[derive(Debug, Clone)]
pub struct Job {
    pub repo: String,
    pub kind: String,     // "branch" | "tag"
    pub rf: String,       // branch/tag name
    pub uid: u64,
    pub queued_at: f64,
    pub retries: u32,
    pub rcfg: Value,
    pub sha: String,
    pub built_sha: String,
    #[allow(dead_code)]
    pub bid: u64,
}

impl Job {
    pub fn new(repo: &str, kind: &str, rf: &str) -> Self {
        Self {
            repo: repo.into(), kind: kind.into(), rf: rf.into(),
            uid: 0, queued_at: 0.0, retries: 0, rcfg: Value::Null,
            sha: String::new(), built_sha: String::new(), bid: 0,
        }
    }
    pub fn key(&self) -> (String, String, String) {
        (self.repo.clone(), self.kind.clone(), self.rf.clone())
    }
    /// Identity of a single concrete build: same repo/ref at a different commit
    /// is a different build and is allowed to queue behind the running one.
    pub fn dedup_key(&self) -> (String, String, String, String) {
        (self.repo.clone(), self.kind.clone(), self.rf.clone(), self.sha.clone())
    }
    pub fn to_pending(&self, running: bool) -> PendingJob {
        PendingJob {
            uid: self.uid, repo: self.repo.clone(), kind: self.kind.clone(),
            rf: self.rf.clone(), queued_at: self.queued_at, retries: self.retries,
            running, sha: self.sha.clone(),
        }
    }
}
