//! Web dashboard + JSON API, ported to axum. URLs, tokens and response shapes
//! match the Python version.

use crate::service::ForgeCI;
use crate::state::{BuildRecord, Job};
use crate::util::{fmt_size, iso, sha7};
use axum::extract::{Query, RawQuery, State};
use axum::http::{header, StatusCode};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::sync::Arc;

pub fn router(fc: Arc<ForgeCI>) -> Router {
    Router::new()
        .route("/", get(dashboard))
        .route("/api/status", get(api_status))
        .route("/api/refresh", get(api_refresh))
        .route("/api/log", get(api_log))
        .route("/build/:bid", get(build_page))
        .route("/artifact/*path", get(artifact))
        .route("/api/trigger", post(trigger))
        .route("/api/build", post(build))
        .route("/api/toggle", post(toggle))
        .route("/api/queue/cancel", post(queue_cancel))
        .route("/api/reorder", post(reorder))
        .with_state(fc)
}

fn qget(q: &HashMap<String, String>, k: &str) -> String { q.get(k).cloned().unwrap_or_default() }
fn valid_repo(s: &str) -> bool {
    let re = regex::Regex::new(r"^[\w.\-]+/[\w.\-]+$").unwrap();
    re.is_match(s)
}

async fn api_status(State(fc): State<Arc<ForgeCI>>) -> Json<Value> {
    let active = fc.active.lock().unwrap().clone().map(|r| serde_json::to_value(&r).unwrap_or(Value::Null));
    let pending: Vec<Value> = fc.jobs.lock().unwrap().iter().map(|j| json!({
        "uid": j.uid, "repo": j.repo, "kind": j.kind, "ref": j.rf,
        "queued_at": iso(Some(j.queued_at)),
    })).collect();
    let discovered = fc.discovered.lock().unwrap().clone();
    let auto: Map<String, Value> = {
        let st = fc.state.lock().unwrap();
        discovered.iter().map(|r| (r.clone(), json!(st.auto_enabled.get(r).copied().unwrap_or(true)))).collect()
    };
    let last_builds: Vec<Value> = fc.state.lock().unwrap().builds.iter().take(20)
        .map(|b| serde_json::to_value(b).unwrap_or(Value::Null)).collect();
    Json(json!({
        "service": "forgeci", "time": iso(Some(crate::util::now())),
        "rate_remaining": fc.gh.rate_remaining(),
        "active": active, "queue": pending.len(), "pending": pending,
        "auto": auto, "repos": discovered, "last_builds": last_builds,
    }))
}

async fn dashboard(State(fc): State<Arc<ForgeCI>>, Query(q): Query<HashMap<String, String>>) -> Html<String> {
    let page = qget(&q, "page").parse::<usize>().unwrap_or(1).max(1);
    Html(render_dashboard(&fc, page))
}

async fn api_refresh(State(fc): State<Arc<ForgeCI>>, Query(q): Query<HashMap<String, String>>) -> Json<Value> {
    let page = qget(&q, "page").parse::<usize>().unwrap_or(1).max(1);
    let repo = qget(&q, "repo");
    let since = qget(&q, "since");
    let until = qget(&q, "until");
    Json(json!({
        "active": active_block_html(&fc),
        "queue": queue_block_html(&fc),
        "builds": builds_fragment(&fc, page, &repo, &since, &until),
    }))
}

async fn build_page(State(fc): State<Arc<ForgeCI>>, axum::extract::Path(bid): axum::extract::Path<u64>) -> Html<String> {
    Html(render_build(&fc, bid))
}

/// Incremental log tail: returns only bytes after `offset`, UTF-8 aligned, so
/// the build page can append DOM nodes without ever reloading the page.
async fn api_log(State(fc): State<Arc<ForgeCI>>, Query(q): Query<HashMap<String, String>>) -> Response {
    let bid = qget(&q, "bid").parse::<u64>().unwrap_or(0);
    let offset = qget(&q, "offset").parse::<usize>().unwrap_or(0);
    let rec = {
        let st = fc.state.lock().unwrap();
        st.builds.iter().find(|b| b.id == bid).cloned()
    }.or_else(|| fc.active.lock().unwrap().clone().filter(|r| r.id == bid));
    let Some(rec) = rec else { return (StatusCode::NOT_FOUND, "build not found").into_response() };
    let data = std::fs::read(fc.workdir.join(&rec.log)).unwrap_or_default();
    let (text, end) = log_chunk(&data, offset, 256 * 1024);
    Json(json!({
        "text": text,
        "offset": end,
        "done": rec.status != "running",
    })).into_response()
}

/// Return the UTF-8-aligned slice starting at `offset` and the next offset.
fn log_chunk(data: &[u8], offset: usize, max: usize) -> (String, usize) {
    let mut off = offset.min(data.len());
    while off < data.len() && (data[off] & 0xC0) == 0x80 { off += 1; }
    let mut end = off.saturating_add(max).min(data.len());
    while end > off && end < data.len() && (data[end] & 0xC0) == 0x80 { end -= 1; }
    (String::from_utf8_lossy(&data[off..end]).to_string(), end)
}

