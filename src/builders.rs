//! The 8 project builders. Each returns a list of artifact file paths.
//! Logic mirrors the original Python Builders class.

use crate::{BuildError, LogFn, NoteFn};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use crate::util::{net_fail, run, run_capture, zip_dir, which, find_first_dir};

type Env = BTreeMap<String, String>;

pub fn build(ptype: &str, root: &Path, env: &Env, log: &LogFn, rcfg: &Value,
             timeout: u64, note: &NoteFn) -> Result<Vec<PathBuf>, BuildError> {
    match ptype {
        "flutter" => flutter(root, env, log, rcfg, timeout, note),
        "node" => node(root, env, log, rcfg, timeout),
        "rust" => rust(root, env, log, rcfg, timeout),
        "android" => android(root, env, log, rcfg, timeout),
        "maven" => maven(root, env, log, rcfg, timeout),
        "gradle" => gradle(root, env, log, rcfg, timeout),
        "go" => go(root, env, log, rcfg, timeout),
        "custom" => custom(root, env, log, rcfg, timeout),
        other => Err(BuildError::new(format!("unknown builder: {}", other))),
    }
}

fn flutter(root: &Path, env: &Env, log: &LogFn, rcfg: &Value, timeout: u64,
           note: &NoteFn) -> Result<Vec<PathBuf>, BuildError> {
    let mut targets: Vec<String> = rcfg.get("flutter")
        .and_then(|f| f.get("targets")).and_then(|t| t.as_array())
        .map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect())
        .unwrap_or_default();
    if targets.is_empty() {
        if root.join("android").exists() { targets.push("apk".into()); }
        targets.push("web".into());
        if which("ninja") { targets.push("linux".into()); }
        log(&format!("flutter platforms: {}", targets.join(", ")));
    }
    let cmd = |args: &[&str]| -> Vec<String> { args.iter().map(|s| s.to_string()).collect() };
    run(&cmd(&["flutter", "pub", "get"]), root, env, Some(log), timeout, true)?;

    let mut arts: Vec<PathBuf> = Vec::new();
    let has = |t: &str| targets.iter().any(|x| x == t);

    if has("web") {
        if !root.join("web").exists() {
            log("web/ missing; scaffolding (local only, not committed)");
            let _ = run(&cmd(&["flutter", "create", "--platforms=web", "."]), root, env, Some(log), timeout, false);
        }
        if root.join("web").exists() {
            let (rc, _) = run(&cmd(&["flutter", "build", "web", "--release"]), root, env, Some(log), timeout, false)?;
            let web = root.join("build/web");
            if rc == 0 && web.exists() && std::fs::read_dir(&web).ok().and_then(|mut d| d.next()).is_some() {
                arts.push(zip_dir(&web, &root.join(".forgeci-out/web-dist.zip"))?);
            } else {
                log("web build failed (plugins may lack web support); skipped");
            }
        }
    }
    if has("aab") && root.join("android").exists() {
        run(&cmd(&["flutter", "build", "appbundle", "--release"]), root, env, Some(log), timeout, true)?;
        let d = root.join("build/app/outputs/bundle/release");
        if let Ok(rd) = std::fs::read_dir(&d) {
            for e in rd.flatten() {
                if e.path().extension().and_then(|x| x.to_str()) == Some("aab") { arts.push(e.path()); }
            }
        }
        arts.sort();
    }
    if has("linux") {
        if !root.join("linux").exists() {
            log("linux/ missing; scaffolding (local only, not committed)");
            let _ = run(&cmd(&["flutter", "create", "--platforms=linux", "."]), root, env, Some(log), timeout, false);
        }
        if root.join("linux").exists() && which("ninja") {
            log("building linux desktop bundle");
            let (rc, _) = run(&cmd(&["flutter", "build", "linux", "--release"]), root, env, Some(log), timeout, false)?;
            let bundle = root.join("build/linux/x64/release/bundle");
            if rc == 0 && bundle.exists() && std::fs::read_dir(&bundle).ok().and_then(|mut d| d.next()).is_some() {
                arts.push(zip_dir(&bundle, &root.join(".forgeci-out/linux-bundle.zip"))?);
            } else {
                log("linux build failed (plugins may lack linux support); skipped");
            }
        }
    }
    if has("apk") && root.join("android").exists() {
        let mut out = run_capture(&cmd(&["flutter", "build", "apk", "--release"]), root, env, timeout, false)?;
        let mut rc = out.0;
        let mut text = out.1.clone();
        for _ in 0..4 {
            if rc == 0 { break; }
            // gradle version too low -> bump wrapper
            if let Some(need) = capture(&text, r"Gradle version \([\d.]+\) is lower than Flutter's minimum supported version of (\d+(?:\.\d+)*)") {
                log(&format!("flutter needs gradle >= {}; bumping project wrapper", need));
                let re = regex::Regex::new(r"gradle-[\d.]+-(all|bin)\.zip").unwrap();
                for gw in [root.join("android/gradle/wrapper/gradle-wrapper.properties"),
                           root.join("gradle/wrapper/gradle-wrapper.properties")] {
                    if let Ok(t) = std::fs::read_to_string(&gw) {
                        let t2 = re.replace_all(&t, format!("gradle-{}-bin.zip", need))
                            .replace("https://services.gradle.org/distributions/",
                                     "https://mirrors.cloud.tencent.com/gradle/");
                        let _ = std::fs::write(&gw, &t2);
                    }
                }
                note(serde_json::json!({"gradle": need}).as_object().unwrap().clone());
                out = run_capture(&cmd(&["flutter", "build", "apk", "--release"]), root, env, timeout, false)?;
                rc = out.0; text = out.1.clone();
                continue;
            }
            // AGP version too low -> bump settings plugin
            if let Some(need) = capture(&text, r"Android Gradle Plugin version \([^)]*\) is lower than Flutter's minimum supported version of Android Gradle Plugin version (\d+(?:\.\d+)*)") {
                log(&format!("flutter needs AGP >= {}; bumping settings plugin", need));
                let re = regex::Regex::new(r#"(com\.android\.application"\)?)\s+version\s+"[\d.]+""#).unwrap();
                for sf in [root.join("android/settings.gradle.kts"), root.join("android/settings.gradle"),
                           root.join("settings.gradle.kts"), root.join("settings.gradle")] {
                    if let Ok(t) = std::fs::read_to_string(&sf) {
                        let t2 = re.replace_all(&t, format!("$1 version \"{}\"", need));
                        if t2 != t { let _ = std::fs::write(&sf, t2.as_ref()); }
                    }
                }
                note(serde_json::json!({"agp": need}).as_object().unwrap().clone());
                out = run_capture(&cmd(&["flutter", "build", "apk", "--release"]), root, env, timeout, false)?;
                rc = out.0; text = out.1.clone();
                continue;
            }
            if net_fail(&text) {
                log("transient network error inside gradle; retrying");
                out = run_capture(&cmd(&["flutter", "build", "apk", "--release"]), root, env, timeout, false)?;
                rc = out.0; text = out.1.clone();
                continue;
            }
            break;
        }
        if rc != 0 { return Err(BuildError::new("flutter build apk --release failed")); }
        let (rc2, _) = run_capture(&cmd(&["flutter", "build", "apk", "--release", "--split-per-abi"]), root, env, timeout, false)?;
        if rc2 != 0 { log("split-per-abi failed; keeping universal apk only"); }
        let d = root.join("build/app/outputs/flutter-apk");
        if let Ok(rd) = std::fs::read_dir(&d) {
            for e in rd.flatten() {
                if e.path().extension().and_then(|x| x.to_str()) == Some("apk") { arts.push(e.path()); }
            }
        }
        arts.sort();
    }
    if arts.is_empty() { return Err(BuildError::new("flutter build produced no artifacts")); }
    Ok(arts)
}

