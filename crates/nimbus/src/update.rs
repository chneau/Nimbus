use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Deserialize;
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
pub const BUILD_TAG: &str = match option_env!("NIMBUS_BUILD_TAG") {
    Some(value) => value,
    None => "dev",
};
pub const BUILD_COMMIT: &str = match option_env!("NIMBUS_BUILD_COMMIT") {
    Some(value) => value,
    None => "unknown",
};

const RELEASES_URL: &str = "https://api.github.com/repos/chneau/nimbus/releases?per_page=30";
const TARBALL_NAME: &str = "nimbus-linux-x86_64.tar.gz";
const CHECKSUMS_NAME: &str = "SHA256SUMS";
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(600);
const MAX_UPDATE_BINARY: u64 = 512 * 1024 * 1024;

#[derive(Clone, Debug)]
pub struct Release {
    pub tag: String,
    pub name: String,
    pub notes_url: String,
    pub tarball_url: String,
    pub checksums_url: String,
    pub size: u64,
}

#[derive(Clone)]
pub enum UpdateState {
    Idle,
    Checking,
    UpToDate,
    Available(Release),
    Confirm(Release),
    Installing,
    Installed(PathBuf),
    Failed(String),
}

#[derive(Deserialize)]
struct ApiRelease {
    tag_name: String,
    name: Option<String>,
    html_url: String,
    draft: bool,
    prerelease: bool,
    assets: Vec<ApiAsset>,
}

#[derive(Deserialize)]
struct ApiAsset {
    name: String,
    browser_download_url: String,
    size: u64,
}

fn deck_number(tag: &str) -> Option<(u64, u64, u64, u64)> {
    let (version, suffix) = tag.trim_start_matches('v').split_once("-deck.")?;
    let mut parts = version.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch = parts.next()?.parse().ok()?;
    let digits: String = suffix.chars().take_while(|c| c.is_ascii_digit()).collect();
    Some((major, minor, patch, digits.parse().ok()?))
}

fn request_error(error: reqwest::Error) -> String {
    if error.is_timeout() {
        "GitHub timed out. Check your connection and retry.".into()
    } else if error.is_connect() {
        "GitHub is unreachable. Check your connection and retry.".into()
    } else {
        format!("GitHub request failed: {error}")
    }
}

fn status_error(status: reqwest::StatusCode) -> String {
    match status.as_u16() {
        403 => "GitHub refused the request (rate limit or access). Retry later.".into(),
        404 => "No GitHub releases were found for this build.".into(),
        other => format!("GitHub returned HTTP {other}. Retry later."),
    }
}

fn release_from_api(release: ApiRelease) -> Result<Release, String> {
    let tarball = release
        .assets
        .iter()
        .find(|asset| asset.name == TARBALL_NAME)
        .ok_or_else(|| format!("Release {} has no {TARBALL_NAME}.", release.tag_name))?;
    let checksums = release
        .assets
        .iter()
        .find(|asset| asset.name == CHECKSUMS_NAME)
        .ok_or_else(|| format!("Release {} has no {CHECKSUMS_NAME}.", release.tag_name))?;
    Ok(Release {
        tag: release.tag_name.clone(),
        name: release.name.unwrap_or_else(|| release.tag_name.clone()),
        notes_url: release.html_url,
        tarball_url: tarball.browser_download_url.clone(),
        checksums_url: checksums.browser_download_url.clone(),
        size: tarball.size,
    })
}

pub async fn check(http: &reqwest::Client) -> Result<Option<Release>, String> {
    let response = http
        .get(RELEASES_URL)
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
        .map_err(request_error)?;
    if !response.status().is_success() {
        return Err(status_error(response.status()));
    }
    let releases: Vec<ApiRelease> = response
        .json()
        .await
        .map_err(|e| format!("GitHub response could not be read: {e}"))?;
    let current = deck_number(BUILD_TAG).unwrap_or((0, 0, 0, 0));
    let mut latest: Option<((u64, u64, u64, u64), ApiRelease)> = None;
    for release in releases {
        if release.draft || release.prerelease {
            continue;
        }
        let Some(number) = deck_number(&release.tag_name)
            .or_else(|| release.name.as_deref().and_then(deck_number))
        else {
            continue;
        };
        if latest.as_ref().is_none_or(|(best, _)| number > *best) {
            latest = Some((number, release));
        }
    }
    let Some((number, release)) = latest else {
        return Ok(None);
    };
    if number <= current {
        return Ok(None);
    }
    release_from_api(release).map(Some)
}

