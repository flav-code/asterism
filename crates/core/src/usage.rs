//! Token usage read from transcripts: per day and model, per hour, per minute (the last two hours), tools,
//! the biggest reply. A reply spans several transcript lines and forks copy history, so everything is counted
//! once per message id (and tool calls once per tool_use id), from the reply's most complete line.
use crate::transcripts::{Block, Line, Message, string};
use chrono::{Local, TimeZone};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use serde_json::value::RawValue;
use std::collections::{BTreeMap, HashMap, HashSet};

/// What a model's tokens cost, in $ per million.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Rates {
    pub input: f64,
    pub output: f64,
    pub cache_read: f64,
    /// Cache writes kept for 5 minutes, then those kept for an hour.
    pub cache_write: f64,
    pub cache_write_1h: f64,
}

/// A model's Anthropic API price.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Price {
    pub rates: Rates,
    /// What fast mode multiplies the price by.
    pub fast: f64,
    pub long: Option<LongPrompt>,
}

/// The rates of a whole request whose prompt, cache included, has more tokens than `above`.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct LongPrompt {
    pub above: u64,
    pub rates: Rates,
}

/// The price of each model, by priced id (see `model_id`), and the day they were read. A model that is not here counts
/// for $0 and is named under the usage tab.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Prices {
    /// "YYYY-MM-DD".
    pub date: String,
    models: BTreeMap<String, Price>,
}

/// The published prices of `BUILT_IN_DATE`: input, output, cache read. They count for what the public list lacks, and
/// for everything until it was fetched once.
const BUILT_IN: &[(&str, f64, f64, f64)] = &[
    ("claude-fable-5-2", 8.0, 40.0, 0.2),
    ("claude-mythos-5-2", 8.0, 40.0, 0.2),
    ("claude-fable-5-1", 10.0, 50.0, 0.25),
    ("claude-mythos-5-1", 10.0, 50.0, 0.25),
    ("claude-fable-5", 10.0, 50.0, 1.0),
    ("claude-mythos-5", 10.0, 50.0, 1.0),
    ("claude-opus-5-6", 4.0, 20.0, 0.2),
    ("claude-opus-5-5", 4.0, 20.0, 0.2),
    ("claude-opus-5", 5.0, 25.0, 0.5),
    ("claude-opus-4-8", 5.0, 25.0, 0.5),
    ("claude-opus-4-7", 5.0, 25.0, 0.5),
    ("claude-opus-4-6", 5.0, 25.0, 0.5),
    ("claude-opus-4-5", 5.0, 25.0, 0.5),
    ("claude-opus-4-1", 15.0, 75.0, 1.5),
    ("claude-opus-4", 15.0, 75.0, 1.5),
    ("claude-sonnet-5-6", 2.0, 10.0, 0.1),
    ("claude-sonnet-5-5", 2.0, 10.0, 0.1),
    ("claude-sonnet-5", 2.0, 10.0, 0.2),
    ("claude-sonnet-4-6", 3.0, 15.0, 0.3),
    ("claude-sonnet-4-5", 3.0, 15.0, 0.3),
    ("claude-sonnet-4", 3.0, 15.0, 0.3),
    ("claude-haiku-5-5", 0.1, 0.5, 0.01),
    ("claude-haiku-4-5", 1.0, 5.0, 0.1),
];
const BUILT_IN_DATE: &str = "2026-12-21";
/// Fast mode costs twice, where the list does not say.
const FAST: f64 = 2.0;

/// Cache writes cost 1.25× the input (kept 5 minutes) or 2× (an hour), where the list does not say.
fn rates(input: f64, output: f64, cache_read: f64) -> Rates {
    Rates { input, output, cache_read, cache_write: input * 1.25, cache_write_1h: input * 2.0 }
}

impl Default for Prices {
    fn default() -> Self {
        let mut models: BTreeMap<String, Price> = BUILT_IN
            .iter()
            .map(|&(model, i, o, cr)| (model.to_string(), Price { rates: rates(i, o, cr), fast: FAST, long: None }))
            .collect();
        if let Some(p) = models.get_mut("claude-haiku-5-5") {
            p.long = Some(LongPrompt { above: 100_000, rates: rates(0.5, 2.5, 0.05) });
        }
        Prices { date: BUILT_IN_DATE.into(), models }
    }
}

impl Prices {
    /// The Anthropic rows of LiteLLM's public list, read on `date`; none when it has no usable one. A row without a
    /// valid input, output or cache read price is left out.
    #[must_use]
    pub fn from_list(list: &Value, date: &str) -> Option<Prices> {
        let mut models = BTreeMap::new();
        for (key, row) in list.as_object()? {
            if row.get("litellm_provider").and_then(Value::as_str) != Some("anthropic") {
                continue;
            }
            let (id, Some(price)) = (model_id(key), listed(row)) else { continue };
            // "claude-opus-4-6" says it for "claude-opus-4-6-20260205" too, whichever comes first.
            if id == key || !models.contains_key(id) {
                models.insert(id.to_string(), price);
            }
        }
        (!models.is_empty()).then(|| Prices { date: date.to_string(), models })
    }

    /// These prices with the built-in ones for the models they lack. The newer of the two wins: a list kept on disk
    /// can be older than this version.
    #[must_use]
    pub fn with_built_in(self) -> Prices {
        let built_in = Prices::default();
        let (mut older, newer) = if self.date < built_in.date { (self, built_in) } else { (built_in, self) };
        older.models.extend(newer.models);
        Prices { date: newer.date, models: older.models }
    }

    /// The price of a model, as a transcript names it.
    #[must_use]
    pub fn get(&self, model: &str) -> Option<&Price> {
        self.models.get(model_id(model))
    }
}

