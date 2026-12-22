use std::fs;

use anyhow::{anyhow, bail, Result};
use dialoguer::{Confirm, Password};

use crate::cli::RemoveArgs;
use crate::providers::github::{GitHubClient, GitHubTarget};
use crate::providers::gitlab;
use crate::state::{ProviderKind, RunnerRecord, StateStore};
use crate::system::{self, systemd};

pub fn run(args: RemoveArgs) -> Result<()> {
    system::require_linux_root()?;

    let mut store = StateStore::load_default()?;
    let rec = store
        .find(&args.name)
        .cloned()
        .ok_or_else(|| anyhow!("runner `{}` is not managed locally", args.name))?;

    if !rec.owns_files() {
        let prompt = format!(
            "Stop tracking adopted runner `{}`? Its service and files are left as they are.",
            rec.name
        );
        if !args.yes
            && !Confirm::new()
                .with_prompt(prompt)
                .default(false)
                .interact()?
        {
            println!("Aborted.");
            return Ok(());
        }
        forget_if_adopted(&mut store, &rec.name);
        store.save_default()?;
        println!(
            "Runner `{}` is no longer tracked; `{}` was left untouched.",
            rec.name, rec.service_name
        );
        return Ok(());
    }

    if !args.yes {
        let confirmed = Confirm::new()
            .with_prompt(format!(
                "Stop, deregister, and delete {} runner `{}` ({})?",
                rec.provider, rec.name, rec.url
            ))
            .default(false)
            .interact()?;
        if !confirmed {
            println!("Aborted.");
            return Ok(());
        }
    }

    println!(
        "[1/4] Stopping and removing systemd service `{}`...",
        rec.service_name
    );
    systemd::remove_unit(&rec.name, &rec.service_name)?;

    println!(
        "[2/4] Deregistering {} runner `{}`...",
        rec.provider, rec.name
    );
    let deregister_res =
        deregister_runner(&rec, args.pat.as_deref(), args.token.as_deref(), args.force);
    if let Err(err) = deregister_res {
        if args.force {
            eprintln!(
                "warning: remote deregistration skipped/failed ({err}); continuing due to --force"
            );
        } else {
            return Err(err);
        }
    }

    println!(
        "[3/4] Removing runner directory {}...",
        rec.install_dir.display()
    );
    if rec.install_dir.exists() {
        fs::remove_dir_all(&rec.install_dir)?;
    }

    println!("[4/4] Updating local state...");
    store.remove(&rec.name);
    store.save_default()?;

    println!("Runner `{}` removed cleanly.", rec.name);
    Ok(())
}

/// Drop an adopted runner's record. Returns `false` for rakku-installed runners, which need
/// the full removal path.
fn forget_if_adopted(store: &mut StateStore, name: &str) -> bool {
    if store.find(name).is_none_or(|r| r.owns_files()) {
        return false;
    }
    store.remove(name).is_some()
}

fn deregister_runner(
    rec: &RunnerRecord,
    pat: Option<&str>,
    manual_token: Option<&str>,
    force: bool,
) -> Result<()> {
    match rec.provider {
        ProviderKind::Github => deregister_github(rec, pat, manual_token, force),
        ProviderKind::Gitlab => gitlab::deregister(rec),
        ProviderKind::Gitea => {
            println!(
                "      Note: Gitea act_runner has no CLI unregister command; remove `{}` from Gitea Settings -> Actions -> Runners if still listed.",
                rec.name
            );
            Ok(())
        }
    }
}

fn deregister_github(
    rec: &RunnerRecord,
    pat: Option<&str>,
    manual_token: Option<&str>,
    force: bool,
) -> Result<()> {
    let remove_token = if let Some(tok) = manual_token {
        tok.to_string()
    } else if let Some(p) = pat {
        let target = GitHubTarget::parse(&rec.url)?;
        GitHubClient::new().create_remove_token(&target, p)?
    } else if force {
        bail!("no --pat or --token supplied");
    } else {
        let tok = Password::new()
            .with_prompt("GitHub PAT or manual removal token (or re-run with --force to skip)")
            .interact()?;
        if tok.trim().is_empty() {
            bail!("empty token provided");
        }
        if tok.starts_with("ghp_") || tok.starts_with("github_pat_") {
            let target = GitHubTarget::parse(&rec.url)?;
            GitHubClient::new().create_remove_token(&target, &tok)?
        } else {
            tok
        }
    };

    let config_script = rec.install_dir.join("config.sh");
    if !config_script.exists() {
        bail!("{} not found", config_script.display());
    }
    let script_str = config_script
        .to_str()
        .ok_or_else(|| anyhow!("runner path contains invalid UTF-8"))?;

    let args = vec!["remove".to_string(), "--token".to_string(), remove_token];
    system::run_as_user(&rec.linux_user, &rec.install_dir, script_str, &args)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    use crate::state::RunnerScope;

    fn record(name: &str, dir: &Path) -> RunnerRecord {
        RunnerRecord {
            name: name.into(),
            provider: ProviderKind::Gitea,
            url: "https://gitea.example.com".into(),
            scope: RunnerScope::Instance,
            labels: Vec::new(),
            runner_group: None,
            linux_user: "act".into(),
            container_runtime: Default::default(),
            docker_access: false,
            sudo_access: false,
            install_dir: dir.to_path_buf(),
            service_name: "act.service".into(),
            runner_version: "unknown".into(),
            ephemeral: false,
            memory_limit: None,
            cpu_quota: None,
            env_vars: Vec::new(),
            env_file: None,
            installed_at: chrono::Utc::now(),
            updated_at: None,
            adopted: false,
        }
    }

    #[test]
    fn forgetting_an_adopted_runner_leaves_its_files() {
        let dir = tempfile::tempdir().unwrap();
        let mut rec = record("a", dir.path());
        let mut store = StateStore::default();
        store.upsert(rec.clone());
        assert!(
            !forget_if_adopted(&mut store, "a"),
            "rakku-installed runners take the full removal path"
        );
        rec.adopted = true;
        store.upsert(rec);
        assert!(forget_if_adopted(&mut store, "a"));
        assert!(store.find("a").is_none() && dir.path().exists());
    }
}
