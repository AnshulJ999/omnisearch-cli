//! `login`, `update` and `providers`.

use crate::cli::LoginArgs;
use crate::context::AppContext;
use crate::cookies;
use crate::errors::SearchError;
use crate::tools::{self, Tool};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

fn bad(message: impl Into<String>) -> SearchError {
    SearchError::InvalidInput {
        message: message.into(),
    }
}

pub async fn login(a: LoginArgs) -> Result<i32, SearchError> {
    let account = a.account.clone().unwrap_or_default();
    let named = if account.is_empty() || account == "main" { String::new() } else { format!(" as '{account}'") };
    if a.list {
        let store = cookies::load();
        if store.sites.is_empty() {
            println!("no sites logged in ({})", cookies::store_path().display());
        }
        for s in &store.sites {
            let n = store
                .cookies
                .iter()
                .filter(|c| cookies::under(c.domain.trim_start_matches('.'), s))
                .count();
            if n > 0 {
                let e = cookies::describe_expiry(&cookies::login_expiry(&store, s));
                println!("{s} ({n} cookies) · login {e}");
            }
            for acc in store.accounts.iter().filter(|x| &x.site == s) {
                let e = cookies::describe_expiry(&cookies::expiry_of(&acc.cookies, s));
                println!("{s} as '{}' ({} cookies) · login {e}", acc.name, acc.cookies.len());
            }
        }
        return Ok(0);
    }
    if let Some(file) = a.import_file {
        return import_file(&file, a.site.as_deref(), &account);
    }
    if let Some(site) = a.forget {
        let site = cookies::site_of(&site).ok_or_else(|| bad("not a site name"))?;
        let removed = if named.is_empty() { cookies::forget_site(&site)? } else { cookies::forget_account(&site, &account)? };
        println!(
            "{}",
            if removed { format!("forgot {site}{named}") } else { format!("{site}{named} was not logged in") }
        );
        return Ok(0);
    }
    if let Some(sites) = a.import_crwl {
        return import_crwl(sites, &account).await;
    }
    let site = a
        .site
        .as_deref()
        .and_then(cookies::site_of)
        .ok_or_else(|| bad("name a site: osearch login reddit.com"))?;
    match crate::fetch::browser::login(&site, &account).await.map_err(bad)? {
        crate::fetch::browser::LoginOutcome::Saved { cookies: n, sessions } => {
            let store = cookies::load();
            let e = match store.accounts.iter().find(|x| x.site == site && x.name == account) {
                Some(acc) => cookies::describe_expiry(&cookies::expiry_of(&acc.cookies, &site)),
                None => cookies::describe_expiry(&cookies::login_expiry(&store, &site)),
            };
            println!(
                "saved {n} cookies for {site}{named} (session cookies: {}); login {e}. It is on the allow-list and every fetch tier sends them",
                sessions.join(", ")
            );
            Ok(0)
        }
        crate::fetch::browser::LoginOutcome::NoLogin { cookies_seen } => {
            println!(
                "no login detected for {site}, nothing saved ({cookies_seen} cookies seen, none a new session). Log in fully before closing the window; a login saved earlier stays as it was"
            );
            Ok(1)
        }
    }
}

/// `login --import-file cookies.txt [site]`: a Netscape cookies.txt exported
/// from a browser extension. Every site in it is imported, or only `site`.
fn import_file(path: &str, only: Option<&str>, account: &str) -> Result<i32, SearchError> {
    let text = std::fs::read_to_string(path).map_err(|e| bad(format!("{path}: {e}")))?;
    let all = cookies::parse_netscape(&text);
    if all.is_empty() {
        return Err(bad(format!("{path}: no cookies in Netscape cookies.txt format (tab-separated, 7 fields)")));
    }
    let sites: Vec<String> = match only {
        Some(s) => vec![cookies::site_of(s).ok_or_else(|| bad("not a site name"))?],
        None => {
            let mut v: Vec<String> = all.iter().map(|c| cookies::base_site(&c.domain)).collect();
            v.sort();
            v.dedup();
            v
        }
    };
    for site in sites {
        if cookies::refused(&site) {
            println!("{site}: skipped (Google accounts and banks are never stored)");
            continue;
        }
        let n = cookies::store_site_as(&site, account, &all)?;
        if n == 0 {
            println!("{site}: no cookies for it in the file");
            continue;
        }
        let e = cookies::describe_expiry(&cookies::login_expiry(&cookies::load(), &site));
        println!("{site}: {n} cookies imported; login {e}");
    }
    Ok(0)
}

