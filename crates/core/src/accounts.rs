//! The accounts `cswap` (claude-swap) switches between, and how much of their limits is used: what its
//! `list --json` prints. Unknown fields are ignored and missing ones are fine; a figure that is not there stays unknown.
use chrono::DateTime;
use serde_json::Value;

#[derive(Clone, Debug, PartialEq)]
pub struct Account {
    /// Its number in `cswap`.
    pub number: u64,
    /// Its name as `cswap` prints it: "work (ada@example.com)", or the email alone.
    pub name: String,
    /// The one in use.
    pub active: bool,
    pub status: Status,
    pub five_hours: Window,
    pub seven_days: Window,
    /// When the windows were read, in ms, if they are the last known ones and could not be read again.
    pub stale_since: Option<u64>,
}

/// Whether an account's usage could be read, and why not.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Status {
    Ok,
    /// It must be signed in again.
    SignedOut,
    /// An API key: it has no 5-hour nor 7-day limit.
    ApiKey,
    /// The read failed, for now or for a reason this version does not know.
    Unavailable,
}

/// One of an account's limits.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Window {
    /// The share used, in percent.
    pub pct: Option<f64>,
    /// When it starts again from 0, in ms.
    pub resets_at: Option<u64>,
}

impl Window {
    /// The share used at `now` (in ms): unknown once the window was reset, as the figure is the one before.
    pub fn used(&self, now: u64) -> Option<f64> {
        self.pct.filter(|_| self.resets_at.is_none_or(|t| t > now))
    }

    fn read(v: &Value) -> Window {
        Window { pct: v["pct"].as_f64(), resets_at: time(&v["resetsAt"]) }
    }
}

fn time(v: &Value) -> Option<u64> {
    DateTime::parse_from_rfc3339(v.as_str()?).ok()?.timestamp_millis().try_into().ok()
}

/// The accounts in what `cswap list --json` printed, or why there are none to read there.
pub fn read(printed: &[u8]) -> Result<Vec<Account>, String> {
    let v: Value = serde_json::from_slice(printed).map_err(|e| format!("not JSON: {e}"))?;
    let Some(rows) = v["accounts"].as_array() else {
        return Err(v["error"]["message"].as_str().unwrap_or("no list of accounts").into());
    };
    let email = |row: &Value| row["email"].as_str().unwrap_or_default().to_string();
    Ok(rows
        .iter()
        .filter_map(|row| {
            let mut name = match row["alias"].as_str().filter(|a| !a.is_empty()) {
                Some(alias) => format!("{alias} ({})", email(row)),
                None => email(row),
            };
            // Like `cswap`: two accounts of one email are told apart by their organization.
            if !email(row).is_empty() && rows.iter().filter(|other| email(other) == email(row)).count() > 1 {
                let organization = row["organizationName"].as_str().filter(|o| !o.is_empty()).unwrap_or("personal");
                name = format!("{name} [{organization}]");
            }
            let status = match row["usageStatus"].as_str() {
                Some("ok") => Status::Ok,
                Some("relogin_required" | "no_credentials") => Status::SignedOut,
                Some("api_key") => Status::ApiKey,
                _ => Status::Unavailable,
            };
            let (usage, stale_since) =
                if row["usage"].is_object() { (&row["usage"], None) } else { (&row["lastGoodUsage"], time(&row["lastGoodFetchedAt"])) };
            Some(Account {
                number: row["number"].as_u64()?,
                name,
                active: row["active"].as_bool().unwrap_or(false),
                status,
                five_hours: Window::read(&usage["fiveHour"]),
                seven_days: Window::read(&usage["sevenDay"]),
                stale_since,
            })
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 2026-12-28 12:00 UTC, when the recorded list was read.
    const NOW: u64 = 1_798_459_200_000;

    /// Made by `cswap` 1.7.0's own code (`json_output.account_row`), for accounts that do not exist.
    fn recorded() -> Vec<Account> {
        read(include_bytes!("../tests/fixtures/accounts.json")).unwrap()
    }

    #[test]
    fn each_account_has_its_name_and_its_figures() {
        let all = recorded();
        let names: Vec<_> = all.iter().map(|a| (a.number, a.name.as_str(), a.active)).collect();
        assert_eq!(
            names,
            [
                (1, "ada@example.com [personal]", false),
                (2, "work (ada@example.com) [Example Labs]", true),
                (3, "grace@example.com", false),
                (4, "api-key-4@token.local", false),
                (5, "linus@example.com", false),
                (6, "mary@example.com", false),
            ]
        );
        let used = |a: &Account| (a.five_hours.used(NOW), a.seven_days.used(NOW));
        assert_eq!((all[1].status, used(&all[1])), (Status::Ok, (Some(87.5), Some(31.0))));
        assert_eq!(all[1].five_hours.resets_at, Some(1_798_478_400_482));
        // A window nobody used yet is at 0%; one given without a figure is not.
        assert_eq!((all[5].status, used(&all[5])), (Status::Ok, (Some(0.0), None)));
    }

    #[test]
    fn an_account_without_usage_says_why_and_never_shows_0() {
        let all = recorded();
        assert_eq!([all[2].status, all[3].status], [Status::SignedOut, Status::ApiKey]);
        assert_eq!([all[2].five_hours, all[2].seven_days], [Window::default(); 2]);
        // The last read failed: the last known figures stay, with their time, but for the window reset since.
        let a = &all[4];
        assert_eq!((a.status, a.stale_since), (Status::Unavailable, Some(NOW - 3 * 3_600_000)));
        assert_eq!((a.five_hours.used(NOW), a.seven_days.used(NOW)), (None, Some(22.0)));
    }

    #[test]
    fn unknown_and_missing_fields_are_fine() {
        let all = read(
            br#"{"new":1,"accounts":[{"number":7,"new":{"a":[]},"usageStatus":"new"},{"number":8,"usageStatus":"ok","usage":{"new":{}}}]}"#,
        );
        let all = all.unwrap();
        assert_eq!((all[0].number, all[0].status, all[1].status), (7, Status::Unavailable, Status::Ok));
        assert!(all.iter().all(|a| a.name.is_empty() && a.five_hours == Window::default() && !a.active));
        assert_eq!(read(br#"{"schemaVersion":1,"accounts":[]}"#), Ok(Vec::new()));
    }

    #[test]
    fn what_can_not_be_read_is_an_error() {
        let failed = br#"{"schemaVersion":1,"error":{"type":"ConfigError","message":"the list is damaged"}}"#;
        assert_eq!(read(failed), Err("the list is damaged".into()));
        for printed in ["", "Accounts:\n  1: ada@example.com", "[]", "{}", r#"{"accounts":3}"#] {
            assert!(read(printed.as_bytes()).is_err(), "{printed}");
        }
    }
}
