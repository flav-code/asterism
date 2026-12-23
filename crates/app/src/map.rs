//! The Map tab: sessions as bubbles gathered by project, linked by who started or forked whom, by the messages
//! they send, and to their subagents; the sessions of one piece of work share a bubble (see `bubbles`). Positions are
//! kept between launches so the map looks the same each time.
use crate::bubbles::{self, BodyLink, BodyMsg, Bubbles};
use crate::glide;
use crate::layout::{self, Body, Link, Sim};
use crate::seg::Seg;
use crate::settings::{self, Settings};
use crate::state::{self, Filters, Origin};
use crate::ui::*;
use crate::ui::{blue, green}; // over gpui's colors of the same names
use asterism_core::graph::{EdgeKind, Graph, MsgKind, Node, NodeKind};
use asterism_core::i18n;
use gpui_kit::assets::IconName;
use gpui_kit::prelude::*;
use gpui_kit::*;
use rust_i18n::t;
use std::borrow::Cow;
use std::cell::Cell;
use std::cmp::Reverse;
use std::collections::hash_map::DefaultHasher;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::path::Path;
use std::rc::Rc;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Titles {
    /// Only the hovered or selected session and its neighbours.
    Hover,
    Open,
    All,
}

/// The selection changed: read it from `selected`.
pub enum MapEvent {
    Select,
}

/// Messages between two sessions, drawn as one arc.
struct Pair {
    a: usize,
    b: usize,
    n: u32,
    reports: u32,
    last: u64,
}

/// Ends by session id: a new layout numbers the bubbles again.
struct Comet {
    from: String,
    to: String,
    started: Instant,
    color: Rgba,
}

/// Where the places of the bubbles are kept. A new name lays every map out again, once: the places in
/// `positions-by-range-2.json` piled the closed sessions up in a ring that was too short for them.
pub const LAYOUT_FILE: &str = "positions-by-range-3.json";

const COMET: Duration = Duration::from_millis(1300);
const RIPPLE: Duration = Duration::from_millis(1000);

/// How far the map zooms out and in; out, always to half the scale that shows the whole map too (see `zoom_step`).
const MIN_ZOOM: f32 = 0.03;
const MAX_ZOOM: f32 = 12.0;
/// Where titles and counts stop growing with the map: GPUI keeps every size of a letter it drew, and a longer title
/// would not fit the window.
const MAX_TEXT_ZOOM: f32 = 5.0;

/// Where each session was last laid out, per range.
type Places = HashMap<String, HashMap<String, (f32, f32)>>;

/// How long the places wait to be written, with all that settle in the meantime: one write each time at most.
const SAVE_AFTER: Duration = Duration::from_secs(3);

pub struct MapView {
    graph: Option<Arc<Graph>>,
    filters: Filters,
    colors: HashMap<String, Rgba>,
    sim: Sim,
    /// What the map shows, by body index.
    shown: Bubbles,
    /// The groups whose sessions show around them, by the id of their bubble.
    unfolded: HashSet<String>,
    radius: Vec<f32>,
    links: Vec<BodyLink>,
    pairs: Vec<Pair>,
    subagents: Vec<u32>,
    quiet: Vec<bool>,
    signature: u64,
    /// Where each session was last laid out, per range: each range keeps its own picture.
    saved: HashMap<String, (f32, f32)>,
    saved_by_range: Arc<Places>,
    /// How many times the layout settled: the version of the places, to write each one once.
    settled: u64,
    /// The version last written, held while one is being written.
    written: Arc<Mutex<u64>>,
    /// A write is coming, and takes what settles until then.
    save_waits: bool,
    range_key: String,
    first_layout: bool,
    k: f32,
    tx: f32,
    ty: f32,
    fit_pending: bool,
    /// The saved places are to be forgotten at the next data: the map is laid out from nothing.
    forget: bool,
    zoom: Option<Zooming>,
    canvas: Rc<Cell<Bounds<Pixels>>>,
    hover: Option<usize>,
    mouse: Point<Pixels>,
    drag: Option<Drag>,
    pub selected: Option<String>,
    pub titles: Titles,
    pub active: bool,
    comets: Vec<Comet>,
    seen: HashSet<String>,
    _breath: Task<()>,
    /// A bubble on screen has a halo.
    breathing: bool,
    fades: glide::Fades,
    /// The last frame had a focus, or something still fading.
    dimmed: bool,
    title_fades: glide::Fades,
    /// The titles as last placed, and what for. None: the bubbles changed since.
    placed: Option<(TitlesFor, Rc<Vec<Label>>)>,
    titles_seg: Seg,
    /// The legend is unfolded; in a narrow window it starts folded, and its own choice lasts until the app quits.
    legend_open: bool,
    legend_narrow_open: bool,
    /// A hash of each body's session id: the key of its fades.
    hashes: Vec<u64>,
    /// New bubbles are finding their place while the others hold still; these may move.
    newcomers: HashSet<String>,
    /// Snapshot builds: where each title went last frame, to count the ones that move.
    #[cfg(feature = "snapshot")]
    spots: HashMap<usize, bool>,
    #[cfg(feature = "snapshot")]
    prev_xy: HashMap<u64, (f32, f32)>,
}

impl EventEmitter<MapEvent> for MapView {}

/// What the places of the titles depend on, besides the bubbles.
#[derive(Clone, Copy, PartialEq)]
struct TitlesFor {
    view: Size<Pixels>,
    zoom: (f32, f32, f32),
    focus: Option<usize>,
    selected: Option<usize>,
    titles: Titles,
}

/// A wheel zoom on its way.
#[derive(Clone, Copy)]
struct Zooming {
    /// The zoom it goes to.
    to: f32,
    /// The point of the canvas that stays put.
    at: (f32, f32),
    /// When the last frame moved it.
    last: Instant,
}

/// The map held by the mouse: where it was pressed, the map's offset then, and whether the pointer moved since (a
/// press that did not is a click).
struct Drag {
    start: Point<Pixels>,
    tx: f32,
    ty: f32,
    moved: bool,
}

fn radius_of(n: &Node, deg: u32) -> f32 {
    match n.kind {
        NodeKind::Agent => 3.4,
        NodeKind::Remote | NodeKind::Ghost => 8.0,
        _ => 7.0 + ((n.turns as f32 * 0.6 + deg as f32 * 2.0).sqrt() * 1.6).min(14.0),
    }
}

fn group_radius(sessions: usize) -> f32 {
    10.0 + ((sessions as f32).sqrt() * 2.0).min(14.0)
}

/// The same small offset for the same id: new bubbles start near their anchor without being random.
fn jitter(id: &str) -> (f32, f32) {
    let mut h = DefaultHasher::new();
    id.hash(&mut h);
    let v = h.finish();
    (((v & 0xffff) as f32 / 65535.0 - 0.5) * 60.0, (((v >> 16) & 0xffff) as f32 / 65535.0 - 0.5) * 60.0)
}

/// Where the halos are in their breath, from 0 to 1, once every 1.8 seconds. The time is wrapped while still an
/// integer: an `f32` as large as the time since 1970 only moves every 131 seconds.
fn breath(now_ms: u64) -> f32 {
    ((now_ms % 1800) as f32 / 1800.0 * std::f32::consts::TAU).sin() * 0.5 + 0.5
}

/// The scale `by` times `k`, within the limits, on a map that fits its window at `fit`. A map left below the lower limit
/// stays where it is or zooms in, never the other way than asked.
fn zoom_step(k: f32, by: f32, fit: f32) -> f32 {
    (k * by).clamp(MIN_ZOOM.min(fit / 2.0).min(k), MAX_ZOOM)
}

/// Which bubble is at the point `at`, or within 4 pixels of it at scale `k`, of those given by their middle, their radius
/// and whether they are a subagent. A session goes first: zoomed out, its subagents are closer to it than a pointer can
/// tell.
fn nearest(at: (f32, f32), k: f32, bubbles: impl Iterator<Item = ((f32, f32), f32, bool)>) -> Option<usize> {
    bubbles
        .enumerate()
        .map(|(b, ((x, y), r, agent))| (b, agent, (x - at.0).hypot(y - at.1), r))
        .filter(|&(_, _, d, r)| d < r + 4.0 / k)
        .min_by(|a, b| a.1.cmp(&b.1).then(a.2.total_cmp(&b.2)))
        .map(|(b, ..)| b)
}

fn mix(a: Rgba, b: Rgba, t: f32) -> Rgba {
    Rgba { r: a.r * t + b.r * (1.0 - t), g: a.g * t + b.g * (1.0 - t), b: a.b * t + b.b * (1.0 - t), a: 1.0 }
}

impl MapView {
    /// Forgets where every bubble was left: the next data lays the map out again. The caller removes the files.
    pub fn forget_layout(&mut self) {
        self.forget = true;
    }