async fn artifact(State(fc): State<Arc<ForgeCI>>, axum::extract::Path(path): axum::extract::Path<String>) -> Response {
    // path = "<bid>/<filename...>"
    let mut it = path.splitn(2, '/');
    let bid = it.next().and_then(|x| x.parse::<u64>().ok());
    let fname = it.next().unwrap_or("");
    let Some(bid) = bid else { return (StatusCode::NOT_FOUND, "not found").into_response() };
    let rec = fc.state.lock().unwrap().builds.iter().find(|b| b.id == bid).cloned();
    let Some(rec) = rec else { return (StatusCode::NOT_FOUND, "not found").into_response() };
    let base = fc.dir_arts.join(rec.repo.replace('/', "__")).join(bid.to_string()).canonicalize().unwrap_or_default();
    let p = base.join(fname).canonicalize().unwrap_or_default();
    if !p.starts_with(&base) || !p.is_file() { return (StatusCode::NOT_FOUND, "not found").into_response(); }
    let bytes = match std::fs::read(&p) { Ok(b) => b, Err(_) => return (StatusCode::NOT_FOUND, "not found").into_response() };
    let ct = guess_ct(&p);
    let mut resp = Response::new(axum::body::Body::from(bytes));
    resp.headers_mut().insert(header::CONTENT_TYPE, ct.parse().unwrap());
    resp
}

fn guess_ct(p: &std::path::Path) -> String {
    match p.extension().and_then(|x| x.to_str()) {
        Some("apk") => "application/vnd.android.package-archive",
        Some("zip") => "application/zip",
        Some("exe") => "application/octet-stream",
        Some("html") => "text/html",
        Some("txt" | "log" | "json") => "text/plain",
        _ => "application/octet-stream",
    }.into()
}

async fn trigger(State(fc): State<Arc<ForgeCI>>, RawQuery(raw): RawQuery) -> Response {
    let raw = raw.as_deref().unwrap_or("");
    if !auth(&fc, raw) { return (StatusCode::FORBIDDEN, "bad token").into_response(); }
    fc.notify_wake();
    (StatusCode::OK, "poll triggered\n").into_response()
}

async fn build(State(fc): State<Arc<ForgeCI>>, RawQuery(raw): RawQuery) -> Response {
    let raw = raw.as_deref().unwrap_or("");
    if !auth(&fc, raw) { return (StatusCode::FORBIDDEN, "bad token").into_response(); }
    let q = parse_qs(raw);
    let repo = qget(&q, "repo");
    if !valid_repo(&repo) { return (StatusCode::BAD_REQUEST, "repo must be owner/name").into_response(); }
    let kind = { let k = qget(&q, "kind"); if k.is_empty() { "branch".into() } else { k } };
    let rf = {
        let mut r = qget(&q, "ref");
        if r.is_empty() {
            let st = fc.state.lock().unwrap();
            r = st.repos.get(&repo).and_then(|x| x.meta.as_ref())
                .and_then(|m| m.get("default_branch")).and_then(|x| x.as_str())
                .unwrap_or("main").to_string();
        }
        r
    };
    let force = qget(&q, "force") == "1";
    let mut job = Job::new(&repo, &kind, &rf);
    job.sha = qget(&q, "sha");
    if job.sha.is_empty() {
        job.sha = fc.state.lock().unwrap().repos.get(&repo)
            .and_then(|r| r.sha.clone()).unwrap_or_default();
    }
    let ok = if force { fc.enqueue_force(job) } else { fc.enqueue(job) };
    let msg = if ok { format!("queued {} {} {}\n", repo, kind, rf) }
              else { format!("duplicate build suppressed for {} {} {}\n", repo, kind, rf) };
    (StatusCode::OK, msg).into_response()
}

async fn toggle(State(fc): State<Arc<ForgeCI>>, RawQuery(raw): RawQuery) -> Response {
    let raw = raw.as_deref().unwrap_or("");
    if !auth(&fc, raw) { return (StatusCode::FORBIDDEN, "bad token").into_response(); }
    let q = parse_qs(raw);
    let repo = qget(&q, "repo");
    if !valid_repo(&repo) { return (StatusCode::BAD_REQUEST, "repo must be owner/name").into_response(); }
    let on = qget(&q, "on");
    let val = on != "0";
    fc.state.lock().unwrap().auto_enabled.insert(repo.clone(), val);
    fc.save_state();
    (StatusCode::OK, format!("{} auto-build {}\n", repo, if val { "enabled" } else { "disabled" })).into_response()
}

