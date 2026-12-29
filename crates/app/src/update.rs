//! Updates: a thread asks GitHub for the latest release now and then; when it is newer, it downloads the installer
//! for this machine in the background and checks its SHA-256 against the one GitHub publishes. The bar then shows a
//! green arrow; a click checks the file again, downloads it again if need be, installs it and starts the app again. Only
//! an installed app updates (an `.app` bundle on macOS, the install folder on Windows), never one run from a source
//! checkout.
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;
use std::time::Duration;
use tokio::sync::{Mutex, watch};

/// What the bar shows, for the checking thread and a check asked from a menu.
static STATE: OnceLock<watch::Sender<State>> = OnceLock::new();
/// One check at a time: the thread's and a menu's would download the same file.
static CHECKING: Mutex<()> = Mutex::const_new(());

pub const REPO: &str = "flav-code/asterism";
const CHECK_EVERY: Duration = Duration::from_secs(6 * 3600);
/// After launch, the first check waits a little: the history is being read then.
const FIRST_CHECK: Duration = Duration::from_secs(20);

#[derive(Clone, Debug, PartialEq)]
pub enum State {
    /// Up to date, not checked yet, or this copy can't update itself.
    Idle,
    Downloading {
        version: String,
        done: f32,
    },
    Ready {
        version: String,
        file: PathBuf,
        sha256: String,
    },
}

/// What a release brings: when it came out and the lines under its "What's new".
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Notes {
    pub version: String,
    /// The day it was published, "YYYY-MM-DD"; empty when the release does not say.
    pub date: String,
    pub sections: Vec<Section>,
}

/// One part of a release's notes ("New", "Fixed") and its lines.
#[derive(Clone, Debug, PartialEq)]
pub struct Section {
    pub title: String,
    pub items: Vec<String>,
}

/// The "What's new" part of a release's text: under that `##` title, a `###` line opens a section and each `- ` line
/// is one of its items. A release without it (the ones before 0.1.10) has no notes.
pub fn parse_notes(body: &str) -> Vec<Section> {
    let mut sections: Vec<Section> = Vec::new();
    let mut inside = false;
    for line in body.lines().map(str::trim) {
        if let Some(title) = line.strip_prefix("## ") {
            inside = title.eq_ignore_ascii_case("What's new");
        } else if !inside {
            continue;
        } else if let Some(title) = line.strip_prefix("### ") {
            sections.push(Section { title: title.to_string(), items: Vec::new() });
        } else if let (Some(item), Some(section)) = (line.strip_prefix("- "), sections.last_mut()) {
            section.items.push(item.replace('`', ""));
        }
    }
    sections.retain(|s| !s.items.is_empty());
    sections
}

fn notes_from(release: &serde_json::Value) -> Notes {
    Notes {
        version: release["tag_name"].as_str().unwrap_or_default().trim_start_matches('v').to_string(),
        date: release["published_at"].as_str().and_then(|d| d.get(..10)).unwrap_or_default().to_string(),
        sections: parse_notes(release["body"].as_str().unwrap_or_default()),
    }
}

/// One release as GitHub describes it.
fn release_json(url: &str) -> Result<serde_json::Value, String> {
    agent()
        .get(url)
        .header("User-Agent", &format!("Asterism/{}", env!("CARGO_PKG_VERSION")))
        .header("Accept", "application/vnd.github+json")
        .call()
        .map_err(|e| e.to_string())?
        .body_mut()
        .read_json()
        .map_err(|e| e.to_string())
}

/// The notes of the release of `version`, asked from GitHub: it blocks, so call it off the window's thread.
/// ASTERISM_NOTES_URL (a test release) is asked instead when set.
pub fn notes_of(version: &str) -> Result<Notes, String> {
    let url =
        std::env::var("ASTERISM_NOTES_URL").unwrap_or_else(|_| format!("https://api.github.com/repos/{REPO}/releases/tags/v{version}"));
    release_json(&url).map(|release| notes_from(&release))
}

/// What this machine downloads: the end of the release asset's name.
fn asset_suffix() -> Option<&'static str> {
    if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        Some("-macos-arm64.dmg")
    } else if cfg!(all(target_os = "macos", target_arch = "x86_64")) {
        Some("-macos-x64.dmg")
    } else if cfg!(all(windows, target_arch = "x86_64")) {
        Some("-windows-x64-setup.exe")
    } else {
        None
    }
}