    pub fn new(cx: &mut Context<Self>) -> Self {
        let saved_by_range = std::fs::read(settings::data_dir().join(LAYOUT_FILE))
            .ok()
            .and_then(|b| serde_json::from_slice::<Places>(&b).ok())
            .unwrap_or_default();
        // Working sessions breathe; a gentle 12 frames per second is enough and costs little.
        let breath = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_millis(83)).await;
                let alive = this.update(cx, |m, cx| {
                    if m.active && m.breathing {
                        cx.notify();
                    }
                });
                if alive.is_err() {
                    break;
                }
            }
        });
        // Quitting from a menu keeps the view; closing the window drops it before the app quits.
        cx.on_app_quit(|m, _| {
            m.write_places()();
            async {}
        })
        .detach();
        cx.on_release(|m, _| m.write_places()()).detach();
        MapView {
            graph: None,
            filters: Filters::default(),
            colors: HashMap::new(),
            sim: Sim { bodies: Vec::new(), links: Vec::new(), alpha: 0.0, ring_r: 360.0 },
            shown: Bubbles::default(),
            unfolded: HashSet::new(),
            radius: Vec::new(),
            links: Vec::new(),
            pairs: Vec::new(),
            subagents: Vec::new(),
            quiet: Vec::new(),
            signature: 0,
            saved: HashMap::new(),
            saved_by_range: Arc::new(saved_by_range),
            settled: 0,
            written: Arc::default(),
            save_waits: false,
            range_key: String::new(),
            first_layout: true,
            k: 1.0,
            tx: 0.0,
            ty: 0.0,
            fit_pending: true,
            forget: false,
            zoom: None,
            canvas: Rc::new(Cell::new(Bounds::default())),
            hover: None,
            mouse: Point::default(),
            drag: None,
            selected: None,
            // Snapshot builds can pick the titles with MDB_TITLES (hover, open, all).
            titles: match std::env::var("MDB_TITLES")
                .ok()
                .filter(|_| cfg!(feature = "snapshot"))
                .as_deref()
                .unwrap_or(&cx.global::<Settings>().titles)
            {
                "open" => Titles::Open,
                "all" => Titles::All,
                _ => Titles::Hover,
            },
            active: true,
            comets: Vec::new(),
            seen: HashSet::new(),
            _breath: breath,
            breathing: false,
            fades: glide::Fades::default(),
            dimmed: false,
            title_fades: glide::Fades::default(),
            placed: None,
            titles_seg: Seg::default(),
            legend_open: cx.global::<Settings>().legend,
            legend_narrow_open: false,
            hashes: Vec::new(),
            newcomers: HashSet::new(),
            #[cfg(feature = "snapshot")]
            spots: HashMap::new(),
            #[cfg(feature = "snapshot")]
            prev_xy: HashMap::new(),
        }
    }

    /// Laid out and framed: nothing moves until the data changes.
    #[cfg(feature = "snapshot")]
    pub fn settled(&self) -> bool {
        self.graph.is_some() && !self.sim.running() && !self.fit_pending
    }

    pub fn set_graph(&mut self, graph: Arc<Graph>, filters: &Filters, cx: &mut Context<Self>) {
        // Data that comes while the tab is hidden waits for it to open: its messages have landed by then.
        let first = self.graph.is_none() || !self.active;
        if std::mem::take(&mut self.forget) {
            (self.saved, self.saved_by_range) = (HashMap::new(), Arc::default());
            (self.shown, self.sim.bodies, self.newcomers) = (Bubbles::default(), Vec::new(), HashSet::new());
            (self.first_layout, self.fit_pending) = (true, true);
        }
        // New messages fly from sender to receiver (not the ones already there when the map opened).
        for m in &graph.messages {
            if self.seen.insert(m.id.clone()) && !first && crate::ui::now_ms().saturating_sub(m.ts) < 60_000 {
                self.queue_comet(&m.from, &m.to, m.kind == MsgKind::Report);
            }
        }
        if filters != &self.filters {
            self.first_layout = true;
            self.fit_pending = true;
        }
        // Another range, or sessions no longer in groups: its own saved picture, and none of the bubbles of the last one.
        let range_key = format!("{:?}{}", filters.range_h, if filters.grouped { " grouped" } else { "" });
        if range_key != self.range_key {
            let previous = std::mem::take(&mut self.saved);
            if !self.range_key.is_empty() {
                Arc::make_mut(&mut self.saved_by_range).insert(std::mem::take(&mut self.range_key), previous);
            }
            self.saved = self.saved_by_range.get(&range_key).cloned().unwrap_or_default();
            self.range_key = range_key;
            // The group selected may not be there: its session is, in a group or not.
            self.selected = self.selected.take().map(|id| self.shown.session(id));
            (self.shown, self.sim.bodies, self.newcomers) = (Bubbles::default(), Vec::new(), HashSet::new());
        }
        self.filters = filters.clone();
        self.colors = state::project_colors(&graph);
        self.graph = Some(graph);
        self.relayout();
        cx.notify();
    }

    pub fn queue_comet(&mut self, from: &str, to: &str, report: bool) {
        // Between two sessions of one bubble, nothing flies.
        if let (Some(a), Some(b)) = (self.shown.of.get(from), self.shown.of.get(to))
            && a != b
        {
            let (from, to) = (from.to_string(), to.to_string());
            self.comets.push(Comet { from, to, started: Instant::now(), color: if report { green() } else { blue() } });
        }
    }

    /// The session the rest of the window shows for a bubble: a group's latest one.
    pub fn session(&self, id: String) -> String {
        self.shown.session(id)
    }

    fn relayout(&mut self) {
        let Some(g) = self.graph.clone() else { return };
        self.placed = None;
        let v = state::visible(&g, &self.filters, now_ms());
        let shown = Bubbles::new(&g, &v, self.filters.grouped, &self.unfolded);
        let nodes = &shown.nodes;

        let mut deg = vec![0u32; nodes.len()];
        // In order: the signature below must be the same for the same map.
        let mut pairs: BTreeMap<(usize, usize), Pair> = BTreeMap::new();
        for &BodyMsg { from: a, to: b, msg } in &shown.messages {
            let m = &g.messages[msg];
            deg[a] += 1;
            deg[b] += 1;
            let key = (a.min(b), a.max(b));
            let p = pairs.entry(key).or_insert(Pair { a: key.0, b: key.1, n: 0, reports: 0, last: 0 });
            p.n += 1;
            p.reports += u32::from(m.kind == MsgKind::Report);
            p.last = p.last.max(m.ts);
        }
        let mut links = shown.links.clone();
        let mut linked = vec![false; nodes.len()];
        let mut subagents = vec![0u32; nodes.len()];
        for &BodyLink { from: a, to: b, kind } in &links {
            linked[a] = true;
            linked[b] = true;
            if kind == EdgeKind::Agent {
                subagents[a] += 1;
            }
        }
        for p in pairs.values() {
            linked[p.a] = true;
            linked[p.b] = true;
        }
        // The sessions of an unfolded group hang from its bubble, as subagents do from a session.
        for (b, hub) in shown.hub.iter().enumerate() {
            if let Some(hub) = *hub {
                linked[hub] |= linked[b];
                linked[b] = true;
                links.push(BodyLink { from: hub, to: b, kind: EdgeKind::Agent });
            }
        }
        let radius: Vec<f32> = (0..nodes.len())
            .map(|b| if shown.holds[b].is_empty() { radius_of(&nodes[b], deg[b]) } else { group_radius(shown.holds[b].len()) })
            .collect();
        let iso: Vec<bool> = nodes.iter().zip(&linked).map(|(n, &l)| state::is_session(n) && !n.live && !l).collect();
        let many = nodes.iter().filter(|n| state::is_session(n)).count() > 24;
        self.quiet = nodes.iter().zip(&deg).map(|(n, &d)| n.kind != NodeKind::Agent && many && !n.live && d < 2).collect();

        // Project anchors on a circle, the busiest project nearest the middle.
        let mut counts: HashMap<&str, usize> = HashMap::new();
        for n in nodes.iter().filter(|n| state::is_session(n)) {
            *counts.entry(&n.project).or_default() += 1;
        }
        let mut list: Vec<(&str, usize)> = counts.into_iter().collect();
        list.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
        let big = if list.len() > 1 { 260.0 + list.len() as f32 * 40.0 } else { 0.0 };
        let mut anchors: HashMap<&str, (f32, f32)> = HashMap::new();
        for (i, (p, _)) in list.iter().enumerate() {
            let a = -std::f32::consts::FRAC_PI_2 + i as f32 / list.len() as f32 * std::f32::consts::TAU;
            let r = big * if i == 0 { 0.35 } else { 1.0 };
            anchors.insert(p, (a.cos() * r, a.sin() * r));
        }
        let remote = (0.0, big + 260.0);
        let middle = nodes.iter().zip(&iso).filter(|(n, i)| !**i && n.kind != NodeKind::Agent).count();
        let on_ring = radius.iter().zip(&iso).filter(|(_, i)| **i).map(|(r, _)| r + layout::RING_PAD);
        let ring_r = layout::ring_radius(middle, on_ring);
        self.sim.ring_r = ring_r;

        let mut h = DefaultHasher::new();
        for n in nodes {
            n.id.hash(&mut h);
        }
        for l in &links {
            (l.from, l.to).hash(&mut h);
        }
        for k in pairs.keys() {
            k.hash(&mut h);
        }
        let signature = h.finish();
        let changed = signature != self.signature;
        self.signature = signature;

        // Where each session was: a folded one, where its group's bubble was.
        let old: HashMap<String, (f32, f32)> =
            self.shown.of.iter().filter_map(|(id, &b)| self.sim.bodies.get(b).map(|bd| (id.clone(), (bd.x, bd.y)))).collect();
        let place = |id: &String| old.get(id).or_else(|| self.saved.get(id)).copied();
        let mut unknown: Vec<usize> = Vec::new();
        let mut bodies: Vec<Body> = Vec::with_capacity(nodes.len());
        for (b, n) in nodes.iter().enumerate() {
            let anchor = anchors.get(n.project.as_str()).copied().unwrap_or(remote);
            // Its session went into a group's bubble or came out of it: the subagent follows.
            let moved = n.parent.as_deref().is_some_and(|p| self.shown.shows(p).is_some_and(|was| Some(was) != shown.shows(p)));
            let known = if shown.hub[b].is_some() {
                // Unfolded sessions find room around their group each time.
                old.get(&n.id).copied().filter(|_| self.shown.shows(&n.id) == Some(&n.id))
            } else if moved {
                None
            } else {
                // A new group takes the place of a session it holds.
                place(&n.id).or_else(|| shown.holds[b].iter().rev().find_map(place))
            };
            let (x, y) = known.unwrap_or_else(|| {
                unknown.push(b);
                let (jx, jy) = jitter(&n.id);
                if iso[b] {
                    let (sin, cos) = (jx / 60.0 * std::f32::consts::TAU).sin_cos();
                    return (ring_r * cos, ring_r * sin);
                }
                let hub = shown.hub[b].map(|hub| (bodies[hub].x, bodies[hub].y));
                let near = hub.or_else(|| n.parent.as_ref().and_then(place)).unwrap_or(anchor);
                (near.0 + jx, near.1 + jy)
            });
            let agent = n.kind == NodeKind::Agent;
            let pad = if agent {
                1.2
            } else if iso[b] {
                layout::RING_PAD
            } else if n.live {
                34.0
            } else if deg[b] >= 2 {
                24.0
            } else {
                10.0
            };
            bodies.push(Body {
                x,
                y,
                vx: 0.0,
                vy: 0.0,
                // While newcomers find their place, every bubble already on the map holds still.
                pinned: !self.newcomers.is_empty() && known.is_some() && !self.newcomers.contains(&n.id),
                r: radius[b] + pad,
                charge: if agent {
                    -14.0
                } else if iso[b] {
                    layout::RING_CHARGE
                } else {
                    -200.0
                },
                anchor,
                anchor_pull: if agent || iso[b] || shown.hub[b].is_some() { 0.0 } else { 0.045 },
                ring: iso[b],
            });
        }
        self.sim.links = links
            .iter()
            .map(|&BodyLink { from: s, to: t, kind }| match kind {
                EdgeKind::Agent if shown.hub[t].is_some() => Link { s, t, distance: 40.0 + radius[s] + radius[t], strength: 1.0 },
                EdgeKind::Agent => Link { s, t, distance: 22.0 + radius[s], strength: 1.0 },
                _ => Link { s, t, distance: 85.0, strength: 0.45 },
            })
            .chain(pairs.values().map(|p| Link { s: p.a, t: p.b, distance: 130.0, strength: 0.14 }))
            .collect();
        self.sim.bodies = bodies;
        self.radius = radius;
        self.links = links;
        self.pairs = pairs.into_values().collect();
        self.subagents = subagents;
        self.hashes = nodes
            .iter()
            .map(|n| {
                let mut h = DefaultHasher::new();
                n.id.hash(&mut h);
                h.finish()
            })
            .collect();
        if changed || self.first_layout {
            // A bubble on the map never moves on its own: new links or arcs between known bubbles only redraw, and
            // new bubbles find their place around the others, which hold still. Only a first map lays out freely.
            if unknown.len() == nodes.len() && !nodes.is_empty() {
                self.newcomers.clear();
                self.sim.alpha = 1.0;
            } else if !unknown.is_empty() {
                self.newcomers.extend(unknown.iter().map(|&b| nodes[b].id.clone()));
                for (b, n) in nodes.iter().enumerate() {
                    self.sim.bodies[b].pinned = !self.newcomers.contains(&n.id);
                }
                self.sim.alpha = self.sim.alpha.max(0.35);
            }
            self.first_layout = nodes.is_empty();
        }
        self.shown = shown;
        // The hovered bubble's number is the last layout's: find the bubble under the mouse again.
        if self.hover.is_some() {
            self.hover = self.hit(self.mouse);
        }
    }

    fn settle(&mut self, cx: &mut Context<Self>) {
        for b in &mut self.sim.bodies {
            b.pinned = false;
        }
        self.newcomers.clear();
        let Some(g) = &self.graph else { return };
        for (b, n) in self.shown.nodes.iter().enumerate().filter(|(b, _)| self.shown.hub[*b].is_none()) {
            self.saved.insert(n.id.clone(), (self.sim.bodies[b].x, self.sim.bodies[b].y));
        }
        let ids: HashSet<Cow<str>> =
            g.nodes.iter().flat_map(|n| [Some(Cow::from(&n.id)), bubbles::work_of(n).map(Cow::from)]).flatten().collect();
        self.saved.retain(|id, _| ids.contains(id.as_str()));
        Arc::make_mut(&mut self.saved_by_range).insert(self.range_key.clone(), self.saved.clone());
        self.settled += 1;
        if !std::mem::replace(&mut self.save_waits, true) {
            cx.spawn(async move |this, cx| {
                cx.background_executor().timer(SAVE_AFTER).await;
                let write = this.update(cx, |m, _| {
                    m.save_waits = false;
                    m.write_places()
                });
                if let Ok(write) = write {
                    cx.background_executor().spawn(async move { write() }).await;
                }
            })
            .detach();
        }
    }

    /// Writes the places as they are now, on the thread that calls it.
    fn write_places(&self) -> impl FnOnce() + Send + use<> {
        let (written, version, places) = (self.written.clone(), self.settled, self.saved_by_range.clone());
        move || write_places(&written, version, &places, &settings::data_dir())
    }

    /// The scale and the offset that show the whole map; None while the canvas has no size, or the map no bubble.
    fn fit(&self) -> Option<(f32, f32, f32)> {
        let size = self.canvas.get().size;
        let (w, h) = (f32::from(size.width), f32::from(size.height));
        if self.sim.bodies.is_empty() || w < 10.0 {
            return None;
        }
        let (mut x0, mut y0, mut x1, mut y1) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
        for b in &self.sim.bodies {
            (x0, y0, x1, y1) = (x0.min(b.x), y0.min(b.y), x1.max(b.x), y1.max(b.y));
        }
        // Keep clear of the Titles switch above and the legend below.
        let (top, bottom) = (52.0, 150.0);
        let ah = (h - top - bottom).max(200.0);
        let k = (0.9 / ((x1 - x0 + 120.0) / w).max((y1 - y0 + 70.0) / ah)).min(1.2);
        Some((k, w / 2.0 - k * (x0 + x1) / 2.0, top + ah / 2.0 - 10.0 - k * (y0 + y1) / 2.0))
    }

    fn do_fit(&mut self) {
        let Some(fit) = self.fit() else { return };
        (self.k, self.tx, self.ty) = fit;
        self.fit_pending = false;
        self.zoom = None;
    }

    /// Where a zoom from `k` by this much ends: the wheel and the pinch stop at the same limits.
    fn zoom_to(&self, k: f32, by: f32) -> f32 {
        zoom_step(k, by, self.fit().map_or(1.0, |(fit, ..)| fit))
    }

    fn to_data(&self, p: Point<Pixels>) -> (f32, f32) {
        let o = self.canvas.get().origin;
        ((f32::from(p.x - o.x) - self.tx) / self.k, (f32::from(p.y - o.y) - self.ty) / self.k)
    }

    /// Zoom to `k`, keeping the canvas point `at` where it is.
    fn zoom_at(&mut self, k: f32, (mx, my): (f32, f32)) {
        (self.tx, self.ty) = (mx - (mx - self.tx) * k / self.k, my - (my - self.ty) * k / self.k);
        self.k = k;
    }

    fn hit(&self, p: Point<Pixels>) -> Option<usize> {
        let bubbles = self.sim.bodies.iter().zip(&self.radius).zip(&self.shown.nodes);
        nearest(self.to_data(p), self.k, bubbles.map(|((b, &r), n)| ((b.x, b.y), r, n.kind == NodeKind::Agent)))
    }

    fn neighbours(&self, b: usize) -> HashSet<usize> {
        let mut set = HashSet::from([b]);
        for &BodyLink { from: s, to: t, .. } in &self.links {
            if s == b {
                set.insert(t);
            }
            if t == b {
                set.insert(s);
            }
        }
        for p in &self.pairs {
            if p.a == b {
                set.insert(p.b);
            }
            if p.b == b {
                set.insert(p.a);
            }
        }
        set
    }

    /// A click selects a bubble, or lets it go when it was selected. A group unfolds and is selected, or folds and is let go.
    fn click(&mut self, hit: Option<usize>) {
        let id = hit.map(|b| self.shown.nodes[b].id.clone());
        let Some(group) = id.clone().filter(|_| hit.is_some_and(|b| !self.shown.holds[b].is_empty())) else {
            self.selected = if id == self.selected { None } else { id };
            return;
        };
        if self.unfolded.remove(&group) {
            self.selected = None;
        } else {
            self.unfolded.insert(group);
            self.selected = id;
        }
        self.relayout();
    }

    /// The bubble of the selected session: its group's when that is folded.
    fn selected_bubble(&self) -> Option<usize> {
        self.selected.as_ref().and_then(|s| self.shown.of.get(s).copied())
    }

    /// A bubble's middle on the canvas.
    fn at(&self, b: usize) -> Point<Pixels> {
        point(px(self.tx + self.sim.bodies[b].x * self.k), px(self.ty + self.sim.bodies[b].y * self.k))
    }

    /// The most important bubbles are drawn over the others, and their titles placed first.
    fn prio(&self, b: usize, selected: Option<usize>) -> u32 {
        let n = &self.shown.nodes[b];
        (Some(b) == selected) as u32 * 1_000_000 + state::working(n) as u32 * 100_000 + n.live as u32 * 10_000 + self.subagents[b]
    }

    fn color(&self, n: &Node) -> Rgba {
        match n.kind {
            NodeKind::Remote | NodeKind::Ghost => rgb(0xb8b9c6),
            _ => self.colors.get(&n.project).copied().unwrap_or(rgb(0x93c5fd)),
        }
    }
}