/// The price a row of the list gives, from its $ per token.
fn listed(row: &Value) -> Option<Price> {
    // Rounded to a millionth of a $: 4e-6 a token is 4 $ per million, not 3.9999999999999996.
    let valid = |v: &Value| v.as_f64().map(|x| (x * 1e12).round() / 1e6).filter(|x| x.is_finite() && *x >= 0.0);
    let read = |suffix: &str| {
        let price = |name: &str| row.get(format!("{name}{suffix}")).and_then(valid);
        let base = rates(price("input_cost_per_token")?, price("output_cost_per_token")?, price("cache_read_input_token_cost")?);
        Some(Rates {
            cache_write: price("cache_creation_input_token_cost").unwrap_or(base.cache_write),
            cache_write_1h: price("cache_creation_input_token_cost_above_1hr").unwrap_or(base.cache_write_1h),
            ..base
        })
    };
    let above = |k: &String| k.strip_prefix("input_cost_per_token_above_")?.strip_suffix("k_tokens")?.parse::<u32>().ok();
    let long = match row.as_object()?.keys().filter_map(above).min() {
        Some(k) => Some(LongPrompt { above: u64::from(k) * 1000, rates: read(&format!("_above_{k}k_tokens"))? }),
        None => None,
    };
    let fast = row.pointer("/provider_specific_entry/fast").and_then(Value::as_f64).filter(|x| x.is_finite() && *x > 0.0);
    Some(Price { rates: read("")?, fast: fast.unwrap_or(FAST), long })
}

/// "claude-opus-4-8[1m]" or "claude-haiku-4-5-20251001" → the priced id.
#[must_use]
pub fn model_id(m: &str) -> &str {
    let m = m.split('[').next().unwrap_or(m);
    match m.rsplit_once('-') {
        Some((head, date)) if date.len() == 8 && date.bytes().all(|b| b.is_ascii_digit()) => head,
        _ => m,
    }
}

/// A model's family ("Opus", "Sonnet"…), "Other" for one that is none of them.
#[must_use]
pub fn family(m: &str) -> &'static str {
    match m {
        m if m.contains("fable") || m.contains("mythos") => "Fable",
        m if m.contains("opus") => "Opus",
        m if m.contains("sonnet") => "Sonnet",
        m if m.contains("haiku") => "Haiku",
        _ => "Other",
    }
}

fn n(u: &Value, k: &str) -> f64 {
    u.get(k).and_then(Value::as_f64).unwrap_or(0.0)
}

/// What a reply, or a call to an advisor model, spent: all that its cost depends on but the price. It is written as a
/// list, without the names: a long history has a million of them.
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(into = "(u32, u32, u32, u32, u32, u32, bool)")]
pub struct Use {
    /// As in `Usage::minute`.
    minute: u32,
    i: u32,
    o: u32,
    cr: u32,
    cw: u32,
    /// The part of `cw` kept for an hour.
    cw1h: u32,
    fast: bool,
}

impl From<Use> for (u32, u32, u32, u32, u32, u32, bool) {
    fn from(u: Use) -> Self {
        (u.minute, u.i, u.o, u.cr, u.cw, u.cw1h, u.fast)
    }
}

impl Use {
    fn of(u: &Value, ts: u64) -> Use {
        Use {
            minute: (ts / 60_000) as u32,
            i: n(u, "input_tokens") as u32,
            o: n(u, "output_tokens") as u32,
            cr: n(u, "cache_read_input_tokens") as u32,
            cw: n(u, "cache_creation_input_tokens") as u32,
            cw1h: u.get("cache_creation").map_or(0.0, |c| n(c, "ephemeral_1h_input_tokens")) as u32,
            fast: u.get("speed").and_then(Value::as_str) == Some("fast"),
        }
    }
    /// Every token of it.
    fn all(&self) -> u64 {
        [self.i, self.o, self.cr, self.cw].into_iter().map(u64::from).sum()
    }
    fn cost(&self, price: &Price) -> f64 {
        let [i, o, cr, cw, cw1h] = [self.i, self.o, self.cr, self.cw, self.cw1h].map(f64::from);
        let k = if self.fast { price.fast } else { 1.0 };
        let r = price.long.filter(|l| i + cr + cw > l.above as f64).map_or(price.rates, |l| l.rates);
        k * (i * r.input + o * r.output + cr * r.cache_read + (cw - cw1h) * r.cache_write + cw1h * r.cache_write_1h) / 1e6
    }
    /// As totals, at the model's price when it is known. An advisor call is no reply: `n_replies` is 0.
    fn totals(&self, price: Option<&Price>, n_replies: u64) -> Totals {
        let [i, o, cr, cw] = [self.i, self.o, self.cr, self.cw].map(u64::from);
        Totals { i, o, cr, cw, n: n_replies, usd: price.map_or(0.0, |p| self.cost(p)), np: u64::from(price.is_none()) }
    }
}

/// The part of the totals of `uses` that the price of their model decides.
fn value(price: Option<&Price>, uses: &[Use]) -> Totals {
    let usd = price.map_or(0.0, |p| uses.iter().map(|u| u.cost(p)).sum());
    Totals { usd, np: if price.is_none() { uses.len() as u64 } else { 0 }, ..Default::default() }
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Totals {
    pub i: u64,
    pub o: u64,
    pub cr: u64,
    pub cw: u64,
    /// Replies.
    pub n: u64,
    pub usd: f64,
    /// Replies of a model with no known price: they are in the tokens above, and count for nothing in `usd`.
    #[serde(default)]
    pub np: u64,
}

impl Totals {
    /// Adds `r` to these totals.
    pub fn add(&mut self, r: &Totals) {
        (self.i, self.o, self.cr, self.cw, self.n, self.usd, self.np) =
            (self.i + r.i, self.o + r.o, self.cr + r.cr, self.cw + r.cw, self.n + r.n, self.usd + r.usd, self.np + r.np);
    }
    /// Takes `r`, added before, back out. True when nothing is left.
    fn take(&mut self, r: &Totals) -> bool {
        // Never below zero: a minute about to be trimmed may not have counted `r`.
        let less = u64::saturating_sub;
        (self.i, self.o, self.cr, self.cw) = (less(self.i, r.i), less(self.o, r.o), less(self.cr, r.cr), less(self.cw, r.cw));
        (self.n, self.usd, self.np) = (less(self.n, r.n), (self.usd - r.usd).max(0.0), less(self.np, r.np));
        self.n == 0 && self.all() == 0
    }
    /// Every token the model processed.
    #[must_use]
    pub fn all(&self) -> u64 {
        self.i + self.o + self.cr + self.cw
    }
}

/// A counted reply: what to take back out when a more complete line of it comes.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct Reply {
    id: String,
    /// Its line's time, in ms since the epoch.
    ts: u64,
    /// Totals per model, as the transcript names it: the reply's own, then its calls to an advisor model.
    parts: Vec<(String, Totals)>,
    /// What each part spent, until it is counted: `FileTotals::spent` keeps it from then on.
    #[serde(skip)]
    uses: Vec<Use>,
}

