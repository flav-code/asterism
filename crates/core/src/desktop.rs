//! The desktop app's session files (`local_<id>.json`, one per session, in each app profile). They are large
//! (they hold turn reports), so each is decoded once into the few fields used here, and again only when it changes.
use crate::threads;
use serde::Deserialize;
use serde::de::IgnoredAny;
use serde_json::{Map, Value};
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime};

const DESKTOP_APP_PREFIX: &str = "Claude";

#[derive(Clone, Debug, Default)]
pub struct Pr {
    pub n: u64,
    pub url: String,
    pub state: String,
    pub repo: String,
}

/// A session that reported back to this one.
#[derive(Clone, Debug, Default)]
pub struct Note {
    pub from: String,
    pub key: String,
    pub at: u64,
    pub title: String,
    pub text: String,
}

#[derive(Clone, Debug, Default)]
pub struct DesktopSession {
    pub id: String,
    /// The app profile folder it lives in ("Claude", "Claude-3"…).
    pub profile: String,
    pub cli: Option<String>,
    pub prior_cli: Vec<String>,
    pub bridges: Vec<String>,
    pub title: String,
    pub previous_titles: Vec<String>,
    pub cwd: Option<String>,
    pub origin_cwd: Option<String>,
    pub created_at: u64,
    pub last_activity_at: u64,
    pub archived: bool,
    pub model: Option<String>,
    pub branch: Option<String>,
    pub turns: u64,
    pub scheduled: bool,
    pub prs: Vec<Pr>,
    pub spawned_from: Option<String>,
    pub forked_from: Option<String>,
    pub notes: Vec<Note>,
    pub worktree: Option<String>,
    pub written: Vec<String>,
    pub folder_worktrees: Vec<String>,
    pub shell_folders: Vec<String>,
    /// The machine it runs on when the app reaches it over SSH: the name it was given, else its host (without the user).
    pub ssh: Option<String>,
}