fn capture(text: &str, pat: &str) -> Option<String> {
    regex::Regex::new(pat).ok().and_then(|r| r.captures(text))
        .and_then(|c| c.get(1).map(|m| m.as_str().into()))
}

fn node(root: &Path, env: &Env, log: &LogFn, _rcfg: &Value, timeout: u64) -> Result<Vec<PathBuf>, BuildError> {
    let cmd = |a: &[&str]| -> Vec<String> { a.iter().map(|s| s.to_string()).collect() };
    let pkg: Value = serde_json::from_str(&std::fs::read_to_string(root.join("package.json"))
        .map_err(|e| BuildError::new(format!("read package.json: {}", e)))?)
        .map_err(|e| BuildError::new(format!("parse package.json: {}", e)))?;
    let has_build = pkg.get("scripts").and_then(|s| s.get("build")).is_some();
    if root.join("pnpm-lock.yaml").exists() {
        run(&cmd(&["npx", "-y", "pnpm", "install"]), root, env, Some(log), timeout, true)?;
        if has_build { run(&cmd(&["npx", "-y", "pnpm", "run", "build"]), root, env, Some(log), timeout, true)?; }
    } else if root.join("yarn.lock").exists() {
        run(&cmd(&["npx", "-y", "yarn", "install"]), root, env, Some(log), timeout, true)?;
        if has_build { run(&cmd(&["npx", "-y", "yarn", "build"]), root, env, Some(log), timeout, true)?; }
    } else {
        let (rc, _) = run(&cmd(&["npm", "ci"]), root, env, Some(log), timeout, false)?;
        if rc != 0 { run(&cmd(&["npm", "install"]), root, env, Some(log), timeout, true)?; }
        if has_build { run(&cmd(&["npm", "run", "build"]), root, env, Some(log), timeout, true)?; }
    }
    if let Some(d) = find_first_dir(root, &["dist", "build", "out", "public/build"]) {
        let name = d.file_name().unwrap().to_string_lossy();
        return Ok(vec![zip_dir(&d, &root.join(format!(".forgeci-out/{}.zip", name)))?]);
    }
    run(&cmd(&["npm", "pack"]), root, env, Some(log), timeout, true)?;
    let mut arts = Vec::new();
    if let Ok(rd) = std::fs::read_dir(root) {
        for e in rd.flatten() { if e.path().extension().and_then(|x| x.to_str()) == Some("tgz") { arts.push(e.path()); } }
    }
    arts.sort();
    Ok(arts)
}

