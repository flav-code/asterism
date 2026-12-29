//! Updates: a thread asks GitHub for the latest release now and then; when it is newer, it downloads the installer
//! for this machine in the background and checks its SHA-256 against the one GitHub publishes; on macOS it also unpacks
//! the app from its disk image. The bar then shows a green arrow; a click checks what waits, makes it again if need be,
//! puts it in place and starts the app again. Only an installed app updates (an `.app` bundle on macOS, the install
//! folder on Windows), never one run from a source checkout.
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

/// How a downloaded file becomes an app that is ready to swap in, and how that app is checked at the click. The tests
/// have their own.
struct Tools {
    unpack: fn(&Path) -> Result<(), String>,
    whole: fn(&Path) -> bool,
}

const TOOLS: Tools = Tools { unpack, whole };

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
            remove_left(&downloads(), unmount);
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

/// Removes what the Asterisms that quit left behind: their downloads, the copied bundles. One that was killed while it
/// unpacked an update left its disk image mounted: `unmount` gets it first, or its folder could not be deleted.
fn remove_left(downloads: &Path, unmount: impl Fn(&Path)) {
    let inside = |dir: &Path| std::fs::read_dir(dir).into_iter().flatten().flatten().map(|e| e.path());
    for dir in inside(downloads) {
        let running = File::open(dir.join("lock")).is_ok_and(|lock| lock.try_lock().is_err());
        if !running {
            // Nothing is ever written in a mount folder: one that holds something has an image mounted on it.
            inside(&dir).map(|work| mount_of(&work)).filter(|mount| inside(mount).next().is_some()).for_each(|mount| unmount(&mount));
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
    check(tx, &latest(), &folder(), &than, &TOOLS).map(drop)
}

/// The address that describes the latest release.
fn latest() -> String {
    std::env::var("ASTERISM_UPDATE_URL").unwrap_or_else(|_| format!("https://api.github.com/repos/{REPO}/releases/latest"))
}

/// Downloads the latest release into `dir` when it is newer than `than`, and unpacks it: it then waits for the click.
/// When the download fails, what was ready before still is.
fn check(tx: &watch::Sender<State>, latest: &str, dir: &Path, than: &str, tools: &Tools) -> Result<Option<PathBuf>, String> {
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
    // It is offered all the same: the click tries again, and says why when it fails too.
    if let Err(e) = (tools.unpack)(&file) {
        eprintln!("update {version}: not unpacked yet: {e}");
    }
    if let State::Ready { file: old, .. } = before
        && old != file
    {
        std::fs::remove_dir_all(work_of(&old)).ok();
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
    let file = ready(tx, &latest(), &folder(), &TOOLS)?;
    let State::Ready { version, .. } = tx.borrow().clone() else { return Err("no update is ready".into()) };
    apply(&file, &version, &at).inspect_err(|_| drop(std::fs::remove_file(&file)))
}

/// The update that waits, with its app unpacked. When that app is gone or changed, it is unpacked again from the file.
fn ready(tx: &watch::Sender<State>, latest: &str, dir: &Path, tools: &Tools) -> Result<PathBuf, String> {
    let waiting = tx.borrow().clone();
    if let State::Ready { file, .. } = waiting
        && (tools.whole)(&unpacked(&file))
    {
        return Ok(file);
    }
    let file = intact(tx, latest, dir, tools)?;
    // One that was just downloaded again is unpacked already.
    if !(tools.whole)(&unpacked(&file)) {
        // It would fail the same way again: the next click starts from a fresh download.
        (tools.unpack)(&file).inspect_err(|_| drop(std::fs::remove_file(&file)))?;
    }
    Ok(file)
}

/// The file that waits for its click, downloaded again when it is gone or is no longer the release's.
fn intact(tx: &watch::Sender<State>, latest: &str, dir: &Path, tools: &Tools) -> Result<PathBuf, String> {
    let waiting = tx.borrow().clone();
    if let State::Ready { file, sha256, .. } = waiting
        && sha256_of(&file).is_ok_and(|sum| sum == sha256)
    {
        return Ok(file);
    }
    check(tx, latest, dir, env!("CARGO_PKG_VERSION"), tools)?.ok_or_else(|| "the release is no longer there".to_string())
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

/// Where `file`, a disk image, is unpacked: next to it.
fn work_of(file: &Path) -> PathBuf {
    file.with_extension("work")
}

fn unpacked(file: &Path) -> PathBuf {
    work_of(file).join("Asterism.app")
}

/// Where the disk image is mounted while its app is copied to the folder `work`.
fn mount_of(work: &Path) -> PathBuf {
    work.join("mnt")
}

/// Unmounts the disk image mounted on the folder `mount`. Forced: one that stays there would make the next try fail.
fn unmount(mount: &Path) {
    run("hdiutil", &["detach", &mount.to_string_lossy(), "-force", "-quiet"]).ok();
}

/// Copies the new app out of the disk image `file`. Windows has nothing to unpack: its installer does it all.
fn unpack(file: &Path) -> Result<(), String> {
    if !cfg!(target_os = "macos") {
        return Ok(());
    }
    let work = work_of(file);
    std::fs::remove_dir_all(&work).ok();
    let mount = mount_of(&work);
    std::fs::create_dir_all(&mount).map_err(|e| e.to_string())?;
    let m = mount.to_string_lossy().to_string();
    run("hdiutil", &["attach", "-nobrowse", "-readonly", "-mountpoint", &m, &file.to_string_lossy()])?;
    let copied = run("ditto", &[&format!("{m}/Asterism.app"), &unpacked(file).to_string_lossy()]);
    unmount(&mount);
    copied
}

/// Whether nothing of an unpacked app is missing or changed: its signature covers each of its files.
fn whole(app: &Path) -> bool {
    cfg!(target_os = "macos") && run("codesign", &["--verify", "--deep", "--strict", &app.to_string_lossy()]).is_ok()
}

/// Waits for this app to quit, swaps the bundles and opens the new one. The old bundle goes only once the new one has
/// opened; when something fails before that, it is put back and opened. `-n`: macOS can still count the app that just
/// quit as running, and another Asterism may be: a plain `open` would only bring that one to the front.
/// An old bundle that an earlier update could not delete (another account of the Mac installed it) keeps its name:
/// this one is then moved aside as `.old.1.app`, or the next number that is free.
/// The step that failed leaves the version and what it printed in the file `failed`, for the app that opens again.
const SWAP: &str = r#"
pid=$1 old=$2 new=$3 work=$4 version=$5 failed=$6 base="${2%.app}.old" n=0
try() { why=$("$@" 2>&1) || { why=${why:-"$1 failed ($?)"}; return 1; }; }
while kill -0 "$pid" 2>/dev/null; do sleep 0.02; done
rm -rf "$base.app" "$base".[0-9].app
aside=$base.app
while [ -e "$aside" ]; do n=$((n + 1)); aside=$base.$n.app; done
if try mv "$old" "$aside"; then
    try mv "$new" "$old" && try open -n "$old" && { rm -rf "$aside" "$work"; exit; }
    rm -rf "$old"
    mv "$aside" "$old"
fi
printf '%s\n' "$version" "$why" > "$failed"
open -n "$old"
rm -rf "$work"
"#;

/// The command that swaps the app unpacked from `file` with the bundle `at`, once the process `pid` has quit. When it
/// can't, it says so in the file `failed`.
fn swap(pid: u32, file: &Path, version: &str, at: &Path, failed: &Path) -> Command {
    let mut sh = Command::new("/bin/sh");
    sh.args(["-c", SWAP, "swap", &pid.to_string()]).args([at, &unpacked(file), &work_of(file)]).arg(version).arg(failed);
    sh
}

/// An update that could not be put in place once the app had quit.
#[derive(Debug, PartialEq)]
pub struct Failed {
    pub version: String,
    pub why: String,
}

/// Where `SWAP` says why it failed: out of `downloads`, which is cleaned after a launch.
fn failed_file() -> PathBuf {
    crate::settings::data_dir().join("update-failed")
}

/// Why the update before this launch failed, if it did. Only an installed app asks: another has nothing to update.
pub fn failed_before() -> Option<Failed> {
    installed_at()?;
    take_failed(&failed_file(), env!("CARGO_PKG_VERSION"))
}

/// Reads `file` and deletes it. When several Asterisms start at once, only the one that deletes it gets what it says.
/// It says nothing to a version (`running`) that is the one it tried to install, or a newer one.
fn take_failed(file: &Path, running: &str) -> Option<Failed> {
    let text = std::fs::read(file);
    std::fs::remove_file(file).ok()?;
    let text = String::from_utf8_lossy(&text.ok()?).into_owned();
    let (version, why) = text.split_once('\n')?;
    newer(version, running).then(|| Failed { version: version.to_string(), why: why.trim().to_string() })
}

/// Puts the update `file` in place of the copy that is `at`, and starts the new version once this app has quit.
fn apply(file: &Path, version: &str, at: &Path) -> Result<(), String> {
    let mut start = if cfg!(target_os = "macos") {
        swap(std::process::id(), file, version, at, &failed_file())
    } else {
        // The installer waits for this app to quit, installs over this copy silently, then starts Asterism.
        let mut setup = Command::new(file);
        setup.arg("/S");
        setup
    };
    start.spawn().map(drop).map_err(|e| e.to_string())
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

    /// Stands for macOS's tools: the app is a file with the text of its disk image, whole while it says "the installer".
    const FAKE: Tools = Tools {
        unpack: |file| {
            std::fs::create_dir_all(work_of(file)).map_err(|e| e.to_string())?;
            std::fs::copy(file, unpacked(file)).map(drop).map_err(|e| e.to_string())
        },
        whole: |app| std::fs::read_to_string(app).is_ok_and(|text| text == "the installer"),
    };

    #[test]
    fn an_app_that_is_unpacked_is_used_without_its_disk_image() {
        let (dir, tx) = (scratch("unpacked"), watch::channel(State::Idle).0);
        let file = check(&tx, &release("99.0.0", "the installer", "the installer"), &dir, "0.1.0", &FAKE).unwrap().unwrap();
        assert!((FAKE.whole)(&unpacked(&file)), "unpacked before the click");
        std::fs::remove_file(&file).unwrap();
        // Nothing answers at this address, and there is nothing to unpack from.
        assert_eq!(ready(&tx, "http://127.0.0.1:1", &dir, &FAKE), Ok(file));
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn an_app_that_is_gone_or_changed_is_unpacked_again() {
        let (dir, tx) = (scratch("again"), watch::channel(State::Idle).0);
        let url = release("99.0.0", "the installer", "the installer");
        let file = check(&tx, &url, &dir, "0.1.0", &FAKE).unwrap().unwrap();

        std::fs::remove_dir_all(work_of(&file)).unwrap();
        assert_eq!(ready(&tx, "http://127.0.0.1:1", &dir, &FAKE), Ok(file.clone()));
        assert!((FAKE.whole)(&unpacked(&file)));

        std::fs::write(unpacked(&file), "the instal").unwrap();
        assert_eq!(ready(&tx, "http://127.0.0.1:1", &dir, &FAKE), Ok(file.clone()));
        assert!((FAKE.whole)(&unpacked(&file)));

        // The disk image is gone too: it is downloaded again.
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(ready(&tx, &url, &dir, &FAKE), Ok(file.clone()));
        assert!((FAKE.whole)(&unpacked(&file)));
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn an_update_that_can_not_be_unpacked_is_offered_and_the_click_says_why() {
        let (dir, tx) = (scratch("broken"), watch::channel(State::Idle).0);
        let broken = Tools { unpack: |_| Err("no room left".into()), ..FAKE };
        let file = check(&tx, &release("99.0.0", "the installer", "the installer"), &dir, "0.1.0", &broken).unwrap().unwrap();
        assert!(matches!(&*tx.borrow(), State::Ready { .. }));
        assert_eq!(ready(&tx, "http://127.0.0.1:1", &dir, &broken), Err("no room left".into()));
        assert!(!file.exists(), "the next click downloads it again");
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn an_update_that_is_gone_or_changed_is_downloaded_again() {
        let (dir, tx) = (scratch("intact"), watch::channel(State::Idle).0);
        let url = release("99.0.0", "the installer", "the installer");
        let file = check(&tx, &url, &dir, "0.1.0", &FAKE).unwrap().expect("a newer release");
        // Nothing answers at this address: a file that is as it should be is not asked again.
        assert_eq!(intact(&tx, "http://127.0.0.1:1", &dir, &FAKE), Ok(file.clone()));

        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(intact(&tx, &url, &dir, &FAKE), Ok(file.clone()));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "the installer");

        std::fs::write(&file, "the instal").unwrap();
        assert_eq!(intact(&tx, &url, &dir, &FAKE), Ok(file.clone()));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "the installer");
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_newer_release_takes_the_place_of_the_one_that_waits() {
        let (dir, tx) = (scratch("newer"), watch::channel(State::Idle).0);
        let old = check(&tx, &release("98.0.0", "old", "old"), &dir, "0.1.0", &FAKE).unwrap().unwrap();
        let waiting = tx.borrow().clone();

        // One that can't be had leaves the first as it was.
        assert!(check(&tx, &release("99.0.0", "new", "not that"), &dir, "98.0.0", &FAKE).is_err());
        assert_eq!(*tx.borrow(), waiting);
        assert!(old.is_file() && unpacked(&old).is_file());

        let new = check(&tx, &release("99.0.0", "new", "new"), &dir, "98.0.0", &FAKE).unwrap().unwrap();
        assert!(matches!(&*tx.borrow(), State::Ready { version, file, .. } if version == "99.0.0" && *file == new));
        assert!(new.is_file() && unpacked(&new).is_file());
        assert!(!old.exists() && !work_of(&old).exists());
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_launch_keeps_the_download_of_another_that_runs() {
        let downloads = scratch("left");
        let (running, quit) = (downloads.join("1"), downloads.join("2"));
        let lock = hold(&running).unwrap();
        // A command that another test starts shares the lock for an instant, until it runs: a lock let go can look held.
        let removed = |dir: &Path| {
            (0..100).any(|_| {
                remove_left(&downloads, |_| ());
                std::thread::sleep(Duration::from_millis(10));
                !dir.exists()
            })
        };
        drop(hold(&quit).unwrap());
        assert!(removed(&quit) && running.exists());
        drop(lock);
        assert!(removed(&running));
        std::fs::remove_dir_all(downloads).ok();
    }

    #[test]
    fn a_launch_unmounts_only_what_a_killed_one_left_mounted() {
        let downloads = scratch("mounted");
        // Two updates each: the image of the first is still mounted, the one of the second is not.
        let update = |pid: &str| {
            let mounts = ["Asterism-1.work", "Asterism-2.work"].map(|work| mount_of(&downloads.join(pid).join(work)));
            mounts.iter().for_each(|mount| std::fs::create_dir_all(mount).unwrap());
            std::fs::write(mounts[0].join("Asterism.app"), "in the image").unwrap();
            mounts[0].clone()
        };
        let (running, killed) = (update("1"), update("2"));
        let _lock = hold(&downloads.join("1")).unwrap();
        let asked = std::cell::RefCell::new(Vec::new());
        remove_left(&downloads, |mount| {
            assert!(mount.join("Asterism.app").exists(), "before anything there is deleted");
            asked.borrow_mut().push(mount.to_path_buf());
        });
        assert_eq!(asked.into_inner(), [killed]);
        assert!(!downloads.join("2").exists());
        assert!(running.join("Asterism.app").exists());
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

    #[test]
    fn a_failed_update_is_said_once_and_not_to_a_version_that_has_it() {
        let dir = scratch("said");
        let file = dir.join("update-failed");
        assert_eq!(take_failed(&file, "0.1.25"), None, "there is none");
        let said = |text: &[u8]| {
            std::fs::write(&file, text).unwrap();
            let said = take_failed(&file, "0.1.25");
            assert!(!file.exists() && take_failed(&file, "0.1.25").is_none(), "only once");
            said
        };
        let failed = |why: &str| Some(Failed { version: "0.1.26".into(), why: why.into() });
        assert_eq!(said(b"0.1.26\nmv: no\nroom left\n"), failed("mv: no\nroom left"));
        assert_eq!(said(b"0.1.26\nmv: caf\xe9\n"), failed("mv: caf\u{fffd}"));
        for nothing in [&b"0.1.25\nmv: no\n"[..], b"0.1.9\nmv: no\n", b"", b"\n", b"\xff\xfe", b"0.1.26"] {
            assert_eq!(said(nothing), None);
        }
        // One that can't be read.
        std::fs::create_dir(&file).unwrap();
        assert_eq!(take_failed(&file, "0.1.25"), None);
        std::fs::remove_dir_all(dir).ok();
    }

    /// Runs the swap of "old" for "new", with `open` replaced by the shell `script`, after `prepare`. Gives what the
    /// place of the bundle holds then, the texts of the bundles that were opened, and the names of all that is there;
    /// then what the app that opens again is told, by a version before this one.
    #[cfg(target_os = "macos")]
    fn swapped(test: &str, script: &str, prepare: impl Fn(&Path, &Path)) -> ((String, String, Vec<String>), Option<Failed>) {
        use std::os::unix::fs::PermissionsExt;
        let dir = scratch(test);
        // Quoted as it must be: a space, a quote and a dollar in the path.
        let (apps, file, bin) = (dir.join("My \"$apps"), dir.join("Asterism.dmg"), dir.join("bin"));
        let at = apps.join("Asterism.app");
        for (bundle, text) in [(&at, "old"), (&unpacked(&file), "new")] {
            std::fs::create_dir_all(bundle).unwrap();
            std::fs::write(bundle.join("text"), text).unwrap();
        }
        std::fs::create_dir_all(&bin).unwrap();
        let log = dir.join("opened");
        let open = bin.join("open");
        std::fs::write(
            &open,
            format!(
                r#"#!/bin/sh
cat "$2/text" >> '{}'
{script}
"#,
                log.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o755)).unwrap();
        prepare(&apps, &file);

        let mut quit = Command::new("true").spawn().unwrap();
        quit.wait().unwrap();
        let failed = dir.join("update failed"); // a space, as in "Application Support"
        swap(quit.id(), &file, "0.1.26", &at, &failed).env("PATH", format!("{}:/usr/bin:/bin", bin.display())).status().unwrap();
        run("chmod", &["-R", "u+w", &apps.to_string_lossy()]).unwrap();
        let mut left: Vec<_> = std::fs::read_dir(&apps).unwrap().flatten().map(|e| e.file_name().into_string().unwrap()).collect();
        left.sort();
        assert!(!work_of(&file).exists());
        let texts = (std::fs::read_to_string(at.join("text")).unwrap(), std::fs::read_to_string(log).unwrap(), left);
        let told = take_failed(&failed, "0.1.25");
        std::fs::remove_dir_all(dir).ok();
        (texts, told)
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_swap_never_leaves_without_the_app() {
        use std::os::unix::fs::PermissionsExt;
        // Nothing else stays there.
        let texts = |place: &str, opened: &str| (place.to_string(), opened.to_string(), vec!["Asterism.app".to_string()]);
        // The old one is still there when the new one opens.
        let there = r#"test "$(cat "${2%.app}.old.app/text")" = old"#;
        assert_eq!(swapped("swap", there, |_, _| ()), (texts("new", "new"), None));
        // Left by a swap that was cut short: the old one must not be moved into it.
        let left = |apps: &Path, _: &Path| std::fs::create_dir_all(apps.join("Asterism.old.app/Contents")).unwrap();
        assert_eq!(swapped("swap-left", there, left), (texts("new", "new"), None));

        let locked = |apps: &Path, _: &Path| std::fs::set_permissions(apps, std::fs::Permissions::from_mode(0o555)).unwrap();
        let gone = |_: &Path, file: &Path| std::fs::remove_dir_all(unpacked(file)).unwrap();
        let nothing = |_: &Path, _: &Path| ();
        // The old one is back, and says what the step that failed printed; here, the new one that does not open.
        let refused = r#"grep -q old "$2/text" || { echo "it is damaged" >&2; exit 1; }"#;
        for (found, opened, why) in [
            (swapped("swap-locked", "", locked), "old", "Permission denied"),
            (swapped("swap-gone", "", gone), "old", "No such file or directory"),
            (swapped("swap-refused", refused, nothing), "newold", "it is damaged"),
            (swapped("swap-silent", r#"grep -q old "$2/text""#, nothing), "newold", "open failed (1)"),
        ] {
            let (left, told) = (found.0, found.1.unwrap());
            assert_eq!(left, texts("old", opened));
            assert!(told.version == "0.1.26" && told.why.contains(why), "{told:?}");
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn an_old_app_that_can_not_be_deleted_does_not_stop_a_swap() {
        use std::os::unix::fs::PermissionsExt;
        // Left by earlier updates: two that can't be deleted, one that can.
        let left = |apps: &Path, _: &Path| {
            for (name, mode) in [("Asterism.old.app", 0o555), ("Asterism.old.1.app", 0o555), ("Asterism.old.3.app", 0o755)] {
                let folder = apps.join(name).join("Contents");
                std::fs::create_dir_all(&folder).unwrap();
                std::fs::write(folder.join("file"), "").unwrap();
                std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(mode)).unwrap();
            }
        };
        let texts = |place: &str, opened: &str| {
            let names = ["Asterism.app", "Asterism.old.1.app", "Asterism.old.app"].map(String::from);
            (place.to_string(), opened.to_string(), names.to_vec())
        };
        // The old one is still there when the new one opens, and goes after.
        let there = r#"test "$(cat "${2%.app}.old.2.app/text")" = old"#;
        assert_eq!(swapped("swap-stuck", there, left), (texts("new", "new"), None));
        // The new one does not open: the old one is put back.
        assert_eq!(swapped("swap-stuck-refused", r#"grep -q old "$2/text""#, left).0, texts("old", "newold"));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_signed_app_that_changed_is_not_whole() {
        let app = scratch("whole").join("Asterism.app");
        let icon = app.join("Contents/Resources/icon.icns");
        std::fs::create_dir_all(icon.parent().unwrap()).unwrap();
        std::fs::create_dir_all(app.join("Contents/MacOS")).unwrap();
        std::fs::copy("/usr/bin/true", app.join("Contents/MacOS/asterism")).unwrap();
        std::fs::write(&icon, "an icon").unwrap();
        let plist = r#"<plist version="1.0"><dict><key>CFBundleExecutable</key><string>asterism</string></dict></plist>"#;
        std::fs::write(app.join("Contents/Info.plist"), plist).unwrap();
        run("codesign", &["--force", "--deep", "--sign", "-", &app.to_string_lossy()]).unwrap();
        assert!(whole(&app));
        std::fs::write(&icon, "an ico").unwrap();
        assert!(!whole(&app));
        std::fs::remove_file(&icon).unwrap();
        assert!(!whole(&app));
        std::fs::remove_dir_all(app.parent().unwrap()).unwrap();
        assert!(!whole(&app));
    }
}
