//! Agent hook events → `SessionActivity` (turns, subagents, tools, asks).
//!
//! Both providers deliver the same shape of launch-scoped hook payloads
//! (`session_id`, optional `agent_id` when the hook fires inside a subagent,
//! `tool_use_id` on tool events), so one reducer serves both. Attribution
//! comes only from the hive session the hook ran in (`HIVE_SESSION_ID`) and
//! the ids in the payload — never from directories, prompt text or timing.
//!
//! The one inference: a spawn call (`Agent` / `spawn_agent` PreToolUse)
//! and the `SubagentStart` that follows are joined when exactly one
//! unclaimed call of that agent type is outstanding. Otherwise the child is
//! shown by its type until the spawn call's result names its agent id.

use hive_core::activity::*;
use serde_json::Value;

const LABEL_MAX: usize = 60;
const ASSIGNMENT_MAX: usize = 600;
const RESULT_MAX: usize = 600;
const ENTRY_MAX: usize = 90;

/// One hook delivery.
pub struct Hook<'a> {
    pub agent: &'a str,
    pub event: &'a str,
    pub payload: &'a Value,
    pub at: i64,
}

fn s<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(Value::as_str).filter(|s| !s.is_empty())
}

fn is_spawn_tool(name: &str) -> bool {
    matches!(name, "Agent" | "Task" | "spawn_agent")
}

fn is_wait_tool(name: &str) -> bool {
    matches!(
        name,
        "wait_agent" | "wait" | "TaskOutput" | "AgentOutputTool"
    )
}

fn basename(p: &str) -> String {
    let p = p.trim_end_matches('/');
    clean(p.rsplit('/').next().unwrap_or(p), 40)
}

/// A shell command reduced to its program and subcommand ("cargo test"),
/// skipping env assignments; nothing that could carry a value.
fn command_summary(cmd: &str) -> String {
    let words: Vec<&str> = cmd
        .split_whitespace()
        .skip_while(|w| w.contains('=') || *w == "sudo" || *w == "env")
        .take(2)
        .collect();
    let mut out = Vec::new();
    for (i, w) in words.iter().enumerate() {
        let ok = w
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "._-/:".contains(c));
        if !ok || (i > 0 && w.starts_with('-')) {
            break;
        }
        out.push(if i == 0 { basename(w) } else { clean(w, 20) });
    }
    if out.is_empty() {
        "a command".into()
    } else {
        out.join(" ")
    }
}

fn looks_like_check(cmd: &str) -> bool {
    const WORDS: &[&str] = &[
        "test",
        "check",
        "clippy",
        "lint",
        "tsc",
        "typecheck",
        "vitest",
        "jest",
        "pytest",
        "fmt",
    ];
    cmd.split(|c: char| !c.is_ascii_alphanumeric())
        .any(|w| WORDS.contains(&w))
}

/// The task a spawn call describes: a short label and the assignment.
fn spawn_info(input: &Value) -> (Option<String>, Option<String>, Option<String>) {
    let assignment = s(input, "prompt")
        .or_else(|| s(input, "message"))
        .or_else(|| s(input, "task"))
        .map(|p| clean(p, ASSIGNMENT_MAX));
    let label = s(input, "description")
        .or_else(|| s(input, "task_name"))
        .or_else(|| s(input, "name"))
        .map(|d| first_line(d, LABEL_MAX))
        .or_else(|| assignment.as_deref().map(|a| first_line(a, LABEL_MAX)));
    let role = s(input, "subagent_type")
        .or_else(|| s(input, "agent_type"))
        .map(|r| clean(r, 30));
    (label, role, assignment)
}

/// A short, safe description of a tool call.
pub fn tool_label(name: &str, input: &Value) -> (Verb, String) {
    let file = || {
        s(input, "file_path")
            .or_else(|| s(input, "path"))
            .or_else(|| s(input, "notebook_path"))
            .map(basename)
    };
    match name {
        "Read" | "NotebookRead" | "read_file" | "view_image" | "LS" | "list_dir" => (
            Verb::Reading,
            match file() {
                Some(f) => format!("Reading {f}"),
                None => "Reading files".into(),
            },
        ),
        "Grep" | "grep_files" | "search" => (Verb::Searching, "Searching code".into()),
        "Glob" => (
            Verb::Searching,
            match s(input, "pattern") {
                Some(p) => format!("Finding {}", clean(p, 30)),
                None => "Finding files".into(),
            },
        ),
        "WebSearch" | "web_search" => (Verb::Searching, "Searching the web".into()),
        "WebFetch" => {
            let host = s(input, "url")
                .and_then(|u| u.split("://").nth(1))
                .and_then(|r| r.split('/').next())
                .map(|h| clean(h, 40));
            (
                Verb::Reading,
                match host {
                    Some(h) => format!("Reading {h}"),
                    None => "Reading a web page".into(),
                },
            )
        }
        "Edit" | "Write" | "MultiEdit" | "NotebookEdit" => (
            Verb::Editing,
            match file() {
                Some(f) => format!("Editing {f}"),
                None => "Editing files".into(),
            },
        ),
        "apply_patch" => {
            let patch = s(input, "input")
                .or_else(|| s(input, "patch"))
                .or_else(|| s(input, "command"))
                .unwrap_or("");
            let f = patch.lines().find_map(|l| {
                ["*** Update File: ", "*** Add File: ", "*** Delete File: "]
                    .iter()
                    .find_map(|p| l.strip_prefix(p))
            });
            (
                Verb::Editing,
                match f {
                    Some(f) => format!("Editing {}", basename(f)),
                    None => "Editing files".into(),
                },
            )
        }
        "Bash" | "PowerShell" | "shell" | "exec_command" | "local_shell" | "unified_exec" => {
            let cmd = match input.get("command") {
                Some(Value::String(c)) => c.clone(),
                Some(Value::Array(a)) => a
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(" "),
                _ => s(input, "cmd").unwrap_or("").to_string(),
            };
            // `bash -lc "<cmd>"` from codex: look at the inner command.
            let inner = cmd
                .strip_prefix("bash -lc ")
                .or_else(|| cmd.strip_prefix("zsh -lc "))
                .map(|c| c.trim_matches(|c| c == '"' || c == '\''))
                .unwrap_or(&cmd);
            let verb = if looks_like_check(inner) {
                Verb::Verifying
            } else {
                Verb::Running
            };
            // Claude's Bash `description` is written for display.
            let what = s(input, "description")
                .map(|d| first_line(d, 44))
                .unwrap_or_else(|| command_summary(inner));
            (verb, format!("{} {what}", verb.word()))
        }
        n if is_spawn_tool(n) => {
            let (label, role, _) = spawn_info(input);
            let what = label
                .or(role.map(|r| format!("{r} agent")))
                .unwrap_or_else(|| "a subagent".into());
            (Verb::Delegating, format!("Delegating {what}"))
        }
        n if is_wait_tool(n) => (Verb::Waiting, "Waiting for agents".into()),
        "TodoWrite" | "update_plan" => (Verb::Planning, "Updating the plan".into()),
        "SubagentHandback" | "SendMessage" => (Verb::Using, "Reporting back".into()),
        n if n.starts_with("mcp__") => {
            let mut parts = n.trim_start_matches("mcp__").splitn(2, "__");
            let server = parts.next().unwrap_or("");
            let tool = parts.next().unwrap_or("");
            (
                Verb::Using,
                format!("Using {} {}", clean(server, 20), clean(tool, 24)),
            )
        }
        n => (Verb::Using, format!("Using {}", clean(n, 30))),
    }
}

