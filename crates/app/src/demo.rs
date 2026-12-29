//! Demo mode (snapshot builds, `MDB_DEMO=1`): the real map, usage and machine, with every name made up. Session
//! titles, projects, branches, folders, messages, commands, containers, tools, custom subagent types and other machines
//! are replaced by invented ones (the same session always gets the same), so screenshots show the shape of real work
//! without saying what it is.
use asterism_core::accounts::{Account, Limit, Status, Window};
use asterism_core::attribute::{GroupView, Owner, OwnerKind, Report, SessionView};
use asterism_core::graph::{Graph, Node, NodeKind, UsageView};
use asterism_core::text;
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
/// Commands, each with what the agent says it is for.
const COMMANDS: &[(&str, &str)] = &[
    ("npm run dev", "Start the dev server"),
    ("node server.js", "Serve the pages locally"),
    ("python3 worker.py", "Run the queue worker"),
    ("git fetch origin", "Get the latest changes"),
    ("tail -f app.log", "Follow the logs"),
    ("./scripts/seed.sh", "Fill the test database"),
    ("psql -f report.sql", "Run the report query"),
    ("curl localhost:3000/health", "Check that the server answers"),
];
/// The same for those that are a build or a test run.
const BUILDS: &[(&str, &str)] = &[
    ("cargo build --release", "Build the release"),
    ("cargo test", "Run the tests"),
    ("cargo clippy", "Run the linter"),
    ("vite build", "Build the site"),
    ("pytest -q", "Run the Python tests"),
    ("make all", "Build everything"),
];
/// Programs, containers and Compose projects are an adjective, a noun and a number up to 999 (`swift-relay-42`): 400,000
/// different ones, as the tab finds a program's last figures by its name.
const ADJECTIVES: &[&str] = &[
    "amber", "brave", "bright", "calm", "clever", "cosmic", "eager", "gentle", "golden", "happy", "lucky", "mellow", "nimble", "proud",
    "quiet", "rapid", "silver", "sunny", "swift", "tidy",
];
const NOUNS: &[&str] = &[
    "beacon",
    "bridge",
    "broker",
    "cache",
    "gateway",
    "harbor",
    "indexer",
    "lantern",
    "mailer",
    "mirror",
    "planner",
    "proxy",
    "queue",
    "relay",
    "runner",
    "scheduler",
    "server",
    "store",
    "watcher",
    "worker",
];
const IMAGES: &[&str] = &["postgres:17", "redis:8", "nginx:1.29", "node:24", "python:3.14", "rabbitmq:4"];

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