impl Reply {
    fn of(prices: &Prices, m: &Message, ts: u64) -> Option<Reply> {
        let (id, model) = (string(m.id)?, string(m.model)?);
        let u: Value = serde_json::from_str(m.usage?.get()).ok()?;
        let own = Use::of(&u, ts);
        // A continued transcript can start with a copy of a real reply whose counters are all zero.
        if model == "<synthetic>" || own.all() == 0 {
            return None;
        }
        let own_totals = own.totals(prices.get(&model), 1);
        let (mut parts, mut uses) = (vec![(model, own_totals)], vec![own]);
        // Calls to an advisor model are not in the reply's own counters; the "message" iterations are.
        for it in u.get("iterations").and_then(Value::as_array).into_iter().flatten() {
            if it.get("type").and_then(Value::as_str) == Some("advisor_message")
                && let Some(advisor) = it.get("model").and_then(Value::as_str)
            {
                let call = Use::of(it, ts);
                if call.all() > 0 {
                    parts.push((advisor.to_string(), call.totals(prices.get(advisor), 0)));
                    uses.push(call);
                }
            }
        }
        Some(Reply { id, ts, parts, uses })
    }
    fn tokens(&self) -> u64 {
        self.parts.iter().map(|(_, t)| t.all()).sum()
    }
}

/// What an assistant line spent, taken out of it at some prices, for `Usage::add_spent` to count.
pub struct Spent {
    /// Its tool calls: id, and name without its server's.
    tools: Vec<(String, String)>,
    /// None when it counts for nothing.
    reply: Option<Reply>,
    cwd: Option<String>,
    slug: Option<String>,
}

impl Spent {
    pub(crate) fn of(prices: &Prices, line: &Line, m: &Message, blocks: &[Block], ts: u64) -> Spent {
        let tools = blocks.iter().filter(|b| b.is_tool_use()).filter_map(|b| {
            let name = string(b.name)?;
            Some((string(b.id)?, name.rsplit("__").next().unwrap_or(&name).to_string()))
        });
        Spent { tools: tools.collect(), reply: Reply::of(prices, m, ts), cwd: string(line.cwd), slug: string(line.slug) }
    }
}

/// One transcript's own totals: overall, per local day and per local hour.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct FileTotals {
    pub total: Totals,
    pub days: BTreeMap<String, Totals>,
    #[serde(default)]
    pub hours: BTreeMap<String, Totals>,
    /// What was spent in each local hour, in the order it was read, by model as the transcript names it: a new price
    /// counts from there. Format 1 of the history did not keep it: see `itemized`.
    #[serde(default)]
    spent: BTreeMap<String, Vec<(String, Vec<Use>)>>,
    pub cwd: Option<String>,
    pub slug: Option<String>,
    /// The last reply counted, kept on disk too: a launch can fall between two of its lines.
    /// shortcut: only a file's last reply can grow, not one first read from a fork's partial copy (0.02 % of the output
    /// tokens are missed), keep the amounts of every reply if that rises.
    last: Option<Reply>,
}

impl FileTotals {
    /// Whether `spent` has all that was counted.
    pub(crate) fn itemized(&self) -> bool {
        self.spent.values().flatten().flat_map(|(_, uses)| uses).map(Use::all).sum::<u64>() == self.total.all()
    }

    /// Takes `spent` from `alone`: the same part of the same transcript, counted as if there were no other. A fork
    /// starts with the replies it copied, so those that another transcript counted are the first ones.
    pub(crate) fn itemize(&mut self, alone: FileTotals) {
        let (mut copied, mut spent) = (alone.total.all().saturating_sub(self.total.all()), alone.spent);
        for (_, uses) in spent.values_mut().flatten() {
            let first = uses.iter().take_while(|u| {
                let is = u.all() <= copied;
                copied -= if is { u.all() } else { 0 };
                is
            });
            let first = first.count();
            uses.drain(..first);
            if !uses.is_empty() {
                break;
            }
        }
        self.spent = spent;
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Biggest {
    pub o: u64,
    pub ts: u64,
    pub model: String,
}

/// What a day's or an hour's totals are counted by.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct DayKey {
    /// The local day, "YYYY-MM-DD", or hour, "YYYY-MM-DDTHH".
    pub day: String,
    /// The priced model id.
    pub model: String,
    /// Whether a subagent spent it.
    pub agent: bool,
}

/// A map whose keys are not text, written as a list of pairs: JSON only has text keys.
mod pairs {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};
    use std::collections::HashMap;
    use std::hash::Hash;

    pub fn serialize<K: Serialize, V: Serialize, S: Serializer>(map: &HashMap<K, V>, s: S) -> Result<S::Ok, S::Error> {
        s.collect_seq(map)
    }

    pub fn deserialize<'de, K, V, D>(d: D) -> Result<HashMap<K, V>, D::Error>
    where
        K: Deserialize<'de> + Eq + Hash,
        V: Deserialize<'de>,
        D: Deserializer<'de>,
    {
        Ok(Vec::<(K, V)>::deserialize(d)?.into_iter().collect())
    }
}

/// Everything counted so far, across all transcripts.
#[derive(Default, Serialize, Deserialize)]
pub struct Usage {
    /// What its dollars were counted with, but those `reprice` could not bring to them.
    pub prices: Prices,
    seen: HashSet<String>,
    tool_ids: HashSet<String>,
    #[serde(with = "pairs")]
    pub day: HashMap<DayKey, Totals>,
    /// By model too: a range of hours lists its models, as one of days does.
    #[serde(with = "pairs")]
    pub hour: HashMap<DayKey, Totals>,
    /// Minute (ms since the epoch / 60 000) → totals, the last two hours only.
    pub minute: BTreeMap<u64, Totals>,
    pub tools: HashMap<String, u64>,
    pub unpriced: HashMap<String, u64>,
    pub biggest: Option<Biggest>,
    /// The earliest reply, in ms since the epoch.
    pub first: u64,
    /// Grows with every counted reply: a cheap "did anything change".
    pub version: u64,
}