fn crwl_profile() -> PathBuf {
    let name = crate::config::get().tools.crwlprofile.clone();
    let home = std::env::var("USERPROFILE")
        .or_else(|_| std::env::var("HOME"))
        .unwrap_or_else(|_| ".".into());
    PathBuf::from(home).join(".crawl4ai").join("profiles").join(name)
}

/// Copy the crwl profile's cookie files to a temporary profile and read
/// them there, so a crwl run holding the real profile does not block us.
fn copy_profile(from: &Path, to: &Path) -> std::io::Result<()> {
    for rel in ["Default/Network/Cookies", "Default/Cookies", "Local State"] {
        let src = from.join(rel);
        if src.is_file() {
            let dst = to.join(rel);
            if let Some(d) = dst.parent() {
                std::fs::create_dir_all(d)?;
            }
            std::fs::copy(&src, &dst)?;
        }
    }
    Ok(())
}

async fn import_crwl(sites: Vec<String>, account: &str) -> Result<i32, SearchError> {
    let profile = crwl_profile();
    if !profile.is_dir() {
        return Err(bad(format!("no crwl profile at {}", profile.display())));
    }
    let tmp = crate::config::data_dir()
        .join("browser-tmp")
        .join(format!("crwl-import-{}", uuid::Uuid::new_v4()));
    copy_profile(&profile, &tmp)?;
    let all = crate::fetch::browser::profile_cookies(&tmp).await;
    crate::fetch::browser::remove_profile(&tmp).await;
    let all = all.map_err(bad)?;
    if sites.is_empty() {
        let mut counts: std::collections::BTreeMap<String, usize> = Default::default();
        for c in &all {
            let d = c.domain.trim_start_matches('.').to_string();
            let d = d.strip_prefix("www.").unwrap_or(&d).to_string();
            if !cookies::refused(&d) {
                *counts.entry(d).or_default() += 1;
            }
        }
        let mut list: Vec<(String, usize)> = counts.into_iter().collect();
        list.sort_by(|a, b| b.1.cmp(&a.1));
        println!("sites in the crwl profile (cookies); import with --import-crwl site1,site2:");
        for (d, n) in list.iter().take(60) {
            println!("  {d} ({n})");
        }
        return Ok(0);
    }
    for s in sites {
        let Some(site) = cookies::site_of(&s) else { continue };
        if cookies::refused(&site) {
            println!("{site}: skipped (Google accounts and banks are never stored)");
            continue;
        }
        let n = cookies::store_site_as(&site, account, &all)?;
        println!("{site}: {n} cookies imported");
    }
    Ok(0)
}

// ---------------------------------------------------------------------------
// update

/// An outside tool `osearch update` installs: its repository and the version
/// this osearch was tested with.
struct Release {
    tool: Tool,
    repo: &'static str,
    tested: &'static str,
}

const RELEASES: [Release; 3] = [
    Release { tool: Tool::Donsetch, repo: "dondai44423/donsetch", tested: "5.7.13" },
    Release { tool: Tool::Moli, repo: "lexmount/moli", tested: "1.1.31" },
    Release { tool: Tool::Obscura, repo: "h4ckf0r0day/obscura", tested: "0.2.9" },
];

