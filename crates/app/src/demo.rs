//! Demo mode (snapshot builds, `MDB_DEMO=1`): the real map and usage, with every name made up. Session titles,
//! projects, branches, folders, messages, commands, tools, custom subagent types and other machines are replaced by
//! invented ones (the same session always gets the same), so screenshots show the shape of real work without saying
//! what it is.
use asterism_core::accounts::{Account, Limit, Status, Window};
use asterism_core::graph::{Graph, Node, NodeKind, UsageView};
use std::cmp::Reverse;
use std::collections::hash_map::DefaultHasher;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::hash::{Hash, Hasher};

/// Titles are a verb and a thing: 12 × 30 = 360 different ones, so sessions rarely share one.
const VERBS: &[&str] =
    &["Fix", "Add", "Speed up", "Refactor", "Document", "Test", "Review", "Redesign", "Migrate", "Profile", "Clean up", "Ship"];
const THINGS: &[&str] = &[
    "the login flow",
    "search",
    "payments",
    "the onboarding",
    "the job queue",
    "memory use",
    "end-to-end tests",
    "CSV export",
    "the build",
    "notifications",
    "the API cache",
    "feature flags",
    "the dashboard",
    "release notes",
    "rate limits",
    "image upload",
    "the help pages",
    "the auth service",
    "dependencies",
    "keyboard shortcuts",
    "database indexes",
    "reports",
    "offline mode",
    "billing",
    "the importer",
    "audit logs",
    "the router",
    "empty states",
    "the CLI",
    "error tracking",
];
/// Tools named as they are everywhere; any other (from an MCP server, say) is just "Tool".
const TOOLS: &[&str] = &["Bash", "Read", "Edit", "Write", "Grep", "Glob", "Task", "WebFetch", "WebSearch", "reply"];
/// Subagent types that everyone has, and `agent`, given when the type is not known; any other is just "custom-agent".
const AGENT_TYPES: &[&str] =
    &["agent", "general-purpose", "Explore", "Plan", "claude", "claude-code-guide", "statusline-setup", "output-style-setup", "fork"];
const AGENTS: &[&str] = &["Explore the codebase", "Run the test suite", "Review the diff", "Search the docs", "Check the logs"];
const PROJECTS: &[&str] = &["web", "api", "mobile", "infra", "docs", "design", "data", "cli", "site", "lab", "sdk", "ops"];
const MACHINES: &[&str] = &["devbox", "studio", "homelab", "build-server", "gpu-box", "staging"];
const SAYS: &[&str] =
    &["Status update", "Review done, two comments", "Tests pass", "Need a decision on the schema", "Merged", "Found the cause"];

fn hash(key: &str) -> usize {
    let mut h = DefaultHasher::new();
    key.hash(&mut h);
    h.finish() as usize
}

