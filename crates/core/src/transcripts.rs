//! Transcripts, read as they grow: the messages sessions send each other (SendMessage and its result), each
//! session's latest move, its custom title and its token usage. Each file is read from where the last read stopped.
use crate::threads;
use crate::usage::{FileTotals, Prices, Spent, Usage};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use serde_json::value::RawValue;
use std::collections::{HashMap, VecDeque};
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, mpsc};
use std::time::{SystemTime, UNIX_EPOCH};

/// What one thread reads and parses at a time: a part of a file, or a whole smaller one.
const CHUNK: u64 = 1 << 20;

/// A SendMessage call, and what its result said.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Sent {
    pub id: String,
    pub ts: u64,
    pub to: String,
    pub summary: String,
    pub text: String,
    /// None while no result came back.
    pub ok: Option<bool>,
    pub note: String,
}

/// The session's latest move: its last tool call, or "reply" for a text answer.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Move {
    pub tool: String,
    pub detail: String,
    pub ts: u64,
}

#[derive(Default, Serialize, Deserialize)]
pub struct Transcript {
    pub(crate) offset: u64,
    carry: Vec<u8>,
    pending: HashMap<String, usize>,
    pub sent: Vec<Sent>,
    pub last: Option<Move>,
    pub title: Option<String>,
    pub tokens: FileTotals,
    /// A subagent's transcript.
    pub agent: bool,
    /// From its first prompt: the folder, what started it ("cli", "claude-desktop"…), when, and that prompt's first
    /// line (a terminal session's title when it has none).
    pub cwd: Option<String>,
    pub entrypoint: Option<String>,
    pub started: u64,
    pub prompt: Option<String>,
    /// Last change, in ms since the epoch.
    pub modified: u64,
    /// The file's size when last looked at.
    size: u64,
}

impl Transcript {
    /// Everything the file held when last looked at has been read.
    #[must_use]
    pub fn complete(&self) -> bool {
        self.offset >= self.size
    }
}

/// A file's date in ms since the epoch; 0 when it has none.
pub(crate) fn ms(t: Option<SystemTime>) -> u64 {
    t.and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map_or(0, |d| d.as_millis() as u64)
}

fn clip(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

/// One readable line from markdown: no emphasis, code ticks, heading marks or link targets.
pub fn plain(s: &str) -> String {
    let line = s.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or_default();
    let mut out = String::new();
    let mut rest = line.trim_start_matches('#').trim_start();
    while let Some(i) = rest.find("](") {
        let (head, tail) = rest.split_at(i);
        out.push_str(&head.replacen('[', "", 1));
        rest = tail[2..].split_once(')').map_or("", |(_, after)| after);
    }
    out.push_str(rest);
    clip(&out.replace("**", "").replace('`', ""), 90)
}

fn content(j: &Value) -> impl Iterator<Item = &Value> {
    j.pointer("/message/content").and_then(Value::as_array).into_iter().flatten()
}

/// An assistant line, as far as it is used: the rest is skipped, not copied. The fields stay raw so that one of an odd
/// type reads as absent, and does not fail the whole line.
#[derive(Deserialize)]
pub(crate) struct Line<'a> {
    #[serde(borrow, rename = "type")]
    kind: Option<&'a RawValue>,
    pub timestamp: Option<&'a RawValue>,
    pub cwd: Option<&'a RawValue>,
    pub slug: Option<&'a RawValue>,
    pub message: Option<Message<'a>>,
}

#[derive(Deserialize)]
pub(crate) struct Message<'a> {
    #[serde(borrow)]
    pub id: Option<&'a RawValue>,
    pub model: Option<&'a RawValue>,
    pub usage: Option<&'a RawValue>,
    content: Option<&'a RawValue>,
}

#[derive(Deserialize)]
pub(crate) struct Block<'a> {
    #[serde(borrow, rename = "type")]
    kind: Option<&'a RawValue>,
    pub id: Option<&'a RawValue>,
    pub name: Option<&'a RawValue>,
    input: Option<&'a RawValue>,
    text: Option<&'a RawValue>,
}

