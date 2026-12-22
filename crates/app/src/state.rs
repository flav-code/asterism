//! What the views share: the filters, and which sessions, links and messages they let through.
use crate::ui::*;
use asterism_core::graph::{Graph, Node, NodeKind};
use gpui_kit::assets::IconName;
use gpui_kit::prelude::*;
use gpui_kit::*;
use rust_i18n::t;
use std::borrow::Cow;
use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};

pub const PALETTE: [u32; 8] = [0x7c9cff, 0xff9f6b, 0xe879f9, 0xa3e635, 0x2dd4bf, 0xfacc15, 0xfda4af, 0x93c5fd];
/// A choice of the range menu: its label, and its hours (none: everything).
#[derive(Clone, Copy)]
pub struct RangeChoice {
    pub label: &'static str,
    pub hours: Option<f64>,
}

pub const RANGES: [RangeChoice; 7] = [
    RangeChoice { label: "6h", hours: Some(6.0) },
    RangeChoice { label: "24h", hours: Some(24.0) },
    RangeChoice { label: "3d", hours: Some(72.0) },
    RangeChoice { label: "7d", hours: Some(168.0) },
    RangeChoice { label: "14d", hours: Some(336.0) },
    RangeChoice { label: "30d", hours: Some(720.0) },
    RangeChoice { label: "All", hours: None },
];

#[derive(Clone, Debug, PartialEq)]
pub struct Filters {
    /// Hours back; None is everything.
    pub range_h: Option<f64>,
    pub project: Option<String>,
    /// Lowercase, without accents.
    pub query: String,
    pub archived: bool,
    pub agents: bool,
    /// The map shows one bubble per piece of work.
    pub grouped: bool,
}

impl Default for Filters {
    fn default() -> Self {
        Filters { range_h: Some(24.0), project: None, query: String::new(), archived: true, agents: true, grouped: true }
    }
}

impl Filters {
    /// Where the range starts, in ms; none for everything.
    pub fn start(&self, now_ms: u64) -> Option<u64> {
        self.range_h.map(|h| now_ms.saturating_sub((h * 3_600_000.0) as u64))
    }
}

/// Where a session runs.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Origin {
    /// This computer.
    Here,
    /// Another machine reached over SSH, by Asterism or the desktop app: `Node::machine` names it.
    Machine,
    /// Known only by a message from elsewhere: the cloud, or another computer.
    Elsewhere,
    /// Only named by a message, nowhere else: it could be anywhere.
    Unknown,
}

pub fn origin(n: &Node) -> Origin {
    match n.kind {
        NodeKind::Remote => Origin::Elsewhere,
        NodeKind::Ghost => Origin::Unknown,
        _ if !n.machine.is_empty() => Origin::Machine,
        _ => Origin::Here,
    }
}

impl Origin {
    pub fn icon(self) -> Option<IconName> {
        match self {
            Origin::Here => Some(IconName::Laptop),
            Origin::Machine => Some(IconName::Server),
            Origin::Elsewhere => Some(IconName::Cloud),
            Origin::Unknown => None,
        }
    }
}

/// Where `n` runs, in words: this computer, the machine's name, or elsewhere.
pub fn origin_label(n: &Node) -> String {
    match origin(n) {
        Origin::Here => t!("origin.here").into_owned(),
        Origin::Machine => n.machine.clone(),
        Origin::Elsewhere => t!("origin.elsewhere").into_owned(),
        Origin::Unknown => String::new(),
    }
}

pub fn is_session(n: &Node) -> bool {
    matches!(n.kind, NodeKind::Desktop | NodeKind::Cli)
}

pub fn working(n: &Node) -> bool {
    n.live && (n.status == "busy" || n.status == "shell")
}

/// The sessions that run, on every machine: working ones first, then the latest active.
pub fn open(g: &Graph) -> Vec<&Node> {
    let mut open: Vec<&Node> = g.nodes.iter().filter(|n| n.runs()).collect();
    open.sort_by_key(|n| Reverse((working(n), n.last_at)));
    open
}