fn pick<'a>(list: &'a [&'a str], key: &str) -> &'a str {
    list[hash(key) % list.len()]
}

fn title(k: usize) -> String {
    let k = k % (VERBS.len() * THINGS.len());
    format!("{} {}", VERBS[k % VERBS.len()], THINGS[k / VERBS.len()])
}

fn tool(name: &str) -> String {
    if TOOLS.contains(&name) { name.into() } else { "Tool".into() }
}

fn agent_type(name: &str) -> String {
    if AGENT_TYPES.contains(&name) { name.into() } else { "custom-agent".into() }
}

pub fn on() -> bool {
    std::env::var("MDB_DEMO").is_ok()
}

/// Made-up accounts of `cswap`: one in use, one without a 5-hour limit, one signed out.
pub fn accounts() -> Vec<Account> {
    let now = crate::ui::now_ms();
    let window = |pct: f64, minutes: u64| Window { pct: Some(pct), resets_at: Some(now + minutes * 60_000) };
    let account = |number, name: &str, limits| Account {
        number,
        name: name.into(),
        active: number == 1,
        status: Status::Ok,
        limits,
        stale_since: None,
    };
    let (week, fable) = (4 * 1440, || Limit::Named("Fable".into()));
    vec![
        account(
            1,
            "work (ada@example.com)",
            vec![(Limit::FiveHours, window(62.0, 95)), (Limit::SevenDays, window(41.0, week)), (fable(), window(23.0, week))],
        ),
        account(2, "grace@example.com", vec![(Limit::SevenDays, window(77.0, 2 * 1440 + 300)), (fable(), window(8.0, 2 * 1440 + 300))]),
        Account { status: Status::SignedOut, ..account(3, "linus@example.com", Vec::new()) },
    ]
}

/// The same graph with every name made up.
pub fn graph(g: &Graph) -> Graph {
    let mut g = g.clone();
    // Projects by size, so the biggest is always "web".
    let mut sizes: HashMap<String, usize> = HashMap::new();
    for n in &g.nodes {
        *sizes.entry(n.project.clone()).or_default() += 1;
    }
    let mut order: Vec<(String, usize)> = sizes.into_iter().collect();
    order.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    let project: HashMap<String, String> = order
        .iter()
        .enumerate()
        .map(|(i, (p, _))| (p.clone(), PROJECTS.get(i).map_or(format!("project-{i}"), |s| s.to_string())))
        .collect();
    // Each other machine its own name; this computer's is empty, and stays so.
    let others: BTreeSet<String> = g.nodes.iter().filter(|n| !n.machine.is_empty()).map(|n| n.machine.clone()).collect();
    let machine: HashMap<String, String> = others
        .into_iter()
        .enumerate()
        .map(|(i, m)| (m, MACHINES.get(i).map_or_else(|| format!("machine-{i}"), |s| s.to_string())))
        .collect();
    // Sessions in a fixed order, each with its own title: stepping by a number prime to 360 visits every one.
    let mut ids: Vec<&str> =
        g.nodes.iter().filter(|n| matches!(n.kind, NodeKind::Desktop | NodeKind::Cli)).map(|n| n.id.as_str()).collect();
    ids.sort_unstable();
    let titles: HashMap<String, String> = ids.iter().enumerate().map(|(i, id)| (id.to_string(), title(i * 157 + 11))).collect();
    for n in &mut g.nodes {
        // The names that group sessions are made up too: what they give stays, as if each group were a worktree.
        n.worktree = crate::bubbles::work_of(n);
        n.title = match n.kind {
            NodeKind::Agent => pick(AGENTS, &n.id).to_string(),
            NodeKind::Remote => "Session on another machine".to_string(),
            NodeKind::Ghost => "Closed session".to_string(),
            _ => titles.get(&n.id).cloned().unwrap_or_else(|| "Fix the build".into()),
        };
        n.project = project.get(&n.project).cloned().unwrap_or_else(|| "web".into());
        n.machine = machine.get(&n.machine).cloned().unwrap_or_default();
        n.agent_type = n.agent_type.as_deref().map(agent_type);
        (n.cwd, n.branch, n.profile, n.pid) = (None, None, None, None);
        n.prs.clear();
        if let Some(m) = n.now.as_mut() {
            m.detail = match m.tool.as_str() {
                "reply" => pick(SAYS, &n.id).to_string(),
                "Bash" => "cargo test".into(),
                "Read" | "Edit" | "Write" => "src/lib.rs".into(),
                _ => "…".into(),
            };
            m.tool = tool(&m.tool);
        }
    }
    for m in &mut g.messages {
        let said = pick(SAYS, &m.id).to_string();
        (m.summary, m.text, m.note) = (said.clone(), said, String::new());
    }
    g
}

/// The same usage with every name made up: a session on the map (`g`, as [`graph`] gave it) is named as it is there,
/// any other from its id.
pub fn usage(u: &UsageView, g: &Graph) -> UsageView {
    let mut u = u.clone();
    let map: HashMap<&str, &Node> = g.nodes.iter().map(|n| (n.id.as_str(), n)).collect();
    for s in &mut u.sessions {
        (s.title, s.project) = match map.get(s.id.as_str()) {
            Some(n) => (n.title.clone(), n.project.clone()),
            None => (title(hash(&s.id)), pick(PROJECTS, &s.id).to_string()),
        };
    }
    let mut tools = BTreeMap::new();
    for (name, n) in std::mem::take(&mut u.tools) {
        *tools.entry(tool(&name)).or_insert(0) += n;
    }
    u.tools = tools.into_iter().collect();
    u.tools.sort_by_key(|t| Reverse(t.1));
    u
}

#[cfg(test)]
mod tests {
    use super::*;
    use asterism_core::graph::SessionUsage;
    use serde_json::json;

    #[test]
    fn the_usage_has_no_real_name_and_names_the_sessions_as_the_map_does() {
        let node = |id: &str, title: &str| -> Node {
            serde_json::from_value(json!({ "id": id, "kind": "cli", "title": title, "project": "secret-project",
                "created_at": 0, "last_at": 0, "archived": false, "live": false, "status": "offline", "status_at": 0,
                "turns": 0, "scheduled": false, "prs": [] }))
            .unwrap()
        };
        let session = |id: &str| SessionUsage {
            id: id.into(),
            title: format!("secret title {id}"),
            project: "secret-project".into(),
            kind: NodeKind::Cli,
            days: BTreeMap::from([("2026-01-01".to_string(), [1.0, 2.0, 3.0, 0.5])]),
            hours: BTreeMap::new(),
        };
        let g = Graph { nodes: vec![node("cli:a", "secret title cli:a"), node("cli:b", "secret title cli:b")], ..Graph::default() };
        let tools = [("secret_deploy", 6), ("Bash", 5), ("secret_query", 4), ("Read", 1)];
        let u = UsageView {
            sessions: ["cli:a", "cli:b", "cli:gone"].map(session).into(),
            tools: tools.map(|(t, n)| (t.to_string(), n)).into(),
            ..UsageView::default()
        };
        let map = graph(&g);
        let made = usage(&u, &map);
        let shown = format!("{map:?} {made:?}");
        assert!(!shown.contains("secret"), "{shown}");
        for (s, n) in made.sessions.iter().zip(&map.nodes) {
            assert_eq!((&s.title, &s.project), (&n.title, &n.project));
        }
        let gone = &made.sessions[2];
        assert!(!gone.title.is_empty() && PROJECTS.contains(&gone.project.as_str()));
        // Always the same for the same session, whatever else is on the map.
        let alone = usage(&u, &Graph::default());
        assert_eq!((&alone.sessions[2].title, &alone.sessions[2].project), (&gone.title, &gone.project));
        assert_eq!(made.tools, [("Tool".to_string(), 10), ("Bash".to_string(), 5), ("Read".to_string(), 1)]);
        assert!(made.sessions.iter().zip(&u.sessions).all(|(a, b)| (&a.id, &a.days) == (&b.id, &b.days)));
    }

    #[test]
    fn the_map_has_no_custom_subagent_type_nor_real_machine() {
        let node = |id: &str, kind: &str, agent_type: Option<&str>, machine: &str| -> Node {
            serde_json::from_value(json!({ "id": id, "kind": kind, "title": "secret title", "project": "secret-project",
                "created_at": 0, "last_at": 0, "archived": false, "live": true, "status": "idle", "status_at": 0,
                "turns": 0, "scheduled": false, "prs": [], "agent_type": agent_type, "machine": machine,
                "worktree": (kind == "desktop").then_some("tree") }))
            .unwrap()
        };
        let mut nodes = vec![
            node("agent:a", "agent", Some("secret-reviewer"), ""),
            node("agent:b", "agent", Some("Explore"), ""),
            node("agent:c", "agent", Some("agent"), ""),
            node("desktop:here", "desktop", None, ""),
            node("desktop:a1", "desktop", None, "secret-a"),
            node("desktop:a2", "desktop", None, "secret-a"),
            node("desktop:b", "desktop", None, "secret-b"),
        ];
        // More machines than there are made-up names.
        nodes.extend((0..MACHINES.len()).map(|i| node(&format!("cli:{i}"), "cli", None, &format!("secret-more-{i}"))));
        let real = Graph { nodes, ..Graph::default() };
        let made = graph(&real);

        let types: Vec<Option<&str>> = made.nodes.iter().take(4).map(|n| n.agent_type.as_deref()).collect();
        assert_eq!(types, [Some("custom-agent"), Some("Explore"), Some("agent"), None]);
        assert!(made.nodes.iter().all(|n| !n.machine.contains("secret")));
        assert!(made.nodes[3].machine.is_empty() && made.nodes[3].runs_here());
        // Two sessions share a machine, or a group on the map, exactly when they did before.
        let work = crate::bubbles::work_of;
        for (a, x) in real.nodes.iter().zip(&made.nodes) {
            for (b, y) in real.nodes.iter().zip(&made.nodes) {
                assert_eq!(a.machine == b.machine, x.machine == y.machine, "{} {}", a.id, b.id);
                assert_eq!(work(a) == work(b), work(x) == work(y), "{} {}", a.id, b.id);
            }
        }
        let names = |g: &Graph| g.nodes.iter().map(|n| n.machine.clone()).collect::<Vec<_>>();
        assert_eq!(names(&made), names(&graph(&real)));
    }
}