/// The in-progress plan item, if a plan tool call carries one.
fn plan_update(name: &str, input: &Value) -> Option<String> {
    let (list, text_keys): (&str, &[&str]) = match name {
        "TodoWrite" => ("todos", &["activeForm", "content"]),
        "update_plan" => ("plan", &["step"]),
        _ => return None,
    };
    input
        .get(list)?
        .as_array()?
        .iter()
        .find(|t| s(t, "status") == Some("in_progress"))
        .and_then(|t| text_keys.iter().find_map(|k| s(t, k)))
        .map(|t| first_line(t, LABEL_MAX))
}

fn push_recent(recent: &mut Vec<String>, label: &str) {
    if recent.last().map(String::as_str) == Some(label) {
        return;
    }
    recent.push(label.to_string());
    if recent.len() > RECENT_TOOLS_MAX {
        recent.remove(0);
    }
}

struct Reducer<'a> {
    a: &'a mut SessionActivity,
    at: i64,
    entries: Vec<ActivityEntry>,
}

impl Reducer<'_> {
    fn log(&mut self, kind: EntryKind, text: String, node: Option<String>) {
        let e = ActivityEntry {
            at: self.at,
            kind,
            text: clean(&text, ENTRY_MAX),
            node,
        };
        if kind == EntryKind::Failed {
            self.a.last_failure = Some(e.clone());
        }
        self.entries.push(e);
    }

    fn turn_mut(&mut self) -> Option<&mut Turn> {
        self.a.turns.last_mut()
    }

    /// The current turn, created if a tool event arrives before any prompt
    /// (hive attached mid-conversation, or the prompt hook was missed).
    fn ensure_turn(&mut self, id: Option<&str>) -> String {
        let needs_new = match (self.a.turns.last(), id) {
            (None, _) => true,
            (Some(t), Some(id)) => {
                t.outcome.is_terminal() && !self.a.turns.iter().any(|t| t.id == id)
            }
            (Some(_), None) => false,
        };
        if needs_new {
            self.start_turn(id, None, None);
        }
        self.a
            .turns
            .last()
            .map(|t| t.id.clone())
            .unwrap_or_default()
    }

    fn start_turn(&mut self, id: Option<&str>, prompt: Option<String>, started: Option<i64>) {
        // A new turn ends a previous one that never reported its end.
        if let Some(t) = self.turn_mut() {
            if !t.outcome.is_terminal() {
                t.outcome = Outcome::Unconfirmed;
                t.tools.clear();
            }
        }
        let seq = self.a.turns.last().map(|t| t.seq + 1).unwrap_or(1);
        let id = id
            .map(String::from)
            .unwrap_or_else(|| format!("turn-{seq}"));
        self.a.turns.push(Turn {
            id,
            seq,
            prompt,
            started_at: started,
            ..Default::default()
        });
        if self.a.turns.len() > TURNS_MAX {
            let old = self.a.turns.remove(0).id;
            self.a.nodes.retain(|n| n.turn != old);
        }
    }

    fn node_idx_by_agent(&self, agent_id: &str) -> Option<usize> {
        self.a
            .nodes
            .iter()
            .position(|n| n.agent_id.as_deref() == Some(agent_id) || n.key == agent_id)
    }

    fn node_idx_by_call(&self, call: &str) -> Option<usize> {
        self.a
            .nodes
            .iter()
            .position(|n| n.call_id.as_deref() == Some(call))
    }

    /// The node an agent id belongs to, creating one if it was never seen
    /// start (hive attached late, or the start event was lost).
    fn node_for_agent(&mut self, agent_id: &str, role: Option<&str>) -> usize {
        if let Some(i) = self.node_idx_by_agent(agent_id) {
            return i;
        }
        let turn = self.ensure_turn(None);
        self.a.nodes.push(TaskNode {
            key: agent_id.to_string(),
            agent_id: Some(agent_id.to_string()),
            turn,
            role: role.map(|r| clean(r, 30)),
            last_event_at: self.at,
            ..Default::default()
        });
        self.trim_nodes();
        self.a.nodes.len() - 1
    }

    fn trim_nodes(&mut self) {
        while self.a.nodes.len() > NODES_MAX {
            // Drop the oldest finished record; keep running ones.
            match self.a.nodes.iter().position(|n| n.outcome.is_terminal()) {
                Some(i) => {
                    self.a.nodes.remove(i);
                }
                None => break,
            }
        }
    }

    /// Owner key for an event: the subagent it fired in, or None.
    fn owner(&mut self, p: &Value) -> Option<String> {
        let agent_id = s(p, "agent_id")?;
        let i = self.node_for_agent(agent_id, s(p, "agent_type"));
        Some(self.a.nodes[i].key.clone())
    }

    fn finish_node(&mut self, i: usize, outcome: Outcome, why: &str) {
        let at = self.at;
        let n = &mut self.a.nodes[i];
        if n.outcome.is_terminal() && n.outcome != Outcome::Unconfirmed {
            return;
        }
        n.outcome = outcome;
        n.ended_at = Some(at);
        n.last_event_at = at;
        n.tool = None;
        let title = n.title();
        let key = n.key.clone();
        let (kind, verb) = match outcome {
            Outcome::Complete => (EntryKind::Done, "finished"),
            Outcome::Failed => (EntryKind::Failed, "failed"),
            Outcome::Cancelled => (EntryKind::Failed, "cancelled"),
            _ => (EntryKind::Info, "stopped"),
        };
        let text = if why.is_empty() {
            format!("{title} {verb}")
        } else {
            format!("{title} {verb} ({why})")
        };
        self.log(kind, text, Some(key));
    }

    fn clear_attention_for(&mut self, owner: Option<&str>) {
        if self
            .a
            .attention
            .as_ref()
            .map(|at| at.owner.as_deref() == owner)
            .unwrap_or(false)
        {
            self.a.attention = None;
        }
    }

    // ---------------------------------------------------------------- events

    fn prompt(&mut self, p: &Value) {
        match s(p, "prompt").and_then(wake_up) {
            Some(WakeUp::Task(n)) => return self.task_notification(n),
            Some(WakeUp::Message { from, text }) => return self.agent_message(from, text),
            None => {}
        }
        let prompt = s(p, "prompt").map(|t| first_line(t, 80));
        let id = s(p, "turn_id").or_else(|| s(p, "prompt_id"));
        self.start_turn(id, prompt.clone(), Some(self.at));
        self.a.attention = None;
        let text = match prompt {
            Some(t) => format!("Prompt: {t}"),
            None => "New prompt".into(),
        };
        self.log(EntryKind::Started, text, None);
    }

    /// Claude wakes the main agent when a background task ends. That's the
    /// same piece of work carrying on, not a new prompt from you.
    fn continue_turn(&mut self) {
        if let Some(t) = self.turn_mut() {
            t.outcome = Outcome::Running;
            t.ended_at = None;
        } else {
            self.start_turn(None, None, Some(self.at));
        }
    }

    /// A subagent messaged the main agent: its public progress update.
    fn agent_message(&mut self, from: Option<String>, text: Option<String>) {
        self.continue_turn();
        let idx = from.as_deref().and_then(|a| self.node_idx_by_agent(a));
        let title = match idx {
            Some(i) => {
                let n = &mut self.a.nodes[i];
                if text.is_some() {
                    n.update = text.clone();
                }
                n.last_event_at = self.at;
                n.title()
            }
            None => "A subagent".into(),
        };
        let key = idx.map(|i| self.a.nodes[i].key.clone());
        let text = match text {
            Some(t) => format!("{title}: {t}"),
            None => format!("{title} reported back"),
        };
        self.log(EntryKind::Info, text, key);
    }

    fn task_notification(&mut self, n: TaskNotification) {
        self.continue_turn();
        let outcome = match n.status.as_deref() {
            Some("completed") => Some(Outcome::Complete),
            Some("failed") => Some(Outcome::Failed),
            Some("killed" | "stopped" | "cancelled") => Some(Outcome::Cancelled),
            _ => None,
        };
        let idx = n
            .tool_use_id
            .as_deref()
            .and_then(|c| self.node_idx_by_call(c))
            .or_else(|| n.task_id.as_deref().and_then(|a| self.node_idx_by_agent(a)));
        match (idx, outcome) {
            (Some(i), Some(o)) => {
                if let (Some(aid), None) = (&n.task_id, &self.a.nodes[i].agent_id) {
                    self.a.nodes[i].agent_id = Some(aid.clone());
                }
                self.finish_node(i, o, "");
            }
            _ => {
                let text = n.summary.unwrap_or_else(|| "Background task update".into());
                self.log(EntryKind::Info, text, None);
            }
        }
    }

    fn tool_start(&mut self, p: &Value) {
        let name = s(p, "tool_name").unwrap_or("tool");
        let input = p.get("tool_input").cloned().unwrap_or(Value::Null);
        let use_id = s(p, "tool_use_id").map(String::from);
        let (verb, label) = tool_label(name, &input);
        let owner = self.owner(p);
        let at = self.at;
        if owner.is_none() && self.a.turns.last().is_some_and(|t| t.outcome.is_terminal()) {
            // The main agent carried on without a prompt (e.g. woken by a
            // background task finishing): that's a new turn.
            let id = s(p, "turn_id").filter(|id| !self.a.turns.iter().any(|t| t.id == *id));
            self.start_turn(id, None, Some(at));
        }
        let turn_id = self.ensure_turn(s(p, "turn_id"));
        let now = ToolNow {
            use_id: use_id.clone(),
            verb,
            label: label.clone(),
            started_at: at,
        };
        self.clear_attention_for(owner.as_deref());
        let update = plan_update(name, &input);
        match &owner {
            None => {
                let t = self.turn_mut().expect("turn");
                if !t
                    .tools
                    .iter()
                    .any(|x| x.use_id.is_some() && x.use_id == use_id)
                {
                    t.tools.push(now);
                }
                push_recent(&mut t.recent, &label);
                if update.is_some() {
                    t.update = update;
                }
            }
            Some(key) => {
                let i = self.a.nodes.iter().position(|n| &n.key == key).unwrap();
                let n = &mut self.a.nodes[i];
                if n.outcome.is_terminal() && n.outcome != Outcome::Unconfirmed {
                    return;
                }
                if n.outcome == Outcome::Unconfirmed {
                    n.outcome = Outcome::Running;
                    n.ended_at = None;
                }
                n.tool = Some(now);
                n.last_event_at = at;
                push_recent(&mut n.recent, &label);
                if update.is_some() {
                    n.update = update;
                }
            }
        }
        if is_spawn_tool(name) {
            let (label, role, assignment) = spawn_info(&input);
            let key = match &use_id {
                Some(u) => format!("call:{u}"),
                None => format!("call:{}-{}", turn_id, self.a.nodes.len()),
            };
            if self.a.nodes.iter().any(|n| n.key == key) {
                return; // duplicate delivery
            }
            // A retry: same label as a failed / cancelled sibling this turn.
            let retry_of = self
                .a
                .nodes
                .iter()
                .rev()
                .find(|n| {
                    n.turn == turn_id
                        && n.parent == owner
                        && n.label.is_some()
                        && n.label == label
                        && matches!(n.outcome, Outcome::Failed | Outcome::Cancelled)
                })
                .map(|n| n.key.clone());
            let title = label
                .clone()
                .or_else(|| role.as_ref().map(|r| format!("{r} agent")))
                .unwrap_or_else(|| "subagent".into());
            self.a.nodes.push(TaskNode {
                key: key.clone(),
                call_id: use_id,
                turn: turn_id,
                parent: owner,
                label,
                role,
                assignment,
                started_at: Some(at),
                last_event_at: at,
                retry_of: retry_of.clone(),
                ..Default::default()
            });
            self.trim_nodes();
            let text = if retry_of.is_some() {
                format!("Retrying {title}")
            } else {
                format!("Delegated {title}")
            };
            self.log(EntryKind::Started, text, Some(key));
        }
    }

    fn tool_end(&mut self, p: &Value, failed: bool) {
        let name = s(p, "tool_name").unwrap_or("tool");
        let use_id = s(p, "tool_use_id");
        let owner = self.owner(p);
        let interrupted = p
            .get("is_interrupt")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        self.clear_attention_for(owner.as_deref());
        match &owner {
            None => {
                if let Some(t) = self.turn_mut() {
                    match use_id {
                        Some(u) => t.tools.retain(|x| x.use_id.as_deref() != Some(u)),
                        None => {
                            t.tools.pop();
                        }
                    }
                }
            }
            Some(key) => {
                if let Some(n) = self.a.nodes.iter_mut().find(|n| &n.key == key) {
                    let same = match (use_id, n.tool.as_ref().and_then(|t| t.use_id.as_deref())) {
                        (Some(a), Some(b)) => a == b,
                        _ => true,
                    };
                    if same {
                        n.tool = None;
                    }
                    n.last_event_at = self.at;
                }
            }
        }
        if failed && !is_spawn_tool(name) && !interrupted {
            let (_, label) = tool_label(name, p.get("tool_input").unwrap_or(&Value::Null));
            let who = match &owner {
                Some(k) => self
                    .a
                    .nodes
                    .iter()
                    .find(|n| &n.key == k)
                    .map(|n| format!("{}: ", n.title()))
                    .unwrap_or_default(),
                None => String::new(),
            };
            // A failed command is recoverable: it's logged, not an outcome.
            self.log(EntryKind::Failed, format!("{who}{label} failed"), owner);
        }
        if !is_spawn_tool(name) {
            return;
        }
        let Some(call) = use_id else { return };
        let resp = p.get("tool_response").cloned().unwrap_or(Value::Null);
        let agent_id = s(&resp, "agentId")
            .or_else(|| s(&resp, "agent_id"))
            .map(String::from);
        let call_idx = self.node_idx_by_call(call);
        // Join the call with the agent it started, if both are known.
        if let (Some(ci), Some(aid)) = (call_idx, agent_id.as_deref()) {
            self.merge(ci, aid);
        }
        let Some(ci) = self.node_idx_by_call(call) else {
            return;
        };
        if failed {
            let outcome = if interrupted {
                Outcome::Cancelled
            } else {
                Outcome::Failed
            };
            // The call's own result is authoritative, even over a stop.
            let n = &mut self.a.nodes[ci];
            if n.outcome == Outcome::Complete {
                n.outcome = Outcome::Running;
            }
            let why = if interrupted { "interrupted" } else { "" };
            self.finish_node(ci, outcome, why);
            return;
        }
        let status = s(&resp, "status").unwrap_or("");
        if status == "async_launched" || status == "running" {
            self.a.nodes[ci].background = true;
            return;
        }
        if let Some(text) = s(&resp, "content")
            .map(String::from)
            .or_else(|| response_text(&resp))
        {
            let n = &mut self.a.nodes[ci];
            if n.result.is_none() {
                n.result = Some(clean(&text, RESULT_MAX));
            }
        }
        if status == "completed" || status.is_empty() {
            self.finish_node(ci, Outcome::Complete, "");
        }
    }

    /// Fold the record for `agent_id` into the spawn-call record `ci`
    /// (which keeps its key, so a selection on it survives).
    fn merge(&mut self, ci: usize, agent_id: &str) {
        if self.a.nodes[ci].agent_id.as_deref() == Some(agent_id) {
            return;
        }
        if let Some(ai) = self
            .a
            .nodes
            .iter()
            .position(|n| n.agent_id.as_deref() == Some(agent_id) && n.call_id.is_none())
        {
            let other = self.a.nodes.remove(ai);
            let ci = if ai < ci { ci - 1 } else { ci };
            let n = &mut self.a.nodes[ci];
            n.agent_id = Some(agent_id.to_string());
            n.role = n.role.take().or(other.role);
            n.started_at = n.started_at.or(other.started_at);
            n.last_event_at = n.last_event_at.max(other.last_event_at);
            n.tool = other.tool.or(n.tool.take());
            for r in other.recent {
                push_recent(&mut n.recent, &r);
            }
            n.result = n.result.take().or(other.result);
            n.update = other.update.or(n.update.take());
            if other.outcome.is_terminal() && !n.outcome.is_terminal() {
                n.outcome = other.outcome;
                n.ended_at = other.ended_at;
            }
            // Its own children now hang off the merged key.
            let (old, new) = (other.key, n.key.clone());
            for c in self.a.nodes.iter_mut() {
                if c.parent.as_deref() == Some(old.as_str()) {
                    c.parent = Some(new.clone());
                }
            }
            if let Some(at) = self.a.attention.as_mut() {
                if at.owner.as_deref() == Some(old.as_str()) {
                    at.owner = Some(new.clone());
                }
            }
            for e in self.entries.iter_mut().chain(self.a.history.iter_mut()) {
                if e.node.as_deref() == Some(old.as_str()) {
                    e.node = Some(new.clone());
                }
            }
        } else {
            self.a.nodes[ci].agent_id = Some(agent_id.to_string());
        }
    }

    fn subagent_start(&mut self, p: &Value) {
        let Some(agent_id) = s(p, "agent_id") else {
            return;
        };
        let role = s(p, "agent_type");
        if self.node_idx_by_agent(agent_id).is_some() {
            // Seen already (duplicate, or its events arrived first).
            let i = self.node_idx_by_agent(agent_id).unwrap();
            let n = &mut self.a.nodes[i];
            n.started_at = n.started_at.or(Some(self.at));
            return;
        }
        // Join with the single unclaimed spawn call of this type, if any.
        let unclaimed: Vec<usize> = self
            .a
            .nodes
            .iter()
            .enumerate()
            .filter(|(_, n)| n.call_id.is_some() && n.agent_id.is_none())
            .filter(|(_, n)| n.outcome == Outcome::Running)
            .filter(|(_, n)| match (&n.role, role) {
                (Some(a), Some(b)) => a == b,
                (None, _) => true,
                (Some(_), None) => false,
            })
            .map(|(i, _)| i)
            .collect();
        // Several unclaimed calls: the spawn result will say which one this
        // is, and "Delegated …" is already in the log.
        let pending_calls = !unclaimed.is_empty();
        if unclaimed.len() == 1 {
            let n = &mut self.a.nodes[unclaimed[0]];
            n.agent_id = Some(agent_id.to_string());
            if n.role.is_none() {
                n.role = role.map(|r| clean(r, 30));
            }
            n.last_event_at = self.at;
            return;
        }
        let turn = self.ensure_turn(s(p, "turn_id"));
        let key = agent_id.to_string();
        self.a.nodes.push(TaskNode {
            key: key.clone(),
            agent_id: Some(agent_id.to_string()),
            turn,
            role: role.map(|r| clean(r, 30)),
            started_at: Some(self.at),
            last_event_at: self.at,
            ..Default::default()
        });
        self.trim_nodes();
        if !pending_calls {
            let title = self.a.nodes.last().unwrap().title();
            self.log(EntryKind::Started, format!("{title} started"), Some(key));
        }
    }

    fn subagent_stop(&mut self, p: &Value) {
        let Some(agent_id) = s(p, "agent_id") else {
            return;
        };
        let i = self.node_for_agent(agent_id, s(p, "agent_type"));
        if let Some(m) = s(p, "last_assistant_message") {
            let n = &mut self.a.nodes[i];
            if !n.outcome.is_terminal() || n.result.is_none() {
                n.result = Some(clean(m, RESULT_MAX));
            }
        }
        let key = self.a.nodes[i].key.clone();
        self.clear_attention_for(Some(&key));
        self.finish_node(i, Outcome::Complete, "");
    }

    fn permission(&mut self, p: &Value, kind: AttentionKind, label: String) {
        let owner = self.owner(p);
        let who = owner
            .as_ref()
            .and_then(|k| self.a.node(k))
            .map(|n| format!("{}: ", n.title()))
            .unwrap_or_default();
        let label = clean(&label, LABEL_MAX);
        self.a.attention = Some(Attention {
            kind,
            label: label.clone(),
            owner: owner.clone(),
            at: self.at,
        });
        self.log(EntryKind::Attention, format!("{who}{label}"), owner);
    }

    fn stop(&mut self, p: &Value) {
        let at = self.at;
        let result = s(p, "last_assistant_message").map(|m| clean(m, RESULT_MAX));
        let Some(t) = self.turn_mut() else { return };
        if t.outcome.is_terminal() && t.outcome != Outcome::Unconfirmed {
            return;
        }
        t.outcome = Outcome::Complete;
        t.ended_at = Some(at);
        t.tools.clear();
        if result.is_some() {
            t.result = result;
        }
        self.a.attention = None;
        let running = {
            let id = self.a.turns.last().unwrap().id.clone();
            self.a.counts(&id, None).running
        };
        let text = if running > 0 {
            format!(
                "Turn ended; {running} agent{} still running",
                if running == 1 { "" } else { "s" }
            )
        } else {
            "Turn complete".into()
        };
        self.log(EntryKind::Done, text, None);
    }

    fn interrupt(&mut self) {
        let at = self.at;
        let Some(t) = self.turn_mut() else { return };
        if t.outcome.is_terminal() {
            return;
        }
        t.outcome = Outcome::Cancelled;
        t.ended_at = Some(at);
        t.tools.clear();
        let id = t.id.clone();
        self.a.attention = None;
        // Foreground subagents (their spawn call still open) stop with it.
        let fg: Vec<usize> = self
            .a
            .nodes
            .iter()
            .enumerate()
            .filter(|(_, n)| n.turn == id && n.outcome == Outcome::Running && !n.background)
            .filter(|(_, n)| n.call_id.is_some())
            .map(|(i, _)| i)
            .collect();
        for i in fg {
            self.finish_node(i, Outcome::Cancelled, "interrupted");
        }
        self.log(EntryKind::Info, "Turn interrupted".into(), None);
    }
}