impl<'a> Block<'a> {
    pub fn is_tool_use(&self) -> bool {
        string(self.kind).as_deref() == Some("tool_use")
    }
    fn input(&self) -> HashMap<String, &'a RawValue> {
        field(self.input).unwrap_or_default()
    }
}

/// A raw field as `T`; none when it is something else.
fn field<'a, T: Deserialize<'a>>(raw: Option<&'a RawValue>) -> Option<T> {
    serde_json::from_str(raw?.get()).ok()
}

pub(crate) fn string(raw: Option<&RawValue>) -> Option<String> {
    field(raw)
}

/// What a line says whatever came before it in its transcript, so that any thread can take it out.
pub(crate) enum What {
    Title(Option<String>),
    /// An assistant line's: what it spent, the latest move and the messages it sends.
    Said(Option<Box<Spent>>, Option<Move>, Vec<Sent>),
}

/// None for the lines that depend on those before them: `handle` reads these.
pub(crate) fn parse(line: &str, prices: &Prices) -> Option<What> {
    if line.contains("\"type\":\"custom-title\"") {
        let j = serde_json::from_str::<Value>(line).ok().filter(|j| j.get("type").and_then(Value::as_str) == Some("custom-title"));
        return Some(What::Title(j.and_then(|j| Some(j.get("customTitle")?.as_str()?.to_string()))));
    }
    if !line.contains("\"type\":\"assistant\"") {
        return None;
    }
    let nothing = Some(What::Said(None, None, Vec::new()));
    let Ok(j) = serde_json::from_str::<Line>(line) else { return nothing };
    let Some(m) = j.message.as_ref().filter(|_| string(j.kind).as_deref() == Some("assistant")) else { return nothing };
    let blocks: Vec<Block> = field(m.content).unwrap_or_default();
    let ts = string(j.timestamp).as_deref().and_then(crate::sessions::iso_ms).unwrap_or(0);
    let last = if let Some(t) = blocks.iter().rev().find(|b| b.is_tool_use()) {
        let (name, input) = (string(t.name).unwrap_or_default(), t.input());
        let detail = ["description", "summary", "command", "file_path", "query", "url", "pattern", "prompt", "title"]
            .iter()
            .find_map(|k| string(input.get(*k).copied()).filter(|s| !s.is_empty()))
            .map(|s| plain(&s))
            .unwrap_or_default();
        Some(Move { tool: name.rsplit("__").next().unwrap_or(&name).to_string(), detail, ts })
    } else {
        blocks.iter().find_map(|b| string(b.text)).map(|text| Move { tool: "reply".into(), detail: plain(&text), ts })
    };
    let sent = blocks.iter().filter(|b| b.is_tool_use() && string(b.name).as_deref() == Some("SendMessage")).filter_map(|b| {
        let input = b.input();
        let to: Value = field(input.get("to").copied())?;
        let text = |k: &str| string(input.get(k).copied()).unwrap_or_default();
        Some(Sent {
            id: string(b.id)?,
            ts,
            to: to.as_str().map_or_else(|| to.to_string(), str::to_string),
            summary: clip(&text("summary"), 140),
            text: clip(&text("message"), 320),
            ok: None,
            note: String::new(),
        })
    });
    let sent = sent.collect();
    Some(What::Said(m.usage.map(|_| Box::new(Spent::of(prices, &j, m, &blocks, ts))), last, sent))
}

impl What {
    fn count(self, st: &mut Transcript, usage: &mut Usage, now_ms: u64) {
        match self {
            What::Title(title) => st.title = title.or(st.title.take()),
            What::Said(spent, last, sent) => {
                if let Some(spent) = spent {
                    usage.add_spent(&mut st.tokens, *spent, st.agent, now_ms);
                }
                st.last = last.or(st.last.take());
                for m in sent {
                    st.pending.insert(m.id.clone(), st.sent.len());
                    st.sent.push(m);
                }
            }
        }
    }
}

