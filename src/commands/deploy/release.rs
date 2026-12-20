//! Pin the archive and checksum manifest to the running version. The
//! manifest protects against a corrupt or wrong artifact, not a compromised
//! publisher. No archive is extracted before its digest has matched.
use super::{release_asset_name, scp_to, shell_escape, ssh};
use anyhow::{bail, Context, Result};
use ring::digest;
use std::path::Path;
use std::process::Stdio;
use tokio::process::Command;

const MAX_MANIFEST: usize = 256 * 1024;
const MAX_ARCHIVE: usize = 256 * 1024 * 1024;

const SHA256: &str = r#"
bcmr_sha256() {
    if command -v sha256sum >/dev/null 2>&1; then
        hash=$(sha256sum < "$1") || return 1
    elif command -v shasum >/dev/null 2>&1; then
        hash=$(shasum -a 256 < "$1") || return 1
    elif command -v sha256 >/dev/null 2>&1; then
        hash=$(sha256 -q < "$1") || return 1
    else
        printf '%s\n' 'SHA-256 verification requires sha256sum, shasum or sha256' >&2
        return 1
    fi
    set -- $hash
    printf '%s' "$1"
}
"#;

pub(super) fn shell_script(script: &str, params: &[&str]) -> String {
    let mut command = format!(
        "sh -c {} bcmr-deploy",
        shell_escape(&format!("{SHA256}\n{script}"))
    );
    for param in params {
        command.push(' ');
        command.push_str(&shell_escape(param));
    }
    command
}

fn checked_digest(value: &str) -> Result<String> {
    if value.len() != 64 || !value.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!("invalid SHA-256 digest in deployment response");
    }
    Ok(value.to_ascii_lowercase())
}

fn archive_digest(manifest: &str, asset: &str) -> Result<String> {
    if manifest.len() > MAX_MANIFEST {
        bail!("release checksum manifest is too large");
    }
    let mut matching = None;
    for line in manifest.lines() {
        let mut fields = line.split_ascii_whitespace();
        let (Some(digest), Some(name)) = (fields.next(), fields.next()) else {
            continue;
        };
        if name.strip_prefix('*').unwrap_or(name) != asset {
            continue;
        }
        if fields.next().is_some() || matching.is_some() {
            bail!("ambiguous checksum for {asset} in sha256sums.txt");
        }
        matching = Some(checked_digest(digest)?);
    }
    matching.with_context(|| format!("{asset} is missing from sha256sums.txt"))
}

pub(super) async fn sha256_file(path: &Path) -> Result<String> {
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || -> Result<String> {
        use std::io::Read;
        let mut input = std::fs::File::open(path)?;
        let mut context = digest::Context::new(&digest::SHA256);
        let mut buffer = [0u8; 64 * 1024];
        loop {
            let n = input.read(&mut buffer)?;
            if n == 0 {
                break;
            }
            context.update(&buffer[..n]);
        }
        use std::fmt::Write;
        let mut encoded = String::with_capacity(64);
        for byte in context.finish().as_ref() {
            write!(&mut encoded, "{byte:02x}")?;
        }
        Ok(encoded)
    })
    .await?
}

async fn curl_to(url: &str, output: &Path, limit: usize) -> Result<()> {
    let response = Command::new("curl")
        .args([
            "--disable",
            "-fsSL",
            "--proto",
            "=https",
            "--proto-redir",
            "=https",
            "--connect-timeout",
            "10",
            "--max-time",
            "120",
            "--max-filesize",
        ])
        .arg(limit.to_string())
        .arg(url)
        .arg("-o")
        .arg(output)
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output()
        .await?;
    if !response.status.success() || output.metadata()?.len() > limit as u64 {
        bail!(
            "release download failed for {url}: {}",
            String::from_utf8_lossy(&response.stderr).trim()
        );
    }
    Ok(())
}

pub(super) async fn download_release(
    target: &str,
    os: &str,
    arch: &str,
    staging: &str,
) -> Result<String> {
    let asset = release_asset_name(os, arch)?;
    let base = format!(
        "https://github.com/Bengerthelorf/bcmr/releases/download/v{}",
        env!("CARGO_PKG_VERSION")
    );
    let manifest_url = format!("{base}/sha256sums.txt");
    let url = format!("{base}/{asset}");
    let manifest_command = format!(
        "curl --disable -fsSL --proto '=https' --proto-redir '=https' --connect-timeout 10 --max-time 120 --max-filesize {MAX_MANIFEST} {}",
        shell_escape(&manifest_url)
    );
    let temporary = tempfile::tempdir()?;
    let expected = match ssh(target, &manifest_command).await {
        Ok(manifest) => {
            let expected = archive_digest(&manifest, &asset)?;
            let script = r#"
set -eu
work=$(mktemp -d -t bcmr-deploy.XXXXXX) || exit 1
trap 'rm -rf -- "$work"' EXIT
trap 'exit 1' HUP INT TERM
if ! curl --disable -fsSL --proto '=https' --proto-redir '=https' --connect-timeout 10 --max-time 120 --max-filesize "$4" "$1" -o "$work/archive.tar.gz"; then
    printf '%s' 'DOWNLOAD_UNAVAILABLE'
    exit 0
fi
actual=$(bcmr_sha256 "$work/archive.tar.gz") || exit 1
if [ "$actual" != "$2" ]; then
    printf '%s\n' 'SHA-256 mismatch for downloaded release archive' >&2
    exit 1
fi
tar xzf "$work/archive.tar.gz" -C "$work" bcmr
[ ! -L "$work/bcmr" ] && [ -f "$work/bcmr" ] || exit 1
[ ! -L "$3" ] && [ -f "$3" ] || exit 1
cp -- "$work/bcmr" "$3"
bcmr_sha256 "$work/bcmr"
"#;
            let command = shell_script(
                script,
                &[&url, &expected, staging, &MAX_ARCHIVE.to_string()],
            );
            let output = ssh(target, &command).await?;
            if output != "DOWNLOAD_UNAVAILABLE" {
                return checked_digest(&output);
            }
            expected
        }
        Err(_) => {
            let path = temporary.path().join("sha256sums.txt");
            curl_to(&manifest_url, &path, MAX_MANIFEST).await?;
            archive_digest(&std::fs::read_to_string(path)?, &asset)?
        }
    };

    note!("  Direct download failed. Downloading locally...");
    let archive = temporary.path().join(&asset);
    curl_to(&url, &archive, MAX_ARCHIVE).await?;
    if sha256_file(&archive).await? != expected {
        bail!("SHA-256 mismatch for {asset}");
    }
    let extraction = Command::new("tar")
        .arg("xzf")
        .arg(&archive)
        .arg("-C")
        .arg(temporary.path())
        .arg("bcmr")
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output()
        .await?;
    let binary = temporary.path().join("bcmr");
    if !extraction.status.success() || !binary.symlink_metadata()?.is_file() {
        bail!("failed to extract a regular bcmr binary from {asset}");
    }
    let (digest, ()) = tokio::try_join!(sha256_file(&binary), scp_to(target, &binary, staging))?;
    Ok(digest)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manifest_requires_one_well_formed_exact_filename() {
        let hash = "a".repeat(64);
        let line = format!("{hash}  *asset.tar.gz");
        assert_eq!(archive_digest(&line, "asset.tar.gz").unwrap(), hash);
        for bad in [
            format!("{line}\n{line}"),
            format!("{line}.old"),
            format!("{line} suffix"),
            "corrupt  asset.tar.gz".to_owned(),
        ] {
            assert!(archive_digest(&bad, "asset.tar.gz").is_err(), "{bad}");
        }
    }
}
