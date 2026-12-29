//! The map's bubbles: one per session, subagent or name in a message, and one for all the sessions of a piece of work:
//! an issue, or a worktree. A group's bubble gets what its sessions have; unfolded, it stays with them around it.
use crate::state::{self, Visible};
use asterism_core::graph::{EdgeKind, Graph, Node};
use std::collections::{BTreeMap, HashMap, HashSet};

/// A link drawn between two bubbles, by their indexes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct BodyLink {
    pub from: usize,
    pub to: usize,
    pub kind: EdgeKind,
}

/// A message between two bubbles, by their indexes and its own in the graph.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BodyMsg {
    pub from: usize,
    pub to: usize,
    pub msg: usize,
}

#[derive(Default)]
pub struct Bubbles {
    /// What each one shows. A group is made up as a session: the title of its latest one, open or working when one is.
    /// Groups come first.
    pub nodes: Vec<Node>,
    /// The sessions a group holds, the latest last; none for any other bubble.
    pub holds: Vec<Vec<String>>,
    /// The group a session comes from, when it is unfolded.
    pub hub: Vec<Option<usize>>,
    /// The bubble of each visible node, by its id (its group's when that is folded), and of each group.
    pub of: HashMap<String, usize>,
    pub links: Vec<BodyLink>,
    pub messages: Vec<BodyMsg>,
}

/// The issue a session's name gives: `#12` or `api#12` in `<app> #12 Builder · <title>`. Only the shape counts: an
/// issue, a word, then ` · `.
fn issue_in(title: &str) -> Option<&str> {
    let (before, _) = title.split_once(" · ")?;
    let issue = before.split_whitespace().rev().nth(1)?;
    let (_, number) = issue.rsplit_once('#')?;
    (!number.is_empty() && number.bytes().all(|b| b.is_ascii_digit())).then_some(issue)
}

/// The issue of a session: the one demo mode made up, else the one its name gives.
pub fn issue_of(n: &Node) -> Option<&str> {
    n.issue.as_deref().or_else(|| issue_in(&n.title))
}

fn worktree_work(n: &Node) -> Option<String> {
    n.worktree.as_ref().map(|w| format!("work:{}:{}:{w}", n.project, n.machine))
}

/// The piece of work of a session, within its project: the issue in its name, else its worktree. It is the id of the
/// group's bubble.
pub fn work_of(n: &Node) -> Option<String> {
    if !state::is_session(n) {
        return None;
    }
    issue_of(n).map(|issue| format!("work:{}:{issue}", n.project)).or_else(|| worktree_work(n))
}

fn group(id: &str, sessions: &[&Node]) -> Option<Node> {
    let busiest = sessions.iter().max_by_key(|n| (state::working(n), n.live))?;
    Some(Node {
        id: id.to_string(),
        live: busiest.live,
        status: busiest.status.clone(),
        now: busiest.now.clone(),
        archived: sessions.iter().all(|n| n.archived),
        ..(*sessions.last()?).clone()
    })
}

impl Bubbles {
    pub fn new(g: &Graph, v: &Visible, grouped: bool, unfolded: &HashSet<String>) -> Bubbles {
        let mut works: BTreeMap<String, Vec<&Node>> = BTreeMap::new();
        if grouped {
            let mut sessions: Vec<&Node> = v.nodes.iter().map(|&i| &g.nodes[i]).filter(|n| state::is_session(n)).collect();
            sessions.sort_by_key(|n| (n.last_at, &n.id));
            // A session whose name gives no issue goes with the ones of its worktree, whose names may give one.
            let issues: HashMap<String, String> =
                sessions.iter().filter(|n| issue_of(n).is_some()).filter_map(|n| Some((worktree_work(n)?, work_of(n)?))).collect();
            for n in sessions {
                if let Some(work) = work_of(n) {
                    works.entry(issues.get(&work).cloned().unwrap_or(work)).or_default().push(n);
                }
            }
            works.retain(|_, sessions| sessions.len() > 1);
        }

        let mut b = Bubbles::default();
        let mut hubs: HashMap<&str, usize> = HashMap::new();
        for (id, sessions) in &works {
            let Some(n) = group(id, sessions) else { continue };
            let hub = b.add(n, sessions.iter().map(|n| n.id.clone()).collect(), None);
            for n in sessions {
                if unfolded.contains(id) {
                    hubs.insert(&n.id, hub);
                } else {
                    b.of.insert(n.id.clone(), hub);
                }
            }
        }
        for n in v.nodes.iter().map(|&i| &g.nodes[i]) {
            if !b.of.contains_key(&n.id) {
                b.add(n.clone(), Vec::new(), hubs.get(n.id.as_str()).copied());
            }
        }

        // What two sessions of one bubble have between them stays inside it.
        let ends = |from: &str, to: &str| Some((*b.of.get(from)?, *b.of.get(to)?)).filter(|(from, to)| from != to);
        let mut seen = HashSet::new();
        let links = v.edges.iter().map(|&e| &g.edges[e]);
        let links = links.filter_map(|e| ends(&e.from, &e.to).map(|(from, to)| BodyLink { from, to, kind: e.kind }));
        let links = links.filter(|l| seen.insert(*l)).collect();
        let messages = v.messages.iter().filter_map(|&msg| {
            let (from, to) = ends(&g.messages[msg].from, &g.messages[msg].to)?;
            Some(BodyMsg { from, to, msg })
        });
        let messages = messages.collect();
        Bubbles { links, messages, ..b }
    }