async fn queue_cancel(State(fc): State<Arc<ForgeCI>>, RawQuery(raw): RawQuery) -> Response {
    let raw = raw.as_deref().unwrap_or("");
    if !auth(&fc, raw) { return (StatusCode::FORBIDDEN, "bad token").into_response(); }
    let q = parse_qs(raw);
    let uid = qget(&q, "uid").parse::<u64>().unwrap_or(0);
    let removed = {
        let mut jobs = fc.jobs.lock().unwrap();
        if let Some(i) = jobs.iter().position(|j| j.uid == uid) {
            let j = jobs.remove(i);
            fc.queued.lock().unwrap().remove(&j.key());
            fc.persist_queue_public(&jobs);
            true
        } else { false }
    };
    fc.save_state();
    (StatusCode::OK, if removed { format!("cancelled #{}\n", uid) } else { format!("#{} not pending\n", uid) }).into_response()
}

async fn reorder(State(fc): State<Arc<ForgeCI>>, RawQuery(raw): RawQuery) -> Response {
    let raw = raw.as_deref().unwrap_or("");
    if !auth(&fc, raw) { return (StatusCode::FORBIDDEN, "bad token").into_response(); }
    // collect every uid=N pair in order (repeated key)
    let uids: Vec<u64> = raw.split('&').filter_map(|p| {
        let (k, v) = p.split_once('=')?;
        if percent_decode(k) == "uid" { v.parse().ok() } else { None }
    }).collect();
    let order = {
        let mut jobs = fc.jobs.lock().unwrap();
        let set: std::collections::HashSet<u64> = uids.iter().copied().collect();
        let mut by_uid: HashMap<u64, Job> = jobs.iter().map(|j| (j.uid, j.clone())).collect();
        let mut new_list: Vec<Job> = uids.iter().filter_map(|u| by_uid.remove(u)).collect();
        new_list.extend(jobs.iter().filter(|j| !set.contains(&j.uid)).cloned());
        *jobs = new_list;
        fc.persist_queue_public(&jobs);
        jobs.iter().map(|j| j.repo.split('/').last().unwrap_or("").to_string()).collect::<Vec<_>>()
    };
    fc.save_state();
    (StatusCode::OK, format!("order: {}\n", order.join(" -> "))).into_response()
}

fn parse_qs(raw: &str) -> HashMap<String, String> {
    let mut out = HashMap::new();
    for pair in raw.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            out.insert(percent_decode(k), percent_decode(v));
        } else if !pair.is_empty() {
            out.insert(percent_decode(pair), String::new());
        }
    }
    out
}
fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let (Some(h), Some(l)) = (hex(b[i+1]), hex(b[i+2])) {
                out.push(h * 16 + l); i += 3; continue;
            }
        }
        if b[i] == b'+' { out.push(b' '); } else { out.push(b[i]); }
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}
fn hex(c: u8) -> Option<u8> {
    match c { b'0'..=b'9' => Some(c - b'0'), b'a'..=b'f' => Some(c - b'a' + 10), b'A'..=b'F' => Some(c - b'A' + 10), _ => None }
}
fn auth(fc: &Arc<ForgeCI>, raw: &str) -> bool {
    let q = parse_qs(raw);
    qget(&q, "token") == fc.cfg.web.token
}

// ------------------------------ rendering ------------------------------

fn status_pill(status: &str) -> String {
    let cls = match status { "success" => "ok", "failure" => "fail", "running" => "run", "skipped" => "skip", _ => "pend" };
    format!("<span class='pill {}'>{}</span>", cls, status)
}

fn active_block_html(fc: &Arc<ForgeCI>) -> String {
    let active = fc.active.lock().unwrap().clone();
    match active {
        None => String::new(),
        Some(a) => format!("<h2>正在构建</h2><div class='card'><b>#{} {}</b> {} <code>{}</code> {} <a href='/build/{}'>日志 →</a></div>",
            a.id, a.repo, a.kind, a.rf, status_pill("running"), a.id),
    }
}

fn queue_block_html(fc: &Arc<ForgeCI>) -> String {
    let pend = fc.jobs.lock().unwrap().clone();
    let mut items = String::new();
    for (i, j) in pend.iter().enumerate() {
        let cls = if i == 0 { " class='next'" } else { "" };
        items.push_str(&format!("<li{} draggable='true' data-uid='{}'><span class='qno'>{}</span><b>{}</b><code>{} {}</code><span class='muted'>{}</span><button class='mini' onclick=\"cancelJob({},this)\">✕</button></li>",
            cls, j.uid, i + 1, j.repo, j.kind, j.rf, iso(Some(j.queued_at)), j.uid));
    }
    format!("<h2>构建队列 ({})</h2><div class='muted'>拖动排序 · 同一项目的新构建会替换旧排队 · ✕ 取消该任务</div><ul id='queue'>{}</ul>",
        pend.len(), if items.is_empty() { "<li>队列为空</li>".into() } else { items })
}