pub struct TaskNotification {
    pub task_id: Option<String>,
    pub tool_use_id: Option<String>,
    pub status: Option<String>,
    pub summary: Option<String>,
}

fn tag(text: &str, name: &str) -> Option<String> {
    let open = format!("<{name}>");
    let close = format!("</{name}>");
    let start = text.find(&open)? + open.len();
    let end = text[start..].find(&close)? + start;
    Some(clean(&text[start..end], LABEL_MAX)).filter(|t| !t.is_empty())
}

pub enum WakeUp {
    /// `<task-notification>`: a background task ended.
    Task(TaskNotification),
    /// `<agent-message from="…">`: a subagent wrote to the main agent.
    Message {
        from: Option<String>,
        text: Option<String>,
    },
}

/// Prompts Claude submits to itself when background work reports back.
/// They continue the current piece of work; they aren't prompts you typed.
pub fn wake_up(prompt: &str) -> Option<WakeUp> {
    let p = prompt.trim_start();
    if let Some(body) = p.strip_prefix("<task-notification>") {
        return Some(WakeUp::Task(TaskNotification {
            task_id: tag(body, "task-id"),
            tool_use_id: tag(body, "tool-use-id"),
            status: tag(body, "status"),
            summary: tag(body, "summary"),
        }));
    }
    let rest = p.strip_prefix("<agent-message")?;
    let head_end = rest.find('>')?;
    let head = &rest[..head_end];
    let from = head
        .split("from=\"")
        .nth(1)
        .and_then(|r| r.split('"').next())
        .map(|f| clean(f, 40));
    let body = &rest[head_end + 1..];
    let body = body.split("</agent-message>").next().unwrap_or(body);
    // A hand-back wraps the final report (which SubagentStop also carries)
    // in boilerplate; it isn't a progress line.
    let handback = body.trim_start().starts_with("[Subagent hand-back]");
    let text = Some(first_line(body, LABEL_MAX)).filter(|t| !t.is_empty() && !handback);
    Some(WakeUp::Message { from, text })
}