fn rust(root: &Path, env: &Env, log: &LogFn, _rcfg: &Value, timeout: u64) -> Result<Vec<PathBuf>, BuildError> {
    let cmd = |a: &[&str]| -> Vec<String> { a.iter().map(|s| s.to_string()).collect() };
    run(&cmd(&["cargo", "build", "--release"]), root, env, Some(log), timeout, true)?;
    let tdir = env.get("CARGO_TARGET_DIR").map(PathBuf::from).unwrap_or_else(|| root.join("target"));
    let rel = tdir.join("release");
    let mut arts: Vec<PathBuf> = Vec::new();
    let is_bin = |p: &Path| -> bool {
        p.is_file() && !matches!(p.extension().and_then(|x| x.to_str()),
            Some("d" | "so" | "rlib" | "a" | "dylib")) && is_exec(p)
    };
    if let Ok(rd) = std::fs::read_dir(&rel) {
        for e in rd.flatten() { if is_bin(&e.path()) { arts.push(e.path()); } }
    }
    let outd = root.join(".forgeci-out");
    let _ = std::fs::create_dir_all(&outd);

    if which("aarch64-linux-gnu-gcc") {
        let tgt = "aarch64-unknown-linux-gnu";
        let mut e2 = env.clone();
        e2.insert("CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER".into(), "aarch64-linux-gnu-gcc".into());
        e2.insert("CARGO_TARGET_DIR".into(), root.join("target").to_string_lossy().to_string());
        let (rc, _) = run(&cmd(&["cargo", "build", "--release", "--target", tgt]), root, &e2, Some(log), timeout, false)?;
        if rc == 0 {
            let d = root.join("target").join(tgt).join("release");
            if let Ok(rd) = std::fs::read_dir(&d) {
                for e in rd.flatten() {
                    if is_bin(&e.path()) {
                        let dest = outd.join(format!("{}-arm64", e.file_name().to_string_lossy()));
                        let _ = std::fs::copy(e.path(), &dest);
                        arts.push(dest);
                    }
                }
            }
        } else { log("aarch64 cross build failed (C deps usually); x64 only"); }
    }
    for (tgt, linker, sfx) in [
        ("x86_64-pc-windows-gnu", "x86_64-w64-mingw32-gcc", "-win64.exe"),
        ("i686-pc-windows-gnu", "i686-w64-mingw32-gcc", "-win32.exe"),
    ] {
        if !which(linker) { continue; }
        let mut e2 = env.clone();
        let key = format!("CARGO_TARGET_{}_LINKER", tgt.to_uppercase().replace('-', "_"));
        e2.insert(key, linker.into());
        e2.insert("CARGO_TARGET_DIR".into(), root.join("target").to_string_lossy().to_string());
        let (rc, _) = run(&cmd(&["cargo", "build", "--release", "--target", tgt]), root, &e2, Some(log), timeout, false)?;
        if rc == 0 {
            let d = root.join("target").join(tgt).join("release");
            if let Ok(rd) = std::fs::read_dir(&d) {
                for e in rd.flatten() {
                    if e.path().extension().and_then(|x| x.to_str()) == Some("exe") {
                        let stem = e.path().file_stem().unwrap().to_string_lossy().to_string();
                        let dest = outd.join(format!("{}{}", stem, sfx));
                        let _ = std::fs::copy(e.path(), &dest);
                        arts.push(dest);
                    }
                }
            }
        } else { log(&format!("{} cross build failed (C deps usually); skipped", tgt)); }
    }
    if root.join("index.html").exists() && which("trunk") {
        log("index.html found -> building web dist with trunk");
        let (rc, _) = run(&cmd(&["trunk", "build", "--release"]), root, env, Some(log), timeout, false)?;
        let dist = root.join("dist");
        if rc == 0 && dist.exists() && std::fs::read_dir(&dist).ok().and_then(|mut d| d.next()).is_some() {
            arts.push(zip_dir(&dist, &root.join(".forgeci-out/web-dist.zip"))?);
        } else { log("trunk build failed; releasing native artifacts only"); }
    }
    if arts.is_empty() {
        let lib_only = root.join("src/lib.rs").exists() && !root.join("src/main.rs").exists();
        if lib_only {
            log("library crate: packaging source via cargo package");
            let (rc, _) = run(&cmd(&["cargo", "package", "--no-verify"]), root, env, Some(log), timeout, false)?;
            let mut crates = Vec::new();
            if rc == 0 {
                if let Ok(rd) = std::fs::read_dir(tdir.join("package")) {
                    for e in rd.flatten() { if e.path().extension().and_then(|x| x.to_str()) == Some("crate") { crates.push(e.path()); } }
                }
            }
            if crates.is_empty() {
                return Err(BuildError::new("library crate: cargo package produced no .crate file; nothing to release"));
            }
            crates.sort();
            return Ok(crates);
        }
        return Err(BuildError::new("build succeeded but produced no artifacts"));
    }
    Ok(arts)
}