    fn add(&mut self, n: Node, holds: Vec<String>, hub: Option<usize>) -> usize {
        let b = self.nodes.len();
        self.of.insert(n.id.clone(), b);
        self.nodes.push(n);
        self.holds.push(holds);
        self.hub.push(hub);
        b
    }

    /// The id of the bubble that shows this node.
    pub fn shows(&self, id: &str) -> Option<&str> {
        self.of.get(id).map(|&b| self.nodes[b].id.as_str())
    }

    /// The session to show for a bubble picked on the map: the latest one of a group.
    pub fn session(&self, id: String) -> String {
        let latest = self.nodes.iter().position(|n| n.id == id).and_then(|b| self.holds[b].last());
        latest.cloned().unwrap_or(id)
    }
}

#[cfg(test)]
mod tests {
    use super::{Bubbles, issue_in};
    use crate::state::{self, Filters};
    use asterism_core::graph::{Edge, EdgeKind, Graph, Msg, MsgKind, Node, NodeKind};
    use std::collections::HashSet;

    /// Sessions are later the further they are in the list.
    fn graph(nodes: &[(&str, &str, &str, Option<&str>)]) -> Graph {
        let node = |(i, (id, project, title, worktree)): (usize, &(&str, &str, &str, Option<&str>))| {
            let agent = id.starts_with("agent");
            serde_json::from_value::<Node>(serde_json::json!({
                "id": id, "project": project, "title": title, "worktree": worktree, "kind": if agent { "agent" } else { "cli" },
                "created_at": i + 1, "last_at": i + 1, "archived": false, "live": false, "status": "offline", "status_at": 0,
                "turns": 0, "scheduled": false, "prs": [], "parent": agent.then_some(title),
            }))
            .unwrap()
        };
        let nodes: Vec<Node> = nodes.iter().enumerate().map(node).collect();
        let agents = nodes.iter().filter(|n| n.kind == NodeKind::Agent);
        let edges = agents.map(|a| Edge { from: a.parent.clone().unwrap(), to: a.id.clone(), kind: EdgeKind::Agent, at: 1 }).collect();
        Graph { nodes, edges, ..Graph::default() }
    }

    fn link(g: &mut Graph, from: &str, to: &str) {
        g.edges.push(Edge { from: from.into(), to: to.into(), kind: EdgeKind::Spawn, at: 1 });
        let (summary, text, note) = Default::default();
        let id = format!("m{}", g.messages.len());
        g.messages.push(Msg { id, from: from.into(), to: to.into(), ts: 1, summary, text, ok: None, note, kind: MsgKind::Message });
    }

    fn bubbles(g: &Graph, grouped: bool, unfolded: &HashSet<String>) -> Bubbles {
        let v = state::visible(g, &Filters { range_h: None, ..Filters::default() }, 100);
        Bubbles::new(g, &v, grouped, unfolded)
    }

    /// The sessions of each group, then the bubbles that are not one.
    fn parts(b: &Bubbles) -> (Vec<Vec<&str>>, Vec<&str>) {
        let (groups, alone): (Vec<usize>, Vec<usize>) = (0..b.nodes.len()).partition(|&i| !b.holds[i].is_empty());
        let groups = groups.into_iter().map(|i| b.holds[i].iter().map(String::as_str).collect()).collect();
        (groups, alone.into_iter().map(|i| b.nodes[i].id.as_str()).collect())
    }

    #[test]
    fn a_name_gives_its_issue_by_its_shape() {
        assert_eq!(issue_in("pitwall #12 Builder · Fix the login page"), Some("#12"));
        assert_eq!(issue_in("Another name #12 Reviewer · Fix #13 now · again"), Some("#12"));
        assert_eq!(issue_in("pitwall api#7 Planner · Fix"), Some("api#7"));
        assert_eq!(issue_in("#7 Task · Fix"), Some("#7"));
        for other in
            ["Fix #12", "Fix #12 now", "pitwall orchestrator · asterism", "Notes · see #12 there", "a #x Builder · b", "#12 · Fix", ""]
        {
            assert_eq!(issue_in(other), None, "{other}");
        }
    }

