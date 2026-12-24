//! What an agent session is doing: its turns, the subagents it delegated to,
//! the tool it is running and anything it needs from you. The daemon builds
//! this from launch-scoped hook events (see `hive-daemon/src/activity.rs`);
//! the TUI only renders it.
//!
//! Everything here is safe to show: short labels derived from allowlisted
//! fields, with control sequences stripped and lengths bounded. No reasoning,
//! command output, environment values or transcripts.

use serde::{Deserialize, Serialize};

/// Recent-activity lines kept per session.
pub const HISTORY_MAX: usize = 100;
/// Turns kept per session (older ones are dropped with their children).
pub const TURNS_MAX: usize = 20;
/// Child records kept per session.
pub const NODES_MAX: usize = 80;
/// Tool labels remembered per task.
pub const RECENT_TOOLS_MAX: usize = 6;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SessionActivity {
    pub session: String,
    /// `claude` or `codex`.
    pub provider: String,
    /// Whether this launch reports subagent lifecycle at all.
    pub support: Support,
    /// Oldest first; the last one is the current turn.
    pub turns: Vec<Turn>,
    /// Subagents across the retained turns, in the order they were seen.
    pub nodes: Vec<TaskNode>,
    /// An explicit approval or input request, until it is answered.
    pub attention: Option<Attention>,
    /// Oldest first, at most `HISTORY_MAX`. Upserts carry only new entries.
    pub history: Vec<ActivityEntry>,
    pub last_event_at: Option<i64>,
    /// The most recent failure, kept after the parent moves on.
    pub last_failure: Option<ActivityEntry>,
    /// Loaded from disk after a daemon restart; running work is unconfirmed.
    pub restored: bool,
    /// The main agent's provider thread (Codex), once observed. A turn
    /// completion from any other thread is a subagent's.
    #[serde(default)]
    pub thread: Option<String>,
    /// Inbox items up to this time were dismissed by the user.
    #[serde(default)]
    pub acked_at: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub enum Support {
    /// No hook event has arrived from this launch yet.
    #[default]
    Pending,
    /// Hooks are reporting; "no subagents" really means none were observed.
    Live,
    /// This launch can't report subagents (reason shown as-is).
    Unavailable(String),
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Outcome {
    #[default]
    Running,
    Complete,
    Failed,
    Cancelled,
    /// Visibility was lost (agent exited, daemon restarted) before an outcome.
    Unconfirmed,
}

impl Outcome {
    pub fn is_terminal(self) -> bool {
        !matches!(self, Outcome::Running)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Verb {
    Reading,
    Searching,
    Editing,
    Running,
    Verifying,
    Delegating,
    Waiting,
    Planning,
    Using,
}

impl Verb {
    pub fn word(self) -> &'static str {
        match self {
            Verb::Reading => "Reading",
            Verb::Searching => "Searching",
            Verb::Editing => "Editing",
            Verb::Running => "Running",
            Verb::Verifying => "Verifying",
            Verb::Delegating => "Delegating",
            Verb::Waiting => "Waiting",
            Verb::Planning => "Planning",
            Verb::Using => "Using",
        }
    }
}

/// A tool call that has started and not yet finished.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolNow {
    pub use_id: Option<String>,
    pub verb: Verb,
    /// Full short label, e.g. "Reading app.rs".
    pub label: String,
    pub started_at: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Turn {
    /// Provider turn / prompt id when known, else a local counter.
    pub id: String,
    pub seq: u32,
    /// First line of the prompt that started it.
    pub prompt: Option<String>,
    pub started_at: Option<i64>,
    pub ended_at: Option<i64>,
    pub outcome: Outcome,
    /// The parent's tool calls in flight (parallel calls are possible).
    pub tools: Vec<ToolNow>,
    pub recent: Vec<String>,
    /// Last public progress line (e.g. the in-progress plan item).
    pub update: Option<String>,
    /// The parent's final message for the turn, shortened.
    pub result: Option<String>,
    /// Started from terminal input (Enter), not a provider event.
    #[serde(default)]
    pub estimated: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TaskNode {
    /// Stable key: `call:<tool_use_id>` when seen as a spawn call first,
    /// else the provider's agent id.
    pub key: String,
    pub agent_id: Option<String>,
    /// The spawn tool call, when observed.
    pub call_id: Option<String>,
    /// Turn id it was spawned in.
    pub turn: String,
    /// Parent task's key; `None` = the session's main agent.
    pub parent: Option<String>,
    pub label: Option<String>,
    /// Agent type / role (e.g. "Explore").
    pub role: Option<String>,
    /// The assignment it was given, shortened.
    pub assignment: Option<String>,
    pub started_at: Option<i64>,
    pub ended_at: Option<i64>,
    pub last_event_at: i64,
    pub outcome: Outcome,
    pub tool: Option<ToolNow>,
    pub recent: Vec<String>,
    pub update: Option<String>,
    pub result: Option<String>,
    /// A failed / cancelled sibling this attempt replaces.
    pub retry_of: Option<String>,
    /// The spawn call returned while the task keeps running.
    pub background: bool,
    /// Codex's agent path ("/root/api_check"): names it exactly before its id is known.
    #[serde(default)]
    pub path: Option<String>,
    /// Codex's nickname for the agent, when it gave one.
    #[serde(default)]
    pub nickname: Option<String>,
    /// The main agent's turn it was last active in, when that isn't the
    /// one that spawned it (it was resumed or followed up later).
    #[serde(default)]
    pub active_turn: Option<String>,
    /// The child's own current turn id (Codex), to tell a resumed run from
    /// late events of the one that finished.
    #[serde(default)]
    pub run: Option<String>,
    /// The last run that finished: its late events are ignored.
    #[serde(default)]
    pub done_run: Option<String>,
    /// Times it was resumed after finishing.
    #[serde(default)]
    pub resumed: u32,
}

impl TaskNode {
    pub fn title(&self) -> String {
        self.label
            .clone()
            .or_else(|| self.role.as_ref().map(|r| format!("{r} agent")))
            .unwrap_or_else(|| "subagent".into())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AttentionKind {
    Permission,
    Input,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Attention {
    pub kind: AttentionKind,
    pub label: String,
    /// Task key that asked; `None` = the main agent.
    pub owner: Option<String>,
    pub at: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum EntryKind {
    Info,
    Started,
    Done,
    Failed,
    Attention,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ActivityEntry {
    pub at: i64,
    pub kind: EntryKind,
    pub text: String,
    /// Task key, if the entry is about a subagent.
    pub node: Option<String>,
}

/// Counts of a parent's direct children in one turn. Superseded attempts
/// (a retry replaced them) are left out, so retries don't inflate totals.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Counts {
    pub complete: usize,
    pub failed: usize,
    pub cancelled: usize,
    pub running: usize,
    pub unconfirmed: usize,
}

impl Counts {
    pub fn total(&self) -> usize {
        self.complete + self.failed + self.cancelled + self.running + self.unconfirmed
    }
}

impl SessionActivity {
    pub fn new(session: &str, provider: &str) -> Self {
        Self {
            session: session.into(),
            provider: provider.into(),
            ..Default::default()
        }
    }

    pub fn current_turn(&self) -> Option<&Turn> {
        self.turns.last()
    }

    pub fn turn(&self, id: &str) -> Option<&Turn> {
        self.turns.iter().find(|t| t.id == id)
    }

    pub fn node(&self, key: &str) -> Option<&TaskNode> {
        self.nodes.iter().find(|n| n.key == key)
    }

    fn superseded(&self, key: &str) -> bool {
        self.nodes
            .iter()
            .any(|n| n.retry_of.as_deref() == Some(key))
    }

    /// Children of `parent` (None = main agent) in `turn`, retries folded.
    /// For the current turn that includes every subagent still running,
    /// whichever turn spawned it, any that finished during this turn, and
    /// any resumed in it.
    pub fn children(&self, turn: &str, parent: Option<&str>) -> Vec<&TaskNode> {
        let cur = self.current_turn().filter(|t| t.id == turn);
        let since = cur.and_then(|t| t.started_at);
        self.nodes
            .iter()
            .filter(|n| n.parent.as_deref() == parent)
            .filter(|n| {
                n.turn == turn
                    || n.active_turn.as_deref() == Some(turn)
                    || (cur.is_some()
                        && parent.is_none()
                        && (n.outcome == Outcome::Running
                            || n.ended_at.zip(since).is_some_and(|(e, s)| e >= s)))
            })
            .filter(|n| !self.superseded(&n.key))
            .collect()
    }

    /// Children of a task in any turn (a child's own children may outlive
    /// the turn their grandparent was spawned in).
    pub fn subtasks(&self, parent: &str) -> Vec<&TaskNode> {
        self.nodes
            .iter()
            .filter(|n| n.parent.as_deref() == Some(parent))
            .filter(|n| !self.superseded(&n.key))
            .collect()
    }

    pub fn counts(&self, turn: &str, parent: Option<&str>) -> Counts {
        let mut c = Counts::default();
        for n in self.children(turn, parent) {
            match n.outcome {
                Outcome::Complete => c.complete += 1,
                Outcome::Failed => c.failed += 1,
                Outcome::Cancelled => c.cancelled += 1,
                Outcome::Running => c.running += 1,
                Outcome::Unconfirmed => c.unconfirmed += 1,
            }
        }
        c
    }

    /// Top-level tasks from earlier turns that are still running (they
    /// also show, and count, in the current turn).
    pub fn earlier_running(&self) -> usize {
        let cur = self.current_turn().map(|t| t.id.as_str());
        self.nodes
            .iter()
            .filter(|n| Some(n.turn.as_str()) != cur && n.parent.is_none())
            .filter(|n| n.active_turn.as_deref() != cur)
            .filter(|n| n.outcome == Outcome::Running && !self.superseded(&n.key))
            .count()
    }
}

/// Strip escape sequences and control characters, collapse whitespace and
/// cap the result at `max` characters (with `…`).
pub fn clean(s: &str, max: usize) -> String {
    let mut out = String::with_capacity(s.len().min(max * 4));
    let mut chars = s.chars().peekable();
    let mut space = false;
    let mut n = 0;
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            // CSI / OSC / two-byte escapes.
            match chars.peek() {
                Some('[') => {
                    chars.next();
                    while let Some(&d) = chars.peek() {
                        chars.next();
                        if ('@'..='~').contains(&d) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    while let Some(d) = chars.next() {
                        if d == '\x07' {
                            break;
                        }
                        if d == '\x1b' {
                            chars.next();
                            break;
                        }
                    }
                }
                Some(_) => {
                    chars.next();
                }
                None => {}
            }
            continue;
        }
        if c.is_whitespace() || c.is_control() {
            space = !out.is_empty();
            continue;
        }
        if space {
            if n + 1 >= max {
                out.push('…');
                return out;
            }
            out.push(' ');
            n += 1;
            space = false;
        }
        if n + 1 >= max && chars.peek().is_some() {
            out.push('…');
            return out;
        }
        out.push(c);
        n += 1;
    }
    out
}

/// First non-empty line, cleaned.
pub fn first_line(s: &str, max: usize) -> String {
    let line = s
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("");
    clean(line, max)
}

// ------------------------------------------------------------------ inbox

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum InboxKind {
    /// An approval or input request: answered in the agent's terminal.
    NeedsYou,
    /// A subagent or turn failed (retried attempts and recovered commands
    /// don't count).
    Failed,
    /// The turn finished and you haven't looked yet.
    Done,
}

/// One thing worth your attention, at most one per session and kind.
#[derive(Debug, Clone, PartialEq)]
pub struct InboxItem {
    pub session: String,
    pub kind: InboxKind,
    pub text: String,
    pub at: i64,
    /// The subagent it's about, when it's one.
    pub node: Option<String>,
}

/// A session's inbox items: decisions, failures since the last dismissal
/// and an unread completion. Routine tool activity never appears.
pub fn inbox(info: &crate::protocol::SessionInfo, a: Option<&SessionActivity>) -> Vec<InboxItem> {
    use crate::protocol::Status;
    let mut out = vec![];
    let item = |kind, text: String, at, node| InboxItem {
        session: info.id.clone(),
        kind,
        text,
        at,
        node,
    };
    let last = a.and_then(|a| a.last_event_at).unwrap_or(info.created_at);
    match info.status {
        Status::Waiting => {
            let att = a.and_then(|a| a.attention.as_ref());
            let text = match att {
                Some(at) => {
                    // The ask first: it's what a narrow panel must show.
                    let who = at
                        .owner
                        .as_deref()
                        .and_then(|k| a.and_then(|a| a.node(k)))
                        .map(|n| format!(" · {}", n.title()))
                        .unwrap_or_default();
                    format!("{}{who}", at.label)
                }
                None => "Waiting for you".into(),
            };
            out.push(item(
                InboxKind::NeedsYou,
                text,
                att.map(|x| x.at).unwrap_or(last),
                att.and_then(|x| x.owner.clone()),
            ));
        }
        Status::Done => {
            let t = a.and_then(|a| a.current_turn());
            let text = match t.and_then(|t| t.result.as_deref()) {
                Some(r) => format!("Finished: {}", first_line(r, 80)),
                None => "Turn complete".into(),
            };
            out.push(item(
                InboxKind::Done,
                text,
                t.and_then(|t| t.ended_at).unwrap_or(last),
                None,
            ));
        }
        _ => {}
    }
    if let Some(a) = a {
        let mut failed: Vec<(Option<&str>, i64)> = a
            .nodes
            .iter()
            .filter(|n| n.outcome == Outcome::Failed && !a.superseded(&n.key))
            .map(|n| (n, n.ended_at.unwrap_or(n.last_event_at)))
            .filter(|(_, at)| *at > a.acked_at)
            .map(|(n, at)| (Some(n.key.as_str()), at))
            .collect();
        failed.extend(
            a.turns
                .iter()
                .filter(|t| t.outcome == Outcome::Failed)
                .filter_map(|t| t.ended_at)
                .filter(|at| *at > a.acked_at)
                .map(|at| (None, at)),
        );
        failed.sort_by_key(|f| f.1);
        if let Some(&(key, at)) = failed.last() {
            let title = match key.and_then(|k| a.node(k)) {
                Some(n) => n.title(),
                None => "The turn".into(),
            };
            let text = if failed.len() == 1 {
                format!("{title} failed")
            } else {
                format!("{} failures, latest: {title}", failed.len())
            };
            out.push(item(InboxKind::Failed, text, at, key.map(String::from)));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_strips_and_bounds() {
        assert_eq!(clean("a\x1b[31mred\x1b[0m  b\n\tc", 50), "ared b c");
        assert_eq!(clean("\x1b]0;title\x07ok", 50), "ok");
        assert_eq!(clean("abcdef", 4), "abc…");
        assert_eq!(clean("abcd", 4), "abcd");
        assert_eq!(clean("  \u{7}x ", 9), "x");
        assert_eq!(clean("日本語のテキスト", 4), "日本語…");
        assert_eq!(first_line("\n\n  hello\nworld", 20), "hello");
    }

    fn info(status: crate::protocol::Status) -> crate::protocol::SessionInfo {
        crate::protocol::SessionInfo {
            id: "s".into(),
            project: "p".into(),
            worktree: "/w".into(),
            kind: crate::protocol::SessionKind::Codex,
            title: "t".into(),
            cwd: "/w".into(),
            status,
            alive: true,
            exit_code: None,
            ports: vec![],
            agent_session: None,
            created_at: 1,
            last_prompt: None,
        }
    }

    fn failed(key: &str, at: i64) -> TaskNode {
        TaskNode {
            key: key.into(),
            turn: "T".into(),
            label: Some(format!("task {key}")),
            outcome: Outcome::Failed,
            ended_at: Some(at),
            ..Default::default()
        }
    }

    #[test]
    fn inbox_items() {
        use crate::protocol::Status;
        let mut a = SessionActivity::new("s", "codex");
        a.turns.push(Turn {
            id: "T".into(),
            outcome: Outcome::Complete,
            ended_at: Some(50),
            result: Some("All done\nmore".into()),
            ..Default::default()
        });
        // Working, nothing failed: nothing needs you.
        assert!(inbox(&info(Status::Working), Some(&a)).is_empty());
        // A recovered command is only a log line, never an item.
        a.last_failure = Some(ActivityEntry {
            at: 9,
            kind: EntryKind::Failed,
            text: "Running npm test failed".into(),
            node: None,
        });
        assert!(inbox(&info(Status::Working), Some(&a)).is_empty());

        // Two failures (one retried, so it doesn't count) → one item.
        a.nodes.push(failed("k1", 10));
        a.nodes.push(failed("k2", 20));
        a.nodes.push(failed("k3", 30));
        a.nodes.push(TaskNode {
            key: "k4".into(),
            turn: "T".into(),
            retry_of: Some("k3".into()),
            outcome: Outcome::Complete,
            ..Default::default()
        });
        let items = inbox(&info(Status::Done), Some(&a));
        let kinds: Vec<InboxKind> = items.iter().map(|i| i.kind).collect();
        assert_eq!(kinds, vec![InboxKind::Done, InboxKind::Failed]);
        assert_eq!(items[0].text, "Finished: All done");
        assert_eq!(items[0].at, 50);
        assert_eq!(items[1].text, "2 failures, latest: task k2");
        assert_eq!((items[1].at, items[1].node.as_deref()), (20, Some("k2")));

        // Dismissed up to the latest: gone; a newer one comes back alone.
        a.acked_at = 20;
        assert!(inbox(&info(Status::Idle), Some(&a)).is_empty());
        a.nodes.push(failed("k5", 40));
        let items = inbox(&info(Status::Idle), Some(&a));
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].text, "task k5 failed");

        // A decision names the subagent that asked.
        a.attention = Some(Attention {
            kind: AttentionKind::Permission,
            label: "Approve: Running git stash".into(),
            owner: Some("k5".into()),
            at: 45,
        });
        let items = inbox(&info(Status::Waiting), Some(&a));
        assert_eq!(items[0].kind, InboxKind::NeedsYou);
        assert_eq!(items[0].text, "Approve: Running git stash · task k5");
        assert_eq!(items[0].node.as_deref(), Some("k5"));
        // No hook data (e.g. Codex without hooks): status alone still counts.
        let items = inbox(&info(Status::Waiting), None);
        assert_eq!(items[0].text, "Waiting for you");
    }
}
