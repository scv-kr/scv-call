//! `scv-call update`: replace this binary with the latest GitHub release.
//!
//! The release workflow publishes `scv-call-v<version>-<target>.tar.gz` with a
//! `.sha256` file next to it. Update downloads the archive for this machine,
//! checks the SHA-256, unpacks it with `tar`, makes sure the new binary
//! reports the expected version and then renames it over the running
//! executable, so a failed step leaves the installed binary untouched.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

/// The public repository's latest (non-prerelease) release.
pub(crate) const RELEASES_API: &str =
    "https://api.github.com/repos/scv-kr/scv-call/releases/latest";
const MAX_METADATA_BYTES: usize = 1024 * 1024;
const MAX_ARCHIVE_BYTES: usize = 64 * 1024 * 1024;
const MAX_CHECKSUM_BYTES: usize = 4096;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Debug, Deserialize)]
struct Release {
    tag_name: String,
    #[serde(default)]
    assets: Vec<Asset>,
}

#[derive(Debug, Deserialize)]
struct Asset {
    name: String,
    browser_download_url: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Outcome {
    pub current: String,
    pub latest: String,
    pub update_available: bool,
    pub updated: bool,
    pub path: PathBuf,
}

impl Outcome {
    pub(crate) fn to_json(&self, service_restarted: bool) -> Value {
        json!({
            "current": self.current,
            "latest": self.latest,
            "update_available": self.update_available,
            "updated": self.updated,
            "path": self.path,
            "service_restarted": service_restarted,
        })
    }
}

/// Release target of this build, or `None` where no release binary exists.
pub(crate) fn target_triple() -> Option<&'static str> {
    if !cfg!(target_os = "linux") {
        return None;
    }
    if cfg!(target_arch = "x86_64") {
        Some("x86_64-unknown-linux-gnu")
    } else if cfg!(target_arch = "aarch64") {
        Some("aarch64-unknown-linux-gnu")
    } else {
        None
    }
}

/// `MAJOR.MINOR.PATCH`, with an optional leading `v`. Prerelease or build
/// suffixes are not release versions and are refused.
pub(crate) fn parse_version(text: &str) -> Option<(u64, u64, u64)> {
    let text = text.strip_prefix('v').unwrap_or(text);
    let mut parts = text.split('.');
    let mut next = || -> Option<u64> {
        let part = parts.next()?;
        if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        part.parse().ok()
    };
    let version = (next()?, next()?, next()?);
    if parts.next().is_some() {
        return None;
    }
    Some(version)
}

/// The SHA-256 in a `sha256sum` line for `name`.
pub(crate) fn parse_checksum(text: &str, name: &str) -> Option<String> {
    let mut fields = text.split_whitespace();
    let digest = fields.next()?;
    let file = fields.next()?.trim_start_matches('*');
    if file != name || digest.len() != 64 || !digest.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    Some(digest.to_ascii_lowercase())
}

/// The installed path of the running executable, without the ` (deleted)`
/// suffix Linux adds once the file was replaced.
pub(crate) fn current_exe() -> Result<PathBuf> {
    let exe = std::env::current_exe().context("Failed to locate the current executable")?;
    let text = exe.to_string_lossy();
    Ok(PathBuf::from(
        text.strip_suffix(" (deleted)").unwrap_or(&text),
    ))
}

fn client() -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .user_agent(concat!("scv-call/", env!("CARGO_PKG_VERSION")))
        .timeout(REQUEST_TIMEOUT)
        .build()
        .context("Failed to build the HTTP client")
}

