//! Finds a newer Windows installer on the release page, downloads it, and checks it.

use crate::client::host_of;
use crate::manager::Manager;
use crate::probe::status_error;
use crate::transfer::{Download, DownloadConfig};
use crate::{CoreError, DownloadId, RequestSpec};
use reqwest::{Method, Response};
use sha2::{Digest, Sha256};
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use tokio_util::sync::CancellationToken;

pub const RELEASES_URL: &str = "https://github.com/nxck2005/ndownloader/releases";
const INSTALLER: &str = "ndownloader-windows-x86_64-setup.exe";

/// A downloaded and checked installer for a newer version.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Update {
    pub version: String,
    pub installer: PathBuf,
    pub sha256: String,
}

/// Returns the installer once it is in `dir`, or `None` when `current` is the
/// newest version. `dir` holds nothing else and is emptied when it is out of date.
///
/// This reads the release page and `SHA256SUMS.txt`, since GitHub's API only
/// answers 60 requests an hour for everyone behind the same address.
pub async fn fetch_update(
    manager: &Manager,
    releases_url: &str,
    current: &str,
    dir: &Path,
    cancel: CancellationToken,
) -> Result<Option<Update>, CoreError> {
    let latest = format!("{releases_url}/latest");
    let page = ask(manager, Method::HEAD, &latest, &cancel).await?;
    // `/latest` redirects to `/tag/v0.5.1`. Refuse non-tag responses (such as
    // captive portals) without touching any already-verified installer in `dir`.
    let Some(tag) = tag_from_release_path(page.url().path()) else {
        return Err(CoreError::Transfer(format!(
            "unexpected release redirect URL: {}",
            page.url()
        )));
    };
    let version = tag.trim_start_matches('v').to_string();
    if !is_newer(&version, current) {
        let _ = fs::remove_dir_all(dir);
        return Ok(None);
    }

    let files = format!("{releases_url}/download/{tag}");
    let sums = ask(
        manager,
        Method::GET,
        &format!("{files}/SHA256SUMS.txt"),
        &cancel,
    )
    .await?;
    let sums = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(CoreError::Canceled),
        res = sums.text() => res?,
    };
    let Some(expected) = sums
        .lines()
        .filter_map(|line| line.split_once("  "))
        .find_map(|(sum, name)| (name == INSTALLER).then_some(sum.to_string()))
    else {
        return Ok(None);
    };

    let installer = dir.join(INSTALLER);
    if !matches!(sha256_file_async(installer.clone()).await, Ok(found) if found == expected) {
        let _ = fs::remove_dir_all(dir);
        fs::create_dir_all(dir)?;
        let downloaded = download(manager, format!("{files}/{INSTALLER}"), dir, cancel).await?;
        if sha256_file_async(downloaded.clone()).await? != expected {
            let _ = fs::remove_file(&downloaded);
            return Err(CoreError::Transfer(
                "the downloaded update does not match its checksum".into(),
            ));
        }
        fs::rename(&downloaded, &installer)?;
    }
    Ok(Some(Update {
        version,
        installer,
        sha256: expected,
    }))
}

async fn ask(
    manager: &Manager,
    method: Method,
    url: &str,
    cancel: &CancellationToken,
) -> Result<Response, CoreError> {
    let _permit = manager.limiter().acquire(&host_of(url), cancel).await?;
    let request = manager
        .client()
        .request(method, url)
        .header("User-Agent", "ndownloader")
        .header("Accept-Encoding", "identity")
        // Fine for these small answers, but never for a file.
        .timeout(manager.header_timeout())
        .send();
    let response = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(CoreError::Canceled),
        res = request => res?,
    };
    if !response.status().is_success() {
        return Err(status_error(response, cancel).await);
    }
    Ok(response)
}

/// Uses the engine itself, but keeps the installer out of the user's list.
async fn download(
    manager: &Manager,
    url: String,
    dir: &Path,
    cancel: CancellationToken,
) -> Result<PathBuf, CoreError> {
    let mut config = DownloadConfig::new(
        DownloadId(0),
        RequestSpec::new(url),
        dir.to_path_buf(),
        manager.client(),
    );
    config.threads = 1;
    config.header_timeout = manager.header_timeout();
    config.limiter = Some(manager.limiter());
    config.global_speed = Some(manager.global_speed());
    config.space = Some(manager.space());
    config.retry_waits = Vec::new();
    let download = Download::new(config);
    download.run(cancel).await?;
    let (_, path, _) = download.info();
    path.ok_or_else(|| CoreError::Transfer("the update was not saved".into()))
}

fn tag_from_release_path(path: &str) -> Option<&str> {
    let (_, tag) = path.rsplit_once("/tag/")?;
    if tag.is_empty() || tag.contains('/') {
        return None;
    }
    let version = tag.trim_start_matches('v');
    version
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_digit())
        .then_some(tag)
}

/// Full releases higher than `current` count as newer; pre-release installs
/// also upgrade to their matching full release (e.g. `0.7.0-beta.1` -> `0.7.0`),
/// while pre-release remote tags never count as newer.
fn is_newer(version: &str, current: &str) -> bool {
    let numbers = |v: &str| -> Option<Vec<u64>> { v.split('.').map(|n| n.parse().ok()).collect() };
    let (current_base, is_pre) = match current.split_once('-') {
        Some((base, pre)) if !pre.is_empty() => (base, true),
        _ => (current, false),
    };
    matches!(
        (numbers(version), numbers(current_base)),
        (Some(new), Some(old)) if new > old || (is_pre && new == old)
    )
}

/// Streams a file from disk and returns its lowercase hex SHA-256 digest.
pub fn sha256_file(path: &Path) -> io::Result<String> {
    let mut file = fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

async fn sha256_file_async(path: PathBuf) -> Result<String, CoreError> {
    tokio::task::spawn_blocking(move || sha256_file(&path))
        .await
        .map_err(|e| CoreError::Transfer(format!("checksum task failed: {e}")))?
        .map_err(CoreError::Io)
}

#[cfg(test)]
mod tests {
    use super::is_newer;

    #[test]
    fn only_a_higher_full_release_is_newer() {
        assert!(is_newer("0.5.10", "0.5.9"));
        assert!(is_newer("1.0.0", "0.9.9"));
        assert!(is_newer("0.7.0", "0.7.0-beta.1"));
        assert!(is_newer("0.7.1", "0.7.0-beta.1"));
        assert!(!is_newer("0.5.1", "0.5.1"));
        assert!(!is_newer("0.5.0", "0.5.1"));
        assert!(!is_newer("0.6.1", "0.7.0-beta.1"));
        assert!(!is_newer("0.6.0-beta.1", "0.5.1"));
        assert!(!is_newer("0.7.0-beta.2", "0.7.0-beta.1"));
        assert!(!is_newer("0.7.0", "0.7.0-"));
    }
}