/// Writes this version of the places, unless it or a later one was: on quitting, one may still be on its way.
fn write_places(written: &Mutex<u64>, version: u64, places: &Places, dir: &Path) {
    let mut written = written.lock().unwrap_or_else(PoisonError::into_inner);
    if version <= *written {
        return;
    }
    *written = version;
    if std::fs::create_dir_all(dir).is_ok()
        && let Ok(json) = serde_json::to_vec(places)
    {
        std::fs::write(dir.join(LAYOUT_FILE), json).ok();
    }
}

/// Whether the box around `points`, grown by `dx` and `dy` on each side, shows on a canvas of size `view`.
fn on_screen(view: Size<Pixels>, dx: f32, dy: f32, points: &[Point<Pixels>]) -> bool {
    let lo = points.iter().fold(points[0], |a, p| a.min(p));
    let hi = points.iter().fold(points[0], |a, p| a.max(p));
    let (dx, dy) = (px(dx), px(dy));
    hi.x + dx > px(0.0) && lo.x - dx < view.width && hi.y + dy > px(0.0) && lo.y - dy < view.height
}

/// How far from its middle a bubble of radius `r` (in pixels) is drawn: its halo, its dot and its badge included.
fn reach(r: f32, k: f32) -> f32 {
    r * 1.25 + 13.0 * k.max(1.0)
}