/// What a session or subagent does with this tool, by its real name.
fn detail(tool: &str, id: &str) -> String {
    match tool {
        "reply" => pick(SAYS, id),
        "Bash" => "cargo test",
        "Read" | "Edit" | "Write" => "src/lib.rs",
        _ => "…",
    }
    .into()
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
        // What groups sessions on the map is made up too, each apart from the other: they group as the real ones do.
        let made = |name: &str| format!("{:x}", hash(name));
        (n.issue, n.worktree) = (crate::bubbles::issue_of(n).map(made), n.worktree.as_deref().map(made));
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
            m.detail = detail(&m.tool, &n.id);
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

/// The name of a program, a container or a Compose project.
fn thing(name: &str) -> String {
    let k = hash(name);
    let (adjective, k) = (ADJECTIVES[k % ADJECTIVES.len()], k / ADJECTIVES.len());
    let (noun, k) = (NOUNS[k % NOUNS.len()], k / NOUNS.len());
    format!("{adjective}-{noun}-{}", k % 1000)
}

/// A command without the mark of a Bash call ("$ "), on one line: the tab shows two that are equal so as one.
fn typed(cmd: &str) -> String {
    cmd.strip_prefix("$ ").unwrap_or(cmd).split_whitespace().collect::<Vec<_>>().join(" ")
}

/// A command and what it is for. A Bash call ("$ …") and the process that repeats it get the same one, and a build
/// stays a build. One that runs under another command, `root`, never gets that one's unless it repeats it: the tab
/// would leave it out.
fn command(cmd: &str, root: Option<&str>) -> (String, &'static str) {
    let real = typed(cmd);
    let list = if text::is_heavy(&real) { BUILDS } else { COMMANDS };
    let mut i = hash(&real) % list.len();
    if root.is_some_and(|root| typed(root) != real && typed(&command(root, None).0) == list[i].0) {
        i = (i + 1) % list.len();
    }
    let (made, what) = list[i];
    (format!("{}{made}", if cmd.starts_with("$ ") { "$ " } else { "" }), what)
}

fn group(g: &mut GroupView) {
    g.name = thing(&g.name);
    g.dir = g.dir.as_ref().map(|d| format!("~/code/{}", pick(PROJECTS, d)));
    for c in &mut g.containers {
        (c.name, c.image, c.cmd) = (thing(&c.name), pick(IMAGES, &c.image).to_string(), command(&c.cmd, None).0);
    }
}

/// Whether an app is where installed ones are: one that runs from elsewhere may be the work itself.
fn installed(o: &Owner) -> bool {
    let bundle = o.bundle.as_deref().unwrap_or_default();
    bundle.contains("/Applications/") || bundle.starts_with("/System/") || bundle.starts_with("/Library/")
}

/// The same report with every name made up: a session on the map (`real`, before [`graph`]) is named as it is there,
/// any other from its id, as in [`usage`]. The names of Docker, of the system and of installed apps stay.
pub fn report(mut r: Report, real: &Graph) -> Report {
    let made = graph(real);
    let map: HashMap<&str, &Node> = made.nodes.iter().map(|n| (n.id.as_str(), n)).collect();
    // The map can know which session a process is when the report does not.
    let by_pid: HashMap<u32, &str> = real.nodes.iter().filter(|n| n.runs_here()).filter_map(|n| Some((n.pid?, n.id.as_str()))).collect();
    let named = |s: &SessionView| {
        let id = if s.id.starts_with("pid:") { s.id.clone() } else { format!("cli:{}", s.id) };
        // Its own id first: a print mode run inherits the desktop id of the session that started it.
        let ids = [Some(id.as_str()), s.host_id.as_deref(), by_pid.get(&s.pid).copied()];
        match ids.into_iter().flatten().find_map(|id| map.get(id)) {
            Some(n) => (n.title.clone(), n.project.clone()),
            None => (title(hash(&id)), pick(PROJECTS, &id).to_string()),
        }
    };
    for s in &mut r.sessions {
        (s.title, s.project) = named(s);
        if let Some(a) = s.activity.as_mut() {
            a.detail = detail(&a.tool, &s.id);
            a.tool = tool(&a.tool);
        }
        // As the tab cuts the list: each process the agent started, and each detached one, holds what comes under it.
        let (mut root, mut detached) = (String::new(), false);
        for p in &mut s.procs {
            if p.depth == 0 {
                detached = p.detached;
            }
            let opens = p.depth == 0 || (p.depth == 1 && !detached);
            if opens {
                root = p.cmd.clone();
            }
            let (cmd, what) = command(&p.cmd, (!opens).then_some(root.as_str()));
            p.what = p.what.as_ref().map(|_| what.to_string());
            // The agent itself opens the list.
            p.cmd = if p.depth == 0 && !p.detached { "claude".into() } else { cmd };
        }
        for b in &mut s.builds {
            // A build that is one of these processes is named as it is there.
            let row = s.procs.iter().find(|p| b.container.is_none() && Some(p.pid) == b.pid);
            b.cmd = row.map_or_else(|| command(&b.cmd, None).0, |p| p.cmd.clone());
            b.container = b.container.as_deref().map(thing);
        }
        s.groups.iter_mut().for_each(group);
    }
    r.unattached.iter_mut().for_each(group);
    let titles: HashMap<&str, &str> = r.sessions.iter().map(|s| (s.id.as_str(), s.title.as_str())).collect();
    for o in &mut r.owners {
        match o.kind {
            OwnerKind::Session => {
                let id = o.session.as_deref().unwrap_or_default();
                o.name = titles.get(id).map_or_else(|| title(hash(id)), |t| t.to_string());
            }
            OwnerKind::App if !installed(o) => (o.name, o.bundle) = (thing(&o.name), None),
            OwnerKind::Other => o.name = thing(&o.name),
            OwnerKind::Docker | OwnerKind::App | OwnerKind::System => {}
        }
    }
    r
}

#[cfg(test)]
mod tests {
    use super::*;
    use asterism_core::attribute::{ActivityView, Build, ContainerView, ProcRow};
    use asterism_core::graph::SessionUsage;
    use asterism_core::host::Host;
    use serde_json::{Value, json};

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

    fn secret_group(name: &str) -> GroupView {
        GroupView {
            kind: "Compose".into(),
            name: name.into(),
            why: Some("folder"),
            dir: Some("~/secret/dir".into()),
            shared: 2,
            client: Some(12),
            cpu: 7.0,
            mem: 70,
            containers: vec![ContainerView {
                id: "c0ffee".into(),
                name: "secret-db".into(),
                image: "secret/image:1".into(),
                cmd: "cargo build -p secret".into(),
                cpu: 7.0,
                mem: 70,
                cpus: 1.5,
                mem_limit: 700,
                unlimited: false,
                age: 9,
                heavy: true,
            }],
        }
    }

    fn secret_session(id: &str, host_id: Option<&str>, pid: u32) -> SessionView {
        let row = |pid, depth, cmd: &str| ProcRow {
            pid,
            depth,
            cpu: 1.0,
            mem: 10,
            tree_cpu: 2.0,
            tree_mem: 20,
            age: 30,
            heavy: depth == 2,
            detached: false,
            cmd: cmd.into(),
            what: Some("secret purpose".into()),
        };
        let build = |container: Option<&str>, cmd: &str| Build {
            pid: Some(12),
            container: container.map(Into::into),
            cmd: cmd.into(),
            cpu: 3.0,
            mem: 30,
            age: 5,
        };
        SessionView {
            id: id.into(),
            host_id: host_id.map(Into::into),
            title: format!("secret title {id}"),
            project: "secret-project".into(),
            kind: "cli".into(),
            status: Some("busy".into()),
            pid,
            cpu: 4.0,
            mem: 40,
            docker_cpu: 7.0,
            docker_mem: 70,
            activity: Some(ActivityView {
                tool: "secret_deploy".into(),
                detail: "secret detail".into(),
                since: 6,
                pid: Some(11),
                cpu: Some(2.0),
                mem: Some(20),
            }),
            builds: vec![build(None, "cargo test -p secret"), build(Some("secret-db"), "cargo build -p secret")],
            procs: vec![
                row(pid, 0, "claude --add-dir secret"),
                row(11, 1, "$ cargo test  -p secret"),
                row(12, 2, "cargo test -p secret"),
                row(13, 1, "node secret.js"),
            ],
            more: 3,
            groups: vec![secret_group("secret-stack")],
        }
    }

    fn secret_report() -> Report {
        let owner = |kind, name: &str, session: Option<&str>, bundle: Option<&str>| Owner {
            kind,
            name: name.into(),
            session: session.map(Into::into),
            cpu: 11.0,
            mem: 110,
            procs: 4,
            bundle: bundle.map(Into::into),
        };
        let sessions = vec![
            secret_session("a", None, 1),
            secret_session("b", Some("local_b"), 2),
            // A print mode run started by "b": the desktop id it inherits is not its own.
            secret_session("print", Some("local_b"), 3),
            secret_session("pid:4", None, 4),
            secret_session("gone", None, 5),
        ];
        let mut owners: Vec<Owner> = sessions.iter().map(|s| owner(OwnerKind::Session, &s.title, Some(s.id.as_str()), None)).collect();
        owners.extend([
            owner(OwnerKind::Other, "secret-daemon", None, None),
            owner(OwnerKind::App, "Secret", None, Some("/Users/me/secret/build/Secret.app")),
            owner(OwnerKind::App, "Safari", None, Some("/Applications/Safari.app")),
            owner(OwnerKind::System, "System", None, None),
            owner(OwnerKind::Docker, "OrbStack VM", None, None),
        ]);
        Report { at: 1, host: Host::default(), docker: None, owners, sessions, unattached: vec![secret_group("secret-db")] }
    }

    /// The report without the texts that are made up: its figures, its ids and how things nest.
    fn figures(r: &Report) -> Value {
        fn strip(v: &mut Value) {
            match v {
                Value::Object(m) => {
                    m.retain(|k, _| {
                        !["title", "project", "tool", "detail", "name", "bundle", "cmd", "container", "what", "dir", "image"]
                            .contains(&k.as_str())
                    });
                    m.values_mut().for_each(strip);
                }
                Value::Array(a) => a.iter_mut().for_each(strip),
                _ => {}
            }
        }
        let mut v = serde_json::to_value(r).unwrap();
        strip(&mut v);
        v
    }

    #[test]
    fn the_machine_has_no_real_name_and_names_the_sessions_as_the_map_does() {
        let node = |id: &str, kind: &str, pid: u32| -> Node {
            serde_json::from_value(json!({ "id": id, "kind": kind, "title": format!("secret {id}"),
                "project": format!("secret-{id}"), "created_at": 0, "last_at": 0, "archived": false, "live": true,
                "status": "busy", "status_at": 0, "turns": 0, "scheduled": false, "prs": [], "pid": pid }))
            .unwrap()
        };
        let real = Graph {
            nodes: vec![node("cli:a", "cli", 1), node("local_b", "desktop", 2), node("cli:print", "cli", 3), node("cli:found", "cli", 4)],
            ..Graph::default()
        };
        let map = graph(&real);
        let (before, made) = (secret_report(), report(secret_report(), &real));
        let shown = format!("{made:?}");
        assert!(!shown.to_lowercase().contains("secret"), "{shown}");
        assert_eq!(figures(&made), figures(&before));

        // On the map, by its own id, the desktop app's or its process: the same names in both places.
        for (s, n) in made.sessions.iter().zip(&map.nodes) {
            assert_eq!((&s.title, &s.project), (&n.title, &n.project), "{}", s.id);
        }
        let gone = &made.sessions[4];
        assert_eq!((&gone.title, gone.project.as_str()), (&title(hash("cli:gone")), pick(PROJECTS, "cli:gone")));
        // The same name in the owners' list.
        for (o, s) in made.owners.iter().zip(&made.sessions) {
            assert_eq!((&o.name, o.session.as_ref()), (&s.title, Some(&s.id)));
        }
        let kept: Vec<&str> = made.owners[7..].iter().map(|o| o.name.as_str()).collect();
        assert_eq!(kept, ["Safari", "System", "OrbStack VM"]);
        assert_eq!((made.owners[6].bundle.as_deref(), made.owners[7].bundle.as_deref()), (None, Some("/Applications/Safari.app")));

        let s = &made.sessions[0];
        assert_eq!(s.activity.as_ref().unwrap().tool, "Tool");
        // What the tab tells from equal names still holds: a call and the process that repeats it, a build and its
        // process or container, a container alone in its group.
        assert_eq!(s.procs[0].cmd, "claude");
        assert_eq!(s.procs[1].cmd, format!("$ {}", s.procs[2].cmd));
        assert_eq!(s.builds[0].cmd, s.procs[2].cmd);
        assert_eq!(s.builds[1].container.as_ref(), Some(&s.groups[0].containers[0].name));
        assert_eq!(made.unattached[0].name, made.unattached[0].containers[0].name);
        assert!(BUILDS.iter().all(|(cmd, _)| text::is_heavy(cmd)) && !COMMANDS.iter().any(|(cmd, _)| text::is_heavy(cmd)));
        // Always the same.
        assert_eq!(format!("{:?}", report(secret_report(), &real)), shown);
    }

    #[test]
    fn what_a_command_started_never_looks_like_the_command_itself() {
        let mut r = secret_report();
        r.sessions.truncate(1);
        let s = &mut r.sessions[0];
        let child = |pid: u32, depth, cmd: String| ProcRow {
            pid,
            depth,
            cpu: 1.0,
            mem: 1,
            tree_cpu: 1.0,
            tree_mem: 1,
            age: 1,
            heavy: true,
            detached: false,
            cmd,
            what: None,
        };
        // Under a Bash call, then under a detached process, whose own children open no block.
        let calls = [("$ cargo test -p secret", 1, 100), ("node secret.js", 0, 200)];
        for (cmd, depth, pid) in calls {
            s.procs.push(ProcRow { detached: depth == 0, ..child(pid, depth, cmd.into()) });
            let program = if depth == 1 { "rustc" } else { "node" };
            s.procs.extend((1..=60).map(|i| child(pid + i, depth + 1, format!("{program} secret-{i}"))));
            let clashes = (1..=60).any(|i| typed(&command(cmd, None).0) == command(&format!("{program} secret-{i}"), None).0);
            assert!(clashes, "nothing to tell apart under {cmd}");
        }
        s.builds.push(Build { pid: Some(101), container: None, cmd: "rustc secret-1".into(), cpu: 1.0, mem: 1, age: 1 });

        let made = report(r, &Graph::default());
        let s = &made.sessions[0];
        for (cmd, _, pid) in calls {
            let of = |pid: u32| s.procs.iter().find(|p| p.pid == pid).unwrap().cmd.as_str();
            let root = typed(of(pid));
            for i in 1..=60 {
                assert_ne!(of(pid + i), root, "{i} under {cmd}");
            }
        }
        let build = s.builds.iter().find(|b| b.pid == Some(101)).unwrap();
        assert!(s.procs.iter().any(|p| p.pid == 101 && p.cmd == build.cmd) && text::is_heavy(&build.cmd));
    }

    #[test]
    fn programs_have_names_of_their_own() {
        let names: BTreeSet<String> = (0..200).map(|i| thing(&format!("program-{i}"))).collect();
        assert_eq!(names.len(), 200);
        assert_eq!(thing("program-1"), thing("program-1"));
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

    #[test]
    fn sessions_share_a_bubble_exactly_when_they_do_on_the_real_map() {
        use crate::state::{Filters, visible};
        let node = |id: &str, title: &str, worktree: Option<&str>, machine: &str, last_at: u64| -> Node {
            serde_json::from_value(json!({ "id": id, "kind": "cli", "title": title, "project": "secret-shop",
                "created_at": 1, "last_at": last_at, "archived": false, "live": false, "status": "offline", "status_at": 0,
                "turns": 0, "scheduled": false, "prs": [], "worktree": worktree, "machine": machine }))
            .unwrap()
        };
        let hour = 3_600_000;
        let (old, new) = (hour, 10 * hour);
        let real = Graph {
            nodes: vec![
                // One issue on two machines, and a session without it in its name in the worktree of one that has it.
                node("here", "secret #12 Builder · Cart", Some("/secret/issue-12"), "", old),
                node("there", "secret #12 Reviewer · Cart", Some("/secret/review"), "secret-box", new),
                node("hand", "look at the secret cart", Some("/secret/issue-12"), "", new),
                // One folder path on two machines, with two sessions on one of them.
                node("fix1", "secret fix", Some("/secret/fix"), "", new),
                node("fix2", "secret docs", Some("/secret/fix"), "", new),
                node("fix3", "secret tests", Some("/secret/fix"), "secret-box", new),
                node("alone", "a secret question", None, "", new),
            ],
            ..Graph::default()
        };
        let made = graph(&real);
        let shown = format!("{made:?}");
        assert!(!shown.contains("secret") && !shown.contains("#12"), "{shown}");

        let groups = |g: &Graph, range_h: Option<f64>, grouped: bool| -> BTreeSet<Vec<String>> {
            let v = visible(g, &Filters { range_h, ..Filters::default() }, new);
            let b = crate::bubbles::Bubbles::new(g, &v, grouped, &Default::default());
            b.nodes.iter().zip(b.holds).map(|(n, holds)| if holds.is_empty() { vec![n.id.clone()] } else { holds }).collect()
        };
        let sets =
            |sets: &[&[&str]]| -> BTreeSet<Vec<String>> { sets.iter().map(|s| s.iter().map(|id| id.to_string()).collect()).collect() };
        let all = sets(&[&["here", "hand", "there"], &["fix1", "fix2"], &["fix3"], &["alone"]]);
        // Without the old session that names the issue, nothing tells that "hand" is about it.
        let recent = sets(&[&["hand"], &["there"], &["fix1", "fix2"], &["fix3"], &["alone"]]);
        for (range_h, expected) in [(None, all), (Some(2.0), recent)] {
            assert_eq!(groups(&real, range_h, true), expected);
            assert_eq!(groups(&made, range_h, true), expected);
            assert_eq!(groups(&made, range_h, false), groups(&real, range_h, false));
        }
    }
}