/// Where this copy is installed: the `.app` bundle on macOS, the install folder on Windows. None when it runs from a
/// build folder (then it never updates itself).
pub fn installed_at() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    if cfg!(target_os = "macos") {
        let bundle = exe.parent()?.parent()?.parent()?;
        (bundle.extension().is_some_and(|e| e == "app")).then(|| bundle.to_path_buf())
    } else if cfg!(windows) {
        let dir = exe.parent()?;
        dir.join("uninstall.exe").is_file().then(|| dir.to_path_buf())
    } else {
        None
    }
}

/// "0.10.2" > "0.9.7": numbers compared part by part.
pub fn newer(remote: &str, local: &str) -> bool {
    let parts = |v: &str| v.trim_start_matches('v').split('.').map(|p| p.parse::<u64>().unwrap_or(0)).collect::<Vec<_>>();
    parts(remote) > parts(local)
}

/// Starts the checking thread; the returned channel says what the bar should show.
pub fn start() -> watch::Receiver<State> {
    let tx = STATE.get_or_init(|| watch::channel(State::Idle).0);
    let rx = tx.subscribe();
    if installed_at().is_none() || std::env::var("ASTERISM_NO_UPDATES").is_ok() {
        return rx;
    }
    let lock = hold(&folder());
    std::thread::Builder::new()
        .name("updates".into())
        .spawn(move || {
            let _held = lock; // for as long as the app runs
            // ASTERISM_UPDATE_URL (a test release) checks right away.
            std::thread::sleep(if std::env::var("ASTERISM_UPDATE_URL").is_ok() { Duration::from_secs(2) } else { FIRST_CHECK });
            // Not at launch: until then, the script of an update may still be swapping the bundles.
            remove_left(&downloads());
            loop {
                if let Err(e) = check_once(tx) {
                    eprintln!("update check: {e}");
                }
                if tx.is_closed() {
                    break;
                }
                std::thread::sleep(CHECK_EVERY);
            }
        })
        .ok();
    rx
}

/// Where downloads wait for their click, next to the settings: the system cleans its temporary folder by itself.
fn downloads() -> PathBuf {
    crate::settings::data_dir().join("updates")
}

/// This Asterism's own part of it: several can run at once.
fn folder() -> PathBuf {
    downloads().join(std::process::id().to_string())
}

/// Marks `dir` as the one of an Asterism that runs, until the file returned is closed.
fn hold(dir: &Path) -> std::io::Result<File> {
    std::fs::create_dir_all(dir)?;
    let lock = File::create(dir.join("lock"))?;
    lock.lock()?;
    Ok(lock)
}

/// Removes what the Asterisms that quit left behind: their downloads, the copied bundles.
fn remove_left(downloads: &Path) {
    for dir in std::fs::read_dir(downloads).into_iter().flatten().flatten().map(|e| e.path()) {
        let running = File::open(dir.join("lock")).is_ok_and(|lock| lock.try_lock().is_err());
        if !running {
            std::fs::remove_dir_all(dir).ok();
        }
    }
}

pub fn agent() -> ureq::Agent {
    ureq::Agent::config_builder().timeout_global(Some(Duration::from_secs(600))).build().into()
}

/// What a check asked from a menu found.
pub enum Checked {
    UpToDate,
    /// This version is downloaded: the green arrow installs it.
    Ready(String),
    /// Scoop installed it, and updates it.
    Scoop,
    /// It runs from a build folder.
    NotInstalled,
    /// ASTERISM_NO_UPDATES is set.
    Off,
    Failed(String),
}

/// Checks right now (and downloads a newer version), whatever the thread's schedule. It blocks until done.
pub fn check_now() -> Checked {
    if std::env::var("ASTERISM_NO_UPDATES").is_ok() {
        return Checked::Off;
    }
    let (Some(_), Some(tx)) = (installed_at(), STATE.get()) else {
        let exe = std::env::current_exe().unwrap_or_default().to_string_lossy().to_lowercase().replace('\\', "/");
        return if exe.contains("/scoop/apps/") { Checked::Scoop } else { Checked::NotInstalled };
    };
    let checked = check_once(tx);
    match (&*tx.borrow(), checked) {
        // One that waits is offered even when the check for a newer one failed.
        (State::Ready { version, .. } | State::Downloading { version, .. }, _) => Checked::Ready(version.clone()),
        (State::Idle, Err(e)) => Checked::Failed(e),
        (State::Idle, Ok(())) => Checked::UpToDate,
    }
}

