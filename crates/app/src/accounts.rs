//! The accounts of `cswap` and how much of their limits is used, for the Usage tab: what `cswap list --json` says, asked
//! every five minutes on a thread of its own. It is the only command run, and it only reads: nothing here switches,
//! adds, refreshes or removes an account, nor reads a credential.
use asterism_core::accounts::{self, Account};
use std::ffi::OsStr;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

const EVERY: Duration = Duration::from_secs(300);
/// `cswap` gives each of its requests 10 s at most: past this, it hangs.
const TIMEOUT: Duration = Duration::from_secs(120);

/// What was last read.
#[derive(Clone, Default)]
pub struct Listed {
    pub accounts: Vec<Account>,
    /// When they were read, in ms; 0 when they never were.
    pub at: u64,
    /// The latest read failed: the accounts are those of the one before.
    pub failed: bool,
}

static CURRENT: Mutex<Option<Arc<Listed>>> = Mutex::new(None);

/// What to show; none without `cswap`, or with no account in it.
pub fn current() -> Option<Arc<Listed>> {
    CURRENT.lock().expect("no thread panics while holding it").clone()
}

fn set(listed: Option<Listed>) {
    *CURRENT.lock().expect("no thread panics while holding it") = listed.map(Arc::new);
}

/// Starts the thread that asks `cswap`. ASTERISM_NO_ACCOUNTS turns it off. Snapshot builds never run the real one: they
/// show made-up accounts in demo mode, or run the program MDB_CSWAP names.
pub fn start() {
    if std::env::var("ASTERISM_NO_ACCOUNTS").is_ok() {
        return;
    }
    #[cfg(feature = "snapshot")]
    if crate::demo::on() {
        return set(Some(Listed { accounts: crate::demo::accounts(), at: crate::ui::now_ms(), failed: false }));
    }
    #[allow(deprecated)]
    let home = std::env::home_dir().unwrap_or_default();
    let find = move || {
        if cfg!(feature = "snapshot") {
            std::env::var_os("MDB_CSWAP").map(PathBuf::from)
        } else {
            installed(&std::env::var_os("PATH").unwrap_or_default(), &home)
        }
    };
    std::thread::Builder::new()
        .name("accounts".into())
        .spawn(move || {
            loop {
                let read = find().map(|cswap| ask(&cswap, TIMEOUT).and_then(|printed| accounts::read(&printed)));
                set(read.and_then(|read| after(current().as_deref(), read, crate::ui::now_ms())));
                std::thread::sleep(EVERY);
            }
        })
        .ok();
}

/// `cswap`, in `PATH` or where its installers put it: an app opened from the Finder does not get the shell's `PATH`.
fn installed(path: &OsStr, home: &Path) -> Option<PathBuf> {
    let usual = [home.join(".local/bin"), "/opt/homebrew/bin".into(), "/usr/local/bin".into()];
    std::env::split_paths(path)
        .chain(usual)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(format!("cswap{}", std::env::consts::EXE_SUFFIX)))
        .find(|file| file.is_file())
}

/// What `cswap list --json` prints. It is stopped when it takes longer than `timeout`.
fn ask(cswap: &Path, timeout: Duration) -> Result<Vec<u8>, String> {
    let mut c = Command::new(cswap);
    c.args(["list", "--json"]).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        c.creation_flags(0x0800_0000); // CREATE_NO_WINDOW: no console flashing up for each read
    }
    let mut child = c.spawn().map_err(|e| e.to_string())?;
    let mut stdout = child.stdout.take().expect("piped");
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut printed = Vec::new();
        tx.send(stdout.read_to_end(&mut printed).map(|_| printed)).ok();
    });
    let printed = rx.recv_timeout(timeout);
    if printed.is_err() {
        child.kill().ok();
    }
    child.wait().ok();
    printed.map_err(|_| "no answer in time".to_string())?.map_err(|e| e.to_string())
}

/// What to show after a read at `at`: a failed one leaves the last accounts, with their time.
fn after(last: Option<&Listed>, read: Result<Vec<Account>, String>, at: u64) -> Option<Listed> {
    match read {
        Ok(accounts) => (!accounts.is_empty()).then_some(Listed { accounts, at, failed: false }),
        Err(e) => {
            eprintln!("cswap: {e}");
            Some(Listed { failed: true, ..last.cloned().unwrap_or_default() })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::after;
    use asterism_core::accounts::read;

    #[test]
    fn a_failed_read_keeps_the_last_accounts_and_their_time() {
        let one = || read(br#"{"accounts":[{"number":1,"email":"ada@example.com"}]}"#);
        let first = after(None, one(), 1000).unwrap();
        assert_eq!((first.accounts.len(), first.at, first.failed), (1, 1000, false));
        let failed = after(Some(&first), Err("no".into()), 2000).unwrap();
        assert_eq!((failed.accounts.len(), failed.at, failed.failed), (1, 1000, true));
        let again = after(Some(&failed), one(), 3000).unwrap();
        assert_eq!((again.at, again.failed), (3000, false));
        // Its accounts were all removed: nothing to show. It never answered: only that it failed.
        assert!(after(Some(&again), Ok(Vec::new()), 4000).is_none());
        let never = after(None, Err("no".into()), 5000).unwrap();
        assert_eq!((never.accounts.len(), never.at, never.failed), (0, 0, true));
    }

    #[test]
    fn cswap_is_found_without_the_shells_path() {
        let home = std::env::temp_dir().join(format!("asterism-home-{}", std::process::id()));
        let program = |dir: &str| {
            let dir = home.join(dir);
            std::fs::create_dir_all(&dir).unwrap();
            let file = dir.join(format!("cswap{}", std::env::consts::EXE_SUFFIX));
            std::fs::write(&file, "").unwrap();
            (dir, file)
        };
        let (_, usual) = program(".local/bin");
        let (dir, in_path) = program("tools");
        let found = [super::installed("".as_ref(), &home), super::installed(dir.as_os_str(), &home)];
        std::fs::remove_dir_all(&home).ok();
        assert_eq!(found, [Some(usual), Some(in_path)]);
    }

    #[cfg(unix)]
    #[test]
    fn a_cswap_that_hangs_is_stopped() {
        use std::os::unix::fs::PermissionsExt;
        use std::time::{Duration, Instant};
        let file = std::env::temp_dir().join(format!("asterism-cswap-{}", std::process::id()));
        let script = |body: &str| {
            std::fs::write(&file, format!("#!/bin/sh\n{body}\n")).unwrap();
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        script("echo \"$@\"");
        let answered = super::ask(&file, Duration::from_secs(10));
        script("exec sleep 30");
        let started = Instant::now();
        let hung = super::ask(&file, Duration::from_millis(200));
        std::fs::remove_file(&file).ok();
        assert_eq!(answered.unwrap(), b"list --json\n");
        assert!(hung.is_err() && started.elapsed() < Duration::from_secs(10));
    }
}