fn safe_tag(tag: &str) -> String {
    let value: String = tag
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '.' || *c == '-')
        .collect();
    if value.is_empty() {
        "update".into()
    } else {
        value
    }
}

async fn fetch_text(client: &reqwest::Client, url: &str) -> Result<String, String> {
    let response = client.get(url).send().await.map_err(request_error)?;
    if !response.status().is_success() {
        return Err(status_error(response.status()));
    }
    response
        .text()
        .await
        .map_err(|e| format!("Could not read checksum response: {e}"))
}

async fn download(client: &reqwest::Client, url: &str, path: &Path) -> Result<String, String> {
    let mut response = client.get(url).send().await.map_err(request_error)?;
    if !response.status().is_success() {
        return Err(status_error(response.status()));
    }
    let mut file = tokio::fs::File::create(path)
        .await
        .map_err(|e| format!("Could not create update file: {e}"))?;
    let mut hasher = Sha256::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|e| format!("Update download interrupted: {e}"))?
    {
        hasher.update(&chunk);
        file.write_all(&chunk)
            .await
            .map_err(|e| format!("Could not write update file: {e}"))?;
    }
    file.flush()
        .await
        .map_err(|e| format!("Could not finish update file: {e}"))?;
    use std::fmt::Write as _;
    let digest = hasher.finalize();
    let mut hash = String::with_capacity(digest.len() * 2);
    for byte in digest {
        let _ = write!(&mut hash, "{byte:02x}");
    }
    Ok(hash)
}

fn expected_checksum(checksums: &str) -> Option<String> {
    checksums.lines().find_map(|line| {
        let mut fields = line.split_whitespace();
        let hash = fields.next()?;
        let name = fields.next()?.trim_start_matches('*');
        (name == TARBALL_NAME).then(|| hash.to_ascii_lowercase())
    })
}

fn extract_binary(archive: &Path, staging: &Path) -> Result<PathBuf, String> {
    std::fs::create_dir_all(staging)
        .map_err(|e| format!("Could not create staging directory: {e}"))?;
    let file =
        std::fs::File::open(archive).map_err(|e| format!("Could not open update archive: {e}"))?;
    let decoder = flate2::read::GzDecoder::new(file);
    let mut tar = tar::Archive::new(decoder);
    let entries = tar
        .entries()
        .map_err(|e| format!("Could not read update archive: {e}"))?;
    for entry in entries {
        let mut entry = entry.map_err(|e| format!("Could not read update entry: {e}"))?;
        if !entry.header().entry_type().is_file() {
            continue;
        }
        let path = entry
            .path()
            .map_err(|e| format!("Could not read update path: {e}"))?
            .into_owned();
        if path.components().count() != 1
            || path.file_name() != Some(std::ffi::OsStr::new("nimbus"))
        {
            continue;
        }
        let size = entry.header().size().unwrap_or(0);
        if !(4096..=MAX_UPDATE_BINARY).contains(&size) {
            return Err(format!("Update binary has an invalid size: {size} bytes."));
        }
        let output = staging.join("nimbus");
        let mut file = std::fs::File::create(&output)
            .map_err(|e| format!("Could not create installed binary: {e}"))?;
        std::io::copy(&mut entry, &mut file)
            .map_err(|e| format!("Could not extract installed binary: {e}"))?;
        file.sync_all()
            .map_err(|e| format!("Could not flush installed binary: {e}"))?;
        let mut magic = [0u8; 4];
        std::fs::File::open(&output)
            .and_then(|mut file| file.read_exact(&mut magic))
            .map_err(|e| format!("Could not validate installed binary: {e}"))?;
        if magic != *b"\x7fELF" {
            return Err("Update binary is not a Linux executable.".into());
        }
        return Ok(output);
    }
    Err("Update archive has no nimbus binary".to_owned())
}