/// Takes from a `user` line what the first prompt says, until there is one.
fn asked(st: &mut Transcript, line: &str) {
    if st.prompt.is_none()
        && line.contains("\"type\":\"user\"")
        && let Ok(j) = serde_json::from_str::<Value>(line)
        && j.get("type").and_then(Value::as_str) == Some("user")
    {
        let s = |k: &str| j.get(k).and_then(Value::as_str).map(str::to_string);
        (st.cwd, st.entrypoint) = (st.cwd.take().or_else(|| s("cwd")), st.entrypoint.take().or_else(|| s("entrypoint")));
        if st.started == 0 {
            st.started = s("timestamp").as_deref().and_then(crate::sessions::iso_ms).unwrap_or(0);
        }
        let text = match j.pointer("/message/content") {
            Some(Value::String(t)) => Some(t.as_str()),
            Some(Value::Array(blocks)) => blocks.iter().find_map(|b| b.get("text").and_then(Value::as_str)),
            _ => None,
        };
        // Tags are the app's own lines (a command's output, a scheduled task), not what someone asked.
        st.prompt = text.filter(|t| !t.trim().is_empty() && !t.trim_start().starts_with('<')).map(plain);
    }
}

fn handle(st: &mut Transcript, line: &str, usage: &mut Usage, now_ms: u64) {
    asked(st, line);
    if let Some(what) = parse(line, &usage.prices) {
        what.count(st, usage, now_ms);
    } else if !st.pending.is_empty() && line.contains("\"tool_result\"") {
        let Ok(j) = serde_json::from_str::<Value>(line) else { return };
        for b in content(&j) {
            let Some(i) = b.get("tool_use_id").and_then(Value::as_str).and_then(|id| st.pending.remove(id)) else { continue };
            let raw = match b.get("content") {
                Some(Value::Array(parts)) => parts.iter().filter_map(|p| p.get("text").and_then(Value::as_str)).collect::<String>(),
                Some(Value::String(s)) => s.clone(),
                _ => String::new(),
            };
            let parsed = serde_json::from_str::<Value>(&raw).ok();
            let m = &mut st.sent[i];
            m.ok = Some(match &parsed {
                Some(r) => r.get("success").and_then(Value::as_bool) != Some(false),
                None => !b.get("is_error").and_then(Value::as_bool).unwrap_or(false),
            });
            m.note = clip(parsed.as_ref().and_then(|r| r.get("message")?.as_str()).unwrap_or(&raw), 220);
        }
    }
}

/// A part of a transcript, for one thread to read and parse: the lines that begin between `from` and `to`.
struct Part<'a> {
    path: &'a Path,
    /// Where this reading of the file began, and what the one before left there of a line.
    first: Option<Vec<u8>>,
    from: u64,
    to: u64,
    /// Up to where this reading goes: the part's last line can end after `to`, not after this.
    end: u64,
}

/// What a thread found in a `Part`.
#[derive(Default)]
struct Chunk {
    /// Its whole lines.
    data: Vec<u8>,
    /// What they say, each with where it is; `handle` reads the lines between them when they matter.
    found: Vec<(Range<usize>, What)>,
    /// The line that the reading's end cuts, empty when it cuts none. None when no line begins in the part.
    carry: Option<Vec<u8>>,
}

/// The lines of `data`, which ends with a line break, with where each one is.
fn lines(data: &[u8]) -> impl Iterator<Item = (Range<usize>, &[u8])> {
    data.split_inclusive(|b| *b == b'\n').scan(0, |at, line| {
        let from = *at;
        *at += line.len();
        Some((from..*at, &line[..line.len() - 1]))
    })
}

/// Reads the next `len` bytes into `data`; none when they are not there.
fn more(f: &mut fs::File, len: u64, data: &mut Vec<u8>) -> Option<()> {
    (f.take(len).read_to_end(data).ok()? as u64 == len).then_some(())
}