fn builds_fragment(fc: &Arc<ForgeCI>, page: usize, repo: &str, since: &str, until: &str) -> String {
    const PAGE_SIZE: usize = 20;
    let all = fc.state.lock().unwrap().builds.clone();
    let total_all = all.len();
    let mut builds = all.clone();
    if !repo.is_empty() { builds.retain(|b| b.repo == repo); }
    if !since.is_empty() {
        if let Some(ts) = parse_ymd(since) { builds.retain(|b| b.start >= ts); }
    }
    if !until.is_empty() {
        if let Some(ts) = parse_ymd(until) { builds.retain(|b| b.start <= ts + 86399.0); }
    }
    let total = builds.len();
    let pages = ((total + PAGE_SIZE - 1) / PAGE_SIZE).max(1);
    let page = page.clamp(1, pages);
    let seg: Vec<&BuildRecord> = builds.iter().skip((page - 1) * PAGE_SIZE).take(PAGE_SIZE).collect();
    let mut rows = String::new();
    for b in seg {
        let st = fc.state.lock().unwrap();
        let gh = st.repos.get(&b.repo).and_then(|r| r.meta.as_ref())
            .and_then(|m| m.get("html_url")).and_then(|x| x.as_str())
            .unwrap_or(&format!("https://github.com/{}", b.repo)).to_string();
        drop(st);
        rows.push_str(&format!("<tr><td><a href='/build/{}'>#{}</a></td><td><a href='{}'>{}</a></td><td><code>{}</code></td><td>{}</td><td><a href='/build/{}'>{}</a></td><td>{}s</td><td>{}</td></tr>",
            b.id, b.id, gh, b.repo, b.rf, b.ptype, b.id, status_pill(&b.status), b.duration, iso(Some(b.start))));
    }
    let prev = if page > 1 { format!("<span class='mini pg' data-page='{}'>← 上一页</span>", page - 1) }
               else { "<span class='mini muted'>← 上一页</span>".into() };
    let nxt = if page < pages { format!("<span class='mini pg' data-page='{}'>下一页 →</span>", page + 1) }
              else { "<span class='mini muted'>下一页 →</span>".into() };
    let suffix = if total != total_all { format!("（筛选自 {}）", total_all) } else { String::new() };
    format!("<table><tr><th>#</th><th>repo</th><th>ref</th><th>type</th><th>status</th><th>took</th><th>started</th></tr>{}</table><div style='display:flex;gap:10px;align-items:center;margin-top:10px'>{}<span class='muted'>第 {} / {} 页 · 共 {} 条{}</span>{}<input id='pj' type='number' min='1' max='{}' value='{}' style='width:64px;background:#161b22;color:#c9d1d9;border:1px solid #30363d;border-radius:6px;padding:4px 8px'><button class='mini' data-jump='1'>跳转</button></div>",
        if rows.is_empty() { "<tr><td colspan=7 class=muted>无匹配的构建</td></tr>".into() } else { rows },
        prev, page, pages, total, suffix, nxt, pages, page)
}

fn parse_ymd(s: &str) -> Option<f64> {
    let p: Vec<i64> = s.split('-').filter_map(|x| x.parse().ok()).collect();
    if p.len() != 3 { return None; }
    Some(chrono::NaiveDate::from_ymd_opt(p[0] as i32, p[1] as u32, p[2] as u32)
        .and_then(|d| d.and_hms_opt(0, 0, 0))
        .map(|dt| dt.and_utc().timestamp() as f64).unwrap_or(0.0))
}

