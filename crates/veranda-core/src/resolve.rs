//! Discover upstream versions at run time.
//!
//! `versions(kind, platform)` returns every version Veranda can install from official sources,
//! newest first; `latest` is its first element. Every resolver is best-effort: a failure only
//! means the built-in manifest is used. Sources with real checksums are preferred; otherwise
//! HTTPS + trust-on-first-use.

use crate::download::{client, fetch_text};
use crate::manifest::{ArchiveType, Checksum, Kind, Manifest, Package, Part, parse_version};
use crate::platform::{Arch, Os, Platform};
use anyhow::{Context, Result, bail};
use serde::Deserialize;

/// Upper bound of versions returned per kind (keeps the UI list readable).
const MAX_VERSIONS: usize = 24;

fn pkg(kind: Kind, version: &str, p: Platform, source: &str, parts: Vec<Part>) -> Package {
    Package {
        kind,
        version: version.to_string(),
        os: p.os,
        arch: p.arch,
        parts,
        source: source.into(),
        notes: String::new(),
    }
}

fn part(url: String, checksum: Checksum, strip: u32) -> Part {
    Part {
        archive: ArchiveType::guess(&url),
        url,
        checksum,
        strip,
        dest: String::new(),
        file_name: String::new(),
    }
}

fn file_part(url: String, checksum: Checksum, file_name: &str) -> Part {
    Part {
        archive: ArchiveType::File,
        url,
        checksum,
        strip: 0,
        dest: String::new(),
        file_name: file_name.into(),
    }
}

/// Sort newest first, drop duplicates, cap the list.
fn finish(mut v: Vec<Package>) -> Vec<Package> {
    v.sort_by_key(|p| std::cmp::Reverse(parse_version(&p.version)));
    v.dedup_by(|a, b| a.version == b.version);
    v.truncate(MAX_VERSIONS);
    v
}

#[derive(Deserialize)]
struct GhAsset {
    name: String,
    browser_download_url: String,
    #[serde(default)]
    digest: Option<String>,
}

#[derive(Deserialize)]
struct GhRelease {
    tag_name: String,
    assets: Vec<GhAsset>,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    draft: bool,
}

async fn github_releases(c: &reqwest::Client, repo: &str, n: usize) -> Result<Vec<GhRelease>> {
    let text = fetch_text(
        c,
        &format!("https://api.github.com/repos/{repo}/releases?per_page={n}"),
    )
    .await?;
    let rels: Vec<GhRelease> = serde_json::from_str(&text).context("parsing GitHub releases")?;
    Ok(rels
        .into_iter()
        .filter(|r| !r.prerelease && !r.draft)
        .collect())
}

fn gh_checksum(asset: &GhAsset) -> Checksum {
    match asset
        .digest
        .as_deref()
        .and_then(|d| d.strip_prefix("sha256:"))
    {
        Some(h) if h.len() == 64 => Checksum::Sha256 { hex: h.to_string() },
        _ => Checksum::Tofu,
    }
}

/// Every installable version of `kind` for `p`, newest first.
pub async fn versions(kind: Kind, p: Platform) -> Result<Vec<Package>> {
    let c = client()?;
    let v = match kind {
        Kind::Php => php(&c, p).await?,
        Kind::MariaDb => mariadb(&c, p).await?,
        Kind::MySql => mysql(&c, p).await?,
        Kind::Node => node(&c, p).await?,
        Kind::Adminer => adminer(&c, p).await?,
        Kind::PhpMyAdmin => phpmyadmin(&c, p).await?,
        Kind::Nginx => nginx(&c, p).await?,
        Kind::Apache => apache(&c, p).await?,
        Kind::Postgres => postgres(&c, p).await?,
        Kind::Python => python(&c, p).await?,
        Kind::MongoDb => mongodb(&c, p).await?,
    };
    if v.is_empty() {
        bail!("no {kind} versions found upstream");
    }
    Ok(finish(v))
}

/// Newest package of `kind` for `p`, from upstream.
pub async fn latest(kind: Kind, p: Platform) -> Result<Package> {
    versions(kind, p)
        .await?
        .into_iter()
        .next()
        .context("empty version list")
}

/// Every version of every kind; failures are logged and skipped.
pub async fn versions_all(p: Platform) -> Manifest {
    let mut m = Manifest::default();
    for kind in Kind::ALL {
        match versions(kind, p).await {
            Ok(v) => m.packages.extend(v),
            Err(e) => tracing::warn!("resolve {kind}: {e:#}"),
        }
    }
    m
}

