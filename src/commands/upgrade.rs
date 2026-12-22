use std::fs;
use std::path::Path;

use anyhow::{anyhow, bail, Result};
use chrono::Utc;

use crate::cli::UpdateArgs;
use crate::config::APP_NAME;
use crate::providers::github::{current_runner_arch, GitHubClient};
use crate::providers::{gitea, gitlab, set_executable};
use crate::state::{ProviderKind, RunnerRecord, StateStore};
use crate::system::metrics::{self, JobState};
use crate::system::{self, systemd, user};

pub fn run(args: UpdateArgs) -> Result<()> {
    system::require_linux_root()?;

    let mut store = StateStore::load_default()?;
    let target_names: Vec<String> = if args.all {
        store.runners.iter().map(|r| r.name.clone()).collect()
    } else {
        let Some(name) = args.name else {
            bail!("specify a runner name or pass --all to upgrade every managed runner");
        };
        if store.find(&name).is_none() {
            return Err(anyhow!("runner `{name}` is not managed locally"));
        }
        vec![name]
    };

    if target_names.is_empty() {
        println!("No managed runners to upgrade.");
        return Ok(());
    }

    let mut gh_targets = Vec::new();
    let mut gl_targets = Vec::new();
    let mut gt_targets = Vec::new();
    for name in target_names {
        let Some(rec) = store.find(&name) else {
            continue;
        };
        if !rec.owns_files() {
            println!("  - `{name}` was adopted; rakku does not upgrade it (skipping)");
            continue;
        }
        if !args.force {
            let live = metrics::collect_runner_status_with_disk(rec, false);
            if let JobState::Running(job) = live.job_state {
                println!(
                    "  - `{name}` is currently busy running `{job}` (skipping; pass --force to interrupt)"
                );
                continue;
            }
        }
        match rec.provider {
            ProviderKind::Github => gh_targets.push(name),
            ProviderKind::Gitlab => gl_targets.push(name),
            ProviderKind::Gitea => gt_targets.push(name),
        }
    }

    let mut failed = Vec::new();

    if !gh_targets.is_empty() {
        upgrade_github_runners(
            &mut store,
            gh_targets,
            args.runner_version.as_deref(),
            &mut failed,
        )?;
    }

    if !gl_targets.is_empty() {
        upgrade_binary_runners(
            &mut store,
            gl_targets,
            "gitlab",
            "gitlab-runner",
            &mut failed,
            |tmp_dir| gitlab::download_binary(args.runner_version.as_deref(), tmp_dir),
        )?;
    }

    if !gt_targets.is_empty() {
        upgrade_binary_runners(
            &mut store,
            gt_targets,
            "gitea",
            "act_runner",
            &mut failed,
            |tmp_dir| gitea::download_binary(args.runner_version.as_deref(), tmp_dir),
        )?;
    }

    if !failed.is_empty() {
        bail!("failed to upgrade runner(s): {}", failed.join(", "));
    }
    Ok(())
}

/// Upgrade GitHub Actions runners by downloading and verifying the release tarball once
/// before stopping any service.
fn upgrade_github_runners(
    store: &mut StateStore,
    targets: Vec<String>,
    requested_version: Option<&str>,
    failed: &mut Vec<String>,
) -> Result<()> {
    let arch = current_runner_arch()?;
    let gh = GitHubClient::new();
    let release = gh.fetch_runner_release(requested_version, arch, None)?;
    println!("Target GitHub actions/runner version: v{}", release.version);

    let to_update: Vec<String> = targets
        .into_iter()
        .filter(|name| match store.find(name) {
            Some(rec) if rec.runner_version == release.version => {
                println!("  - `{name}` is already on v{} (skipping)", release.version);
                false
            }
            Some(_) => true,
            None => false,
        })
        .collect();

    if to_update.is_empty() {
        return Ok(());
    }

    let tmp_archive = std::env::temp_dir().join(format!("{APP_NAME}-{}", release.asset_name));
    println!(
        "Downloading and verifying {} once before stopping runners...",
        release.asset_name
    );
    gh.download_tarball(&release, &tmp_archive)?;

    for name in to_update {
        let Some(rec) = store.find(&name).cloned() else {
            continue;
        };
        println!(
            "  - Upgrading `{name}` (github) v{} -> v{}...",
            rec.runner_version, release.version
        );
        let ok = apply_runner_upgrade(store, &rec, &release.version, failed, |r| {
            GitHubClient::extract_tarball(&tmp_archive, &r.install_dir)?;
            user::chown_recursive(&r.install_dir, &r.linux_user)
        })?;
        if ok {
            println!("    `{name}` upgraded and restarted.");
        }
    }

    let _ = fs::remove_file(&tmp_archive);
    Ok(())
}

/// Upgrade single-binary runners (GitLab / Gitea) by staging the new binary in a temp dir
/// once before stopping any runner service.
fn upgrade_binary_runners<F>(
    store: &mut StateStore,
    targets: Vec<String>,
    provider_label: &str,
    binary_name: &str,
    failed: &mut Vec<String>,
    download_fn: F,
) -> Result<()>
where
    F: FnOnce(&Path) -> Result<String>,
{
    let tmp_dir = std::env::temp_dir().join(format!("{APP_NAME}-{provider_label}-upgrade"));
    let _ = fs::remove_dir_all(&tmp_dir);
    println!("Downloading {provider_label} runner binary once before stopping runners...");
    let ver = download_fn(&tmp_dir)?;
    let staged_bin = tmp_dir.join(binary_name);

    for name in targets {
        let Some(rec) = store.find(&name).cloned() else {
            continue;
        };
        println!("  - Upgrading `{name}` ({provider_label})...");
        let ok = apply_runner_upgrade(store, &rec, &ver, failed, |r| {
            let dest_bin = r.install_dir.join(binary_name);
            fs::copy(&staged_bin, &dest_bin)?;
            set_executable(&dest_bin)?;
            user::chown_recursive(&r.install_dir, &r.linux_user)
        })?;
        if ok {
            println!("    `{name}` upgraded and restarted.");
        }
    }

    let _ = fs::remove_dir_all(&tmp_dir);
    Ok(())
}

/// Stop a runner service, run `apply_fn`, restart the service, and persist the updated version.
/// Attempts to restart the service if `apply_fn` fails. Returns `Ok(true)` on full success.
fn apply_runner_upgrade<F>(
    store: &mut StateStore,
    rec: &RunnerRecord,
    new_version: &str,
    failed: &mut Vec<String>,
    apply_fn: F,
) -> Result<bool>
where
    F: FnOnce(&RunnerRecord) -> Result<()>,
{
    if let Err(err) = systemd::control_service(&rec.service_name, "stop") {
        eprintln!("    error stopping `{}`: {err}", rec.name);
        failed.push(rec.name.clone());
        return Ok(false);
    }

    if let Err(err) = apply_fn(rec) {
        eprintln!("    error upgrading `{}`: {err}", rec.name);
        let _ = systemd::control_service(&rec.service_name, "start");
        failed.push(rec.name.clone());
        return Ok(false);
    }

    if let Err(err) = systemd::control_service(&rec.service_name, "start") {
        eprintln!("    error starting `{}`: {err}", rec.name);
        failed.push(rec.name.clone());
        return Ok(false);
    }

    if let Some(entry) = store.find_mut(&rec.name) {
        entry.runner_version = new_version.to_string();
        entry.updated_at = Some(Utc::now());
    }
    store.save_default()?;
    Ok(true)
}