/// Lowercase without accents, so "resume" finds "Résumé".
pub fn norm(s: &str) -> String {
    s.to_lowercase()
        .chars()
        .map(|c| match c {
            'à' | 'â' | 'ä' | 'á' | 'ã' => 'a',
            'é' | 'è' | 'ê' | 'ë' => 'e',
            'î' | 'ï' | 'í' => 'i',
            'ô' | 'ö' | 'ó' | 'õ' => 'o',
            'ù' | 'û' | 'ü' | 'ú' => 'u',
            'ç' => 'c',
            c => c,
        })
        .collect()
}

pub struct Visible {
    /// Indexes into the graph's nodes.
    pub nodes: Vec<usize>,
    pub edges: Vec<usize>,
    pub messages: Vec<usize>,
    /// Where the range starts, in ms (for "All", the oldest visible session).
    pub start: u64,
}

pub fn visible(g: &Graph, f: &Filters, now_ms: u64) -> Visible {
    let start = f.start(now_ms).unwrap_or(0);
    let by_id: HashMap<&str, usize> = g.nodes.iter().enumerate().map(|(i, n)| (n.id.as_str(), i)).collect();
    let mut vis: HashSet<usize> = HashSet::new();
    for (i, n) in g.nodes.iter().enumerate() {
        let text = || norm(&format!("{} {} {}", n.title, n.project, n.branch.as_deref().unwrap_or_default()));
        if !is_session(n)
            || f.project.as_ref().is_some_and(|p| &n.project != p)
            || (!f.query.is_empty() && !text().contains(&f.query))
            || !(n.live || n.last_at >= start)
            || (n.archived && !f.archived && !n.live)
        {
            continue;
        }
        vis.insert(i);
    }
    if f.agents {
        for (i, n) in g.nodes.iter().enumerate() {
            let parent_shown = n.parent.as_deref().and_then(|p| by_id.get(p)).is_some_and(|p| vis.contains(p));
            if n.kind == NodeKind::Agent && parent_shown && (n.live || n.last_at >= start) {
                vis.insert(i);
            }
        }
    }
    let in_range: Vec<usize> = (0..g.messages.len()).filter(|&i| g.messages[i].ts >= start).collect();
    for &m in &in_range {
        let msg = &g.messages[m];
        let (from, to) = (by_id.get(msg.from.as_str()).copied(), by_id.get(msg.to.as_str()).copied());
        let touches = from.is_some_and(|i| vis.contains(&i)) || to.is_some_and(|i| vis.contains(&i));
        for i in [from, to].into_iter().flatten() {
            let n = &g.nodes[i];
            if touches && matches!(n.kind, NodeKind::Ghost | NodeKind::Remote) || (touches && n.kind == NodeKind::Agent && f.agents) {
                vis.insert(i);
            }
        }
    }
    let shown = |id: &str| by_id.get(id).is_some_and(|i| vis.contains(i));
    let messages = in_range.into_iter().filter(|&m| shown(&g.messages[m].from) && shown(&g.messages[m].to)).collect();
    let edges = (0..g.edges.len()).filter(|&e| shown(&g.edges[e].from) && shown(&g.edges[e].to)).collect();
    let mut nodes: Vec<usize> = vis.into_iter().collect();
    nodes.sort_unstable();
    let start = if f.range_h.is_some() {
        start
    } else {
        nodes
            .iter()
            .map(|&i| g.nodes[i].created_at.max(1).min(g.nodes[i].last_at.max(1)))
            .min()
            .unwrap_or(now_ms.saturating_sub(86_400_000))
    };
    Visible { nodes, edges, messages, start }
}

/// The last moment (in ms) at which `g` shows what it shows now: after it, something is too old for the range.
pub fn holds_until(g: &Graph, f: &Filters, now_ms: u64) -> Option<u64> {
    let start = f.start(now_ms)?;
    let times = g.nodes.iter().filter(|n| !n.live).map(|n| n.last_at).chain(g.messages.iter().map(|m| m.ts));
    times.filter(|&t| t >= start).min().map(|t| t + (now_ms - start))
}