/// Newest of every kind; failures are logged and skipped.
pub async fn latest_all(p: Platform) -> Manifest {
    let mut m = versions_all(p).await;
    let mut seen = std::collections::HashSet::new();
    m.packages.retain(|pk| seen.insert(pk.kind));
    m
}

// ---------------------------------------------------------------- PHP

#[derive(Deserialize)]
struct WinBuild {
    zip: Option<WinFile>,
}
#[derive(Deserialize)]
struct WinFile {
    path: String,
    sha256: String,
}

async fn php(c: &reqwest::Client, p: Platform) -> Result<Vec<Package>> {
    match p.os {
        Os::Windows => {
            let text = fetch_text(
                c,
                "https://downloads.php.net/~windows/releases/releases.json",
            )
            .await?;
            let map: serde_json::Map<String, serde_json::Value> = serde_json::from_str(&text)?;
            let mut out = Vec::new();
            for (branch, entry) in &map {
                // 8.1 and newer only; older branches are end-of-life.
                if parse_version(branch) < parse_version("8.1") {
                    continue;
                }
                let Some(version) = entry.get("version").and_then(|v| v.as_str()) else {
                    continue;
                };
                let Some(obj) = entry.as_object() else {
                    continue;
                };
                let Some(key) = obj
                    .keys()
                    .find(|k| k.starts_with("nts-vs") && k.ends_with("-x64"))
                else {
                    continue;
                };
                let Ok(build) = serde_json::from_value::<WinBuild>(entry[key].clone()) else {
                    continue;
                };
                let Some(zip) = build.zip else { continue };
                let url = format!("https://downloads.php.net/~windows/releases/{}", zip.path);
                out.push(pkg(
                    Kind::Php,
                    version,
                    p,
                    "php.net",
                    vec![part(url, Checksum::Sha256 { hex: zip.sha256 }, 0)],
                ));
            }
            Ok(out)
        }
        _ => {
            let text = fetch_text(c, &format!("{STATIC_PHP_BULK}/?format=json")).await?;
            static_php(&text, p)
        }
    }
}

const STATIC_PHP_BULK: &str = "https://dl.static-php.dev/static-php-cli/bulk";

/// File names of a static-php.dev `?format=json` listing: a plain array, or an object wrapping one.
fn listing_names(text: &str) -> Result<Vec<String>> {
    let v: serde_json::Value =
        serde_json::from_str(text).context("parsing static-php.dev listing")?;
    let items = match &v {
        serde_json::Value::Array(a) => a,
        serde_json::Value::Object(o) => o
            .values()
            .find_map(|x| x.as_array())
            .context("no file list in static-php.dev listing")?,
        _ => bail!("unexpected static-php.dev listing"),
    };
    Ok(items
        .iter()
        .filter_map(|e| e.as_str().or_else(|| e.get("name")?.as_str()))
        .map(|n| n.rsplit('/').next().unwrap_or(n).to_string())
        .collect())
}

/// PHP builds with both cli and fpm for `p`, newest 4 patches of every branch from 8.1 on.
fn static_php(text: &str, p: Platform) -> Result<Vec<Package>> {
    let names = listing_names(text)?;
    let listed: std::collections::HashSet<&str> = names.iter().map(String::as_str).collect();
    let os = if p.os == Os::Macos { "macos" } else { "linux" };
    let arch = match p.arch {
        Arch::X86_64 => "x86_64",
        Arch::Aarch64 => "aarch64",
    };
    let re = regex::Regex::new(&format!(
        r"^php-(\d+\.\d+\.\d+)-(cli|fpm)-{os}-{arch}\.tar\.gz$"
    ))?;
    // (cli, fpm) presence per version; a name listed twice cannot stand in for the other part.
    let mut have: std::collections::HashMap<String, (bool, bool)> = Default::default();
    for n in &names {
        if let Some(m) = re.captures(n) {
            let e = have.entry(m[1].to_string()).or_default();
            if &m[2] == "cli" {
                e.0 = true;
            } else {
                e.1 = true;
            }
        }
    }
    let sum = |file: &str| -> Checksum {
        let sha = format!("{file}.sha256");
        if listed.contains(sha.as_str()) {
            Checksum::Remote {
                url: format!("{STATIC_PHP_BULK}/{sha}"),
                name: file.to_string(),
            }
        } else {
            Checksum::Tofu
        }
    };
    let mut out: Vec<Package> = have
        .into_iter()
        .filter(|(v, (cli, fpm))| *cli && *fpm && parse_version(v) >= parse_version("8.1"))
        .map(|(v, _)| {
            let parts = ["cli", "fpm"]
                .iter()
                .map(|sapi| {
                    let file = format!("php-{v}-{sapi}-{os}-{arch}.tar.gz");
                    part(format!("{STATIC_PHP_BULK}/{file}"), sum(&file), 0)
                })
                .collect();
            pkg(Kind::Php, &v, p, "static-php.dev", parts)
        })
        .collect();
    out.sort_by_key(|x| std::cmp::Reverse(parse_version(&x.version)));
    let mut per_branch: std::collections::HashMap<String, usize> = Default::default();
    out.retain(|x| {
        let n = per_branch
            .entry(crate::manifest::version_branch(&x.version))
            .or_default();
        *n += 1;
        *n <= 4
    });
    Ok(out)
}

