//! Claude Code sessions, from the files Claude Code and its desktop app keep on disk.
//! These formats are internal and undocumented: read only, unknown fields ignored, missing files tolerated.
use crate::desktop::DesktopSession;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{ErrorKind, Read, Seek, SeekFrom};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct SessionMeta {
    /// Claude Code's session id, which names the transcript.
    pub id: String,
    /// The desktop app's own id for the session, when it runs there.
    pub host_id: Option<String>,
    /// The `claude` process, from the live-session registry (the file may outlive it).
    pub pid: Option<u32>,
    pub title: String,
    pub project: String,
    pub cwd: Option<String>,
    /// "desktop" or "cli".
    pub kind: String,
    /// "busy" or "idle", when the registry says.
    pub status: Option<String>,
    /// When the session started, in ms since the epoch.
    pub started_at: Option<u64>,
    /// Folders it works in besides its cwd: its worktree, the repositories it wrote to.
    pub dirs: Vec<String>,
    /// Folders its shell only went through.
    pub visited: Vec<String>,
    pub transcript: Option<PathBuf>,
}

/// What a session is doing: its latest tool call that has no result yet.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Activity {
    pub tool: String,
    /// The call's description, command, file or query: whatever says best what it does.
    pub detail: String,
    /// The shell command, for a Bash call: used to find the process that runs it.
    pub command: Option<String>,
    /// When the call started, in ms since the epoch.
    pub since: u64,
}

fn read_json(path: &Path) -> Option<Value> {
    serde_json::from_slice(&fs::read(path).ok()?).ok()
}

fn dir_entries(path: &Path) -> impl Iterator<Item = PathBuf> {
    fs::read_dir(path).into_iter().flatten().flatten().map(|e| e.path())
}

fn str_of(v: &Value, key: &str) -> Option<String> {
    v.get(key).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string)
}

/// The project a folder belongs to: the repository's name for a git worktree, even once it is deleted if git was
/// asked before, else what its path says.
#[must_use]
pub fn project_of(cwd: &str) -> String {
    projects().name(cwd)
}

/// The worktree that holds this folder, the innermost one: even once it is deleted if its path tells, or if git was
/// asked before.
#[must_use]
pub fn worktree_of(cwd: &str) -> Option<String> {
    projects().worktree(cwd)
}

/// What git said of each worktree so far, to be saved: a deleted one can't be asked again.
pub(crate) fn worktrees() -> HashMap<String, String> {
    projects().by_git.clone()
}

/// How many there are, and how often a place was learned: it grows when there is something new to save.
pub(crate) fn worktrees_known() -> usize {
    projects().by_git.len() + places_learned()
}

/// Takes back what `worktrees` gave at an earlier launch.
pub(crate) fn remember_worktrees(saved: HashMap<String, String>) {
    projects().remember(saved);
}

fn projects() -> MutexGuard<'static, Projects> {
    static PROJECTS: LazyLock<Mutex<Projects>> = LazyLock::new(Mutex::default);
    PROJECTS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Where a session that the desktop app reaches over SSH works, as its own machine said it: git was asked there.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct Place {
    /// The machine's name in the settings.
    pub machine: String,
    pub project: String,
    pub worktree: Option<String>,
}

/// The place of each of these sessions, by the desktop app's id. Kept, and saved: its machine only gives a session that
/// id while it is open.
#[derive(Default)]
struct Places {
    by_session: HashMap<String, Place>,
    learned: usize,
}

fn known_places() -> MutexGuard<'static, Places> {
    static PLACES: LazyLock<Mutex<Places>> = LazyLock::new(Mutex::default);
    PLACES.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(crate) fn place_of(session: &str) -> Option<Place> {
    known_places().by_session.get(session).cloned()
}

/// Keeps what a session's machine says now, instead of what it said before.
pub(crate) fn learn_place(session: &str, place: Place) {
    let mut known = known_places();
    if known.by_session.get(session) != Some(&place) {
        known.by_session.insert(session.to_string(), place);
        known.learned += 1;
    }
}

/// How often a place was new or changed: what was named with them is named again when this moves.
#[must_use]
pub fn places_learned() -> usize {
    known_places().learned
}

/// Every place, to be saved.
pub(crate) fn places() -> HashMap<String, Place> {
    known_places().by_session.clone()
}

