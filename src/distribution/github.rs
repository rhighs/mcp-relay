use std::fmt;
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;

use super::artifact::{checksum, parse_version};

const API: &str = "https://api.github.com/repos/rhighs/mcp-relay";

const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

const REQUEST_TIMEOUT: Duration = Duration::from_secs(300);

const MAX_REDIRECTS: usize = 5;

const MAX_METADATA_BYTES: usize = 1024 * 1024;

const MAX_CHECKSUM_BYTES: usize = 16 * 1024;

const MAX_BINARY_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Debug, Deserialize)]
pub(crate) struct Release {
    pub(crate) tag_name: String,
    assets: Vec<Asset>,
}

#[derive(Debug, Deserialize)]
struct Asset {
    id: u64,
    name: String,
    size: u64,
}

pub(crate) struct Github {
    client: reqwest::Client,
    base: String,
}

impl fmt::Debug for Github {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Github")
            .field("base", &self.base)
            .finish_non_exhaustive()
    }
}

impl Github {
    pub(crate) fn new() -> Result<Self> {
        let client = reqwest::Client::builder()
            .user_agent(concat!("mcp-relay/", env!("CARGO_PKG_VERSION")))
            .https_only(true)
            .connect_timeout(CONNECT_TIMEOUT)
            .timeout(REQUEST_TIMEOUT)
            .redirect(reqwest::redirect::Policy::limited(MAX_REDIRECTS))
            .build()?;

        Ok(Self {
            client,
            base: API.into(),
        })
    }

    pub(crate) async fn release(&self, version: Option<&str>) -> Result<Release> {
        let path = match version {
            Some(version) => {
                let version = parse_version(version)?;
                format!("releases/tags/v{version}")
            }
            None => "releases/latest".into(),
        };

        let response = self.request(&path, "application/vnd.github+json").await?;
        let bytes = bounded_body(response, MAX_METADATA_BYTES).await?;
        let release: Release =
            serde_json::from_slice(&bytes).context("invalid GitHub release metadata")?;
        parse_version(&release.tag_name)?;

        Ok(release)
    }

    pub(crate) async fn install(
        &self,
        release: &Release,
        asset_name: &str,
        destination: &Path,
    ) -> Result<()> {
        let binary = release.asset(asset_name)?;
        if binary.size == 0 {
            bail!("release binary is empty");
        }
        if binary.size > MAX_BINARY_BYTES {
            bail!("release binary exceeds the 64 MiB download limit");
        }

        let checksums = release.asset("checksums.txt")?;
        let response = self
            .request(
                &format!("releases/assets/{}", checksums.id),
                "application/octet-stream",
            )
            .await?;
        let manifest = bounded_body(response, MAX_CHECKSUM_BYTES).await?;
        let expected = checksum(std::str::from_utf8(&manifest)?, asset_name)?;

        let response = self
            .request(
                &format!("releases/assets/{}", binary.id),
                "application/octet-stream",
            )
            .await?;

        install_response(response, &expected, binary.size, destination).await
    }

    async fn request(&self, path: &str, accept: &str) -> Result<reqwest::Response> {
        let response = self
            .client
            .get(format!("{}/{path}", self.base))
            .header("accept", accept)
            .send()
            .await
            .map_err(reqwest::Error::without_url)
            .context("GitHub release request failed")?;

        if !response.status().is_success() {
            bail!("GitHub returned {}", response.status());
        }

        Ok(response)
    }
}

impl Release {
    fn asset(&self, name: &str) -> Result<&Asset> {
        let matches: Vec<_> = self
            .assets
            .iter()
            .filter(|asset| asset.name == name)
            .collect();

        if matches.len() != 1 {
            bail!("release must contain exactly one {name} asset");
        }

        Ok(matches[0])
    }
}

async fn bounded_body(mut response: reqwest::Response, limit: usize) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();

    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(reqwest::Error::without_url)?
    {
        if bytes.len().saturating_add(chunk.len()) > limit {
            bail!("release response exceeds its size limit");
        }
        bytes.extend_from_slice(&chunk);
    }

    Ok(bytes)
}

async fn install_response(
    mut response: reqwest::Response,
    expected: &str,
    size: u64,
    destination: &Path,
) -> Result<()> {
    let parent = destination
        .parent()
        .context("binary has no parent directory")?;
    let suffix = crate::storage::random_hex()?;
    let staged = parent.join(format!(".mcp-relay-update-{suffix}"));

    let mut options = tokio::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    options.mode(0o600);
    let file = options
        .open(&staged)
        .await
        .context("cannot stage update beside binary; containers should update their image")?;

    let result = async {
        let mut file = file;
        let mut digest = Sha256::new();
        let mut received = 0_u64;

        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(reqwest::Error::without_url)?
        {
            received = received.saturating_add(u64::try_from(chunk.len())?);
            if received > size || received > MAX_BINARY_BYTES {
                bail!("release binary exceeds its declared size");
            }
            digest.update(&chunk);
            file.write_all(&chunk).await?;
        }

        if received != size || format!("{:x}", digest.finalize()) != expected {
            bail!("release checksum or length mismatch; existing binary was preserved");
        }

        file.sync_all().await?;

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            file.set_permissions(std::fs::Permissions::from_mode(0o755))
                .await?;
        }

        drop(file);

        crate::storage::replace_exe(&staged, destination)
            .await
            .context("cannot replace binary")?;

        anyhow::Ok(())
    }
    .await;

    if result.is_err() {
        let _ = tokio::fs::remove_file(&staged).await;
    }

    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn verifies_downloads_and_preserves_previous_binary_on_failure() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let router = axum::Router::new().route("/", axum::routing::get(|| async { "new-binary" }));
        let server = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });

        let directory = tempfile::tempdir().unwrap();
        let binary = directory.path().join("mcp-relay");
        tokio::fs::write(&binary, "old-binary").await.unwrap();

        let response = reqwest::get(&url).await.unwrap();
        assert!(
            install_response(response, &"0".repeat(64), 10, &binary)
                .await
                .is_err()
        );
        assert_eq!(tokio::fs::read(&binary).await.unwrap(), b"old-binary");

        let response = reqwest::get(&url).await.unwrap();
        assert!(
            install_response(
                response,
                &format!("{:x}", Sha256::digest(b"new-binary")),
                11,
                &binary
            )
            .await
            .is_err()
        );
        assert_eq!(tokio::fs::read(&binary).await.unwrap(), b"old-binary");

        let response = reqwest::get(&url).await.unwrap();
        install_response(
            response,
            &format!("{:x}", Sha256::digest(b"new-binary")),
            10,
            &binary,
        )
        .await
        .unwrap();
        assert_eq!(tokio::fs::read(&binary).await.unwrap(), b"new-binary");
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 1);

        server.abort();
        let _ = server.await;
    }
}