/// One color per project, the busiest first, in a fixed order.
pub fn project_colors(g: &Graph) -> HashMap<String, Rgba> {
    let mut counts: HashMap<&str, usize> = HashMap::new();
    for n in g.nodes.iter().filter(|n| is_session(n)) {
        *counts.entry(&n.project).or_default() += 1;
    }
    let mut list: Vec<(&str, usize)> = counts.into_iter().collect();
    list.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
    list.into_iter().enumerate().map(|(i, (p, _))| (p.to_string(), rgb(PALETTE[i % PALETTE.len()]))).collect()
}

/// What a session or subagent is doing, in a few words.
pub fn state_of(n: &Node) -> Cow<'static, str> {
    match n.kind {
        NodeKind::Agent => {
            if n.live {
                t!("state.running")
            } else {
                t!("state.done")
            }
        }
        NodeKind::Remote => t!("state.remote"),
        NodeKind::Ghost => t!("state.gone"),
        _ if working(n) => t!("state.working"),
        _ if n.live => t!("state.idle_open"),
        _ if n.archived => t!("state.archived"),
        _ => t!("state.closed"),
    }
}

/// The hover card of a session or subagent.
pub fn node_tip(n: &Node, now: u64) -> Div {
    let kind = n.agent_type.as_deref().filter(|_| n.kind == NodeKind::Agent).map(|t| format!("{t} · ")).unwrap_or_default();
    let ago_s = now.saturating_sub(n.last_at) / 1000;
    tip_card()
        .child(div().font_weight(FontWeight::SEMIBOLD).child(clip(&n.title, 70)))
        .child(div().text_size(px(12.0)).text_color(muted()).child(format!(
            "{kind}{} · {} · {}",
            state_of(n),
            if n.machine.is_empty() { n.project.clone() } else { format!("{} · {}", n.project, n.machine) },
            t!("ui.ago", time = ago(ago_s))
        )))
        .children(n.now.as_ref().filter(|_| working(n)).map(|m| {
            div()
                .font_family(MONO)
                .text_size(px(11.0))
                .text_color(amber())
                .child(clip(&format!("{} · {}", tool_name(&m.tool), m.detail), 90))
        }))
}

/// A session's last move as shown: its tool's name, or "reply" (a text answer) in this language.
pub fn tool_name(tool: &str) -> Cow<'_, str> {
    if tool == "reply" { t!("state.reply").into_owned().into() } else { tool.into() }
}

#[cfg(test)]
mod tests {
    // Not `super::*`: it would bring in GPUI's own `test` attribute.
    use super::{Filters, holds_until, visible};
    use asterism_core::graph::Graph;
    use serde_json::json;

    #[test]
    fn a_session_leaves_the_range_when_said() {
        const HOUR: u64 = 3_600_000;
        let node = |id: &str, last_at: u64, live: bool| {
            json!({ "id": id, "kind": "cli", "title": "", "project": "", "created_at": 1, "last_at": last_at, "archived": false,
                "live": live, "status": "", "status_at": 0, "turns": 0, "scheduled": false, "prs": [] })
        };
        // An open session never leaves, whatever its last move; one already out has nothing to leave.
        let nodes =
            [node("open", HOUR, true), node("out", 2 * HOUR, false), node("next", 90 * HOUR, false), node("later", 95 * HOUR, false)];
        let g: Graph = serde_json::from_value(json!({ "at": 0, "nodes": nodes, "edges": [], "messages": [] })).unwrap();
        let day = Filters::default();
        let shown = |now: u64| visible(&g, &day, now).nodes;
        let until = holds_until(&g, &day, 100 * HOUR).unwrap();
        assert_eq!((shown(100 * HOUR), shown(until), shown(until + 1)), (vec![0, 2, 3], vec![0, 2, 3], vec![0, 3]));
        assert_eq!(holds_until(&g, &Filters { range_h: None, ..Filters::default() }, 100 * HOUR), None);
    }
}