// ---------------------------------------------------------------- GitHub hosted

async fn adminer(c: &reqwest::Client, p: Platform) -> Result<Vec<Package>> {
    let mut out = Vec::new();
    for rel in github_releases(c, "vrana/adminer", 8).await? {
        let v = rel.tag_name.trim_start_matches('v').to_string();
        let name = format!("adminer-{v}.php");
        if let Some(asset) = rel.assets.iter().find(|a| a.name == name) {
            out.push(pkg(
                Kind::Adminer,
                &v,
                p,
                "github",
                vec![file_part(
                    asset.browser_download_url.clone(),
                    gh_checksum(asset),
                    "index.php",
                )],
            ));
        }
    }
    Ok(out)
}

// ---------------------------------------------------------------- MariaDB / MySQL

#[derive(Deserialize)]
struct MariaDbLatest {
    releases: std::collections::BTreeMap<String, MariaDbRelease>,
}

#[derive(Deserialize)]
struct MariaDbRelease {
    release_id: String,
    files: Vec<MariaDbFile>,
}

#[derive(Deserialize)]
struct MariaDbFile {
    file_name: String,
    file_download_url: String,
    checksum: Option<MariaDbSum>,
}

#[derive(Deserialize)]
struct MariaDbSum {
    sha256sum: Option<String>,
}

/// Archive name of the MariaDB server. A release also lists plugins, debug builds and other
/// packages with the same ending, so only this exact name is the server.
fn mariadb_server_file(version: &str, p: Platform) -> Result<String> {
    Ok(match (p.os, p.arch) {
        (Os::Linux, Arch::X86_64) => format!("mariadb-{version}-linux-systemd-x86_64.tar.gz"),
        (Os::Linux, Arch::Aarch64) => format!("mariadb-{version}-linux-systemd-aarch64.tar.gz"),
        (Os::Windows, Arch::X86_64) => format!("mariadb-{version}-winx64.zip"),
        _ => bail!("MariaDB has no official binaries for {p}; use MySQL or `brew install mariadb`"),
    })
}

fn mariadb_server(rel: &MariaDbRelease, p: Platform) -> Result<Package> {
    let name = mariadb_server_file(&rel.release_id, p)?;
    let f = rel
        .files
        .iter()
        .find(|f| f.file_name == name)
        // The UI matches this text to show a translated message.
        .with_context(|| {
            format!(
                "MariaDB {} has no server package for {p}: {name} is not in the official file list",
                rel.release_id
            )
        })?;
    let url = f.file_download_url.replacen("http://", "https://", 1);
    let checksum = match f.checksum.as_ref().and_then(|s| s.sha256sum.clone()) {
        Some(h) => Checksum::Sha256 { hex: h },
        None => Checksum::Tofu,
    };
    Ok(pkg(
        Kind::MariaDb,
        &rel.release_id,
        p,
        "mariadb.org",
        vec![part(url, checksum, 1)],
    ))
}