/// Takes back what `places` gave at an earlier launch. What a machine said since wins.
pub(crate) fn remember_places(saved: HashMap<String, Place>) {
    let mut known = known_places();
    known.learned += saved.len();
    for (session, place) in saved {
        known.by_session.entry(session).or_insert(place);
    }
}

/// The project of each folder met so far: the map asks for all of them every 2 s, and the disk is read once for each.
#[derive(Default)]
struct Projects {
    named: HashMap<String, String>,
    /// Those that git named, now or at an earlier launch.
    by_git: HashMap<String, String>,
    /// What the disk just said of the folders looked at and of their parents, and since when. At launch thousands of
    /// folders are named at once: they share most of their parents, and many are gone.
    looked: HashMap<PathBuf, Looked>,
    looked_at: Option<Instant>,
}

/// How long `Projects` takes the disk at its word: it is for the folders asked for together, not for later ones.
const LOOKED_FOR: Duration = Duration::from_secs(1);

#[derive(Clone, Default)]
struct Looked {
    /// It is not there, and so nothing under it is.
    missing: bool,
    /// The worktree that holds it, and the name of its clone.
    worktree: Option<(PathBuf, String)>,
}

impl Projects {
    // shortcut: a folder made again as a worktree after its path named it keeps that name until the next launch; ask
    // git again when a session starts there if that shows.
    fn name(&mut self, cwd: &str) -> String {
        if let Some(project) = self.named.get(cwd) {
            return project.clone();
        }
        if self.looked_at.is_none_or(|t| t.elapsed() > LOOKED_FOR) {
            self.looked.clear();
            self.looked_at = Some(Instant::now());
        }
        let folder = folder_of(cwd);
        if folder.is_absolute()
            && let Some((worktree, repository)) = look(folder, &mut self.looked).worktree
        {
            // The worktree's own folder too: it tells that two folders inside it are of the same one.
            self.by_git.insert(worktree.to_string_lossy().into_owned(), repository.clone());
            self.by_git.insert(cwd.to_string(), repository);
        }
        let project = self.by_git.get(cwd).cloned().unwrap_or_else(|| project_in_path(cwd));
        self.named.insert(cwd.to_string(), project.clone());
        project
    }

    fn worktree(&mut self, cwd: &str) -> Option<String> {
        self.name(cwd); // asks git, once
        let by_git = || folder_of(cwd).ancestors().filter_map(Path::to_str).filter(|d| self.by_git.contains_key(*d)).last();
        worktree_in_path(cwd).or_else(|| by_git().map(str::to_string))
    }

    /// What git says now wins over what it said then.
    fn remember(&mut self, saved: HashMap<String, String>) {
        for (folder, repository) in saved {
            if !self.by_git.contains_key(&folder) {
                self.named.remove(&folder);
                self.by_git.insert(folder, repository);
            }
        }
    }
}

/// A session's folder without the separator it may end with, which `ancestors` would keep.
fn folder_of(cwd: &str) -> &Path {
    Path::new(cwd.trim_end_matches(['/', '\\']))
}

/// What the disk says of a folder, `looked` being what it said of others. Its parents are looked at first, each once: a
/// look can take tens of ms (macOS asks its directory service about each one under `/home`).
fn look(folder: &Path, looked: &mut HashMap<PathBuf, Looked>) -> Looked {
    if let Some(known) = looked.get(folder) {
        return known.clone();
    }
    let mut found = folder.parent().map(|p| look(p, looked)).unwrap_or_default();
    if !found.missing {
        let gone = |e: std::io::Error| matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory);
        found.missing = fs::metadata(folder).is_err_and(gone);
    }
    if !found.missing
        && let Some(here) = git_in(folder)
    {
        found.worktree = here.map(|clone| (folder.to_path_buf(), clone));
    }
    looked.insert(folder.to_path_buf(), found.clone());
    found
}

/// What a folder's own `.git` says: `Some(None)` for a clone, the clone's name for a worktree, and None when it does not
/// tell. A worktree's `.git` is a file that leads to `<clone>/.git/worktrees/<name>`; a submodule's leads elsewhere, and
/// the worktree may be further up.
fn git_in(dir: &Path) -> Option<Option<String>> {
    let dot_git = dir.join(".git");
    if fs::metadata(&dot_git).ok()?.is_dir() {
        return Some(None);
    }
    let text = fs::read_to_string(&dot_git).ok()?;
    let git_dir = dir.join(text.lines().find_map(|l| l.strip_prefix("gitdir:"))?.trim()); // it may be relative to the worktree
    let clone = git_dir.parent().filter(|p| p.ends_with(".git/worktrees"))?.parent()?.parent()?;
    let clone = fs::canonicalize(clone).unwrap_or_else(|_| clone.to_path_buf());
    Some(clone.file_name().map(|n| n.to_string_lossy().into_owned()))
}

