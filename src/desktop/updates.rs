use anyhow::{Context, Result};
use semver::Version;
use serde::Deserialize;
use serde_json::{Value, json};
use std::time::Duration;
use tokio::sync::Mutex;

const REPO: &str = "https://github.com/Daloshka/Librium";
const LATEST: &str = "https://api.github.com/repos/Daloshka/Librium/releases/latest";

#[derive(Default)]
pub struct Updates {
    available: Mutex<Option<Update>>,
    opening: Mutex<()>,
}

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    draft: bool,
    prerelease: bool,
    #[cfg(target_os = "macos")]
    assets: Vec<Asset>,
}

#[derive(Clone)]
struct Update {
    tag: String,
    version: Version,
    #[cfg(target_os = "macos")]
    image: Option<Asset>,
}

impl Release {
    fn newer_than(self, installed: &Version) -> Option<Update> {
        let version =
            Version::parse(self.tag_name.strip_prefix('v').unwrap_or(&self.tag_name)).ok()?;
        if self.draft
            || self.prerelease
            || !version.pre.is_empty()
            || !version.cmp_precedence(installed).is_gt()
        {
            return None;
        }
        #[cfg(target_os = "macos")]
        let image = self.assets.into_iter().find(|asset| {
            asset.name == format!("Librium-{version}-{ARCH}.dmg") && asset.verifiable()
        });
        Some(Update {
            tag: self.tag_name,
            version,
            #[cfg(target_os = "macos")]
            image,
        })
    }
}

impl Updates {
    pub async fn check(&self) -> Result<Value> {
        let response = client()?
            .get(LATEST)
            .header(reqwest::header::ACCEPT, "application/vnd.github+json")
            .timeout(Duration::from_secs(8))
            .send()
            .await?;
        let update = if response.status() == reqwest::StatusCode::NOT_FOUND {
            None
        } else {
            let release: Release =
                serde_json::from_slice(&response.error_for_status()?.bytes().await?)?;
            release.newer_than(&Version::parse(env!("CARGO_PKG_VERSION"))?)
        };
        let info = update.as_ref().map(|update| {
            #[cfg(target_os = "macos")]
            let can_open_image = update.image.is_some();
            #[cfg(windows)]
            let can_open_image = false;
            json!({"version": update.version.to_string(), "canOpenImage": can_open_image})
        });
        *self.available.lock().await = update;
        Ok(info.unwrap_or(Value::Null))
    }

    pub async fn open(&self, version: &str) -> Result<bool> {
        let _opening = self.opening.try_lock().ok().context("update.busy")?;
        let update = self
            .available
            .lock()
            .await
            .as_ref()
            .filter(|update| update.version.to_string() == version)
            .cloned()
            .context("update.unavailable")?;
        #[cfg(target_os = "macos")]
        if let Some(image) = &update.image {
            match image.download_and_open(&update.tag).await {
                Ok(()) => return Ok(true),
                Err(error) => eprintln!("Librium update: {error:#}"),
            }
        }
        super::open_url(format!("{REPO}/releases/tag/{}", update.tag).parse()?)?;
        Ok(false)
    }
}

fn client() -> Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .user_agent(concat!("Librium/", env!("CARGO_PKG_VERSION")))
        .https_only(true)
        // Avoid sending update traffic through Librium's own capture proxy.
        .no_proxy()
        .redirect(reqwest::redirect::Policy::custom(|attempt| {
            if attempt.previous().len() < 5
                && matches!(
                    attempt.url().host_str(),
                    Some("api.github.com" | "github.com" | "release-assets.githubusercontent.com")
                )
            {
                attempt.follow()
            } else {
                attempt.error("Unexpected GitHub redirect")
            }
        }))
        .build()?)
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
const ARCH: &str = "arm64";
#[cfg(all(target_os = "macos", target_arch = "x86_64"))]
const ARCH: &str = "x64";
#[cfg(target_os = "macos")]
const MAX_IMAGE_BYTES: u64 = 40_000_000;

#[cfg(target_os = "macos")]
#[derive(Clone, Deserialize)]
struct Asset {
    name: String,
    size: u64,
    digest: Option<String>,
}