async fn mariadb(c: &reqwest::Client, p: Platform) -> Result<Vec<Package>> {
    #[derive(Deserialize)]
    struct Majors {
        major_releases: Vec<Major>,
    }
    #[derive(Deserialize)]
    struct Major {
        release_id: String,
        release_status: String,
    }
    // Unsupported platforms are refused before any request.
    mariadb_server_file("0", p)?;
    let text = fetch_text(c, "https://downloads.mariadb.org/rest-api/mariadb/").await?;
    let majors: Majors = serde_json::from_str(&text)?;
    let mut out = Vec::new();
    let mut missing: Option<anyhow::Error> = None;
    for major in majors
        .major_releases
        .iter()
        .filter(|m| m.release_status == "Stable")
    {
        let Ok(text) = fetch_text(
            c,
            &format!(
                "https://downloads.mariadb.org/rest-api/mariadb/{}/latest/",
                major.release_id
            ),
        )
        .await
        else {
            continue;
        };
        let Ok(latest) = serde_json::from_str::<MariaDbLatest>(&text) else {
            continue;
        };
        let Some(rel) = latest.releases.values().next() else {
            continue;
        };
        match mariadb_server(rel, p) {
            Ok(x) => out.push(x),
            Err(e) => {
                tracing::warn!("{e:#}");
                missing.get_or_insert(e);
            }
        }
    }
    // One release without a server package is left out; the error counts only when none has one.
    match missing {
        Some(e) if out.is_empty() => Err(e),
        _ => Ok(out),
    }
}

/// MySQL has no version API; probe the CDN for newer patch releases of each supported branch.
async fn mysql(c: &reqwest::Client, p: Platform) -> Result<Vec<Package>> {
    // Seed = newest patch known at release time; the probe looks for later ones.
    const SEEDS: [(&str, &str); 3] = [("9.7", "9.7.4"), ("8.4", "8.4.13"), ("8.0", "8.0.46")];
    let file = |v: &str| -> String {
        match (p.os, p.arch) {
            (Os::Windows, _) => format!("mysql-{v}-winx64.zip"),
            (Os::Linux, Arch::X86_64) => format!("mysql-{v}-linux-glibc2.28-x86_64.tar.xz"),
            (Os::Linux, Arch::Aarch64) => format!("mysql-{v}-linux-glibc2.28-aarch64.tar.xz"),
            (Os::Macos, Arch::Aarch64) => format!("mysql-{v}-macos15-arm64.tar.gz"),
            (Os::Macos, Arch::X86_64) => format!("mysql-{v}-macos15-x86_64.tar.gz"),
        }
    };
    let mut probes: Vec<(u64, u64, u64)> = SEEDS
        .iter()
        .filter_map(|(_, seed)| match parse_version(seed).0.as_slice() {
            [a, b, c, ..] => Some((*a, *b, *c)),
            _ => None,
        })
        .collect();
    // Next minor and next major after the newest seed: listed only when found on the same CDN.
    if let Some(&(a, b, _)) = probes.iter().max() {
        probes.push((a, b + 1, 0));
        probes.push((a + 1, 0, 0));
    }
    let mut out = Vec::new();
    for (major, minor, patch) in probes {
        let branch = format!("{major}.{minor}");
        let mut best: Option<Package> = None;
        for next in patch..=(patch + 6) {
            let v = format!("{major}.{minor}.{next}");
            let name = file(&v);
            let url = format!("https://cdn.mysql.com/Downloads/MySQL-{branch}/{name}");
            match fetch_text(c, &format!("{url}.md5")).await {
                Ok(text) => {
                    if let Some(h) = crate::download::find_in_checksum_file(&text, &name) {
                        best = Some(pkg(
                            Kind::MySql,
                            &v,
                            p,
                            "mysql.com",
                            vec![part(url, Checksum::Md5 { hex: h }, 1)],
                        ));
                    }
                }
                Err(_) => {
                    if next > patch {
                        break;
                    }
                }
            }
        }
        if let Some(b) = best {
            out.push(b);
        }
    }
    Ok(out)
}

// ---------------------------------------------------------------- Node / Composer / phpMyAdmin / nginx / Apache / CA bundle

