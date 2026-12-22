//! Tell the user when a newer `rakku` release exists. Never installs anything and never fails
//! the command it follows.

use std::fs;
use std::io::{self, IsTerminal};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::config::{self, APP_NAME, APP_REPO, GITHUB_API_BASE};

const CHECK_EVERY_SECS: u64 = 24 * 60 * 60;
const TIMEOUT: Duration = Duration::from_secs(2);
const CACHE_FILE: &str = "update-check.json";
const OPT_OUT_FILE: &str = "no-update-check";
const OPT_OUT_ENV: &str = "RAKKU_NO_UPDATE_CHECK";

#[derive(Default, Serialize, Deserialize)]
struct Cache {
    /// Unix seconds of the last attempt, successful or not.
    checked_at: u64,
    latest: Option<String>,
}

/// Print a one-line notice on stderr if a newer release is known. Does nothing when output is
/// not a terminal (scripts, cron) or the user opted out.
pub fn notify() {
    if !io::stdout().is_terminal() || opted_out() {
        return;
    }
    let Some(path) = cache_path() else {
        return;
    };
    let Ok(now) = SystemTime::now().duration_since(UNIX_EPOCH) else {
        return;
    };
    let latest = latest_version(&path, now.as_secs(), fetch_latest);
    if let Some(line) = notice(env!("CARGO_PKG_VERSION"), latest.as_deref()) {
        eprintln!("\n{line}");
    }
}

fn opted_out() -> bool {
    std::env::var_os(OPT_OUT_ENV).is_some_and(|v| !v.is_empty())
        || config::state_file_path()
            .with_file_name(OPT_OUT_FILE)
            .exists()
}

/// Root keeps the cache beside the state file. Other users cannot write there, so they get
/// their own; root never writes under `$HOME`, which `sudo` may leave pointing at a user's.
fn cache_path() -> Option<PathBuf> {
    let uid = Command::new("id").arg("-u").output().ok()?;
    if String::from_utf8_lossy(&uid.stdout).trim() == "0" {
        return Some(config::state_file_path().with_file_name(CACHE_FILE));
    }
    let base = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| Some(PathBuf::from(std::env::var_os("HOME")?).join(".cache")))?;
    Some(base.join(APP_NAME).join(CACHE_FILE))
}

/// The newest known release, asking `fetch` at most once a day.
///
/// The attempt is recorded before asking, so an offline or rate-limited host waits once a day
/// rather than on every command. If it cannot be recorded, `fetch` is not called at all.
fn latest_version(path: &Path, now: u64, fetch: impl FnOnce() -> Option<String>) -> Option<String> {
    let mut cache: Cache = fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default();
    let fresh = now
        .checked_sub(cache.checked_at)
        .is_some_and(|age| age < CHECK_EVERY_SECS);
    if fresh {
        return cache.latest;
    }
    cache.checked_at = now;
    if save(path, &cache).is_err() {
        return cache.latest;
    }
    if let Some(latest) = fetch() {
        cache.latest = Some(latest);
        // The attempt is already recorded; losing the answer only hides one day's notice.
        let _ = save(path, &cache);
    }
    cache.latest
}

fn save(path: &Path, cache: &Cache) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, serde_json::to_vec(cache)?)
}

/// Ask GitHub for the latest release tag, giving up after [`TIMEOUT`]. The thread is there
/// because the HTTP client's own timeout does not cover a slow DNS lookup.
fn fetch_latest() -> Option<String> {
    let repo = std::env::var("RAKKU_REPO").unwrap_or_else(|_| APP_REPO.to_string());
    let url = format!("{GITHUB_API_BASE}/repos/{repo}/releases/latest");
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        let _ = sender.send(query(&url));
    });
    receiver.recv_timeout(TIMEOUT).ok().flatten()
}

fn query(url: &str) -> Option<String> {
    #[derive(Deserialize)]
    struct Release {
        tag_name: String,
    }
    let release: Release = ureq::AgentBuilder::new()
        .user_agent(&format!("{APP_NAME}/{}", env!("CARGO_PKG_VERSION")))
        .timeout(TIMEOUT)
        .build()
        .get(url)
        .set("Accept", "application/vnd.github+json")
        .call()
        .ok()?
        .into_json()
        .ok()?;
    Some(release.tag_name)
}

/// `x.y.z`, with or without a leading `v`. Pre-releases and anything else give `None`.
fn parse_version(text: &str) -> Option<(u64, u64, u64)> {
    let text = text.strip_prefix('v').unwrap_or(text);
    let mut parts = text.split('.').map(|p| p.parse::<u64>().ok());
    let version = (parts.next()??, parts.next()??, parts.next()??);
    parts.next().is_none().then_some(version)
}

/// The line to show when `latest` is newer than `current`. Built from parsed numbers only, so
/// text from the network or the cache file never reaches the terminal.
fn notice(current: &str, latest: Option<&str>) -> Option<String> {
    let (major, minor, patch) = parse_version(latest?)?;
    ((major, minor, patch) > parse_version(current)?).then(|| {
        format!(
            "A new {APP_NAME} is available: v{current} → v{major}.{minor}.{patch}. \
             Run `sudo {APP_NAME} self-update`."
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    const DAY: u64 = CHECK_EVERY_SECS;

    #[test]
    fn announces_only_a_newer_release() {
        let line = notice("0.3.1", Some("v0.10.0")).unwrap();
        assert!(line.contains("v0.3.1 → v0.10.0"), "{line}");
        assert!(line.contains("sudo rakku self-update"), "{line}");
        assert_eq!(notice("0.3.1", Some("0.3.1")), None);
        assert_eq!(notice("0.4.0", Some("0.3.9")), None);
        assert_eq!(notice("0.3.1", None), None);
    }

    #[test]
    fn refuses_text_that_is_not_a_plain_version() {
        assert_eq!(parse_version("v1.2.3"), Some((1, 2, 3)));
        for bad in ["1.2", "1.2.3.4", "1.2.3-rc1", "9.9.9\u{1b}[2J", ""] {
            assert_eq!(parse_version(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn asks_at_most_once_a_day() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("sub").join(CACHE_FILE);
        let at = |now, answer: Option<&str>| {
            let mut asked = false;
            let latest = latest_version(&path, now, || {
                asked = true;
                answer.map(String::from)
            });
            (asked, latest)
        };

        assert_eq!(at(DAY, Some("v0.4.0")), (true, Some("v0.4.0".into())));
        assert_eq!(at(DAY + 60, Some("v0.5.0")), (false, Some("v0.4.0".into())));
        // A failed attempt still counts, and keeps what was known.
        assert_eq!(at(2 * DAY, None), (true, Some("v0.4.0".into())));
        assert_eq!(at(2 * DAY + 60, None), (false, Some("v0.4.0".into())));
        // A clock set back must not silence the check.
        assert!(at(DAY, None).0);
    }

    #[test]
    fn never_asks_when_the_attempt_cannot_be_recorded() {
        let dir = tempdir().unwrap();
        let blocker = dir.path().join("file");
        fs::write(&blocker, "").unwrap();
        let latest = latest_version(&blocker.join(CACHE_FILE), DAY, || {
            panic!("asked without being able to record it")
        });
        assert_eq!(latest, None);
    }
}