fn response_text(resp: &Value) -> Option<String> {
    match resp {
        Value::String(t) => Some(t.clone()),
        Value::Object(_) => resp.get("content").and_then(|c| match c {
            Value::Array(parts) => {
                let t: Vec<&str> = parts.iter().filter_map(|p| s(p, "text")).collect();
                (!t.is_empty()).then(|| t.join(" "))
            }
            Value::String(t) => Some(t.clone()),
            _ => None,
        }),
        _ => None,
    }
}

/// Apply one hook event. Returns the new history entries (already appended
/// to `a.history`); empty when nothing visible changed in the log.
pub fn apply(a: &mut SessionActivity, h: Hook) -> Vec<ActivityEntry> {
    let p = h.payload;
    // Claude's internal helpers (prompt suggestions, /btw) run as agents
    // with an empty type; they aren't work anyone delegated.
    if s(p, "agent_id").is_some() && p.get("agent_type").and_then(Value::as_str) == Some("") {
        return vec![];
    }
    // `notify` is codex's legacy turn-complete program; the rest are hooks.
    let is_hook = h.event != "notify";
    if is_hook {
        a.support = Support::Live;
    } else if a.support == Support::Pending {
        a.support = Support::Unavailable(
            "Codex hooks aren't reporting (approve hive's hooks in Codex's review prompt)".into(),
        );
    }
    a.restored = false;
    a.last_event_at = Some(h.at);
    let mut r = Reducer {
        a,
        at: h.at,
        entries: vec![],
    };
    match h.event {
        "UserPromptSubmit" => r.prompt(p),
        "PreToolUse" => r.tool_start(p),
        "PostToolUse" => r.tool_end(p, false),
        "PostToolUseFailure" => r.tool_end(p, true),
        "SubagentStart" => r.subagent_start(p),
        "SubagentStop" => r.subagent_stop(p),
        "PermissionRequest" => {
            let name = s(p, "tool_name").unwrap_or("a tool");
            let (_, label) = tool_label(name, p.get("tool_input").unwrap_or(&Value::Null));
            r.permission(p, AttentionKind::Permission, format!("Approve: {label}"));
        }
        "Notification" => match s(p, "notification_type") {
            Some("permission_prompt") => {
                // PermissionRequest usually said it already, with detail.
                if r.a.attention.is_none() {
                    let msg = s(p, "message").unwrap_or("Permission needed");
                    r.permission(p, AttentionKind::Permission, msg.to_string());
                }
            }
            Some("elicitation_dialog") | Some("agent_needs_input") => {
                let msg = s(p, "message").unwrap_or("Input needed");
                r.permission(p, AttentionKind::Input, msg.to_string());
            }
            _ => {}
        },
        "Stop" => r.stop(p),
        "Interrupt" => r.interrupt(),
        "notify" if s(p, "type") == Some("agent-turn-complete") => {
            let msg = s(p, "last-assistant-message").map(String::from);
            let prompt = p
                .get("input-messages")
                .and_then(Value::as_array)
                .and_then(|a| a.last())
                .and_then(Value::as_str)
                .map(|t| first_line(t, 80));
            let id = s(p, "turn-id");
            // Without hooks this is the only turn evidence codex gives.
            let last = r.a.turns.last();
            let same = last.is_some_and(|t| Some(t.id.as_str()) == id);
            let open = last.is_some_and(|t| !t.outcome.is_terminal());
            if !same && !open {
                r.start_turn(id, prompt, None);
            } else if let Some(t) = r.turn_mut().filter(|t| t.prompt.is_none()) {
                t.prompt = prompt;
            }
            let payload = serde_json::json!({ "last_assistant_message": msg });
            r.stop(&payload);
        }
        "SessionEnd" => r.session_ended(),
        _ => {}
    }
    let entries = std::mem::take(&mut r.entries);
    for e in &entries {
        a.history.push(e.clone());
    }
    if a.history.len() > HISTORY_MAX {
        let drop = a.history.len() - HISTORY_MAX;
        a.history.drain(..drop);
    }
    entries
}