async fn node(c: &reqwest::Client, p: Platform) -> Result<Vec<Package>> {
    #[derive(Deserialize)]
    struct Entry {
        version: String,
        lts: serde_json::Value,
    }
    let text = fetch_text(c, "https://nodejs.org/dist/index.json").await?;
    let entries: Vec<Entry> = serde_json::from_str(&text)?;
    let name = |v: &str| match (p.os, p.arch) {
        (Os::Linux, Arch::X86_64) => format!("node-v{v}-linux-x64.tar.xz"),
        (Os::Linux, Arch::Aarch64) => format!("node-v{v}-linux-arm64.tar.xz"),
        (Os::Macos, Arch::X86_64) => format!("node-v{v}-darwin-x64.tar.gz"),
        (Os::Macos, Arch::Aarch64) => format!("node-v{v}-darwin-arm64.tar.gz"),
        (Os::Windows, Arch::X86_64) => format!("node-v{v}-win-x64.zip"),
        (Os::Windows, Arch::Aarch64) => format!("node-v{v}-win-arm64.zip"),
    };
    // Newest release of each LTS major (index.json is newest first).
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for e in entries
        .iter()
        .filter(|e| e.lts.as_bool() != Some(false) && !e.version.contains('-'))
    {
        let v = e.version.trim_start_matches('v').to_string();
        let major = parse_version(&v).0.first().copied().unwrap_or(0);
        if !seen.insert(major) {
            continue;
        }
        let n = name(&v);
        out.push(pkg(
            Kind::Node,
            &v,
            p,
            "nodejs.org",
            vec![part(
                format!("https://nodejs.org/dist/v{v}/{n}"),
                Checksum::Remote {
                    url: format!("https://nodejs.org/dist/v{v}/SHASUMS256.txt"),
                    name: n,
                },
                1,
            )],
        ));
        if out.len() >= 4 {
            break;
        }
    }
    Ok(out)
}

async fn phpmyadmin(c: &reqwest::Client, p: Platform) -> Result<Vec<Package>> {
    #[derive(Deserialize)]
    struct V {
        releases: Vec<R>,
    }
    #[derive(Deserialize)]
    struct R {
        version: String,
    }
    let text = fetch_text(c, "https://www.phpmyadmin.net/home_page/version.json").await?;
    let v: V = serde_json::from_str(&text)?;
    Ok(v.releases
        .iter()
        .map(|r| {
            let name = format!("phpMyAdmin-{}-all-languages.zip", r.version);
            let url = format!(
                "https://files.phpmyadmin.net/phpMyAdmin/{}/{name}",
                r.version
            );
            pkg(
                Kind::PhpMyAdmin,
                &r.version,
                p,
                "phpmyadmin.net",
                vec![part(
                    url.clone(),
                    Checksum::Remote {
                        url: format!("{url}.sha256"),
                        name,
                    },
                    1,
                )],
            )
        })
        .collect())
}

async fn nginx(c: &reqwest::Client, p: Platform) -> Result<Vec<Package>> {
    if p.os != Os::Windows {
        bail!("nginx on Linux/macOS comes from the system package manager (apt/brew)");
    }
    let text = fetch_text(c, "https://nginx.org/en/download.html").await?;
    let re = regex::Regex::new(r"/download/nginx-(\d+\.\d+\.\d+)\.zip")?;
    let mut seen = std::collections::HashSet::new();
    Ok(re
        .captures_iter(&text)
        .map(|m| m[1].to_string())
        .filter(|v| seen.insert(v.clone()))
        .map(|v| {
            pkg(
                Kind::Nginx,
                &v,
                p,
                "nginx.org",
                vec![part(
                    format!("https://nginx.org/download/nginx-{v}.zip"),
                    Checksum::Tofu,
                    1,
                )],
            )
        })
        .collect())
}

async fn apache(c: &reqwest::Client, p: Platform) -> Result<Vec<Package>> {
    if p.os != Os::Windows {
        bail!("Apache on Linux/macOS comes from the system package manager (apt/brew)");
    }
    let text = fetch_text(c, "https://www.apachelounge.com/download/").await?;
    let re = regex::Regex::new(
        r"/download/(VS\d+)/binaries/(httpd-(\d+\.\d+\.\d+-\d+)-Win64-VS\d+\.zip)",
    )?;
    let mut seen = std::collections::HashSet::new();
    Ok(re
        .captures_iter(&text)
        .map(|m| (m[1].to_string(), m[2].to_string(), m[3].to_string()))
        .filter(|(_, _, v)| seen.insert(v.clone()))
        .map(|(vs, name, ver)| {
            let url = format!("https://www.apachelounge.com/download/{vs}/binaries/{name}");
            pkg(
                Kind::Apache,
                &ver,
                p,
                "apachelounge.com",
                vec![part(
                    url.clone(),
                    Checksum::Remote {
                        url: format!("{url}.txt"),
                        name,
                    },
                    1,
                )],
            )
        })
        .collect())
}

