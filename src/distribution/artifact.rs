use anyhow::{Context, Result, bail};

const SHA256_HEX_LEN: usize = 64;

pub(crate) fn parse_version(version: &str) -> Result<semver::Version> {
    semver::Version::parse(version.strip_prefix('v').unwrap_or(version))
        .context("release version must be a semantic version such as v0.2.0")
}

pub(crate) async fn platform_asset() -> Result<String> {
    let translated = proc_translated().await;

    asset_name(std::env::consts::OS, std::env::consts::ARCH, &translated)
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

async fn proc_translated() -> Vec<u8> {
    if !cfg!(all(target_os = "macos", target_arch = "x86_64")) {
        return Vec::new();
    }

    tokio::process::Command::new("/usr/sbin/sysctl")
        .args(["-n", "sysctl.proc_translated"])
        .output()
        .await
        .map(|output| output.stdout)
        .unwrap_or_default()
}

pub(super) fn checksum(manifest: &str, asset_name: &str) -> Result<String> {
    let mut selected = None;

    for line in manifest.lines() {
        let fields: Vec<_> = line.split_whitespace().collect();
        if fields.len() != 2 || fields[1].trim_start_matches('*') != asset_name {
            continue;
        }

        if selected.is_some()
            || fields[0].len() != SHA256_HEX_LEN
            || !fields[0].bytes().all(|byte| byte.is_ascii_hexdigit())
        {
            bail!("invalid or ambiguous release checksum");
        }

        selected = Some(fields[0].to_ascii_lowercase());
    }

    selected.context("release checksum missing for this platform")
}

#[cfg(test)]
mod tests {
    use proptest::prelude::{any, proptest};

    use super::*;

    #[test]
    fn checksum_manifest_rejects_missing_ambiguous_and_invalid_entries() {
        let hash = "a".repeat(SHA256_HEX_LEN);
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
}