impl Part<'_> {
    /// None when the file can't be read, or no longer goes that far.
    fn read(self, prices: &Prices) -> Option<Chunk> {
        let mut f = fs::File::open(self.path).ok()?;
        let is_break = |b: &u8| *b == b'\n';
        // The byte before a later part says whether a line begins right at `from`.
        let from = self.from - u64::from(self.first.is_none());
        f.seek(SeekFrom::Start(from)).ok()?;
        let later = self.first.is_none();
        let mut data = self.first.unwrap_or_default();
        data.reserve((self.to - from) as usize);
        more(&mut f, self.to - from, &mut data)?;
        if later {
            let Some(i) = data.iter().position(is_break).filter(|i| i + 1 < data.len()) else { return Some(Chunk::default()) };
            data.drain(..=i);
        }
        let mut at = self.to;
        while data.last().is_some_and(|b| !is_break(b)) && at < self.end {
            let (seen, len) = (data.len(), (self.end - at).min(64 << 10));
            more(&mut f, len, &mut data)?;
            at += len;
            let end = data[seen..].iter().position(is_break).map_or(data.len(), |i| seen + i + 1);
            data.truncate(end);
        }
        let carry = data.split_off(data.iter().rposition(is_break).map_or(0, |i| i + 1));
        let found = lines(&data).filter_map(|(at, line)| Some((at, parse(&String::from_utf8_lossy(line), prices)?))).collect();
        Some(Chunk { data, found, carry: Some(carry) })
    }
}

impl Chunk {
    fn count(self, st: &mut Transcript, usage: &mut Usage, now_ms: u64) {
        let end = self.data.len();
        let mut from = 0;
        // The last one stands for the end.
        for (at, what) in self.found.into_iter().map(|(at, what)| (at, Some(what))).chain([(end..end, None)]) {
            for (_, line) in lines(&self.data[from..at.start]) {
                // Nothing else in them is used.
                if st.prompt.is_some() && st.pending.is_empty() {
                    break;
                }
                handle(st, &String::from_utf8_lossy(line), usage, now_ms);
            }
            from = at.end;
            if let Some(what) = what {
                // A prompt's line can hold another kind of line in a nested object.
                if st.prompt.is_none() {
                    asked(st, &String::from_utf8_lossy(&self.data[at]));
                }
                what.count(st, usage, now_ms);
            }
        }
        if let Some(carry) = self.carry {
            st.carry = carry;
        }
    }
}

/// `Transcripts` as they are kept, each one still JSON.
#[derive(Deserialize)]
pub(crate) struct SavedTranscripts<'a> {
    #[serde(borrow)]
    files: HashMap<PathBuf, &'a RawValue>,
}

#[derive(Default, Serialize)]
pub struct Transcripts {
    pub files: HashMap<PathBuf, Transcript>,
    /// How many threads read and parse; none: all the computer can run but two, left to the rest of it.
    #[serde(skip)]
    pub threads: Option<usize>,
}

impl Transcripts {
    /// Bytes read so far, over every file.
    #[must_use]
    pub fn read_bytes(&self) -> u64 {
        self.files.values().map(|t| t.offset).sum()
    }

    /// Reads back what was kept; none when a transcript is not one. What each reply spent is nearly all of it, on a large
    /// history: several threads parse a transcript each.
    pub(crate) fn restore(saved: SavedTranscripts) -> Option<Transcripts> {
        let files: Vec<_> = saved.files.into_iter().collect();
        let parsed = threads::each(threads::most(), &files, |(_, t)| serde_json::from_str::<Transcript>(t.get()).ok());
        let files = files.into_iter().zip(parsed).map(|((path, _), t)| Some((path, t?))).collect::<Option<_>>()?;
        Some(Transcripts { files, ..Default::default() })
    }

    /// Those that counted replies without keeping what each one spent: format 1 of the history did not have it.
    #[must_use]
    pub fn not_itemized(&self) -> Vec<PathBuf> {
        self.files.iter().filter(|(_, t)| !t.tokens.itemized()).map(|(f, _)| f.clone()).collect()
    }

    /// Reads `path` again as far as it was read, for what each of its replies spent. Nothing is counted again, and
    /// nothing changes when it is gone.
    pub fn itemize(&mut self, path: &Path) {
        let Some(st) = self.files.get_mut(path) else { return };
        let mut alone = Transcripts { threads: self.threads, ..Default::default() };
        alone.files.insert(path.to_path_buf(), Transcript { agent: st.agent, size: st.offset, ..Default::default() });
        alone.read(&[path.to_path_buf()], &mut Usage::default(), 0, &mut { u64::MAX });
        if let Some(again) = alone.files.remove(path).filter(|t| t.offset == st.offset) {
            st.tokens.itemize(again.tokens);
        }
    }