// ---------------------------------------------------------------- PostgreSQL / Python / Go / Bun

/// zonky.io publishes the official PostgreSQL binaries as Maven artifacts (jar = zip holding one
/// `.txz`), with a `.sha256` next to every jar.
async fn postgres(c: &reqwest::Client, p: Platform) -> Result<Vec<Package>> {
    let artifact = match (p.os, p.arch) {
        (Os::Linux, Arch::X86_64) => "linux-amd64",
        (Os::Linux, Arch::Aarch64) => "linux-arm64v8",
        (Os::Macos, Arch::X86_64) => "darwin-amd64",
        (Os::Macos, Arch::Aarch64) => "darwin-arm64v8",
        (Os::Windows, Arch::X86_64) => "windows-amd64",
        (Os::Windows, Arch::Aarch64) => bail!("no PostgreSQL build for Windows on ARM"),
    };
    let base = format!(
        "https://repo1.maven.org/maven2/io/zonky/test/postgres/embedded-postgres-binaries-{artifact}"
    );
    let text = fetch_text(c, &format!("{base}/maven-metadata.xml")).await?;
    let re = regex::Regex::new(r"<version>(\d+)\.(\d+)\.(\d+)</version>")?;
    let mut versions: Vec<String> = re
        .captures_iter(&text)
        .filter(|m| m[1].parse::<u32>().unwrap_or(0) >= 13)
        .map(|m| format!("{}.{}.{}", &m[1], &m[2], &m[3]))
        .collect();
    versions.sort_by_key(|v| std::cmp::Reverse(parse_version(v)));
    versions.dedup();
    Ok(versions
        .into_iter()
        .take(MAX_VERSIONS)
        .map(|v| {
            let url = format!("{base}/{v}/embedded-postgres-binaries-{artifact}-{v}.jar");
            let mut pt = part(
                url.clone(),
                Checksum::Remote {
                    url: format!("{url}.sha256"),
                    name: String::new(),
                },
                0,
            );
            pt.archive = ArchiveType::Zip;
            pkg(Kind::Postgres, &v, p, "zonky.io / maven central", vec![pt])
        })
        .collect())
}

/// python-build-standalone: one release holds every CPython version; SHA256SUMS lists them all.
async fn python(c: &reqwest::Client, p: Platform) -> Result<Vec<Package>> {
    let triple = match (p.os, p.arch) {
        (Os::Linux, Arch::X86_64) => "x86_64-unknown-linux-gnu",
        (Os::Linux, Arch::Aarch64) => "aarch64-unknown-linux-gnu",
        (Os::Macos, Arch::X86_64) => "x86_64-apple-darwin",
        (Os::Macos, Arch::Aarch64) => "aarch64-apple-darwin",
        (Os::Windows, Arch::X86_64) => "x86_64-pc-windows-msvc",
        (Os::Windows, Arch::Aarch64) => "aarch64-pc-windows-msvc",
    };
    let mut out = Vec::new();
    let re = regex::Regex::new(&format!(
        r"^cpython-(\d+\.\d+\.\d+)\+(\d+)-{}-install_only_stripped\.tar\.gz$",
        regex::escape(triple)
    ))?;
    for rel in github_releases(c, "astral-sh/python-build-standalone", 2).await? {
        let Some(sums) = rel.assets.iter().find(|a| a.name == "SHA256SUMS") else {
            continue;
        };
        for a in &rel.assets {
            let Some(m) = re.captures(&a.name) else {
                continue;
            };
            out.push(pkg(
                Kind::Python,
                &m[1],
                p,
                "python-build-standalone",
                vec![part(
                    a.browser_download_url.clone(),
                    Checksum::Remote {
                        url: sums.browser_download_url.clone(),
                        name: a.name.clone(),
                    },
                    1,
                )],
            ));
        }
        if !out.is_empty() {
            break;
        }
    }
    Ok(out)
}

// ---------------------------------------------------------------- MongoDB / Meilisearch / Qdrant / Java / Deno / Zig / .NET