fn check_once(tx: &watch::Sender<State>) -> Result<(), String> {
    // Tokio's lock, taken from plain threads: unlike std's it is never poisoned, so a check that panicked does not
    // stop the next ones.
    let _one = CHECKING.blocking_lock();
    // An update that waits does not stop the checks: a newer one takes its place.
    let than = match &*tx.borrow() {
        State::Ready { version, .. } => version.clone(),
        _ => env!("CARGO_PKG_VERSION").to_string(),
    };
    check(tx, &latest(), &folder(), &than).map(drop)
}

/// The address that describes the latest release.
fn latest() -> String {
    std::env::var("ASTERISM_UPDATE_URL").unwrap_or_else(|_| format!("https://api.github.com/repos/{REPO}/releases/latest"))
}

/// Downloads the latest release into `dir` when it is newer than `than`: its file then waits for the click. When that
/// fails, what was ready before still is.
fn check(tx: &watch::Sender<State>, latest: &str, dir: &Path, than: &str) -> Result<Option<PathBuf>, String> {
    let Some(suffix) = asset_suffix() else { return Ok(None) };
    let release = release_json(latest)?;
    let tag = release["tag_name"].as_str().unwrap_or_default();
    if !newer(tag, than) {
        return Ok(None);
    }
    let version = tag.trim_start_matches('v').to_string();
    let Some(asset) = release["assets"].as_array().into_iter().flatten().find(|a| a["name"].as_str().is_some_and(|n| n.ends_with(suffix)))
    else {
        return Ok(None); // this release has nothing for this machine
    };
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let file = dir.join(asset["name"].as_str().unwrap_or_default());

    let before = tx.send_replace(State::Downloading { version: version.clone(), done: 0.0 });
    let sha256 = match download(tx, &version, asset, &file) {
        Ok(sum) => sum,
        Err(e) => {
            std::fs::remove_file(&file).ok();
            tx.send_replace(before);
            return Err(e);
        }
    };
    if let State::Ready { file: old, .. } = before
        && old != file
    {
        std::fs::remove_file(old).ok();
    }
    tx.send_replace(State::Ready { version, file: file.clone(), sha256 });
    Ok(Some(file))
}

/// Downloads a release's `asset` to `file`, and gives its SHA-256.
fn download(tx: &watch::Sender<State>, version: &str, asset: &serde_json::Value, file: &Path) -> Result<String, String> {
    let (name, url) = (asset["name"].as_str().unwrap_or_default(), asset["browser_download_url"].as_str().unwrap_or_default());
    let size = asset["size"].as_u64().unwrap_or(0);
    let digest = asset["digest"].as_str().and_then(|d| d.strip_prefix("sha256:")).map(str::to_lowercase);
    let ua = format!("Asterism/{}", env!("CARGO_PKG_VERSION"));
    let mut res = agent().get(url).header("User-Agent", &ua).call().map_err(|e| e.to_string())?;
    let total = res.body().content_length().unwrap_or(size).max(1);
    let mut reader = res.body_mut().as_reader();
    let mut out = File::create(file).map_err(|e| e.to_string())?;
    let (mut buf, mut got) = (vec![0u8; 256 * 1024], 0u64);
    loop {
        let n = reader.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        out.write_all(&buf[..n]).map_err(|e| e.to_string())?;
        got += n as u64;
        tx.send_replace(State::Downloading { version: version.to_string(), done: (got as f32 / total as f32).min(1.0) });
    }
    let sum = sha256_of(file).map_err(|e| e.to_string())?;
    // GitHub publishes each asset's SHA-256: a file that doesn't match is never installed.
    if digest.is_some_and(|d| d != sum) || (size > 0 && got != size) {
        return Err(format!("{name}: the download doesn't match the release"));
    }
    Ok(sum)
}

