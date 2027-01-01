//! Only accept stable releases and canonical asset names from our own repository.
use anyhow::{Context, Result, ensure};
use semver::Version;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    io::{Read, Write},
    path::PathBuf,
    time::Duration,
};

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    draft: bool,
    prerelease: bool,
    assets: Vec<Asset>,
}

#[derive(Deserialize)]
struct Asset {
    name: String,
    size: u64,
    digest: Option<String>,
}

pub(super) struct Update {
    pub version: Version,
    tag: String,
    asset: Asset,
}

pub struct Package {
    pub path: PathBuf,
    pub directory: tempfile::TempDir,
}

fn asset_name(version: &Version, os: &str, arch: &str, system: bool) -> Result<String> {
    let cpu = match (os, arch) {
        ("linux", "x86_64") => "amd64",
        (_, "x86_64") => "x64",
        (_, "aarch64") => "arm64",
        _ => anyhow::bail!("unsupported architecture"),
    };
    let suffix = match os {
        "windows" => format!("windows-{cpu}-setup.exe"),
        "macos" => format!("macos-{cpu}.dmg"),
        "linux" => format!(
            "ubuntu-24.04-{cpu}.{}",
            if system { "deb" } else { "tar.gz" }
        ),
        _ => anyhow::bail!("unsupported platform"),
    };
    Ok(format!("Pomelo-{version}-{suffix}"))
}

fn select(release: Release, current: &Version, system: bool) -> Result<Option<Update>> {
    let tag = release.tag_name;
    let version = Version::parse(
        tag.strip_prefix(['v', 'V'])
            .context("invalid release tag")?,
    )?;
    if release.draft
        || release.prerelease
        || !version.pre.is_empty()
        || !version.cmp_precedence(current).is_gt()
    {
        return Ok(None);
    }
    let name = asset_name(
        &version,
        std::env::consts::OS,
        std::env::consts::ARCH,
        system,
    )?;
    let asset = release
        .assets
        .into_iter()
        .find(|a| a.name == name)
        .context("missing installer")?;
    ensure!(
        (1..=512 * 1024 * 1024).contains(&asset.size),
        "invalid package size"
    );
    ensure!(
        asset
            .digest
            .as_deref()
            .and_then(|s| s.strip_prefix("sha256:"))
            .is_some_and(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())),
        "missing SHA-256"
    );
    Ok(Some(Update {
        version,
        tag,
        asset,
    }))
}

fn get(url: &str, seconds: u64) -> Result<ureq::Body> {
    let agent = ureq::Agent::new_with_config(
        ureq::Agent::config_builder()
            .https_only(true)
            .timeout_global(Some(Duration::from_secs(seconds)))
            .build(),
    );
    Ok(agent
        .get(url)
        .header("User-Agent", concat!("Pomelo/", env!("CARGO_PKG_VERSION")))
        .call()?
        .into_body())
}

pub(super) fn check() -> Result<Option<Update>> {
    let bytes = get(
        "https://api.github.com/repos/HaiwenZhang/Pomelo-Desktop/releases/latest",
        20,
    )?
    .with_config()
    .limit(2 * 1024 * 1024)
    .read_to_vec()?;
    select(
        serde_json::from_slice(&bytes)?,
        &Version::parse(env!("CARGO_PKG_VERSION"))?,
        std::env::current_exe()? == std::path::Path::new("/usr/bin/pomelo"),
    )
}

fn verify_copy(mut input: impl Read, mut output: impl Write, asset: &Asset) -> Result<()> {
    let mut hash = Sha256::new();
    let mut buffer = [0; 32768];
    let mut received = 0;
    loop {
        let n = input.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        received += n as u64;
        ensure!(received <= asset.size, "oversized download");
        hash.update(&buffer[..n]);
        output.write_all(&buffer[..n])?;
    }
    ensure!(received == asset.size, "truncated download");
    let digest = format!("sha256:{:x}", hash.finalize());
    ensure!(asset.digest.as_ref() == Some(&digest), "invalid digest");
    Ok(())
}

impl Update {
    pub fn download(self) -> Result<Package> {
        let url = format!(
            "https://github.com/HaiwenZhang/Pomelo-Desktop/releases/download/{}/{}",
            self.tag, self.asset.name
        );
        let directory = tempfile::tempdir()?;
        let path = directory.path().join(&self.asset.name);
        let file = std::fs::File::create_new(&path)?;
        verify_copy(get(&url, 600)?.into_reader(), &file, &self.asset)?;
        file.sync_all()?;
        Ok(Package { path, directory })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn fixture(tag: &str) -> Release {
        Release {
            tag_name: tag.into(),
            draft: false,
            prerelease: false,
            assets: vec![Asset {
                name: asset_name(
                    &Version::new(1, 10, 0),
                    std::env::consts::OS,
                    std::env::consts::ARCH,
                    false,
                )
                .unwrap(),
                size: 3,
                digest: Some(format!("sha256:{:x}", Sha256::digest(b"abc"))),
            }],
        }
    }

    #[test]
    fn stable_versions_use_semver_and_never_downgrade() {
        let current = Version::new(1, 9, 0);
        for tag in ["v1.8.0", "v1.9.0", "v1.9.0+build", "v2.0.0-beta.1"] {
            assert!(select(fixture(tag), &current, false).unwrap().is_none());
        }
        assert!(
            select(fixture("V1.10.0"), &current, false)
                .unwrap()
                .is_some()
        );
        let mut draft = fixture("v1.10.0");
        draft.draft = true;
        assert!(select(draft, &current, false).unwrap().is_none());
    }

    #[test]
    fn mismatched_assets_or_missing_digests_are_rejected() {
        let mut release = fixture("v1.10.0");
        release.assets[0].digest = None;
        assert!(select(release, &Version::new(1, 9, 0), false).is_err());
        assert!(select(fixture("v1.11.0"), &Version::new(1, 9, 0), false).is_err());
    }

    #[test]
    fn packages_match_ci_names() {
        let version = Version::new(1, 0, 0);
        for (os, arch, system, name) in [
            ("windows", "x86_64", false, "windows-x64-setup.exe"),
            ("macos", "aarch64", false, "macos-arm64.dmg"),
            ("linux", "x86_64", true, "ubuntu-24.04-amd64.deb"),
            ("linux", "aarch64", false, "ubuntu-24.04-arm64.tar.gz"),
        ] {
            assert_eq!(
                asset_name(&version, os, arch, system).unwrap(),
                format!("Pomelo-1.0.0-{name}")
            );
        }
    }

    #[test]
    fn download_must_match_length_and_hash() {
        let asset = &fixture("v1.10.0").assets[0];
        for input in ["ab", "abcd", "abd"] {
            assert!(verify_copy(input.as_bytes(), std::io::sink(), asset).is_err());
        }
        verify_copy(&b"abc"[..], std::io::sink(), asset).unwrap();
    }
}