/// The project as the path alone tells it: the folder's name, or the repository's under `.claude/worktrees`, or the
/// product's in pitwall's data folder (`pitwall`, or one per product), which holds `worktrees/<product>/<worktree>`
/// and `runs/<run>/…`. All there is to say of a folder on another machine: the same path here is another folder.
pub(crate) fn project_in_path(cwd: &str) -> String {
    let parts: Vec<&str> = cwd.split(['/', '\\']).filter(|p| !p.is_empty()).collect();
    let project = (0..parts.len()).find_map(|i| match parts[i..] {
        [project, ".claude", "worktrees", ..]
        | ["pitwall", "worktrees", project, _, ..]
        | ["pitwall", "products" | "projects", project, "worktrees" | "runs", _, ..]
        | [project @ "pitwall", "runs", _, ..] => Some(project),
        _ => None,
    });
    project.or(parts.last().copied()).unwrap_or_default().to_string()
}

/// The worktree that holds this folder as the path alone tells it: the same folders as in `project_in_path`, without
/// pitwall's `runs`.
pub(crate) fn worktree_in_path(cwd: &str) -> Option<String> {
    let worktree = folder_of(cwd).ancestors().find(|dir| {
        let parts: Vec<&str> = dir.iter().rev().filter_map(|p| p.to_str()).collect();
        matches!(
            parts[..],
            [_, "worktrees", ".claude", ..]
                | [_, _, "worktrees", "pitwall", ..]
                | [_, _, "worktrees", _, "products" | "projects", "pitwall", ..]
        )
    })?;
    Some(worktree.to_string_lossy().into_owned())
}

const RECENT_MS: u64 = 2 * 86_400_000;

/// Reads the live-session registry on every sample and joins it to the desktop sessions; transcripts are found once.
#[derive(Default)]
pub struct SessionReader {
    transcripts: HashMap<String, PathBuf>,
}

impl SessionReader {
    /// Every session that may be running: the live registry's, then desktop sessions active in the last two days
    /// that it doesn't list (their process can still be found by its folder and start time). Not those that run on
    /// another machine.
    pub fn read(&mut self, home: &Path, desktop: &[DesktopSession], now_ms: u64) -> Vec<SessionMeta> {
        let registry: Vec<Value> = dir_entries(&home.join(".claude/sessions")).filter_map(|f| read_json(&f)).collect();
        let mut out = merge(desktop, &registry, now_ms);
        let folders: Vec<PathBuf> = dir_entries(&home.join(".claude/projects")).collect();
        self.transcripts.retain(|_, p| p.is_file());
        for s in &mut out {
            if !self.transcripts.contains_key(&s.id)
                && let Some(p) = folders.iter().map(|f| f.join(format!("{}.jsonl", s.id))).find(|p| p.is_file())
            {
                self.transcripts.insert(s.id.clone(), p);
            }
            s.transcript = self.transcripts.get(&s.id).cloned();
        }
        out
    }
}

/// Registry entries with their desktop session, then the recent desktop sessions the registry doesn't list.
fn merge(desktop: &[DesktopSession], registry: &[Value], now_ms: u64) -> Vec<SessionMeta> {
    let by_host = |id: &str| desktop.iter().find(|d| d.id == id);
    let by_cli = |id: &str| desktop.iter().find(|d| d.cli.as_deref() == Some(id));
    let mut out: Vec<SessionMeta> = Vec::new();

    for r in registry {
        let (Some(id), Some(pid)) = (str_of(r, "sessionId"), r.get("pid").and_then(Value::as_u64)) else { continue };
        let host_id = str_of(r, "hostSessionId");
        let d = host_id.as_deref().and_then(by_host).or_else(|| by_cli(&id));
        let mut s = meta(d, Some(r));
        s.id = id;
        s.pid = u32::try_from(pid).ok();
        s.host_id = host_id.or_else(|| d.map(|d| d.id.clone()));
        s.kind =
            if s.host_id.is_some() || str_of(r, "entrypoint").is_some_and(|e| e.contains("desktop")) { "desktop" } else { "cli" }.into();
        out.push(s);
    }

    for d in desktop {
        let Some(id) = d.cli.clone() else { continue };
        if d.ssh.is_some() || now_ms.saturating_sub(d.last_activity_at) >= RECENT_MS || d.archived || out.iter().any(|s| s.id == id) {
            continue;
        }
        let mut s = meta(Some(d), None);
        s.id = id;
        s.host_id = Some(d.id.clone());
        s.kind = "desktop".into();
        out.push(s);
    }
    out
}

