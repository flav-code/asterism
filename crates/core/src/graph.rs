//! The session map: every session (desktop, terminal, subagent, or only named by a message), who started or forked
//! whom, and every message they sent each other. Plus token usage over every transcript, read in the background.
use crate::attribute::norm_path;
use crate::desktop::{DesktopSession, DesktopStore};
use crate::host::{HostSampler, Proc};
use crate::running::{self, StartedBy};
use crate::sessions::{self, Place};
use crate::text;
use crate::threads;
use crate::transcripts::{Move, SavedTranscripts, Sent, Transcript, Transcripts, ms};
use crate::usage::{self, Biggest, DayKey, Prices, Totals, Usage};
use rust_i18n::t;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use serde_json::value::RawValue;
use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Before the full scan is done, transcripts of sessions idle for longer than this are not read.
const SCAN_DAYS: u64 = 14;
/// Transcripts read per call while the full scan runs, newest first.
/// Bytes of transcripts read per build until all were read once: little for the first build, so the map shows
/// within a fraction of a second, then more each build.
const FIRST_READ: u64 = 8 << 20;
const READ_BUDGET: u64 = 96 << 20;
/// How long `follow` reads on between two maps, until all was read once.
pub const MAP_EVERY: Duration = Duration::from_millis(300);
/// How long it waits between two maps after that, or reads a history of format 1 again: the map is whole, and to make it
/// lists every file again.
const STEP_EVERY: Duration = Duration::from_secs(2);
/// How old an agent process must be to count without a registry file: a session writes its own as it starts, and a
/// `claude --version` is over by then.
const UNLISTED_AFTER_MS: u64 = 4000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum NodeKind {
    Desktop,
    Cli,
    Agent,
    /// Named by a message, nowhere else.
    Ghost,
    /// On another machine.
    Remote,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PrView {
    pub n: u64,
    pub url: String,
    pub state: String,
    pub repo: String,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Tok {
    pub o: u64,
    pub t: u64,
    pub usd: f64,
}

impl Tok {
    fn add(self, t: &Totals) -> Tok {
        Tok { o: self.o + t.o, t: self.t + t.all(), usd: self.usd + t.usd }
    }
    fn plus(self, t: Tok) -> Tok {
        Tok { o: self.o + t.o, t: self.t + t.t, usd: self.usd + t.usd }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Node {
    pub id: String,
    pub kind: NodeKind,
    pub title: String,
    pub project: String,
    pub cwd: Option<String>,
    /// The folder of the worktree it works in, when it does.
    #[serde(default)]
    pub worktree: Option<String>,
    /// The issue it works on, for demo mode only: its made-up title names none.
    #[serde(skip)]
    pub issue: Option<String>,
    pub created_at: u64,
    pub last_at: u64,
    pub archived: bool,
    pub live: bool,
    /// busy, idle, offline (closed), done (a finished subagent), remote, gone.
    pub status: String,
    /// When a live session's status last changed, in ms (0: unknown).
    pub status_at: u64,
    pub model: Option<String>,
    pub profile: Option<String>,
    pub branch: Option<String>,
    pub turns: u64,
    pub scheduled: bool,
    pub prs: Vec<PrView>,
    /// A subagent's session.
    pub parent: Option<String>,
    pub agent_type: Option<String>,
    pub now: Option<Move>,
    pub tok: Option<Tok>,
    pub pid: Option<u32>,
    /// The machine it runs on, as named in the settings; empty for this computer.
    #[serde(default)]
    pub machine: String,
    /// What started it, for a session that runs; none from a machine whose Asterism does not say it yet.
    #[serde(default)]
    pub started_by: Option<StartedBy>,
}

impl Node {
    /// A session that runs now. Subagents are none: they run inside their session's process.
    #[must_use]
    pub fn runs(&self) -> bool {
        self.live && matches!(self.kind, NodeKind::Desktop | NodeKind::Cli)
    }

    /// One that runs on this computer: what the header and the panel count.
    #[must_use]
    pub fn runs_here(&self) -> bool {
        self.runs() && self.machine.is_empty()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EdgeKind {
    Spawn,
    Fork,
    Agent,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Edge {
    pub from: String,
    pub to: String,
    pub kind: EdgeKind,
    pub at: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MsgKind {
    Message,
    /// A session reporting back to the one that started it.
    Report,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Msg {
    pub id: String,
    pub from: String,
    pub to: String,
    pub ts: u64,
    pub summary: String,
    pub text: String,
    pub ok: Option<bool>,
    pub note: String,
    pub kind: MsgKind,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Graph {
    pub at: u64,
    pub nodes: Vec<Node>,
    pub edges: Vec<Edge>,
    pub messages: Vec<Msg>,
}

impl Graph {
    /// Whether both show the same: everything but when they were made.
    fn same(&self, other: &Graph) -> bool {
        self.nodes == other.nodes && self.edges == other.edges && self.messages == other.messages
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
/// A day's (or an hour's) totals of one model.
pub struct DayRow {
    /// The local day, "YYYY-MM-DD", or hour, "YYYY-MM-DDTHH".
    pub d: String,
    pub model: String,
    #[serde(deserialize_with = "fam_of")]
    pub fam: Family,
    pub agent: bool,
    pub t: Totals,
    /// What the cache reads would have cost as plain input.
    pub saved: f64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SessionUsage {
    pub id: String,
    pub title: String,
    pub project: String,
    pub kind: NodeKind,
    /// Day → [output tokens, $, all tokens, $ spent by its subagents].
    pub days: BTreeMap<String, [f64; 4]>,
    /// Hour → the same, for the last two days only: enough for "today" and "the last 24 hours", and every hour of
    /// every session would make the usage sent by another machine much bigger.
    #[serde(default)]
    pub hours: BTreeMap<String, [f64; 4]>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct UsageView {
    /// Every transcript has been read once.
    pub ready: bool,
    pub scanned: usize,
    pub total: usize,
    /// Bytes of transcripts read so far, of all there are: how far the first reading is.
    pub read_bytes: u64,
    pub total_bytes: u64,
    pub first: u64,
    pub biggest: Option<Biggest>,
    pub days: Vec<DayRow>,
    /// The same, per hour.
    pub hours: Vec<DayRow>,
    /// (minute start in ms, totals), the last two hours.
    pub minutes: Vec<(u64, Totals)>,
    pub sessions: Vec<SessionUsage>,
    pub tools: Vec<(String, u64)>,
    pub unpriced: Vec<(String, u64)>,
    /// The day of the prices the dollars were counted with, "YYYY-MM-DD".
    #[serde(default)]
    pub prices_date: String,
}

/// A model family's name. An alias, not `&'static str` written out: serde would then want to borrow it from the JSON.
pub type Family = &'static str;

/// A model family read back from JSON, as one of the names `family` gives.
pub(crate) fn fam_of<'de, D: serde::Deserializer<'de>>(d: D) -> Result<&'static str, D::Error> {
    let s = String::deserialize(d)?;
    Ok(["Fable", "Opus", "Sonnet", "Haiku"].into_iter().find(|f| *f == s).unwrap_or("Other"))
}

/// `to` shapes: `local_<uuid>`, `uds:<socket>`, `bridge:<id>`, `a<16 hex>` (a subagent), `<title>` or `<title> [hex6]`.
#[must_use]
pub fn resolve_target(to: &str, by_socket: &HashMap<String, String>, by_title: &HashMap<String, String>) -> Option<String> {
    let hex = |s: &str| s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    if let Some(rest) = to.strip_prefix("local_")
        && rest.len() == 36
        && rest.bytes().all(|b| b == b'-' || b.is_ascii_hexdigit())
    {
        return Some(to.to_string());
    }
    if let Some(socket) = to.strip_prefix("uds:") {
        return by_socket.get(socket).cloned();
    }
    if to.starts_with("bridge:") {
        return by_socket.get(to).cloned();
    }
    if to.len() == 17 && to.starts_with('a') && hex(&to[1..]) {
        return Some(format!("agent:{to}"));
    }
    by_title.get(&title_key(to)).cloned()
}

/// A title as messages name it: without a trailing " [hex6]", trimmed, lowercase.
fn title_key(t: &str) -> String {
    let t = t.trim();
    let t = match t.rsplit_once(" [") {
        Some((head, tail)) if tail.len() == 7 && tail.ends_with(']') && tail[..6].bytes().all(|b| b.is_ascii_hexdigit()) => head,
        _ => t,
    };
    t.trim().to_lowercase()
}

fn entries(path: &Path) -> impl Iterator<Item = PathBuf> {
    fs::read_dir(path).into_iter().flatten().flatten().map(|e| e.path())
}

/// A live-session registry entry (`~/.claude/sessions/<pid>.json`); the file may outlive its process.
struct Registered {
    pid: u32,
    session: String,
    cwd: Option<String>,
    started: u64,
    updated: u64,
    status: Option<String>,
    status_at: u64,
    host: Option<String>,
    entrypoint: Option<String>,
    names: Vec<String>,
    socket: Option<String>,
    bridge: Option<String>,
}

fn registry(home: &Path) -> Vec<Registered> {
    entries(&home.join(".claude/sessions"))
        .filter_map(|f| serde_json::from_slice::<Value>(&fs::read(f).ok()?).ok())
        .filter_map(|r| {
            let s = |k: &str| r.get(k).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string);
            let u = |k: &str| r.get(k).and_then(Value::as_u64).unwrap_or(0);
            let former = r.get("formerNames").and_then(Value::as_array).into_iter().flatten();
            let names =
                s("name").into_iter().chain(former.filter_map(|f| f.get("name").unwrap_or(f).as_str().map(str::to_string))).collect();
            Some(Registered {
                pid: u32::try_from(r.get("pid")?.as_u64()?).ok()?,
                session: s("sessionId")?,
                cwd: s("cwd"),
                started: u("startedAt"),
                updated: u("updatedAt"),
                status: s("status"),
                status_at: u("statusUpdatedAt"),
                host: s("hostSessionId"),
                entrypoint: s("entrypoint"),
                names,
                socket: s("messagingSocketPath"),
                bridge: s("bridgeSessionId"),
            })
        })
        .collect()
}

/// A subagent of a transcript, by its files: `<transcript>/subagents/agent-<id>.meta.json` and `.jsonl`, or, when a
/// workflow started it, `<transcript>/subagents/workflows/<run>/agent-<id>.jsonl`.
#[derive(Default)]
struct Subagent {
    /// None while it has no meta file, and for a workflow's: it is not on the map then, only its tokens are.
    meta: Option<Meta>,
    transcript: Option<PathBuf>,
}

/// What a subagent's meta file said when it was last parsed: again only when its date or size changes.
#[derive(Clone)]
struct Meta {
    modified: Option<SystemTime>,
    size: u64,
    created: u64,
    title: Option<String>,
    agent_type: Option<String>,
}

impl Meta {
    /// None when the file can't be read: the next build tries again.
    fn parse(path: &Path, md: &fs::Metadata) -> Option<Meta> {
        let m: Value = serde_json::from_slice(&fs::read(path).ok()?).unwrap_or_default();
        let s = |k: &str| m.get(k).and_then(Value::as_str).map(str::to_string);
        Some(Meta {
            modified: md.modified().ok(),
            size: md.len(),
            created: ms(md.created().or_else(|_| md.modified()).ok()),
            title: s("description"),
            agent_type: s("agentType"),
        })
    }
}

/// What the file system says of an entry of a project's folder: the transcripts there and the subagents, `known` being
/// those of the last time. It is a transcript, or the folder of a session, named after its transcript.
fn look_at(f: &Path, known: Option<&BTreeMap<String, Subagent>>) -> (Vec<(PathBuf, fs::Metadata)>, BTreeMap<String, Subagent>) {
    let is_transcript = |f: &Path| f.extension().is_some_and(|e| e == "jsonl");
    let (mut files, mut agents) = (Vec::new(), BTreeMap::<String, Subagent>::new());
    if is_transcript(f) {
        files.extend(fs::metadata(f).ok().map(|md| (f.to_path_buf(), md)));
        return (files, agents);
    }
    for a in entries(&f.join("subagents")) {
        let id = |end: &str| Some(a.file_name()?.to_str()?.strip_prefix("agent-")?.strip_suffix(end)?.to_string());
        if is_transcript(&a) {
            let Ok(md) = fs::metadata(&a) else { continue };
            if let Some(id) = id(".jsonl") {
                agents.entry(id).or_default().transcript = Some(a.clone());
            }
            files.push((a, md));
        } else if let (Some(id), Ok(md)) = (id(".meta.json"), fs::metadata(&a)) {
            let same = |m: &&Meta| m.modified == md.modified().ok() && m.size == md.len();
            let meta = known.and_then(|k| k.get(&id)?.meta.as_ref()).filter(same).cloned().or_else(|| Meta::parse(&a, &md));
            agents.entry(id).or_default().meta = meta;
        }
    }
    for a in entries(&f.join("subagents/workflows")).flat_map(|run| entries(&run).collect::<Vec<_>>()) {
        // Not the journal.jsonl next to them, nor their meta files: they are not drawn.
        let Some(id) = a.file_name().and_then(|n| n.to_str()?.strip_prefix("agent-")?.strip_suffix(".jsonl")) else { continue };
        let Ok(md) = fs::metadata(&a) else { continue };
        agents.entry(id.to_string()).or_default().transcript = Some(a.clone());
        files.push((a, md));
    }
    (files, agents)
}

fn node(id: &str, kind: NodeKind, title: &str, project: &str) -> Node {
    Node {
        machine: String::new(),
        id: id.into(),
        kind,
        title: title.into(),
        project: project.into(),
        cwd: None,
        worktree: None,
        issue: None,
        created_at: 0,
        last_at: 0,
        archived: false,
        live: false,
        status: "offline".into(),
        status_at: 0,
        model: None,
        profile: None,
        branch: None,
        turns: 0,
        scheduled: false,
        prs: Vec::new(),
        parent: None,
        agent_type: None,
        now: None,
        tok: None,
        pid: None,
        started_by: None,
    }
}

/// Builds the map and keeps token usage up to date. Keep one and call `build` at a steady pace: transcripts are read
/// from where they stopped, and the full history is read in steps between calls.
#[derive(Default)]
pub struct Visualizer {
    pub transcripts: Transcripts,
    pub usage: Usage,
    /// Every transcript (main and subagent), in the order the full scan reads them: those of the first map's open and
    /// recent sessions, then the others, newest first.
    all: Vec<PathBuf>,
    scanned: usize,
    ready: bool,
    /// Transcript id → path, for the main transcripts, in the same order at each build.
    index: BTreeMap<String, PathBuf>,
    /// The subagents of each session, by the session's folder (its transcript's path without `.jsonl`) then by id.
    agents: HashMap<PathBuf, BTreeMap<String, Subagent>>,
    /// The transcripts of the sessions that the desktop app or the registry names, until all were read once.
    named: HashSet<String>,
    /// The last map: who each transcript belongs to, for usage per session.
    cli_to_node: HashMap<String, String>,
    builds: u64,
    /// The size of every transcript, measured until all were read once.
    total_bytes: u64,
    titles: HashMap<String, Titled>,
}

/// What a session of the last map is called, for the usage per session.
#[derive(Clone)]
struct Titled {
    title: String,
    project: String,
    kind: NodeKind,
}

/// How the history is read and counted, as a number kept with it. Raise it when a change makes what is saved wrong or
/// incomplete: what `transcripts.rs` or `usage.rs` read, count or keep. Not for new prices: `Follower::reprice` sees to
/// them. A file with a number that `restore` does not take is read again, and what came from transcripts that are gone is
/// lost: complete the older ones there when that can be done. Format 1 lacks what each reply spent
/// (`FileTotals::spent`), which `Follower::reprice` reads again when it needs it.
const HISTORY_FORMAT: u32 = 2;

/// What a `Visualizer` read, as it is kept on disk.
#[derive(Serialize)]
struct Save<'a> {
    format: u32,
    worktrees: HashMap<String, String>,
    #[serde(skip_serializing_if = "HashMap::is_empty")]
    places: HashMap<String, Place>,
    transcripts: &'a Transcripts,
    usage: &'a Usage,
}

/// What git said of the worktrees, which may be deleted since, and what other machines said of their sessions, which may
/// be closed since: a `Save` of any format has them.
#[derive(Deserialize)]
struct SavedByAny {
    #[serde(default)]
    worktrees: HashMap<String, String>,
    #[serde(default)]
    places: HashMap<String, Place>,
}

/// A `Save` read back, its long parts only cut out, to be parsed when `restore` takes its format. All are cut out at once:
/// to go through a large history a second time takes as long as to parse it on several threads.
#[derive(Deserialize)]
struct Saved<'a> {
    format: Option<u32>,
    /// The app's, up to 0.1.25, which had no format number.
    version: Option<String>,
    #[serde(default)]
    worktrees: HashMap<String, String>,
    #[serde(default)]
    places: HashMap<String, Place>,
    #[serde(borrow)]
    transcripts: Option<SavedTranscripts<'a>>,
    #[serde(borrow)]
    usage: Option<HashMap<&'a str, &'a RawValue>>,
}

impl Visualizer {
    /// Keeps what was read so far in `path`, so that the next launch reads only what the transcripts gained since.
    /// False when it could not be written, which costs only that next read.
    pub fn save(&self, path: &Path) -> bool {
        let tmp = path.with_extension("tmp");
        let (worktrees, places) = (sessions::worktrees(), sessions::places());
        let save = Save { format: HISTORY_FORMAT, worktrees, places, transcripts: &self.transcripts, usage: &self.usage };
        let written = fs::File::create(&tmp).ok().and_then(|f| {
            let mut out = std::io::BufWriter::new(f);
            serde_json::to_writer(&mut out, &save).ok()?;
            out.flush().ok()
        });
        // Renamed once whole: a launch never finds half a file.
        written.is_some() && fs::rename(&tmp, path).is_ok()
    }

    /// A visualizer that already knows what `save` kept in `path`. It starts from nothing instead when there is no
    /// such file or when it has a format it does not know. A transcript that is gone keeps what it counted: those tokens
    /// were spent. Gone without a counted reply, it is forgotten: sessions that never answered come and go all day.
    #[must_use]
    pub fn restore(path: &Path) -> Visualizer {
        let bytes = fs::read(path).unwrap_or_default();
        let Ok(saved) = serde_json::from_slice::<Saved>(&bytes) else {
            if let Ok(any) = serde_json::from_slice::<SavedByAny>(&bytes) {
                sessions::remember_worktrees(any.worktrees);
                sessions::remember_places(any.places);
            }
            return Visualizer::default();
        };
        sessions::remember_worktrees(saved.worktrees);
        sessions::remember_places(saved.places);
        // 0.1.25 counted as format 1 does.
        let format = saved.format.or((saved.version.as_deref() == Some("0.1.25")).then_some(1));
        if !matches!(format, Some(1 | HISTORY_FORMAT)) {
            return Visualizer::default();
        }
        // Both are long to parse on a large history.
        let (transcripts, usage) = std::thread::scope(|s| {
            let usage = s.spawn(|| Usage::restore(saved.usage?));
            let mut transcripts = saved.transcripts.and_then(Transcripts::restore);
            if let Some(t) = &mut transcripts {
                t.files.retain(|f, t| t.tokens.total.n > 0 || f.exists());
            }
            (transcripts, usage.join().ok().flatten())
        });
        let (Some(transcripts), Some(usage)) = (transcripts, usage) else { return Visualizer::default() };
        Visualizer { transcripts, usage, ..Default::default() }
    }

    /// Every transcript there is, and the subagents of each session. The file system is asked about each file here,
    /// once per build, and a meta file is opened only when it changed. While the full scan runs, the first list stays.
    fn list(&mut self, home: &Path) {
        if !self.ready && !self.all.is_empty() {
            return;
        }
        let (mut all, mut bytes, before) = (Vec::with_capacity(self.all.len()), 0, std::mem::take(&mut self.agents));
        self.index.clear();
        // The first map waits for tens of thousands of looks at the disk: several threads take them in less time. Later
        // ones do not: threads get in each other's way there, and a step every 2 s would use three times the processor.
        let threads = if self.ready { 1 } else { threads::most() };
        let projects: Vec<PathBuf> = entries(&home.join(".claude/projects")).collect();
        let found = threads::each(threads, &projects, |dir| entries(dir).collect::<Vec<_>>()).concat();
        let looked = threads::each(threads, &found, |f| look_at(f, before.get(f)));
        for (f, (files, agents)) in found.into_iter().zip(looked) {
            for (path, md) in files {
                self.transcripts.look(&path, &md);
                bytes += md.len();
                if path == f
                    && let Some(stem) = f.file_stem().and_then(|s| s.to_str())
                {
                    self.index.insert(stem.to_string(), f.clone());
                }
                all.push(path);
            }
            if !agents.is_empty() {
                self.agents.insert(f, agents);
            }
        }
        if !self.ready {
            all.sort_by_cached_key(|f| Reverse(self.transcripts.files[f].modified));
            self.total_bytes = bytes;
        }
        self.all = all;
    }

    /// One step of reading every transcript: the first pass within `budget`, then every file again for what it gained.
    fn full_scan_step(&mut self, now_ms: u64, budget: &mut u64) {
        let from = if self.ready { 0 } else { self.scanned };
        self.scanned = from + self.transcripts.read(&self.all[from..], &mut self.usage, now_ms, budget);
        self.ready = self.scanned >= self.all.len();
        self.usage.trim_minutes(now_ms);
        if self.ready || self.builds == 0 {
            return;
        }
        // The recent closed sessions this step found are on the map from now on: their subagents are read next.
        let cutoff = now_ms.saturating_sub(SCAN_DAYS * 86_400_000);
        let mut found: Vec<(Reverse<u64>, &str, &PathBuf)> = self.all[from..=self.scanned]
            .iter()
            .filter_map(|f| {
                let (id, st) = (f.file_stem()?.to_str()?, self.transcripts.files.get(f)?);
                let (last_at, closed) = (st.modified.max(st.started), self.index.get(id) == Some(f) && !self.named.contains(id));
                let shown = closed && st.last.is_some() && st.entrypoint.as_deref() != Some("claude-desktop");
                (shown && last_at >= cutoff).then_some((Reverse(last_at), id, f))
            })
            .collect();
        found.sort();
        let found: Vec<PathBuf> = found.into_iter().map(|(.., f)| f.clone()).collect();
        self.read_first(&found);
    }

    /// Puts these transcripts and their subagents', in this order, before the others the full scan still has to read.
    fn read_first(&mut self, paths: &[PathBuf]) {
        let mut rank: HashMap<&PathBuf, usize> = HashMap::new();
        for path in paths {
            let agents = self.agents.get(&path.with_extension("")).into_iter().flat_map(BTreeMap::values);
            for f in std::iter::once(path).chain(agents.filter_map(|a| a.transcript.as_ref())) {
                if self.transcripts.files.get(f).is_some_and(|t| !t.complete()) {
                    let next = rank.len();
                    rank.entry(f).or_insert(next);
                }
            }
        }
        if !rank.is_empty() {
            self.all[self.scanned..].sort_by_cached_key(|f| rank.get(f).copied().unwrap_or(usize::MAX));
        }
    }

    /// Goes on with the full scan for `time`, or to its end, once a first map was built. It makes no map: that takes
    /// time too, and a few a second are enough.
    pub fn read_on(&mut self, now_ms: u64, time: Duration) {
        let end = Instant::now() + time;
        while !self.ready && Instant::now() < end {
            self.full_scan_step(now_ms, &mut { READ_BUDGET });
        }
    }

    /// The transcript of a session, as far as it was read.
    fn transcript(&self, session: &str) -> Option<&Transcript> {
        self.transcripts.files.get(self.index.get(session)?)
    }

    /// The session of an agent process the registry does not list: the one its command line names, else the one whose
    /// transcript began in its folder just after it started. `taken` says which sessions already have a process.
    fn session_of(&self, p: &Proc, taken: impl Fn(&str) -> bool) -> Option<String> {
        if let Some(id) = text::resume_of(&p.cmd).filter(|_| !p.cmd.contains("--fork-session")) {
            return Some(id.to_string()).filter(|id| !taken(id));
        }
        let (from, folder) = (p.start * 1000, norm_path(p.cwd.as_deref()?));
        self.index
            .keys()
            .filter_map(|id| Some((id, self.transcript(id)?)))
            .filter(|(_, t)| (from..from + 300_000).contains(&t.started) && t.cwd.as_deref().is_some_and(|c| norm_path(c) == folder))
            .filter(|(id, _)| !taken(id))
            .min_by_key(|(_, t)| t.started)
            .map(|(id, _)| id.clone())
    }

    /// The map now: a node per session and subagent, the edges between them and their messages. `procs` are the
    /// processes of this machine: they say which sessions run.
    pub fn build(&mut self, home: &Path, desktop: &[DesktopSession], procs: &[Proc], now_ms: u64) -> Graph {
        self.list(home);
        // Once all was read, what the files gained since is read first: a new session is on this map already.
        let ready = self.ready;
        if ready {
            self.full_scan_step(now_ms, &mut { u64::MAX });
        }
        let mut nodes: HashMap<String, Node> = HashMap::new();
        let mut order: Vec<String> = Vec::new();
        let mut edges: Vec<Edge> = Vec::new();
        let mut reports: Vec<Msg> = Vec::new();
        let mut cli: HashMap<String, Vec<String>> = HashMap::new(); // node → its transcript ids, each once
        let mut titles: HashMap<String, Vec<String>> = HashMap::new();
        let mut cli_to_node: HashMap<String, String> = HashMap::new();
        let mut by_socket: HashMap<String, String> = HashMap::new();
        // Read once per build: the check below compares with the same text the node was given.
        let (untitled, cli_title) = (t!("core.untitled_session"), t!("core.cli_session"));

        for d in desktop {
            let mut n = node(&d.id, NodeKind::Desktop, if d.title.is_empty() { &untitled } else { &d.title }, "");
            let project_of = if d.ssh.is_some() { sessions::project_in_path } else { sessions::project_of };
            n.project = project_of(d.origin_cwd.as_deref().or(d.cwd.as_deref()).unwrap_or("?"));
            (n.cwd, n.created_at, n.last_at, n.archived) = (d.cwd.clone(), d.created_at, d.last_activity_at, d.archived);
            n.machine = d.ssh.clone().unwrap_or_default();
            n.worktree = d.worktree.clone();
            (n.model, n.profile, n.branch, n.turns, n.scheduled) =
                (d.model.clone(), Some(d.profile.clone()), d.branch.clone(), d.turns, d.scheduled);
            n.prs = d.prs.iter().map(|p| PrView { n: p.n, url: p.url.clone(), state: p.state.clone(), repo: p.repo.clone() }).collect();
            let mut ids: Vec<String> = Vec::new();
            for c in d.cli.iter().chain(&d.prior_cli) {
                if !ids.contains(c) {
                    ids.push(c.clone());
                }
                cli_to_node.insert(c.clone(), d.id.clone());
            }
            cli.insert(d.id.clone(), ids);
            titles.insert(d.id.clone(), std::iter::once(d.title.clone()).chain(d.previous_titles.iter().cloned()).collect());
            for b in &d.bridges {
                by_socket.insert(format!("bridge:{b}"), d.id.clone());
            }
            if let Some(from) = &d.spawned_from {
                edges.push(Edge { from: from.clone(), to: d.id.clone(), kind: EdgeKind::Spawn, at: d.created_at });
            }
            if let Some(from) = &d.forked_from {
                edges.push(Edge { from: from.clone(), to: d.id.clone(), kind: EdgeKind::Fork, at: d.created_at });
            }
            for note in &d.notes {
                reports.push(Msg {
                    // The note's key is shared by notes from several sessions (a batch): the sender and time make it unique.
                    id: format!("r:{}:{}:{}:{}", d.id, note.from, note.key, note.at),
                    from: note.from.clone(),
                    to: d.id.clone(),
                    ts: note.at,
                    summary: note.title.clone(),
                    text: note.text.clone(),
                    ok: None,
                    note: String::new(),
                    kind: MsgKind::Report,
                });
            }
            order.push(d.id.clone());
            nodes.insert(d.id.clone(), n);
        }

        let registry = registry(home);
        let (listed, mut unlisted): (Vec<_>, Vec<_>) =
            running::agents(procs, &registry.iter().map(|r| (r.pid, r.started)).collect()).into_iter().partition(|(_, listed)| *listed);
        let listed: HashMap<u32, &Proc> = listed.into_iter().map(|(p, _)| (p.pid, p)).collect();
        for r in registry {
            let runs = listed.get(&r.pid).map(|p| {
                let said = r.entrypoint.clone().or_else(|| self.transcript(&r.session)?.entrypoint.clone());
                running::started_by(said.as_deref().or(r.host.as_deref().map(|_| "claude-desktop")), p.prints)
            });
            // Started by a desktop app: its session's id. Where that app doesn't run (a server it reaches over SSH),
            // the same id still names it, so the computer that shows both maps sees one session. A print mode run is
            // never the app's: it is a session of its own, whatever its shell inherited.
            let id = r
                .host
                .clone()
                .filter(|h| runs != Some(StartedBy::Print) && (nodes.contains_key(h) || desktop.is_empty()))
                .unwrap_or_else(|| format!("cli:{}", r.session));
            let n = nodes.entry(id.clone()).or_insert_with(|| {
                order.push(id.clone());
                let mut n = node(
                    &id,
                    NodeKind::Cli,
                    r.names.first().map_or(&*cli_title, String::as_str),
                    &sessions::project_of(r.cwd.as_deref().unwrap_or("?")),
                );
                (n.cwd, n.created_at, n.last_at) = (r.cwd.clone(), r.started, r.updated);
                n
            });
            titles.entry(id.clone()).or_default().extend(r.names.iter().cloned());
            // The desktop file names it too while the session is open.
            let ids = cli.entry(id.clone()).or_default();
            if !ids.contains(&r.session) {
                ids.push(r.session.clone());
            }
            cli_to_node.insert(r.session.clone(), id.clone());
            if let Some(b) = &r.bridge {
                by_socket.insert(format!("bridge:{b}"), id.clone());
            }
            if let Some(s) = &r.socket {
                by_socket.insert(s.clone(), id.clone());
            }
            if runs.is_some() {
                (n.live, n.started_by) = (true, runs);
                n.status = r.status.clone().unwrap_or_else(|| "idle".into());
                n.status_at = r.status_at;
                n.pid = Some(r.pid);
                n.last_at = n.last_at.max(r.updated);
            }
        }

        if !ready {
            self.named = cli_to_node.keys().cloned().collect();
        }
        // Terminal sessions that nothing else names: closed ones, which leave the registry (on a server, nearly all of
        // them). Their transcript says enough. The desktop app's own are left out: it lists those it still has.
        for (id, path) in &self.index {
            let Some(st) = self.transcripts.files.get(path) else { continue }; // not read yet
            let nid = format!("cli:{id}");
            if cli_to_node.contains_key(id)
                || nodes.contains_key(&nid)
                || st.last.is_none()
                || st.entrypoint.as_deref() == Some("claude-desktop")
            {
                continue;
            }
            let title = st.title.clone().or_else(|| st.prompt.clone()).unwrap_or_else(|| cli_title.to_string());
            let mut n = node(&nid, NodeKind::Cli, &title, &sessions::project_of(st.cwd.as_deref().unwrap_or("?")));
            (n.cwd, n.created_at, n.last_at) = (st.cwd.clone(), st.started, st.modified.max(st.started));
            order.push(nid.clone());
            nodes.insert(nid.clone(), n);
            cli.insert(nid.clone(), vec![id.clone()]);
            cli_to_node.insert(id.clone(), nid);
        }

        // Agents that run without a registry file: an older version's, or one that keeps its files in another folder.
        // The oldest first: they come in no order, and the map has to be the same at each build.
        unlisted.sort_by_key(|(p, _)| (p.start, p.pid));
        for (p, _) in unlisted {
            let started = p.start * 1000;
            if now_ms.saturating_sub(started) < UNLISTED_AFTER_MS {
                continue;
            }
            let node_of = |session: &str| cli_to_node.get(session).cloned().unwrap_or_else(|| format!("cli:{session}"));
            let session = self.session_of(p, |s| nodes.get(&node_of(s)).is_some_and(|n| n.live));
            let id = session.as_deref().map_or_else(|| format!("pid:{}", p.pid), node_of);
            let read = session.as_deref().and_then(|s| self.transcript(s));
            let n = nodes.entry(id.clone()).or_insert_with(|| {
                order.push(id.clone());
                let title = read.and_then(|t| t.title.clone().or_else(|| t.prompt.clone()));
                let title = title.unwrap_or_else(|| t!("core.cli_session_pid", pid = p.pid).into_owned());
                let mut n = node(&id, NodeKind::Cli, &title, &sessions::project_of(p.cwd.as_deref().unwrap_or("?")));
                (n.cwd, n.created_at, n.last_at) = (p.cwd.clone(), started, started);
                n
            });
            let said = read.and_then(|t| t.entrypoint.as_deref()).or((n.kind == NodeKind::Desktop).then_some("claude-desktop"));
            let by = running::started_by(said, p.prints);
            (n.live, n.pid, n.started_by) = (true, Some(p.pid), Some(by));
            // Nothing says its status: it works until its last move is an answer. A print mode run that has not moved
            // yet is at work on its prompt.
            // shortcut: a tool call that was interrupted looks like one that runs, until a registry file is found for it.
            let works = read.and_then(|t| t.last.as_ref()).map_or(by == StartedBy::Print, |m| m.tool != "reply");
            n.status = if works { "busy" } else { "idle" }.into();
            if let Some(s) = session
                && !cli_to_node.contains_key(&s)
            {
                cli.entry(id.clone()).or_default().push(s.clone());
                cli_to_node.insert(s, id);
            }
        }

        // Titles name sessions in messages; on a clash the live, most recent one wins (it is set last).
        let mut by_title: HashMap<String, String> = HashMap::new();
        let mut ranked: Vec<&Node> = order.iter().map(|id| &nodes[id]).collect();
        ranked.sort_by_key(|n| (n.live, n.last_at));
        for n in ranked {
            for t in titles.get(&n.id).into_iter().flatten().filter(|t| !t.is_empty()) {
                by_title.insert(title_key(t), n.id.clone());
            }
        }

        // Transcripts: messages, latest move, tokens; subagents. Before the full scan, recent sessions only.
        let cutoff = if ready { 0 } else { now_ms.saturating_sub(SCAN_DAYS * 86_400_000) };
        // Open and recent sessions first, so what the map shows first fills in first.
        let mut first: Vec<String> = order.clone();
        first.sort_by_cached_key(|id| Reverse((nodes[id].live, nodes[id].last_at)));
        first.retain(|id| nodes[id].live || nodes[id].last_at >= cutoff);
        if self.builds == 0 && !ready {
            let paths = first.iter().filter_map(|id| cli.get(id)).flatten().filter_map(|c| self.index.get(c));
            self.read_first(&paths.cloned().collect::<Vec<_>>());
        }
        let mut budget = if self.builds == 0 { FIRST_READ } else { READ_BUDGET };
        self.builds += 1;
        if !ready {
            self.full_scan_step(now_ms, &mut budget);
        }
        // The transcripts of a session that are there.
        let index = &self.index;
        let paths = |id: &String| cli.get(id).into_iter().flatten().filter_map(|c| index.get(c));
        let files = &self.transcripts.files;
        // Each message with the session it was read from; only the ones kept are copied.
        let mut sent: Vec<(&Sent, &str)> = Vec::new();
        for id in &first {
            for path in paths(id) {
                let Some(st) = files.get(path) else { continue };
                sent.extend(st.sent.iter().map(|s| (s, id.as_str())));
                let n = nodes.get_mut(id).expect("listed above");
                if st.tokens.total.n > 0 {
                    n.tok = Some(n.tok.unwrap_or_default().add(&st.tokens.total));
                }
                if let Some(m) = &st.last {
                    n.last_at = n.last_at.max(m.ts);
                    if n.now.as_ref().is_none_or(|old| m.ts > old.ts) {
                        n.now = Some(m.clone());
                    }
                }
                if n.kind == NodeKind::Cli
                    && n.title == cli_title
                    && let Some(t) = &st.title
                {
                    n.title = t.clone();
                }
                let (project, archived, mut tok) = (n.project.clone(), n.archived, n.tok);
                for (a, Subagent { meta, transcript }) in self.agents.get(&path.with_extension("")).into_iter().flatten() {
                    let ast = transcript.as_ref().and_then(|t| files.get(t));
                    let atok = ast.map(|t| Tok::default().add(&t.tokens.total));
                    if let Some(t) = atok {
                        tok = Some(tok.unwrap_or_default().plus(t));
                    }
                    let Some(meta) = meta else { continue };
                    let last = ms(meta.modified).max(ast.map_or(0, |t| t.modified));
                    let aid = format!("agent:{a}");
                    let running = now_ms.saturating_sub(last) < 90_000;
                    let title = meta.title.clone().unwrap_or_else(|| a.chars().take(7).collect());
                    let mut an = node(&aid, NodeKind::Agent, &title, &project);
                    (an.parent, an.agent_type, an.tok) =
                        (Some(id.clone()), Some(meta.agent_type.clone().unwrap_or_else(|| "agent".into())), atok);
                    (an.created_at, an.last_at, an.live, an.archived) = (meta.created, last, running, archived);
                    an.status = if running { "busy" } else { "done" }.into();
                    edges.push(Edge { from: id.clone(), to: aid.clone(), kind: EdgeKind::Agent, at: meta.created });
                    if !nodes.contains_key(&aid) {
                        order.push(aid.clone());
                    }
                    nodes.insert(aid, an);
                }
                nodes.get_mut(id).expect("listed above").tok = tok;
            }
        }

        // Resumed and forked sessions copy their history: keep one copy of each message, owned by the oldest session
        // (the real sender), preferring a copy that has its result.
        let mut by_id: HashMap<&str, (&Sent, &str)> = HashMap::new();
        for (m, from) in sent {
            let created = |id: &str| nodes.get(id).map_or(0, |n| n.created_at);
            let better = match by_id.get(m.id.as_str()) {
                None => true,
                Some((o, first)) => {
                    (o.ok.is_none() && m.ok.is_some()) || (o.ok.is_none() == m.ok.is_none() && created(from) < created(first))
                }
            };
            if better {
                by_id.insert(&m.id, (m, from));
            }
        }
        let mut resolved = Vec::new();
        let mut kept: Vec<(&Sent, &str)> = by_id.into_values().collect();
        kept.sort_by(|(a, _), (b, _)| a.ts.cmp(&b.ts).then(a.id.cmp(&b.id)));
        for (m, from) in kept {
            let to = match resolve_target(&m.to, &by_socket, &by_title) {
                Some(t) => t,
                None if m.ok == Some(false) => continue, // failed sends to unknown names would only add junk nodes
                None => {
                    // The id keeps the English name, so it stays the same when the language changes.
                    let (key, name) = if let Some(sock) = m.to.strip_prefix("uds:") {
                        let pid = sock.rsplit('/').next().and_then(|f| f.strip_suffix(".sock")).unwrap_or("?");
                        (format!("CLI session · pid {pid}"), t!("core.cli_session_pid", pid = pid).into_owned())
                    } else if m.to.starts_with("bridge:") {
                        ("Remote Control session".into(), t!("core.remote_control_session").into_owned())
                    } else {
                        let name = m.to.rsplit_once(" [").filter(|(_, t)| t.len() == 7).map_or(m.to.clone(), |(h, _)| h.to_string());
                        (name.clone(), name)
                    };
                    let id = format!("ghost:{key}");
                    if !nodes.contains_key(&id) {
                        let remote = m.note.contains("another machine") || m.note.contains("Remote Control");
                        let mut g = node(&id, if remote { NodeKind::Remote } else { NodeKind::Ghost }, &name, "remote");
                        (g.created_at, g.last_at, g.status) = (m.ts, m.ts, "remote".into());
                        order.push(id.clone());
                        nodes.insert(id.clone(), g);
                    }
                    id
                }
            };
            if !nodes.contains_key(&to) {
                let project = nodes.get(from).map_or_else(|| "?".to_string(), |n| n.project.clone());
                let n = if let Some(agent) = to.strip_prefix("agent:") {
                    let mut a = node(&to, NodeKind::Agent, &agent.chars().take(7).collect::<String>(), &project);
                    (a.parent, a.agent_type, a.status) = (Some(from.to_string()), Some("agent".into()), "done".into());
                    a
                } else {
                    // The title the result quoted, as in `… ("Some title")`.
                    let quoted = m.note.split_once("(\"").and_then(|(_, r)| r.split_once("\")")).map(|(t, _)| t.to_string());
                    let mut g = node(&to, NodeKind::Ghost, &quoted.unwrap_or_else(|| to.chars().take(14).collect()), &project);
                    g.status = "gone".into();
                    g
                };
                order.push(to.clone());
                nodes.insert(to.clone(), n);
            }
            let t = nodes.get_mut(&to).expect("inserted above");
            t.last_at = t.last_at.max(m.ts);
            if t.created_at == 0 || t.created_at > m.ts {
                t.created_at = m.ts;
            }
            resolved.push(Msg {
                id: m.id.clone(),
                from: from.to_string(),
                to,
                ts: m.ts,
                summary: m.summary.clone(),
                text: m.text.clone(),
                ok: m.ok,
                note: m.note.clone(),
                kind: MsgKind::Message,
            });
        }
        resolved.extend(reports.into_iter().filter(|r| nodes.contains_key(&r.from)));
        resolved.sort_by_key(|m| m.ts);
        edges.retain(|e| nodes.contains_key(&e.from) && nodes.contains_key(&e.to));

        self.cli_to_node = cli_to_node;
        self.titles =
            nodes.values().map(|n| (n.id.clone(), Titled { title: n.title.clone(), project: n.project.clone(), kind: n.kind })).collect();
        for n in nodes.values_mut() {
            let worktree_of = if n.machine.is_empty() { sessions::worktree_of } else { sessions::worktree_in_path };
            n.worktree = n.cwd.as_deref().and_then(worktree_of).or(n.worktree.take());
        }
        // A subagent runs where its session does.
        let machine_of: HashMap<String, String> =
            nodes.values().filter(|n| !n.machine.is_empty()).map(|n| (n.id.clone(), n.machine.clone())).collect();
        for n in nodes.values_mut().filter(|n| n.machine.is_empty()) {
            if let Some(m) = n.parent.as_ref().and_then(|p| machine_of.get(p)) {
                n.machine = m.clone();
            }
        }
        let nodes = order.into_iter().filter_map(|id| nodes.remove(&id)).collect();
        Graph { at: now_ms, nodes, edges, messages: resolved }
    }

    /// Token usage as the dashboard shows it.
    pub fn usage_view(&self) -> UsageView {
        let u = &self.usage;
        let row = |(DayKey { day, model, agent }, t): (&DayKey, &Totals)| {
            // What the cache saved: its reads, at the input price minus the cache read price.
            let saved = u.prices.get(model).map_or(0.0, |p| t.cr as f64 * (p.rates.input - p.rates.cache_read) / 1e6);
            DayRow { d: day.clone(), model: model.clone(), fam: usage::family(model), agent: *agent, t: *t, saved }
        };
        let (days, hours) = (u.day.iter().map(row).collect(), u.hour.iter().map(row).collect());
        let recent = (chrono::Local::now() - chrono::Duration::hours(48)).format("%Y-%m-%dT%H").to_string();
        let minutes = u.minute.iter().map(|(m, t)| (m * 60_000, *t)).collect();
        let mut sessions: HashMap<String, SessionUsage> = HashMap::new();
        for (path, st) in &self.transcripts.files {
            if st.tokens.total.n == 0 {
                continue;
            }
            // A subagent's tokens go to its session: <id>/subagents/…/agent-x.jsonl → <id>.jsonl.
            let folder = || path.ancestors().find(|p| p.ends_with("subagents"))?.parent();
            let own = if st.agent { folder().map(|p| p.with_extension("jsonl")) } else { Some(path.clone()) };
            let Some(own) = own else { continue };
            let uuid = own.file_stem().and_then(|s| s.to_str()).unwrap_or_default().to_string();
            let id = self.cli_to_node.get(&uuid).cloned().unwrap_or_else(|| format!("cli:{uuid}"));
            let entry = sessions.entry(id.clone()).or_insert_with(|| {
                let ost = self.transcripts.files.get(&own);
                let Titled { title, project, kind } = self.titles.get(&id).cloned().unwrap_or_else(|| {
                    let title = ost
                        .and_then(|o| o.title.clone().or_else(|| o.prompt.clone()).or_else(|| o.tokens.slug.clone()))
                        .unwrap_or_else(|| uuid.chars().take(8).collect());
                    // The session's own folder, not a subagent's (which may work elsewhere).
                    let cwd = ost.and_then(|o| o.tokens.cwd.as_deref()).or(st.tokens.cwd.as_deref());
                    let project = sessions::project_of(cwd.unwrap_or("?"));
                    Titled { title, project, kind: NodeKind::Cli }
                });
                SessionUsage { id, title, project, kind, days: BTreeMap::new(), hours: BTreeMap::new() }
            });
            let add = |list: &mut BTreeMap<String, [f64; 4]>, at: &String, t: &Totals| {
                let x = list.entry(at.clone()).or_default();
                x[0] += t.o as f64;
                x[1] += t.usd;
                x[2] += t.all() as f64;
                if st.agent {
                    x[3] += t.usd;
                }
            };
            for (d, t) in &st.tokens.days {
                add(&mut entry.days, d, t);
            }
            for (h, t) in st.tokens.hours.range(recent.clone()..) {
                add(&mut entry.hours, h, t);
            }
        }
        // Not those of the transcripts that are gone: `total_bytes` does not have them.
        let read = || self.all.iter().filter_map(|f| self.transcripts.files.get(f)).map(|t| t.offset).sum::<u64>();
        let mut tools: Vec<(String, u64)> = u.tools.iter().map(|(k, v)| (k.clone(), *v)).collect();
        tools.sort_by_key(|t| Reverse(t.1));
        tools.truncate(14);
        UsageView {
            ready: self.ready,
            scanned: self.scanned,
            total: self.all.len(),
            read_bytes: if self.ready { self.total_bytes } else { read().min(self.total_bytes) },
            total_bytes: self.total_bytes,
            first: u.first,
            biggest: u.biggest.clone(),
            days,
            hours,
            minutes,
            sessions: sessions.into_values().collect(),
            tools,
            unpriced: u.unpriced.iter().map(|(k, v)| (k.clone(), *v)).collect(),
            prices_date: u.prices.date.clone(),
        }
    }
}

/// How often what was read is kept on disk, once the history was read: a launch after a crash reads this much again
/// at most.
const SAVE_EVERY: Duration = Duration::from_secs(300);

/// Set by `read_again`, taken by `follow` at its next step.
static READ_AGAIN: AtomicBool = AtomicBool::new(false);

/// Makes `follow` forget what it read, its file on disk too, and read the whole history again.
pub fn read_again() {
    READ_AGAIN.store(true, Ordering::Relaxed);
}

/// Set by `send_again`, taken by `follow` at its next step.
static SEND_AGAIN: AtomicBool = AtomicBool::new(false);

/// Makes `follow` send its map at its next step even if it is the one last sent: what the caller adds to it changed.
pub fn send_again() {
    SEND_AGAIN.store(true, Ordering::Relaxed);
}

/// What `follow` keeps from one step to the next.
struct Follower {
    store: DesktopStore,
    viz: Visualizer,
    /// The transcripts of a history of format 1 that are still to be read again before new prices can be used.
    to_itemize: Option<Vec<PathBuf>>,
    /// The dollars were just brought to new prices, and are not on disk yet.
    repriced: bool,
    /// The map and the usage last sent, and what that usage was made from: the replies counted and how far the
    /// reading was.
    graph: Arc<Graph>,
    usage: Arc<UsageView>,
    usage_of: Option<(u64, usize, bool)>,
}

impl Follower {
    fn new(viz: Visualizer) -> Follower {
        Follower {
            store: DesktopStore::default(),
            viz,
            to_itemize: None,
            repriced: false,
            graph: Arc::default(),
            usage: Arc::default(),
            usage_of: None,
        }
    }

    /// Brings the usage to `prices`: at once when no model counted so far costs another price with them, else once the
    /// history was read. One restored from format 1 first has its transcripts read again, for `STEP_EVERY` a call at most, while
    /// the usage in place goes on with the prices it has. Those that are gone keep the cost they were counted at.
    fn reprice(&mut self, prices: &Prices) {
        let viz = &mut self.viz;
        if viz.usage.same_with(prices) {
            self.to_itemize = None;
            if viz.usage.prices != *prices {
                (viz.usage.prices, self.usage_of) = (prices.clone(), None);
            }
            return;
        }
        if !viz.ready {
            return;
        }
        // Not longer than the desktop app's sessions, which the next map shows, can wait.
        let end = Instant::now() + self.store.wait(STEP_EVERY);
        let files = self.to_itemize.get_or_insert_with(|| viz.transcripts.not_itemized());
        while let Some(path) = files.pop() {
            viz.transcripts.itemize(&path);
            if Instant::now() >= end {
                return;
            }
        }
        viz.usage.reprice(viz.transcripts.files.values_mut().map(|t| (&mut t.tokens, t.agent)), prices);
        (self.to_itemize, self.usage_of, self.repriced) = (None, None, true);
    }

    /// Builds the map from the files under `home` and the processes that run, and counts the usage with `prices` (none:
    /// with those it has). False when the map shows nothing new and neither does the usage.
    fn step(&mut self, home: &Path, procs: &[Proc], prices: Option<&Prices>) -> bool {
        let desktop = self.store.refresh(home);
        let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64);
        if let Some(prices) = prices {
            self.reprice(prices);
        }
        let graph = self.viz.build(home, &desktop, procs, now);
        let mut changed = false;
        if !graph.same(&self.graph) {
            (self.graph, changed) = (Arc::new(graph), true);
        }
        // The usage also says how far the reading is, so it is made again when that moves and not only when a reply
        // is counted: a reading can end on transcripts that count none, and would never be said to be over.
        let made_of = Some((self.viz.usage.version, self.viz.scanned, self.viz.ready));
        if self.usage_of != made_of {
            (self.usage, self.usage_of, changed) = (Arc::new(self.viz.usage_view()), made_of, true);
        }
        changed
    }
}

/// Builds the map again and again from the files under `home`: a few times a second while the history is first read,
/// then every 2 s. `send` gets each map that shows something new, with the latest usage, and returns false to stop. With a
/// `cache` file, what was read is kept there and the next call starts from it. `prices` is asked at each step for those
/// in use; none keeps those the usage was counted with. `desktop` reads the desktop app's sessions, with its clones if any.
pub fn follow(
    home: &Path,
    desktop: DesktopStore,
    cache: Option<&Path>,
    prices: impl Fn() -> Option<Arc<Prices>>,
    mut send: impl FnMut(Arc<Graph>, Arc<UsageView>) -> bool,
) {
    // The first map waits for the saved history and for the desktop app's sessions: both are read at the same time, and
    // the first step decodes only what changed since.
    let (mut host, mut f) = (HostSampler::default(), Follower { store: desktop, ..Follower::new(Visualizer::default()) });
    std::thread::scope(|s| {
        let restored = cache.map(|path| s.spawn(|| Visualizer::restore(path)));
        f.store.refresh(home);
        f.viz = restored.and_then(|r| r.join().ok()).unwrap_or_default();
    });
    // What the file on disk holds, as bytes of transcripts read, and when it was last written.
    let (mut kept, mut kept_at) = (f.viz.transcripts.read_bytes(), Instant::now() - SAVE_EVERY);
    let mut worktrees = sessions::worktrees_known();
    loop {
        if READ_AGAIN.swap(false, Ordering::Relaxed) {
            if let Some(path) = cache {
                fs::remove_file(path).ok();
            }
            (f.viz, f.to_itemize, f.usage_of, kept, kept_at) = (Visualizer::default(), None, None, 0, Instant::now() - SAVE_EVERY);
        }
        let asked = SEND_AGAIN.swap(false, Ordering::Relaxed);
        let changed = f.step(home, &host.programs(), prices().as_deref());
        if (changed || asked) && !send(f.graph.clone(), f.usage.clone()) {
            break;
        }
        // A worktree git just named is saved at once: it can be deleted before the next launch. So is a history brought
        // to other prices: the next launch could have to read it all again.
        let (known, repriced) = (sessions::worktrees_known(), std::mem::take(&mut f.repriced));
        if let Some(path) = cache
            && f.viz.ready
            && (repriced || known != worktrees || (kept_at.elapsed() >= SAVE_EVERY && f.viz.transcripts.read_bytes() != kept))
        {
            f.viz.save(path);
            (kept, kept_at, worktrees) = (f.viz.transcripts.read_bytes(), Instant::now(), known);
        }
        if !f.usage.ready {
            f.viz.read_on(ms(Some(SystemTime::now())), MAP_EVERY);
        } else if f.to_itemize.is_none() {
            std::thread::sleep(f.store.wait(STEP_EVERY));
        }
    }
}

/// This computer's map with those of other machines, each named: their sessions carry the machine's name. A session
/// already on the map stays once (the same machine added twice, or this one). One that the desktop app reaches over SSH
/// has the project and the worktree its own machine gives, or gave before the session ended: this computer only has its
/// path to name it from.
#[must_use]
pub fn merge_graphs(local: &Graph, others: &[(&str, &Graph)]) -> Graph {
    let mut g = local.clone();
    let mut ids: HashSet<String> = g.nodes.iter().map(|n| n.id.clone()).collect();
    let mut msg_ids: HashSet<String> = g.messages.iter().map(|m| m.id.clone()).collect();
    // The sessions this computer's desktop app reaches over SSH.
    let reached: HashSet<&str> =
        local.nodes.iter().filter(|n| n.kind == NodeKind::Desktop && !n.machine.is_empty()).map(|n| n.id.as_str()).collect();
    let mut told: HashSet<&str> = HashSet::new();
    for &(name, og) in others {
        // Sessions named only by a message or a process get their id from it: two machines can use the same one.
        let id = |id: &str| match id.split_once(':') {
            Some((kind @ ("ghost" | "pid"), rest)) => format!("{kind}:{name}/{rest}"),
            _ => id.to_string(),
        };
        // One the desktop app reaches there over SSH is on this map already, but only that machine knows it runs.
        for n in og.nodes.iter().filter(|n| n.runs()) {
            if let Some(mine) = g.nodes.iter_mut().find(|m| m.id == n.id && !m.machine.is_empty() && !m.live) {
                (mine.live, mine.pid, mine.started_by, mine.machine) = (true, n.pid, n.started_by, name.to_string());
                (mine.status, mine.status_at, mine.now) = (n.status.clone(), n.status_at, n.now.clone());
            }
        }
        // Not from a machine that only reaches it too, nor from a message there that names it.
        let own = |n: &&Node| matches!(n.kind, NodeKind::Desktop | NodeKind::Cli) && n.machine.is_empty();
        for n in og.nodes.iter().filter(|n| reached.contains(n.id.as_str())).filter(own) {
            // The first one that tells: the same machine added twice would give it two names in turn, at each map.
            if !matches!(n.project.as_str(), "" | "?") && told.insert(&n.id) {
                let place = Place { machine: name.to_string(), project: n.project.clone(), worktree: n.worktree.clone() };
                sessions::learn_place(&n.id, place);
            }
        }
        let added: HashSet<String> = og.nodes.iter().map(|n| id(&n.id)).filter(|i| !ids.contains(i)).collect();
        for n in og.nodes.iter().filter(|n| added.contains(&id(&n.id))) {
            g.nodes.push(Node { id: id(&n.id), parent: n.parent.as_deref().map(id), machine: name.to_string(), ..n.clone() });
        }
        g.edges.extend(og.edges.iter().filter(|e| added.contains(&id(&e.to))).map(|e| Edge {
            from: id(&e.from),
            to: id(&e.to),
            ..e.clone()
        }));
        for m in og.messages.iter().filter(|m| msg_ids.insert(m.id.clone())) {
            g.messages.push(Msg { from: id(&m.from), to: id(&m.to), ..m.clone() });
        }
        ids.extend(added);
    }
    g.messages.sort_by_key(|m| m.ts);
    let places: HashMap<&str, Place> = reached.into_iter().filter_map(|id| Some((id, sessions::place_of(id)?))).collect();
    if places.is_empty() {
        return g;
    }
    for n in &mut g.nodes {
        let Some(place) = places.get(n.parent.as_deref().unwrap_or(&n.id)) else { continue };
        n.project.clone_from(&place.project);
        // The name it had while it ran, so its bubble stays; not that of a machine since renamed or removed.
        if others.iter().any(|(name, _)| *name == place.machine) {
            n.machine.clone_from(&place.machine);
        }
        if n.parent.is_none() && place.worktree.is_some() {
            n.worktree.clone_from(&place.worktree);
        }
    }
    g
}

/// This computer's token usage with that of other machines. The sessions have the projects `merge_graphs` gave them.
#[must_use]
pub fn merge_usage(local: &UsageView, others: &[&UsageView]) -> UsageView {
    let mut u = local.clone();
    for &ou in others {
        (u.ready, u.scanned, u.total) = (u.ready && ou.ready, u.scanned + ou.scanned, u.total + ou.total);
        (u.read_bytes, u.total_bytes) = (u.read_bytes + ou.read_bytes, u.total_bytes + ou.total_bytes);
        u.first = [u.first, ou.first].into_iter().filter(|&f| f > 0).min().unwrap_or(0);
        if ou.biggest.as_ref().is_some_and(|b| u.biggest.as_ref().is_none_or(|a| b.o > a.o)) {
            u.biggest = ou.biggest.clone();
        }
        // Days and hours are summed by whoever reads them; minutes, tools and models are looked up by key.
        u.days.extend(ou.days.iter().cloned());
        u.hours.extend(ou.hours.iter().cloned());
        let seen: HashSet<String> = u.sessions.iter().map(|s| s.id.clone()).collect();
        u.sessions.extend(ou.sessions.iter().filter(|s| !seen.contains(&s.id)).cloned());
        let mut minutes: BTreeMap<u64, Totals> = u.minutes.drain(..).collect();
        for (m, t) in &ou.minutes {
            minutes.entry(*m).or_default().add(t);
        }
        u.minutes = minutes.into_iter().collect();
        for (list, more) in [(&mut u.tools, &ou.tools), (&mut u.unpriced, &ou.unpriced)] {
            let mut by: HashMap<String, u64> = list.drain(..).collect();
            for (k, v) in more {
                *by.entry(k.clone()).or_default() += v;
            }
            *list = by.into_iter().collect();
            list.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        }
    }
    for s in &mut u.sessions {
        if let Some(place) = sessions::place_of(&s.id) {
            s.project = place.project;
        }
    }
    u
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A process that started a minute before the builds below.
    fn agent(pid: u32, cmd: &str) -> Proc {
        Proc { pid, ppid: 1, start: 1_799_999_940, cmd: cmd.into(), cwd: Some("/srv/api".into()), ..Proc::default() }
    }

    #[test]
    fn message_targets() {
        let by_socket = HashMap::from([("/tmp/cc-socks/1.sock".to_string(), "cli:x".to_string())]);
        let by_title = HashMap::from([("refonte page".to_string(), "local_b".to_string())]);
        let r = |to: &str| resolve_target(to, &by_socket, &by_title);
        assert_eq!(r("local_0404acf9-4d7f-436d-99f9-17995b3e8077").as_deref(), Some("local_0404acf9-4d7f-436d-99f9-17995b3e8077"));
        assert_eq!(r("uds:/tmp/cc-socks/1.sock").as_deref(), Some("cli:x"));
        assert_eq!(r("uds:/tmp/cc-socks/2.sock"), None);
        assert_eq!(r("a7ee53c2f1788ffba").as_deref(), Some("agent:a7ee53c2f1788ffba"));
        assert_eq!(r("Refonte page [81b0b4]").as_deref(), Some("local_b"));
        assert_eq!(r("Refonte Page").as_deref(), Some("local_b"));
        assert_eq!(r("nobody"), None);
    }

    #[test]
    fn merges_machines() {
        let msg = |id: &str, from: &str, to: &str, ts: u64| Msg {
            id: id.into(),
            from: from.into(),
            to: to.into(),
            ts,
            summary: String::new(),
            text: String::new(),
            ok: None,
            note: String::new(),
            kind: MsgKind::Message,
        };
        let tot = |o: u64| Totals { o, ..Totals::default() };
        let local = Graph {
            nodes: vec![node("cli:a", NodeKind::Cli, "A", "p"), node("ghost:x", NodeKind::Ghost, "X", "remote")],
            messages: vec![msg("m1", "cli:a", "ghost:x", 10)],
            ..Graph::default()
        };
        let lu = UsageView {
            minutes: vec![(60_000, tot(1))],
            tools: vec![("Bash".into(), 3), ("Read".into(), 2)],
            first: 50,
            ..UsageView::default()
        };
        let mut b = node("cli:b", NodeKind::Cli, "B", "p");
        b.parent = Some("ghost:x".into());
        let remote = Graph {
            // The same session on both (this computer added as a machine), one of its own, and a namesake.
            nodes: vec![node("cli:a", NodeKind::Cli, "A", "p"), b, node("ghost:x", NodeKind::Ghost, "X", "remote")],
            edges: vec![Edge { from: "ghost:x".into(), to: "cli:b".into(), kind: EdgeKind::Spawn, at: 1 }],
            messages: vec![msg("m1", "cli:a", "ghost:x", 10), msg("m2", "cli:b", "ghost:x", 5)],
            ..Graph::default()
        };
        let ru = UsageView {
            minutes: vec![(60_000, tot(4)), (120_000, tot(2))],
            tools: vec![("Read".into(), 5)],
            first: 20,
            ..UsageView::default()
        };
        let (g, u) = (merge_graphs(&local, &[("vps", &remote)]), merge_usage(&lu, &[&ru]));
        let ids: Vec<(&str, &str)> = g.nodes.iter().map(|n| (n.id.as_str(), n.machine.as_str())).collect();
        assert_eq!(ids, [("cli:a", ""), ("ghost:x", ""), ("cli:b", "vps"), ("ghost:vps/x", "vps")]);
        assert_eq!(g.nodes[2].parent.as_deref(), Some("ghost:vps/x"));
        assert_eq!((g.edges[0].from.as_str(), g.edges[0].to.as_str()), ("ghost:vps/x", "cli:b"));
        let msgs: Vec<(&str, &str)> = g.messages.iter().map(|m| (m.id.as_str(), m.to.as_str())).collect();
        assert_eq!(msgs, [("m2", "ghost:vps/x"), ("m1", "ghost:x")]);
        assert_eq!(u.minutes.iter().map(|(m, t)| (*m, t.o)).collect::<Vec<_>>(), [(60_000, 5), (120_000, 2)]);
        assert_eq!(u.tools, [("Read".to_string(), 7), ("Bash".to_string(), 3)]);
        assert_eq!(u.first, 20);
    }

    /// The header's number: each agent process that is a session, with what started it, whether or not the registry
    /// has a file about it.
    #[test]
    fn running_sessions_come_from_the_processes() {
        let home = std::env::temp_dir().join(format!("asterism-running-test-{}", std::process::id()));
        let (sessions, projects) = (home.join(".claude/sessions"), home.join(".claude/projects/-srv-api"));
        for d in [&sessions, &projects] {
            fs::create_dir_all(d).unwrap();
        }
        const NOW: u64 = 1_800_000_000_000;
        let file = |pid: u32, entrypoint: &str, host: Option<&str>, started: u64| {
            let entry = serde_json::json!({ "pid": pid, "sessionId": format!("s{pid}"), "cwd": "/srv/api", "status": "busy",
                "entrypoint": entrypoint, "hostSessionId": host, "startedAt": started });
            fs::write(sessions.join(format!("{pid}.json")), entry.to_string()).unwrap();
        };
        file(10, "cli", None, NOW - 59_000);
        file(11, "claude-desktop", Some("local_a"), NOW - 59_000);
        file(12, "sdk-cli", None, NOW - 59_000);
        file(13, "claude-vscode", None, NOW - 59_000);
        // started by the shell of 11, and it says so: still a session of its own
        file(14, "claude-desktop", Some("local_a"), NOW - 59_000);
        // the process is gone; the pid went to another program, then to another agent
        file(20, "cli", None, NOW - 59_000);
        file(21, "cli", None, NOW - 9_000_000);
        file(22, "cli", None, NOW - 9_000_000);
        // two transcripts of agents without a file: one is answering, the other's last move is its answer
        let named = "0404acf9-4d7f-436d-99f9-17995b3e8077";
        let user = |text: &str, cwd: &str| {
            serde_json::json!({ "type": "user", "cwd": cwd, "entrypoint": "sdk-cli", "timestamp": "2027-01-15T07:59:02Z",
                "message": { "content": text } })
        };
        let call = r#"{"type":"assistant","timestamp":"2027-01-15T07:59:10Z","message":{"content":[{"type":"tool_use","id":"t","name":"Bash","input":{}}]}}"#;
        let reply = r#"{"type":"assistant","timestamp":"2027-01-15T07:59:10Z","message":{"content":[{"type":"text","text":"Done"}]}}"#;
        fs::write(projects.join(format!("{named}.jsonl")), format!("{}\n{call}\n", user("Fix the login page", "/srv/web"))).unwrap();
        fs::write(projects.join("found.jsonl"), format!("{}\n{reply}\n", user("Say hello", "/srv/api"))).unwrap();

        let print = |pid: u32, cmd: &str| Proc { prints: true, ..agent(pid, cmd) };
        let mut procs = vec![
            agent(10, "claude"),
            agent(11, "/Users/me/Library/Application Support/Claude/claude-code/2.1.0/claude.app/Contents/MacOS/claude --verbose"),
            print(12, "claude -p hello"),
            agent(13, "/home/me/.vscode/extensions/claude/claude --verbose"),
            print(14, "claude -p hello"),
            agent(21, "vim /home/me/.claude/notes.md"),
            print(22, &format!("claude -p --session-id {named}")),
            agent(30, "claude"),
            Proc { cwd: Some("/srv/other".into()), ..print(31, "claude -p hello") },
            // just started: its registry file may be on its way
            Proc { start: NOW / 1000 - 1, ..agent(32, "claude") },
        ];
        let desktop = [DesktopSession { id: "local_a".into(), title: "Ship it".into(), cli: Some("s11".into()), ..Default::default() }];
        let mut viz = Visualizer::default();
        viz.build(&home, &desktop, &procs, NOW); // the first build reads the transcripts
        let g = viz.build(&home, &desktop, &procs, NOW);
        let found = |g: &Graph| -> Vec<(String, StartedBy, String)> {
            let mut v: Vec<_> =
                g.nodes.iter().filter(|n| n.runs_here()).map(|n| (n.id.clone(), n.started_by.unwrap(), n.status.clone())).collect();
            v.sort_by(|a, b| a.0.cmp(&b.0));
            v
        };
        let named_node = format!("cli:{named}");
        let want = [
            (named_node.as_str(), StartedBy::Print, "busy"),
            ("cli:found", StartedBy::Print, "idle"),
            ("cli:s10", StartedBy::Terminal, "busy"),
            ("cli:s12", StartedBy::Print, "busy"),
            ("cli:s13", StartedBy::Other, "busy"),
            ("cli:s14", StartedBy::Print, "busy"),
            ("local_a", StartedBy::Desktop, "busy"),
            ("pid:31", StartedBy::Print, "busy"),
        ];
        assert_eq!(found(&g), want.map(|(id, by, status)| (id.to_string(), by, status.to_string())));
        let title = |id: &str| g.nodes.iter().find(|n| n.id == id).map(|n| (n.title.as_str(), n.project.as_str()));
        assert_eq!((title(&named_node), title("pid:31").map(|t| t.1)), (Some(("Fix the login page", "web")), Some("other")));
        // no command line, which can hold a prompt, leaves this module
        assert!(!serde_json::to_string(&g).unwrap().contains("claude -p"));

        // one ends, its registry file still there: one less at the next build
        procs.retain(|p| p.pid != 12);
        let after = found(&viz.build(&home, &desktop, &procs, NOW));
        assert_eq!((after.len(), after.iter().any(|n| n.0 == "cli:s12")), (want.len() - 1, false));
        fs::remove_dir_all(&home).ok();
    }

    /// Another machine's sessions run there, not here, even when its Asterism is older and does not say what started
    /// them; one the desktop app reaches there over SSH runs there too.
    #[test]
    fn other_machines_do_not_count_here() {
        use crate::remote::{Frame, Mirror};
        let live = |id: &str| Node { live: true, status: "busy".into(), ..node(id, NodeKind::Cli, "A", "p") };
        let mut old = serde_json::to_value([live("cli:b"), live("pid:7"), live("local_a")]).unwrap();
        for n in old.as_array_mut().unwrap() {
            assert!(n.as_object_mut().unwrap().remove("started_by").is_some());
        }
        let frame = serde_json::json!({ "map": { "nodes": { "set": old }, "edges": {}, "messages": {} } });
        let mut mirror = Mirror::default();
        mirror.apply(serde_json::from_value::<Frame>(frame).unwrap());

        let reached = Node { machine: "10.0.0.2".into(), ..node("local_a", NodeKind::Desktop, "Ship it", "p") };
        let local = Graph { nodes: vec![live("cli:a"), live("pid:7"), reached], ..Graph::default() };
        let g = merge_graphs(&local, &[("vps", &mirror.graph)]);
        let ids = |here: bool| g.nodes.iter().filter(|n| n.runs() && n.runs_here() == here).map(|n| n.id.as_str()).collect::<Vec<_>>();
        assert_eq!((ids(true), ids(false)), (vec!["cli:a", "pid:7"], vec!["local_a", "cli:b", "pid:vps/7"]));
        assert!(g.nodes.iter().filter(|n| !n.runs_here()).all(|n| n.machine == "vps" && n.started_by.is_none()));
        assert_eq!(g.nodes[2].title, "Ship it");
    }

    /// A session the desktop app reaches over SSH is named by its own machine, which asks git there, and keeps that name
    /// once it ends, also at the next launch.
    #[test]
    fn a_session_over_ssh_has_the_names_its_machine_gives() {
        let wt = |w: &str| Some(w.to_string());
        let session = |machine: &str, project: &str, worktree: Option<String>| Node {
            machine: machine.into(),
            worktree,
            ..node("local_far", NodeKind::Desktop, "Ship it", project)
        };
        let sub = |project: &str| Node { parent: Some("local_far".into()), ..node("agent:far", NodeKind::Agent, "Look", project) };
        let local = Graph {
            nodes: vec![session("10.0.0.2", "app-fix", None), Node { machine: "10.0.0.2".into(), ..sub("app-fix") }],
            ..Graph::default()
        };
        let used = SessionUsage {
            id: "local_far".into(),
            title: "Ship it".into(),
            project: "app-fix".into(),
            kind: NodeKind::Desktop,
            days: BTreeMap::new(),
            hours: BTreeMap::new(),
        };
        let usage = UsageView { sessions: vec![used], ..UsageView::default() };
        let names = |g: &Graph| -> Vec<(String, String, String, Option<String>)> {
            g.nodes.iter().map(|n| (n.id.clone(), n.project.clone(), n.machine.clone(), n.worktree.clone())).collect()
        };
        let named = |project: &str, machine: &str, worktree: &str| {
            let of = |id: &str, worktree| (id.to_string(), project.to_string(), machine.to_string(), worktree);
            vec![of("local_far", wt(worktree)), of("agent:far", None)]
        };

        // Its machine gave nothing yet, or only names it in a message, or reaches it over SSH too, or has no folder.
        let ghost = node("local_far", NodeKind::Ghost, "Ship it", "other");
        for n in [ghost, session("box", "other", wt("/w/other")), session("", "?", None)] {
            let g = merge_graphs(&local, &[("vps", &Graph { nodes: vec![n], ..Graph::default() })]);
            assert_eq!(names(&g), names(&local));
        }
        assert_eq!(merge_usage(&usage, &[]).sessions[0].project, "app-fix");

        let open = Node { live: true, kind: NodeKind::Cli, ..session("", "app", wt("/home/me/app-fix")) };
        let there = Graph { nodes: vec![open, sub("app")], ..Graph::default() };
        let g = merge_graphs(&local, &[("vps", &there)]);
        assert_eq!(names(&g), named("app", "vps", "/home/me/app-fix"), "each on the map once");
        assert!(g.nodes[0].live);
        assert_eq!(merge_usage(&usage, &[&usage]).sessions.iter().map(|s| s.project.as_str()).collect::<Vec<_>>(), ["app"]);

        // The same machine added twice is one place: nothing new to save at each map.
        assert_eq!(names(&merge_graphs(&local, &[("vps", &there), ("vps-2", &there)])), names(&g));
        assert_eq!(sessions::place_of("local_far").unwrap().machine, "vps");

        // It ended: its machine does not give this id any more.
        let ended = Graph::default();
        let g = merge_graphs(&local, &[("vps", &ended)]);
        assert_eq!(names(&g), named("app", "vps", "/home/me/app-fix"));
        assert!(!g.nodes[0].live);
        // The machine can't be reached, or has another name now: only the machine's name is the desktop app's.
        for others in [&[][..], &[("renamed", &ended)]] {
            assert_eq!(names(&merge_graphs(&local, others)), named("app", "10.0.0.2", "/home/me/app-fix"));
        }

        // Kept on disk: here for another session, as if the app had been closed since.
        let cache = std::env::temp_dir().join(format!("asterism-places-test-{}.json", std::process::id()));
        assert!(Visualizer::default().save(&cache));
        let text = fs::read_to_string(&cache).unwrap();
        fs::write(&cache, text.replace("local_far", "local_later")).unwrap();
        let _ = Visualizer::restore(&cache);
        fs::remove_file(&cache).ok();
        let later = Graph { nodes: vec![Node { id: "local_later".into(), ..local.nodes[0].clone() }], ..Graph::default() };
        assert_eq!(merge_graphs(&later, &[]).nodes[0].project, "app");
    }

    #[test]
    fn a_session_of_this_computer_keeps_its_names_when_another_machine_has_its_id() {
        let session = |project: &str, worktree: &str| Node {
            live: true,
            worktree: Some(worktree.into()),
            ..node("local_near", NodeKind::Desktop, "Ship it", project)
        };
        let local = Graph { nodes: vec![session("app", "/w/app-fix")], ..Graph::default() };
        let there = Graph { nodes: vec![session("other", "/w/other")], ..Graph::default() };
        assert_eq!(merge_graphs(&local, &[("vps", &there)]).nodes, local.nodes);
        assert!(sessions::place_of("local_near").is_none());
    }

    /// On a server the desktop app reaches over SSH, a session it started keeps the desktop session's id.
    #[test]
    fn a_desktop_session_on_a_server_keeps_its_id() {
        let home = std::env::temp_dir().join(format!("asterism-graph-test-{}", std::process::id()));
        fs::create_dir_all(home.join(".claude/sessions")).unwrap();
        let entry = |pid: u32, host: Option<&str>| {
            serde_json::json!({ "pid": pid, "sessionId": format!("s{pid}"), "cwd": "/srv/app", "hostSessionId": host }).to_string()
        };
        fs::write(home.join(".claude/sessions/7.json"), entry(7, Some("local_abc"))).unwrap();
        fs::write(home.join(".claude/sessions/8.json"), entry(8, None)).unwrap();
        let g = Visualizer::default().build(&home, &[], &[agent(7, "claude"), agent(8, "claude")], 1_800_000_000_000);
        let mut ids: Vec<&str> = g.nodes.iter().map(|n| n.id.as_str()).collect();
        ids.sort();
        assert_eq!(ids, ["cli:s8", "local_abc"]);
        fs::remove_dir_all(&home).ok();
    }

    /// The desktop file and the live registry both name an open desktop session's transcript: it is read once.
    #[test]
    fn a_transcript_named_twice_counts_once() {
        let home = std::env::temp_dir().join(format!("asterism-twice-test-{}", std::process::id()));
        let (dir, live) = (home.join(".claude/projects/-srv-api"), home.join(".claude/sessions"));
        fs::create_dir_all(&live).unwrap();
        let reply = |id: &str, out: u64| {
            serde_json::json!({ "type": "assistant", "timestamp": "2026-11-08T10:01:00Z",
                "message": { "id": id, "model": "claude-opus-5-5", "usage": { "output_tokens": out }, "content": [{ "type": "text", "text": "Done" }] } })
            .to_string()
                + "\n"
        };
        for c in ["open", "closed", "term"] {
            let agents = dir.join(c).join("subagents");
            fs::create_dir_all(&agents).unwrap();
            fs::write(dir.join(format!("{c}.jsonl")), reply(&format!("msg_{c}"), 100)).unwrap();
            fs::write(agents.join(format!("agent-{c}.jsonl")), reply(&format!("msg_{c}_agent"), 7)).unwrap();
            fs::write(agents.join(format!("agent-{c}.meta.json")), "{}").unwrap();
        }
        let entry = |pid: u32, session: &str, host: Option<&str>| {
            let r = serde_json::json!({ "pid": pid, "sessionId": session, "cwd": "/srv/api", "hostSessionId": host });
            fs::write(live.join(format!("{pid}.json")), r.to_string()).unwrap();
        };
        entry(7, "open", Some("local_open"));
        entry(8, "term", None);
        let session = |id: &str, cli: &str, prior: &[&str]| DesktopSession {
            id: id.into(),
            cli: Some(cli.into()),
            prior_cli: prior.iter().map(|p| p.to_string()).collect(),
            ..Default::default()
        };
        let desktop = [session("local_open", "open", &["open"]), session("local_closed", "closed", &[])];

        let mut viz = Visualizer::default();
        let procs = [agent(7, "claude"), agent(8, "claude")];
        viz.build(&home, &desktop, &procs, 1_800_000_000_000); // the first build reads the files
        let g = viz.build(&home, &desktop, &procs, 1_800_000_000_000);
        for (id, agent) in [("local_open", "agent:open"), ("local_closed", "agent:closed"), ("cli:term", "agent:term")] {
            let n = g.nodes.iter().find(|n| n.id == id).unwrap();
            assert_eq!(n.tok.map(|t| (t.o, t.t)), Some((107, 107)), "{id}");
            let edges = g.edges.iter().filter(|e| e.kind == EdgeKind::Agent && e.from == id && e.to == agent).count();
            assert_eq!(edges, 1, "{id}");
        }
        fs::remove_dir_all(&home).ok();
    }

    /// The subagents a workflow started are not on the map, and their tokens are their session's, there and in the usage.
    #[test]
    fn a_workflow_subagent_counts_for_its_session() {
        let home = std::env::temp_dir().join(format!("asterism-workflow-test-{}", std::process::id()));
        let dir = home.join(".claude/projects/-srv-api");
        let run = dir.join("aaa/subagents/workflows/wf_1");
        fs::create_dir_all(&run).unwrap();
        let reply = |id: &str, out: u64| {
            serde_json::json!({ "type": "assistant", "timestamp": "2026-11-08T10:01:00Z",
                "message": { "id": id, "model": "claude-opus-5-5", "usage": { "output_tokens": out }, "content": [{ "type": "text", "text": "Done" }] } })
            .to_string()
                + "\n"
        };
        fs::write(dir.join("aaa.jsonl"), reply("msg_1", 100)).unwrap();
        fs::write(run.join("agent-b1.jsonl"), reply("msg_2", 7)).unwrap();
        fs::write(run.join("agent-b1.meta.json"), "{}").unwrap();
        fs::write(run.join("journal.jsonl"), reply("msg_3", 1000)).unwrap();
        let mut viz = Visualizer::default();
        viz.build(&home, &[], &[], 1_800_000_000_000); // the first build reads the files
        let g = viz.build(&home, &[], &[], 1_800_000_000_000);
        let nodes: Vec<_> = g.nodes.iter().map(|n| (n.id.as_str(), n.tok.map(|t| t.o))).collect();
        assert_eq!((nodes, g.edges.len()), (vec![("cli:aaa", Some(107))], 0));
        let u = viz.usage_view();
        let sessions: Vec<_> = u.sessions.iter().map(|s| (s.id.as_str(), s.days.values().map(|d| d[0]).sum::<f64>())).collect();
        assert_eq!((sessions, u.total), (vec![("cli:aaa", 107.0)], 2));
        assert_eq!(u.days.iter().filter(|d| d.agent).map(|d| d.t.o).sum::<u64>(), 7);
        fs::remove_dir_all(&home).ok();
    }

    /// A reading whose last transcript counts no reply is still said to be over: the usage sent says how far the
    /// reading is, whether or not a reply was counted since the one before.
    #[test]
    fn a_reading_that_ends_on_a_transcript_without_replies_ends() {
        let home = std::env::temp_dir().join(format!("asterism-ends-test-{}", std::process::id()));
        let dir = home.join(".claude/projects/-srv-api");
        fs::create_dir_all(&dir).unwrap();
        let reply = serde_json::json!({ "type": "assistant", "timestamp": "2026-11-08T10:01:00Z",
            "message": { "id": "msg_1", "model": "claude-opus-5-5", "usage": { "output_tokens": 100 }, "content": [{ "type": "text", "text": "Done" }] } });
        fs::write(dir.join("new.jsonl"), reply.to_string() + "\n").unwrap();
        // Older, read after it, and too big for the first build: its end comes in a build that counts nothing.
        let old = dir.join("old.jsonl");
        fs::write(&old, "{\"type\":\"system\"}\n".repeat((FIRST_READ as usize / 18) + 50_000)).unwrap();
        let earlier = SystemTime::now() - Duration::from_secs(3600);
        fs::File::options().write(true).open(&old).unwrap().set_modified(earlier).unwrap();

        let (mut sent, mut last) = (0, Arc::new(UsageView::default()));
        follow(
            &home,
            DesktopStore::default(),
            None,
            || None,
            |_, usage| {
                (sent, last) = (sent + 1, usage);
                !last.ready && sent < 40
            },
        );
        assert!(last.ready, "after {sent} sends the reading is at {} of {} transcripts", last.scanned, last.total);
        assert_eq!((last.scanned, last.total, last.read_bytes), (2, 2, last.total_bytes));
        fs::remove_dir_all(&home).ok();
    }

    /// Several threads find what one does, whichever of them gets which part: with lines longer than a part, a reply said
    /// in two lines, a message whose result comes much later, a fork that copies them all and a last line that is cut.
    #[test]
    fn several_threads_count_what_one_does() {
        let home = std::env::temp_dir().join(format!("asterism-threads-test-{}", std::process::id()));
        let dir = home.join(".claude/projects/-srv-api");
        fs::create_dir_all(dir.join("fork/subagents")).unwrap();
        let line = |v: Value| v.to_string() + "\n";
        let user = |content: Value| {
            line(serde_json::json!({ "type": "user", "cwd": "/srv/api", "entrypoint": "cli", "timestamp": "2026-11-08T09:59:00Z",
                "message": { "content": content } }))
        };
        let said = |id: usize, tokens: u64, block: Value| {
            line(serde_json::json!({ "type": "assistant", "timestamp": format!("2026-11-08T10:{:02}:{:02}Z", id / 60, id % 60),
                "message": { "id": format!("msg_{id}"), "model": "claude-opus-5-5", "usage": { "output_tokens": tokens }, "content": [block] } }))
        };
        let text = |len: usize| serde_json::json!({ "type": "text", "text": "x".repeat(len) });
        // Two lines a reply, the second one whole; one reply in 50 is longer than what a thread reads at a time.
        let replies = |ids: std::ops::Range<usize>| -> String {
            ids.map(|i| said(i, 1, text(10)) + &said(i, 10, text(if i % 50 == 7 { 1_400_000 } else { 3000 }))).collect()
        };
        let send = serde_json::json!({ "type": "tool_use", "id": "tu_1", "name": "SendMessage", "input": { "to": "Docs", "summary": "Hi", "message": "Hello" } });
        let result = serde_json::json!([{ "type": "tool_result", "tool_use_id": "tu_1", "content": "Sent" }]);
        let old = user("Fix the API".into()) + &said(900, 10, send) + &replies(0..150) + &user(result) + &replies(150..200);
        let write = |name: &str, text: &str, age: u64| {
            fs::write(dir.join(name), text).unwrap();
            fs::File::options()
                .write(true)
                .open(dir.join(name))
                .unwrap()
                .set_modified(SystemTime::now() - Duration::from_secs(age))
                .unwrap();
        };
        write("old.jsonl", &old, 7200);
        write("fork.jsonl", &(old.clone() + &replies(200..210) + r#"{"type":"assis"#), 3600);
        write("fork/subagents/agent-a1.jsonl", &replies(205..260), 9000);
        assert!(old.len() as u64 * 2 > FIRST_READ, "it takes several steps");

        let now = ms(Some(SystemTime::now()));
        let read = |threads: usize| {
            let mut viz = Visualizer::default();
            viz.transcripts.threads = Some(threads);
            while !viz.ready {
                viz.build(&home, &[], &[], now);
                viz.read_on(now, MAP_EVERY);
            }
            let (graph, mut u) = (viz.build(&home, &[], &[], now), viz.usage_view());
            u.days.sort_by_key(|d| (d.d.clone(), d.agent));
            u.hours.sort_by_key(|d| (d.d.clone(), d.agent));
            u.sessions.sort_by_key(|s| s.id.clone());
            (graph, serde_json::to_value(&u).unwrap(), serde_json::to_value(&viz.transcripts).unwrap(), viz)
        };
        let (one, several) = (read(1), read(6));
        assert!(one.0.same(&several.0), "the sessions and messages are the same");
        assert_eq!(one.1, several.1, "so is the usage");
        assert!(one.2 == several.2, "and all that is kept of each transcript");

        // Each reply once, with its whole line, for the first transcript read that has it: the newest.
        let tokens = |f: &str| several.3.transcripts.files[&dir.join(f)].tokens.total.o;
        assert_eq!(["fork.jsonl", "fork/subagents/agent-a1.jsonl", "old.jsonl"].map(tokens), [2110, 500, 0]);
        let messages: Vec<_> = several.0.messages.iter().map(|m| (m.id.as_str(), m.ok, m.note.as_str())).collect();
        assert_eq!(messages, [("tu_1", Some(true), "Sent")]);
        let titles: Vec<_> = several.0.nodes.iter().filter(|n| n.kind == NodeKind::Cli).map(|n| n.title.as_str()).collect();
        assert_eq!(titles, ["Fix the API"; 2]);
        fs::remove_dir_all(&home).ok();
    }

    /// The order says which copy of a reply counts, so it depends on what was read and not on when a map is made: a
    /// recent closed session that a step found has its subagents read at the next one, before newer transcripts.
    #[test]
    fn the_subagents_of_a_session_just_found_are_read_next() {
        let home = std::env::temp_dir().join(format!("asterism-order-test-{}", std::process::id()));
        let dir = home.join(".claude/projects/-srv-api");
        fs::create_dir_all(dir.join("new/subagents")).unwrap();
        let reply = "{\"type\":\"assistant\",\"message\":{\"content\":[{\"type\":\"text\",\"text\":\"Done\"}]}}\n";
        let files = ["new.jsonl", "other.jsonl", "new/subagents/agent-a1.jsonl"].map(|f| dir.join(f));
        for (f, age) in files.iter().zip([60, 120, 180]) {
            fs::write(f, reply).unwrap();
            fs::File::options().write(true).open(f).unwrap().set_modified(SystemTime::now() - Duration::from_secs(age)).unwrap();
        }
        let mut viz = Visualizer { builds: 1, ..Default::default() };
        viz.list(&home);
        assert_eq!(viz.all, files, "newest first");
        viz.full_scan_step(ms(Some(SystemTime::now())), &mut { reply.len() as u64 });
        let [new, other, agent] = files;
        assert_eq!((viz.scanned, &viz.all), (1, &vec![new, agent, other]));
        fs::remove_dir_all(&home).ok();
    }

    /// Once the history is read, builds over files that did not change send one map. A subagent's meta file is read
    /// again when it changed and only then, and a new session is on the next map, the reading still being over.
    #[test]
    fn a_map_is_sent_when_something_changed() {
        let home = std::env::temp_dir().join(format!("asterism-sent-test-{}", std::process::id()));
        let dir = home.join(".claude/projects/-srv-api");
        fs::create_dir_all(dir.join("aaa/subagents")).unwrap();
        let reply = r#"{"type":"assistant","timestamp":"2026-11-08T10:01:00Z","message":{"content":[{"type":"text","text":"Done"}]}}"#;
        fs::write(dir.join("aaa.jsonl"), format!("{reply}\n")).unwrap();
        fs::write(dir.join("aaa/subagents/agent-a1.jsonl"), format!("{reply}\n")).unwrap();
        let meta = dir.join("aaa/subagents/agent-a1.meta.json");
        let says = |title: &str| fs::write(&meta, serde_json::json!({ "agentType": "Explore", "description": title }).to_string()).unwrap();
        says("Look");
        let mut f = Follower::new(Visualizer::default());
        let agent = |f: &Follower| f.graph.nodes.iter().find(|n| n.kind == NodeKind::Agent).map(|n| n.title.clone());
        assert!(f.step(&home, &[], None), "the reading is over");
        assert!(f.step(&home, &[], None), "the map has what was read");
        assert_eq!(agent(&f).as_deref(), Some("Look"));

        assert_eq!([f.step(&home, &[], None), f.step(&home, &[], None)], [false, false], "nothing changed");
        // As the file system tells it, this is the same file: it is not opened.
        let date = fs::metadata(&meta).unwrap().modified().unwrap();
        says("Loot");
        fs::File::options().write(true).open(&meta).unwrap().set_modified(date).unwrap();
        assert!(!f.step(&home, &[], None));
        says("Look for the callers");
        assert!(f.step(&home, &[], None));
        assert_eq!(agent(&f).as_deref(), Some("Look for the callers"));

        fs::write(dir.join("bbb.jsonl"), format!("{reply}\n")).unwrap();
        assert!(f.step(&home, &[], None));
        assert!(f.graph.nodes.iter().any(|n| n.id == "cli:bbb") && f.usage.ready);
        // A subagent whose files are gone leaves the map.
        fs::remove_dir_all(dir.join("aaa/subagents")).unwrap();
        assert!(f.step(&home, &[], None));
        assert_eq!(agent(&f), None);
        assert!(!f.step(&home, &[], None));
        fs::remove_dir_all(&home).ok();
    }

    /// What was read is kept on disk: a restored visualizer has the same totals, those of the transcripts that are gone
    /// too, and reads only what was added since. It starts from nothing when the file has another format.
    #[test]
    fn what_was_read_is_kept_for_the_next_launch() {
        let home = std::env::temp_dir().join(format!("asterism-cache-test-{}", std::process::id()));
        let dir = home.join(".claude/projects/-srv-api");
        fs::create_dir_all(&dir).unwrap();
        let reply = |id: &str, out: u64| {
            serde_json::json!({ "type": "assistant", "timestamp": "2026-11-08T10:01:00Z",
                "message": { "id": id, "model": "claude-opus-5-5", "usage": { "output_tokens": out }, "content": [{ "type": "text", "text": "Done" }] } })
            .to_string()
                + "\n"
        };
        let (file, cache) = (dir.join("aaa.jsonl"), home.join("history.json"));
        fs::write(&file, reply("msg_1", 100)).unwrap();
        let now = 1_800_000_000_000;
        let read = |viz: &mut Visualizer| {
            viz.build(&home, &[], &[], now);
            viz.build(&home, &[], &[], now);
            let u = viz.usage_view();
            (u.ready, u.days.iter().map(|d| d.t.o).sum::<u64>(), viz.transcripts.read_bytes())
        };
        let mut first = Visualizer::default();
        let (_, out, bytes) = read(&mut first);
        assert_eq!(out, 100);
        assert!(first.save(&cache));

        // Restored: everything is known before a single byte is read again.
        let mut second = Visualizer::restore(&cache);
        assert_eq!(second.transcripts.read_bytes(), bytes);
        assert_eq!(read(&mut second), (true, 100, bytes));
        // What the file gains is read, once, also when it was saved between two lines of a reply.
        fs::write(&file, reply("msg_1", 100) + &reply("msg_2", 20)).unwrap();
        assert_eq!(read(&mut second).1, 120);
        assert!(second.save(&cache));
        second = Visualizer::restore(&cache);
        fs::write(&file, reply("msg_1", 100) + &reply("msg_2", 20) + &reply("msg_2", 50)).unwrap();
        assert_eq!(read(&mut second).1, 150);

        // A transcript that never counted a reply may vanish: it is forgotten and the rest is kept.
        let empty = dir.join("bbb.jsonl");
        fs::write(&empty, "{\"type\":\"system\"}\n").unwrap();
        read(&mut second);
        assert!(second.save(&cache));
        fs::remove_file(&empty).unwrap();
        let third = Visualizer::restore(&cache);
        assert_eq!((third.transcripts.files.len(), third.usage_view().days.iter().map(|d| d.t.o).sum::<u64>()), (1, 150));

        // One that counted replies and is gone keeps them, in the totals and in its session, and is not read again.
        fs::remove_file(&file).unwrap();
        let mut fourth = Visualizer::restore(&cache);
        assert_eq!(fourth.transcripts.read_bytes(), third.transcripts.read_bytes());
        assert_eq!(read(&mut fourth).1, 150);
        let of_sessions =
            |v: &UsageView| v.sessions.iter().map(|s| (s.id.clone(), s.days.values().map(|d| d[0]).sum())).collect::<Vec<_>>();
        assert_eq!(of_sessions(&fourth.usage_view()), [("cli:aaa".to_string(), 150.0)]);
        // How far the reading is only says what is there: here a new file, not read yet, then read.
        let late = reply("msg_3", 7);
        fs::write(dir.join("ccc.jsonl"), &late).unwrap();
        fourth = Visualizer::restore(&cache);
        fourth.list(&home);
        let progress = |v: &Visualizer| (v.usage_view().read_bytes, v.usage_view().total_bytes);
        assert_eq!(progress(&fourth), (0, late.len() as u64));
        assert_eq!(read(&mut fourth).1, 157);
        assert_eq!(progress(&fourth), (late.len() as u64, late.len() as u64));

        // Any app version restores a file of this format or of format 1, and one of 0.1.25, which had none. Of another
        // format, only what git said of the worktrees and other machines of their sessions is taken, and saved again.
        let gone = home.join("pitwall/worktrees/shop/api-issue-7").to_str().unwrap().to_string();
        let saved: Value = serde_json::from_slice(&fs::read(&cache).unwrap()).unwrap();
        let known = |format: Option<u32>, version: Option<&str>| {
            let mut s = saved.clone();
            (s["format"], s["version"], s["worktrees"]) = (format.into(), version.into(), serde_json::json!({ &gone: "api" }));
            s["places"] = serde_json::json!({ format!("local_{format:?}_{version:?}"): { "project": "api" } });
            fs::write(&cache, s.to_string()).unwrap();
            Visualizer::restore(&cache)
        };
        assert_eq!(saved["format"], HISTORY_FORMAT);
        for (format, version, restored) in [
            (Some(HISTORY_FORMAT), None, true),
            (Some(HISTORY_FORMAT), Some("0.0.1"), true),
            (Some(1), None, true),
            (None, Some("0.1.25"), true),
            (None, Some("0.0.1"), false),
            (None, None, false),
            (Some(HISTORY_FORMAT + 1), Some("0.1.25"), false),
        ] {
            assert_eq!(known(format, version).transcripts.read_bytes() > 0, restored, "format {format:?}, version {version:?}");
            let place = sessions::place_of(&format!("local_{format:?}_{version:?}"));
            assert_eq!(place.map(|p| p.project).as_deref(), Some("api"), "format {format:?}, version {version:?}");
        }
        let last = known(Some(HISTORY_FORMAT + 1), None);
        assert_eq!(sessions::project_of(&gone), "api");
        assert!(last.save(&cache));
        let kept: Value = serde_json::from_slice(&fs::read(&cache).unwrap()).unwrap();
        assert_eq!(kept["worktrees"][&gone], "api");
        assert_eq!(kept["places"]["local_Some(1)_None"]["project"], "api");
        // Also when that format keeps the rest in another way.
        let other = home.join("pitwall/worktrees/shop/api-issue-8").to_str().unwrap().to_string();
        let later = serde_json::json!({ "format": HISTORY_FORMAT + 1, "worktrees": { &other: "api" },
            "places": { "local_other_shape": { "project": "api" } }, "transcripts": [], "usage": 1 });
        fs::write(&cache, later.to_string()).unwrap();
        assert_eq!(Visualizer::restore(&cache).transcripts.read_bytes(), 0);
        assert_eq!(sessions::project_of(&other), "api");
        assert_eq!(sessions::place_of("local_other_shape").map(|p| p.project).as_deref(), Some("api"));
        fs::remove_dir_all(&home).ok();
    }

    /// A session whose transcript is gone keeps, in the usage, the name the map gave it: its own title, else its first
    /// prompt.
    #[test]
    fn a_gone_session_keeps_the_name_it_had_on_the_map() {
        let home = std::env::temp_dir().join(format!("asterism-name-test-{}", std::process::id()));
        let (dir, cache) = (home.join(".claude/projects/-srv-api"), home.join("history.json"));
        fs::create_dir_all(&dir).unwrap();
        let session = |id: &str, title: &str| {
            let user = r#"{"type":"user","timestamp":"2026-11-08T10:00:00Z","message":{"content":"Fix the **login** page"}}"#;
            let reply = serde_json::json!({ "type": "assistant", "timestamp": "2026-11-08T10:01:00Z", "slug": "calm-sea",
                "message": { "id": id, "model": "claude-opus-5-5", "usage": { "output_tokens": 100 },
                    "content": [{ "type": "text", "text": "Done" }] } });
            fs::write(dir.join(format!("{id}.jsonl")), format!("{user}\n{reply}\n{title}")).unwrap();
        };
        session("aaa", "");
        session("bbb", "{\"type\":\"custom-title\",\"customTitle\":\"Auth\"}\n");
        let sorted = |mut names: Vec<String>| {
            names.sort();
            names
        };
        let (names, now) = (["Auth", "Fix the login page"], 1_800_000_000_000);
        let mut first = Visualizer::default();
        first.build(&home, &[], &[], now); // the first build reads the files
        let map = first.build(&home, &[], &[], now);
        assert_eq!(sorted(map.nodes.into_iter().map(|n| n.title).collect()), names);
        assert!(first.save(&cache));

        fs::remove_dir_all(&dir).unwrap();
        let mut second = Visualizer::restore(&cache);
        assert!(second.build(&home, &[], &[], now).nodes.is_empty());
        assert_eq!(sorted(second.usage_view().sessions.into_iter().map(|s| s.title).collect()), names);
        fs::remove_dir_all(&home).ok();
    }

    /// What is saved of a made-up session and its subagent is what `history.json` in the fixtures says. Its format
    /// number has to go up when that changes: an app that restores an older file would mix two ways to count. The fixture
    /// of each earlier format stays, for the test that restores it.
    #[test]
    fn what_is_saved_only_changes_with_its_format_number() {
        use serde_json::json;
        let home = std::env::temp_dir().join(format!("asterism-format-test-{}", std::process::id()));
        let (dir, cache) = (home.join(".claude/projects/-srv-api"), home.join("history.json"));
        fs::create_dir_all(dir.join("aaa/subagents")).unwrap();
        // The same local hour from the first line to the last, in every time zone.
        let at = |min: u32| format!("2026-11-08T12:{min:02}:00Z");
        let line = |kind: &str, min: u32, message: Value| {
            json!({ "type": kind, "timestamp": at(min), "cwd": "/srv/api", "slug": "calm-sea", "entrypoint": "cli", "message": message })
                .to_string()
        };
        let reply = |id: &str, model: &str, min: u32, usage: Value, content: Value| {
            line("assistant", min, json!({ "id": id, "model": model, "usage": usage, "content": content }))
        };
        let send = |id: &str| {
            let input = json!({ "to": "bbb", "summary": "Review", "message": "Look at it" });
            json!([{ "type": "tool_use", "id": id, "name": "SendMessage", "input": input }])
        };
        let whole = json!({ "input_tokens": 1_000_000, "output_tokens": 2_000_000, "cache_read_input_tokens": 3_000_000,
            "cache_creation_input_tokens": 4_000_000, "cache_creation": { "ephemeral_1h_input_tokens": 1_000_000 }, "speed": "fast",
            "iterations": [{ "type": "message" }, { "type": "advisor_message", "model": "claude-next-9", "output_tokens": 5 }] });
        let sent = json!([{ "type": "tool_result", "tool_use_id": "t1", "content": "{\"success\":true,\"message\":\"sent\"}" }]);
        let copied = reply("msg_1", "claude-test-1", 2, whole, send("t1"));
        let main = [
            line("user", 0, json!({ "content": "<command-name>/clear</command-name>" })),
            line("user", 1, json!({ "content": "Fix the **login** page" })),
            json!({ "type": "custom-title", "customTitle": "Login" }).to_string(),
            reply("msg_1", "claude-test-1", 1, json!({ "output_tokens": 1 }), json!([])),
            copied.clone(),
            line("user", 3, json!({ "content": sent })),
            reply("msg_2", "<synthetic>", 4, json!({ "output_tokens": 9 }), json!([])),
            reply("msg_3", "claude-test-1", 5, json!({ "output_tokens": 0 }), send("t2")),
            r#"{"type":"assist"#.into(), // the rest is not written yet
        ];
        let done = json!([{ "type": "text", "text": "Done" }]);
        let sub = [copied, reply("msg_4", "claude-test-1-20261101", 6, json!({ "output_tokens": 500_000 }), done), String::new()];
        // The session is the newest, so it is read first and its reply is not the copy.
        for (file, text, age) in [("aaa.jsonl", main.join("\n"), 0), ("aaa/subagents/agent-a1.jsonl", sub.join("\n"), 60)] {
            fs::write(dir.join(file), text).unwrap();
            let f = fs::File::options().write(true).open(dir.join(file)).unwrap();
            f.set_modified(UNIX_EPOCH + Duration::from_secs(1_800_000_000 - age)).unwrap();
        }
        // Prices of its own: new built-in ones change nothing here.
        let row = json!({ "litellm_provider": "anthropic", "input_cost_per_token": 4e-6, "output_cost_per_token": 2e-5,
            "cache_read_input_token_cost": 1e-6 });
        let mut viz = Visualizer::default();
        viz.usage.prices = Prices::from_list(&json!({ "claude-test-1": row }), "2026-12-22").unwrap();
        let now = sessions::iso_ms(&at(9)).unwrap();
        for _ in 0..2 {
            viz.build(&home, &[], &[], now);
        }
        assert!(viz.usage_view().ready && viz.save(&cache));

        // Compared without what differs from one run to the next: the time zone, the folder, the order of the sets.
        let hour =
            chrono::DateTime::from_timestamp_millis(now as i64).unwrap().with_timezone(&chrono::Local).format("%Y-%m-%dT%H").to_string();
        let text = fs::read_to_string(&cache).unwrap().replace(&hour, "<hour>").replace(&hour[..10], "<day>");
        let mut saved: Value = serde_json::from_str(&text).unwrap();
        for shared in ["worktrees", "places"] {
            saved.as_object_mut().unwrap().remove(shared); // the whole process's: other tests add to them
        }
        let name = |f: &String| Path::new(f).file_name().unwrap().to_str().unwrap().to_string();
        let files = saved["transcripts"]["files"].as_object().unwrap().iter().map(|(f, t)| (name(f), t.clone())).collect();
        saved["transcripts"]["files"] = Value::Object(files);
        for set in ["seen", "tool_ids", "day", "hour"] {
            saved["usage"][set].as_array_mut().unwrap().sort_by_key(Value::to_string);
        }
        let fixture: Value = serde_json::from_str(include_str!("../tests/fixtures/history.json")).unwrap();
        assert!(
            saved == fixture,
            "what history.json keeps has changed: raise HISTORY_FORMAT in graph.rs, say in `restore` what becomes of the files \
             already saved (read again, they lose what deleted transcripts counted), keep the fixture as history-<its \
             number>.json, then make this crates/core/tests/fixtures/history.json, with the new number:\n{saved:#}"
        );
        fs::remove_dir_all(&home).ok();
    }

    /// Prices are used at once for the replies already read, without reading them again. A history counted with other
    /// prices is still a history.
    #[test]
    fn a_price_that_arrives_counts_for_the_replies_already_read() {
        let home = std::env::temp_dir().join(format!("asterism-prices-test-{}", std::process::id()));
        let (dir, cache) = (home.join(".claude/projects/-srv-api"), home.join("history.json"));
        fs::create_dir_all(&dir).unwrap();
        let reply = |id: &str, model: &str| {
            serde_json::json!({ "type": "assistant", "timestamp": "2026-11-08T10:01:00Z",
                "message": { "id": id, "model": model, "usage": { "output_tokens": 1_000_000 }, "content": [{ "type": "text", "text": "Done" }] } })
            .to_string()
                + "\n"
        };
        fs::write(dir.join("new.jsonl"), reply("msg_1", "claude-next-9") + &reply("msg_2", "claude-opus-5-5")).unwrap();
        // The list of a day, with the output price it gives the new model (none: the list lacks it).
        let prices = |date: &str, next: Option<f64>| {
            let row = |o: f64| serde_json::json!({ "litellm_provider": "anthropic", "input_cost_per_token": 1e-6, "output_cost_per_token": o, "cache_read_input_token_cost": 1e-7 });
            let mut list = serde_json::json!({ "claude-other-1": row(5e-6) });
            next.into_iter().for_each(|o| list["claude-next-9"] = row(o));
            Prices::from_list(&list, date).unwrap().with_built_in()
        };
        let says = |f: &Follower| {
            let (usd, np) = f.usage.days.iter().fold((0.0, 0), |x, d| (x.0 + d.t.usd, x.1 + d.t.np));
            (f.usage.ready, usd, np, f.usage.prices_date.clone())
        };

        let mut f = Follower::new(Visualizer::default());
        while !f.usage.ready {
            f.step(&home, &[], None);
        }
        assert_eq!(says(&f), (true, 20.0, 1, Prices::default().date));

        // Nothing counted costs another price: only the date changes.
        assert!(f.step(&home, &[], Some(&prices("2026-12-22", None))));
        assert_eq!((says(&f), f.repriced), ((true, 20.0, 1, "2026-12-22".into()), false));
        assert!(!f.step(&home, &[], Some(&prices("2026-12-22", None))), "nothing new");

        // The model gets its price, and what is read from then on counts with the new prices too.
        let priced = prices("2026-12-23", Some(3e-6));
        fs::write(dir.join("late.jsonl"), reply("msg_3", "claude-opus-5-5")).unwrap();
        f.step(&home, &[], Some(&priced));
        assert_eq!((says(&f), f.repriced), ((true, 43.0, 0, "2026-12-23".into()), true));
        assert_eq!(f.graph.nodes.len(), 2, "{:?}", f.graph.nodes);

        // Kept as it was counted, and brought to other prices once what the transcripts gained since was read.
        assert!(f.viz.save(&cache));
        let mut f = Follower::new(Visualizer::restore(&cache));
        assert_eq!(f.viz.usage.prices, priced);
        f.step(&home, &[], Some(&priced));
        assert_eq!((says(&f), f.repriced), ((true, 43.0, 0, "2026-12-23".into()), false));
        let mut f = Follower::new(Visualizer::restore(&cache));
        let dearer = prices("2026-12-24", Some(4e-6));
        f.step(&home, &[], Some(&dearer));
        assert_eq!(says(&f), (true, 43.0, 0, "2026-12-23".into()));
        f.step(&home, &[], Some(&dearer));
        assert_eq!(says(&f), (true, 44.0, 0, "2026-12-24".into()));

        // `follow` puts the new count on disk as soon as it is there, before the next map.
        let (given, mut counted) = (Arc::new(prices("2026-12-25", Some(5e-6))), 0);
        let asked = || Some(given.clone());
        follow(&home, DesktopStore::default(), Some(&cache), asked, |_, usage| {
            if usage.prices_date == given.date {
                counted += 1;
                // Another map only comes for something new.
                fs::write(dir.join(format!("end{counted}.jsonl")), "{\"type\":\"assistant\",\"message\":{\"content\":[]}}\n").unwrap();
            }
            counted < 2
        });
        assert_eq!(Visualizer::restore(&cache).usage.prices, *given);
        fs::remove_dir_all(&home).ok();
    }

    /// A new price keeps what a deleted transcript counted, once, whether a fork copied its replies or not, whether the
    /// history was just read, restored, or restored from format 1. Those that are there get the new price. So does the
    /// deleted one, but in a history of format 1: it does not say what its replies spent.
    #[test]
    fn a_new_price_keeps_what_deleted_transcripts_counted() {
        let home = std::env::temp_dir().join(format!("asterism-gone-price-test-{}", std::process::id()));
        let (dir, cache) = (home.join(".claude/projects/-srv-api"), home.join("history.json"));
        // A million output tokens of a model at 1 $, then 3 $.
        let reply = |id: &str, at: &str| {
            serde_json::json!({ "type": "assistant", "timestamp": format!("2026-11-08T{at}:00Z"),
                "message": { "id": id, "model": "claude-next-9", "usage": { "output_tokens": 1_000_000 }, "content": [{ "type": "text", "text": "Done" }] } })
            .to_string()
                + "\n"
        };
        let prices = |date: &str, o: f64| {
            let row = serde_json::json!({ "litellm_provider": "anthropic", "input_cost_per_token": 1e-6, "output_cost_per_token": o, "cache_read_input_token_cost": 1e-7 });
            Prices::from_list(&serde_json::json!({ "claude-next-9": row }), date).unwrap()
        };
        let (old, new) = (prices("2026-12-22", 1e-6), prices("2026-12-23", 3e-6));
        // Tokens in millions, replies and dollars, over the days, then the hours, then of each session.
        let says = |f: &Follower| {
            let sum = |rows: &[DayRow]| rows.iter().fold((0, 0, 0.0), |x, d| (x.0 + d.t.o / 1_000_000, x.1 + d.t.n, x.2 + d.t.usd));
            let mut sessions: Vec<_> = f
                .usage
                .sessions
                .iter()
                .map(|s| {
                    let x = s.days.values().fold((0.0, 0.0), |x, d| (x.0 + d[0] / 1e6, x.1 + d[1]));
                    (s.id.clone(), x.0, x.1)
                })
                .collect();
            sessions.sort_by(|a, b| a.0.cmp(&b.0));
            assert_eq!(sum(&f.usage.days), sum(&f.usage.hours));
            (sum(&f.usage.days), sessions)
        };
        let read = |f: &mut Follower, prices: &Prices| {
            for _ in 0..3 {
                f.step(&home, &[], Some(prices));
            }
            assert!(f.usage.ready && f.usage.prices_date == prices.date && f.to_itemize.is_none());
        };

        for (kept, gone_usd) in [("read", 9.0), ("restored", 9.0), ("restored from format 1", 3.0)] {
            fs::create_dir_all(&dir).unwrap();
            let copied = reply("msg_1", "10:01") + &reply("msg_2", "10:59") + &reply("msg_3", "12:01");
            fs::write(dir.join("gone.jsonl"), &copied).unwrap();
            fs::write(dir.join("other.jsonl"), reply("msg_4", "12:01")).unwrap();
            let mut f = Follower::new(Visualizer::default());
            read(&mut f, &old);
            // The fork's own replies start in the hour of the last one it copied.
            fs::write(dir.join("fork.jsonl"), copied + &reply("msg_5", "12:02") + &reply("msg_6", "14:00")).unwrap();
            read(&mut f, &old);
            let session = |id: &str, tokens: f64, usd: f64| (format!("cli:{id}"), tokens, usd);
            assert_eq!(says(&f), ((6, 6, 6.0), vec![session("fork", 2.0, 2.0), session("gone", 3.0, 3.0), session("other", 1.0, 1.0)]));

            fs::remove_file(dir.join("gone.jsonl")).unwrap();
            if kept != "read" {
                assert!(f.viz.save(&cache));
                let mut saved: Value = serde_json::from_slice(&fs::read(&cache).unwrap()).unwrap();
                if kept != "restored" {
                    saved["format"] = 1.into();
                    for t in saved["transcripts"]["files"].as_object_mut().unwrap().values_mut() {
                        assert!(t["tokens"].as_object_mut().unwrap().remove("spent").is_some());
                    }
                }
                fs::write(&cache, saved.to_string()).unwrap();
                f = Follower::new(Visualizer::restore(&cache));
            }
            read(&mut f, &new);
            let sessions = vec![session("fork", 2.0, 6.0), session("gone", 3.0, gone_usd), session("other", 1.0, 3.0)];
            assert_eq!(says(&f), ((6, 6, 9.0 + gone_usd), sessions.clone()), "{kept}");

            // Counted from nothing, as after a reset, only what is there counts: the copies are the fork's then.
            let mut again = Follower::new(Visualizer::default());
            read(&mut again, &new);
            assert_eq!(says(&again), ((6, 6, 18.0), vec![session("fork", 5.0, 15.0), session("other", 1.0, 3.0)]));
            fs::remove_dir_all(&home).ok();
        }
    }

    /// A file that an app of format 1 wrote is restored whole, with its transcripts gone, and new prices lose nothing.
    #[test]
    fn a_history_of_format_1_is_restored() {
        let home = std::env::temp_dir().join(format!("asterism-format-1-test-{}", std::process::id()));
        let cache = home.join("history.json");
        fs::create_dir_all(&home).unwrap();
        let file = include_str!("../tests/fixtures/history-1.json").replace("<hour>", "2026-11-08T12").replace("<day>", "2026-11-08");
        fs::write(&cache, file).unwrap();
        let mut f = Follower::new(Visualizer::restore(&cache));
        f.step(&home, &[], None);
        let total = |f: &Follower| {
            let mut all = Totals::default();
            f.usage.days.iter().for_each(|d| all.add(&d.t));
            (all, f.usage.sessions.len(), f.usage.unpriced.clone())
        };
        let before = total(&f);
        assert_eq!((before.0.n, before.0.all(), before.0.usd, before.1), (2, 10_500_005, 150.0, 1));
        let row = serde_json::json!({ "litellm_provider": "anthropic", "input_cost_per_token": 1e-6, "output_cost_per_token": 1e-6, "cache_read_input_token_cost": 1e-6 });
        let new = Prices::from_list(&serde_json::json!({ "claude-test-1": row, "claude-next-9": row }), "2026-12-23").unwrap();
        for _ in 0..2 {
            f.step(&home, &[], Some(&new));
        }
        assert_eq!((total(&f), f.usage.prices_date.as_str()), (before, "2026-12-23"));
        fs::remove_dir_all(&home).ok();
    }

    /// The first save comes before the sessions are named: the worktrees named after it are saved too.
    #[test]
    fn a_worktree_is_kept_as_soon_as_git_names_it() {
        let home = std::env::temp_dir().join(format!("asterism-follow-test-{}", std::process::id()));
        let (dir, worktree, cache) = (home.join(".claude/projects/-w"), home.join("w/issue-1"), home.join("history.json"));
        for d in [&dir, &worktree] {
            fs::create_dir_all(d).unwrap();
        }
        fs::write(worktree.join(".git"), format!("gitdir: {}\n", home.join("app/.git/worktrees/issue-1").display())).unwrap();
        let line = serde_json::json!({ "type": "user", "cwd": worktree, "entrypoint": "cli", "timestamp": "2026-11-08T10:00:00Z",
            "message": { "role": "user", "content": "Fix the login page" } });
        let reply = r#"{"type":"assistant","timestamp":"2026-11-08T10:01:00Z","message":{"content":[{"type":"text","text":"Done"}]}}"#;
        fs::write(dir.join("aaa.jsonl"), format!("{line}\n{reply}\n")).unwrap();
        let (mut maps, mut last) = (0, Arc::new(Graph::default()));
        follow(
            &home,
            DesktopStore::default(),
            Some(&cache),
            || None,
            |g, _| {
                (maps, last) = (maps + 1, g);
                if maps == 2 {
                    // A third map only comes for something new.
                    fs::write(dir.join("bbb.jsonl"), format!("{reply}\n")).unwrap();
                }
                maps < 3
            },
        );
        assert_eq!(last.nodes[0].worktree.as_deref(), worktree.to_str());
        let kept: Value = serde_json::from_slice(&fs::read(&cache).unwrap()).unwrap();
        assert_eq!(kept["worktrees"][worktree.to_str().unwrap()], "app");
        fs::remove_dir_all(&home).ok();
    }

    /// A session in this folder, on the machine `ssh` names or here, with the worktree its desktop file gives.
    fn session_in(folder: &str, ssh: Option<&str>, worktree: Option<&str>) -> DesktopSession {
        DesktopSession {
            id: format!("local_{}", ssh.unwrap_or("here")),
            cwd: Some(folder.into()),
            ssh: ssh.map(str::to_string),
            worktree: worktree.map(str::to_string),
            ..Default::default()
        }
    }

    /// The same path here and on another machine is two folders: git is asked about the one here only.
    #[test]
    fn a_folder_of_another_machine_is_not_looked_up_here() {
        let home = std::env::temp_dir().join(format!("asterism-ssh-test-{}", std::process::id()));
        for (name, here_first) in [("issue-1", true), ("issue-2", false)] {
            let dir = home.join("w").join(name);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join(".git"), format!("gitdir: {}\n", home.join("app/.git/worktrees").join(name).display())).unwrap();
            let folder = dir.to_str().unwrap();
            let named = |sessions: &[DesktopSession]| -> Vec<(String, Option<String>)> {
                let g = Visualizer::default().build(&home, sessions, &[], 1_800_000_000_000);
                g.nodes.into_iter().map(|n| (n.project, n.worktree)).collect()
            };
            let (here, there) = (session_in(folder, None, None), session_in(folder, Some("vps"), None));
            let (of_here, of_there) = (("app".to_string(), Some(folder.to_string())), (name.to_string(), None));
            if here_first {
                assert_eq!(named(&[here, there]), [of_here, of_there]);
            } else {
                assert_eq!(named(std::slice::from_ref(&there))[0], of_there);
                assert!(!sessions::worktrees().contains_key(folder), "nothing is kept of the other machine's folder");
                assert_eq!(named(&[there, here]), [of_there, of_here]);
            }
        }
        fs::remove_dir_all(&home).ok();
    }

    #[test]
    fn a_session_over_ssh_gets_its_worktree_from_its_path_or_its_file() {
        let (code, data) = ("/home/me/src/app", "/home/me/.local/share/pitwall");
        let file = "/home/me/w/fix-x";
        for (worktree, given, project) in [
            (format!("{code}/.claude/worktrees/fix-x"), None, "app"),
            (format!("{data}/worktrees/shop/issue-12"), None, "shop"),
            (format!("{data}/products/shop/worktrees/api/issue-12"), None, "shop"),
            (format!("{data}/projects/shop/worktrees/api/issue-12"), None, "shop"),
            (file.into(), Some(file), "core"),
        ] {
            let folder = format!("{worktree}/crates/core");
            let session = [session_in(&folder, Some("vps"), given)];
            let g = Visualizer::default().build(Path::new("/nowhere"), &session, &[], 1_800_000_000_000);
            assert_eq!((g.nodes[0].project.as_str(), g.nodes[0].worktree.as_deref()), (project, Some(worktree.as_str())), "{folder}");
        }
    }

    /// A closed terminal session is on the map from its transcript; an empty one and the desktop app's are not.
    #[test]
    fn closed_terminal_sessions_come_from_their_transcript() {
        let home = std::env::temp_dir().join(format!("asterism-cli-test-{}", std::process::id()));
        let dir = home.join(".claude/projects/-srv-api");
        fs::create_dir_all(&dir).unwrap();
        let user = |entry: &str, text: &str| {
            serde_json::json!({ "type": "user", "cwd": "/srv/api", "entrypoint": entry, "timestamp": "2026-11-08T10:00:00Z",
                "message": { "role": "user", "content": text } })
            .to_string()
        };
        let reply = r#"{"type":"assistant","timestamp":"2026-11-08T10:01:00Z","message":{"content":[{"type":"text","text":"Done"}]}}"#;
        let caveat = user("cli", "<local-command-caveat>output</local-command-caveat>");
        fs::write(dir.join("aaa.jsonl"), [caveat, user("cli", "Fix the **login** page\nand more"), reply.into()].join("\n") + "\n")
            .unwrap();
        fs::write(dir.join("bbb.jsonl"), "{\"type\":\"system\"}\n").unwrap();
        fs::write(dir.join("ccc.jsonl"), [user("claude-desktop", "Deleted session"), reply.into()].join("\n") + "\n").unwrap();
        let mut viz = Visualizer::default();
        viz.build(&home, &[], &[], 1_800_000_000_000); // the first build reads the files
        let g = viz.build(&home, &[], &[], 1_800_000_000_000);
        let found: Vec<(&str, &str, &str, bool)> =
            g.nodes.iter().map(|n| (n.id.as_str(), n.title.as_str(), n.project.as_str(), n.live)).collect();
        assert_eq!(found, [("cli:aaa", "Fix the login page", "api", false)]);
        assert!(g.nodes[0].created_at > 0);
        fs::remove_dir_all(&home).ok();
    }
}