/// The local day and hour of a moment, as in `DayKey`.
fn day_and_hour(ms: u64) -> (String, String) {
    let at = Local.timestamp_millis_opt(ms as i64).single();
    let text = |f: &str| at.map_or_else(String::new, |d| d.format(f).to_string());
    (text("%Y-%m-%d"), text("%Y-%m-%dT%H"))
}

/// The local day of a moment, "YYYY-MM-DD".
pub fn day_key(ms: u64) -> String {
    Local.timestamp_millis_opt(ms as i64).single().map_or_else(String::new, |d| d.format("%Y-%m-%d").to_string())
}

impl Usage {
    /// Reads back a usage from the JSON of its fields; none when it is not one. The ids are nearly all of it, two million on a large
    /// history: each kind is parsed on its own thread.
    pub(crate) fn restore(mut parts: HashMap<&str, &RawValue>) -> Option<Usage> {
        let none = serde_json::from_str("[]").ok()?;
        let (seen, tool_ids) = (parts.insert("seen", none)?, parts.insert("tool_ids", none)?);
        let set = |raw: &RawValue| Some(serde_json::from_str::<Vec<String>>(raw.get()).ok()?.into_iter().collect::<HashSet<_>>());
        std::thread::scope(|s| {
            let (seen, tool_ids) = (s.spawn(|| set(seen)), s.spawn(|| set(tool_ids)));
            let rest = serde_json::to_string(&parts).and_then(|rest| serde_json::from_str::<Usage>(&rest));
            Some(Usage { seen: seen.join().ok()??, tool_ids: tool_ids.join().ok()??, ..rest.ok()? })
        })
    }

    /// Counts what one assistant line spent, in a transcript whose totals are `file`. `agent`: it is a subagent's.
    pub fn add_spent(&mut self, file: &mut FileTotals, line: Spent, agent: bool, now_ms: u64) {
        for (id, name) in line.tools {
            if self.tool_ids.insert(id) {
                *self.tools.entry(name).or_default() += 1;
            }
        }
        let Some(reply) = line.reply else { return };
        if let Some(old) = file.last.take_if(|old| old.id == reply.id && old.tokens() < reply.tokens()) {
            self.uncount(file, &old, agent);
        } else if !self.seen.insert(reply.id.clone()) {
            return;
        }
        self.count(file, &reply, agent, now_ms);
        if file.cwd.is_none() {
            (file.cwd, file.slug) = (line.cwd, line.slug);
        }
        let ((model, own), ts) = (&reply.parts[0], reply.ts);
        if self.biggest.as_ref().is_none_or(|b| own.o > b.o) {
            self.biggest = Some(Biggest { o: own.o, ts, model: model.clone() });
        }
        if self.first == 0 || ts < self.first {
            self.first = ts;
        }
        file.last = Some(reply);
        self.version += 1;
    }

    /// Adds a reply to every total it belongs to.
    fn count(&mut self, file: &mut FileTotals, reply: &Reply, agent: bool, now_ms: u64) {
        let (day, hour) = day_and_hour(reply.ts);
        for ((model, t), spent) in reply.parts.iter().zip(&reply.uses) {
            let key = |at: &str| DayKey { day: at.to_string(), model: model_id(model).to_string(), agent };
            self.day.entry(key(&day)).or_default().add(t);
            self.hour.entry(key(&hour)).or_default().add(t);
            if now_ms.saturating_sub(reply.ts) < 2 * 3_600_000 {
                self.minute.entry(reply.ts / 60_000).or_default().add(t);
            }
            if t.np > 0 {
                *self.unpriced.entry(model.clone()).or_default() += t.np;
            }
            file.total.add(t);
            file.days.entry(day.clone()).or_default().add(t);
            file.hours.entry(hour.clone()).or_default().add(t);
            let of_hour = file.spent.entry(hour.clone()).or_default();
            match of_hour.last_mut().filter(|(m, _)| m == model) {
                Some((_, uses)) => uses.push(*spent),
                None => of_hour.push((model.clone(), vec![*spent])),
            }
        }
    }

    /// Takes a transcript's last reply back out of all that `count` added it to. An entry left with nothing in it is
    /// removed.
    fn uncount(&mut self, file: &mut FileTotals, reply: &Reply, agent: bool) {
        let ((day, hour), minute) = (day_and_hour(reply.ts), reply.ts / 60_000);
        for (model, t) in &reply.parts {
            let key = |at: &str| DayKey { day: at.to_string(), model: model_id(model).to_string(), agent };
            for (map, key) in [(&mut self.day, key(&day)), (&mut self.hour, key(&hour))] {
                if map.get_mut(&key).is_some_and(|x| x.take(t)) {
                    map.remove(&key);
                }
            }
            if self.minute.get_mut(&minute).is_some_and(|x| x.take(t)) {
                self.minute.remove(&minute);
            }
            if let Some(x) = self.unpriced.get_mut(model) {
                *x = x.saturating_sub(t.np);
                if *x == 0 {
                    self.unpriced.remove(model);
                }
            }
            file.total.take(t);
            for (map, at) in [(&mut file.days, &day), (&mut file.hours, &hour)] {
                if map.get_mut(at).is_some_and(|x| x.take(t)) {
                    map.remove(at);
                }
            }
            // Each part is the last one of its hour. Format 1 kept none.
            let Some(of_hour) = file.spent.get_mut(&hour) else { continue };
            if of_hour.last_mut().is_some_and(|(_, uses)| uses.pop().is_some() && uses.is_empty()) {
                of_hour.pop();
            }
            if of_hour.is_empty() {
                file.spent.remove(&hour);
            }
        }
    }