/// A box and the bubble it belongs to.
type Boxed = (usize, Bounds<Pixels>);

/// Boxes by the cells they touch: a box is compared only with those around it.
#[derive(Default)]
struct Grid(HashMap<(i32, i32), Vec<Boxed>>);

impl Grid {
    fn cells(rect: &Bounds<Pixels>) -> impl Iterator<Item = (i32, i32)> + use<> {
        let cell = |p: Pixels| (f32::from(p) / 64.0).floor() as i32;
        let (x0, x1, y0, y1) = (cell(rect.left()), cell(rect.right()), cell(rect.top()), cell(rect.bottom()));
        (x0..=x1).flat_map(move |x| (y0..=y1).map(move |y| (x, y)))
    }

    fn add(&mut self, b: usize, rect: Bounds<Pixels>) {
        for cell in Self::cells(&rect) {
            self.0.entry(cell).or_default().push((b, rect));
        }
    }

    /// Whether `rect` covers a box, one of the bubble `own` aside.
    fn covers(&self, rect: &Bounds<Pixels>, own: Option<usize>) -> bool {
        Self::cells(rect).any(|c| self.0.get(&c).is_some_and(|boxes| boxes.iter().any(|(b, r)| Some(*b) != own && r.intersects(rect))))
    }
}

/// What one frame draws, in canvas coordinates.
#[derive(Default)]
struct Scene {
    lines: Vec<Line>,
    arrows: Vec<Arrow>,
    circles: Vec<Circle>,
    /// How many sessions each group holds, on its bubble.
    counts: Vec<Label>,
    labels: Rc<Vec<Label>>,
    comets: Vec<CometHead>,
    ripples: Vec<Ripple>,
    /// Sessions not on this computer: a small disc with where they run.
    badges: Vec<Badge>,
}

/// A link: straight, or bent toward `ctrl`.
struct Line {
    from: Point<Pixels>,
    to: Point<Pixels>,
    ctrl: Option<Point<Pixels>>,
    width: f32,
    color: Rgba,
    dashed: bool,
}

/// An arrowhead at `tip`, pointing away from `from`.
struct Arrow {
    tip: Point<Pixels>,
    from: Point<Pixels>,
    color: Rgba,
}

struct Circle {
    center: Point<Pixels>,
    radius: f32,
    fill: Rgba,
    stroke: Rgba,
    /// The stroke's width.
    width: f32,
    dashed: bool,
}

struct Label {
    /// Its top, and its left end or its middle when `centered`.
    at: Point<Pixels>,
    text: SharedString,
    size: f32,
    color: Rgba,
    centered: bool,
    weight: FontWeight,
}

/// The dot of a message on its way.
struct CometHead {
    center: Point<Pixels>,
    color: Rgba,
}

/// The ring a message leaves where it lands.
struct Ripple {
    center: Point<Pixels>,
    radius: f32,
    color: Rgba,
}

struct Badge {
    center: Point<Pixels>,
    radius: f32,
    icon: IconName,
    opacity: f32,
}

fn quad_point(a: Point<Pixels>, c: Point<Pixels>, b: Point<Pixels>, t: f32) -> Point<Pixels> {
    let u = 1.0 - t;
    point(a.x * (u * u) + c.x * (2.0 * u * t) + b.x * (t * t), a.y * (u * u) + c.y * (2.0 * u * t) + b.y * (t * t))
}