/// One session from its desktop file and its registry entry, either of which may be missing.
fn meta(d: Option<&DesktopSession>, r: Option<&Value>) -> SessionMeta {
    let cwd = r.and_then(|r| str_of(r, "cwd")).or_else(|| d.and_then(|d| d.cwd.clone()));
    let origin = d.and_then(|d| d.origin_cwd.clone()).or_else(|| cwd.clone());
    let dirs = d.map(|d| d.worktree.iter().chain(&d.written).chain(&d.folder_worktrees).cloned().collect()).unwrap_or_default();
    let title = r.and_then(|r| str_of(r, "name")).or_else(|| d.map(|d| d.title.clone()).filter(|t| !t.is_empty()));
    let project = origin.as_deref().map(project_of).unwrap_or_default();
    SessionMeta {
        title: title.unwrap_or_else(|| format!("claude · {project}")),
        project,
        cwd,
        status: r.and_then(|r| str_of(r, "status")),
        started_at: r.and_then(|r| r.get("startedAt")).and_then(Value::as_u64).or_else(|| d.map(|d| d.created_at).filter(|t| *t > 0)),
        dirs,
        visited: d.map(|d| d.shell_folders.clone()).unwrap_or_default(),
        ..Default::default()
    }
}

/// What the end of a transcript tells about now.
#[derive(Clone, Debug, Default)]
pub struct Tail {
    /// The latest tool call without a result.
    pub now: Option<Activity>,
    /// What each Bash call said it was for: its command → its description. A command sent to the background has
    /// its result at once and runs on, so this is the only place that says what it is.
    pub said: HashMap<String, String>,
}

impl Tail {
    /// Takes from the reading before what the commands still running said: the transcript has moved on past their
    /// calls (one picture is bigger than all this reads), and nothing else says what they are.
    pub fn keep_running(&mut self, before: Tail, running: &HashSet<String>) {
        for (command, what) in before.said {
            if running.contains(&command) {
                self.said.entry(command).or_insert(what);
            }
        }
    }
}

/// The end of a transcript (one JSON event per line).
#[must_use]
pub fn tail(transcript: &Path) -> Tail {
    read_tail(transcript).unwrap_or_default()
}

fn read_tail(transcript: &Path) -> Option<Tail> {
    const TAIL: u64 = 512 * 1024;
    let mut f = fs::File::open(transcript).ok()?;
    let len = f.metadata().ok()?.len();
    f.seek(SeekFrom::Start(len.saturating_sub(TAIL))).ok()?;
    let mut buf = Vec::new();
    f.read_to_end(&mut buf).ok()?;
    let text = String::from_utf8_lossy(&buf);
    // The first line is cut when the tail starts mid-file.
    let lines = text.lines().skip(usize::from(len > TAIL));
    Some(tail_in(lines))
}

