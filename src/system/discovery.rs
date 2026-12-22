//! Recognise CI runners that were set up without rakku, from their systemd unit and the
//! metadata the runner writes. Pure parsing: callers do the I/O.
//!
//! Only the fields listed here are read, so registration tokens never leave the source file.

use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::providers::github::GitHubTarget;
use crate::state::{ProviderKind, RunnerScope};

const DEFAULT_GITLAB_CONFIG: &str = "/etc/gitlab-runner/config.toml";

/// The parts of `systemctl show` that matter for detection.
pub struct UnitInfo {
    pub unit: String,
    pub argv: Vec<String>,
    pub user: String,
    pub working_dir: Option<PathBuf>,
}

impl UnitInfo {
    /// The program being run and its arguments, looking through a `bash`/`sh` wrapper.
    fn command(&self) -> &[String] {
        match self.argv.first().map(|a| file_name(a)) {
            Some("bash" | "sh") => &self.argv[1..],
            _ => &self.argv,
        }
    }

    /// Value of `--flag value` or `--flag=value`.
    fn flag(&self, names: &[&str]) -> Option<&str> {
        let mut args = self.command().iter();
        while let Some(arg) = args.next() {
            for name in names {
                if arg == name {
                    return args.next().map(String::as_str);
                }
                if let Some(value) = arg.strip_prefix(name).and_then(|r| r.strip_prefix('=')) {
                    return Some(value);
                }
            }
        }
        None
    }

    fn unit_stem(&self) -> &str {
        self.unit.strip_suffix(".service").unwrap_or(&self.unit)
    }

    /// The directory the runner lives or runs in.
    ///
    /// For GitHub that is the runner's own folder, taken from the program path: trusting an
    /// unrelated `WorkingDirectory` would let its owner pose as a runner.
    fn dir(&self, provider: ProviderKind) -> Option<PathBuf> {
        let program = self.command().first()?;
        let absolute = |p: &&Path| p.to_string_lossy().starts_with('/');
        if provider == ProviderKind::Github {
            let parent = Path::new(program).parent().filter(absolute);
            let root = if file_name(program) == "Runner.Listener" {
                parent.and_then(Path::parent)
            } else {
                parent
            };
            return root
                .map(Path::to_path_buf)
                .or_else(|| self.working_dir.clone());
        }
        let fallback = match provider {
            ProviderKind::Gitlab => self
                .flag(&["--working-directory", "-d"])
                .map(Path::new)
                .or_else(|| {
                    self.flag(&["--config", "-c"])
                        .and_then(|c| Path::new(c).parent())
                }),
            _ => Path::new(program).parent(),
        };
        Some(self.working_dir.clone().unwrap_or_else(|| {
            fallback
                .filter(absolute)
                .unwrap_or(Path::new("/"))
                .to_path_buf()
        }))
    }
}

/// A runner found on this host.
pub struct Candidate {
    pub provider: ProviderKind,
    pub unit: String,
    pub name: String,
    pub url: String,
    pub scope: RunnerScope,
    pub labels: Vec<String>,
    pub user: String,
    pub dir: PathBuf,
    pub binary: PathBuf,
    pub runner_count: usize,
}

/// Parse `systemctl show <unit> --property=Id,ExecStart,User,WorkingDirectory`.
pub fn parse_unit(unit: &str, show_output: &str) -> Option<UnitInfo> {
    let property = |key: &str| {
        show_output
            .lines()
            .find_map(|l| l.strip_prefix(key)?.strip_prefix('='))
            .map(str::trim)
    };

    let exec = property("ExecStart")?;
    let argv = exec.split_once("argv[]=")?.1;
    let argv: Vec<String> = argv
        .split(" ; ")
        .next()?
        .split_whitespace()
        .map(ToString::to_string)
        .collect();
    if argv.is_empty() {
        return None;
    }

    Some(UnitInfo {
        // `Id` is the real name when `unit` is an alias.
        unit: property("Id")
            .filter(|id| !id.is_empty())
            .unwrap_or(unit)
            .to_string(),
        argv,
        user: property("User")
            .filter(|u| !u.is_empty())
            .unwrap_or("root")
            .to_string(),
        working_dir: property("WorkingDirectory")
            .map(|d| d.trim_start_matches(['!', '-']))
            .filter(|d| d.starts_with('/'))
            .map(PathBuf::from),
    })
}

