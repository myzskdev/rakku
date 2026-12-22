pub mod gitea;
pub mod github;
pub mod gitlab;

use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::Path;

use anyhow::{bail, Context, Result};
use sha2::{Digest, Sha256};

use crate::config::APP_NAME;
use crate::state::{ProviderKind, RunnerRecord};
use crate::system::metrics::JobState;

/// Build a configured `ureq::Agent` with this CLI's User-Agent.
pub fn http_agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .user_agent(&format!("{APP_NAME}/{}", env!("CARGO_PKG_VERSION")))
        .build()
}

/// Stream an HTTP response to `dest`, printing inline progress and verifying SHA-256 if provided.
/// Removes `dest` automatically if streaming or checksum verification fails.
pub fn stream_response_to_file(
    resp: ureq::Response,
    dest: &Path,
    expected_sha256: Option<&str>,
    asset_label: &str,
) -> Result<()> {
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create directory {}", parent.display()))?;
    }

    let total_bytes = resp
        .header("Content-Length")
        .and_then(|v| v.parse::<u64>().ok());
    let mut reader = resp.into_reader();
    let mut out =
        File::create(dest).with_context(|| format!("failed to create {}", dest.display()))?;

    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut downloaded: u64 = 0;
    let mut last_print = std::time::Instant::now();

    let copy_res: Result<()> = (|| {
        loop {
            let n = reader.read(&mut buf)?;
            if n == 0 {
                break;
            }
            out.write_all(&buf[..n])?;
            hasher.update(&buf[..n]);
            downloaded += n as u64;
            if last_print.elapsed() >= std::time::Duration::from_millis(200) {
                print_download_progress(downloaded, total_bytes);
                last_print = std::time::Instant::now();
            }
        }
        print_download_progress(downloaded, total_bytes);
        println!();
        out.flush()?;
        Ok(())
    })();

    drop(out);
    if let Err(err) = copy_res {
        let _ = fs::remove_file(dest);
        return Err(err);
    }

    if let Some(expected) = expected_sha256 {
        let actual_sha = format!("{:x}", hasher.finalize());
        if let Err(err) = verify_sha256(&actual_sha, expected, asset_label) {
            let _ = fs::remove_file(dest);
            return Err(err);
        }
    }

    Ok(())
}

/// Verify an actual hex-encoded SHA-256 digest against an expected digest (case-insensitive).
pub fn verify_sha256(actual: &str, expected: &str, asset_label: &str) -> Result<()> {
    if !actual.eq_ignore_ascii_case(expected) {
        bail!("SHA-256 mismatch for {asset_label}: expected {expected}, got {actual}");
    }
    Ok(())
}

/// Mark a file executable (`0755`) on Unix platforms.
pub fn set_executable(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o755))
            .with_context(|| format!("failed to chmod 0755 {}", path.display()))?;
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
    Ok(())
}

/// Parse SHA-256 checksum for a given asset filename from release notes or `checksums.txt`.
/// Matches lines like `<64-hex-chars>  <asset_name>` or backtick-wrapped digests.
pub fn extract_sha256_from_release_body(body: &str, asset_name: &str) -> Option<String> {
    for line in body.lines() {
        if line.contains(asset_name) {
            for token in line.split_whitespace() {
                let cleaned = token.trim_matches(|c: char| !c.is_ascii_hexdigit());
                if cleaned.len() == 64 && cleaned.chars().all(|c| c.is_ascii_hexdigit()) {
                    return Some(cleaned.to_lowercase());
                }
            }
        }
    }
    None
}

/// Print a lightweight inline download progress line (`\r`) without extra dependencies.
pub fn print_download_progress(downloaded: u64, total: Option<u64>) {
    let dl_mb = downloaded as f64 / (1024.0 * 1024.0);
    match total {
        Some(t) if t > 0 => {
            let total_mb = t as f64 / (1024.0 * 1024.0);
            let pct = ((downloaded as f64 / t as f64) * 100.0).min(100.0);
            print!("\r      Progress: {dl_mb:.1} / {total_mb:.1} MiB ({pct:.0}%)   ");
        }
        _ => {
            print!("\r      Progress: {dl_mb:.1} MiB   ");
        }
    }
    let _ = io::stdout().flush();
}

/// Return the `systemd` `ExecStart=` command for a managed runner based on its provider.
pub fn exec_start_command(record: &RunnerRecord) -> String {
    match record.provider {
        ProviderKind::Github => {
            let listener = record.install_dir.join("bin").join("Runner.Listener");
            format!("{} run --startuptype service", listener.to_string_lossy())
        }
        ProviderKind::Gitlab => gitlab::exec_start(record),
        ProviderKind::Gitea => gitea::exec_start(record),
    }
}

/// Infer live `JobState` from recent journalctl log lines using provider-specific log patterns.
pub fn infer_job_state(provider: ProviderKind, lines: &[String]) -> JobState {
    match provider {
        ProviderKind::Github => crate::system::metrics::infer_github_job_state(lines),
        ProviderKind::Gitlab => gitlab::infer_job_state(lines),
        ProviderKind::Gitea => gitea::infer_job_state(lines),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verifies_sha256_case_insensitively() {
        let digest = "a1b2c3d4".repeat(8);
        let upper = digest.to_uppercase();
        assert!(verify_sha256(&digest, &upper, "runner.tar.gz").is_ok());
        assert!(verify_sha256(&digest, &"0".repeat(64), "runner.tar.gz").is_err());
    }

    #[test]
    fn extracts_sha256_from_release_notes_and_checksums_file() {
        let sha = "a".repeat(64);
        let gh_body = format!("## Checksums\n`{sha}`  actions-runner-linux-x64-2.323.0.tar.gz\n");
        assert_eq!(
            extract_sha256_from_release_body(&gh_body, "actions-runner-linux-x64-2.323.0.tar.gz"),
            Some(sha.clone())
        );

        let gitea_checksums = format!(
            "{}  gitea-runner-0.4.0-linux-arm64\n{sha}  gitea-runner-0.4.0-linux-amd64\n",
            "b".repeat(64)
        );
        assert_eq!(
            extract_sha256_from_release_body(&gitea_checksums, "gitea-runner-0.4.0-linux-amd64"),
            Some(sha)
        );
        assert_eq!(
            extract_sha256_from_release_body(&gitea_checksums, "missing-asset"),
            None
        );
    }
}