/// Same, over transcript lines.
pub fn tail_in<'a>(lines: impl Iterator<Item = &'a str>) -> Tail {
    let mut pending: Vec<(String, Activity)> = Vec::new();
    let mut said = HashMap::new();
    for line in lines {
        let calls = line.contains("\"tool_use\"");
        if !calls && !line.contains("\"tool_result\"") {
            continue;
        }
        let Ok(j) = serde_json::from_str::<Value>(line) else { continue };
        // Only the conversation itself: other lines (request copies, progress) repeat calls that already ended.
        let kind = j.get("type").and_then(Value::as_str);
        let since = j.get("timestamp").and_then(Value::as_str).and_then(iso_ms).unwrap_or(0);
        for b in j.pointer("/message/content").and_then(Value::as_array).into_iter().flatten() {
            match b.get("type").and_then(Value::as_str) {
                Some("tool_use") if kind == Some("assistant") => {
                    let (Some(id), Some(name)) = (str_of(b, "id"), str_of(b, "name")) else { continue };
                    let input = b.get("input").cloned().unwrap_or(Value::Null);
                    let detail = ["description", "command", "file_path", "pattern", "url", "query", "prompt", "title"]
                        .iter()
                        .find_map(|k| str_of(&input, k))
                        .map(|s| s.lines().next().unwrap_or_default().to_string())
                        .unwrap_or_default();
                    let tool = name.rsplit("__").next().unwrap_or(&name).to_string();
                    let command = (tool == "Bash").then(|| str_of(&input, "command")).flatten();
                    if let (Some(c), Some(_)) = (&command, str_of(&input, "description")) {
                        said.insert(c.trim().to_string(), detail.clone());
                    }
                    pending.push((id, Activity { tool, detail, command, since }));
                }
                Some("tool_result") if kind == Some("user") => {
                    if let Some(id) = b.get("tool_use_id").and_then(Value::as_str) {
                        pending.retain(|(p, _)| p != id);
                    }
                }
                _ => {}
            }
        }
    }
    Tail { now: pending.pop().map(|(_, a)| a), said }
}

