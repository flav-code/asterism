//! The prices tokens are valued with: LiteLLM's public list, fetched at most once a day, over the built-in ones. What
//! was read of it is kept in `prices.json` next to the settings, for the launches without a network.
use asterism_core::usage::{self, Prices};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const LIST: &str = "https://raw.githubusercontent.com/BerriAI/litellm/main/model_prices_and_context_window.json";
/// The list is 6.5 MB at the end of 2026.
const LIST_MAX: u64 = 64 << 20;
const AFTER_FAILURE: Duration = Duration::from_secs(3600);
/// How often it looks whether the day changed.
const DAY_CHECK: Duration = Duration::from_secs(600);

static CURRENT: LazyLock<Mutex<Arc<Prices>>> =
    LazyLock::new(|| Mutex::new(Arc::new(file().and_then(|f| read(&f)).map_or_else(Prices::default, Prices::with_built_in))));

/// The prices in use: those of the file at first, then those fetched.
pub fn current() -> Arc<Prices> {
    CURRENT.lock().expect("no thread panics while holding it").clone()
}

/// Where the list's rows are kept. None in a snapshot build that was not given its own folder (MDB_DATA_DIR): the file
/// there is the real one.
pub fn file() -> Option<PathBuf> {
    (!cfg!(feature = "snapshot") || std::env::var_os("MDB_DATA_DIR").is_some()).then(|| crate::settings::data_dir().join("prices.json"))
}

/// The rows kept in `file`; none when it can't be read.
fn read(file: &Path) -> Option<Prices> {
    serde_json::from_slice(&std::fs::read(file).ok()?).ok()
}

/// Starts the thread that fetches the list, now if it was not fetched today, then when the day changes.
/// ASTERISM_NO_PRICES turns it off. ASTERISM_PRICES_URL (a test list) is asked instead when set, at each launch;
/// snapshot builds ask nothing else.
pub fn start() {
    let test = std::env::var("ASTERISM_PRICES_URL").ok();
    if std::env::var("ASTERISM_NO_PRICES").is_ok() || (cfg!(feature = "snapshot") && test.is_none()) {
        return;
    }
    let mut fetched = file().filter(|_| test.is_none()).and_then(|f| read(&f)).map(|p| p.date);
    let url = test.unwrap_or_else(|| LIST.into());
    std::thread::Builder::new()
        .name("prices".into())
        .spawn(move || {
            loop {
                let today = usage::day_key(SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64));
                let mut wait = DAY_CHECK;
                if fetched.as_ref() != Some(&today) {
                    match fetch(&url, &today) {
                        Ok(rows) => {
                            keep(rows);
                            fetched = Some(today);
                        }
                        Err(e) => {
                            eprintln!("prices: {e}");
                            wait = AFTER_FAILURE;
                        }
                    }
                }
                std::thread::sleep(wait);
            }
        })
        .ok();
}

/// The list's rows, as `Prices` of `today`.
fn fetch(url: &str, today: &str) -> Result<Prices, String> {
    let list = crate::update::agent()
        .get(url)
        .header("User-Agent", &format!("Asterism/{}", env!("CARGO_PKG_VERSION")))
        .call()
        .map_err(|e| e.to_string())?
        .body_mut()
        .with_config()
        .limit(LIST_MAX)
        .read_json()
        .map_err(|e| e.to_string())?;
    Prices::from_list(&list, today).ok_or_else(|| "the list has no usable price".into())
}

/// Keeps the rows for the next launches, and uses them from now on, here and on the other machines.
fn keep(rows: Prices) {
    if let Some(file) = file() {
        // Not written, it is only fetched again at the next launch.
        std::fs::create_dir_all(file.parent().expect("in the settings' folder")).ok();
        std::fs::write(&file, serde_json::to_vec(&rows).expect("prices always serialize")).ok();
    }
    *CURRENT.lock().expect("no thread panics while holding it") = Arc::new(rows.with_built_in());
    crate::machines::send_prices();
}

#[cfg(test)]
mod tests {
    use super::fetch;
    use std::io::{BufRead, BufReader, Write};

    #[test]
    fn a_list_over_ureqs_own_limit_is_fetched() {
        let row = r#"{"litellm_provider":"anthropic","input_cost_per_token":2e-6,"output_cost_per_token":7e-6,"cache_read_input_token_cost":2e-7}"#;
        let list = format!(r#"{{"claude-next-9":{row},"padding":"{}"}}"#, "x".repeat(11 << 20));
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/list.json", server.local_addr().unwrap());
        let asked = std::thread::spawn(move || {
            let mut asked = Vec::new();
            for body in [list.as_str(), r#"{"gpt-9":{}}"#] {
                let (mut c, _) = server.accept().unwrap();
                let lines = BufReader::new(c.try_clone().unwrap()).lines().map(Result::unwrap);
                asked.push(lines.take_while(|l| !l.is_empty()).collect::<Vec<_>>().join("\n").to_lowercase());
                write!(c, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
            }
            asked
        });
        let p = fetch(&url, "2026-12-22").unwrap();
        assert_eq!((p.date.as_str(), p.get("claude-next-9").map(|p| p.rates.output)), ("2026-12-22", Some(7.0)));
        assert!(fetch(&url, "2026-12-23").is_err(), "no usable row");
        let asked = asked.join().unwrap();
        assert!(asked[0].contains(&format!("user-agent: asterism/{}", env!("CARGO_PKG_VERSION"))), "{}", asked[0]);
        assert!(fetch(&url, "2026-12-23").is_err(), "nobody answers");
    }
}