/// The archive of a tool's release for an operating system and CPU (the
/// names of `std::env::consts`). Windows on ARM runs the x64 build of a tool
/// that has no ARM one.
fn asset(tool: Tool, os: &str, arch: &str) -> Option<String> {
    let short = match arch {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        _ => return None,
    };
    Some(match (tool, os) {
        (Tool::Donsetch, "windows") => "donsetch-win32-x64.tar.gz".into(),
        (Tool::Donsetch, "macos") => format!("donsetch-darwin-{short}.tar.gz"),
        (Tool::Donsetch, "linux") => format!("donsetch-linux-{short}.tar.gz"),
        (Tool::Moli, "windows") => format!("moli-{arch}-pc-windows-msvc.zip"),
        (Tool::Moli, "macos") => format!("moli-{arch}-apple-darwin.tar.gz"),
        (Tool::Moli, "linux") => format!("moli-{arch}-unknown-linux-gnu.tar.gz"),
        // The build without page rendering, with stealth.
        (Tool::Obscura, "windows") => "obscura-x86_64-windows-no-render-stealth.zip".into(),
        (Tool::Obscura, "macos" | "linux") => format!("obscura-{arch}-{os}-no-render-stealth.tar.gz"),
        _ => return None,
    })
}

/// The first dotted number in a text (`DonSeTch 5.7.13`, `v1.1.31`), part by
/// part, so versions compare as numbers.
fn version_in(text: &str) -> Vec<u32> {
    text.split(|c: char| !c.is_ascii_digit() && c != '.')
        .find(|w| w.contains('.') && w.starts_with(|c: char| c.is_ascii_digit()))
        .map(|w| w.split('.').filter_map(|n| n.parse().ok()).collect())
        .unwrap_or_default()
}

/// One release from GitHub's API; its own message when it answers with an
/// error (a rate limit, a missing version).
async fn release(app: &AppContext, repo: &str, which: &str) -> Result<serde_json::Value, String> {
    let resp = app
        .client
        .get(format!("https://api.github.com/repos/{repo}/releases/{which}"))
        .header("Accept", "application/vnd.github+json")
        .timeout(Duration::from_secs(20))
        .send()
        .await
        .map_err(|e| e.to_string())?;
    let v: serde_json::Value = resp.json().await.map_err(|e| e.to_string())?;
    if v["tag_name"].is_string() {
        Ok(v)
    } else {
        Err(format!("{repo} {which}: {}", v["message"].as_str().unwrap_or("no release in the answer")))
    }
}

async fn download(app: &AppContext, url: &str, to: &Path) -> Result<(), String> {
    let bytes = app
        .client
        .get(url)
        .timeout(Duration::from_secs(600))
        .send()
        .await
        .map_err(|e| e.to_string())?
        .bytes()
        .await
        .map_err(|e| e.to_string())?;
    std::fs::write(to, &bytes).map_err(|e| e.to_string())
}

fn find_asset<'a>(release: &'a serde_json::Value, name: &str) -> Option<&'a serde_json::Value> {
    release["assets"].as_array()?.iter().find(|a| a["name"] == name)
}

/// Unpack an archive with the system `tar` (bsdtar on Windows reads zip).
async fn unpack(archive: &Path, into: &Path) -> Result<(), String> {
    std::fs::create_dir_all(into).map_err(|e| e.to_string())?;
    let out = tokio::process::Command::new("tar")
        .arg("-xf")
        .arg(archive)
        .arg("-C")
        .arg(into)
        .output()
        .await
        .map_err(|e| e.to_string())?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).into_owned());
    }
    Ok(())
}

/// Move every file of `from` (searched to two levels) into `to`, keeping a
/// `.bak` of each file replaced.
fn install_files(from: &Path, to: &Path) -> Result<Vec<String>, String> {
    std::fs::create_dir_all(to).map_err(|e| e.to_string())?;
    let mut files = Vec::new();
    let mut stack = vec![(from.to_path_buf(), 0)];
    while let Some((dir, depth)) = stack.pop() {
        for e in std::fs::read_dir(&dir).map_err(|e| e.to_string())?.flatten() {
            let p = e.path();
            if p.is_dir() && depth < 2 {
                stack.push((p, depth + 1));
            } else if p.is_file() {
                let name = e.file_name();
                let dst = to.join(&name);
                if dst.exists() {
                    let _ = std::fs::rename(&dst, dst.with_extension("bak"));
                }
                std::fs::rename(&p, &dst)
                    .or_else(|_| std::fs::copy(&p, &dst).map(|_| ()))
                    .map_err(|e| e.to_string())?;
                files.push(name.to_string_lossy().into_owned());
            }
        }
    }
    Ok(files)
}

