//! The accounts `cswap` (claude-swap) switches between, and how much of their limits is used: what its
//! `list --json` prints. Unknown fields are ignored and missing ones are fine; a figure that is not there stays unknown.
use chrono::DateTime;
use serde_json::Value;
use std::collections::BTreeSet;

#[derive(Clone, Debug, PartialEq)]
pub struct Account {
    /// Its number in `cswap`.
    pub number: u64,
    /// Its name as `cswap` prints it: "work (ada@example.com)", or the email alone.
    pub name: String,
    /// The one in use.
    pub active: bool,
    pub status: Status,
    /// The limits `cswap` gives for it, and only those: one it does not have is not there.
    pub limits: Vec<(Limit, Window)>,
    /// When the windows were read, in ms, if they are the last known ones and could not be read again.
    pub stale_since: Option<u64>,
}

impl Account {
    /// How much of this limit is used; none when the account does not have it.
    pub fn window(&self, limit: &Limit) -> Option<&Window> {
        self.limits.iter().find(|(l, _)| l == limit).map(|(_, w)| w)
    }
}

/// Whether an account's usage could be read, and why not.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Status {
    Ok,
    /// It must be signed in again.
    SignedOut,
    /// An API key: it has no 5-hour nor 7-day limit.
    ApiKey,
    /// `cswap` gives no limit for it and no error: it has none, or was not read yet (the two look the same there).
    NoLimit,
    /// The read failed, for now or for a reason this version does not know.
    Unavailable,
}

/// Which limit it is, in the order they show.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Limit {
    FiveHours,
    SevenDays,
    /// One with a name of its own, such as a model's.
    // shortcut: two limits of one name show as the first, if `cswap` ever gives an account two for one model.
    Named(String),
    /// What may be spent past the other limits.
    Spend,
    /// A setup token's requests are refused: like `cswap`, a limit used in full until that ends.
    Refused,
}

/// How much of a limit is used.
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

/// The limits in a `usage`. `cswap` leaves out the ones the account does not have; one without a figure has a null `pct`.
fn limits(usage: &Value) -> Vec<(Limit, Window)> {
    let named = usage["scoped"].as_array().into_iter().flatten();
    let named = named.filter_map(|v| Some((Limit::Named(v["name"].as_str()?.into()), Window::read(v))));
    let one = |limit, key: &str| Some(&usage[key]).filter(|v| v.is_object()).map(|v| (limit, Window::read(v)));
    let refused = one(Limit::Refused, "rejected").map(|(limit, w)| (limit, Window { pct: Some(100.0), ..w }));
    [one(Limit::FiveHours, "fiveHour"), one(Limit::SevenDays, "sevenDay"), one(Limit::Spend, "spend"), refused]
        .into_iter()
        .flatten()
        .chain(named)
        .collect()
}