impl Reducer<'_> {
    fn session_ended(&mut self) {
        mark_unconfirmed(self.a);
    }
}

/// Enter in the agent's terminal. Without hook reporting this is the only
/// sign a turn started, so it opens one marked as estimated.
pub fn input_submitted(a: &mut SessionActivity, at: i64) -> Vec<ActivityEntry> {
    if a.support == Support::Live || a.turns.last().is_some_and(|t| !t.outcome.is_terminal()) {
        return vec![];
    }
    let mut r = Reducer {
        a,
        at,
        entries: vec![],
    };
    r.start_turn(None, None, Some(at));
    if let Some(t) = r.turn_mut() {
        t.estimated = true;
    }
    r.log(
        EntryKind::Started,
        "Prompt sent (from terminal input)".into(),
        None,
    );
    let entries = std::mem::take(&mut r.entries);
    a.history.extend(entries.iter().cloned());
    if a.history.len() > HISTORY_MAX {
        let drop = a.history.len() - HISTORY_MAX;
        a.history.drain(..drop);
    }
    entries
}

/// The agent exited or the daemon restarted: anything still running lost
/// its observer. Nothing turns green.
pub fn mark_unconfirmed(a: &mut SessionActivity) {
    // Clocks stop at the last thing actually observed.
    let last = a.last_event_at;
    if let Some(t) = a.turns.last_mut() {
        if t.outcome == Outcome::Running {
            t.outcome = Outcome::Unconfirmed;
            t.tools.clear();
            t.ended_at = t.ended_at.or(last);
        }
    }
    for n in a.nodes.iter_mut() {
        if n.outcome == Outcome::Running {
            n.outcome = Outcome::Unconfirmed;
            n.tool = None;
            n.ended_at = Some(n.last_event_at);
        }
    }
    a.attention = None;
}