fn paint(scene: Scene, bounds: Bounds<Pixels>, window: &mut Window, cx: &mut App) {
    let o = bounds.origin;
    for Line { from, to, ctrl, width, color, dashed } in &scene.lines {
        let (a, b) = (o + *from, o + *to);
        let mut path = PathBuilder::stroke(px(*width));
        match ctrl {
            Some(c) if !*dashed => {
                path.move_to(a);
                path.curve_to(b, o + *c);
            }
            _ if *dashed => {
                // Dashes along the line: 5 drawn, 4 skipped.
                let len = ((b - a).magnitude() as f32).max(1.0);
                let mut d = 0.0;
                while d < len {
                    let (t0, t1) = (d / len, ((d + 5.0) / len).min(1.0));
                    path.move_to(a + (b - a) * t0);
                    path.line_to(a + (b - a) * t1);
                    d += 9.0;
                }
            }
            _ => {
                path.move_to(a);
                path.line_to(b);
            }
        }
        if let Ok(p) = path.build() {
            window.paint_path(p, *color);
        }
    }
    for Arrow { tip, from, color } in &scene.arrows {
        let (tip, from) = (o + *tip, o + *from);
        let d = tip - from;
        let len = (d.magnitude() as f32).max(1e-3);
        let (ux, uy) = (f32::from(d.x) / len, f32::from(d.y) / len);
        let base = point(tip.x - px(ux * 7.0), tip.y - px(uy * 7.0));
        let mut path = PathBuilder::fill();
        path.move_to(tip);
        path.line_to(point(base.x + px(-uy * 3.5), base.y + px(ux * 3.5)));
        path.line_to(point(base.x - px(-uy * 3.5), base.y - px(ux * 3.5)));
        path.close();
        if let Ok(p) = path.build() {
            window.paint_path(p, *color);
        }
    }
    for Circle { center: c, radius: r, fill, stroke, width, dashed } in &scene.circles {
        let c = o + *c;
        let b = Bounds::new(point(c.x - px(*r), c.y - px(*r)), size(px(r * 2.0), px(r * 2.0)));
        let style = if *dashed { BorderStyle::Dashed } else { BorderStyle::Solid };
        window.paint_quad(quad(b, px(*r), *fill, px(*width), *stroke, style));
    }
    for Badge { center: c, radius: r, icon, opacity: op } in &scene.badges {
        let c = o + *c;
        let b = Bounds::new(point(c.x - px(*r), c.y - px(*r)), size(px(r * 2.0), px(r * 2.0)));
        window.paint_quad(quad(b, px(*r), alpha(rgb(0x1b1d2a), *op), px(1.0), alpha(rgb(0xb8b9c6), *op), BorderStyle::Solid));
        let s = r * 1.25;
        let ib = Bounds::new(point(c.x - px(s / 2.0), c.y - px(s / 2.0)), size(px(s), px(s)));
        window.paint_svg(ib, icon.path(), None, TransformationMatrix::unit(), alpha(rgb(0xe4e5ee), *op).into(), cx).ok();
    }
    for Ripple { center: c, radius: r, color } in &scene.ripples {
        let c = o + *c;
        let b = Bounds::new(point(c.x - px(*r), c.y - px(*r)), size(px(r * 2.0), px(r * 2.0)));
        window.paint_quad(quad(b, px(*r), transparent_black(), px(2.5), *color, BorderStyle::Solid));
    }
    for CometHead { center: c, color } in &scene.comets {
        let c = o + *c;
        let b = Bounds::new(point(c.x - px(4.5), c.y - px(4.5)), size(px(9.0), px(9.0)));
        window.paint_quad(quad(b, px(4.5), rgb(0xffffff), px(2.0), *color, BorderStyle::Solid));
    }
    for &Label { at: p, ref text, size: font_size, color, centered: center, weight } in scene.counts.iter().chain(scene.labels.iter()) {
        let font = Font { weight, ..window.text_style().font() };
        let run = |c: Rgba| TextRun {
            len: text.len(),
            font: font.clone(),
            color: c.into(),
            background_color: None,
            underline: None,
            strikethrough: None,
        };
        let fs = px(font_size);
        let halo = window.text_system().shape_line(text.clone(), fs, &[run(alpha(bg(), color.a))], None);
        let line = window.text_system().shape_line(text.clone(), fs, &[run(color)], None);
        let x = if center { p.x - line.width() / 2.0 } else { p.x };
        let origin = o + point(x, p.y);
        // A halo in the background color keeps titles readable over links.
        for (dx, dy) in [(-1.0, 0.0), (1.0, 0.0), (0.0, -1.0), (0.0, 1.0)] {
            halo.paint(origin + point(px(dx), px(dy)), fs * 1.25, TextAlign::Left, None, window, cx).ok();
        }
        line.paint(origin, fs * 1.25, TextAlign::Left, None, window, cx).ok();
    }
}

impl MapView {
    /// The legend, at the bottom right: unfolded with a small button that folds it, or folded into a small square
    /// that unfolds it. A narrow window starts with it folded.
    fn legend(&self, cx: &mut Context<Self>) -> Stateful<Div> {
        let narrow = f32::from(self.canvas.get().size.width) < 680.0;
        let open = if narrow { self.legend_narrow_open } else { self.legend_open };
        // A press on the legend's button is not a press on the map: no drag starts, no bubble is unselected.
        let button = |id: &'static str, icon: IconName, said: std::borrow::Cow<'static, str>| {
            let said = said.into_owned();
            div()
                .id(id)
                .flex()
                .items_center()
                .justify_center()
                .rounded(px(6.0))
                .cursor_pointer()
                .hover(|s| s.bg(rgba(0xffffff14)))
                .child(crate::icons::line(icon, muted(), 13.0))
                .tooltip(move |_, cx| cx.new(|_| crate::shell::Tip { title: said.clone(), detail: String::new() }).into())
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_mouse_up(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(move |m, _, _, cx| {
                    if narrow {
                        m.legend_narrow_open = !open;
                    } else {
                        m.legend_open = !open;
                        settings::change(cx, |s| s.legend = !open);
                    }
                    cx.notify();
                }))
        };
        let frame = div()
            .id("legend")
            .absolute()
            .right(px(16.0))
            .bottom(px(16.0))
            .rounded(px(12.0))
            .bg(rgba(0x11121ad0))
            .border_1()
            .border_color(line());
        if open {
            frame.p(px(10.0)).pr(px(34.0)).child(legend_items()).child(
                button("legend-fold", IconName::Minimize2, t!("map.legend.fold")).absolute().top(px(6.0)).right(px(6.0)).size(px(22.0)),
            )
        } else {
            frame.rounded(px(10.0)).child(button("legend-unfold", IconName::Shapes, t!("map.legend.title")).size(px(30.0)))
        }
    }

    /// Places the titles, the most important first: one never covers another. Then the project names, where nothing is.
    fn place_titles(&mut self, near: Option<&HashSet<usize>>, selected: Option<usize>, far: bool, window: &Window) -> Vec<Label> {
        let (k, view) = (self.k, window.viewport_size());
        let dim = |b: usize| near.is_some_and(|n| !n.contains(&b));
        let font_px = 10.5 * k.clamp(1.0, MAX_TEXT_ZOOM);
        let h = font_px * 1.25;
        let mut fades = std::mem::take(&mut self.title_fades);
        fades.begin();
        // Around the screen, the titles that show in part and those next to them: these take their places too.
        let shows = |b: usize| on_screen(view, 28.0 * font_px, self.radius[b] * k + 3.0 + 4.0 * h, &[self.at(b)]);
        let mut labels: Vec<Label> = Vec::new();
        let mut kept = Grid::default();
        #[cfg(feature = "snapshot")]
        let mut spots: HashMap<usize, bool> = HashMap::new();
        let mut cores = Grid::default();
        let mut order: Vec<(usize, f32)> = Vec::new();
        for b in 0..self.shown.nodes.len() {
            let n = &self.shown.nodes[b];
            if n.kind == NodeKind::Agent {
                continue;
            }
            let in_focus = near.is_some_and(|s| s.contains(&b));
            let wanted = match self.titles {
                Titles::Hover => in_focus,
                Titles::Open => n.live || in_focus,
                Titles::All => (!self.quiet[b] || in_focus) && (!far || n.live || in_focus),
            };
            // Asked off screen too: a title that comes into view is not a new one.
            let shown = fades.get(self.hashes[b] ^ 0xd, if wanted && !dim(b) { 1.0 } else { 0.0 }, 0.0);
            if !shows(b) {
                continue;
            }
            let (c, r) = (self.at(b), self.radius[b] * k);
            cores.add(b, Bounds::new(point(c.x - px(r), c.y - px(r)), size(px(r * 2.0), px(r * 2.0))));
            if shown >= 0.01 {
                order.push((b, shown));
            }
        }
        order.sort_by_cached_key(|&(b, _)| Reverse(self.prio(b, selected)));
        for (b, shown) in order {
            let n = &self.shown.nodes[b];
            let in_focus = near.is_some_and(|s| s.contains(&b));
            let title: SharedString = clip(&n.title, 34).into();
            let width = f32::from(
                window
                    .text_system()
                    .shape_line(
                        title.clone(),
                        px(font_px),
                        &[TextRun {
                            len: title.len(),
                            font: window.text_style().font(),
                            color: Hsla::default(),
                            background_color: None,
                            underline: None,
                            strikethrough: None,
                        }],
                        None,
                    )
                    .width(),
            );
            let (c, r) = (self.at(b), self.radius[b] * k);
            let place = |above: bool| {
                let y = if above { c.y - px(r + 3.0 + h) } else { c.y + px(r + 3.0) };
                Bounds::new(point(c.x - px(width / 2.0), y), size(px(width), px(h)))
            };
            let soft = n.live || Some(b) == selected;
            let free =
                |rect: &Bounds<Pixels>, ignore_cores: bool| !kept.covers(rect, None) && (ignore_cores || !cores.covers(rect, Some(b)));
            let spot = [(false, false), (true, false), (false, true), (true, true)]
                .into_iter()
                .filter(|(_, ignore)| !ignore || soft || in_focus)
                .map(|(above, ignore)| (place(above), ignore))
                .find(|(rect, ignore)| free(rect, *ignore));
            let Some((rect, _)) = spot else { continue };
            kept.add(b, rect);
            #[cfg(feature = "snapshot")]
            spots.insert(b, rect.origin.y < c.y);
            let color = alpha(if n.live { rgb(0xffffff) } else { rgb(0xcfd0dc) }, shown);
            labels.push(Label {
                at: point(c.x, rect.origin.y),
                text: title,
                size: font_px,
                color,
                centered: true,
                weight: if n.live { FontWeight::SEMIBOLD } else { FontWeight::MEDIUM },
            });
            if in_focus && let Some(m) = n.now.as_ref().filter(|_| state::working(n)) {
                let line: SharedString = clip(&format!("⟳ {} · {}", state::tool_name(&m.tool), m.detail), 44).into();
                labels.push(Label {
                    at: point(c.x, rect.origin.y + px(h)),
                    text: line,
                    size: font_px * 0.95,
                    color: alpha(amber(), shown),
                    centered: true,
                    weight: FontWeight::NORMAL,
                });
            }
            if far && self.subagents[b] > 0 {
                labels.push(Label {
                    at: point(c.x + px(r + 5.0), c.y - px(h / 2.0)),
                    text: format!("+{}", self.subagents[b]).into(),
                    size: font_px * 0.95,
                    color: muted(),
                    centered: false,
                    weight: FontWeight::SEMIBOLD,
                });
            }
        }
        #[cfg(feature = "snapshot")]
        {
            let moved = spots.iter().filter(|(b, up)| self.spots.get(b) != Some(up)).count()
                + self.spots.keys().filter(|b| !spots.contains_key(b)).count();
            glide::trace("titles", spots.len() as f32);
            glide::trace("titles_moved", moved as f32);
            self.spots = spots;
        }
        // Project names, faint, behind everything: only where no title or bubble is.
        let mut seen = HashSet::new();
        for b in 0..self.shown.nodes.len() {
            let n = &self.shown.nodes[b];
            if !state::is_session(n) || !seen.insert(n.project.as_str()) || self.sim.bodies[b].ring {
                continue;
            }
            let (ax, ay) = self.sim.bodies[b].anchor;
            let p = point(px(self.tx + ax * k), px(self.ty + ay * k - 60.0 * k.max(0.5)));
            if !on_screen(view, n.project.len() as f32 * 9.0, 20.0, &[p]) {
                continue;
            }
            let text: SharedString = n.project.to_uppercase().into();
            let rect = Bounds::new(point(p.x - px(text.len() as f32 * 4.5), p.y), size(px(text.len() as f32 * 9.0), px(14.0)));
            if !kept.covers(&rect, None) && !cores.covers(&rect, None) {
                let size = 11.0 * k.clamp(1.0, 1.4);
                kept.add(b, rect); // zoomed out, the projects are closer to each other than their names are wide
                labels.insert(0, Label { at: p, text, size, color: faint(), centered: true, weight: FontWeight::SEMIBOLD });
            }
        }
        fades.end();
        self.title_fades = fades;
        labels
    }
}