/// Every limit one of these accounts has, in order: one column each, so that a limit keeps its place in every row.
pub fn columns(accounts: &[Account]) -> BTreeSet<&Limit> {
    accounts.iter().flat_map(|a| &a.limits).map(|(limit, _)| limit).collect()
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
            let (usage, stale_since) =
                if row["usage"].is_object() { (&row["usage"], None) } else { (&row["lastGoodUsage"], time(&row["lastGoodFetchedAt"])) };
            let limits = limits(usage);
            let status = match row["usageStatus"].as_str() {
                Some("ok") if limits.is_empty() => Status::NoLimit,
                Some("unavailable") if limits.is_empty() && row["usageError"].is_null() => Status::NoLimit,
                Some("ok") => Status::Ok,
                Some("relogin_required" | "no_credentials") => Status::SignedOut,
                Some("api_key") => Status::ApiKey,
                _ => Status::Unavailable,
            };
            Some(Account {
                number: row["number"].as_u64()?,
                name,
                active: row["active"].as_bool().unwrap_or(false),
                status,
                limits,
                stale_since,
            })
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::Limit::*;
    use super::*;

    /// 2026-12-28 12:00 UTC, when the recorded list was read.
    const NOW: u64 = 1_798_459_200_000;

    /// Made by `cswap` 1.7.0's own code (`json_output.account_row`), for accounts that do not exist.
    fn recorded() -> Vec<Account> {
        read(include_bytes!("../tests/fixtures/accounts.json")).unwrap()
    }

    fn fable() -> Limit {
        Named("Fable".into())
    }

    /// The limits of an account and the share used of each, in the order they show.
    fn used(a: &Account) -> Vec<(Limit, Option<f64>)> {
        columns(std::slice::from_ref(a)).into_iter().map(|l| (l.clone(), a.window(l).unwrap().used(NOW))).collect()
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
                (7, "grace@example.org", false),
                (8, "joan@example.com", false),
                (9, "alan@example.com", false),
                (10, "team@example.com", false),
                (11, "setup-token-11@token.local", false),
            ]
        );
        assert_eq!(
            (all[1].status, used(&all[1])),
            (Status::Ok, vec![(FiveHours, Some(87.5)), (SevenDays, Some(31.0)), (fable(), Some(20.0))])
        );
        assert_eq!(all[1].window(&FiveHours).unwrap().resets_at, Some(1_798_478_400_482));
        // A window nobody used yet is at 0%; one given without a figure is not.
        assert_eq!((all[5].status, used(&all[5])), (Status::Ok, vec![(FiveHours, Some(0.0)), (SevenDays, None)]));
    }

    /// The same limits as the lines `cswap list` prints for these accounts.
    #[test]
    fn an_account_has_the_limits_cswap_gives_and_only_those() {
        let all = recorded();
        // No 5-hour limit: `cswap` leaves it out. One without a figure is there, with its reset time.
        assert_eq!(used(&all[6]), [(SevenDays, Some(48.0)), (fable(), Some(12.0)), (Spend, Some(40.0))]);
        assert_eq!(used(&all[7]), [(FiveHours, None), (SevenDays, Some(9.0))]);
        assert_eq!(all[7].window(&FiveHours).unwrap().resets_at, Some(NOW + 3 * 3_600_000));
        assert_eq!((all[8].status, used(&all[8])), (Status::NoLimit, vec![]));
        assert_eq!(used(&all[9]), [(fable(), Some(71.0))]);
        // Refused: at its limit until then.
        assert_eq!((all[10].status, used(&all[10])), (Status::Ok, vec![(Refused, Some(100.0))]));
        assert_eq!(all[10].window(&Refused).unwrap().resets_at, Some(NOW + 27 * 3_600_000));
        // A column each, whichever account comes first.
        let columns = |of: &[Account]| columns(of).into_iter().cloned().collect::<Vec<_>>();
        assert_eq!(columns(&all), [FiveHours, SevenDays, fable(), Spend, Refused]);
        assert_eq!(columns(&all[9..]), [fable(), Refused]);
    }

    #[test]
    fn an_account_without_usage_says_why_and_never_shows_0() {
        let all = recorded();
        assert_eq!([all[2].status, all[3].status], [Status::SignedOut, Status::ApiKey]);
        assert!(all[2].limits.is_empty() && all[3].limits.is_empty());
        // The last read failed: the last known figures stay, with their time, but for the window reset since.
        let a = &all[4];
        assert_eq!((a.status, a.stale_since), (Status::Unavailable, Some(NOW - 3 * 3_600_000)));
        assert_eq!(used(a), [(FiveHours, None), (SevenDays, Some(22.0))]);
    }

    #[test]
    fn unknown_and_missing_fields_are_fine() {
        let all = read(
            br#"{"new":1,"accounts":[{"number":7,"new":{"a":[]},"usageStatus":"new"},{"number":8,"usageStatus":"ok","usage":{"new":{}}}]}"#,
        );
        let all = all.unwrap();
        assert_eq!((all[0].number, all[0].status, all[1].status), (7, Status::Unavailable, Status::NoLimit));
        assert!(all.iter().all(|a| a.name.is_empty() && a.limits.is_empty() && !a.active));
        // A read that failed is not an account without limits.
        let failed = read(br#"{"accounts":[{"number":1,"usageStatus":"unavailable","usage":null,"usageError":"timeout"}]}"#);
        assert_eq!(failed.unwrap()[0].status, Status::Unavailable);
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
