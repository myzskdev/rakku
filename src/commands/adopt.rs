//! `rakku adopt`: track runners that were set up without rakku, leaving them as they are.

use std::collections::BTreeSet;
use std::path::Path;

use anyhow::{bail, Result};
use chrono::Utc;
use dialoguer::MultiSelect;

use crate::cli::AdoptArgs;
use crate::config::APP_NAME;
use crate::state::{ContainerRuntime, ProviderKind, RunnerRecord, StateStore};
use crate::system::discovery::{self, Candidate};
use crate::system::{self, run_as_user, run_checked};

pub fn run(args: AdoptArgs) -> Result<()> {
    system::require_linux_root()?;

    let mut store = StateStore::load_default()?;
    let found = untracked(scan()?, &store);
    if found.is_empty() && args.units.is_empty() {
        println!("No untracked runners found. Only systemd services are detected.");
        return Ok(());
    }

    let selected = select(found, &args)?;
    if selected.is_empty() {
        println!("Nothing adopted.");
        return Ok(());
    }

    let mut adopted = Vec::new();
    for candidate in selected {
        let name = unique_name(&candidate.name, &store);
        let version = runner_version(&candidate);
        adopted.push(format!("  - `{name}` ({})", candidate.unit));
        store.upsert(to_record(candidate, name, version));
    }
    store.save_default()?;

    println!("Now tracking, with services and files left as they are:");
    for line in adopted {
        println!("{line}");
    }
    println!("\nRun `{APP_NAME} list` to see them.");
    Ok(())
}

/// Every runner among this host's systemd services.
fn scan() -> Result<Vec<Candidate>> {
    let loaded = run_checked(
        "systemctl",
        &[
            "list-units",
            "--type=service",
            "--all",
            "--plain",
            "--no-legend",
        ],
    )?;
    let installed = run_checked(
        "systemctl",
        &["list-unit-files", "--type=service", "--no-legend"],
    )?;
    let loaded = String::from_utf8_lossy(&loaded.stdout);
    let installed = String::from_utf8_lossy(&installed.stdout);

    let mut found = Vec::new();
    let mut seen = BTreeSet::new();
    for unit in unit_names(&[&loaded, &installed]) {
        // One unreadable unit must not hide the others.
        let Ok(out) = run_checked(
            "systemctl",
            &[
                "show",
                &unit,
                "--property=Id,ExecStart,User,WorkingDirectory",
            ],
        ) else {
            continue;
        };
        let Some(info) = discovery::parse_unit(&unit, &String::from_utf8_lossy(&out.stdout)) else {
            continue;
        };
        // An alias shows the same unit again.
        if !seen.insert(info.unit.clone()) {
            continue;
        }
        let Some(provider) = discovery::classify(&info) else {
            continue;
        };
        let metadata = discovery::metadata_path(&info, provider)
            .and_then(|path| read_metadata(&info.user, &path));
        found.extend(discovery::describe(&info, provider, metadata.as_deref()));
    }
    Ok(found)
}

/// Read a runner's metadata file as the service's user: the path may be writable by that user,
/// and a symlink there must not reach anything only root can read.
fn read_metadata(user: &str, path: &Path) -> Option<String> {
    let out = run_as_user(user, Path::new("/"), "timeout", &read_args(path)).ok()?;
    String::from_utf8(out.stdout).ok()
}

/// `timeout` arguments that read at most 1 MiB of `path`, so a FIFO or device cannot hang us.
fn read_args(path: &Path) -> Vec<String> {
    ["5", "head", "-c", "1048576", "--"]
        .map(String::from)
        .into_iter()
        .chain([path.to_string_lossy().into_owned()])
        .collect()
}

