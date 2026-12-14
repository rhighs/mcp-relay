use std::fmt;
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;

const API: &str = "https://api.github.com/repos/rhighs/mcp-relay";

const MAX_BINARY_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Debug, Deserialize)]
pub(crate) struct Release {
    pub tag_name: String,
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
            .connect_timeout(Duration::from_secs(15))
            .timeout(Duration::from_secs(300))
            .redirect(reqwest::redirect::Policy::limited(5))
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
        let bytes = bounded_body(response, 1024 * 1024).await?;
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
        let manifest = bounded_body(response, 16 * 1024).await?;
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

pub(crate) fn parse_version(version: &str) -> Result<semver::Version> {
    semver::Version::parse(version.strip_prefix('v').unwrap_or(version))
        .context("release version must be a semantic version such as v0.2.0")
}

pub(crate) fn platform_asset() -> Result<String> {
    asset_name(
        std::env::consts::OS,
        std::env::consts::ARCH,
        &proc_translated(),
    )
}

fn asset_name(os: &str, arch: &str, proc_translated: &[u8]) -> Result<String> {
    let os = match os {
        "macos" => "darwin",
        "linux" => "linux",
        "windows" => "windows",
        _ => bail!("unsupported OS {os}; updates support macOS, Linux, and Windows"),
    };
    let architecture = match arch {
        "aarch64" => "arm64",
        "x86_64" if os == "darwin" && proc_translated.trim_ascii() == b"1" => "arm64",
        "x86_64" => "x86_64",
        _ => bail!("unsupported architecture {arch}; updates support ARM64 and x86_64"),
    };
    let suffix = if os == "windows" { ".exe" } else { "" };
    Ok(format!("mcp-relay-{os}-{architecture}{suffix}"))
}

fn proc_translated() -> Vec<u8> {
    if !cfg!(all(target_os = "macos", target_arch = "x86_64")) {
        return Vec::new();
    }
    std::process::Command::new("/usr/sbin/sysctl")
        .args(["-n", "sysctl.proc_translated"])
        .output()
        .map(|output| output.stdout)
        .unwrap_or_default()
}

fn checksum(manifest: &str, asset_name: &str) -> Result<String> {
    let mut selected = None;
    for line in manifest.lines() {
        let fields: Vec<_> = line.split_whitespace().collect();
        if fields.len() != 2 || fields[1].trim_start_matches('*') != asset_name {
            continue;
        }
        if selected.is_some()
            || fields[0].len() != 64
            || !fields[0].bytes().all(|byte| byte.is_ascii_hexdigit())
        {
            bail!("invalid or ambiguous release checksum");
        }
        selected = Some(fields[0].to_ascii_lowercase());
    }
    selected.context("release checksum missing for this platform")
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
    let mut random = [0_u8; 8];
    getrandom::fill(&mut random)
        .map_err(|_| anyhow::anyhow!("secure random source unavailable"))?;
    let suffix = random
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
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
    use proptest::prelude::{any, proptest};

    #[test]
    fn checksum_manifest_rejects_missing_ambiguous_and_invalid_entries() {
        let hash = "a".repeat(64);
        assert_eq!(
            checksum(&format!("{hash}  program\n"), "program").unwrap(),
            hash
        );
        for manifest in ["", "bad program", "nothex  program", "aaaaaaaa other"] {
            assert!(checksum(manifest, "program").is_err());
        }
        assert!(checksum(&format!("{hash} program\n{hash} program"), "program").is_err());
        assert!(parse_version("v0.2.0").is_ok());
        assert!(parse_version("../../evil").is_err());
        assert!(parse_version("vv0.2.0").is_err());
    }

    #[test]
    fn asset_name_prefers_arm64_under_rosetta() {
        assert_eq!(
            asset_name("macos", "x86_64", b"1\n").unwrap(),
            "mcp-relay-darwin-arm64"
        );
        assert_eq!(
            asset_name("macos", "x86_64", b"0\n").unwrap(),
            "mcp-relay-darwin-x86_64"
        );
        assert_eq!(
            asset_name("macos", "aarch64", b"").unwrap(),
            "mcp-relay-darwin-arm64"
        );
        assert_eq!(
            asset_name("linux", "x86_64", b"1\n").unwrap(),
            "mcp-relay-linux-x86_64"
        );
        assert_eq!(
            asset_name("windows", "x86_64", b"").unwrap(),
            "mcp-relay-windows-x86_64.exe"
        );
        assert_eq!(
            asset_name("windows", "aarch64", b"").unwrap(),
            "mcp-relay-windows-arm64.exe"
        );
        assert!(asset_name("linux", "riscv64", b"").is_err());
    }

    proptest! {
        #[test]
        fn arbitrary_release_inputs_never_panic(input in any::<String>()) {
            let _ = checksum(&input, "program");
            let _ = parse_version(&input);
        }
    }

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