fn s(v: &Value, k: &str) -> Option<String> {
    v.get(k).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string)
}
fn u(v: &Value, k: &str) -> u64 {
    v.get(k).and_then(Value::as_u64).unwrap_or(0)
}
fn list<'a>(v: &'a Value, k: &str) -> impl Iterator<Item = &'a Value> {
    v.get(k).and_then(Value::as_array).into_iter().flatten()
}
fn strings(v: &Value, k: &str) -> Vec<String> {
    list(v, k).filter_map(|x| x.as_str().map(str::to_string)).collect()
}
fn clip(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

/// The fields used here, from one decoded file. Unknown fields are ignored and odd ones read as absent.
pub fn parse(v: &Value, profile: &str) -> Option<DesktopSession> {
    let id = s(v, "sessionId")?;
    let notes = list(v, "sideSessionNotes")
        .chain(list(v, "queuedSideSessionNotes"))
        .filter_map(|n| {
            Some(Note {
                from: s(n, "sessionId")?,
                key: s(n, "messageUuid").unwrap_or_else(|| u(n, "at").to_string()),
                at: u(n, "at"),
                title: clip(&s(n, "title").unwrap_or_default(), 140),
                text: clip(&s(n, "report").unwrap_or_default(), 320),
            })
        })
        .collect();
    Some(DesktopSession {
        id,
        profile: profile.to_string(),
        cli: s(v, "cliSessionId"),
        prior_cli: strings(v, "priorCliSessionIds"),
        bridges: list(v, "bridgeSessionIds").filter_map(|b| b.get("id").unwrap_or(b).as_str().map(str::to_string)).collect(),
        title: s(v, "title").unwrap_or_default(),
        previous_titles: list(v, "previousTitles")
            .filter_map(|t| t.as_str().or_else(|| t.get("title")?.as_str()).map(str::to_string))
            .collect(),
        cwd: s(v, "cwd"),
        origin_cwd: s(v, "originCwd"),
        created_at: u(v, "createdAt"),
        last_activity_at: u(v, "lastActivityAt"),
        archived: v.get("isArchived").and_then(Value::as_bool).unwrap_or(false),
        model: s(v, "model"),
        branch: s(v, "branch").or_else(|| s(v, "worktreeName")),
        turns: u(v, "completedTurns"),
        scheduled: v.get("scheduledTaskId").is_some_and(|t| !t.is_null()),
        prs: list(v, "prs")
            .map(|p| Pr {
                n: u(p, "prNumber"),
                url: s(p, "url").unwrap_or_default(),
                state: s(p, "state").unwrap_or_default(),
                repo: s(p, "repo").unwrap_or_default(),
            })
            .collect(),
        spawned_from: v.pointer("/spawnedFrom/sessionId").and_then(Value::as_str).map(str::to_string),
        forked_from: s(v, "forkedFromSessionId"),
        notes,
        worktree: s(v, "worktreePath"),
        written: strings(v, "writtenRepositories"),
        folder_worktrees: list(v, "folderWorktrees")
            .filter(|w| !w.get("removed").and_then(Value::as_bool).unwrap_or(false))
            .filter_map(|w| s(w, "worktreePath"))
            .collect(),
        shell_folders: strings(v, "shellFolders"),
        ssh: v
            .get("sshConfig")
            .and_then(|c| s(c, "name").or_else(|| s(c, "sshHost").map(|h| h.rsplit('@').next().unwrap_or(&h).to_string()))),
    })
}

/// Where desktop apps keep their data, per OS.
fn app_data_dirs(home: &Path) -> Vec<PathBuf> {
    if cfg!(target_os = "macos") {
        vec![home.join("Library/Application Support")]
    } else if cfg!(windows) {
        // shortcut: not checked on a real Windows yet; the desktop app may keep its sessions elsewhere.
        std::env::var_os("APPDATA").map(PathBuf::from).into_iter().collect()
    } else {
        vec![home.join(".config")]
    }
}

fn entries(path: &Path) -> impl Iterator<Item = PathBuf> {
    fs::read_dir(path).into_iter().flatten().flatten().map(|e| e.path())
}

/// Every `local_*.json` under each app profile's `claude-code-sessions` folder, with its profile name.
fn files(home: &Path) -> Vec<(PathBuf, String)> {
    let mut out = Vec::new();
    for data in app_data_dirs(home) {
        for app in entries(&data) {
            let Some(profile) = app.file_name().and_then(|n| n.to_str()).filter(|n| n.starts_with(DESKTOP_APP_PREFIX)).map(str::to_string)
            else {
                continue;
            };
            for a in entries(&app.join("claude-code-sessions")) {
                for b in entries(&a) {
                    for f in entries(&b) {
                        let name = f.file_name().and_then(|n| n.to_str()).unwrap_or_default();
                        if name.starts_with("local_") && name.ends_with(".json") {
                            out.push((f, profile.clone()));
                        }
                    }
                }
            }
        }
    }
    out
}

/// A session file without its two biggest fields, nearly all of its bytes, which nothing here uses: they are skipped, not
/// decoded.
#[derive(Deserialize)]
struct File {
    #[serde(rename = "remoteMcpServersConfig")]
    _servers: Option<IgnoredAny>,
    #[serde(rename = "promptAppendSnapshot")]
    _prompt: Option<IgnoredAny>,
    #[serde(flatten)]
    used: Map<String, Value>,
}

/// How long a look at the disk serves the other readers too. Shorter than the 2 s between two reads of any of them, so
/// that one who reads alone looks each time.
const SHARED_FOR: Duration = Duration::from_secs(1);

/// One reader of the sessions of one `home`. Its clones are other readers of the same files, on other threads if need
/// be: what one of them listed and decoded serves them all.
#[derive(Clone, Default)]
pub struct DesktopStore {
    files: Arc<Mutex<Files>>,
    /// How old the look at the disk that last served this reader was.
    age: Duration,
}

#[derive(Default)]
struct Files {
    /// By path: the sessions come in the same order each time.
    known: BTreeMap<PathBuf, Decoded>,
    /// When the disk was last looked at.
    looked: Option<Instant>,
    /// How many decodings there were, for the test of two readers.
    #[cfg(all(test, not(windows)))]
    decoded: usize,
}

/// A session file as it was last decoded: read again only when its date or size changes.
struct Decoded {
    modified: Option<SystemTime>,
    size: u64,
    /// None for a file that holds no session.
    session: Option<DesktopSession>,
}

impl DesktopStore {
    /// All sessions, once every file is up to date. Waits for another reader that is at it, and looks at the disk only if
    /// none just did.
    pub fn refresh(&mut self, home: &Path) -> Vec<DesktopSession> {
        let mut files = self.files.lock().unwrap_or_else(PoisonError::into_inner);
        let age = files.looked.map(|t| t.elapsed()).filter(|age| *age < SHARED_FOR);
        if age.is_none() {
            files.look(home);
        }
        self.age = age.unwrap_or_default();
        files.known.values().filter_map(|d| d.session.clone()).collect()
    }

    /// How long to sleep before the next `refresh`, to have one `every` so often: less when the last one gave what another
    /// reader had found a while before, so that no change is seen later than by a reader alone.
    pub fn wait(&self, every: Duration) -> Duration {
        every.saturating_sub(self.age)
    }
}

impl Files {
    /// Lists the files and decodes those that changed.
    fn look(&mut self, home: &Path) {
        let looked = Instant::now();
        let (mut seen, mut changed) = (HashSet::new(), Vec::new());
        for (f, profile) in files(home) {
            let Ok(md) = fs::metadata(&f) else { continue };
            let modified = md.modified().ok();
            let unchanged = self.known.get(&f).is_some_and(|d| d.modified == modified && d.size == md.len());
            if !unchanged {
                changed.push((f.clone(), profile, modified, md.len()));
            }
            seen.insert(f);
        }
        // At launch that is all of them, and the first map waits for them.
        self.known.extend(threads::each(threads::most(), &changed, |(f, profile, modified, size)| {
            let read = fs::read(f).ok().and_then(|b| serde_json::from_slice::<File>(&b).ok());
            let session = read.and_then(|f| parse(&Value::Object(f.used), profile));
            (f.clone(), Decoded { modified: *modified, size: *size, session })
        }));
        self.known.retain(|f, _| seen.contains(f));
        self.looked = Some(looked);
        #[cfg(all(test, not(windows)))]
        {
            self.decoded += changed.len();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// As if the last look at the disk was too long ago to serve anyone.
    #[cfg(not(windows))]
    fn later(store: &DesktopStore) {
        store.files.lock().unwrap().looked = None;
    }

    #[test]
    #[cfg(not(windows))] // the app's folder comes from the environment there, not from `home`
    fn two_readers_have_each_file_decoded_once() {
        let home = std::env::temp_dir().join(format!("asterism-readers-test-{}", std::process::id()));
        let dir = app_data_dirs(&home).remove(0).join("Claude/claude-code-sessions/a/b");
        fs::create_dir_all(&dir).unwrap();
        let write = |i: usize, title: &str| {
            let text = serde_json::json!({ "sessionId": format!("local_{i}"), "title": title }).to_string();
            fs::write(dir.join(format!("local_{i}.json")), text).unwrap();
        };
        (0..50).for_each(|i| write(i, "First"));
        let mut map = DesktopStore::default();
        let mut machine = map.clone();
        let titles = |r: &mut DesktopStore| r.refresh(&home).into_iter().map(|d| d.title).collect::<Vec<_>>();
        let decoded = |r: &DesktopStore| r.files.lock().unwrap().decoded;

        // At the same moment, as at launch.
        let (a, b) = std::thread::scope(|s| {
            let other = s.spawn(|| titles(&mut machine));
            (titles(&mut map), other.join().unwrap())
        });
        assert_eq!((a, b), (vec!["First".to_string(); 50], vec!["First".to_string(); 50]));
        assert_eq!(decoded(&map), 50);

        write(0, "Changed");
        later(&map);
        assert_eq!((titles(&mut machine)[0].as_str(), decoded(&map)), ("Changed", 51));
        std::thread::sleep(Duration::from_millis(20));
        assert_eq!((titles(&mut map)[0].as_str(), decoded(&map)), ("Changed", 51));
        // The one served by the other's look comes back when that look is 2 s old, not 2 s from now.
        let every = Duration::from_secs(2);
        assert_eq!(machine.wait(every), every);
        assert!(map.wait(every) <= every - Duration::from_millis(20) && map.wait(every) > every - SHARED_FOR);
        fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn names_the_ssh_machine() {
        let ssh = |c: Value| parse(&serde_json::json!({ "sessionId": "local_x", "sshConfig": c }), "Claude").and_then(|d| d.ssh);
        assert_eq!(ssh(serde_json::json!({ "sshHost": "me@10.0.0.2" })).as_deref(), Some("10.0.0.2"));
        assert_eq!(ssh(serde_json::json!({ "sshHost": "box" })).as_deref(), Some("box"));
        assert_eq!(ssh(serde_json::json!({ "sshHost": "me@10.0.0.2", "name": "build box" })).as_deref(), Some("build box"));
        assert_eq!(ssh(Value::Null), None);
    }
    /// The files are decoded on several threads, and folders share what the disk said of their parents: the sessions, their
    /// order and their projects are those of files read one after the other, whole.
    #[test]
    #[cfg(not(windows))] // the app's folder comes from the environment there, not from `home`
    fn many_files_together_give_what_each_gives_alone() {
        let home = std::env::temp_dir().join(format!("asterism-desktop-test-{}", std::process::id()));
        for dir in ["src/api/.git", "w/issue-1/crates/core", "w/issue-1/vendor/lib/.git"] {
            fs::create_dir_all(home.join(dir)).unwrap();
        }
        let git_dir = home.join("src/api/.git/worktrees/issue-1");
        fs::write(home.join("w/issue-1/.git"), format!("gitdir: {}\n", git_dir.display())).unwrap();
        let folders = [
            ("src/api", "api"),
            ("w/issue-1", "api"),
            ("w/issue-1/crates/core", "api"),
            ("w/issue-1/vendor/lib", "lib"),
            ("w/issue-1/gone/deeper", "api"),
            ("gone/site", "site"),
            ("gone/site/pages", "pages"),
        ];
        let mut projects = std::collections::HashMap::new();
        let data = app_data_dirs(&home).remove(0);
        for i in 0..200_usize {
            let dir = data.join(["Claude", "Claude-3"][i % 2]).join(format!("claude-code-sessions/a{}/b", i % 3));
            fs::create_dir_all(&dir).unwrap();
            let (id, (folder, project)) = (format!("local_{i:03}"), folders[i % folders.len()]);
            let text = match i % 10 {
                7 => format!(r#"{{"sessionId":"{id}","title":"cut"#),
                8 => r#"{"title":"No id"}"#.into(),
                _ => {
                    projects.insert(id.clone(), project);
                    serde_json::json!({ "sessionId": id, "title": format!("Session {i}"), "cwd": home.join(folder), "createdAt": i,
                        "cliSessionId": format!("s{i}"), "prs": [{ "prNumber": i, "state": "open" }], "isArchived": i % 4 == 0,
                        "remoteMcpServersConfig": vec!["x".repeat(900); i % 50], "promptAppendSnapshot": null })
                    .to_string()
                }
            };
            // Not in the order of their names.
            fs::write(dir.join(format!("local_{:03}.json", i * 37 % 200)), text).unwrap();
        }
        let mut paths = files(&home);
        paths.sort();
        let alone = paths.iter().filter_map(|(f, profile)| parse(&serde_json::from_slice(&fs::read(f).unwrap()).ok()?, profile));
        let alone: Vec<DesktopSession> = alone.collect();
        let mut store = DesktopStore::default();
        let together = store.refresh(&home);
        assert_eq!((alone.len(), format!("{alone:?}")), (160, format!("{together:?}")));

        let map = crate::graph::Visualizer::default().build(&home, &together, &[], 1_800_000_000_000);
        let on_map: Vec<_> = map.nodes.iter().map(|n| (n.id.as_str(), n.project.as_str())).collect();
        assert_eq!(on_map, alone.iter().map(|d| (d.id.as_str(), projects[&d.id])).collect::<Vec<_>>());

        // Later, only a file that changed is decoded: this one is known by another title than the one it holds.
        let path = {
            let mut files = store.files.lock().unwrap();
            let (path, known) = files.known.iter_mut().find(|(_, d)| d.session.is_some()).unwrap();
            known.session.as_mut().unwrap().title = "Known".into();
            path.clone()
        };
        later(&store);
        assert_eq!(store.refresh(&home)[0].title, "Known");
        fs::write(&path, fs::read_to_string(&path).unwrap().replace("Session", "Changed session")).unwrap();
        later(&store);
        assert!(store.refresh(&home)[0].title.starts_with("Changed"));
        fs::remove_dir_all(&home).unwrap();
    }
}
