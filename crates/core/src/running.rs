//! Which agent sessions run on this machine, from its processes, and what started each.
use crate::host::Proc;
use crate::text;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

/// What started a session.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StartedBy {
    Terminal,
    Desktop,
    /// `claude -p` or `--print`: one prompt answered, with no interface.
    Print,
    /// An editor's extension, a program built on the agent's SDK…
    Other,
}

/// From the `entrypoint` its registry file or its transcript names, and whether its command line asks for print mode.
#[must_use]
pub fn started_by(entrypoint: Option<&str>, prints: bool) -> StartedBy {
    match entrypoint {
        // Before the entrypoint: a run started by a desktop session's shell inherits that session's "claude-desktop".
        _ if prints => StartedBy::Print,
        Some("sdk-cli") => StartedBy::Print,
        Some("cli") | None => StartedBy::Terminal,
        Some(e) if e.contains("desktop") => StartedBy::Desktop,
        Some(_) => StartedBy::Other,
    }
}

/// How much later than its registry file says a session's process may seem to start: clocks get adjusted.
const CLOCK_SLACK_MS: u64 = 10_000;

/// The processes that are each a session of their own, and whether the registry's file for that pid is about them.
/// `listed` is that registry: pid → when its session started, in ms (0: unknown). Its files outlive their process, so
/// a pid may be gone, or another program's by now.
#[must_use]
pub fn agents<'a>(procs: &'a [Proc], listed: &HashMap<u32, u64>) -> Vec<(&'a Proc, bool)> {
    let is_listed = |p: &Proc| {
        p.cmd.to_lowercase().contains("claude")
            && listed.get(&p.pid).is_some_and(|&at| at == 0 || p.start * 1000 <= at.saturating_add(CLOCK_SLACK_MS))
    };
    // On Windows the desktop app is a `claude.exe` too: the one its own windows run under.
    let is_window = |p: &Proc| text::is_claude(&p.cmd) && p.cmd.contains(" --type=");
    let apps: HashSet<u32> = procs.iter().filter(|p| is_window(p)).map(|p| p.ppid).collect();
    let is_agent = |p: &Proc| is_listed(p) || (text::is_claude(&p.cmd) && !text::is_helper(&p.cmd) && !apps.contains(&p.pid));
    // A script named `claude` that waits for the real one. A session starts another through a shell, never directly.
    let launchers: HashSet<u32> = procs.iter().filter(|p| is_agent(p)).map(|p| p.ppid).collect();
    procs.iter().map(|p| (p, is_listed(p))).filter(|(p, listed)| *listed || (is_agent(p) && !launchers.contains(&p.pid))).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn proc(pid: u32, ppid: u32, start: u64, cmd: &str) -> Proc {
        Proc { pid, ppid, start, cmd: cmd.into(), ..Default::default() }
    }

    #[test]
    fn what_started_a_session() {
        let cases = [
            (Some("cli"), false, StartedBy::Terminal),
            (Some("claude-desktop"), false, StartedBy::Desktop),
            (Some("sdk-cli"), false, StartedBy::Print),
            (Some("claude-vscode"), false, StartedBy::Other),
            (Some("sdk-ts"), false, StartedBy::Other),
            // started by a desktop session's shell, whose entrypoint it inherits
            (Some("claude-desktop"), true, StartedBy::Print),
            // nothing but the command line says it
            (None, true, StartedBy::Print),
            (None, false, StartedBy::Terminal),
        ];
        for (entrypoint, prints, want) in cases {
            assert_eq!(started_by(entrypoint, prints), want, "{entrypoint:?} {prints}");
        }
    }

    #[test]
    fn each_session_counts_once() {
        let desktop = "/Users/me/Library/Application Support/Claude/claude-code/2.1.0/claude.app/Contents/MacOS/claude --verbose";
        let procs = [
            // the desktop app, one of its windows, and the launcher of its sessions: none is a session
            proc(100, 1, 50, "/Applications/Claude.app/Contents/MacOS/Claude"),
            proc(
                101,
                100,
                50,
                "/Applications/Claude.app/Contents/Frameworks/Claude Helper (Renderer).app/Contents/MacOS/Claude Helper (Renderer) --type=renderer",
            ),
            proc(102, 100, 60, &format!("/Applications/Claude.app/Contents/Helpers/disclaimer --pgroup -- {desktop}")),
            proc(103, 102, 60, desktop),
            // a print mode run its shell started, not in the registry, and the browser's tools that run beside it
            proc(104, 103, 70, "/bin/zsh -c source /Users/me/.claude/shell-snapshots/s.sh && eval 'claude -p hello'"),
            proc(105, 104, 70, "claude -p hello"),
            proc(106, 105, 70, "/Users/me/.local/bin/claude --claude-in-chrome-mcp"),
            // a script named `claude` that waits for the real one
            proc(200, 1, 80, "/bin/bash /opt/homebrew/bin/claude -p hi"),
            proc(201, 200, 80, "/Users/me/.local/share/claude/claude -p hi"),
            // started with a prompt: only the registry tells it from a subcommand like the next one
            proc(300, 1, 90, "claude fix the login page"),
            proc(301, 1, 90, "claude mcp serve"),
            // registry files whose pid went to another program, and to an agent the registry does not list
            proc(400, 1, 5000, "/usr/bin/vim /Users/me/.claude/notes.md"),
            proc(401, 1, 5000, "claude --verbose"),
            // the desktop app on Windows, where it is a claude.exe too, one of its windows and a session
            proc(500, 1, 95, r"C:\Users\me\AppData\Local\AnthropicClaude\claude.exe"),
            proc(501, 500, 95, r"C:\Users\me\AppData\Local\AnthropicClaude\claude.exe --type=renderer"),
            proc(502, 500, 95, r"C:\Users\me\AppData\Roaming\Claude\claude-code\2.1.0\claude.exe --verbose"),
        ];
        // 999 is gone
        let listed = HashMap::from([(103, 62_000), (300, 91_000), (400, 100_000), (401, 100_000), (999, 1_000)]);
        let found: Vec<(u32, bool)> = agents(&procs, &listed).iter().map(|(p, listed)| (p.pid, *listed)).collect();
        assert_eq!(found, [(103, true), (105, false), (201, false), (300, true), (401, false), (502, false)]);
    }
}