/// Which CI runner, if any, this unit starts.
pub fn classify(info: &UnitInfo) -> Option<ProviderKind> {
    let command = info.command();
    let has_arg = |wanted: &str| command.iter().skip(1).any(|a| a == wanted);
    match file_name(command.first()?) {
        "runsvc.sh" | "run.sh" | "Runner.Listener" => Some(ProviderKind::Github),
        "gitlab-runner" if has_arg("run") => Some(ProviderKind::Gitlab),
        "act_runner" | "gitea-runner" if has_arg("daemon") => Some(ProviderKind::Gitea),
        _ => None,
    }
}

/// The file that records the runner's name and server.
pub fn metadata_path(info: &UnitInfo, provider: ProviderKind) -> Option<PathBuf> {
    Some(match provider {
        ProviderKind::Gitlab => PathBuf::from(
            info.flag(&["--config", "-c"])
                .unwrap_or(DEFAULT_GITLAB_CONFIG),
        ),
        ProviderKind::Github | ProviderKind::Gitea => info.dir(provider)?.join(".runner"),
    })
}

/// Build a candidate from the unit and the metadata text, if it could be read.
///
/// Returns `None` for a GitHub match without its `.runner` file: a script called `run.sh`
/// alone says nothing.
pub fn describe(
    info: &UnitInfo,
    provider: ProviderKind,
    metadata: Option<&str>,
) -> Option<Candidate> {
    let metadata = metadata.map(|m| m.trim_start_matches('\u{feff}'));
    let dir = info.dir(provider)?;
    let program = PathBuf::from(info.command().first()?);
    let mut found = Candidate {
        provider,
        unit: info.unit.clone(),
        name: info.unit_stem().to_string(),
        url: "unknown".to_string(),
        scope: RunnerScope::Instance,
        labels: Vec::new(),
        user: info.user.clone(),
        binary: program,
        dir,
        runner_count: 1,
    };

    match provider {
        ProviderKind::Github => {
            #[derive(Deserialize)]
            #[serde(rename_all = "camelCase")]
            struct Runner {
                agent_name: String,
                git_hub_url: Option<String>,
            }
            let runner: Runner = serde_json::from_str(metadata?).ok()?;
            found.name = runner.agent_name;
            if let Some(url) = runner.git_hub_url {
                if let Ok(target) = GitHubTarget::parse(&url) {
                    found.scope = target.scope();
                }
                found.url = url;
            }
            found.binary = found.dir.join("bin").join("Runner.Listener");
        }
        ProviderKind::Gitlab => {
            let runners = metadata.map(gitlab_runners).unwrap_or_default();
            found.runner_count = runners.len();
            if let [only] = runners.as_slice() {
                found.name = only.name.clone().unwrap_or(found.name);
                found.url = only.url.clone().unwrap_or(found.url);
            } else if let Some(first) = runners.first() {
                let shared = runners.iter().all(|r| r.url == first.url);
                found.url = match &first.url {
                    Some(url) if shared => url.clone(),
                    _ => "multiple".to_string(),
                };
            }
        }
        ProviderKind::Gitea => {
            #[derive(Deserialize)]
            struct Runner {
                name: Option<String>,
                address: Option<String>,
                #[serde(default)]
                labels: Vec<String>,
            }
            if let Some(runner) = metadata.and_then(|m| serde_json::from_str::<Runner>(m).ok()) {
                found.name = runner.name.unwrap_or(found.name);
                found.url = runner.address.unwrap_or(found.url);
                found.labels = runner
                    .labels
                    .iter()
                    .map(|l| l.split(':').next().unwrap_or(l).to_string())
                    .collect();
            }
        }
    }

    // These come from files the runner user can write and end up on root's terminal.
    let stem = info.unit_stem();
    found.name = printable(&found.name).unwrap_or_else(|| stem.to_string());
    found.url = printable(&found.url).unwrap_or_else(|| "unknown".to_string());
    found.labels = found.labels.iter().filter_map(|l| printable(l)).collect();
    Some(found)
}