async fn fetch(client: &reqwest::Client, url: &str, limit: usize) -> Result<Vec<u8>> {
    let mut response = client
        .get(url)
        .header(
            "accept",
            "application/vnd.github+json, application/octet-stream",
        )
        .send()
        .await
        .with_context(|| format!("Failed to reach {url}"))?;
    let status = response.status();
    if !status.is_success() {
        bail!("{url} answered HTTP {status}");
    }
    if response
        .content_length()
        .is_some_and(|length| length > limit as u64)
    {
        bail!("{url} is larger than {limit} bytes");
    }
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .with_context(|| format!("Failed to read {url}"))?
    {
        if body.len() + chunk.len() > limit {
            bail!("{url} is larger than {limit} bytes");
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// Check `api` for a newer release and, unless `check_only`, install it over
/// `exe`. `current` is this build's version.
pub(crate) async fn update(
    api: &str,
    exe: &Path,
    current: &str,
    target: &str,
    check_only: bool,
) -> Result<Outcome> {
    let current_version = parse_version(current)
        .with_context(|| format!("Unrecognized current version {current}"))?;
    let client = client()?;
    let release: Release = serde_json::from_slice(&fetch(&client, api, MAX_METADATA_BYTES).await?)
        .context("Failed to parse the release metadata")?;
    let latest_version = parse_version(&release.tag_name)
        .with_context(|| format!("Unrecognized release tag {}", release.tag_name))?;
    let latest = format!(
        "{}.{}.{}",
        latest_version.0, latest_version.1, latest_version.2
    );
    let mut outcome = Outcome {
        current: current.to_string(),
        latest: latest.clone(),
        update_available: latest_version > current_version,
        updated: false,
        path: exe.to_path_buf(),
    };
    if !outcome.update_available || check_only {
        return Ok(outcome);
    }

    let stem = format!("scv-call-{}-{target}", release.tag_name);
    let archive_name = format!("{stem}.tar.gz");
    let checksum_name = format!("{archive_name}.sha256");
    let asset = |name: &str| {
        release
            .assets
            .iter()
            .find(|asset| asset.name == name)
            .with_context(|| format!("Release {} has no {name}", release.tag_name))
    };
    let archive_url = asset(&archive_name)?.browser_download_url.clone();
    let checksum_url = asset(&checksum_name)?.browser_download_url.clone();
    let checksum_text = fetch(&client, &checksum_url, MAX_CHECKSUM_BYTES).await?;
    let expected = parse_checksum(&String::from_utf8_lossy(&checksum_text), &archive_name)
        .with_context(|| format!("{checksum_name} does not hold a SHA-256 for {archive_name}"))?;
    let archive = fetch(&client, &archive_url, MAX_ARCHIVE_BYTES).await?;
    let actual = format!("{:x}", Sha256::digest(&archive));
    if actual != expected {
        bail!("SHA-256 mismatch for {archive_name}: expected {expected}, got {actual}");
    }

    let exe = exe.to_path_buf();
    let stem_for_install = stem.clone();
    tokio::task::spawn_blocking(move || install(&exe, &archive, &stem_for_install, &latest))
        .await
        .context("The update task failed")??;
    outcome.updated = true;
    Ok(outcome)
}

/// Unpack `archive` next to `exe`, check the new binary and rename it over
/// `exe`. The scratch directory is removed whether or not this succeeds.
fn install(exe: &Path, archive: &[u8], stem: &str, version: &str) -> Result<()> {
    let dir = exe
        .parent()
        .with_context(|| format!("{} has no parent directory", exe.display()))?;
    let scratch = dir.join(format!(".scv-call-update-{}", std::process::id()));
    if scratch.exists() {
        fs::remove_dir_all(&scratch)
            .with_context(|| format!("Failed to remove {}", scratch.display()))?;
    }
    fs::create_dir(&scratch).with_context(|| format!("Failed to create {}", scratch.display()))?;
    let result = install_from(exe, &scratch, archive, stem, version);
    let _ = fs::remove_dir_all(&scratch);
    result
}

fn install_from(
    exe: &Path,
    scratch: &Path,
    archive: &[u8],
    stem: &str,
    version: &str,
) -> Result<()> {
    let archive_path = scratch.join("release.tar.gz");
    fs::write(&archive_path, archive)
        .with_context(|| format!("Failed to write {}", archive_path.display()))?;
    let unpack = Command::new("tar")
        .arg("-xzf")
        .arg(&archive_path)
        .arg("-C")
        .arg(scratch)
        .arg("--no-same-owner")
        .arg("--")
        .arg(format!("{stem}/scv-call"))
        .stdin(Stdio::null())
        .output()
        .context("Failed to run tar")?;
    if !unpack.status.success() {
        bail!(
            "tar could not unpack {stem}/scv-call: {}",
            String::from_utf8_lossy(&unpack.stderr).trim()
        );
    }
    let new = scratch.join(stem).join("scv-call");
    let metadata = fs::symlink_metadata(&new)
        .with_context(|| format!("The archive has no {stem}/scv-call"))?;
    if !metadata.file_type().is_file() {
        bail!("{stem}/scv-call in the archive is not a regular file");
    }
    fs::set_permissions(&new, fs::Permissions::from_mode(0o755))
        .with_context(|| format!("Failed to make {} executable", new.display()))?;
    let probe = Command::new(&new)
        .arg("--version")
        .stdin(Stdio::null())
        .output()
        .with_context(|| format!("Failed to run the downloaded {}", new.display()))?;
    let reported = String::from_utf8_lossy(&probe.stdout);
    let expected = format!("scv-call {version}");
    if !probe.status.success()
        || !(reported.trim() == expected || reported.starts_with(&format!("{expected} ")))
    {
        bail!(
            "The downloaded binary reports {:?}, expected {expected}",
            reported.trim()
        );
    }
    fs::rename(&new, exe).with_context(|| format!("Failed to replace {}", exe.display()))?;
    Ok(())
}

#[cfg(test)]
#[path = "update_tests.rs"]
mod tests;