/// Service names from `systemctl list-units` / `list-unit-files` output, without templates.
fn unit_names(outputs: &[&str]) -> Vec<String> {
    outputs
        .iter()
        .flat_map(|out| out.lines())
        .filter_map(|line| line.split_whitespace().next())
        .filter(|name| name.ends_with(".service") && !name.ends_with("@.service"))
        .map(ToString::to_string)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

fn untracked(candidates: Vec<Candidate>, store: &StateStore) -> Vec<Candidate> {
    candidates
        .into_iter()
        .filter(|c| !store.runners.iter().any(|r| r.service_name == c.unit))
        .collect()
}

fn select(found: Vec<Candidate>, args: &AdoptArgs) -> Result<Vec<Candidate>> {
    if !args.units.is_empty() {
        if let Some(missing) = args
            .units
            .iter()
            .find(|unit| !found.iter().any(|c| &c.unit == *unit))
        {
            bail!("`{missing}` is not an untracked runner service");
        }
        return Ok(found
            .into_iter()
            .filter(|c| args.units.contains(&c.unit))
            .collect());
    }
    if args.all {
        return Ok(found);
    }

    let lines: Vec<String> = found
        .iter()
        .map(|c| {
            let count = if c.runner_count > 1 {
                format!("  ({} runners)", c.runner_count)
            } else {
                String::new()
            };
            format!(
                "{:<7} {}  {}  {}{count}",
                c.provider.to_string(),
                c.name,
                c.url,
                c.unit
            )
        })
        .collect();
    let picked = MultiSelect::new()
        .with_prompt("Adopt which runners? (space selects, enter confirms)")
        .items(&lines)
        .interact()?;
    Ok(found
        .into_iter()
        .enumerate()
        .filter(|(i, _)| picked.contains(i))
        .map(|(_, c)| c)
        .collect())
}

/// `wanted`, or `wanted-2`, `wanted-3`… if a tracked runner already has that name.
fn unique_name(wanted: &str, store: &StateStore) -> String {
    let mut name = wanted.to_string();
    let mut suffix = 2;
    while store.find(&name).is_some() {
        name = format!("{wanted}-{suffix}");
        suffix += 1;
    }
    name
}

/// Ask the runner binary for its version, as the service's own user.
fn runner_version(candidate: &Candidate) -> String {
    version_command(candidate)
        .and_then(|args| run_as_user(&candidate.user, &candidate.dir, "timeout", &args).ok())
        .and_then(|out| parse_version(&String::from_utf8_lossy(&out.stdout)))
        .unwrap_or_else(|| "unknown".to_string())
}

/// `timeout` arguments that print the runner's version. `None` for GitHub: `Runner.Listener`
/// writes to and prunes its `_diag` logs even for `--version`.
fn version_command(candidate: &Candidate) -> Option<Vec<String>> {
    if candidate.provider == ProviderKind::Github {
        return None;
    }
    Some(vec![
        "10".to_string(),
        candidate.binary.to_str()?.to_string(),
        "--version".to_string(),
    ])
}

/// The first `x.y.z` token, with or without a leading `v`.
fn parse_version(output: &str) -> Option<String> {
    output
        .split_whitespace()
        .map(|token| token.trim_start_matches('v'))
        .find(|token| {
            token.split('.').count() == 3
                && token
                    .split('.')
                    .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
        })
        .map(ToString::to_string)
}

fn to_record(c: Candidate, name: String, version: String) -> RunnerRecord {
    RunnerRecord {
        name,
        provider: c.provider,
        url: c.url,
        scope: c.scope,
        labels: c.labels,
        runner_group: None,
        linux_user: c.user,
        container_runtime: ContainerRuntime::None,
        docker_access: false,
        sudo_access: false,
        install_dir: c.dir,
        service_name: c.unit,
        runner_version: version,
        ephemeral: false,
        memory_limit: None,
        cpu_quota: None,
        env_vars: Vec::new(),
        env_file: None,
        installed_at: Utc::now(),
        updated_at: None,
        adopted: true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::RunnerScope;
    use std::path::Path;

    fn candidate(unit: &str, name: &str) -> Candidate {
        Candidate {
            provider: ProviderKind::Github,
            unit: unit.into(),
            name: name.into(),
            url: "https://github.com/acme/api".into(),
            scope: RunnerScope::Repo,
            labels: Vec::new(),
            user: "ci".into(),
            dir: "/srv/runner".into(),
            binary: "/srv/runner/bin/Runner.Listener".into(),
            runner_count: 1,
        }
    }

    fn store_with(name: &str, unit: &str) -> StateStore {
        let mut store = StateStore::default();
        store.upsert(to_record(
            candidate(unit, name),
            name.into(),
            "unknown".into(),
        ));
        store
    }

    #[test]
    fn skips_tracked_services_and_suffixes_duplicate_names() {
        let store = store_with("vps-01", "a.service");
        let left = untracked(
            vec![
                candidate("a.service", "vps-01"),
                candidate("b.service", "vps-01"),
            ],
            &store,
        );
        assert_eq!(left.len(), 1);
        assert_eq!(unique_name(&left[0].name, &store), "vps-01-2");
    }

    #[test]
    fn record_keeps_the_existing_service() {
        let rec = to_record(candidate("a.service", "x"), "x".into(), "unknown".into());
        assert!(rec.adopted && !rec.sudo_access && !rec.docker_access);
        assert_eq!(rec.service_name, "a.service");
    }

    #[test]
    fn reads_each_runners_version_output() {
        for (out, version) in [
            ("2.323.0\n", "2.323.0"),
            ("Version:      17.9.0\nGit revision: ab12", "17.9.0"),
            ("act_runner version v0.2.11", "0.2.11"),
        ] {
            assert_eq!(parse_version(out).as_deref(), Some(version));
        }
        assert_eq!(parse_version("command not found"), None);
    }

    #[test]
    fn lists_unit_names_from_systemctl_output() {
        let units = "a.service loaded active running A\nrunner@.service disabled\n";
        let files = "a.service enabled enabled\nb.service disabled enabled\n";
        assert_eq!(unit_names(&[units, files]), ["a.service", "b.service"]);
    }

    #[test]
    fn github_binary_is_never_executed_for_its_version() {
        assert_eq!(version_command(&candidate("a.service", "x")), None);
        let mut gitea = candidate("b.service", "y");
        gitea.provider = ProviderKind::Gitea;
        gitea.binary = "/usr/bin/act_runner".into();
        assert_eq!(
            version_command(&gitea).unwrap(),
            ["10", "/usr/bin/act_runner", "--version"]
        );
    }

    #[test]
    fn metadata_is_read_with_a_time_and_size_limit() {
        assert_eq!(
            read_args(Path::new("/r/.runner")),
            ["5", "head", "-c", "1048576", "--", "/r/.runner"]
        );
    }
}