fn render_dashboard(fc: &Arc<ForgeCI>, page: usize) -> String {
    let wtoken = fc.cfg.web.token.clone();
    let discovered = fc.discovered.lock().unwrap().clone();
    let st = fc.state.lock().unwrap();
    let mut rows = String::new();
    for full in &discovered {
        let rs = st.repos.get(full);
        let meta = rs.and_then(|r| r.meta.as_ref()).cloned().unwrap_or_default();
        let last = st.builds.iter().find(|b| &b.repo == full);
        let lastcell = match last {
            None => "<span class='muted'>no builds yet</span>".into(),
            Some(b) => format!("<a href='/build/{}' title='查看日志'>{}</a> <a href='/build/{}'>#{}</a> <span class='muted'>{}</span>",
                b.id, status_pill(&b.status), b.id, b.id, iso(Some(b.start))),
        };
        let ghlink = meta.get("html_url").and_then(|x| x.as_str()).unwrap_or(&format!("https://github.com/{}", full)).to_string();
        let private = meta.get("private").and_then(|x| x.as_bool()).unwrap_or(false);
        let branch = meta.get("default_branch").and_then(|x| x.as_str()).unwrap_or("?");
        let auto = st.auto_enabled.get(full).copied().unwrap_or(true);
        let controls = if wtoken.is_empty() { String::new() } else {
            format!("<button class='mini' onclick=\"toggleRepo('{}',{},this)\">自动:{}</button> <button class='mini' onclick=\"buildRepo('{}',this)\">▶ 构建</button>",
                full, if auto { "true" } else { "false" }, if auto { "开" } else { "关" }, full)
        };
        rows.push_str(&format!("<tr><td><a href='{}'>{}</a><br><span class='muted'>{} · {}</span></td><td>{}</td><td>{}</td></tr>",
            ghlink, full, if private { "private" } else { "public" }, branch, controls, lastcell));
    }
    drop(st);
    let filter_bar = format!("<div style='display:flex;gap:8px;align-items:center;flex-wrap:wrap;margin:8px 0'><select id='f-repo' class='mini'><option value=''>全部项目</option>{}</select><span class='dp-field' id='dp-from' data-which='from'>📅 从: 全部</span><span class='dp-arrow muted'>→</span><span class='dp-field' id='dp-to' data-which='to'>到: 全部</span><span class='dp-chip' data-p='today'>今天</span><span class='dp-chip' data-p='7'>近7天</span><span class='dp-chip' data-p='30'>近30天</span><span class='dp-chip' data-p='all'>全部</span><input type='hidden' id='f-from'><input type='hidden' id='f-to'><button class='mini' id='f-apply'>筛选</button><button class='mini' id='f-clear'>清除</button></div>",
        discovered.iter().map(|r| format!("<option value='{}'>{}</option>", r, r)).collect::<Vec<_>>().join(""));
    let trigger = if wtoken.is_empty() { String::new() } else { "<button onclick=\"act('/api/trigger',this)\">立即轮询</button>".into() };
    let body = format!("<div id='sec-active'>{}</div><div id='sec-queue'>{}</div><h2>仓库 ({})</h2><div class='muted'>自动:开 = 推送/打 tag 后自动构建（可点击切换）；▶ 构建 = 手动立即构建</div><table><tr><th>仓库</th><th>操作</th><th>最近构建</th></tr>{}</table><h2>最近构建</h2>{}<div id='sec-builds'>{}</div>{}",
        active_block_html(fc), queue_block_html(fc), discovered.len(),
        if rows.is_empty() { "<tr><td colspan=3 class=muted>none</td></tr>".into() } else { rows },
        filter_bar, builds_fragment(fc, page, "", "", ""), trigger);
    if wtoken.is_empty() {
        page_html("dashboard", &body, Some(15))
    } else {
        let js = JS.replace("__TOKEN__", &wtoken);
        page_html("dashboard", &format!("{}{}", body, js), None)
    }
}

fn render_build(fc: &Arc<ForgeCI>, bid: u64) -> String {
    let rec = {
        let st = fc.state.lock().unwrap();
        st.builds.iter().find(|b| b.id == bid).cloned()
    }.or_else(|| fc.active.lock().unwrap().clone().filter(|r| r.id == bid));
    let Some(rec) = rec else { return page_html(&bid.to_string(), "<p>build not found (maybe pruned)</p>", None) };
    let log_file = fc.workdir.join(&rec.log);
    let mut tail = String::new();
    let mut file_len = 0usize;
    if log_file.is_file() {
        let data = std::fs::read(&log_file).unwrap_or_default();
        file_len = data.len();
        let mut start = data.len().saturating_sub(400_000);
        while start < data.len() && (data[start] & 0xC0) == 0x80 { start += 1; }
        tail = String::from_utf8_lossy(&data[start..]).to_string();
    }
    let mut arts = String::new();
    for a in &rec.artifacts {
        arts.push_str(&format!("<li><a href='/artifact/{}/{}'>{}</a> ({}) </li>",
            bid, urlencoding::encode(&a.name), a.name, fmt_size(a.size)));
    }
    let running = rec.status == "running";
    let body = format!("<h2>#{} {} <code>{}</code> {}</h2><div class='muted'>type={} · commit <code>{}</code> · {}s · {} · <a href='https://github.com/{}'>github</a></div>{}{}{}<pre id='log' data-offset='{}'>{}</pre>{}",
        rec.id, rec.repo, rec.rf, status_pill(&rec.status), rec.ptype, sha7(&rec.sha), rec.duration,
        iso(Some(rec.start)), rec.repo,
        if rec.error.is_empty() { String::new() } else { format!("<p class='fail'>{}</p>", rec.error) },
        if arts.is_empty() { String::new() } else { format!("<h2>Artifacts</h2><ul>{}</ul>", arts) },
        if running { "<h2>实时日志</h2><div class='muted' id='live-hint'>增量追加 · 每 2 秒拉取新日志 · <a href='#'>手动刷新</a></div>" } else { "<h2>日志</h2>" },
        file_len,
        html_escape(&tail),
        if running { LIVE_LOG_JS.replace("__BID__", &bid.to_string()) } else { String::new() });
    page_html(&format!("#{} {}", bid, rec.repo), &body, None)
}