    /// Brings the dollars to `prices`, in `files` too: the totals of every transcript, and whether it is a subagent's.
    /// The tokens and the replies do not move, and what `spent` lacks keeps the cost it was counted at.
    pub fn reprice<'a>(&mut self, files: impl Iterator<Item = (&'a mut FileTotals, bool)>, prices: &Prices) {
        let old = std::mem::replace(&mut self.prices, prices.clone());
        for (file, agent) in files {
            // Its last reply can still be taken back out: at the new prices then. Its parts are the last ones of its hour.
            if let Some(last) = &mut file.last
                && let Some(of_hour) = file.spent.get(&day_and_hour(last.ts).1)
            {
                let uses = of_hour.iter().flat_map(|(_, uses)| uses).rev();
                for ((model, t), u) in last.parts.iter_mut().rev().zip(uses) {
                    *t = u.totals(prices.get(model), t.n);
                }
            }
            for (hour, of_hour) in &file.spent {
                let day = hour.split('T').next().unwrap_or_default();
                for (model, uses) in of_hour {
                    let (was, is) = (old.get(model), prices.get(model));
                    if was == is {
                        continue;
                    }
                    let key = |at: &str| DayKey { day: at.to_string(), model: model_id(model).to_string(), agent };
                    let (less, more) = (value(was, uses), value(is, uses));
                    let own = [Some(&mut file.total), file.days.get_mut(day), file.hours.get_mut(hour)];
                    for t in own.into_iter().chain([self.day.get_mut(&key(day)), self.hour.get_mut(&key(hour))]).flatten() {
                        t.take(&less);
                        t.add(&more);
                    }
                    for u in uses {
                        if let Some(t) = self.minute.get_mut(&u64::from(u.minute)) {
                            t.take(&value(was, &[*u]));
                            t.add(&value(is, &[*u]));
                        }
                    }
                    let unpriced = self.unpriced.entry(model.clone()).or_default();
                    *unpriced = (*unpriced + more.np).saturating_sub(less.np);
                }
            }
        }
        self.unpriced.retain(|_, n| *n > 0);
    }

    /// Whether every model counted so far costs the same with `prices`: its dollars are then right with them too.
    #[must_use]
    pub fn same_with(&self, prices: &Prices) -> bool {
        self.day.keys().all(|k| self.prices.get(&k.model) == prices.get(&k.model))
    }

    /// Drops minutes older than two hours.
    pub fn trim_minutes(&mut self, now_ms: u64) {
        let keep = now_ms / 60_000 - 120;
        self.minute.retain(|m, _| *m >= keep);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transcripts::{What, parse};
    use serde_json::json;

    impl Usage {
        fn add(&mut self, file: &mut FileTotals, line: &Value, agent: bool, now_ms: u64) {
            let Some(What::Said(Some(spent), ..)) = parse(&line.to_string(), &self.prices) else { panic!("{line}") };
            self.add_spent(file, *spent, agent, now_ms);
        }
    }

    /// LiteLLM's list on 2026-12-22: its Anthropic rows, whole for three models, and two of other providers.
    fn list() -> Value {
        serde_json::from_str(include_str!("../tests/fixtures/prices.json")).unwrap()
    }

    #[test]
    fn prices() {
        let p = Prices::default();
        let cost = |model: &str, u: Value| p.get(model).map(|p| Use::of(&u, 0).cost(p));
        let close = |a: Option<f64>, b: f64| assert!((a.unwrap() - b).abs() < 1e-9, "{a:?} vs {b}");
        close(cost("claude-opus-5-5", json!({ "output_tokens": 1e6 })), 20.0);
        close(cost("claude-opus-5-5", json!({ "cache_read_input_tokens": 1e6 })), 0.2);
        close(cost("claude-opus-5-5", json!({ "output_tokens": 1e6, "speed": "fast" })), 40.0);
        close(
            cost(
                "claude-opus-4-8[1m]",
                json!({ "cache_creation_input_tokens": 1e6, "cache_creation": { "ephemeral_1h_input_tokens": 1e6 } }),
            ),
            10.0,
        );
        // Over 100,000 tokens of prompt, cache included, the whole request costs more.
        close(cost("claude-haiku-5-5", json!({ "input_tokens": 1e5 })), 0.01);
        close(cost("claude-haiku-5-5", json!({ "input_tokens": 2e5 })), 0.1);
        close(cost("claude-haiku-5-5", json!({ "input_tokens": 1, "cache_read_input_tokens": 1e5, "output_tokens": 1e6 })), 2.5050005);
        close(cost("claude-fable-5-2", json!({ "input_tokens": 1e6, "output_tokens": 1e6, "cache_read_input_tokens": 1e6 })), 48.2);
        close(cost("claude-mythos-5-2", json!({ "output_tokens": 1e6, "speed": "fast" })), 80.0);
        close(cost("claude-sonnet-5-5", json!({ "cache_read_input_tokens": 1e6 })), 0.1);
        close(cost("claude-opus-5-6", json!({ "output_tokens": 1e6, "cache_read_input_tokens": 1e6 })), 20.2);
        close(cost("claude-sonnet-5-6", json!({ "output_tokens": 1e6, "cache_read_input_tokens": 1e6 })), 10.1);
        close(cost("claude-opus-4-1-20250805", json!({ "output_tokens": 1e6 })), 75.0);
        assert_eq!(cost("gpt-9", json!({ "output_tokens": 1 })), None);
        assert_eq!(model_id("claude-haiku-4-5-20251001"), "claude-haiku-4-5");
    }

    #[test]
    fn the_public_list_is_read() {
        let (p, built_in) = (Prices::from_list(&list(), "2026-12-22").unwrap(), Prices::default());
        // Equal to the built-in prices, the long-prompt rate of Haiku and the fast mode the list lacks for Opus 5.6 too.
        let known: Vec<&str> = p.models.keys().map(String::as_str).filter(|m| built_in.models.contains_key(*m)).collect();
        assert_eq!(known.len(), built_in.models.len() - 3, "all but Opus 4, Opus 4.1 and Sonnet 4: {known:?}");
        for m in known {
            assert_eq!(p.models[m], built_in.models[m], "{m}");
        }
        let long = p.get("claude-haiku-5-5").unwrap().long.unwrap();
        assert_eq!((long.above, long.rates.output, long.rates.cache_write_1h), (100_000, 2.5, 1.0));
        assert_eq!(p.get("claude-opus-5-6").unwrap().fast, 2.0);
        assert!(p.models.keys().all(|m| m.starts_with("claude-")), "no other provider: {:?}", p.models.keys());

        // What the list lacks keeps its built-in price, what it alone has gets one, and the date is the list's.
        let all = p.clone().with_built_in();
        assert_eq!((all.date.as_str(), all.get("claude-opus-4"), all.models.len()), ("2026-12-22", built_in.get("claude-opus-4"), 24));
        assert_eq!(all.get("claude-mythos-preview").map(|p| p.rates.output), Some(50.0));
        // Kept from before this version's own prices, it only adds to them.
        let mut old = Prices { date: "2026-12-01".into(), ..p };
        old.models.get_mut("claude-opus-5-6").unwrap().rates.input = 9.0;
        let all = old.with_built_in();
        assert_eq!((all.date.as_str(), all.get("claude-opus-5-6")), (BUILT_IN_DATE, built_in.get("claude-opus-5-6")));
        assert!(all.get("claude-mythos-preview").is_some());
    }

    #[test]
    fn broken_rows_are_left_out() {
        let row = |more: Value| {
            let mut row = json!({ "litellm_provider": "anthropic", "input_cost_per_token": 1e-6, "output_cost_per_token": 5e-6,
                "cache_read_input_token_cost": 1e-7 });
            row.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
            row
        };
        let read = |list: Value| Prices::from_list(&list, "2026-12-22");
        let p = read(json!({
            "claude-a-20260101": row(json!({ "input_cost_per_token": 7e-6 })),
            "claude-a": row(json!({ "provider_specific_entry": { "fast": 6 } })),
            "claude-b-20260101": row(json!({ "cache_creation_input_token_cost": 3e-6 })),
            "claude-no-output": row(json!({ "output_cost_per_token": null })),
            "claude-negative": row(json!({ "cache_read_input_token_cost": -1e-7 })),
            "claude-text": row(json!({ "input_cost_per_token": "1e-6" })),
            "claude-too-big": row(json!({ "input_cost_per_token": 1e300 })),
            "claude-half-long": row(json!({ "input_cost_per_token_above_200k_tokens": 2e-6 })),
            "claude-elsewhere": row(json!({ "litellm_provider": "bedrock" })),
            "sample_spec": "text",
        }))
        .unwrap();
        assert_eq!(p.models.keys().collect::<Vec<_>>(), ["claude-a", "claude-b"]);
        // Its own row before a dated one's. Missing cache writes are 1.25× and 2× the input.
        let want = Rates { input: 1.0, output: 5.0, cache_read: 0.1, cache_write: 1.25, cache_write_1h: 2.0 };
        assert_eq!(p.models["claude-a"], Price { rates: want, fast: 6.0, long: None });
        assert_eq!(p.models["claude-b"], Price { rates: Rates { cache_write: 3.0, ..want }, fast: 2.0, long: None });

        assert_eq!(read(json!({ "claude-negative": row(json!({ "output_cost_per_token": -1 })) })), None, "no usable row");
        assert_eq!(read(json!({ "gpt-9": row(json!({ "litellm_provider": "openai" })) })), None);
        assert_eq!(read(json!([1, 2])), None);
    }

    #[test]
    fn a_model_with_no_price_is_counted_as_such() {
        let mut u = Usage::default();
        let mut f = FileTotals::default();
        let line = json!({ "type": "assistant", "timestamp": "2026-10-30T12:00:00Z",
            "message": { "id": "msg_2", "model": "claude-next-9", "usage": { "output_tokens": 500 }, "content": [] } });
        u.add(&mut f, &line, false, 0);
        let t = u.day.values().next().expect("one day");
        assert_eq!((t.o, t.usd, t.np, u.unpriced["claude-next-9"]), (500, 0.0, 1, 1));
    }

    #[test]
    fn one_reply_counts_once() {
        let mut u = Usage::default();
        let mut f = FileTotals::default();
        let line = json!({ "type": "assistant", "timestamp": "2026-10-30T12:00:00Z",
            "message": { "id": "msg_1", "model": "claude-opus-5", "usage": { "output_tokens": 1e6 }, "content": [{ "type": "tool_use", "id": "tu1", "name": "Bash" }] } });
        u.add(&mut f, &line, false, 0);
        u.add(&mut f, &line, false, 0);
        assert_eq!((f.total.o, f.total.usd, u.tools["Bash"], u.version), (1_000_000, 25.0, 1, 1));
        // its hour knows its model, and its transcript its hour, as for its day
        let (key, t) = u.hour.iter().next().expect("one hour");
        assert_eq!(
            (key.day.len(), key.model.as_str(), t.o, f.hours.values().map(|t| t.o).sum::<u64>()),
            (13, "claude-opus-5", 1_000_000, 1_000_000)
        );
    }

    /// A line of the reply `id`, of Opus 5.5, at `at` on 2026-10-30.
    fn line(id: &str, at: &str, usage: Value) -> Value {
        json!({ "type": "assistant", "timestamp": format!("2026-10-30T{at}Z"),
            "message": { "id": id, "model": "claude-opus-5-5", "usage": usage, "content": [] } })
    }

    #[test]
    fn a_reply_counts_from_its_most_complete_line() {
        let (mut u, mut f) = (Usage::default(), FileTotals::default());
        let now = crate::sessions::iso_ms("2026-10-30T13:30:00Z").unwrap();
        u.add(&mut f, &line("msg_0", "12:10:00", json!({ "output_tokens": 7 })), false, now);
        u.add(&mut f, &line("msg_1", "12:59:59", json!({ "input_tokens": 10, "output_tokens": 1 })), false, now);
        // The first of the last reply's two lines was the last one read before the app closed.
        (u, f) = serde_json::from_value(serde_json::to_value((&u, &f)).unwrap()).unwrap();
        let whole = line("msg_1", "13:00:02", json!({ "input_tokens": 10, "output_tokens": 1_000_000 }));
        u.add(&mut f, &whole, false, now);
        let version = u.version;
        u.add(&mut f, &whole, false, now);
        u.add(&mut f, &line("msg_1", "13:00:03", json!({ "output_tokens": 3 })), false, now);
        assert_eq!(u.version, version, "neither says more");

        let sum = |of: &mut dyn Iterator<Item = &Totals>| of.fold((0, 0, 0), |x, t| (x.0 + t.i, x.1 + t.o, x.2 + t.n));
        for all in [
            sum(&mut u.day.values()),
            sum(&mut u.hour.values()),
            sum(&mut u.minute.values()),
            sum(&mut f.days.values()),
            sum(&mut f.hours.values()),
            sum(&mut [f.total].iter()),
        ] {
            assert_eq!(all, (10, 1_000_007, 2));
        }
        // It moved to the hour and minute of its last line, and left nothing where it was.
        let mut hours: Vec<u64> = u.hour.values().map(|t| t.o).collect();
        hours.sort();
        assert_eq!((hours, u.minute.values().map(|t| t.o).collect::<Vec<_>>()), (vec![7, 1_000_000], vec![7, 1_000_000]));
        assert_eq!(u.biggest.map(|b| b.o), Some(1_000_000));
        assert!((f.total.usd - 20.00018).abs() < 1e-9, "{}", f.total.usd);
    }

    /// Brought to new prices, a usage is what it would be had it been counted with them.
    #[test]
    fn new_prices_count_as_if_they_had_been_there() {
        let price = |o: f64, long: Option<LongPrompt>| Price { rates: rates(o / 5.0, o, o / 50.0), fast: o, long };
        let prices = |models: &[(&str, Price)]| Prices {
            date: "2026-12-22".into(),
            models: models.iter().map(|(m, p)| (m.to_string(), *p)).collect(),
        };
        let long = LongPrompt { above: 1000, rates: rates(7.0, 30.0, 1.0) };
        // One gets another price and one for its long prompts, one gets its first price, one loses it, one keeps it.
        let old =
            prices(&[("claude-opus-5-5", price(5.0, None)), ("claude-lost-1", price(4.0, None)), ("claude-same-1", price(2.0, None))]);
        let new = prices(&[
            ("claude-opus-5-5", price(10.0, Some(long))),
            ("claude-next-9", price(3.0, Some(long))),
            ("claude-same-1", price(2.0, None)),
        ]);
        let now = crate::sessions::iso_ms("2026-10-30T13:30:00Z").unwrap();
        let count = |prices: &Prices| {
            let (mut u, mut main, mut sub) =
                (Usage { prices: prices.clone(), ..Default::default() }, FileTotals::default(), FileTotals::default());
            let of = |model: &str, id: &str, at: &str, usage: Value| {
                let mut line = line(id, at, usage);
                line["message"]["model"] = model.into();
                line
            };
            let long = json!({ "input_tokens": 600, "output_tokens": 50, "cache_read_input_tokens": 300, "cache_creation_input_tokens": 200,
                "cache_creation": { "ephemeral_1h_input_tokens": 150 }, "speed": "fast" });
            let advised = json!({ "input_tokens": 1000, "output_tokens": 9, "iterations": [
                { "type": "advisor_message", "model": "claude-next-9", "input_tokens": 1001, "output_tokens": 5 },
                { "type": "advisor_message", "model": "claude-lost-1", "output_tokens": 0 },
                { "type": "advisor_message", "model": "claude-same-1", "output_tokens": 6 }] });
            u.add(&mut main, &line("msg_1", "09:00:00", long.clone()), false, now); // not in the last two hours
            u.add(&mut main, &of("claude-next-9", "msg_2", "12:10:00", long.clone()), false, now);
            u.add(&mut main, &of("claude-lost-1", "msg_3", "12:10:01", long), false, now);
            u.add(&mut sub, &line("msg_4", "12:20:00", advised.clone()), true, now);
            u.add(&mut main, &line("msg_5", "12:59:59", advised), false, now);
            // The last one's whole line comes after it was counted, with fewer calls to an advisor.
            u.add(&mut main, &line("msg_5", "13:00:00", json!({ "input_tokens": 1001, "output_tokens": 4000 })), false, now);
            (u, main, sub)
        };
        // To a billionth of a $.
        let written = |(u, main, sub): &(Usage, FileTotals, FileTotals)| {
            let round = |t: &Totals| (t.i, t.o, t.cr, t.cw, t.n, t.np, (t.usd * 1e9).round());
            let by_key = |m: &HashMap<DayKey, Totals>| m.iter().map(|(k, t)| (format!("{k:?}"), round(t))).collect::<BTreeMap<_, _>>();
            let by_time = |m: &BTreeMap<String, Totals>| m.iter().map(|(k, t)| (k.clone(), round(t))).collect::<BTreeMap<_, _>>();
            let file = |f: &FileTotals| (round(&f.total), by_time(&f.days), by_time(&f.hours));
            let minutes: Vec<_> = u.minute.iter().map(|(m, t)| (*m, round(t))).collect();
            let unpriced: BTreeMap<_, _> = u.unpriced.clone().into_iter().collect();
            (by_key(&u.day), by_key(&u.hour), minutes, unpriced, file(main), file(sub), u.prices.clone())
        };
        let mut counted = count(&old);
        assert!(counted.1.itemized() && counted.2.itemized());
        assert_ne!(written(&counted), written(&count(&new)));
        for prices in [&new, &old] {
            let (u, main, sub) = &mut counted;
            u.reprice([(main, false), (sub, true)].into_iter(), prices);
            assert_eq!(written(&counted), written(&count(prices)));
        }
    }

    /// Prices that change between two lines of a reply: its whole line still takes out all that the first one added,
    /// whether the model gets its first price, loses it or gets another one. So does one read after a launch.
    #[test]
    fn a_reply_that_grows_after_a_new_price_counts_once() {
        let at = |o: f64| Price { rates: rates(1.0, o, 0.1), fast: FAST, long: None };
        let prices = |o: Option<f64>| Prices {
            date: "2026-12-22".into(),
            models: [("claude-same-1", Some(2.0)), ("claude-opus-5-5", o)]
                .into_iter()
                .filter_map(|(m, o)| Some((m.to_string(), at(o?))))
                .collect(),
        };
        let now = crate::sessions::iso_ms("2026-10-30T12:30:00Z").unwrap();
        // Another reply of the model, which has to keep its own dollars, then one with calls to two advisor models.
        let other = line("msg_1", "12:00:00", json!({ "output_tokens": 1_000_000 }));
        let grown = |o: u64| {
            line(
                "msg_2",
                "12:10:00",
                json!({ "output_tokens": o, "cache_creation_input_tokens": 1_000_000,
                "cache_creation": { "ephemeral_1h_input_tokens": 1_000_000 }, "iterations": [
                { "type": "advisor_message", "model": "claude-same-1", "output_tokens": 1_000_000 },
                { "type": "advisor_message", "model": "claude-opus-5-5", "output_tokens": 2_000_000 }] }),
            )
        };
        let written = |u: &Usage, f: &FileTotals| {
            let round = |t: &Totals| (t.all(), t.n, t.np, (t.usd * 1e6).round());
            let by_key = |m: &HashMap<DayKey, Totals>| m.iter().map(|(k, t)| (format!("{k:?}"), round(t))).collect::<BTreeMap<_, _>>();
            let own: Vec<_> = f.days.values().chain(f.hours.values()).chain([&f.total]).chain(u.minute.values()).map(round).collect();
            (by_key(&u.day), by_key(&u.hour), own, u.unpriced.clone())
        };
        for (old, new) in [(None, Some(3.0)), (Some(3.0), None), (Some(3.0), Some(5.0)), (Some(5.0), Some(3.0))] {
            for restored in [false, true] {
                let (mut u, mut f) = (Usage { prices: prices(old), ..Default::default() }, FileTotals::default());
                u.add(&mut f, &other, false, now);
                u.add(&mut f, &grown(1_000_000), false, now);
                if restored {
                    f = serde_json::from_value(serde_json::to_value(&f).unwrap()).unwrap();
                }
                u.reprice([(&mut f, false)].into_iter(), &prices(new));
                u.add(&mut f, &grown(4_000_000), false, now);

                let (mut again, mut whole) = (Usage { prices: prices(new), ..Default::default() }, FileTotals::default());
                again.add(&mut whole, &other, false, now);
                again.add(&mut whole, &grown(4_000_000), false, now);
                assert_eq!(written(&u, &f), written(&again, &whole), "{old:?} to {new:?}, restored: {restored}");
            }
        }
    }

    #[test]
    fn a_zeroed_copy_does_not_hide_the_reply() {
        let (mut u, mut copy, mut real) = (Usage::default(), FileTotals::default(), FileTotals::default());
        u.add(&mut copy, &line("msg_1", "12:00:00", json!({ "input_tokens": 0, "output_tokens": 0 })), false, 0);
        assert_eq!((copy.total.n, u.day.len(), u.version), (0, 0, 0));
        u.add(&mut real, &line("msg_1", "12:00:00", json!({ "output_tokens": 500 })), false, 0);
        assert_eq!((real.total.n, real.total.o), (1, 500));
    }

    #[test]
    fn an_advisor_call_counts_under_its_own_model() {
        let (mut u, mut f) = (Usage::default(), FileTotals::default());
        let usage = |out: u64, advisors: &[(&str, u64)]| {
            let mut iterations = vec![json!({ "type": "message", "output_tokens": out })];
            iterations.extend(advisors.iter().map(|(m, o)| json!({ "type": "advisor_message", "model": m, "output_tokens": o })));
            json!({ "output_tokens": out, "iterations": iterations })
        };
        let of = |u: &Usage, model: &str| u.day.iter().find(|(k, _)| k.model == model).map(|(_, t)| (t.o, t.n, t.np, t.usd));
        u.add(&mut f, &line("msg_1", "12:00:00", usage(100, &[("claude-next-9", 5)])), true, 0);
        assert_eq!((of(&u, "claude-next-9"), u.unpriced["claude-next-9"]), (Some((5, 0, 1, 0.0)), 1));

        // The more complete line replaces the calls with the reply.
        u.add(&mut f, &line("msg_1", "12:00:01", usage(200, &[("claude-fable-5-1", 1_000_000)])), true, 0);
        assert_eq!((of(&u, "claude-next-9"), u.unpriced.len()), (None, 0));
        assert_eq!(of(&u, "claude-fable-5-1"), Some((1_000_000, 0, 0, 50.0)));
        assert_eq!(of(&u, "claude-opus-5-5").map(|t| (t.0, t.1)), Some((200, 1)));
        assert_eq!((f.total.o, f.total.n, u.day.len(), u.hour.len()), (1_000_200, 1, 2, 2));
        assert_eq!(u.biggest.map(|b| b.o), Some(200), "an advisor call is not a reply");
    }
    /// A usage read back knows what it counted: a fork that copies a reply and its tool call adds nothing.
    #[test]
    fn a_restored_usage_counts_nothing_twice() {
        let reply = json!({ "type": "assistant", "timestamp": "2026-10-30T12:00:00Z", "message": { "id": "msg_1", "model": "claude-opus-5-5",
            "usage": { "output_tokens": 10 }, "content": [{ "type": "tool_use", "id": "tu1", "name": "Bash" }] } });
        let mut u = Usage::default();
        u.add(&mut FileTotals::default(), &reply, false, 0);
        let saved = serde_json::to_string(&u).unwrap();
        let mut back = Usage::restore(serde_json::from_str(&saved).unwrap()).unwrap();
        assert_eq!(serde_json::to_value(&back).unwrap(), serde_json::to_value(&u).unwrap());
        back.add(&mut FileTotals::default(), &reply, false, 0);
        assert_eq!((back.version, back.tools["Bash"], back.day.values().map(|t| t.o).sum::<u64>()), (1, 1, 10));

        let without = |k: &str| {
            let mut v: Value = serde_json::from_str(&saved).unwrap();
            v.as_object_mut().unwrap().remove(k);
            Usage::restore(serde_json::from_str(&v.to_string()).unwrap()).is_none()
        };
        assert!(["seen", "tool_ids", "prices"].into_iter().all(without), "a part is missing: it is no usage");
    }
}