    #[test]
    fn sessions_of_one_issue_or_worktree_share_a_bubble() {
        let g = graph(&[
            ("build", "shop", "pitwall #12 Builder · Cart", Some("/w/issue-12")),
            ("review1", "shop", "pitwall #12 Reviewer · Cart", Some("/runs/1/code")),
            ("review2", "shop", "pitwall #12 Reviewer · Cart", Some("/runs/2/code")),
            ("hand", "shop", "look at the cart", Some("/w/issue-12")), // no issue in its name, in the worktree of one
            ("review3", "shop", "pitwall #12 Reviewer · The cart", None),
            ("other", "blog", "pitwall #12 Builder · Feed", None), // the same number in another project
            ("api", "shop", "pitwall api#12 Builder · Cart", None), // and in another repository
            ("fix1", "shop", "fix the tests", Some("/w/fix")),
            ("fix2", "shop", "and the docs", Some("/w/fix")),
            ("main1", "shop", "a question", None),
            ("main2", "shop", "another one", None),
        ]);
        let b = bubbles(&g, true, &HashSet::new());
        let (mut groups, alone) = parts(&b);
        groups.sort();
        assert_eq!(groups, [vec!["build", "review1", "review2", "hand", "review3"], vec!["fix1", "fix2"]]);
        assert_eq!(alone, ["other", "api", "main1", "main2"]);
        let title = |session: &str| b.nodes[b.of[session]].title.as_str();
        assert_eq!((title("build"), title("fix1")), ("pitwall #12 Reviewer · The cart", "and the docs"), "the latest one's");
        assert_eq!(b.session(b.shows("fix1").unwrap().to_string()), "fix2");
        assert_eq!(b.session("main1".into()), "main1");
        // With the grouping off, every session as before.
        let apart = bubbles(&g, false, &HashSet::new());
        let (groups, alone) = parts(&apart);
        assert_eq!((groups.len(), alone.len()), (0, g.nodes.len()));
    }

    #[test]
    fn a_folder_on_two_machines_is_two_worktrees() {
        let mut g = graph(&[("a", "shop", "one", Some("/w/fix")), ("b", "shop", "two", Some("/w/fix"))]);
        g.nodes[1].machine = "vps".into();
        assert_eq!(parts(&bubbles(&g, true, &HashSet::new())).1, ["a", "b"]);
    }

    #[test]
    fn a_group_is_open_or_working_when_one_of_its_sessions_is() {
        let w = Some("/w/fix");
        let mut g = graph(&[("a", "shop", "one", w), ("b", "shop", "two", w), ("c", "shop", "three", w)]);
        let shown = |g: &Graph| {
            let n = &bubbles(g, true, &HashSet::new()).nodes[0];
            (n.live, state::working(n), n.archived)
        };
        (g.nodes[0].archived, g.nodes[1].archived) = (true, true);
        assert_eq!(shown(&g), (false, false, false), "not all are archived");
        (g.nodes[1].live, g.nodes[1].status) = (true, "idle".into());
        assert_eq!(shown(&g), (true, false, false));
        (g.nodes[0].live, g.nodes[0].status) = (true, "busy".into());
        assert_eq!(shown(&g), (true, true, false));
    }

    #[test]
    fn a_group_gets_the_links_messages_and_subagents_of_its_sessions() {
        let w = Some("/w/fix");
        let mut g =
            graph(&[("a", "shop", "one", w), ("b", "shop", "two", w), ("c", "shop", "three", None), ("agent:x", "shop", "a", None)]);
        for (from, to) in [("a", "b"), ("a", "c"), ("b", "c")] {
            link(&mut g, from, to);
        }
        let ends = |b: &Bubbles| {
            let name = |i: usize| if b.holds[i].is_empty() { b.nodes[i].id.clone() } else { "group".into() };
            let mut links: Vec<_> = b.links.iter().map(|l| (name(l.from), name(l.to))).collect();
            let mut messages: Vec<_> = b.messages.iter().map(|m| (name(m.from), name(m.to))).collect();
            links.sort();
            messages.sort();
            (links, messages)
        };
        let pair = |a: &str, b: &str| (a.to_string(), b.to_string());

        // Folded: one link where two sessions had the same, every message, and nothing between its own sessions.
        let folded = bubbles(&g, true, &HashSet::new());
        let (links, messages) = ends(&folded);
        assert_eq!(links, [pair("group", "agent:x"), pair("group", "c")]);
        assert_eq!(messages, [pair("group", "c"), pair("group", "c")]);

        // Unfolded: its bubble stays, with its sessions around it, and each has its own again.
        let unfolded = bubbles(&g, true, &HashSet::from([folded.shows("a").unwrap().to_string()]));
        let (links, messages) = ends(&unfolded);
        assert_eq!(links, [pair("a", "agent:x"), pair("a", "b"), pair("a", "c"), pair("b", "c")]);
        assert_eq!(messages, [pair("a", "b"), pair("a", "c"), pair("b", "c")]);
        assert_eq!(unfolded.holds[0], ["a", "b"]);
        let around: Vec<&str> = (0..unfolded.nodes.len()).filter(|&i| unfolded.hub[i] == Some(0)).map(|i| &*unfolded.nodes[i].id).collect();
        assert_eq!(around, ["a", "b"]);
    }
}
