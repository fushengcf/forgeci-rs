//! ForgeCI — a tiny self-hosted CI for GitHub (Rust edition).
//! Drop-in compatible with the original Python version's config.json,
//! state.json and .forgeci.json formats.

use std::fmt;
use std::path::PathBuf;

pub const USER_AGENT: &str = "ForgeCI/0.1-rs";
pub use config::{CONTEXT, DEFAULT_API, TAG_PREFIX};

mod builders;
mod config;
mod gh;
mod service;
mod state;
mod util;
mod web;

pub use util::LogFn;
use serde_json::{Map, Value};
use std::sync::Arc;

/// Callback used by builders to report learned version adaptations.
pub type NoteFn = Arc<dyn Fn(Map<String, Value>) + Send + Sync>;

use clap::Parser;
use service::ForgeCI;
use state::Job;

#[derive(Debug, Clone)]
pub struct BuildError(pub String);
impl BuildError {
    pub fn new<S: Into<String>>(s: S) -> Self { Self(s.into()) }
}
impl fmt::Display for BuildError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { write!(f, "{}", self.0) }
}
impl std::error::Error for BuildError {}

#[derive(Parser, Debug)]
#[command(name = "forgeci", about = "ForgeCI — self-hosted GitHub push CI (Rust)")]
struct Args {
    #[arg(long, default_value = "/etc/forgeci/config.json")]
    config: String,
    #[arg(long, help = "one poll cycle, then exit")]
    once: bool,
    #[arg(long, value_name = "OWNER/REPO", help = "build this repo now, exit")]
    build: Option<String>,
    #[arg(long, help = "list discovered repos")]
    discover: bool,
}

fn init_logging() {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env()
            .unwrap_or_else(|_| "info".into()))
        .init();
}

#[tokio::main]
async fn main() {
    init_logging();
    let args = Args::parse();
    let cfg = match config::Config::load(&PathBuf::from(&args.config)) {
        Ok(c) => c,
        Err(e) => { tracing::error!("{}", e); std::process::exit(2); }
    };
    let fc = match ForgeCI::new(cfg) {
        Ok(f) => f,
        Err(e) => { tracing::error!("{}", e); std::process::exit(2); }
    };

    if args.discover {
        for r in fc.discover_repos().unwrap_or_default() { println!("{}", r); }
        return;
    }

    fc.start_workers();

    if let Some(repo) = &args.build {
        let branch = {
            let st = fc.state.lock().unwrap();
            st.repos.get(repo).and_then(|r| r.meta.as_ref())
                .and_then(|m| m.get("default_branch")).and_then(|x| x.as_str())
                .unwrap_or("main").to_string()
        };
        fc.enqueue(Job::new(repo, "branch", &branch));
        fc.wait_idle();
        let ok = fc.state.lock().unwrap().builds.first()
            .map(|b| b.status == "success").unwrap_or(false);
        std::process::exit(if ok { 0 } else { 1 });
    }

    // Web server (axum) on tokio runtime
    if fc.cfg.web.enabled {
        let host = fc.cfg.web.host.clone();
        let port = fc.cfg.web.port;
        let url = format!("http://{}:{}", util::primary_ip(), port);
        *fc.web_url.lock().unwrap() = url.clone();
        let app = web::router(fc.clone());
        let addr: std::net::SocketAddr = format!("{}:{}", host, port)
            .parse().unwrap_or_else(|_| format!("0.0.0.0:{}", port).parse().unwrap());
        tracing::info!("web UI: {} (token for POST: {})", url,
            if fc.cfg.web.token.is_empty() { "(unset)" } else { &fc.cfg.web.token });
        tokio::spawn(async move {
            let listener = match tokio::net::TcpListener::bind(&addr).await {
                Ok(l) => l,
                Err(e) => { tracing::error!("web bind failed: {}", e); return; }
            };
            if let Err(e) = axum::serve(listener, app.into_make_service()).await {
                tracing::error!("web server error: {}", e);
            }
        });
    }

    // Signal handling (SIGTERM/SIGINT) -> set running=false + wake loop
    #[cfg(unix)]
    {
        let fc_sig = fc.clone();
        tokio::spawn(async move {
            use tokio::signal::unix::{signal, SignalKind};
            let term = signal(SignalKind::terminate()).ok();
            let int = signal(SignalKind::interrupt()).ok();
            // Any signal (or an unavailable signal API) ends the loop cleanly.
            if term.is_none() && int.is_none() { return; }
            let mut term = term;
            let mut int = int;
            loop {
                tokio::select! {
                    _ = maybe_recv(term.as_mut()) => break,
                    _ = maybe_recv(int.as_mut()) => break,
                }
            }
            tracing::info!("signal received, shutting down");
            fc_sig.running.store(false, std::sync::atomic::Ordering::Relaxed);
            fc_sig.notify_wake();
        });

        // Helper: turn Option<&mut SignalStream> into a future that never
        // resolves when the stream is unavailable, so select! stays valid.
        async fn maybe_recv(s: Option<&mut tokio::signal::unix::Signal>) {
            match s {
                Some(stream) => { let _ = stream.recv().await; }
                None => { std::future::pending::<()>().await; }
            }
        }
    }

    // Main poll loop — blocking work runs on a dedicated blocking thread.
    let fc_poll = fc.clone();
    let once = args.once;
    let interval = fc.cfg.poll_interval.max(15);
    tracing::info!("ForgeCI started: poll every {}s, max_parallel={}, workdir={}",
        interval, fc.cfg.max_parallel, fc.cfg.workdir);
    let loop_handle = tokio::task::spawn_blocking(move || {
        while fc_poll.running.load(std::sync::atomic::Ordering::Relaxed) {
            let t0 = util::now();
            fc_poll.poll_cycle();
            if once { fc_poll.wait_idle(); break; }
            // Wakeups that arrived *during* poll_cycle saw stale state and are
            // now redundant: clear them before waiting so a trigger cannot
            // cause an immediate second poll of the same commit.
            fc_poll.clear_wake();
            let elapsed = util::now() - t0;
            let wait = (interval as f64 - elapsed).max(1.0) as u64;
            // wait on wake condvar with timeout
            let flag = fc_poll.wake_flag.lock().unwrap();
            if !*flag {
                let (g, _) = fc_poll.wake.wait_timeout(flag, std::time::Duration::from_secs(wait)).unwrap();
                drop(g);
            } else {
                drop(flag);
            }
        }
        tracing::info!("bye");
    });

    let _ = loop_handle.await;
}