fn sha256_of(file: &Path) -> std::io::Result<String> {
    let mut hash = Sha256::new();
    std::io::copy(&mut File::open(file)?, &mut hash)?;
    Ok(hash.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

/// Installs the update that waits and starts the new version; the caller quits the app right after. It blocks, a whole
/// download at times: call it off the window's thread.
pub fn install() -> Result<(), String> {
    let at = installed_at().ok_or("not an installed app")?;
    let tx = STATE.get().ok_or("no update is ready")?;
    let _one = CHECKING.blocking_lock();
    let file = intact(tx, &latest(), &folder())?;
    apply(&file, &at).inspect_err(|_| {
        // It would fail the same way again: the next click starts from a fresh download.
        std::fs::remove_file(&file).ok();
    })
}

/// The file that waits for its click, downloaded again when it is gone or is no longer the release's.
fn intact(tx: &watch::Sender<State>, latest: &str, dir: &Path) -> Result<PathBuf, String> {
    let waiting = tx.borrow().clone();
    if let State::Ready { file, sha256, .. } = waiting
        && sha256_of(&file).is_ok_and(|sum| sum == sha256)
    {
        return Ok(file);
    }
    check(tx, latest, dir, env!("CARGO_PKG_VERSION"))?.ok_or_else(|| "the release is no longer there".to_string())
}

/// Runs a command to its end; when it fails, the error is what it printed about it.
fn run(cmd: &str, args: &[&str]) -> Result<(), String> {
    let out = Command::new(cmd).args(args).output().map_err(|e| format!("{cmd}: {e}"))?;
    if out.status.success() {
        return Ok(());
    }
    let why = reason(&String::from_utf8_lossy(&out.stderr));
    Err(if why.is_empty() { format!("{cmd} failed ({})", out.status) } else { why })
}

/// What a command's error output says of its failure, without its warnings: hdiutil says each time that it is deprecated.
fn reason(stderr: &str) -> String {
    stderr.lines().map(str::trim).filter(|l| !l.is_empty() && !l.contains(": WARNING: ")).collect::<Vec<_>>().join("\n")
}

/// Installs `file` over the copy that is `at`, and starts the new version once this app has quit.
fn apply(file: &Path, at: &Path) -> Result<(), String> {
    if cfg!(target_os = "macos") {
        // Copy the new bundle out of the disk image, then a small script waits for this app to quit, swaps the
        // bundles and opens the new one.
        let work = file.with_extension("work");
        std::fs::remove_dir_all(&work).ok();
        let mount = work.join("mnt");
        std::fs::create_dir_all(&mount).map_err(|e| e.to_string())?;
        let m = mount.to_string_lossy().to_string();
        run("hdiutil", &["attach", "-nobrowse", "-readonly", "-mountpoint", &m, &file.to_string_lossy()])?;
        let new = work.join("Asterism.app");
        let copied = run("ditto", &[&format!("{m}/Asterism.app"), &new.to_string_lossy()]);
        // Forced: an image that stays mounted there would make the next click fail.
        run("hdiutil", &["detach", &m, "-force", "-quiet"]).ok();
        copied?;
        let script = format!(
            "while kill -0 {pid} 2>/dev/null; do sleep 0.2; done; rm -rf \"{old}\" && mv \"{new}\" \"{old}\" && open \"{old}\"; rm -rf \"{work}\"",
            pid = std::process::id(),
            old = at.display(),
            new = new.display(),
            work = work.display(),
        );
        Command::new("/bin/sh").args(["-c", &script]).spawn().map_err(|e| e.to_string())?;
    } else {
        // The installer waits a moment, installs over this copy silently, then starts Asterism.
        Command::new(file).arg("/S").spawn().map_err(|e| e.to_string())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn compares_versions() {
        assert!(newer("v0.2.0", "0.1.9"));
        assert!(newer("v0.10.0", "0.9.7"));
        assert!(!newer("v0.1.0", "0.1.0"));
        assert!(!newer("v0.1.0", "0.2.0"));
    }

    #[test]
    fn reads_what_is_new_from_a_release() {
        let body = "## What's new\n\n### New\n- A search over `each` column\n- Notes after an update\n\n### Fixed\n\n### Other\n- One\n\n## Install\n- not a note\n";
        let section = |title: &str, items: &[&str]| Section { title: title.into(), items: items.iter().map(|i| i.to_string()).collect() };
        assert_eq!(
            parse_notes(body),
            [section("New", &["A search over each column", "Notes after an update"]), section("Other", &["One"])]
        );
        assert_eq!(parse_notes("## Install\n- nothing new is said"), []);
    }

    /// A folder of its own for `test`, empty.
    fn scratch(test: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("asterism-{test}-{}", std::process::id()));
        std::fs::remove_dir_all(&dir).ok();
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Serves a release whose installer holds `body`, published with the SHA-256 of `signed`; gives its address.
    fn release(version: &str, body: &'static str, signed: &str) -> String {
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let at = format!("http://{}", server.local_addr().unwrap());
        let sum: String = Sha256::digest(signed).iter().map(|b| format!("{b:02x}")).collect();
        let name = format!("Asterism-{version}{}", asset_suffix().unwrap());
        let asset = serde_json::json!({
            "name": name, "browser_download_url": format!("{at}/file"), "size": body.len(), "digest": format!("sha256:{sum}"),
        });
        let latest = serde_json::json!({ "tag_name": format!("v{version}"), "assets": [asset] }).to_string();
        std::thread::spawn(move || {
            for mut client in server.incoming().flatten() {
                let mut asked = Vec::new();
                while !asked.ends_with(b"\r\n\r\n") {
                    let mut byte = [0];
                    if client.read(&mut byte).unwrap_or(0) == 0 {
                        break;
                    }
                    asked.push(byte[0]);
                }
                let answer = if asked.starts_with(b"GET /file") { body } else { &latest };
                write!(client, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{answer}", answer.len()).ok();
            }
        });
        at
    }

    #[test]
    fn an_update_that_is_gone_or_changed_is_downloaded_again() {
        let (dir, tx) = (scratch("intact"), watch::channel(State::Idle).0);
        let url = release("99.0.0", "the installer", "the installer");
        let file = check(&tx, &url, &dir, "0.1.0").unwrap().expect("a newer release");
        // Nothing answers at this address: a file that is as it should be is not asked again.
        assert_eq!(intact(&tx, "http://127.0.0.1:1", &dir), Ok(file.clone()));

        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(intact(&tx, &url, &dir), Ok(file.clone()));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "the installer");

        std::fs::write(&file, "the instal").unwrap();
        assert_eq!(intact(&tx, &url, &dir), Ok(file.clone()));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "the installer");
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_newer_release_takes_the_place_of_the_one_that_waits() {
        let (dir, tx) = (scratch("newer"), watch::channel(State::Idle).0);
        let old = check(&tx, &release("98.0.0", "old", "old"), &dir, "0.1.0").unwrap().unwrap();
        let waiting = tx.borrow().clone();

        // One that can't be had leaves the first as it was.
        assert!(check(&tx, &release("99.0.0", "new", "not that"), &dir, "98.0.0").is_err());
        assert_eq!(*tx.borrow(), waiting);
        assert!(old.is_file());

        let new = check(&tx, &release("99.0.0", "new", "new"), &dir, "98.0.0").unwrap().unwrap();
        assert!(matches!(&*tx.borrow(), State::Ready { version, file, .. } if version == "99.0.0" && *file == new));
        assert!(new.is_file() && !old.exists());
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_launch_keeps_the_download_of_another_that_runs() {
        let downloads = scratch("left");
        let (running, quit) = (downloads.join("1"), downloads.join("2"));
        let lock = hold(&running).unwrap();
        drop(hold(&quit).unwrap());
        remove_left(&downloads);
        assert!(running.exists() && !quit.exists());
        drop(lock);
        remove_left(&downloads);
        assert!(!running.exists());
        std::fs::remove_dir_all(downloads).ok();
    }

    #[test]
    fn a_command_that_fails_says_why() {
        // Cargo stands for hdiutil: it is on every machine that runs the tests.
        let why = run(env!("CARGO"), &["no-such-command"]).unwrap_err();
        assert!(why.contains("no such command"), "{why}");
        assert_eq!(run(env!("CARGO"), &["--version"]), Ok(()));
        let hdiutil = "hdiutil: WARNING: 'hdiutil attach' is deprecated.\nhdiutil: attach failed - image not recognized\n";
        assert_eq!(reason(hdiutil), "hdiutil: attach failed - image not recognized");
    }
}