/// Appends only new log bytes as DOM nodes. Never reloads the page and never
/// rewrites innerHTML: when the log container is at the bottom it stays pinned
/// to the newest line; when the user scrolled up, scrollTop is left untouched.
const LIVE_LOG_JS: &str = r#"
<script>
(function(){
  var pre=document.getElementById('log'), bid=__BID__, done=false;
  function atBottom(){
    return pre.scrollTop + pre.clientHeight >= pre.scrollHeight - 12;
  }
  function poll(){
    if(done) return;
    fetch('/api/log?bid='+bid+'&offset='+encodeURIComponent(pre.dataset.offset||'0'))
      .then(function(r){ if(!r.ok) throw new Error('HTTP '+r.status); return r.json(); })
      .then(function(d){
        if(typeof d.offset==='number') pre.dataset.offset=String(d.offset);
        if(d.text){
          var stick=atBottom();
          var node=document.createElement('span');
          node.textContent=d.text;
          pre.appendChild(node);
          if(stick) pre.scrollTop=pre.scrollHeight;
        }
        if(d.done){
          done=true;
          var hint=document.getElementById('live-hint');
          if(hint) hint.textContent='构建已结束 · 刷新页面查看完整结果';
        }
      })
      .catch(function(e){console.log(e);})
      .finally(function(){ if(!done) setTimeout(poll,2000); });
  }
  setTimeout(function(){ pre.scrollTop=pre.scrollHeight; poll(); },80);
})();
</script>
"#;

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

fn page_html(title: &str, body: &str, refresh: Option<u64>) -> String {
    let meta = refresh.map(|r| format!("<meta http-equiv='refresh' content='{}'>", r)).unwrap_or_default();
    format!("<!doctype html><html><head><meta charset='utf-8'><title>{} · ForgeCI</title>{}<style>{}</style></head><body><h1><a href='/'>⚒ ForgeCI</a></h1><div class='muted'>self-hosted builder · {}</div>{}</body></html>",
        title, meta, CSS, iso(Some(crate::util::now())), body)
}