#[cfg(target_os = "macos")]
impl Asset {
    fn sha256(&self) -> Option<&str> {
        self.digest
            .as_deref()?
            .strip_prefix("sha256:")
            .filter(|hash| hash.len() == 64 && hash.bytes().all(|byte| byte.is_ascii_hexdigit()))
    }

    fn verifiable(&self) -> bool {
        (1..=MAX_IMAGE_BYTES).contains(&self.size) && self.sha256().is_some()
    }

    async fn download_and_open(&self, tag: &str) -> Result<()> {
        use anyhow::ensure;
        use aws_lc_rs::digest::{Context as Digest, SHA256};
        use tokio::{fs, io::AsyncWriteExt, process::Command};

        let expected = self
            .sha256()
            .context("Missing SHA-256 for the disk image")?;
        let mut response = client()?
            .get(format!("{REPO}/releases/download/{tag}/{}", self.name))
            .timeout(Duration::from_secs(180))
            .send()
            .await?
            .error_for_status()?;
        let directory = tempfile::Builder::new()
            .prefix("librium-update-")
            .tempdir()?;
        let path = directory.path().join(&self.name);
        let mut file = fs::File::create_new(&path).await?;
        let mut digest = Digest::new(&SHA256);
        let mut length = 0;
        while let Some(chunk) = response.chunk().await? {
            length += chunk.len() as u64;
            ensure!(length <= self.size, "Disk image exceeds the release size");
            digest.update(&chunk);
            file.write_all(&chunk).await?;
        }
        file.flush().await?;
        drop(file);
        let actual: String = digest
            .finish()
            .as_ref()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        ensure!(
            length == self.size && actual.eq_ignore_ascii_case(expected),
            "Disk image verification failed"
        );

        let timestamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_secs();
        let quarantine = format!("0081;{timestamp:x};Librium;");
        ensure!(
            Command::new("/usr/bin/xattr")
                .args(["-w", "com.apple.quarantine", &quarantine])
                .arg(&path)
                .status()
                .await?
                .success(),
            "Could not quarantine the downloaded disk image"
        );
        ensure!(
            Command::new("/usr/bin/open")
                .arg(&path)
                .status()
                .await?
                .success(),
            "Could not open the disk image"
        );
        // DiskImageMounter may still be opening the image after open returns.
        let _ = directory.keep();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offers_only_newer_stable_releases() {
        let installed = Version::parse("0.9.9").unwrap();
        for (tag, draft, prerelease, available) in [
            ("v0.10.0", false, false, true),
            ("0.10.0", false, false, true),
            ("v0.9.9", false, false, false),
            ("v0.9.9+rebuild", false, false, false),
            ("v0.9.8", false, false, false),
            ("v0.10.0-rc.1", false, false, false),
            ("v0.10.0", true, false, false),
            ("v0.10.0", false, true, false),
            ("latest", false, false, false),
        ] {
            let release: Release = serde_json::from_value(json!({
                "tag_name": tag, "draft": draft, "prerelease": prerelease, "assets": [],
            }))
            .unwrap();
            assert_eq!(release.newer_than(&installed).is_some(), available, "{tag}");
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn opens_only_a_verifiable_disk_image_for_this_architecture() {
        let installed = Version::parse("0.9.9").unwrap();
        let name = format!("Librium-0.10.0-{ARCH}.dmg");
        let digest = format!("sha256:{}", "ab".repeat(32));
        for (name, size, digest, valid) in [
            (name.as_str(), 1024, Some(digest.as_str()), true),
            (
                "Librium-0.10.0-other.dmg",
                1024,
                Some(digest.as_str()),
                false,
            ),
            (name.as_str(), 1024, None, false),
            (name.as_str(), 1024, Some("sha256:invalid"), false),
            (
                name.as_str(),
                MAX_IMAGE_BYTES + 1,
                Some(digest.as_str()),
                false,
            ),
        ] {
            let release: Release = serde_json::from_value(json!({
                "tag_name": "v0.10.0", "draft": false, "prerelease": false,
                "assets": [{"name": name, "size": size, "digest": digest}],
            }))
            .unwrap();
            assert_eq!(
                release.newer_than(&installed).unwrap().image.is_some(),
                valid
            );
        }
    }
}