#[cfg(unix)]
fn is_exec(p: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(p).map(|m| m.permissions().mode() & 0o111 != 0).unwrap_or(false)
}
#[cfg(not(unix))]
fn is_exec(_p: &Path) -> bool { true }

fn android(root: &Path, env: &Env, log: &LogFn, _rcfg: &Value, timeout: u64) -> Result<Vec<PathBuf>, BuildError> {
    if !env.contains_key("ANDROID_HOME") && !env.contains_key("ANDROID_SDK_ROOT") {
        return Err(BuildError::new("ANDROID_HOME is not set; install the Android SDK first"));
    }
    let gradlew = root.join("gradlew");
    let base: Vec<String> = if gradlew.exists() {
        #[cfg(unix)] { use std::os::unix::fs::PermissionsExt; let _ = std::fs::set_permissions(&gradlew, std::fs::Permissions::from_mode(0o755)); }
        vec![gradlew.to_string_lossy().to_string()]
    } else {
        log("no gradlew found; using gradle directly (consider committing a wrapper)");
        vec!["gradle".into()]
    };
    let mut cmd = base.clone();
    cmd.extend(["assembleRelease".into(), "--no-daemon".into()]);
    let (rc, _) = run(&cmd, root, env, Some(log), timeout, false)?;
    let apks = || -> Vec<PathBuf> {
        let mut v = Vec::new();
        walk(root, &mut v);
        v.into_iter().filter(|p| p.extension().and_then(|x| x.to_str()) == Some("apk")
            && p.components().any(|c| c.as_os_str() == "outputs")).collect()
    };
    let mut apk_list = apks();
    if rc != 0 && apk_list.is_empty() {
        log("assembleRelease failed; retrying with assembleDebug (missing signing config?)");
        let mut c2 = base.clone();
        c2.extend(["assembleDebug".into(), "--no-daemon".into()]);
        run(&c2, root, env, Some(log), timeout, true)?;
        apk_list = apks();
    }
    if apk_list.is_empty() { return Err(BuildError::new("gradle build produced no APK")); }
    let mut aab_list: Vec<PathBuf> = Vec::new();
    walk(root, &mut aab_list);
    aab_list.retain(|p| p.extension().and_then(|x| x.to_str()) == Some("aab")
        && p.components().any(|c| c.as_os_str() == "outputs"));
    apk_list.sort(); aab_list.sort();
    apk_list.extend(aab_list);
    Ok(apk_list)
}

fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            if e.path().is_dir() {
                // skip heavy caches that may contain stale apks
                let n = e.file_name().to_string_lossy().to_string();
                if n == ".git" || n == "build" && e.path().join("tmp").exists() { /* still walk build */ }
                walk(&e.path(), out);
            } else { out.push(e.path()); }
        }
    }
}

fn maven(root: &Path, env: &Env, log: &LogFn, _rcfg: &Value, timeout: u64) -> Result<Vec<PathBuf>, BuildError> {
    let cmd = vec!["mvn".into(), "-B".into(), "-ntp".into(), "package".into()];
    run(&cmd, root, env, Some(log), timeout, true)?;
    let mut arts = Vec::new();
    if let Ok(rd) = std::fs::read_dir(root.join("target")) {
        for e in rd.flatten() {
            if e.path().extension().and_then(|x| x.to_str()) == Some("jar")
                && !e.file_name().to_string_lossy().starts_with("original-") { arts.push(e.path()); }
        }
    }
    arts.sort();
    Ok(arts)
}

fn gradle(root: &Path, env: &Env, log: &LogFn, _rcfg: &Value, timeout: u64) -> Result<Vec<PathBuf>, BuildError> {
    let gradlew = root.join("gradlew");
    let base: Vec<String> = if gradlew.exists() {
        #[cfg(unix)] { use std::os::unix::fs::PermissionsExt; let _ = std::fs::set_permissions(&gradlew, std::fs::Permissions::from_mode(0o755)); }
        vec![gradlew.to_string_lossy().to_string()]
    } else { vec!["gradle".into()] };
    let mut cmd = base;
    cmd.extend(["build".into(), "--no-daemon".into()]);
    run(&cmd, root, env, Some(log), timeout, true)?;
    let mut arts = Vec::new();
    walk(root, &mut arts);
    arts.retain(|p| p.extension().and_then(|x| x.to_str()) == Some("jar")
        && p.components().any(|c| c.as_os_str() == "libs"));
    arts.sort();
    Ok(arts)
}

fn go(root: &Path, env: &Env, log: &LogFn, _rcfg: &Value, timeout: u64) -> Result<Vec<PathBuf>, BuildError> {
    if !which("go") { return Err(BuildError::new("go toolchain not installed (apt install golang-go)")); }
    let out = root.join(".forgeci-out/bin");
    let _ = std::fs::create_dir_all(&out);
    let cmd = vec!["go".into(), "build".into(), "-o".into(), out.to_string_lossy().to_string(), "./...".into()];
    run(&cmd, root, env, Some(log), timeout, true)?;
    let mut arts = Vec::new();
    if let Ok(rd) = std::fs::read_dir(&out) { for e in rd.flatten() { if e.path().is_file() { arts.push(e.path()); } } }
    arts.sort();
    Ok(arts)
}

fn custom(root: &Path, env: &Env, log: &LogFn, rcfg: &Value, timeout: u64) -> Result<Vec<PathBuf>, BuildError> {
    let cmds = rcfg.get("build").and_then(|b| b.as_array()).cloned().unwrap_or_default();
    if cmds.is_empty() { return Err(BuildError::new(".forgeci.json has no 'build' commands")); }
    for c in cmds {
        let c = c.as_str().unwrap_or("");
        let cmd = vec!["bash".into(), "-lc".into(), c.into()];
        run(&cmd, root, env, Some(log), timeout, true)?;
    }
    let patterns = rcfg.get("artifacts").and_then(|a| a.as_array()).cloned().unwrap_or_default();
    let mut arts = Vec::new();
    for pat in patterns {
        let pat = pat.as_str().unwrap_or("");
        let full = root.join(pat);
        let pat_str = full.to_string_lossy();
        for entry in glob::glob(&pat_str).into_iter().flatten().flatten() {
            if entry.is_file() { arts.push(entry); }
            else if entry.is_dir() && std::fs::read_dir(&entry).ok().and_then(|mut d| d.next()).is_some() {
                let name = entry.file_name().unwrap().to_string_lossy();
                arts.push(zip_dir(&entry, &root.join(format!(".forgeci-out/{}.zip", name)))?);
            }
        }
    }
    Ok(arts)
}