/// "2026-11-07T20:15:03.123Z" → ms since the epoch (UTC only, which is what transcripts hold).
#[must_use]
pub fn iso_ms(s: &str) -> Option<u64> {
    let n = |r: Range<usize>| s.get(r)?.parse::<i64>().ok();
    let (y, m, d, hh, mm, ss) = (n(0..4)?, n(5..7)?, n(8..10)?, n(11..13)?, n(14..16)?, n(17..19)?);
    let ms = s.get(19..).filter(|r| r.starts_with('.')).map_or(0, |r| {
        let digits: String = r[1..].chars().take_while(char::is_ascii_digit).take(3).collect();
        format!("{digits:0<3}").parse::<i64>().unwrap_or(0)
    });
    // Days from the civil date (Howard Hinnant's algorithm).
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * ((m + 9) % 12) + 2) / 5 + d - 1;
    let days = era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719_468;
    u64::try_from(((days * 24 + hh) * 60 + mm) * 60_000 + ss * 1000 + ms).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timestamps() {
        assert_eq!(iso_ms("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(iso_ms("2026-11-07T20:15:03.123Z"), Some(1_794_082_503_123));
        assert_eq!(iso_ms("2024-02-29T12:00:00.5Z"), Some(1_709_208_000_500));
    }

    #[test]
    fn running_tool_is_the_last_without_result() {
        let lines = [
            r#"{"type":"assistant","timestamp":"2026-11-07T20:00:00Z","message":{"content":[{"type":"tool_use","id":"t1","name":"Read","input":{"file_path":"/src/a.rs"}}]}}"#,
            r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t1","content":"ok"}]}}"#,
            r#"{"type":"assistant","timestamp":"2026-11-07T20:00:05Z","message":{"content":[{"type":"text","text":"running tests"},{"type":"tool_use","id":"t2","name":"Bash","input":{"command":"npx vitest run","description":"Run the tests"}}]}}"#,
        ];
        let tail = tail_in(lines.into_iter());
        // a call that ended keeps what it said it was for: its command may still run in the background
        assert_eq!(tail.said.get("npx vitest run").map(String::as_str), Some("Run the tests"));
        // read again once the transcript has moved on: only a command still running keeps what it said
        let mut later = tail_in(lines[..2].iter().copied());
        later.keep_running(tail.clone(), &HashSet::from(["npx vitest run".to_string()]));
        assert_eq!(later.said.len(), 1);
        later = tail_in(lines[..2].iter().copied());
        later.keep_running(tail.clone(), &HashSet::new());
        assert!(later.said.is_empty());
        let a = tail.now.unwrap();
        assert_eq!((a.tool.as_str(), a.detail.as_str(), a.command.as_deref()), ("Bash", "Run the tests", Some("npx vitest run")));
        assert_eq!(a.since, iso_ms("2026-11-07T20:00:05Z").unwrap());
        assert!(tail_in(lines[..2].iter().copied()).now.is_none());
        // a copy of an ended call in another kind of line (no timestamp) is not a new call
        let copy = r#"{"type":"api-request-blob","message":{"content":[{"type":"tool_use","id":"t1","name":"Read","input":{}}]}}"#;
        assert!(tail_in([lines[0], lines[1], copy].into_iter()).now.is_none());
        let mcp = r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"t3","name":"mcp__browser__navigate","input":{"url":"https://example.com"}}]}}"#;
        assert_eq!(tail_in([mcp].into_iter()).now.unwrap().tool, "navigate");
    }

    #[test]
    fn projects() {
        assert_eq!(project_of("/home/me/src/app/.claude/worktrees/fix-x"), "app");
        assert_eq!(project_of("/home/me/src/app/.claude/worktrees/fix-x/crates/core"), "app");
        assert_eq!(project_of("/home/me/src/app/"), "app");
        assert_eq!(project_of(r"C:\Users\me\src\app"), "app");
        assert_eq!((project_of("?"), project_of("/"), project_of("")), ("?".into(), String::new(), String::new()));
    }

    #[test]
    fn a_folder_of_pitwall_belongs_to_its_product() {
        let data = "/Users/me/Library/Application Support/pitwall";
        for folder in ["worktrees/shop/issue-12", "products/shop/worktrees/shop/issue-12", "projects/shop/worktrees/shop/issue-12"] {
            for inside in ["", "/", "/crates/core", "/.claude/worktrees/fix-x"] {
                assert_eq!(project_of(&format!("{data}/{folder}{inside}")), "shop", "{folder}{inside}");
            }
        }
        for run in ["runs/0c7cadea/code", "runs/0c7cadea/code/src", "runs/0c7cadea/shots"] {
            assert_eq!(project_of(&format!("{data}/products/shop/{run}")), "shop");
            assert_eq!(project_of(&format!("{data}/projects/shop/{run}")), "shop");
            assert_eq!(project_of(&format!("{data}/{run}")), "pitwall");
        }
        assert_eq!(project_of(r"C:\Users\me\AppData\Roaming\pitwall\worktrees\shop\issue-12"), "shop");
        assert_eq!(project_of(r"C:\Users\me\AppData\Roaming\pitwall\products\shop\worktrees\shop\issue-12\src"), "shop");
        // pitwall's own repository, and a folder of worktrees that is not pitwall's, are named as any other folder
        assert_eq!(project_of("/home/me/src/pitwall"), "pitwall");
        assert_eq!(project_of("/home/me/worktrees/shop/issue-12"), "issue-12");
    }

    #[test]
    fn a_folder_inside_a_worktree_counts_as_that_worktree() {
        let data = "/Users/me/Library/Application Support/pitwall";
        for worktree in [
            format!("{data}/worktrees/shop/issue-12"),
            format!("{data}/products/shop/worktrees/api/issue-12"),
            format!("{data}/products/shop/worktrees/api/issue-12/.claude/worktrees/fix-x"),
            "/home/me/src/app/.claude/worktrees/fix-x".into(),
        ] {
            for inside in ["", "/", "/crates/core"] {
                assert_eq!(worktree_of(&format!("{worktree}{inside}")).as_deref(), Some(worktree.as_str()), "{worktree}{inside}");
            }
        }
        for folder in ["/home/me/src/app", "/home/me/worktrees/shop", "?", "", &format!("{data}/products/shop/runs/0c7cadea/code")] {
            assert_eq!(worktree_of(folder), None, "{folder}");
        }
    }

    #[test]
    fn a_session_on_another_machine_does_not_run_here() {
        let session = |id: &str, ssh: Option<&str>| DesktopSession {
            id: format!("local_{id}"),
            cli: Some(id.into()),
            cwd: Some("/home/me/src/app".into()),
            ssh: ssh.map(str::to_string),
            ..Default::default()
        };
        let found = merge(&[session("there", Some("vps")), session("here", None)], &[], 0);
        assert_eq!(found.iter().map(|s| (s.id.as_str(), s.project.as_str())).collect::<Vec<_>>(), [("here", "app")]);
    }

    #[test]
    fn a_worktree_belongs_to_its_clone_even_once_deleted() {
        let root = std::env::temp_dir().join(format!("asterism-worktree-test-{}", std::process::id()));
        let folder = |path: &str, git: Option<String>| {
            let dir = root.join(path);
            fs::create_dir_all(&dir).unwrap();
            if let Some(leads_to) = git {
                fs::write(dir.join(".git"), format!("gitdir: {leads_to}\n")).unwrap();
            }
            dir.to_str().unwrap().to_string()
        };
        let of = |clone: &str, name: &str| Some(root.join(clone).join(".git/worktrees").join(name).to_str().unwrap().to_string());
        for clone in ["src/shop-web", "src/api"] {
            fs::create_dir_all(root.join(clone).join(".git")).unwrap();
        }
        let first = folder("pitwall/worktrees/shop/issue-42", of("src/shop-web", "issue-42"));
        // the second repository of the same product
        let second = folder("pitwall/worktrees/shop/api-issue-7", of("src/api", "api-issue-7"));
        let inside = folder("pitwall/worktrees/shop/api-issue-7/src/routes", None);
        let submodule = folder("pitwall/worktrees/shop/api-issue-7/vendor/lib", Some("../../../../../../src/api/.git/modules/lib".into()));
        let review = folder("pitwall/products/shop/runs/0c7cadea/code", of("src/api", "code"));
        let shots = folder("pitwall/products/shop/runs/0c7cadea/shots", None);
        let beside = folder("src/api-worktrees/fix-x", Some("../../api/.git/worktrees/fix-x".into()));
        let relative = folder("src/api/.claude/worktrees/fix-y", Some("../../../.git/worktrees/fix-y".into()));
        let plain = folder("src/api/vendor/lib", Some("../../.git/modules/lib".into()));
        let expected = [
            (&first, "shop-web"),
            (&second, "api"),
            (&inside, "api"),
            (&submodule, "api"),
            (&review, "api"),
            (&shots, "shop"),
            (&beside, "api"),
            (&relative, "api"),
            (&plain, "lib"),
        ];
        let mut seen = Projects::default();
        for (folder, project) in expected {
            assert_eq!(seen.name(folder), project, "{folder}");
        }
        let deep = folder("src/api-worktrees/fix-x/src/routes", None);
        assert_eq!((seen.name(&deep), seen.worktree(&deep)), ("api".into(), Some(beside.clone())));
        assert_eq!((seen.worktree(&submodule), seen.worktree(&review)), (Some(second.clone()), Some(review.clone())));
        assert_eq!((seen.worktree(&shots), seen.worktree(&plain)), (None, None));

        fs::remove_dir_all(&root).unwrap();
        // the next launch, which may ask before it has read what the last one saved
        let mut later = Projects::default();
        assert_eq!((later.name(&second), later.name(&review), later.name(&beside)), ("shop".into(), "shop".into(), "fix-x".into()));
        later.remember(seen.by_git.clone());
        for (folder, project) in expected {
            assert_eq!((seen.name(folder), later.name(folder)), (project.into(), project.into()), "{folder}");
        }
        assert_eq!((later.worktree(&deep), later.worktree(&beside)), (Some(beside.clone()), Some(beside)));
    }
    /// Folders named together share what the disk said of their parents, for a moment: later ones are looked at again.
    #[test]
    fn folders_named_together_are_named_as_each_alone() {
        let root = std::env::temp_dir().join(format!("asterism-together-test-{}", std::process::id()));
        let at = |path: &str| root.join(path).to_str().unwrap().to_string();
        for dir in ["app/.git", "w/one/src", "w/one/clone/.git", "w/odd/.git"] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        fs::write(root.join("w/one/.git"), format!("gitdir: {}\n", at("app/.git/worktrees/one"))).unwrap();
        fs::write(root.join("w/one/file"), "").unwrap();
        // Parents after and before what they hold, and folders that are not there, under one that is or is not.
        let folders =
            ["w/one/gone/x/y", "w/one/src", "w/one/clone/gone", "w/one", "w/one/file/x", "w/odd", "app/src", "no/a/b", "no/a", "no"];
        let mut together = Projects::default();
        for f in folders.map(at) {
            assert_eq!(together.name(&f), Projects::default().name(&f), "{f}");
        }
        assert_eq!(folders.map(|f| together.name(&at(f))), ["app", "app", "gone", "app", "app", "odd", "src", "b", "a", "no"]);

        // A worktree made where nothing was a moment ago.
        fs::create_dir_all(root.join("no/two")).unwrap();
        fs::write(root.join("no/two/.git"), format!("gitdir: {}\n", at("app/.git/worktrees/two"))).unwrap();
        together.looked_at = Instant::now().checked_sub(LOOKED_FOR * 2);
        assert_eq!((together.name(&at("no/two")), together.worktree(&at("no/two"))), ("app".into(), Some(at("no/two"))));
        fs::remove_dir_all(&root).unwrap();
    }
}