    /// Notes what the file system just said of `path`: `read` goes up to there without asking it again.
    pub fn look(&mut self, path: &Path, md: &fs::Metadata) {
        let st = self
            .files
            .entry(path.to_path_buf())
            .or_insert_with(|| Transcript { agent: path.components().any(|c| c.as_os_str() == "subagents"), ..Default::default() });
        if md.len() < st.offset {
            *st = Transcript { agent: st.agent, ..Default::default() }; // rewritten from scratch
        }
        st.modified = ms(md.modified().ok());
        st.size = md.len();
    }

    /// Reads what `paths` had gained when last looked at, in their order, at most `budget` bytes (taken from it):
    /// the rest waits for a later call. Returns how many are done with, from the first one: read to that end, or that
    /// can't be. Several threads read and parse, a few chunks ahead; this one counts what they found, one chunk after
    /// the other, so the totals are the same whatever their number.
    pub fn read(&mut self, paths: &[PathBuf], usage: &mut Usage, now_ms: u64, budget: &mut u64) -> usize {
        let all = || std::thread::available_parallelism().map_or(1, |n| n.get().saturating_sub(2).max(1));
        // No more threads than there are parts to read: a step that finds nothing new starts none.
        let parts = paths.iter().filter_map(|p| self.files.get(p)).filter(|st| !st.complete());
        let parts = parts.flat_map(|st| (st.offset..st.size).step_by(CHUNK as usize));
        let threads = parts.take(self.threads.unwrap_or_else(all)).count();
        if threads == 0 {
            return paths.len();
        }
        let prices = usage.prices.clone();
        let (ask, asked) = mpsc::channel::<(Part, mpsc::Sender<Option<Chunk>>)>();
        let asked = Mutex::new(asked);
        std::thread::scope(|s| {
            for _ in 0..threads {
                s.spawn(|| {
                    loop {
                        let next = asked.lock().expect("no thread panics with it").recv();
                        let Ok((part, back)) = next else { break };
                        back.send(part.read(&prices)).ok();
                    }
                });
            }
            let ask = ask; // dropped at the end, which ends the threads
            // What is asked for and not counted yet, and up to where: file `done`, from which byte to which.
            let (mut ahead, mut done, mut file) = (VecDeque::new(), 0, None);
            loop {
                while ahead.len() < 4 * threads && done < paths.len() {
                    let path = paths[done].as_path();
                    let st = self.files.get(path);
                    let (from, end) = file.or(st.map(|st| (st.offset, st.size))).unwrap_or_default();
                    if from >= end {
                        (done, file) = (done + 1, None);
                        continue;
                    }
                    if *budget == 0 {
                        break;
                    }
                    let to = end.min(from + CHUNK.min(*budget));
                    let first = st.filter(|_| file.is_none()).map(|st| st.carry.clone());
                    let (back, chunk) = mpsc::channel();
                    let part = Part { path, first, from, to, end: end.min(from.saturating_add(*budget)) };
                    ask.send((part, back)).expect("the threads wait for more");
                    ahead.push_back((path, from, to, chunk));
                    (*budget, file) = (*budget - (to - from), Some((to, end)));
                }
                let Some((path, from, to, chunk)) = ahead.pop_front() else { return done };
                // None when a part before this one could not be read.
                let Some(st) = self.files.get_mut(path).filter(|st| st.offset == from) else { continue };
                if let Ok(Some(chunk)) = chunk.recv() {
                    st.offset = to;
                    chunk.count(st, usage, now_ms);
                } else {
                    st.size = st.offset; // done with until `look` sees it again, or the next call would stop here too
                }
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_within_a_budget_then_finishes() {
        let dir = std::env::temp_dir().join(format!("mdb-budget-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("t.jsonl");
        let line = r#"{"type":"user","timestamp":"2026-10-31T01:00:00Z","message":{"content":"hi"}}"#;
        fs::write(&path, format!("{line}\n").repeat(100)).unwrap();
        let (mut t, mut usage) = (Transcripts::default(), Usage::default());
        let mut budget = 1000;
        t.look(&path, &fs::metadata(&path).unwrap());
        let paths = [path];
        assert_eq!(t.read(&paths, &mut usage, 0, &mut budget), 0);
        assert_eq!((budget, t.read_bytes()), (0, 1000), "the whole budget is used");
        budget = u64::MAX;
        assert_eq!(t.read(&paths, &mut usage, 0, &mut budget), 1);
        assert!(t.files[&paths[0]].complete());
        fs::remove_dir_all(&dir).ok();
    }

    /// One that is gone since it was looked at, with more to read than a step may, does not hold up those after it.
    #[test]
    fn a_transcript_that_cannot_be_read_is_passed_over() {
        let dir = std::env::temp_dir().join(format!("mdb-gone-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let paths = ["gone.jsonl", "there.jsonl"].map(|f| dir.join(f));
        fs::File::create(&paths[0]).unwrap().set_len(4 * CHUNK).unwrap();
        fs::write(&paths[1], "{}\n").unwrap();
        let (mut t, mut usage) = (Transcripts::default(), Usage::default());
        for path in &paths {
            t.look(path, &fs::metadata(path).unwrap());
        }
        fs::remove_file(&paths[0]).unwrap();
        t.read(&paths, &mut usage, 0, &mut { 2 * CHUNK });
        assert_eq!(t.read(&paths, &mut usage, 0, &mut { 2 * CHUNK }), 2);
        assert_eq!((t.files[&paths[0]].offset, t.files[&paths[1]].offset), (0, 3));
        fs::remove_dir_all(&dir).ok();
    }

    /// What the first prompt's line says is taken whatever other lines it holds in a nested object.
    #[test]
    fn a_prompt_that_holds_another_line() {
        let dir = std::env::temp_dir().join(format!("mdb-nested-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let (mut t, mut usage) = (Transcripts::default(), Usage::default());
        for kind in ["assistant", "custom-title"] {
            let path = dir.join(format!("{kind}.jsonl"));
            let line = serde_json::json!({ "type": "user", "cwd": "/srv/api", "entrypoint": "cli", "timestamp": "2026-10-31T01:00:00Z",
                "message": { "content": "Fix it" }, "from": { "type": kind, "customTitle": "No" } });
            fs::write(&path, format!("{line}\n")).unwrap();
            t.look(&path, &fs::metadata(&path).unwrap());
            t.read(std::slice::from_ref(&path), &mut usage, 0, &mut { u64::MAX });
            let st = &t.files[&path];
            let said = (st.prompt.as_deref(), st.cwd.as_deref(), st.entrypoint.as_deref(), st.started > 0, st.title.as_deref());
            assert_eq!(said, (Some("Fix it"), Some("/srv/api"), Some("cli"), true, None), "{kind}");
        }
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_sent_message_and_its_result() {
        let mut st = Transcript::default();
        let mut usage = Usage::default();
        handle(
            &mut st,
            r#"{"type":"assistant","timestamp":"2026-10-31T01:00:00Z","message":{"content":[{"type":"tool_use","id":"t1","name":"SendMessage","input":{"to":"x","summary":"s","message":"m"}}]}}"#,
            &mut usage,
            0,
        );
        handle(
            &mut st,
            r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t1","content":[{"type":"text","text":"{\"success\":false,\"message\":\"nope\"}"}]}]}}"#,
            &mut usage,
            0,
        );
        assert_eq!((st.sent.len(), st.sent[0].ok, st.sent[0].note.as_str(), st.pending.len()), (1, Some(false), "nope", 0));
        assert_eq!(st.last.as_ref().map(|m| m.tool.as_str()), Some("SendMessage"));
    }

    #[test]
    fn readable_lines() {
        assert_eq!(plain("\n## **Done**: see [the PR](https://x/1) and `cargo test`\nmore"), "Done: see the PR and cargo test");
    }
}