impl Render for MapView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if let Some(Zooming { to, at, last }) = self.zoom {
            let now = Instant::now();
            // In log space, so zooming in and out feel the same.
            let k = glide::ease(self.k.ln(), to.ln(), (now - last).as_secs_f32()).exp();
            if (k / to - 1.0).abs() < 0.002 {
                self.zoom_at(to, at);
                self.zoom = None;
            } else {
                self.zoom_at(k, at);
                self.zoom = Some(Zooming { to, at, last: now });
                crate::glide::again(window, cx);
            }
        }
        glide::trace("zoom", self.k);
        if self.sim.running() {
            self.sim.tick();
            self.placed = None;
            if self.sim.running() {
                crate::glide::again(window, cx);
            } else {
                self.settle(cx);
            }
        }
        if self.fit_pending && (!self.sim.running() || self.sim.alpha < 0.5) {
            self.do_fit();
            if self.fit_pending {
                crate::glide::again(window, cx); // the canvas has no size before its first frame
            }
        }
        if self.graph.is_none() {
            return div()
                .id("map")
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .text_color(muted())
                .child(t!("map.loading").to_string());
        }

        let k = self.k;
        // The canvas is a part of the window, whose size is known before the canvas is laid out again.
        let view = window.viewport_size();
        let selected = self.selected_bubble();
        let focus = self.hover.or(selected);
        let near = focus.map(|f| self.neighbours(f));
        let dim = |b: usize| near.as_ref().is_some_and(|n| !n.contains(&b));
        let far = k < 0.55 && self.shown.nodes.len() > 150;
        let now = now_ms();
        let mut scene = Scene::default();

        let focus_link = |a: usize, b: usize| focus.is_some_and(|f| f == a || f == b);
        // Hovering dims the rest of the map and shows titles: both fade instead of switching. A fade goes on off screen
        // too. With no focus, now or in the last frame, everything is lit.
        let mut fades = std::mem::take(&mut self.fades);
        fades.begin();
        let dimming = near.is_some() || self.dimmed;
        let mut lit = |key: u64, dim: bool| if dimming { fades.get(key, if dim { 0.0 } else { 1.0 }, 1.0) } else { 1.0 };
        let hk = &self.hashes;
        for &BodyLink { from: s, to: tgt, kind } in &self.links {
            let (a, b) = (self.at(s), self.at(tgt));
            let n = &self.shown.nodes[s];
            let lit = lit(hk[s].wrapping_mul(31) ^ hk[tgt] ^ 0xa, near.is_some() && !focus_link(s, tgt));
            let faded = |c: Rgba, op: f32| alpha(c, 0.12 + (op - 0.12) * lit);
            match kind {
                EdgeKind::Agent => {
                    if (far && !focus_link(s, tgt)) || !on_screen(view, 16.0, 16.0, &[a, b]) {
                        continue;
                    }
                    scene.lines.push(Line { from: a, to: b, ctrl: None, width: 0.7, color: faded(self.color(n), 0.35), dashed: false });
                }
                EdgeKind::Spawn | EdgeKind::Fork => {
                    let d = b - a;
                    let len = (d.magnitude() as f32).max(1.0);
                    let back = (self.radius[tgt] + 5.0) * k / len;
                    let end = b - d * back;
                    if !on_screen(view, 16.0, 16.0, &[a, end]) {
                        continue;
                    }
                    let color = if kind == EdgeKind::Spawn { rgb(0xa78bfa) } else { rgb(0xf472b6) };
                    let dashed = kind == EdgeKind::Fork;
                    scene.lines.push(Line { from: a, to: end, ctrl: None, width: 1.5, color: faded(color, 0.75), dashed });
                    scene.arrows.push(Arrow { tip: end, from: a, color: faded(color, 0.9) });
                }
            }
        }
        for p in &self.pairs {
            let (a, b) = (self.at(p.a), self.at(p.b));
            let mid = point((a.x + b.x) / 2.0, (a.y + b.y) / 2.0);
            let ctrl = point(mid.x - (b.y - a.y) * 0.2, mid.y + (b.x - a.x) * 0.2);
            let color = if p.reports == p.n { green() } else { blue() };
            let fresh = now.saturating_sub(p.last) < 20 * 60_000;
            let lit = lit(hk[p.a].wrapping_mul(37) ^ hk[p.b] ^ 0xb, near.is_some() && !focus_link(p.a, p.b));
            if !on_screen(view, 16.0, 16.0, &[a, ctrl, b]) {
                continue;
            }
            let op = 0.12 + (if fresh { 0.9 } else { 0.6 } - 0.12) * lit;
            let width = 1.3 + (p.n as f32).log2() * 1.1;
            scene.lines.push(Line { from: a, to: b, ctrl: Some(ctrl), width, color: alpha(color, op), dashed: false });
        }

        // Bubbles, then their titles: a title never covers another, the most important stays.
        let breath = breath(now);
        let mut order: Vec<(usize, f32)> = Vec::new();
        for b in (0..self.shown.nodes.len()).rev() {
            if far && self.shown.nodes[b].kind == NodeKind::Agent && !near.as_ref().is_some_and(|s| s.contains(&b)) {
                continue;
            }
            let lit = lit(hk[b] ^ 0xc, dim(b));
            let reach = reach(self.radius[b] * k, k);
            if on_screen(view, reach, reach, &[self.at(b)]) {
                order.push((b, lit));
            }
        }
        order.sort_by_cached_key(|&(b, _)| self.prio(b, selected));
        let mut breathing = false;
        for (b, lit) in order {
            let n = &self.shown.nodes[b];
            let agent = n.kind == NodeKind::Agent;
            let c = self.at(b);
            let r = self.radius[b] * k;
            let pc = self.color(n);
            let op = 0.12 + (if n.archived && !n.live { 0.38 } else { 1.0 } - 0.12) * lit;
            let (fill, stroke, width, dashed) = match n.kind {
                NodeKind::Remote | NodeKind::Ghost => (rgb(0x0b0c12), rgb(0xb8b9c6), 1.4, true),
                NodeKind::Agent if n.live => (amber(), amber(), 0.0, false),
                NodeKind::Agent => (pc, pc, 0.8, false),
                _ if n.live => (mix(pc, rgb(0x0b0c12), 0.6), mix(pc, rgb(0xffffff), 0.7), 1.4, false),
                _ => (mix(pc, rgb(0x0b0c12), 0.22), pc, 1.4, true),
            };
            let selected = Some(b) == selected;
            if state::working(n) && !dim(b) {
                breathing = true;
                scene.circles.push(Circle {
                    center: c,
                    radius: r + 9.0 * k.max(0.6) * (1.0 + 0.35 * breath),
                    fill: alpha(amber(), 0.05 + 0.13 * (1.0 - breath)),
                    stroke: alpha(amber(), 0.0),
                    width: 0.0,
                    dashed: false,
                });
                scene.circles.push(Circle {
                    center: c,
                    radius: r + 4.5 * k.max(0.6),
                    fill: alpha(amber(), 0.0),
                    stroke: alpha(amber(), op),
                    width: 2.0,
                    dashed: true,
                });
            }
            let (stroke, width) = if selected { (blue(), 2.5) } else { (stroke, width) };
            scene.circles.push(Circle {
                center: c,
                radius: r.max(1.5),
                fill: alpha(fill, op),
                stroke: alpha(stroke, op),
                width,
                dashed: dashed && !selected,
            });
            if n.live && !agent {
                let dr = (r * 0.3).max(3.0);
                let dc = point(c.x + px(r * 0.72), c.y - px(r * 0.72));
                scene.circles.push(Circle {
                    center: dc,
                    radius: dr,
                    fill: alpha(if state::working(n) { amber() } else { green() }, op),
                    stroke: alpha(bg(), op),
                    width: 2.5,
                    dashed: false,
                });
            }
            if !agent
                && let (o, Some(icon)) = (crate::state::origin(n), crate::state::origin(n).icon())
                && o != Origin::Here
            {
                // On the lower right edge, mostly outside: small bubbles stay visible.
                let br = (r * 0.36).max(5.0);
                let d = r * 0.71 + br * 0.45;
                scene.badges.push(Badge { center: point(c.x + px(d), c.y + px(d)), radius: br, icon, opacity: op });
            }
            if !self.shown.holds[b].is_empty() {
                let size = (self.radius[b] * k.min(MAX_TEXT_ZOOM)).max(9.0);
                scene.counts.push(Label {
                    at: point(c.x, c.y - px(size * 0.625)),
                    text: self.shown.holds[b].len().to_string().into(),
                    size,
                    color: alpha(rgb(0xffffff), op),
                    centered: true,
                    weight: FontWeight::SEMIBOLD,
                });
            }
        }

        let titles_for = TitlesFor { view, zoom: (k, self.tx, self.ty), focus, selected, titles: self.titles };
        scene.labels = match self.placed.take() {
            Some((made_for, labels)) if made_for == titles_for && !self.title_fades.moving => labels,
            _ => Rc::new(self.place_titles(near.as_ref(), selected, far, window)),
        };
        self.placed = Some((titles_for, scene.labels.clone()));
        #[cfg(feature = "snapshot")]
        {
            glide::trace("alpha", self.sim.alpha);
            let xy: HashMap<u64, (f32, f32)> = self.hashes.iter().zip(&self.sim.bodies).map(|(h, b)| (*h, (b.x, b.y))).collect();
            let moved =
                xy.iter().filter(|(h, p)| self.prev_xy.get(h).is_some_and(|q| (q.0 - p.0).abs() + (q.1 - p.1).abs() > 0.01)).count();
            glide::trace("bubbles_moved", moved as f32);
            glide::trace("bubbles", xy.len() as f32);
            self.prev_xy = xy;
        }

        // Comets: a dot flies along the arc, then a ripple at the receiver.
        self.comets.retain(|c| c.started.elapsed() < COMET + RIPPLE);
        for c in &self.comets {
            let (Some(&from), Some(&to)) = (self.shown.of.get(&c.from), self.shown.of.get(&c.to)) else { continue };
            let (a, b) = (self.at(from), self.at(to));
            let e = c.started.elapsed();
            if e < COMET {
                let t = e.as_secs_f32() / COMET.as_secs_f32();
                let t = t * t * (3.0 - 2.0 * t);
                let mid = point((a.x + b.x) / 2.0, (a.y + b.y) / 2.0);
                let ctrl = point(mid.x - (b.y - a.y) * 0.2, mid.y + (b.x - a.x) * 0.2);
                scene.comets.push(CometHead { center: quad_point(a, ctrl, b, t), color: c.color });
            } else {
                let t = (e - COMET).as_secs_f32() / RIPPLE.as_secs_f32();
                scene.ripples.push(Ripple { center: b, radius: self.radius[to] * k + 34.0 * t, color: alpha(c.color, 1.0 - t) });
            }
        }
        fades.end();
        (self.dimmed, self.breathing) = (near.is_some() || fades.moving, breathing);
        if fades.moving || self.title_fades.moving {
            crate::glide::again(window, cx);
        }
        self.fades = fades;
        if !self.comets.is_empty() {
            crate::glide::again(window, cx);
        }

        let canvas_bounds = self.canvas.clone();
        let tip = self.hover.map(|b| {
            let held = self.shown.holds[b].len();
            let count = (held > 0).then(|| format!("{held} {}", i18n::count("shell.stats.sessions", held as u64)));
            tip_at(self.mouse, state::node_tip(&self.shown.nodes[b], now).children(count))
        });

        // The id stays the English name whatever the language.
        let titles_seg = |id: &'static str, label: String, mode: Titles| {
            div()
                .id(id)
                .px(px(10.0))
                .py(px(3.0))
                .rounded(px(6.0))
                .cursor_pointer()
                .text_size(px(12.0))
                .text_color(if self.titles == mode { text() } else { muted() })
                .child(label)
                .on_click(cx.listener(move |m, _, _, cx| {
                    m.titles = mode;
                    let name = match mode {
                        Titles::All => "all",
                        Titles::Open => "open",
                        Titles::Hover => "hover",
                    };
                    settings::change(cx, |s| s.titles = name.into());
                    cx.notify();
                }))
                .into_any_element()
        };
        let titles_index = [Titles::Hover, Titles::Open, Titles::All].iter().position(|t| *t == self.titles).unwrap_or(0);
        let titles_items = vec![
            titles_seg("Hover", t!("map.titles.hover").to_string(), Titles::Hover),
            titles_seg("Open", t!("map.titles.open").to_string(), Titles::Open),
            titles_seg("All", t!("map.titles.all").to_string(), Titles::All),
        ];
        let titles_control = self.titles_seg.render(titles_index, titles_items, window, cx);

        div()
            .id("map")
            .size_full()
            .relative()
            .overflow_hidden()
            .bg(bg())
            .child(
                canvas(move |bounds, _, _| canvas_bounds.set(bounds), move |bounds, _, window, cx| paint(scene, bounds, window, cx))
                    .size_full(),
            )
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|m, e: &MouseDownEvent, _, _| {
                    m.drag = Some(Drag { start: e.position, tx: m.tx, ty: m.ty, moved: false });
                }),
            )
            .on_mouse_move(cx.listener(|m, e: &MouseMoveEvent, _, cx| {
                m.mouse = e.position;
                if let Some(Drag { start, tx, ty, moved }) = m.drag.as_mut() {
                    let d = e.position - *start;
                    if *moved || (d.magnitude() as f32) > 3.0 {
                        *moved = true;
                        (m.tx, m.ty) = (*tx + f32::from(d.x), *ty + f32::from(d.y));
                        cx.notify();
                    }
                    return;
                }
                let hover = m.hit(e.position);
                if hover != m.hover {
                    m.hover = hover;
                    cx.notify();
                } else if hover.is_some() {
                    cx.notify(); // the tooltip follows the pointer
                }
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|m, e: &MouseUpEvent, _, cx| {
                    let moved = m.drag.take().is_some_and(|d| d.moved);
                    if moved {
                        return;
                    }
                    m.click(m.hit(e.position));
                    cx.emit(MapEvent::Select);
                    cx.notify();
                }),
            )
            // As in Figma: on a trackpad two fingers move the map and a pinch zooms (⌘ or ctrl with two fingers zooms
            // too); a mouse wheel zooms, sliding from notch to notch.
            .on_scroll(cx.listener(|m, e: &ScrollEvent, window, cx| {
                let d = e.delta.pixel_delta(window.line_height());
                let o = m.canvas.get().origin;
                let at = (f32::from(e.position.x - o.x), f32::from(e.position.y - o.y));
                let zoom_key = e.modifiers.platform || e.modifiers.control;
                if e.delta.precise() && !zoom_key {
                    m.zoom = None;
                    (m.tx, m.ty) = (m.tx + f32::from(d.x), m.ty + f32::from(d.y));
                } else {
                    let to = m.zoom_to(m.zoom.map_or(m.k, |z| z.to), (f32::from(d.y) * 0.003).exp());
                    if e.delta.precise() || glide::off() {
                        m.zoom = None;
                        m.zoom_at(to, at);
                    } else {
                        m.zoom = Some(Zooming { to, at, last: Instant::now() });
                    }
                }
                glide::trace("pan_x", m.tx);
                cx.notify();
            }))
            .on_pinch(cx.listener(|m, e: &PinchEvent, _, cx| {
                let o = m.canvas.get().origin;
                let at = (f32::from(e.position.x - o.x), f32::from(e.position.y - o.y));
                m.zoom = None;
                m.zoom_at(m.zoom_to(m.k, 1.0 + e.delta), at);
                cx.notify();
            }))
            .child(
                div()
                    .absolute()
                    .top(px(8.0))
                    .left(px(12.0))
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    // The label sits outside the control: it names it, it is not one of its options.
                    .child(div().text_size(px(11.0)).text_color(faint()).child(t!("map.titles.label").to_string()))
                    .child(titles_control),
            )
            .child(self.legend(cx))
            .children(tip)
    }
}