const CSS: &str = r#"body{background:#0d1117;color:#c9d1d9;font:14px/1.5 system-ui,Segoe UI,sans-serif;margin:0;padding:24px}
a{color:#58a6ff;text-decoration:none}a:hover{text-decoration:underline}
h1{font-size:20px;margin:0 0 4px}h1 a{color:inherit;text-decoration:none}h1 a:hover{opacity:.75;text-decoration:none}
h2{font-size:15px;margin:24px 0 8px;color:#8b949e;text-transform:uppercase;letter-spacing:.05em}
.muted{color:#8b949e;font-size:12px}
table{border-collapse:collapse;width:100%;margin-top:8px}
th,td{padding:6px 10px;border-bottom:1px solid #21262d;text-align:left;vertical-align:top}
th{color:#8b949e;font-weight:600;font-size:12px}
.pill{display:inline-block;padding:1px 8px;border-radius:10px;font-size:12px;font-weight:600}
.ok{background:#1a4326;color:#4ade80}.fail{background:#5c1a1a;color:#f87171}.run{background:#1e3a5f;color:#60a5fa}
.skip{background:#3f3f46;color:#a1a1aa}.pend{background:#42360c;color:#fbbf24}
pre{background:#161b22;border:1px solid #21262d;border-radius:6px;padding:12px;overflow:auto;max-height:70vh;font-size:12px}
code{background:#161b22;padding:1px 4px;border-radius:4px;font-size:12px}
.card{background:#161b22;border:1px solid #21262d;border-radius:8px;padding:12px 16px;margin-top:8px}
button{background:#21262d;color:#c9d1d9;border:1px solid #30363d;border-radius:6px;padding:5px 14px;cursor:pointer;font-size:13px}
button:hover{background:#30363d;border-color:#8b949e}
.mini{padding:2px 8px;font-size:12px;margin:0 2px}
#queue{list-style:none;padding:0;margin:8px 0}
#queue li{background:#161b22;border:1px solid #21262d;border-radius:6px;padding:8px 12px;margin:6px 0;cursor:grab;display:flex;gap:10px;align-items:center;flex-wrap:wrap}
#queue li:hover{border-color:#388bfd}#queue li.dragging{opacity:.35}#queue li.next{border-color:#1f6feb}
.qno{background:#21262d;border-radius:50%;min-width:24px;height:24px;display:inline-flex;align-items:center;justify-content:center;font-size:12px;color:#8b949e}
select,input[type=date],input[type=number]{background:#161b22;color:#c9d1d9;border:1px solid #30363d;border-radius:6px;padding:4px 8px;font-size:13px}
.pg{cursor:pointer}.pg:hover{color:#58a6ff}
.dp-field{background:#161b22;color:#c9d1d9;border:1px solid #30363d;border-radius:6px;padding:4px 10px;font-size:13px;cursor:pointer;user-select:none}
.dp-field:hover{border-color:#58a6ff}.dp-field.set{border-color:#1f6feb;color:#58a6ff}
.dp-arrow{font-size:12px}
.dp-chip{background:#21262d;border:1px solid #30363d;border-radius:12px;padding:3px 10px;font-size:12px;cursor:pointer;color:#8b949e;user-select:none}
.dp-chip:hover{color:#58a6ff;border-color:#58a6ff}
#dp-pop{position:fixed;z-index:999;background:#161b22;border:1px solid #30363d;border-radius:8px;padding:10px;box-shadow:0 8px 24px rgba(0,0,0,.5);width:252px}
.dp-head{display:flex;justify-content:space-between;align-items:center;margin-bottom:6px;color:#c9d1d9}
.dp-nav{cursor:pointer;color:#58a6ff;padding:2px 8px;font-size:16px}
.dp-grid{display:grid;grid-template-columns:repeat(7,1fr);gap:2px}
.dp-w{color:#8b949e;font-size:11px;text-align:center}
.dp-day{cursor:pointer;text-align:center;padding:4px 0;border-radius:4px;font-size:12px}
.dp-day:hover{background:#21262d}.dp-day.today{outline:1px solid #30363d}.dp-day.sel{background:#1f6feb;color:#fff}
.dp-foot{display:flex;gap:8px;justify-content:center;margin-top:6px}"#;

const JS: &str = r#"
<script>
const TOKEN="__TOKEN__";
let dragging=false,busy=false,curPage=1,curRepo="",curFrom="",curTo="";
function act(qs,btn){
  if(busy)return false;busy=true;
  if(btn){btn.dataset.old=btn.textContent;btn.disabled=true;btn.textContent='已提交…';}
  fetch(qs+'&token='+TOKEN,{method:'POST'}).then(function(r){return r.text();})
   .then(function(t){console.log(t);refreshSections();busy=false;
     if(btn){btn.disabled=false;btn.textContent=btn.dataset.old;}})
   .catch(function(e){console.log(e);busy=false;
     if(btn){btn.disabled=false;btn.textContent=btn.dataset.old;}});
  return false;}
function cancelJob(uid,btn){act('/api/queue/cancel?uid='+uid,btn);}
function toggleRepo(repo,on,btn){act('/api/toggle?repo='+encodeURIComponent(repo)+'&on='+(on?'0':'1'),btn);}
function buildRepo(repo,btn){act('/api/build?repo='+encodeURIComponent(repo),btn);}
function refreshSections(){
  var qs='/api/refresh?page='+curPage+'&repo='+encodeURIComponent(curRepo)+
    '&since='+encodeURIComponent(curFrom)+'&until='+encodeURIComponent(curTo);
  fetch(qs+'&token='+TOKEN).then(function(r){return r.json();})
   .then(function(d){
     document.getElementById('sec-active').innerHTML=d.active;
     document.getElementById('sec-queue').innerHTML=d.queue;
     document.getElementById('sec-builds').innerHTML=d.builds;})
   .catch(function(e){console.log(e);});}
function applyFilters(){
  curRepo=document.getElementById('f-repo').value;
  curFrom=document.getElementById('f-from').value;
  curTo=document.getElementById('f-to').value;
  curPage=1;refreshSections();}
setInterval(function(){if(!dragging&&!busy)refreshSections();},20000);
function dpVal(which){return document.getElementById('f-'+which).value||'';}
function dpSet(which,val){document.getElementById('f-'+which).value=val;
 var f=document.getElementById('dp-'+which);
 f.textContent=(which==='from'?'📅 从: ':'到: ')+(val||'全部');
 if(val)f.classList.add('set');else f.classList.remove('set');}
function closeCal(){var p=document.getElementById('dp-pop');if(p)p.remove();}
function openCal(which,anchor){
 closeCal();
 var now=new Date(),cur=new Date(now.getFullYear(),now.getMonth(),1);
 var curv=dpVal(which);if(curv){var p=curv.split('-');cur=new Date(+p[0],+p[1]-1,+p[2]);}
 function pad(n){return (n<10?'0':'')+n;}
 function fs(d){return d.getFullYear()+'-'+pad(d.getMonth()+1)+'-'+pad(d.getDate());}
 var pop=document.createElement('div');pop.id='dp-pop';
 pop.innerHTML='<div class="dp-head"><span class="dp-nav" data-d="-1">‹</span><span id="dp-mon"></span><span class="dp-nav" data-d="1">›</span></div><div class="dp-grid" id="dp-grid"></div><div class="dp-foot"><span class="dp-chip" data-c="today">今天</span><span class="dp-chip" data-c="clear">清除</span></div>';
 document.body.appendChild(pop);
 function draw(){
  document.getElementById('dp-mon').textContent=cur.getFullYear()+' 年 '+(cur.getMonth()+1)+' 月';
  var g=document.getElementById('dp-grid');g.innerHTML='';
  ['一','二','三','四','五','六','日'].forEach(function(w){var c=document.createElement('span');c.className='dp-w';c.textContent=w;g.appendChild(c);});
  var first=new Date(cur.getFullYear(),cur.getMonth(),1);var off=(first.getDay()+6)%7;
  for(var i=0;i<off;i++)g.appendChild(document.createElement('span'));
  var dim=new Date(cur.getFullYear(),cur.getMonth()+1,0).getDate();var tstr=fs(now);
  for(var d=1;d<=dim;d++){var c=document.createElement('span');c.className='dp-day';c.textContent=d;
    c.dataset.d=cur.getFullYear()+'-'+pad(cur.getMonth()+1)+'-'+pad(d);
    if(c.dataset.d===tstr)c.classList.add('today');
    if(c.dataset.d===dpVal(which))c.classList.add('sel');
    g.appendChild(c);}
 }
 pop.addEventListener('click',function(e){
  var nav=e.target.closest('.dp-nav');
  if(nav){cur=new Date(cur.getFullYear(),cur.getMonth()+(+nav.dataset.d),1);draw();return;}
  var chip=e.target.closest('.dp-chip');
  if(chip&&chip.dataset.c==='today'){dpSet(which,fs(now));applyFilters();closeCal();return;}
  if(chip&&chip.dataset.c==='clear'){dpSet(which,'');applyFilters();closeCal();return;}
  var day=e.target.closest('.dp-day');
  if(day){dpSet(which,day.dataset.d);applyFilters();closeCal();}
 });
 draw();var r=anchor.getBoundingClientRect();
 pop.style.left=Math.min(r.left,window.innerWidth-280)+'px';pop.style.top=(r.bottom+6)+'px';
}
document.addEventListener('click',function(e){
  var pg=e.target.closest('.pg');if(pg){curPage=parseInt(pg.dataset.page)||1;refreshSections();return;}
  if(e.target.closest('[data-jump]')){curPage=parseInt((document.getElementById('pj')||{}).value||'1')||1;refreshSections();return;}
  if(e.target.closest('#f-apply')){applyFilters();return;}
  if(e.target.closest('#f-clear')){dpSet('from','');dpSet('to','');document.getElementById('f-repo').value='';curRepo='';curFrom='';curTo='';curPage=1;refreshSections();return;}
  var chip=e.target.closest('.dp-chip[data-p]');
  if(chip){var p=chip.dataset.p,now=new Date();
    function padf(n){return (n<10?'0':'')+n;}
    function fsd(d){return d.getFullYear()+'-'+padf(d.getMonth()+1)+'-'+padf(d.getDate());}
    if(p==='today'){dpSet('from',fsd(now));dpSet('to',fsd(now));}
    else if(p==='all'){dpSet('from','');dpSet('to','');}
    else{var to=new Date();var from=new Date(to.getTime()-(+p)*86400000);dpSet('from',fsd(from));dpSet('to',fsd(to));}
    applyFilters();return;}
  if(!e.target.closest('.dp-field')&&!e.target.closest('#dp-pop'))closeCal();});
document.addEventListener('click',function(e){var f=e.target.closest('.dp-field');if(f)openCal(f.dataset.which,f);});
document.addEventListener('dragstart',function(e){var li=e.target.closest('#queue li[data-uid]');if(!li)return;dragging=true;e.dataTransfer.setData('text/plain',li.dataset.uid);li.classList.add('dragging');});
document.addEventListener('dragend',function(e){var li=e.target.closest('#queue li[data-uid]');if(!li)return;dragging=false;li.classList.remove('dragging');var uids=[].map.call(document.querySelectorAll('#queue li[data-uid]'),function(x){return x.dataset.uid;}).filter(Boolean);if(uids.length){fetch('/api/reorder?token='+TOKEN+'&'+uids.map(function(u){return 'uid='+u;}).join('&'),{method:'POST'}).then(function(){refreshSections();});}});
document.addEventListener('dragover',function(e){var li=e.target.closest('#queue li[data-uid]');if(!li)return;e.preventDefault();var d=document.querySelector('#queue .dragging');if(!d||d===li)return;var r=li.getBoundingClientRect();var after=e.clientY>r.top+r.height/2;li.parentNode.insertBefore(d,after?li.nextSibling:li);});
</script>
"#;

#[cfg(test)]
mod tests {
    use super::log_chunk;

    #[test]
    fn log_chunk_is_incremental_and_utf8_safe() {
        let full = "第一行\n第二行中文\n".to_string();
        let data = full.as_bytes();
        let mut off = 0;
        let mut collected = String::new();
        let mut rounds = 0;
        while off < data.len() {
            assert!(rounds < 20, "incremental chunking did not converge");
            let (chunk, next) = log_chunk(data, off, 8);
            assert!(next > off, "offset must advance");
            assert!(next >= data.len() || data[next] & 0xC0 != 0x80,
                "offset must land on a char boundary");
            assert_eq!(&full[off..next], chunk);
            collected.push_str(&chunk);
            off = next;
            rounds += 1;
        }
        assert_eq!(collected, full);
        let (empty, _) = log_chunk(data, off, 8);
        assert!(empty.is_empty());
    }
}