/// `text` without control characters, capped in length; `None` if nothing is left.
fn printable(text: &str) -> Option<String> {
    let clean: String = text.chars().filter(|c| !c.is_control()).take(200).collect();
    let clean = clean.trim();
    (!clean.is_empty()).then(|| clean.to_string())
}

#[derive(Default)]
struct GitlabRunner {
    name: Option<String>,
    url: Option<String>,
}

/// Read `name` and `url` from each `[[runners]]` table of a GitLab `config.toml`.
fn gitlab_runners(toml: &str) -> Vec<GitlabRunner> {
    let mut runners: Vec<GitlabRunner> = Vec::new();
    let mut in_runner = false;
    for line in toml.lines().map(str::trim) {
        if line.starts_with('[') {
            // Sub-tables such as `[runners.docker]` have their own `name` keys.
            in_runner = line.starts_with("[[runners]]");
            if in_runner {
                runners.push(GitlabRunner::default());
            }
            continue;
        }
        if !in_runner {
            continue;
        }
        let (Some((key, value)), Some(runner)) = (line.split_once('='), runners.last_mut()) else {
            continue;
        };
        match key.trim() {
            "name" => runner.name = quoted(value),
            "url" => runner.url = quoted(value),
            _ => {}
        }
    }
    runners
}

/// The contents of a single-line TOML string, ignoring any trailing comment.
fn quoted(value: &str) -> Option<String> {
    let value = value.trim();
    let quote = value.chars().next().filter(|c| matches!(c, '"' | '\''))?;
    value[1..].split_once(quote).map(|(s, _)| s.to_string())
}