/// What the map's colors and shapes mean, on two columns.
fn legend_items() -> Div {
    // Every swatch sits in the middle of a slot as wide as the widest, so the texts start on one column.
    let item = |swatch: Div, label: Cow<str>| {
        let slot = div().w(px(14.0)).flex_none().flex().justify_center().child(swatch);
        div().flex().items_center().gap(px(7.0)).child(slot).child(label.into_owned())
    };
    let ring = |c: Rgba, dashed: bool| div().size(px(10.0)).rounded_full().border_1().border_color(c).when(dashed, |d| d.border_dashed());
    let bar = |c: Rgba| div().w(px(14.0)).h(px(2.0)).bg(c);
    let badge = |icon: IconName| {
        div()
            .size(px(14.0))
            .rounded_full()
            .border_1()
            .border_color(rgb(0xb8b9c6))
            .bg(rgb(0x1b1d2a))
            .flex()
            .items_center()
            .justify_center()
            .child(crate::icons::line(icon, rgb(0xe4e5ee), 9.0))
    };
    div()
        .grid()
        .grid_cols(2)
        .gap_x(px(16.0))
        .gap_y(px(5.0))
        .text_size(px(11.0))
        .text_color(muted())
        .child(item(dot(amber()), t!("map.legend.working")))
        .child(item(dot(green()), t!("map.legend.idle")))
        .child(item(ring(rgb(0x7c9cff), true), t!("map.legend.closed")))
        .child(item(badge(IconName::Server), t!("map.legend.machine")))
        .child(item(badge(IconName::Cloud), t!("map.legend.remote")))
        .child(item(bar(rgb(0xa78bfa)), t!("map.legend.started")))
        .child(item(bar(rgb(0xf472b6)), t!("map.legend.forked")))
        .child(item(bar(blue()), t!("map.legend.message")))
        .child(item(bar(green()), t!("map.legend.report")))
        .child(item(dot(rgb(0x7c9cff)).size(px(5.0)), t!("map.legend.subagent")))
}