/// Install one release of a tool into OmniSearch's tools folder, its archive
/// checked against the SHA256 GitHub publishes for it.
async fn install(app: &AppContext, r: &Release, release: &serde_json::Value) -> Result<String, String> {
    let (os, arch) = (std::env::consts::OS, std::env::consts::ARCH);
    let name = asset(r.tool, os, arch).ok_or_else(|| format!("{} has no build for {os} on {arch}", r.tool.name()))?;
    let tag = release["tag_name"].as_str().unwrap_or("?").to_string();
    let file = find_asset(release, &name).ok_or_else(|| format!("{tag} has no {name}"))?;
    let url = file["browser_download_url"].as_str().ok_or_else(|| format!("{tag}: no address for {name}"))?;
    let work = crate::config::data_dir()
        .join("browser-tmp")
        .join(format!("dl-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&work).map_err(|e| e.to_string())?;
    let archive = work.join(&name);
    download(app, url, &archive).await?;
    if let Some(want) = file["digest"].as_str().and_then(|d| d.strip_prefix("sha256:")) {
        let got = sha256_of(&archive)?;
        if !want.eq_ignore_ascii_case(&got) {
            let _ = std::fs::remove_dir_all(&work);
            return Err(format!("SHA256 mismatch for {name}: published {want}, downloaded {got}"));
        }
    }
    let unpacked = work.join("x");
    unpack(&archive, &unpacked).await?;
    let files = install_files(&unpacked, &tools::tools_dir().join(r.tool.name()))?;
    let _ = std::fs::remove_dir_all(&work);
    Ok(format!("{tag} ({} files)", files.len()))
}

fn sha256_of(path: &Path) -> Result<String, String> {
    use sha2::Digest;
    let bytes = std::fs::read(path).map_err(|e| e.to_string())?;
    Ok(sha2::Sha256::digest(&bytes).iter().map(|b| format!("{b:02x}")).collect())
}

/// `osearch update`: install the tools osearch needs, or bring them to the
/// versions it was tested with (`latest`: the newest). A newer one already
/// installed is kept. `check` only shows the versions.
pub async fn update(app: Arc<AppContext>, check: bool, latest: bool) -> Result<i32, SearchError> {
    let mut failed = false;
    for r in &RELEASES {
        let name = r.tool.name();
        let installed = tools::version(r.tool).await.unwrap_or_default();
        let shown = if installed.is_empty() { "not installed".to_string() } else { installed.clone() };
        if check {
            let newest = match release(&app, r.repo, "latest").await {
                Ok(v) => v["tag_name"].as_str().unwrap_or("?").to_string(),
                Err(e) => format!("unknown ({e})"),
            };
            println!("{name:<9} {shown} · tested with osearch: {} · newest: {newest}", r.tested);
            continue;
        }
        let which = if latest { "latest".to_string() } else { format!("tags/v{}", r.tested) };
        let own = tools::tools_dir().join(name).is_dir();
        // The tested version needs no look at GitHub when it is there.
        if own && !latest && version_in(&installed) >= version_in(r.tested) {
            println!("{name:<9} {shown}, up to date (tested with osearch: {})", r.tested);
            continue;
        }
        let done = match release(&app, r.repo, &which).await {
            Ok(v) if own && version_in(&installed) >= version_in(v["tag_name"].as_str().unwrap_or("")) => {
                println!("{name:<9} {shown}, up to date");
                continue;
            }
            Ok(v) => install(&app, r, &v).await,
            Err(e) => Err(e),
        };
        match done {
            Ok(v) => println!("{name:<9} installed {v}"),
            Err(e) => {
                println!("{name:<9} failed: {e}");
                failed = true;
            }
        }
    }
    for t in [Tool::Crwl, Tool::YtDlp, Tool::Gh] {
        let v = tools::version(t).await.unwrap_or_else(|| "not installed (optional)".into());
        println!("{:<9} {v}", t.name());
    }
    println!("crawl4ai, yt-dlp and gh are installed and updated by their own installers (pip, yt-dlp -U, your package manager).");
    Ok(if failed { 1 } else { 0 })
}

pub fn providers(app: &Arc<AppContext>) {
    println!("{:<12} {:<11} {:<6} modes", "engine", "configured", "cost");
    for p in crate::providers::build_providers(app) {
        let s = p.spec();
        let cost = if s.price.per_call == 0 {
            "free".to_string()
        } else {
            format!("${:.4}", s.price.per_call as f64 / 1e6)
        };
        let optional = if crate::providers::SOCIAL_PLATFORMS.contains(&s.name) {
            " (optional: only when a request names it)"
        } else {
            ""
        };
        println!(
            "{:<12} {:<11} {:<6} {}{optional}",
            s.name,
            if p.is_configured() { "yes" } else { "no" },
            cost,
            p.capabilities().join(",")
        );
    }
    println!("\nmodes:");
    for m in crate::registry::MODES {
        if m.mode == crate::types::Mode::Scrape {
            continue;
        }
        println!(
            "  {:<10} {} ({} input, {}): {}",
            m.mode.to_string(),
            m.description,
            m.input.as_str(),
            m.merge.as_str(),
            m.when_to_use
        );
    }
    println!(
        "\nfetch tiers: 0 site doors · 1 donsetch {} / direct / stealth · 2 {} {} / chromium {} · 3 crawl4ai {} / jina / keenable / tinyfish / firecrawl",
        mark(tools::locate(Tool::Donsetch).is_some()),
        crate::fetch::browser::light().map_or("light browser off", |t| t.name()),
        mark(crate::fetch::browser::light().is_some()),
        mark(crate::fetch::browser::chromium_path().is_some()),
        mark(tools::locate(Tool::Crwl).is_some()),
    );
}

fn mark(b: bool) -> &'static str {
    if b {
        "(ok)"
    } else {
        "(missing)"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Archive names as the three projects publish them: every system this
    /// osearch is built for gets one.
    #[test]
    fn every_system_gets_an_archive_that_exists() {
        const PUBLISHED: &[&str] = &[
            "donsetch-darwin-arm64.tar.gz",
            "donsetch-darwin-x64.tar.gz",
            "donsetch-linux-arm64.tar.gz",
            "donsetch-linux-x64.tar.gz",
            "donsetch-win32-x64.tar.gz",
            "moli-aarch64-apple-darwin.tar.gz",
            "moli-aarch64-pc-windows-msvc.zip",
            "moli-aarch64-unknown-linux-gnu.tar.gz",
            "moli-x86_64-apple-darwin.tar.gz",
            "moli-x86_64-pc-windows-msvc.zip",
            "moli-x86_64-unknown-linux-gnu.tar.gz",
            "obscura-aarch64-linux-no-render-stealth.tar.gz",
            "obscura-aarch64-macos-no-render-stealth.tar.gz",
            "obscura-x86_64-linux-no-render-stealth.tar.gz",
            "obscura-x86_64-macos-no-render-stealth.tar.gz",
            "obscura-x86_64-windows-no-render-stealth.zip",
        ];
        for os in ["windows", "linux", "macos"] {
            for arch in ["x86_64", "aarch64"] {
                for r in &RELEASES {
                    let name = asset(r.tool, os, arch).unwrap();
                    assert!(PUBLISHED.contains(&name.as_str()), "{os} {arch}: {name}");
                    assert!(os == "windows" || !(name.contains("win32") || name.contains("windows")), "{os}: {name}");
                }
            }
        }
    }

    #[test]
    fn versions_compare_as_numbers() {
        assert_eq!(version_in("DonSeTch 5.7.13"), vec![5, 7, 13]);
        assert!(version_in("moli 1.1.31") > version_in("v1.1.4"));
        assert!(version_in("installed") < version_in("0.2.9"));
    }
}
