//! Finds a newer Windows installer on the release page, downloads it, and checks it.

use crate::client::host_of;
use crate::manager::Manager;
use crate::probe::status_error;
use crate::transfer::{Download, DownloadConfig};
use crate::{CoreError, DownloadId, RequestSpec};
use reqwest::{Method, Response};
use sha2::{Digest, Sha256};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use tokio_util::sync::CancellationToken;

pub const RELEASES_URL: &str = "https://github.com/nxck2005/ndownloader/releases";
const INSTALLER: &str = "ndownloader-windows-x86_64-setup.exe";

/// A downloaded and checked installer for a newer version.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Update {
    pub version: String,
    pub installer: PathBuf,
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
) -> Result<Option<Update>, CoreError> {
    let latest = format!("{releases_url}/latest");
    let page = ask(manager, Method::HEAD, &latest).await?;
    // `/latest` redirects to `/tag/v0.5.1`.
    let tag = page.url().path().rsplit('/').next().unwrap_or_default();
    let version = tag.trim_start_matches('v').to_string();
    if !is_newer(&version, current) {
        let _ = fs::remove_dir_all(dir);
        return Ok(None);
    }

    let files = format!("{releases_url}/download/{tag}");
    let sums = ask(manager, Method::GET, &format!("{files}/SHA256SUMS.txt")).await?;
    let sums = sums.text().await?;
    let Some(expected) = sums
        .lines()
        .filter_map(|line| line.split_once("  "))
        .find_map(|(sum, name)| (name == INSTALLER).then_some(sum))
    else {
        return Ok(None);
    };

    let installer = dir.join(INSTALLER);
    if !matches!(sha256_hex(&installer), Ok(found) if found == expected) {
        let _ = fs::remove_dir_all(dir);
        fs::create_dir_all(dir)?;
        let downloaded = download(manager, format!("{files}/{INSTALLER}"), dir).await?;
        if sha256_hex(&downloaded)? != expected {
            let _ = fs::remove_file(&downloaded);
            return Err(CoreError::Transfer(
                "the downloaded update does not match its checksum".into(),
            ));
        }
        fs::rename(&downloaded, &installer)?;
    }
    Ok(Some(Update { version, installer }))
}

async fn ask(manager: &Manager, method: Method, url: &str) -> Result<Response, CoreError> {
    let cancel = CancellationToken::new();
    let _permit = manager.limiter().acquire(&host_of(url), &cancel).await?;
    let request = manager
        .client()
        .request(method, url)
        .header("User-Agent", "ndownloader")
        .header("Accept-Encoding", "identity")
        // Fine for these small answers, but never for a file.
        .timeout(manager.header_timeout())
        .send();
    let response = request.await?;
    if !response.status().is_success() {
        return Err(status_error(response, &cancel).await);
    }
    Ok(response)
}

/// Uses the engine itself, but keeps the installer out of the user's list.
async fn download(manager: &Manager, url: String, dir: &Path) -> Result<PathBuf, CoreError> {
    let mut config = DownloadConfig::new(
        DownloadId(0),
        RequestSpec::new(url),
        dir.to_path_buf(),
        manager.client(),
    );
    config.threads = 1;
    config.header_timeout = manager.header_timeout();
    config.limiter = Some(manager.limiter());
    let download = Download::new(config);
    download.run(CancellationToken::new()).await?;
    let (_, path, _) = download.info();
    path.ok_or_else(|| CoreError::Transfer("the update was not saved".into()))
}

/// Pre-releases such as `0.6.0-beta.1` never count as newer.
fn is_newer(version: &str, current: &str) -> bool {
    let numbers = |v: &str| -> Option<Vec<u64>> { v.split('.').map(|n| n.parse().ok()).collect() };
    matches!((numbers(version), numbers(current)), (Some(new), Some(old)) if new > old)
}

fn sha256_hex(path: &Path) -> io::Result<String> {
    Ok(Sha256::digest(fs::read(path)?)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::is_newer;

    #[test]
    fn only_a_higher_full_release_is_newer() {
        assert!(is_newer("0.5.10", "0.5.9"));
        assert!(is_newer("1.0.0", "0.9.9"));
        assert!(!is_newer("0.5.1", "0.5.1"));
        assert!(!is_newer("0.5.0", "0.5.1"));
        assert!(!is_newer("0.6.0-beta.1", "0.5.1"));
    }
}