#[cfg(test)]
mod tests {
    use super::{
        Bounds, Grid, LAYOUT_FILE, MAX_ZOOM, MIN_ZOOM, Pixels, Places, Point, breath, nearest, on_screen, point, px, reach, size,
        write_places, zoom_step,
    };
    use std::sync::Mutex;

    fn at(x: f32, y: f32) -> Point<Pixels> {
        point(px(x), px(y))
    }

    #[test]
    fn what_shows_on_screen() {
        let shows = |margin: f32, points: &[Point<Pixels>]| on_screen(size(px(800.0), px(600.0)), margin, margin, points);
        assert!(shows(10.0, &[at(400.0, 300.0)]));
        assert!(!shows(10.0, &[at(-200.0, 300.0)]) && !shows(10.0, &[at(400.0, 811.0)]), "far out on either side");
        // A bubble of 20 px whose middle is 30 px out: its halo still shows.
        assert!(!shows(20.0, &[at(-30.0, 300.0)]) && shows(reach(20.0, 1.0), &[at(-30.0, 300.0)]));
        assert!(shows(0.0, &[at(-500.0, 100.0), at(1500.0, 500.0)]), "a link that crosses, both ends out");
        assert!(!shows(16.0, &[at(-500.0, -90.0), at(1500.0, -20.0)]), "a link that passes above");
        assert!(shows(16.0, &[at(100.0, -90.0), at(400.0, 80.0), at(700.0, -90.0)]), "an arc that bends into view");
    }

    #[test]
    fn the_grid_finds_what_comparing_with_all_finds() {
        // Boxes of many sizes, some on negative coordinates and some wider than a cell.
        let boxes: Vec<_> = (0..300_usize)
            .map(|i| {
                let (x, y) = ((i * 7919 % 1500) as f32 - 300.0, (i * 104_729 % 1100) as f32 - 250.0);
                Bounds::new(at(x, y), size(px((i * 31 % 190) as f32 + 1.0), px((i * 17 % 40) as f32 + 1.0)))
            })
            .collect();
        let mut grid = Grid::default();
        for (i, b) in boxes.iter().enumerate().take(150) {
            grid.add(i, *b);
        }
        let mut found = 0;
        for (i, b) in boxes.iter().enumerate() {
            let all = boxes.iter().enumerate().take(150).any(|(o, r)| o != i && r.intersects(b));
            assert_eq!(grid.covers(b, Some(i)), all, "box {i}");
            found += usize::from(all);
        }
        assert!(found > 30 && found < 270, "{found}: both answers should come up");
    }

    #[test]
    fn zoom_steps_stop_at_the_limits() {
        // A wheel notch, a pinch, and one larger than any hand makes.
        for by in [0.9, 0.5, -3.0] {
            let out = |fit: f32| (0..200).fold(fit, |k, _| zoom_step(k, by, fit));
            assert_eq!(out(0.4), MIN_ZOOM);
            assert_eq!(out(0.02), 0.01, "a map that fits at less: half of it, with room around");
        }
        for by in [1.1, 1.5, 1e9] {
            assert_eq!((0..200).fold(0.4, |k, _| zoom_step(k, by, 0.4)), MAX_ZOOM);
        }
        assert_eq!(zoom_step(1.0, 1.1, 0.4), 1.1, "between the limits, the step as asked");
    }

    #[test]
    fn a_zoom_never_goes_the_other_way() {
        // Fitted at 0.01, then the window grew or bubbles left: the lower limit is above the scale now.
        assert_eq!(zoom_step(0.01, 0.9, 0.4), 0.01);
        assert_eq!(zoom_step(0.01, 1.1, 0.4), 0.01 * 1.1);
        assert!(zoom_step(0.02, 0.9, 0.02) < 0.02, "fitted below 0.03, it still zooms out");
    }

    #[test]
    fn a_click_hits_the_session_under_it_at_both_ends() {
        // A session with a subagent next to it, and another session.
        let bubbles = [((0.0, 0.0), 14.0, false), ((36.0, 0.0), 3.4, true), ((400.0, 0.0), 14.0, false)];
        let hit = |k: f32, x: f32| nearest((x / k, 0.0), k, bubbles.into_iter());
        // At 0.03 the subagent is a pixel from its session, and the other session twelve.
        assert_eq!((hit(MIN_ZOOM, 0.0), hit(MIN_ZOOM, 1.0), hit(MIN_ZOOM, 12.0)), (Some(0), Some(0), Some(2)));
        assert_eq!((hit(1.0, 0.0), hit(1.0, 36.0), hit(1.0, 25.0)), (Some(0), Some(1), None));
        assert_eq!((hit(MAX_ZOOM, 165.0), hit(MAX_ZOOM, 180.0), hit(MAX_ZOOM, 432.0)), (Some(0), None, Some(1)));
    }

    #[test]
    fn halos_breathe_at_a_present_day_time() {
        let now = 1_800_000_000_000;
        // One redraw to the next, over one breath.
        let steps: Vec<f32> = (0..22).map(|i| breath(now + i * 83)).collect();
        assert!(steps.windows(2).all(|w| w[0] != w[1]), "{steps:?}");
        let all: Vec<f32> = (0..=1800).map(|ms| breath(now + ms)).collect();
        assert!(all.iter().any(|&b| b < 0.001) && all.iter().any(|&b| b > 0.999), "the whole range");
        assert!(all.windows(2).all(|w| (w[0] - w[1]).abs() < 0.002), "no jump, where it wraps included");
        assert!((0..1800).all(|ms| breath(now + ms) == breath(now + ms + 1800)));
    }

    #[test]
    fn older_places_never_replace_newer_ones() {
        let dir = std::env::temp_dir().join(format!("asterism-places-{}", std::process::id()));
        let places = |x: f32| Places::from([("24h".to_string(), [("s".to_string(), (x, 0.0))].into())]);
        let read = || serde_json::from_slice::<Places>(&std::fs::read(dir.join(LAYOUT_FILE)).unwrap()).unwrap();
        let written = Mutex::new(0);
        write_places(&written, 0, &places(0.0), &dir);
        assert!(!dir.exists(), "nothing settled yet: nothing to write");
        write_places(&written, 2, &places(2.0), &dir);
        write_places(&written, 1, &places(1.0), &dir);
        assert_eq!(read(), places(2.0));
        write_places(&written, 3, &places(3.0), &dir);
        assert_eq!(read(), places(3.0));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