/// MongoDB publishes `current.json` with every production release and a sha256 per archive.
async fn mongodb(c: &reqwest::Client, p: Platform) -> Result<Vec<Package>> {
    #[derive(Deserialize)]
    struct Index {
        versions: Vec<Ver>,
    }
    #[derive(Deserialize)]
    struct Ver {
        version: String,
        #[serde(default)]
        production_release: bool,
        downloads: Vec<Dl>,
    }
    #[derive(Deserialize)]
    struct Dl {
        #[serde(default)]
        target: String,
        #[serde(default)]
        arch: String,
        #[serde(default)]
        edition: String,
        archive: Archive,
    }
    #[derive(Deserialize)]
    struct Archive {
        url: String,
        #[serde(default)]
        sha256: String,
    }
    // (target, arch, edition) MongoDB uses for this platform
    let want: (&str, &str, &str) = match (p.os, p.arch) {
        (Os::Linux, Arch::X86_64) => ("ubuntu2404", "x86_64", "targeted"),
        (Os::Linux, Arch::Aarch64) => ("ubuntu2404", "aarch64", "targeted"),
        (Os::Macos, Arch::X86_64) => ("macos", "x86_64", "base"),
        (Os::Macos, Arch::Aarch64) => ("macos", "arm64", "base"),
        (Os::Windows, Arch::X86_64) => ("windows", "x86_64", "base"),
        (Os::Windows, Arch::Aarch64) => bail!("no MongoDB build for Windows on ARM"),
    };
    let text = fetch_text(c, "https://downloads.mongodb.org/current.json").await?;
    let idx: Index = serde_json::from_str(&text).context("parsing current.json")?;
    Ok(idx
        .versions
        .into_iter()
        .filter(|v| v.production_release)
        .filter_map(|v| {
            let dl = v
                .downloads
                .into_iter()
                .find(|d| d.target == want.0 && d.arch == want.1 && d.edition == want.2)?;
            let checksum = if dl.archive.sha256.len() == 64 {
                Checksum::Sha256 {
                    hex: dl.archive.sha256,
                }
            } else {
                Checksum::Tofu
            };
            Some(pkg(
                Kind::MongoDb,
                &v.version,
                p,
                "mongodb.com",
                vec![part(dl.archive.url, checksum, 1)],
            ))
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    const LINUX: Platform = Platform {
        os: Os::Linux,
        arch: Arch::X86_64,
    };

    fn listing(names: &[String]) -> String {
        let v: Vec<_> = names
            .iter()
            .map(|n| serde_json::json!({ "name": n, "size": 1 }))
            .collect();
        serde_json::to_string(&v).unwrap()
    }

    fn both(vs: &[&str]) -> Vec<String> {
        vs.iter()
            .flat_map(|v| {
                [
                    format!("php-{v}-cli-linux-x86_64.tar.gz"),
                    format!("php-{v}-fpm-linux-x86_64.tar.gz"),
                ]
            })
            .collect()
    }

    fn versions_of(pk: &[Package]) -> Vec<&str> {
        pk.iter().map(|p| p.version.as_str()).collect()
    }

    const ARM: Platform = Platform {
        os: Os::Linux,
        arch: Arch::Aarch64,
    };
    const WINDOWS: Platform = Platform {
        os: Os::Windows,
        arch: Arch::X86_64,
    };

    fn mariadb_release(version: &str, names: &[&str]) -> MariaDbRelease {
        let files: Vec<_> = names
            .iter()
            .map(|n| {
                serde_json::json!({
                    "file_name": n,
                    "file_download_url": format!("http://example.test/{version}/{n}"),
                    "os": "Linux", "cpu": "x86_64",
                    "checksum": { "sha256sum": format!("hash of {n}") }
                })
            })
            .collect();
        let text = serde_json::json!({
            "releases": { version: { "release_id": version, "files": files } }
        })
        .to_string();
        serde_json::from_str::<MariaDbLatest>(&text)
            .unwrap()
            .releases
            .into_values()
            .next()
            .unwrap()
    }

    const TIDESDB: &str = "mariadb-plugin-tidesdb-13.1.2-5.2.1-linux-systemd-x86_64.tar.gz";

    #[test]
    fn mariadb_plugin_listed_first_is_not_the_server() {
        let server = "mariadb-13.1.2-linux-systemd-x86_64.tar.gz";
        let rel = mariadb_release("13.1.2", &[TIDESDB, server]);
        let got = mariadb_server(&rel, LINUX).unwrap();
        assert_eq!(got.version, "13.1.2");
        assert_eq!(
            got.parts[0].url,
            format!("https://example.test/13.1.2/{server}")
        );
        assert_eq!(
            got.parts[0].checksum,
            Checksum::Sha256 {
                hex: format!("hash of {server}")
            }
        );
    }

    #[test]
    fn mariadb_without_exact_server_name_is_an_error() {
        for other in [
            TIDESDB,
            "mariadb-debug-13.1.2-linux-systemd-x86_64.tar.gz",
            "mariadb-13.1.2-linux-systemd-x86_64-debug.tar.gz",
            "mariadb-13.1.2-linux-x86_64.tar.gz",
            "mariadb-13.1.2-linux-systemd-aarch64.tar.gz",
            "mariadb-13.1.1-linux-systemd-x86_64.tar.gz",
            "mariadb-13.1.20-linux-systemd-x86_64.tar.gz",
            "mariadb-13.1.2-winx64.zip",
        ] {
            let e = mariadb_server(&mariadb_release("13.1.2", &[other]), LINUX)
                .expect_err(other)
                .to_string();
            assert!(e.contains("MariaDB 13.1.2 has no server package"), "{e}");
        }
    }

    #[test]
    fn mariadb_names_follow_the_platform() {
        let names = [
            "mariadb-plugin-tidesdb-13.1.2-5.2.1-winx64.zip",
            "mariadb-13.1.2-winx64-debugsymbols.zip",
            "mariadb-13.1.2-winx64.zip",
            "mariadb-13.1.2-linux-systemd-x86_64.tar.gz",
            "mariadb-13.1.2-linux-systemd-aarch64.tar.gz",
        ];
        let rel = mariadb_release("13.1.2", &names);
        for (p, want) in [(WINDOWS, names[2]), (LINUX, names[3]), (ARM, names[4])] {
            let url = &mariadb_server(&rel, p).unwrap().parts[0].url;
            assert_eq!(url.rsplit('/').next(), Some(want));
        }
        let plugin_only = mariadb_release("13.1.2", &names[..2]);
        assert!(mariadb_server(&plugin_only, WINDOWS).is_err());
    }

    #[test]
    fn mariadb_names_match_the_built_in_list() {
        let m = Manifest::builtin().unwrap();
        let mut seen = 0;
        for x in m.packages.iter().filter(|x| x.kind == Kind::MariaDb) {
            let name = mariadb_server_file(&x.version, x.platform()).unwrap();
            assert!(x.parts[0].url.ends_with(&format!("/{name}")));
            seen += 1;
        }
        assert!(seen > 0);
    }

    #[test]
    fn static_php_numeric_order_and_pairs() {
        let mut names = both(&["8.5.8", "8.5.13", "8.4.20", "8.0.30"]);
        for n in [
            "php-8.5.14-cli-linux-x86_64.tar.gz",
            "php-8.5.14-cli-linux-x86_64.tar.gz",
            "php-8.5.15-fpm-linux-x86_64.tar.gz",
            "php-8.5.16-cli-linux-aarch64.tar.gz",
            "php-8.5.16-fpm-linux-x86_64.tar.gz",
        ] {
            names.push(n.into());
        }
        let out = static_php(&listing(&names), LINUX).unwrap();
        assert_eq!(versions_of(&out), ["8.5.13", "8.5.8", "8.4.20"]);
        assert_eq!(
            out[0].parts[1].url,
            format!("{STATIC_PHP_BULK}/php-8.5.13-fpm-linux-x86_64.tar.gz")
        );
    }

    #[test]
    fn static_php_keeps_four_per_branch() {
        let names = both(&["8.5.9", "8.5.10", "8.5.11", "8.5.12", "8.5.13", "8.4.1"]);
        let out = static_php(&listing(&names), LINUX).unwrap();
        assert_eq!(
            versions_of(&out),
            ["8.5.13", "8.5.12", "8.5.11", "8.5.10", "8.4.1"]
        );
    }

    #[test]
    fn static_php_uses_listed_sha256() {
        let mut names = both(&["8.5.13"]);
        names.push("php-8.5.13-cli-linux-x86_64.tar.gz.sha256".into());
        let wrapped = format!("{{\"files\":{}}}", listing(&names));
        let out = static_php(&wrapped, LINUX).unwrap();
        assert_eq!(
            out[0].parts[0].checksum,
            Checksum::Remote {
                url: format!("{STATIC_PHP_BULK}/php-8.5.13-cli-linux-x86_64.tar.gz.sha256"),
                name: "php-8.5.13-cli-linux-x86_64.tar.gz".into(),
            }
        );
        assert_eq!(out[0].parts[1].checksum, Checksum::Tofu);
    }
}