fn file_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn show(argv: &str, user: &str, wd: &str) -> String {
        let path = argv.split(' ').next().unwrap();
        format!("ExecStart={{ path={path} ; argv[]={argv} ; ignore_errors=no ; pid=0 }}\nUser={user}\nWorkingDirectory={wd}\n")
    }

    #[test]
    fn detects_github_svc_runner_with_bom_metadata() {
        let info = parse_unit(
            "actions.runner.acme-api.vps-01.service",
            &show(
                "/home/ci/actions-runner/runsvc.sh",
                "ci",
                "/home/ci/actions-runner",
            ),
        )
        .unwrap();
        assert_eq!(classify(&info), Some(ProviderKind::Github));
        let c = describe(
            &info,
            ProviderKind::Github,
            Some(
                "\u{feff}{\"agentName\":\"vps-01\",\"gitHubUrl\":\"https://github.com/acme/api\"}",
            ),
        )
        .unwrap();
        assert!(describe(&info, ProviderKind::Github, None).is_none());
        assert_eq!(
            (c.name.as_str(), c.url.as_str(), c.scope),
            ("vps-01", "https://github.com/acme/api", RunnerScope::Repo)
        );
        assert_eq!(
            c.binary,
            PathBuf::from("/home/ci/actions-runner")
                .join("bin")
                .join("Runner.Listener")
        );
    }

    #[test]
    fn detects_package_gitlab_service_with_several_runners() {
        let info = parse_unit(
            "gitlab-runner.service",
            &show(
                "/usr/bin/gitlab-runner run --config /etc/gitlab-runner/config.toml --working-directory /home/gitlab-runner --user gitlab-runner",
                "",
                "",
            ),
        )
        .unwrap();
        assert_eq!(info.user, "root");
        assert_eq!(
            metadata_path(&info, ProviderKind::Gitlab).unwrap(),
            PathBuf::from("/etc/gitlab-runner/config.toml")
        );
        let toml = "concurrent = 2\n[[runners]]\n  name = \"a\"\n  url = \"https://gl.example.com\"\n  token = \"secret\"\n  [[runners.docker.services]]\n    name = \"postgres\"\n[[runners]]\n  name = \"b\"\n  url = \"https://gl.example.com\"\n";
        let c = describe(&info, ProviderKind::Gitlab, Some(toml)).unwrap();
        assert_eq!(
            (c.name.as_str(), c.url.as_str(), c.runner_count),
            ("gitlab-runner", "https://gl.example.com", 2)
        );
        assert_eq!(c.dir, PathBuf::from("/home/gitlab-runner"));

        let single = "[[runners]]\nname = \"builder\" # main\nurl = 'https://gl.example.com'\n";
        let c = describe(&info, ProviderKind::Gitlab, Some(single)).unwrap();
        assert_eq!(
            (c.name.as_str(), c.url.as_str()),
            ("builder", "https://gl.example.com")
        );
    }

    #[test]
    fn detects_gitea_runner_and_falls_back_without_metadata() {
        let info = parse_unit(
            "act.service",
            &show("/usr/local/bin/act_runner daemon", "act", "!/var/lib/act"),
        )
        .unwrap();
        assert_eq!(classify(&info), Some(ProviderKind::Gitea));
        let c = describe(&info, ProviderKind::Gitea, None).unwrap();
        assert_eq!((c.name.as_str(), c.url.as_str()), ("act", "unknown"));
        assert_eq!(c.dir, PathBuf::from("/var/lib/act"));

        let json = r#"{"name":"g1","address":"https://gitea.example.com","token":"secret","labels":["ubuntu-latest:docker://node:20"]}"#;
        let c = describe(&info, ProviderKind::Gitea, Some(json)).unwrap();
        assert_eq!(
            (c.name.as_str(), c.url.as_str(), c.labels),
            (
                "g1",
                "https://gitea.example.com",
                vec!["ubuntu-latest".to_string()]
            )
        );
    }

    #[test]
    fn ignores_unrelated_services() {
        let info = parse_unit("nginx.service", &show("/usr/sbin/nginx -g daemon", "", "")).unwrap();
        assert_eq!(classify(&info), None);
        assert!(parse_unit("x.service", "ExecStart=\nUser=\n").is_none());
    }

    #[test]
    fn github_folder_comes_from_the_program_path() {
        let meta = Some(r#"{"agentName":"a"}"#);
        let info = parse_unit("a.service", &show("/home/ci/r/run.sh", "", "/home/alice")).unwrap();
        assert_eq!(
            describe(&info, ProviderKind::Github, meta).unwrap().dir,
            PathBuf::from("/home/ci/r")
        );

        let info = parse_unit("a.service", &show("/bin/bash run.sh", "ci", "")).unwrap();
        assert!(metadata_path(&info, ProviderKind::Github).is_none());
        assert!(describe(&info, ProviderKind::Github, meta).is_none());
    }

    #[test]
    fn an_alias_is_reported_under_the_real_unit_name() {
        let out = format!(
            "Id=gitlab-runner.service\n{}",
            show("/usr/bin/gitlab-runner run", "", "")
        );
        assert_eq!(
            parse_unit("ci.service", &out).unwrap().unit,
            "gitlab-runner.service"
        );
    }

    #[test]
    fn control_characters_from_metadata_are_removed() {
        let info = parse_unit(
            "act.service",
            &show("/usr/bin/act_runner daemon", "act", "/var/act"),
        )
        .unwrap();
        let json = r#"{"name":"\u001b[2J\nfake","address":"\r","labels":["a\u0007b"]}"#;
        let c = describe(&info, ProviderKind::Gitea, Some(json)).unwrap();
        assert_eq!(
            (c.name.as_str(), c.url.as_str(), c.labels),
            ("[2Jfake", "unknown", vec!["ab".to_string()])
        );
    }

    /// Captured from systemd 255, unlike the shapes `show` builds above.
    #[test]
    fn parses_real_systemctl_show_output() {
        let out = "ExecStart={ path=/usr/sbin/cron ; argv[]=/usr/sbin/cron -f -P $EXTRA_OPTS ; ignore_errors=no ; start_time=[Tue 2026-12-22 10:06:38 +07] ; stop_time=[n/a] ; pid=180 ; code=(null) ; status=0/0 }\nWorkingDirectory=\nUser=\nId=cron.service\n";
        let info = parse_unit("cron.service", out).unwrap();
        assert_eq!(info.argv, ["/usr/sbin/cron", "-f", "-P", "$EXTRA_OPTS"]);
        assert_eq!(
            (info.unit.as_str(), info.user.as_str()),
            ("cron.service", "root")
        );
        assert!(info.working_dir.is_none() && classify(&info).is_none());
    }
}