/// A record loaded from disk after a daemon restart.
pub fn restore(mut a: SessionActivity) -> SessionActivity {
    mark_unconfirmed(&mut a);
    a.restored = true;
    a.support = Support::Pending;
    a
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    struct Sim {
        a: SessionActivity,
        t: i64,
    }

    impl Sim {
        fn new(provider: &str) -> Self {
            Self {
                a: SessionActivity::new("hive-1", provider),
                t: 1_000,
            }
        }

        fn ev(&mut self, event: &str, payload: Value) -> Vec<ActivityEntry> {
            self.t += 1_000;
            let agent = self.a.provider.clone();
            apply(
                &mut self.a,
                Hook {
                    agent: &agent,
                    event,
                    payload: &payload,
                    at: self.t,
                },
            )
        }

        fn prompt(&mut self, text: &str) {
            self.ev(
                "UserPromptSubmit",
                json!({"session_id":"S","prompt":text,"prompt_id":format!("p-{}", self.t)}),
            );
        }

        fn spawn(&mut self, call: &str, desc: &str, ty: &str) {
            self.ev(
                "PreToolUse",
                json!({"session_id":"S","tool_name":"Agent","tool_use_id":call,
                       "tool_input":{"description":desc,"prompt":format!("Please {desc}"),"subagent_type":ty}}),
            );
        }

        fn start(&mut self, agent: &str, ty: &str) {
            self.ev(
                "SubagentStart",
                json!({"session_id":"S","agent_id":agent,"agent_type":ty}),
            );
        }

        fn child_tool(&mut self, agent: &str, use_id: &str, file: &str) {
            self.ev(
                "PreToolUse",
                json!({"session_id":"S","agent_id":agent,"tool_name":"Read","tool_use_id":use_id,
                       "tool_input":{"file_path":format!("/repo/src/{file}")}}),
            );
        }

        fn stop_child(&mut self, agent: &str, msg: &str) {
            self.ev(
                "SubagentStop",
                json!({"session_id":"S","agent_id":agent,"agent_type":"Explore","last_assistant_message":msg}),
            );
        }

        fn spawn_done(&mut self, call: &str, agent: &str) {
            self.ev(
                "PostToolUse",
                json!({"session_id":"S","tool_name":"Agent","tool_use_id":call,
                       "tool_response":{"status":"completed","agentId":agent,"content":[{"type":"text","text":"done"}]}}),
            );
        }

        fn turn(&self) -> String {
            self.a.current_turn().unwrap().id.clone()
        }
    }

    /// Five children: three finish, two keep running; the interrupted one
    /// is retried, and a late duplicate stop arrives. Totals stay at five.
    #[test]
    fn five_children_counts() {
        let mut s = Sim::new("claude");
        s.prompt("Add product filters");
        let names = ["API", "Web", "Mobile", "Review", "Verify"];
        for (i, n) in names.iter().enumerate() {
            s.spawn(&format!("c{i}"), n, "general-purpose");
            s.start(&format!("a{i}"), "general-purpose");
        }
        // Each start joined its own call (one unclaimed call at a time).
        assert_eq!(s.a.nodes.len(), 5);
        assert_eq!(s.a.nodes[2].agent_id.as_deref(), Some("a2"));
        assert_eq!(s.a.nodes[2].label.as_deref(), Some("Mobile"));
        for i in 0..3 {
            s.child_tool(&format!("a{i}"), &format!("t{i}"), "lib.rs");
            s.stop_child(&format!("a{i}"), "all good");
            s.spawn_done(&format!("c{i}"), &format!("a{i}"));
        }
        s.child_tool("a3", "t3", "filters.ts");
        let t = s.turn();
        let c = s.a.counts(&t, None);
        assert_eq!((c.complete, c.running, c.total()), (3, 2, 5));
        // Late duplicate completion of a finished child.
        let before = s.a.history.len();
        s.stop_child("a0", "all good");
        assert_eq!(s.a.history.len(), before);
        assert_eq!(s.a.counts(&t, None).total(), 5);
        // Child 4 is interrupted, then retried under the same label.
        s.ev(
            "PostToolUseFailure",
            json!({"session_id":"S","tool_name":"Agent","tool_use_id":"c4","error":"interrupted","is_interrupt":true}),
        );
        assert_eq!(s.a.counts(&t, None).cancelled, 1);
        s.spawn("c5", "Verify", "general-purpose");
        s.start("a5", "general-purpose");
        let c = s.a.counts(&t, None);
        assert_eq!(
            (c.complete, c.running, c.cancelled, c.total()),
            (3, 2, 0, 5)
        );
        let review = s.a.node("call:c3").unwrap();
        assert_eq!(review.tool.as_ref().unwrap().label, "Reading filters.ts");
        assert_eq!(review.last_event_at, s.a.last_event_at.unwrap() - 4_000);
    }

    /// Two hive sessions never share records: each has its own activity,
    /// and the reducer only sees its own session's events.
    #[test]
    fn sessions_are_isolated() {
        let mut a = Sim::new("claude");
        let mut b = Sim::new("claude");
        a.prompt("task A");
        b.prompt("task B");
        a.spawn("x", "child of A", "Explore");
        a.start("ag", "Explore");
        assert_eq!(a.a.nodes.len(), 1);
        assert!(b.a.nodes.is_empty());
        let t = b.turn();
        assert_eq!(b.a.counts(&t, None).total(), 0);
    }

    #[test]
    fn ambiguous_start_is_not_guessed() {
        let mut s = Sim::new("claude");
        s.prompt("go");
        s.spawn("c1", "First", "Explore");
        s.spawn("c2", "Second", "Explore");
        s.start("a1", "Explore");
        // Two unclaimed Explore calls: the start stays its own record.
        let n = s.a.node("a1").unwrap();
        assert_eq!(n.label, None);
        assert_eq!(n.title(), "Explore agent");
        // The spawn result names the agent: the records merge.
        s.stop_child("a1", "found it");
        s.spawn_done("c2", "a1");
        assert!(s.a.node("a1").is_none());
        let n = s.a.node("call:c2").unwrap();
        assert_eq!(n.agent_id.as_deref(), Some("a1"));
        assert_eq!(n.outcome, Outcome::Complete);
        assert_eq!(n.result.as_deref(), Some("found it"));
        let t = s.turn();
        let c = s.a.counts(&t, None);
        assert_eq!((c.complete, c.running), (1, 1));
    }

    #[test]
    fn waiting_on_children_is_not_attention() {
        let mut s = Sim::new("claude");
        s.prompt("go");
        s.spawn("c1", "Investigate", "Explore");
        s.start("a1", "Explore");
        assert!(s.a.attention.is_none());
        // A child asks for permission: visible, owned by the child.
        s.ev(
            "PermissionRequest",
            json!({"session_id":"S","agent_id":"a1","tool_name":"Bash","tool_input":{"command":"rm -rf build","description":"Clean the build dir"}}),
        );
        let at = s.a.attention.clone().unwrap();
        assert_eq!(at.owner.as_deref(), Some("call:c1"));
        assert_eq!(at.label, "Approve: Running Clean the build dir");
        // Approved: its next tool event clears it.
        s.ev(
            "PostToolUse",
            json!({"session_id":"S","agent_id":"a1","tool_name":"Bash","tool_use_id":"b1"}),
        );
        assert!(s.a.attention.is_none());
    }

    #[test]
    fn failed_tool_then_recovery() {
        let mut s = Sim::new("claude");
        s.prompt("go");
        s.ev(
            "PreToolUse",
            json!({"tool_name":"Bash","tool_use_id":"b1","tool_input":{"command":"API_KEY=secret cargo test --all"}}),
        );
        let tool = s.a.current_turn().unwrap().tools[0].clone();
        assert_eq!(tool.verb, Verb::Verifying);
        assert_eq!(tool.label, "Verifying cargo test");
        s.ev(
            "PostToolUseFailure",
            json!({"tool_name":"Bash","tool_use_id":"b1","tool_input":{"command":"cargo test"},"error":"exit 101"}),
        );
        assert!(s.a.last_failure.is_some());
        assert!(s.a.current_turn().unwrap().tools.is_empty());
        s.ev(
            "PreToolUse",
            json!({"tool_name":"Bash","tool_use_id":"b2","tool_input":{"command":"cargo test"}}),
        );
        s.ev(
            "PostToolUse",
            json!({"tool_name":"Bash","tool_use_id":"b2"}),
        );
        s.ev("Stop", json!({"last_assistant_message":"Tests pass now."}));
        let t = s.a.current_turn().unwrap();
        assert_eq!(t.outcome, Outcome::Complete);
        assert_eq!(t.result.as_deref(), Some("Tests pass now."));
        // No secret value reached any label.
        let all = serde_json::to_string(&s.a).unwrap();
        assert!(!all.contains("secret"));
    }

    #[test]
    fn long_quiet_tool_keeps_its_start() {
        let mut s = Sim::new("claude");
        s.prompt("go");
        s.spawn("c1", "Build", "general-purpose");
        s.start("a1", "general-purpose");
        s.ev(
            "PreToolUse",
            json!({"agent_id":"a1","tool_name":"Bash","tool_use_id":"b","tool_input":{"command":"cargo build --release"}}),
        );
        let started =
            s.a.node("call:c1")
                .unwrap()
                .tool
                .as_ref()
                .unwrap()
                .started_at;
        s.t += 10 * 60_000;
        // An unrelated parent event much later doesn't touch the child.
        s.ev(
            "PreToolUse",
            json!({"tool_name":"Read","tool_use_id":"r","tool_input":{"file_path":"/a/b.rs"}}),
        );
        let n = s.a.node("call:c1").unwrap();
        assert_eq!(n.tool.as_ref().unwrap().started_at, started);
        assert_eq!(n.outcome, Outcome::Running);
        assert_eq!(n.tool.as_ref().unwrap().label, "Running cargo build");
    }

    #[test]
    fn turn_end_does_not_finish_background_children() {
        let mut s = Sim::new("claude");
        s.prompt("go");
        s.spawn("c1", "Watch", "general-purpose");
        s.start("a1", "general-purpose");
        s.ev(
            "PostToolUse",
            json!({"tool_name":"Agent","tool_use_id":"c1","tool_response":{"status":"async_launched","agentId":"a1"}}),
        );
        s.ev("Stop", json!({}));
        let t = s.turn();
        assert_eq!(s.a.counts(&t, None).running, 1);
        assert!(s.a.node("call:c1").unwrap().background);
        // Next turn: it shows as earlier work still running.
        s.prompt("next");
        assert_eq!(s.a.earlier_running(), 1);
        s.stop_child("a1", "done watching");
        assert_eq!(s.a.earlier_running(), 0);
    }

    #[test]
    fn interrupt_cancels_foreground_children_only() {
        let mut s = Sim::new("claude");
        s.prompt("go");
        s.spawn("c1", "Fg", "general-purpose");
        s.start("a1", "general-purpose");
        s.spawn("c2", "Bg", "Explore");
        s.start("a2", "Explore");
        s.ev(
            "PostToolUse",
            json!({"tool_name":"Agent","tool_use_id":"c2","tool_response":{"status":"async_launched","agentId":"a2"}}),
        );
        s.ev("Interrupt", json!({}));
        assert_eq!(s.a.node("call:c1").unwrap().outcome, Outcome::Cancelled);
        assert_eq!(s.a.node("call:c2").unwrap().outcome, Outcome::Running);
        assert_eq!(s.a.current_turn().unwrap().outcome, Outcome::Cancelled);
    }

    #[test]
    fn out_of_order_and_restart() {
        let mut s = Sim::new("claude");
        s.prompt("go");
        // Stop before start (start lost): a record with no start time.
        s.stop_child("zz", "ok");
        let n = s.a.node("zz").unwrap();
        assert_eq!(n.outcome, Outcome::Complete);
        // Older progress can't reopen it.
        s.child_tool("zz", "t", "x.rs");
        assert_eq!(s.a.node("zz").unwrap().outcome, Outcome::Complete);
        assert!(s.a.node("zz").unwrap().tool.is_none());
        s.spawn("c1", "Long", "Explore");
        s.start("a1", "Explore");
        // Daemon restart: running work is unconfirmed, never complete.
        let back = restore(serde_json::from_str(&serde_json::to_string(&s.a).unwrap()).unwrap());
        assert!(back.restored);
        let n = back.node("call:c1").unwrap();
        assert_eq!(n.outcome, Outcome::Unconfirmed);
        assert_eq!(n.ended_at, Some(n.last_event_at));
        assert_eq!(back.node("zz").unwrap().outcome, Outcome::Complete);
        assert_eq!(back.history.len(), s.a.history.len());
    }

    #[test]
    fn history_is_bounded_and_clean() {
        let mut s = Sim::new("claude");
        for i in 0..150 {
            s.prompt(&format!("\x1b[31mprompt {i}\x1b[0m\nsecond line"));
        }
        assert_eq!(s.a.history.len(), HISTORY_MAX);
        assert_eq!(s.a.turns.len(), TURNS_MAX);
        assert!(s.a.history.last().unwrap().text.ends_with("prompt 149"));
        assert!(!s.a.history.iter().any(|e| e.text.contains('\x1b')));
    }

    /// The order claude-code 2.1.353 delivered for one background Explore
    /// agent (ids shortened; hooks run concurrently, so the spawn result
    /// beat `SubagentStart`).
    #[test]
    fn claude_background_agent_as_observed() {
        let mut s = Sim::new("claude");
        s.ev("SessionStart", json!({"session_id":"S","source":"startup"}));
        s.ev(
            "UserPromptSubmit",
            json!({"session_id":"S","prompt_id":"P1","prompt":"Use the Agent tool once"}),
        );
        s.ev("PreToolUse", json!({"session_id":"S","prompt_id":"P1","tool_name":"Agent","tool_use_id":"toolu_1",
            "tool_input":{"description":"List files","prompt":"List the files","subagent_type":"Explore"}}));
        s.ev("PostToolUse", json!({"session_id":"S","prompt_id":"P1","tool_name":"Agent","tool_use_id":"toolu_1",
            "tool_response":{"isAsync":true,"status":"async_launched","agentId":"ad56","description":"List files"}}));
        s.ev(
            "SubagentStart",
            json!({"session_id":"S","prompt_id":"P1","agent_id":"ad56","agent_type":"Explore"}),
        );
        s.ev(
            "Stop",
            json!({"session_id":"S","prompt_id":"P1","last_assistant_message":"done",
            "background_tasks":[{"id":"ad56","type":"subagent","status":"running"}]}),
        );
        let t = s.turn();
        assert_eq!(s.a.counts(&t, None).running, 1);
        s.ev("PreToolUse", json!({"session_id":"S","agent_id":"ad56","agent_type":"Explore","tool_name":"Bash",
            "tool_use_id":"toolu_2","tool_input":{"command":"ls -1A /private/var/x","description":"List file names in the working directory"}}));
        let n = s.a.node("call:toolu_1").unwrap();
        assert_eq!(
            n.tool.as_ref().unwrap().label,
            "Running List file names in the working directory"
        );
        s.ev(
            "PostToolUse",
            json!({"session_id":"S","agent_id":"ad56","tool_name":"Bash","tool_use_id":"toolu_2",
            "tool_response":{"stdout":"one.txt"}}),
        );
        s.ev(
            "SubagentStop",
            json!({"session_id":"S","agent_id":"ad56","agent_type":"Explore",
            "last_assistant_message":"The directory contains:\n\n- one.txt"}),
        );
        s.ev("UserPromptSubmit", json!({"session_id":"S","prompt_id":"P2","prompt":
            "<task-notification>\n<task-id>ad56</task-id>\n<tool-use-id>toolu_1</tool-use-id>\n<status>completed</status>\n<summary>Agent \"List files\" finished</summary>\n</task-notification>"}));
        // Claude's prompt-suggestion helper runs as an agent with no type.
        s.ev(
            "SubagentStart",
            json!({"session_id":"S","agent_id":"helper","agent_type":""}),
        );
        s.ev("SubagentStop", json!({"session_id":"S","agent_id":"helper","agent_type":"","last_assistant_message":"show me"}));
        s.ev(
            "UserPromptSubmit",
            json!({"session_id":"S","prompt_id":"P3","prompt":
            "<agent-message from=\"ad56\">\nFound one file so far\n</agent-message>"}),
        );
        assert_eq!(
            s.a.node("call:toolu_1").unwrap().update.as_deref(),
            Some("Found one file so far")
        );
        // Still one turn (the wake-ups continue it), one child, complete.
        assert_eq!(s.a.turns.len(), 1);
        assert_eq!(s.a.nodes.len(), 1, "{:?}", s.a.nodes);
        let n = s.a.node("call:toolu_1").unwrap();
        assert_eq!(n.outcome, Outcome::Complete);
        assert_eq!(n.agent_id.as_deref(), Some("ad56"));
        assert_eq!(
            n.result.as_deref(),
            Some("The directory contains: - one.txt")
        );
        assert_eq!(s.a.current_turn().unwrap().outcome, Outcome::Running);
        s.ev(
            "Stop",
            json!({"session_id":"S","prompt_id":"P2","last_assistant_message":"done"}),
        );
        let t = s.a.current_turn().unwrap();
        assert_eq!(t.outcome, Outcome::Complete);
        assert_eq!(t.prompt.as_deref(), Some("Use the Agent tool once"));
        assert!(!s.a.history.iter().any(|e| e.text.contains("/private")));
    }

    #[test]
    fn codex_hooks_and_notify_fallback() {
        // With hooks: same shape, `turn_id` names the turn.
        let mut s = Sim::new("codex");
        s.ev(
            "UserPromptSubmit",
            json!({"session_id":"th","turn_id":"T1","prompt":"refactor"}),
        );
        s.ev(
            "PreToolUse",
            json!({"session_id":"th","turn_id":"T1","tool_name":"spawn_agent","tool_use_id":"k1",
                   "tool_input":{"message":"Check the parser for edge cases","agent_type":"explorer"}}),
        );
        s.ev(
            "SubagentStart",
            json!({"session_id":"th","turn_id":"T1","agent_id":"child-1","agent_type":"explorer"}),
        );
        s.ev(
            "PreToolUse",
            json!({"session_id":"th","turn_id":"T1","tool_name":"exec_command","tool_use_id":"e1",
                   "agent_id":"child-1","tool_input":{"cmd":"rg parse src"}}),
        );
        let n = s.a.node("call:k1").unwrap();
        assert_eq!(n.label.as_deref(), Some("Check the parser for edge cases"));
        assert_eq!(n.tool.as_ref().unwrap().label, "Running rg parse");
        s.ev(
            "SubagentStop",
            json!({"session_id":"th","agent_id":"child-1","agent_type":"explorer","last_assistant_message":"2 issues"}),
        );
        s.ev(
            "notify",
            json!({"type":"agent-turn-complete","thread-id":"th","turn-id":"T1"}),
        );
        assert_eq!(s.a.support, Support::Live);
        assert_eq!(s.a.turns.len(), 1);
        assert_eq!(s.a.current_turn().unwrap().outcome, Outcome::Complete);

        // Without hooks: Enter opens an estimated turn, notify closes it.
        let mut s = Sim::new("codex");
        s.a.support = Support::Unavailable("no hooks".into());
        input_submitted(&mut s.a, 5_000);
        assert!(s.a.current_turn().unwrap().estimated);
        assert!(
            input_submitted(&mut s.a, 5_500).is_empty(),
            "one turn per prompt"
        );
        s.ev(
            "notify",
            json!({"type":"agent-turn-complete","thread-id":"th","turn-id":"T8","input-messages":["tidy up"]}),
        );
        let t = s.a.current_turn().unwrap();
        assert_eq!((t.started_at, t.outcome), (Some(5_000), Outcome::Complete));
        assert_eq!(t.prompt.as_deref(), Some("tidy up"));
        assert_eq!(s.a.turns.len(), 1);

        let mut s = Sim::new("codex");
        s.ev(
            "notify",
            json!({"type":"agent-turn-complete","thread-id":"th","turn-id":"T9","input-messages":["fix it"],"last-assistant-message":"fixed"}),
        );
        assert!(matches!(s.a.support, Support::Unavailable(_)));
        let t = s.a.current_turn().unwrap();
        assert_eq!(t.prompt.as_deref(), Some("fix it"));
        assert_eq!(t.outcome, Outcome::Complete);
    }

    #[test]
    fn plan_updates_and_labels() {
        let mut s = Sim::new("claude");
        s.prompt("go");
        s.ev(
            "PreToolUse",
            json!({"tool_name":"TodoWrite","tool_use_id":"p","tool_input":{"todos":[
                {"content":"Read code","status":"completed","activeForm":"Reading code"},
                {"content":"Fix bug","status":"in_progress","activeForm":"Fixing the bug"}]}}),
        );
        assert_eq!(
            s.a.current_turn().unwrap().update.as_deref(),
            Some("Fixing the bug")
        );
        assert_eq!(
            tool_label("mcp__github__create_pr", &json!({})).1,
            "Using github create_pr"
        );
        assert_eq!(
            tool_label(
                "apply_patch",
                &json!({"input":"*** Begin Patch\n*** Update File: src/a/b.rs\n"})
            )
            .1,
            "Editing b.rs"
        );
        assert_eq!(
            tool_label("Bash", &json!({"command":"echo $(cat ~/.ssh/id)"})).1,
            "Running echo"
        );
        assert_eq!(
            tool_label("WebFetch", &json!({"url":"https://docs.rs/x?token=abc"})).1,
            "Reading docs.rs"
        );
    }
}