fn install_dir() -> Result<PathBuf, String> {
    if let Some(base) = std::env::var_os("NIMBUS_HOME") {
        return Ok(PathBuf::from(base).join("Applications").join("nimbus"));
    }
    let dirs = directories::BaseDirs::new()
        .ok_or_else(|| "Could not locate the home directory.".to_owned())?;
    Ok(dirs.home_dir().join("Applications").join("nimbus"))
}

fn install_binary(source: &Path, target: &Path) -> Result<(), String> {
    let parent = target
        .parent()
        .ok_or_else(|| "Invalid install path.".to_owned())?;
    std::fs::create_dir_all(parent)
        .map_err(|e| format!("Could not create Applications directory: {e}"))?;
    let temporary = parent.join(format!(".nimbus.new-{}", std::process::id()));
    let result = (|| {
        std::fs::copy(source, &temporary)
            .map_err(|e| format!("Could not stage new binary: {e}"))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&temporary, std::fs::Permissions::from_mode(0o755))
                .map_err(|e| format!("Could not set executable permissions: {e}"))?;
        }
        std::fs::rename(&temporary, target)
            .map_err(|e| format!("Could not replace {}: {e}", target.display()))?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result
}

pub async fn install(release: &Release, cache: &Path) -> Result<PathBuf, String> {
    if !cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        return Err("Deck builds can only be installed on Linux/Steam Deck.".into());
    }
    let client = reqwest::Client::builder()
        .user_agent(concat!("Nimbus/", env!("CARGO_PKG_VERSION")))
        .timeout(DOWNLOAD_TIMEOUT)
        .build()
        .map_err(|e| format!("Could not create update client: {e}"))?;
    let directory =
        cache
            .join("updates")
            .join(format!("{}-{}", safe_tag(&release.tag), std::process::id()));
    tokio::fs::create_dir_all(&directory)
        .await
        .map_err(|e| format!("Could not create update directory: {e}"))?;
    let result: Result<PathBuf, String> = async {
        let archive = directory.join(TARBALL_NAME);
        let pending = directory.join(format!(".{TARBALL_NAME}.part"));
        let actual = match download(&client, &release.tarball_url, &pending).await {
            Ok(hash) => hash,
            Err(e) => {
                let _ = tokio::fs::remove_file(&pending).await;
                return Err(e);
            }
        };
        let checksums = match fetch_text(&client, &release.checksums_url).await {
            Ok(text) => text,
            Err(e) => {
                let _ = tokio::fs::remove_file(&pending).await;
                return Err(e);
            }
        };
        let expected = expected_checksum(&checksums)
            .ok_or_else(|| format!("{CHECKSUMS_NAME} has no checksum for {TARBALL_NAME}."))?;
        if actual != expected {
            let _ = tokio::fs::remove_file(&pending).await;
            return Err("Downloaded update failed SHA-256 verification.".into());
        }
        tokio::fs::rename(&pending, &archive)
            .await
            .map_err(|e| format!("Could not store verified update: {e}"))?;
        let staging = directory.join("staging");
        let _ = tokio::fs::remove_dir_all(&staging).await;
        let archive_for_extract = archive.clone();
        let staging_for_extract = staging.clone();
        let binary = tokio::task::spawn_blocking(move || {
            extract_binary(&archive_for_extract, &staging_for_extract)
        })
        .await
        .map_err(|e| format!("Update extraction stopped: {e}"))??;
        let target = install_dir()?;
        let target_for_install = target.clone();
        tokio::task::spawn_blocking(move || install_binary(&binary, &target_for_install))
            .await
            .map_err(|e| format!("Update install stopped: {e}"))??;
        Ok(target)
    }
    .await;
    let _ = tokio::fs::remove_dir_all(&directory).await;
    result
}
